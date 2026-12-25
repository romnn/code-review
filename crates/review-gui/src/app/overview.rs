//! The overview: what the review is about (the pull request or the commits), its revisions and
//! its progress.

use std::cell::Cell;

use gpui::prelude::*;
use gpui::{Context, div, px};
use gpui_component::scroll::{Scrollbar, ScrollbarMode};
use gpui_component::{h_flex, v_flex};
use review_ui::paint::Piece;
use review_ui::paint::overview::{About, MarkdownBlock, Pill, overview};
use review_ui::text::Pane;

use super::render::{GRID, progress_meter};
use super::{ReviewApp, ink};
use crate::color::to_gpui;

/// Draws a description's Markdown blocks, with large headings a step above the body's
/// `text_size`, each line of text the overview's row `row()` in `app`.
fn render_markdown(
    blocks: Vec<MarkdownBlock>,
    text_size: f32,
    code_font: &gpui::Font,
    app: &ReviewApp,
    row: &dyn Fn() -> usize,
) -> gpui::Div {
    let shown = |row, text| app.around_text(Pane::Overlay, row, ink::styled(text), None);
    v_flex()
        .gap(px(GRID * 2.0))
        .children(blocks.into_iter().map(|block| {
            match block {
                MarkdownBlock::Heading { large, text, color } => shown(row(), text)
                    .pt(px(GRID * 2.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(to_gpui(color))
                    .when(large, |heading| heading.text_size(px(text_size * LARGE)))
                    .into_any_element(),
                MarkdownBlock::Paragraph { text, color } => shown(row(), text)
                    .text_color(to_gpui(color))
                    .into_any_element(),
                MarkdownBlock::Item {
                    marker,
                    depth,
                    text,
                    color,
                } => {
                    let line = row();
                    h_flex()
                        .items_start()
                        .pl(px(GRID * 4.0 * (super::scroll::float(depth) + 1.0)))
                        .gap(px(GRID * 2.0))
                        .child(app.overlay_piece(line, marker))
                        .child(
                            shown(line, text)
                                .flex_1()
                                .min_w_0()
                                .text_color(to_gpui(color)),
                        )
                        .into_any_element()
                }
                MarkdownBlock::Code {
                    lines,
                    color,
                    background,
                    border,
                } => div()
                    .p(px(GRID * 3.0))
                    .bg(to_gpui(background))
                    .border_1()
                    .border_color(to_gpui(border))
                    .font(code_font.clone())
                    .text_color(to_gpui(color))
                    .children(
                        lines
                            .into_iter()
                            .map(|line| {
                                app.around_text(
                                    Pane::Overlay,
                                    row(),
                                    gpui::StyledText::new(line),
                                    None,
                                )
                            })
                            .collect::<Vec<_>>(),
                    )
                    .into_any_element(),
                MarkdownBlock::Rule(color) => {
                    div().h(px(1.0)).bg(to_gpui(color)).into_any_element()
                }
            }
        }))
}

/// A large heading's size, and a title's, as multiples of the body's.
const LARGE: f32 = 1.125;
const TITLE: f32 = 1.25;

impl ReviewApp {
    /// A section title in the overview, on row `row`.
    fn section(&self, row: usize, title: Piece) -> gpui::Div {
        self.overlay_piece(row, title)
            .pt(px(GRID * 4.0))
            .pb(px(GRID))
    }

    /// The overview pane.
    #[expect(
        clippy::too_many_lines,
        reason = "one declarative layout; splitting it would scatter the element tree"
    )]
    pub(super) fn render_overview(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = self.palette();
        let code_font = self.fonts.code.clone();
        let content = overview(self, &colors);
        let text_size = self.sizes().ui_size();
        let cell = self.sizes().ui_cell();
        let code_cell = self.sizes().code_cell();
        let title = px(text_size * TITLE);
        // Each line of the overview is a row of its text, counted down the page.
        let next = Cell::new(0);
        let row = || next.replace(next.get() + 1);
        let piece = |row, piece| self.overlay_piece(row, piece);
        let shown = |row, shown| self.overlay_piece(row, ink::shown_text(shown));
        let mut body = v_flex()
            .max_w(px((cell * 100.0).round()))
            .w_full()
            .gap(px(GRID * 2.0))
            .p(px(GRID * 6.0));
        match content.about {
            About::PullRequest(pr) => {
                let pr = *pr;
                let url = pr.url;
                let (heading, values) = (row(), row());
                body = body
                    .child(
                        h_flex()
                            .items_start()
                            .gap(px(GRID * 3.0))
                            .child(piece(heading, pr.number).flex_none().text_size(title))
                            .child(shown(heading, pr.title).flex_1().min_w_0().text_size(title)),
                    )
                    .child(
                        h_flex()
                            .gap(px(GRID * 3.0))
                            .flex_wrap()
                            .child(pill(pr.state, |text| piece(values, text)))
                            .child(shown(values, pr.author))
                            .child(shown(values, pr.refs).font(code_font.clone()))
                            .children(
                                pr.labels
                                    .into_iter()
                                    .map(|label| pill(label, |text| piece(values, text))),
                            )
                            .child(piece(values, pr.times))
                            .child(
                                div()
                                    .id("open-in-browser")
                                    .px(px(GRID * 3.0))
                                    .py(px(GRID))
                                    .bg(to_gpui(pr.open.background))
                                    .text_color(to_gpui(pr.open.text.color))
                                    .cursor_pointer()
                                    .hover(|button| button.bg(to_gpui(colors.hairline)))
                                    .child(pr.open.text.text)
                                    .on_click(move |_, _, cx| cx.open_url(&url)),
                            ),
                    )
                    .child(self.section(row(), pr.description_title))
                    .child(render_markdown(
                        pr.description,
                        text_size,
                        &code_font,
                        self,
                        &row,
                    ));
            }
            About::Commits {
                title: heading,
                details,
                section: commits_title,
                commits,
            } => {
                body = body
                    .child(piece(row(), heading).text_size(title))
                    .children(details.into_iter().map(|detail| shown(row(), detail)))
                    .child(self.section(row(), commits_title))
                    .children(commits.into_iter().map(|commit| {
                        let line = row();
                        v_flex()
                            .py(px(GRID * 1.5))
                            .gap(px(GRID))
                            .border_b_1()
                            .border_color(to_gpui(colors.hairline))
                            .child(
                                h_flex()
                                    .gap(px(GRID * 3.0))
                                    .child(piece(line, commit.id).font(code_font.clone()))
                                    .child(shown(line, commit.subject).flex_1().min_w_0())
                                    .child(shown(line, commit.byline).flex_none()),
                            )
                            .children(commit.body.map(|text| {
                                piece(row(), text).pl(px((code_cell * 10.0).round() + GRID * 3.0))
                            }))
                    }));
            }
            About::Missing(note) => {
                body = body.child(piece(row(), note));
            }
        }
        // The revisions' columns hold their longest number and head, so they line up.
        let longest = |text: fn(&review_ui::paint::overview::RevisionRow) -> &str| {
            content
                .revisions
                .iter()
                .map(|revision| text(revision).chars().count())
                .max()
                .unwrap_or(0)
        };
        let number_width = (cell
            * super::scroll::float(longest(|revision| revision.number.text.as_str()) + 1))
        .round();
        let head_width = (code_cell
            * super::scroll::float(longest(|revision| revision.head.text.as_str()) + 1))
        .round();
        body = body
            .child(self.section(row(), content.progress_title))
            .child(progress_meter(content.progress, cell, |counts| {
                piece(row(), counts)
            }))
            .when(!content.notes.is_empty(), |body| {
                body.child(self.section(row(), content.notes_title))
            })
            .children(content.notes.into_iter().map(|note| {
                v_flex()
                    .py(px(GRID))
                    .child(shown(row(), note.origin))
                    .children(
                        note.lines
                            .into_iter()
                            .map(|line| shown(row(), line).pl(px(GRID * 4.0))),
                    )
            }))
            .child(self.section(row(), content.revisions_title))
            .children(content.revisions.into_iter().map(|revision| {
                let line = row();
                h_flex()
                    .gap(px(GRID * 4.0))
                    .py(px(GRID))
                    .child(
                        piece(line, revision.number)
                            .w(px(number_width))
                            .flex_none()
                            .whitespace_nowrap(),
                    )
                    .child(
                        piece(line, revision.time)
                            .w(px((cell * 17.0).round()))
                            .flex_none()
                            .whitespace_nowrap(),
                    )
                    .child(
                        piece(line, revision.head)
                            .w(px(head_width))
                            .flex_none()
                            .truncate()
                            .font(code_font.clone()),
                    )
                    .child(piece(line, revision.summary).flex_1().min_w_0())
            }))
            .child(piece(row(), content.footer).pt(px(GRID * 4.0)));
        div()
            .id("overview")
            .relative()
            .size_full()
            .child(
                div()
                    .id("overview-scroll")
                    .size_full()
                    .track_scroll(&self.overview_scroll)
                    .overflow_y_scroll()
                    .flex()
                    .justify_center()
                    // The body keeps its own height, so what is past the window scrolls.
                    .items_start()
                    .child(body),
            )
            .child(Scrollbar::vertical(&self.overview_scroll).mode(ScrollbarMode::Always))
            .on_click(cx.listener(|_, _, _, _| {}))
    }
}

/// A label on a tint of its own color, its text as `piece` lays it out.
fn pill(pill: Pill, piece: impl FnOnce(Piece) -> gpui::Div) -> gpui::Div {
    piece(pill.text)
        .px(px(GRID * 2.0))
        .bg(to_gpui(pill.background))
}
