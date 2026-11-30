//! Drawing the pickers, telescope's two most used: `Ctrl+P` finds a file by a fuzzy match of
//! its path, and `Ctrl+G` searches file contents as you type, with a preview of the lines
//! around each hit; what they find is [`review_ui::model::picker`].

use std::ops::Range;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Context, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent, ParentElement as _,
    Styled as _, div, px, relative, uniform_list,
};
use gpui_component::scroll::{Scrollbar, ScrollbarMode};
use gpui_component::{h_flex, v_flex};
use review_ui::frame::List;
use review_ui::model::Field;
use review_ui::model::picker::{Kind, Picker};
use review_ui::paint::picker::{self, Content, Preview};
use review_ui::text::Pane;

use super::render::GRID;
use super::{ReviewApp, ink};
use crate::color::to_gpui;

impl ReviewApp {
    /// The picker overlay: the query, the entries and, for the content search, a preview.
    pub(super) fn render_picker(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let picker = self.picker.as_ref()?;
        let colors = self.palette();
        let sizes = self.sizes();
        let small = sizes.ui_size();
        let row_height = sizes.row_height();
        let count = picker.entries().len();
        let kind = picker.kind;
        let list = uniform_list(
            "picker",
            count,
            cx.processor(move |this, range: Range<usize>, _, cx| {
                this.render_picker_rows(range, cx)
            }),
        )
        .track_scroll(&self.lists.handles.picker)
        .size_full();
        // The overlay's rows, as it reads: the query, the entries, the preview, the footer.
        let after_entries = 1 + entries.len();
        let (preview, preview_rows) = if kind == Kind::Content {
            let (preview, rows) = self.render_picker_preview(row_height, after_entries);
            let preview = div()
                .flex_1()
                .min_w_0()
                .h_full()
                .border_l_1()
                .border_color(to_gpui(colors.hairline))
                .bg(to_gpui(colors.background))
                .child(preview);
            (Some(preview), rows)
        } else {
            (None, 0)
        };
        let query = self.render_picker_query(picker);
        let footer = picker::footer(picker, &colors);
        let footer_row = after_entries + preview_rows;
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .justify_center()
                .pt(px(GRID * 16.0))
                .bg(to_gpui(picker::backdrop(&colors)))
                .child(
                    v_flex()
                        .w(px(GRID * 300.0))
                        .max_w(relative(0.94))
                        .h(relative(0.75))
                        .bg(to_gpui(colors.surface))
                        .border_1()
                        .border_color(to_gpui(picker::border(&colors, picker.editing)))
                        .text_size(px(small))
                        .child(query)
                        .child(
                            h_flex()
                                .flex_1()
                                .min_h_0()
                                .child(
                                    div()
                                        .relative()
                                        .when(kind == Kind::Content, |list| list.w(relative(0.5)))
                                        .when(kind == Kind::Files, gpui::Styled::flex_1)
                                        .h_full()
                                        .min_w_0()
                                        .child(super::scroll::wheel_layer(
                                            cx.entity().downgrade(),
                                            List::Picker,
                                        ))
                                        .child(list)
                                        .child(
                                            Scrollbar::vertical(&self.lists.picker_bar)
                                                .mode(ScrollbarMode::Always),
                                        ),
                                )
                                .children(preview),
                        )
                        .child(
                            div()
                                .h(px(sizes.strip()))
                                .flex_none()
                                .flex()
                                .items_center()
                                .px(px(GRID * 3.0))
                                .border_t_1()
                                .border_color(to_gpui(colors.hairline))
                                .child(self.overlay_piece(footer_row, footer).truncate()),
                        ),
                )
                .into_any_element(),
        )
    }

    /// The picker's query line, the overlay's first row: what it finds, the query, the count
    /// and the scope.
    fn render_picker_query(&self, picker: &Picker) -> gpui::Div {
        let colors = self.palette();
        let query = picker::query(picker, &colors);
        h_flex()
            .h(px(self.sizes().bar() + GRID * 2.0))
            .flex_none()
            .px(px(GRID * 3.0))
            .gap(px(GRID * 2.0))
            .whitespace_nowrap()
            .border_b_1()
            .border_color(to_gpui(colors.hairline))
            .child(self.overlay_piece(0, query.title).flex_none())
            .children(self.input(Field::PickerQuery).map(|input| {
                div()
                    .flex_1()
                    .min_w_0()
                    .child(super::render::text_field(input, self.sizes().ui_size()))
            }))
            .child(self.overlay_piece(0, query.count).flex_none())
            .child(
                self.overlay_piece(0, query.scope)
                    .flex_none()
                    .px(px(GRID * 2.0))
                    .bg(to_gpui(query.scope_background)),
            )
    }

    /// The picker's entries in `range`, each the overlay's row after the query.
    fn render_picker_rows(
        &mut self,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let Some(picker) = self.picker.as_ref() else {
            return Vec::new();
        };
        let colors = self.palette();
        let row_height = self.sizes().row_height();
        let letter_width = (self.sizes().ui_cell() * 1.5).round();
        let glyph_width = (self.sizes().ui_cell() * 1.75).round();
        range
            .filter_map(|index| {
                let entry = picker::row(picker, &colors, index)?;
                let line = 1 + index;
                let piece = |piece| self.overlay_piece(line, piece);
                let row = h_flex()
                    .id(("picker-entry", index))
                    .h(px(row_height))
                    .w_full()
                    .px(px(GRID * 3.0))
                    .gap(px(GRID * 2.0))
                    .cursor_pointer()
                    .when_some(entry.background.map(to_gpui), gpui::Styled::bg)
                    .hover(|row| row.bg(to_gpui(colors.hairline)))
                    .child(self.around_row(Pane::Overlay, line))
                    .child(piece(entry.letter).w(px(letter_width)).flex_none())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            // A double click opens the entry rather than selecting its text.
                            let clicks = event.click_count;
                            if clicks > 1 {
                                cx.stop_propagation();
                            }
                            this.update_model(window, cx, |model| {
                                model.click_picker_entry(index, clicks);
                            });
                        }),
                    );
                let row = match entry.content {
                    Content::File {
                        path,
                        color,
                        progress,
                    } => row
                        .child(
                            self.around_text(Pane::Overlay, line, ink::shown_styled(path))
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(to_gpui(color)),
                        )
                        .children(progress.map(|[counts, glyph]| {
                            h_flex()
                                .flex_none()
                                .gap(px(GRID * 2.0))
                                .child(piece(counts))
                                // A column as wide as the tree's, so the glyph stays clear of
                                // the scrollbar over the row's end.
                                .child(
                                    div()
                                        .w(px(glyph_width))
                                        .flex()
                                        .justify_center()
                                        .child(piece(glyph)),
                                )
                        })),
                    Content::Hit {
                        location,
                        text,
                        color,
                    } => row
                        .child(
                            piece(ink::shown_text(location))
                                .flex_none()
                                .max_w(relative(0.45))
                                .truncate(),
                        )
                        .child(
                            self.around_text(Pane::Overlay, line, ink::shown_styled(text))
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(to_gpui(color)),
                        ),
                };
                Some(row.into_any_element())
            })
            .collect()
    }

    /// The lines around the selected content hit, the overlay's rows from `first` on, and how
    /// many rows they take.
    fn render_picker_preview(&self, row_height: f32, first: usize) -> (gpui::AnyElement, usize) {
        let colors = self.palette();
        let Some(preview) = self
            .picker
            .as_ref()
            .and_then(|picker| picker::preview(picker, &colors))
        else {
            return (div().into_any_element(), 0);
        };
        let (path, lines) = match preview {
            Preview::Note(note) => {
                let note = self.overlay_piece(first, note).p(px(GRID * 3.0));
                return (note.into_any_element(), 1);
            }
            Preview::Lines { path, lines } => (path, lines),
        };
        let rows = 1 + lines.len();
        let preview = v_flex()
            .size_full()
            .overflow_hidden()
            .font(self.fonts.code.clone())
            .text_size(px(self.code_size))
            .child(
                self.overlay_piece(first, ink::shown_text(path))
                    .h(px(row_height))
                    .flex_none()
                    .px(px(GRID * 3.0))
                    .text_size(px(self.sizes().ui_size()))
                    .truncate(),
            )
            .children(lines.into_iter().zip(first + 1..).map(|(line, row)| {
                h_flex()
                    .h(px(row_height))
                    .flex_none()
                    .when_some(line.background.map(to_gpui), gpui::Styled::bg)
                    .child(
                        self.overlay_piece(row, line.number)
                            .flex_none()
                            .whitespace_nowrap()
                            .px(px(GRID * 2.0)),
                    )
                    .child(
                        self.around_text(Pane::Overlay, row, ink::shown_styled(line.text))
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_color(to_gpui(line.color)),
                    )
            }));
        (preview.into_any_element(), rows)
    }
}
