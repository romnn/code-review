//! Drawing the window: the files, the diff or buffer, the bars and the overlays.
//!
//! What shows and in which colors is [`review_ui::paint`]'s; here is where it goes, in gpui's
//! pixels.
//! Code and our own annotations never share a look. Code rows sit on the editor background with
//! a stable line-number gutter; everything the tool adds (hunk headers, gaps, notes, moves) sits
//! on a distinct band in muted colors, without a gutter.

use std::cell::Cell as FrameCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, Context, Decorations, Div, Hsla, ListHorizontalSizingBehavior,
    MouseButton, Pixels, Point, Stateful, TextRun, UniformListDecoration, Window, canvas, div, px,
    relative, uniform_list,
};
use gpui_component::input::Input;
use gpui_component::scroll::{Scrollbar, ScrollbarHandle as _, ScrollbarMode};
use gpui_component::{h_flex, v_flex, window_border};
use review_ui::frame::List;
use review_ui::model::buffer::Marker;
use review_ui::model::{Mode, Overlay, Phase, Updated};
use review_ui::paint::annotation::{self, Annotation, HunkHeader, NotePan, Scope};
use review_ui::paint::bars::{self, BarRoom, StatusRoom};
use review_ui::paint::code::{self, At, BufferLines, Cap, Frame};
use review_ui::paint::display::display_width;
use review_ui::paint::files::{self, ProgressLine};
use review_ui::paint::header::{self, METER_BAR_CELLS, Meter, StateCard};
use review_ui::paint::{self, Bar, Palette, Piece, Room};
use review_ui::rows::{Body, Cell, Note, Row};
use review_ui::text::{Column, Pane, SelectedText};

use super::measure::BAR;
use super::{LaidOut, ReviewApp, ink, measure, scroll};
use crate::color::to_gpui;

/// The grid every spacing is a multiple of.
pub const GRID: f32 = 4.0;

/// The room before a tree row's indent.
const TREE_ROW_LEFT: f32 = GRID * 2.0;

/// The room after a tree row's state column.
const TREE_ROW_RIGHT: f32 = GRID * 3.0;

/// The room on either side of the hunk pill's text in the status line.
pub(super) const PILL_PADDING: f32 = GRID * 2.0;

/// The room on either side of the newer revision's text in the status line.
pub(super) const NOTICE_PADDING: f32 = GRID * 2.0;

/// A box of the status line's height that starts `left` into its row.
fn placed(left: f32) -> gpui::Div {
    h_flex().absolute().top_0().h_full().left(px(left))
}

/// The width of the bar at the left edge of the shown file's row in the files tree.
const TREE_EDGE: f32 = 3.0;

/// The bar at the left edge of the shown file's row in the files tree, in `color`.
fn tree_edge(color: gpui::Hsla) -> gpui::Div {
    div()
        .absolute()
        .left_0()
        .top_0()
        .h_full()
        .w(px(TREE_EDGE))
        .bg(color)
}

/// The pixels a tree row's name keeps spare, for its bounds snapping to device pixels at a
/// fractional scale: a name cut to the cells its row has never gets cut again at its end.
const NAME_SLACK: f32 = 2.0;

/// How a tree row lays out in cells `cell` pixels wide, rounded as it draws.
struct TreeMetrics {
    /// The marker's cell.
    marker: f32,
    /// The marker and the space after it, which lines a folder's children up under its name.
    marker_room: f32,
    /// One depth's indent, before rounding.
    indent: f32,
    /// The state column at the right.
    column: f32,
}

impl TreeMetrics {
    fn of(cell: f32) -> Self {
        Self {
            marker: cell.round(),
            marker_room: (cell * scroll::float(files::TREE_MARKER_CELLS)).round(),
            indent: cell * scroll::float(files::TREE_INDENT_CELLS),
            column: (cell * 1.75).round(),
        }
    }
}

/// The accent bar along a note's left edge.
const NOTE_ACCENT: f32 = 3.0;

/// A note's parts, as [`Annotation::Note`] has them, and how it moves with the code.
struct NoteRow {
    /// The row, by index into the rows.
    row: usize,
    text: Piece,
    tag: Option<Piece>,
    accent: review_ui::color::Hsla,
    background: review_ui::color::Hsla,
    pan: NotePan,
}

/// A move's, a collapsed unit's or a description's parts, as [`Annotation::Line`] has them,
/// and how it moves with the code.
struct LineRow {
    /// The row, by index into the rows.
    row: usize,
    text: Piece,
    hint: Option<Piece>,
    background: review_ui::color::Hsla,
    pan: NotePan,
}

/// gpui's default line height, as a multiple of the font size.
pub const LINE: f32 = 1.618;

/// The height of a bar holding one line of `text_size` text with a grid step above and below
/// it: the pane headers, the find bar and the settings panel's title, search and footer.
pub fn bar_height(text_size: f32) -> f32 {
    (text_size * LINE + GRID * 2.0).round()
}

/// The height of each bottom bar: one line of `text_size` text and half a step around it.
pub fn strip_height(text_size: f32) -> f32 {
    (text_size * LINE + GRID).round()
}

/// A bare one-line text field in `text_size` text and one line tall, instead of the
/// component's fixed sizes in rems, so it fits its bar at any font size.
pub fn text_field(
    state: &gpui::Entity<gpui_component::input::InputState>,
    text_size: f32,
) -> Input {
    let line = px((text_size * LINE).round());
    Input::new(state)
        .appearance(false)
        .text_size(px(text_size))
        .line_height(line)
        .py_0()
        .h(line)
}

/// The parts of a line of code, which a row across the width and a half of a pair arrange.
pub(super) struct CellParts {
    /// The line number.
    pub gutter: Div,
    /// The `+`, `−` or blank sign.
    pub sign: Div,
    /// The code with its highlights, kept where it paints selected.
    pub text: Div,
    /// The quiet `⏎` that stands for a blank changed line, so it never reads as an empty bar.
    pub blank: Option<Div>,
    /// The line's background, for changed lines in a style with line backgrounds.
    pub background: Option<Hsla>,
    /// The opaque color behind the line's text: its background over its row's band and the
    /// editor's background.
    pub behind: review_ui::color::Hsla,
    /// The text color, for changed lines in a style without syntax colors.
    pub text_color: Option<Hsla>,
    /// The changes the line shows, which decide its clip markers.
    pub changes: code::Changes,
}

/// A line's number in its file, with the change bar along the gutter's edge when there is one,
/// for code cells `width` pixels wide.
fn gutter(number: Piece, bar: Option<Hsla>, width: f32) -> Div {
    div()
        .w(px(super::measure::gutter(width)))
        .h_full()
        .flex_none()
        .relative()
        .flex()
        .items_center()
        .justify_end()
        .pr(px((width * 0.75).round()))
        .children(bar.map(|color| {
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .right(px(GRID * 0.5))
                .w(px(2.0))
                .bg(color)
        }))
        .text_color(to_gpui(number.color))
        .child(number.text)
}

/// The group a files tree's row is, so the inks in it change with the fill a pointer over it
/// shows.
const TREE_ROW: &str = "tree-row";

/// The room a file header lays out in; see [`ReviewApp::header_room`].
pub(super) struct HeaderRoom {
    /// The diff pane's width within its padding, with the window's text cell and gap.
    pub(super) room: Room,
    /// The `View pages` button at the second row's end, if it shows.
    pub(super) pages: Option<Pages>,
    /// What the button takes of the second row, its gap included.
    pub(super) reserved: f32,
}

/// A `View pages` button and the width it takes.
pub(super) struct Pages {
    pub(super) label: &'static str,
    pub(super) width: f32,
}

/// Receives the visible range from a list when it paints.
pub(super) struct RowCoverage(Rc<FrameCell<Range<usize>>>);

impl UniformListDecoration for RowCoverage {
    fn compute(
        &self,
        visible: Range<usize>,
        bounds: Bounds<Pixels>,
        _: Point<Pixels>,
        _: Pixels,
        _: usize,
        _: &mut Window,
        _: &mut App,
    ) -> AnyElement {
        let painted = Rc::clone(&self.0);
        canvas(
            |_, _, _| {},
            move |_, (), _, _| {
                if bounds.size.width > px(0.0) && bounds.size.height > px(0.0) {
                    painted.set(visible);
                }
            },
        )
        .into_any_element()
    }
}

impl ReviewApp {
    /// The palette of the look on screen, resolved again only when the look changes.
    pub(super) fn palette(&self) -> Palette {
        self.palettes.borrow_mut().palette(self, false)
    }

    /// A code row's gutter, where annotations put their fold arrow and before their text.
    fn gutter_width(&self) -> f32 {
        super::measure::gutter(self.sizes().code_cell())
    }

    /// A code row's gutter and sign column, which annotations indent their text past.
    fn code_columns(&self) -> f32 {
        self.gutter_width() + super::measure::sign(self.sizes().code_cell())
    }

    /// The frame at a row's left edge, `behind` the row's opaque background: the bar along a
    /// hunk's rows, across the bar's room in the selected hunk and a sliver of it in the others,
    /// short of the row's edge at the hunk's first and last rows, and the mark beside it.
    pub(super) fn frame_bar(
        &self,
        frame: Frame,
        behind: review_ui::color::Hsla,
        colors: &Palette,
    ) -> Div {
        let sizes = self.sizes();
        let inset = (sizes.row_height() * CAP_INSET).round();
        let bar = frame.bar(colors).map(|bar| {
            let (top, bottom) = match bar.cap {
                Cap::Only => (inset, inset),
                Cap::First => (inset, 0.0),
                Cap::Inner => (0.0, 0.0),
                Cap::Last => (0.0, inset),
            };
            div()
                .absolute()
                .left_0()
                .top(px(top))
                .bottom(px(bottom))
                .w(px((BAR * bar.share()).round()))
                .bg(to_gpui(bar.color))
        });
        let mark = frame.mark(colors).map(|mark| {
            div()
                .absolute()
                .left(px(measure::MARK))
                .top_0()
                .bottom_0()
                .right_0()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(sizes.code_size))
                .text_color(to_gpui(colors.readable(
                    paint::composite(behind.to_rgb(), mark.color).into(),
                    behind,
                )))
                .child(mark.text)
        });
        div()
            .w(px(measure::frame(sizes.code_cell())))
            .h_full()
            .flex_none()
            .relative()
            .children(bar)
            .children(mark)
    }

    /// The rows of the diff list, built on demand by the virtualized list.
    fn render_rows(&mut self, range: Range<usize>) -> Vec<AnyElement> {
        let colors = self.palette();
        let row_height = self.sizes().row_height();
        let rows: Vec<AnyElement> = range
            .filter_map(|index| {
                let row = self.rows.row_on_screen(index)?;
                let frame = code::frame(self, index, &row);
                let element = match &row.body {
                    Body::Code(cell) => self
                        .code_row(index, &row, cell, frame, &colors)
                        .h(px(row_height))
                        .into_any_element(),
                    Body::Pair(pair) => self.pair_row(index, &row, pair, frame, &colors),
                    Body::Note(note) => self
                        .annotation_row(index, &row, note, frame, &colors)
                        .h(px(row_height))
                        .into_any_element(),
                };
                Some(element)
            })
            .collect();
        if let Some(bench) = &mut self.bench {
            bench.built = bench.render_started.map(|started| started.elapsed());
        }
        rows
    }

    /// A line of code's parts, painted in `column` in its row's `frame`, on the frame's band, if
    /// any: the gutter, the sign, the highlighted text and the line's colors, every text in a
    /// color that reads on what it is drawn on; and the text's layout, for mapping the mouse to
    /// it.
    pub(super) fn code_cell(
        &self,
        index: usize,
        line: &Row,
        cell: &Cell,
        column: Column,
        frame: Frame,
        colors: &Palette,
    ) -> (CellParts, super::PaintedLine) {
        let band = frame.band(colors);
        let painted = code::code_cell(
            self,
            colors,
            At {
                row: index,
                line,
                column,
            },
            frame,
            cell,
        );
        let shown = cell.text.get(painted.shown.clone()).unwrap_or_default();
        // The line's own background lies over its hunk's band.
        let behind = super::pairs::line_background(colors, &[band, painted.background]);
        let readable = |piece: Piece| Piece {
            color: colors.readable(
                paint::composite(behind.to_rgb(), piece.color).into(),
                behind,
            ),
            ..piece
        };
        let ink = paint::Ink {
            foreground: painted.text_color.unwrap_or(colors.text),
            background: behind.to_rgb(),
        };
        let runs = ink::readable_runs(shown.len(), &painted.layers, ink, colors.background);
        let (styled, line) = ink::code(shown, runs);
        let code_cell = self.sizes().code_cell();
        let layout = super::PaintedLine {
            layout: styled.layout().clone(),
            width_probe: self.rows.wrapped.is_none().then(|| {
                let cells = match column {
                    Column::Whole => self.rows.widest_code.unwrap_or_default(),
                    Column::Left | Column::Right => self.rows.widest_half,
                };
                self.code_widths
                    .probe(column, scroll::float(cells) * code_cell)
            }),
            line: Rc::clone(&line),
        };
        let selected = self
            .selection()
            .map(|selection| SelectedText { selection, column });
        let text = super::select::selected_code(
            styled,
            &line,
            &painted.selected,
            selected,
            &self.selected_regions,
        );
        let blank = painted.blank.map(|blank| {
            let blank = readable(blank);
            div().text_color(to_gpui(blank.color)).child(blank.text)
        });
        let (number, sign) = (readable(painted.number), readable(painted.sign));
        let parts = CellParts {
            gutter: gutter(number, painted.bar.map(to_gpui), code_cell),
            sign: div()
                .w(px(super::measure::sign(code_cell)))
                .flex_none()
                .text_color(to_gpui(sign.color))
                .child(sign.text),
            text,
            blank,
            background: painted.background.map(to_gpui),
            behind,
            text_color: painted.text_color.map(to_gpui),
            changes: painted.changes,
        };
        (parts, layout)
    }

    /// A line of code across the width: the gutter, the sign and the text, on the line's
    /// background.
    fn code_row(
        &self,
        index: usize,
        line: &Row,
        cell: &Cell,
        frame: Frame,
        colors: &Palette,
    ) -> Div {
        let (parts, layout) = self.code_cell(index, line, cell, Column::Whole, frame, colors);
        let painted = layout.clone();
        self.painted
            .borrow_mut()
            .insert((Pane::Diff, Column::Whole, index), layout);
        let behind = parts.behind;
        // Exactly the list's width, however long the line: the code pans inside it, and the
        // clip marker sits at the list's right edge rather than past the line's end.
        h_flex()
            .w_full()
            .whitespace_nowrap()
            .when_some(frame.band(colors).map(to_gpui), gpui::Styled::bg)
            .when_some(parts.background, gpui::Styled::bg)
            .when_some(parts.text_color, gpui::Styled::text_color)
            .child(self.frame_bar(frame, behind, colors))
            .child(parts.gutter)
            .child(parts.sign)
            .child(self.shifted(
                h_flex().child(parts.text).children(parts.blank),
                painted,
                parts.changes,
                behind,
                Column::Whole,
            ))
    }

    /// One of our own rows: a hunk header, a gap, a note, a move or a description, on the
    /// annotation band, in the window's font size, without a gutter.
    fn annotation_row(
        &self,
        index: usize,
        row: &Row,
        note: &Note,
        frame: Frame,
        colors: &Palette,
    ) -> Stateful<Div> {
        let small = self.sizes().ui_size();
        // Exactly the list's width, as a code row is, so a row's text that runs past it is
        // clipped and marked inside the row rather than widening it past the list.
        let base = div()
            .id(("row", index))
            .w_full()
            .whitespace_nowrap()
            .text_size(px(small))
            .flex()
            .items_center();
        let shown = paint::annotation::annotation(self, colors, row, note);
        let width = f32::from(self.lists.handles.diff.viewport_bounds().size.width);
        let pan = paint::annotation::note_pan(self, width, self.reach(&shown));
        // The row its text is selected and copied by.
        let at = row.piece.row;
        match shown {
            Annotation::Spacer => base,
            // A file's path, flush with the file header's path above the diff.
            Annotation::File { path, background } => {
                let whole = path.text.clone();
                let path = self.value_piece(Pane::Diff, at, ink::shown_text(path), Some(&whole));
                base.bg(to_gpui(background)).child(path.px(px(GRID * 3.0)))
            }
            Annotation::Gap {
                label,
                rule,
                indent,
            } => {
                // The rule starts at the indentation of the code it stands for, in the code's
                // monospace cells, and its label, in the window's font, after its lead.
                let cell = self.sizes().code_cell();
                let label_width =
                    scroll::float(display_width(&label.text)) * self.sizes().ui_cell();
                let columns = measure::frame(cell) + self.code_columns();
                let room = (width - columns - GRID * 10.0 - label_width) / cell;
                let indent = paint::annotation::gap_indent(indent, self.diff_text().offset(), room);
                // A press on it reaches the model through the pane's own handler, as one on
                // any row does.
                base.cursor_pointer()
                    .child(self.frame_bar(frame, colors.background, colors))
                    .child(div().w(px(self.code_columns())).flex_none())
                    .child(
                        self.noted(
                            h_flex()
                                .flex_1()
                                .child(div().w(px(indent * cell)).flex_none())
                                .child(div().w(px(GRID * 6.0)).h(px(1.0)).bg(to_gpui(rule)))
                                .child(self.note_piece(at, label).px(px(GRID * 2.0)))
                                .child(div().flex_1().h(px(1.0)).bg(to_gpui(rule))),
                            pan,
                            colors.background,
                            colors,
                        ),
                    )
                    .hover(|row| row.bg(to_gpui(colors.band)))
            }
            Annotation::Header(header) => self.hunk_header(at, header, frame, pan, base, colors),
            Annotation::Note {
                text,
                tag,
                accent,
                background,
            } => self.note_row(
                base,
                frame,
                NoteRow {
                    row: at,
                    text,
                    tag,
                    accent,
                    background,
                    pan,
                },
                colors,
            ),
            Annotation::Line {
                text,
                hint,
                background,
            } => self.line_row(
                base,
                frame,
                LineRow {
                    row: at,
                    text,
                    hint,
                    background,
                    pan,
                },
                colors,
            ),
        }
    }

    /// The pixels one of the tool's own rows takes from where code starts, unmoved: what its
    /// elements take, which is what moves it with the code. A hunk header's outer scopes make
    /// way first, so they count for nothing.
    fn reach(&self, shown: &Annotation) -> f32 {
        let cell = self.sizes().ui_cell();
        let cells = |piece: &Piece| scroll::float(display_width(&piece.text)) * cell;
        // Each part after the first, with the padding before it.
        let padded = |piece: Option<&Piece>| piece.map_or(0.0, |piece| GRID * 3.0 + cells(piece));
        match shown {
            Annotation::Spacer | Annotation::File { .. } => 0.0,
            // Its lead and its label, with the space around it; its indentation gives way
            // first.
            Annotation::Gap { label, .. } => GRID * 10.0 + cells(label),
            Annotation::Header(header) => {
                let HunkHeader {
                    scope,
                    tag,
                    location,
                    ..
                } = header;
                // The innermost scope, then the location and the tag, each an aside after the
                // tag's gap.
                let mut width = scope.as_ref().map_or(0.0, |scope| cells(&scope.inner));
                for aside in [location, tag].into_iter().flatten() {
                    if width > 0.0 {
                        width += self.tag_gap();
                    }
                    width += cells(aside);
                }
                width
            }
            // The note's area starts after its accent bar, which takes the sign's place.
            Annotation::Note { text, tag, .. } => {
                let sign = measure::sign(self.sizes().code_cell());
                NOTE_ACCENT - sign + GRID * 3.0 + cells(text) + padded(tag.as_ref())
            }
            Annotation::Line { text, hint, .. } => cells(text) + padded(hint.as_ref()),
        }
    }

    /// A note's row on `base`: its accent bar, its text and its tag after it.
    fn note_row(
        &self,
        base: Stateful<Div>,
        frame: Frame,
        note: NoteRow,
        colors: &Palette,
    ) -> Stateful<Div> {
        let NoteRow {
            row,
            text,
            tag,
            accent,
            background,
            pan,
        } = note;
        let behind = super::pairs::line_background(colors, &[Some(background)]);
        base.bg(to_gpui(background))
            .child(self.frame_bar(frame, behind, colors))
            .child(div().w(px(self.gutter_width())).flex_none())
            .child(
                div()
                    .w(px(NOTE_ACCENT))
                    .h_full()
                    .flex_none()
                    .bg(to_gpui(accent)),
            )
            .child(
                self.noted(
                    h_flex()
                        .child(self.note_piece(row, text).pl(px(GRID * 3.0)))
                        .children(tag.map(|tag| self.note_piece(row, tag).pl(px(GRID * 3.0)))),
                    pan,
                    behind,
                    colors,
                ),
            )
    }

    /// A move's, a collapsed unit's or a description's row on `base`: its line, and what Enter
    /// does on it after it.
    fn line_row(
        &self,
        base: Stateful<Div>,
        frame: Frame,
        line: LineRow,
        colors: &Palette,
    ) -> Stateful<Div> {
        let LineRow {
            row,
            text,
            hint,
            background,
            pan,
        } = line;
        let behind = super::pairs::line_background(colors, &[Some(background)]);
        base.bg(to_gpui(background))
            .child(self.frame_bar(frame, behind, colors))
            .child(div().w(px(self.code_columns())).flex_none())
            .child(
                self.noted(
                    h_flex()
                        .child(self.note_piece(row, text))
                        .children(hint.map(|hint| self.note_piece(row, hint).pl(px(GRID * 3.0)))),
                    pan,
                    behind,
                    colors,
                ),
            )
    }

    /// The space before a hunk header's tag, which sets it apart as an aside.
    fn tag_gap(&self) -> f32 {
        (self.sizes().ui_cell() * f32::from(annotation::TAG_GAP_CELLS)).round()
    }

    /// A hunk's header: one quiet line with its state glyph, the scopes around it, where it is
    /// when its code is folded away or no scope names it, and what kind of change it is.
    ///
    /// It is a band, tinted by the hunk's review state and solid when selected; the location
    /// and the tag are asides on the band itself, so the band stays whole.
    fn hunk_header(
        &self,
        row: usize,
        header: HunkHeader,
        frame: Frame,
        pan: NotePan,
        base: Stateful<Div>,
        colors: &Palette,
    ) -> Stateful<Div> {
        let HunkHeader {
            background,
            glyph,
            scope,
            tag,
            location,
        } = header;
        let behind = super::pairs::line_background(colors, &[Some(background)]);
        let tag_gap = self.tag_gap();
        let mut first = scope.is_none();
        let mut asides = Vec::new();
        for aside in [location, tag].into_iter().flatten() {
            asides.push(
                self.note_piece(row, aside)
                    .when(!first, |aside| aside.ml(px(tag_gap)))
                    .flex_none(),
            );
            first = false;
        }
        let content = h_flex()
            .min_w_0()
            .children(scope.map(|scope| self.scope_title(row, scope)))
            .children(asides);
        base.bg(to_gpui(background))
            .child(self.frame_bar(frame, behind, colors))
            .child(div().w(px(self.gutter_width())).flex_none())
            .child(
                div()
                    .w(px(self.code_columns() - self.gutter_width()))
                    .flex_none()
                    .text_color(to_gpui(glyph.color))
                    .child(glyph.text),
            )
            .child(self.noted(content, pan, behind, colors))
    }

    /// The files pane: the review's progress, the filter while one narrows the tree, and the
    /// tree. The window's title names the review, so the pane has no header of its own.
    fn render_sidebar(&self, width: f32, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = self.palette();
        let filter = files::filter_line(self, &colors);
        let [files_line, hunks_line] = files::progress_lines(
            self,
            &colors,
            Room {
                budget: width - GRID * 6.0,
                cell: self.sizes().ui_cell(),
                gap: GRID * 2.0,
            },
        );
        let count = self.visible_tree().len();
        v_flex()
            .w(px(width))
            .h_full()
            .flex_none()
            .bg(to_gpui(colors.surface))
            .child(
                v_flex()
                    .flex_none()
                    .px(px(GRID * 3.0))
                    .py(px(GRID * 2.0))
                    .gap(px(GRID))
                    .border_b_1()
                    .border_color(to_gpui(colors.hairline))
                    .on_mouse_down(MouseButton::Left, Self::press_on(Pane::Files, cx))
                    .children([files_line, hunks_line].into_iter().enumerate().map(
                        |(row, line)| {
                            progress_line(line, |piece| self.around_piece(Pane::Files, row, piece))
                                .child(self.around_row(Pane::Files, row))
                        },
                    )),
            )
            .children(filter.map(|filter| {
                h_flex()
                    .h(px(self.sizes().bar()))
                    .flex_none()
                    .px(px(GRID * 3.0))
                    .gap(px(GRID * 2.0))
                    .whitespace_nowrap()
                    .border_b_1()
                    .border_color(to_gpui(colors.hairline))
                    .on_mouse_down(MouseButton::Left, Self::press_on(Pane::Files, cx))
                    .child(self.around_row(Pane::Files, 2))
                    .child(
                        self.around_piece(Pane::Files, 2, filter.query)
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    )
                    .child(self.around_piece(Pane::Files, 2, filter.count).flex_none())
            }))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .on_mouse_down(MouseButton::Left, Self::press_on(Pane::Tree, cx))
                    .child(scroll::wheel_layer(cx.entity().downgrade(), List::Tree))
                    .child(
                        uniform_list(
                            "tree",
                            count,
                            cx.processor(move |this, range: Range<usize>, _, _| {
                                this.render_tree_rows(range, width)
                            }),
                        )
                        .track_scroll(&self.lists.handles.tree)
                        .size_full(),
                    )
                    .child(Scrollbar::vertical(&self.lists.tree_bar).mode(ScrollbarMode::Always)),
            )
    }

    /// The visible tree rows in `range`, as lazygit draws its file tree: the indent, one
    /// marker cell (a folder's arrow or a file's change kind), a cell of space and the name
    /// colored by review state, with one state glyph at the right.
    fn render_tree_rows(&mut self, range: Range<usize>, width: f32) -> Vec<AnyElement> {
        let colors = self.palette();
        let row_height = self.sizes().row_height();
        let cell = self.sizes().ui_cell();
        let TreeMetrics {
            marker,
            marker_room,
            indent,
            column,
        } = TreeMetrics::of(cell);
        range
            .filter_map(|position| {
                let row = files::tree_row(self, &colors, position)?;
                // A row under the pointer shows the hover fill, its inks made to read on it too,
                // and on the selection's tint where the selection paints over it.
                let hovered = |piece: &Piece| {
                    let hover = colors.hover.to_rgb();
                    let color = paint::composite(hover, piece.color).into();
                    let ink = colors.legible(color, hover.into());
                    to_gpui(self.selected_ink(Pane::Tree, position, ink))
                };
                let (marker_hover, name_hover, glyph_hover) = (
                    hovered(&row.marker),
                    hovered(&row.name),
                    hovered(&row.glyph),
                );
                let index = row.index;
                // Only a row without a fill of its own takes the hover's fill and inks.
                let plain = row.background.is_none();
                let left = TREE_ROW_LEFT + (scroll::float(row.depth) * indent).round();
                // The name cut in its middle to the whole cells it has, so its end shows too, as
                // a file's extension or a folder chain's deepest folder.
                let room = width - left - marker_room - column - TREE_ROW_RIGHT - NAME_SLACK;
                let name =
                    paint::display::ellipsize_middle(&row.name.text, scroll::whole(room / cell));
                Some(
                    h_flex()
                        .id(("tree-node", index))
                        .h(px(row_height))
                        .w_full()
                        .pr(px(TREE_ROW_RIGHT))
                        .pl(px(left))
                        .cursor_pointer()
                        .group(TREE_ROW)
                        .when_some(row.background.map(to_gpui), gpui::Styled::bg)
                        // A row with its own fill keeps it under the pointer.
                        .when(plain, |row| {
                            row.hover(|hovered| hovered.bg(to_gpui(colors.hover)))
                        })
                        .relative()
                        .children(row.edge.map(|edge| tree_edge(to_gpui(edge))))
                        .child(self.around_row(Pane::Tree, position))
                        .child(
                            div().w(px(marker_room)).flex_none().child(
                                self.around_piece(Pane::Tree, position, row.marker)
                                    .when(plain, |marker| {
                                        marker.group_hover(TREE_ROW, move |hover| {
                                            hover.text_color(marker_hover)
                                        })
                                    })
                                    .w(px(marker)),
                            ),
                        )
                        .child(
                            self.value_piece(
                                Pane::Tree,
                                position,
                                Piece {
                                    text: name,
                                    ..row.name
                                },
                                Some(&row.whole_name),
                            )
                            .when(plain, |name| {
                                name.group_hover(TREE_ROW, move |hover| {
                                    hover.text_color(name_hover)
                                })
                            })
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .when(row.struck, gpui::Styled::line_through),
                        )
                        .child(
                            self.around_piece(Pane::Tree, position, row.glyph)
                                .when(plain, |glyph| {
                                    glyph.group_hover(TREE_ROW, move |hover| {
                                        hover.text_color(glyph_hover)
                                    })
                                })
                                .w(px(column))
                                .flex_none()
                                .text_center(),
                        )
                        .into_any_element(),
                )
            })
            .collect()
    }

    /// The files pane's width that fits the tree's widest row with its name whole, in the
    /// metrics [`Self::render_tree_rows`] draws it with, at the files pane's cell; see
    /// [`ReviewApp::sidebar_cell`].
    pub(super) fn tree_fit(&self) -> f32 {
        let cell = self.sidebar_cell();
        let TreeMetrics {
            marker_room,
            column,
            ..
        } = TreeMetrics::of(cell);
        // The indent and the name in whole cells, the marker's room and the state column as
        // rounded, half a pixel for the rounded indent and the name's slack; rounded up.
        let cells = self.tree_cells().saturating_sub(files::TREE_MARKER_CELLS);
        let width =
            TREE_ROW_LEFT + TREE_ROW_RIGHT + marker_room + column + scroll::float(cells) * cell;
        (width + 0.5 + NAME_SLACK).ceil()
    }

    /// The divider between the files and the diff: a hairline with a wider grip.
    fn render_divider(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = self.palette();
        let active = self.resizing == Some(super::select::Edge::Divider);
        let accent = to_gpui(colors.accent);
        div()
            .id("sidebar-divider")
            .group("sidebar-divider")
            .relative()
            .flex_none()
            .w(px(GRID + 1.0))
            .h_full()
            .bg(to_gpui(colors.surface))
            .cursor(gpui::CursorStyle::ResizeLeftRight)
            .child(self.regions.mark("sidebar-divider", "ew-resize"))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right_0()
                    .w(px(1.0))
                    .bg(if active {
                        accent
                    } else {
                        to_gpui(colors.hairline)
                    })
                    .group_hover("sidebar-divider", |line| line.bg(accent)),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.press_divider(event.click_count, window, cx);
                }),
            )
    }

    /// The room the file header lays out in, and the `View pages` button its second row ends
    /// with while a changed PDF's text shows, from where its pages open in the viewer as `P`
    /// opens them.
    pub(super) fn header_room(&self) -> HeaderRoom {
        let cell = self.sizes().ui_cell();
        let gap = GRID * 3.0;
        let pages = (self.shows_pdf() && !self.viewing_pages()).then(|| Pages {
            label: "View pages",
            width: super::pages::view_pages_width("View pages", cell),
        });
        HeaderRoom {
            // The diff pane's width within its padding.
            room: Room {
                budget: self.diff_width - GRID * 6.0,
                cell,
                gap,
            },
            reserved: pages.as_ref().map_or(0.0, |pages| pages.width + gap),
            pages,
        }
    }

    /// The width `piece` takes where [`Self::fitted_piece`] draws it: as the review shows its
    /// text, in the window's font at the piece's weight and slant and at the window's text size,
    /// as gpui shapes it, a fallback font's glyphs included, and rounds up a text element's
    /// width. review-ui fits the file header's second row and the status line by it, so they fit
    /// as they draw.
    pub(super) fn text_width<'w>(&self, window: &'w Window) -> impl Fn(&Piece) -> f32 + use<'w> {
        let base = self.fonts.code.clone();
        let size = px(self.sizes().ui_size());
        move |piece| {
            let piece = ink::shown_text(piece.clone());
            let text = piece.text.as_str();
            let run = TextRun {
                len: text.len(),
                font: ink::font(&base, &piece),
                color: Hsla::default(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let line = window.text_system().layout_line(text, size, &[run], None);
            f32::from(line.width.ceil())
        }
    }

    /// `piece` of a row review-ui fitted by [`Self::text_width`], as text of row `row` of `pane`:
    /// as the review shows it, laid out as [`Self::around_piece`] lays out a piece.
    fn fitted_piece(&self, pane: Pane, row: usize, piece: Piece) -> Div {
        self.around_piece(pane, row, ink::shown_text(piece))
    }

    /// The selected file's header: on its first row its change kind, path and progress, and
    /// on its second the selected hunk's scopes under the path and its status at the right,
    /// with a changed PDF's `View pages` button at its end, so the button never takes the
    /// path's room.
    fn render_file_header(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let colors = self.palette();
        let HeaderRoom {
            room,
            pages,
            reserved,
        } = self.header_room();
        let Room { cell, gap, .. } = room;
        let bar = self.sizes().bar();
        let piece = |row, piece| self.around_piece(Pane::Header, row, piece);
        let path = |piece, whole| self.value_piece(Pane::Header, 0, piece, Some(whole));
        let row = |index| {
            h_flex()
                .flex_1()
                .min_h_0()
                .px(px(GRID * 3.0))
                .gap(px(gap))
                .whitespace_nowrap()
                .child(self.around_row(Pane::Header, index))
        };
        // The rows share the header's height, its bottom border included, as bars do.
        let header = v_flex()
            .flex_none()
            .h(px(bar * f32::from(header::FILE_HEADER_ROWS)))
            .border_b_1()
            .border_color(to_gpui(colors.hairline))
            .on_mouse_down(MouseButton::Left, Self::press_on(Pane::Header, cx));
        let width = self.text_width(window);
        let Some(file) = header::file_header(self, &colors, room, GRID * 2.0, reserved, width)
        else {
            return header
                .child(row(0).child(piece(0, Piece::new(header::no_file(self), colors.faint))))
                .child(row(1));
        };
        let first = row(0)
            .children(file.kind.as_ref().map(|kind| piece(0, kind.clone())))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        // Cut from its start, it keeps against the name.
                        path(ink::shown_text(file.dir), &file.path)
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis_start()
                            .text_right(),
                    )
                    .child(
                        path(ink::shown_text(file.name), &file.path)
                            .flex_shrink_0()
                            .max_w_full()
                            .truncate(),
                    ),
            )
            .children(file.lines.map(|lines| piece(0, lines)))
            .when_some(file.counts, |line, [added, removed]| {
                line.child(piece(0, added)).child(piece(0, removed))
            })
            .when_some(file.meter, |line, meter| {
                line.child(progress_meter(meter, cell, |part| piece(0, part)))
            });
        // The second row starts where the path does.
        let indent = if file.kind.is_some() { cell + gap } else { 0.0 };
        // The model fitted the second row: the scopes from under the path, then the status
        // ending a gap before the button. Its pieces sit side by side without the rows' gaps,
        // so nothing takes room the model did not count.
        let pieces = |pieces: Vec<Piece>| {
            pieces
                .into_iter()
                .map(|part| self.fitted_piece(Pane::Header, 1, part).flex_none())
        };
        let second = h_flex()
            .flex_1()
            .min_h_0()
            .pl(px(GRID * 3.0 + indent))
            .pr(px(GRID * 3.0))
            .whitespace_nowrap()
            .child(self.around_row(Pane::Header, 1))
            .children(pieces(file.context))
            .child(div().flex_1())
            .children(pieces(file.status))
            .children(pages.map(|Pages { label, width }| {
                super::pages::view_pages_button(label, &colors, cx)
                    .flex_none()
                    .w(px(width))
                    .ml(px(gap))
            }));
        header
            .bg(to_gpui(colors.surface))
            .child(first)
            .child(second)
    }

    /// The diff list of the selected file, with its scrollbars, or a loading or empty state.
    fn render_diff(
        &self,
        coverage: RowCoverage,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let colors = self.palette();
        let row_height = self.sizes().row_height();
        // The list never scrolls sideways: rows move their code by the diff's text offset
        // instead, so gutters and the tool's own rows stay put; see `pairs`.
        // The list runs on past the diff's end by blank rows the model scrolls through.
        let list = uniform_list(
            "rows",
            self.scroll_rows(List::Diff),
            cx.processor(|this, range, _, _| this.render_rows(range)),
        )
        .track_scroll(&self.lists.handles.diff)
        .with_decoration(coverage)
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::FitList)
        .size_full();
        let empty = header::diff_state(self, &colors).map(|card| state_card(card, &colors));
        let clip_probe = self.clip_frames.as_ref().map(|frames| {
            let frames = Rc::clone(frames);
            canvas(
                |_, _, _| {},
                move |bounds, (), _, _| frames.finish(bounds.size.width),
            )
            .absolute()
            .inset_0()
        });
        h_flex()
            .id("list-area")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(to_gpui(colors.background))
            .text_size(px(self.code_size))
            .line_height(px(row_height))
            .child(scroll::wheel_layer(cx.entity().downgrade(), List::Diff))
            .child(
                div()
                    .id("diff-code")
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .cursor_text()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event, window, cx| {
                            this.mouse_down(Pane::Diff, None, event, window, cx);
                        }),
                    )
                    .child(list)
                    .children(clip_probe)
                    .child(Scrollbar::horizontal(&self.lists.text_bar)),
            )
            .child(
                div()
                    .id("diff-scrollbar")
                    .relative()
                    .flex_none()
                    .h_full()
                    .w(Scrollbar::width())
                    // The scrollbar treats any press on the thumb as the beginning of a drag.
                    .capture_any_mouse_down(|event, _, cx| {
                        if event.button != MouseButton::Left {
                            cx.stop_propagation();
                        }
                    })
                    .children(
                        self.startup
                            .qa
                            .then(|| self.regions.mark("diff-scrollbar", "default")),
                    )
                    .child(ruler(code::ruler(self, &colors)))
                    .child(
                        Scrollbar::vertical(&self.lists.diff_bar)
                            .viewport_from_layout()
                            .styles(|styles| styles.track(|track| track.width(Scrollbar::width())))
                            .mode(ScrollbarMode::Always),
                    ),
            )
            .children(empty.map(|card| {
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(card)
            }))
    }

    /// The buffer: the whole file with change markers in the gutter, the cursor line, find
    /// matches and the selection.
    fn render_buffer(
        &self,
        coverage: RowCoverage,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let colors = self.palette();
        let row_height = self.sizes().row_height();
        let (Some(lines), Some(buffer_header)) = (
            BufferLines::of(self, colors),
            header::buffer_header(self, &colors),
        ) else {
            return div().into_any_element();
        };
        let header = self.render_buffer_header(buffer_header, &colors, cx);
        let list = self.render_buffer_lines(lines, &colors, coverage);
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(header)
            .child(
                div()
                    .id("buffer-area")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .bg(to_gpui(colors.background))
                    .text_size(px(self.code_size))
                    .line_height(px(row_height))
                    .cursor_text()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event, window, cx| {
                            this.mouse_down(Pane::Source, None, event, window, cx);
                        }),
                    )
                    .child(scroll::wheel_layer(cx.entity().downgrade(), List::Buffer))
                    .child(list)
                    .child(Scrollbar::vertical(&self.lists.buffer_bar).mode(ScrollbarMode::Always))
                    .child(Scrollbar::horizontal(&self.lists.buffer_text_bar)),
            )
            .into_any_element()
    }

    /// The buffer's lines: each line's change marker, its number, and its code panned by the
    /// buffer's own offset, with a marker where the code runs past the right edge.
    fn render_buffer_lines(
        &self,
        lines: BufferLines,
        colors: &Palette,
        coverage: RowCoverage,
    ) -> impl IntoElement + use<> {
        let colors = *colors;
        let row_height = self.sizes().row_height();
        let text = Arc::clone(lines.text());
        let painted = Rc::clone(&self.painted);
        let regions = Rc::clone(&self.selected_regions);
        let selection = self.selection().map(|selection| SelectedText {
            selection,
            column: Column::Whole,
        });
        // The line numbers' column holds the last line's number, four digits at least, and a
        // cell of room.
        let code_cell = self.sizes().code_cell();
        let number_width = super::measure::buffer_numbers(code_cell, text.lines.len());
        let number_pad = code_cell.round();
        // The code moves by the buffer's own offset, past the markers and numbers that stay.
        let pan = self.buffer_text.offset();
        let offset = scroll::narrow(pan * f64::from(code_cell));
        // Before the list's first layout there is no room to measure.
        let room = Some(self.buffer_room()).filter(|&room| room > 0.0);
        uniform_list("buffer", text.lines.len(), move |range, _, _| {
            range
                .filter_map(|index| {
                    let content = text.lines.get(index)?;
                    let line = lines.line(index)?;
                    let behind = super::pairs::line_background(&colors, &[line.background]);
                    let ink = paint::Ink {
                        foreground: colors.text,
                        background: behind.to_rgb(),
                    };
                    let runs =
                        ink::readable_runs(content.len(), &line.layers, ink, colors.background);
                    // The marker and the number read on the line's background, as a diff's do.
                    let readable =
                        |color: review_ui::color::Hsla| to_gpui(colors.readable(color, behind));
                    let (added, removed) =
                        (readable(colors.added_sign), readable(colors.removed_sign));
                    let number = readable(line.number.color);
                    let (styled, shown) = ink::code(content, runs);
                    painted.borrow_mut().insert(
                        (Pane::Source, Column::Whole, index),
                        super::PaintedLine {
                            layout: styled.layout().clone(),
                            width_probe: None,
                            line: Rc::clone(&shown),
                        },
                    );
                    let styled = super::select::selected_code(
                        styled,
                        &shown,
                        &line.selected,
                        selection,
                        &regions,
                    );
                    let cut =
                        room.is_some_and(|room| code::clipped(display_width(content), pan, room));
                    let clips = code::Clips {
                        left: None,
                        right: cut.then(|| code::ClipMark::quiet(&colors)),
                    };
                    Some(
                        // Exactly the list's width, as a diff's code row is.
                        h_flex()
                            .h(px(row_height))
                            .w_full()
                            .whitespace_nowrap()
                            .when_some(line.background.map(to_gpui), gpui::Styled::bg)
                            .child(
                                div()
                                    .w(px(3.0))
                                    .h_full()
                                    .flex_none()
                                    .when(matches!(line.marker, Some(Marker::Added(_))), |bar| {
                                        bar.bg(added)
                                    })
                                    .when(matches!(line.marker, Some(Marker::Removed(_))), |bar| {
                                        bar.border_t_2().border_color(removed)
                                    }),
                            )
                            .child(
                                div()
                                    .w(px(number_width))
                                    .flex_none()
                                    .pr(px(number_pad))
                                    .text_right()
                                    .text_color(number)
                                    .child(line.number.text),
                            )
                            .child(super::pairs::before_markers(
                                div().relative().flex_1().min_w_0().h_full(),
                                h_flex().ml(px(-offset)).child(styled),
                                if cut { code_cell.round() } else { 0.0 },
                                [behind, colors.background],
                                code_cell,
                                Rc::clone(&regions),
                                move |_, _| clips,
                            ))
                            .into_any_element(),
                    )
                })
                .collect()
        })
        .with_decoration(coverage)
        .track_scroll(&self.lists.handles.buffer)
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::FitList)
        .size_full()
    }

    /// The buffer's header: the file and the scopes around the cursor, where the text comes
    /// from, and the cursor's place.
    fn render_buffer_header(
        &self,
        header: header::BufferHeader,
        colors: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let piece = |piece| self.around_piece(Pane::Header, 0, piece);
        h_flex()
            .h(px(self.sizes().bar()))
            .flex_none()
            .px(px(GRID * 3.0))
            .gap(px(GRID * 3.0))
            .whitespace_nowrap()
            .bg(to_gpui(colors.surface))
            .border_b_1()
            .border_color(to_gpui(colors.hairline))
            .on_mouse_down(MouseButton::Left, Self::press_on(Pane::Header, cx))
            .child(self.around_row(Pane::Header, 0))
            .child(
                h_flex()
                    .min_w_0()
                    .child(
                        self.value_piece(
                            Pane::Header,
                            0,
                            header.title.clone(),
                            Some(&header.title.text),
                        )
                        .flex_shrink_0()
                        .max_w_full()
                        .truncate(),
                    )
                    .children(header.scope.map(|scope| piece(scope).min_w_0().truncate())),
            )
            .child(piece(header.origin).flex_1().min_w_0().truncate())
            .child(piece(header.cursor).flex_none())
    }

    /// The `/` bar of the current mode, outside the modes' key context so typing never
    /// triggers their keys: the tree's filter, or the diff's or the buffer's find.
    fn render_find_bar(&self) -> Option<impl IntoElement + use<>> {
        let colors = self.palette();
        let bar = bars::find_bar(self, &colors)?;
        let input = self.input(bar.field)?.clone();
        Some({
            h_flex()
                .h(px(self.sizes().bar()))
                .flex_none()
                .px(px(GRID * 3.0))
                .gap(px(GRID * 2.0))
                .whitespace_nowrap()
                .bg(to_gpui(colors.surface))
                .border_b_1()
                .border_color(to_gpui(colors.hairline))
                .child(ink::piece(bar.slash).flex_none())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(text_field(&input, self.sizes().ui_size())),
                )
                .child(ink::piece(bar.count).flex_none())
        })
    }

    /// The lower bottom bar as it fits the window: the version and which revision shows and
    /// how fresh it is, and the hints that fit, in rank order.
    fn bottom_bar(&self, window: &Window, colors: &Palette) -> bars::BottomBar {
        let cell = self.sizes().ui_cell();
        let cells = |text: &str| scroll::float(display_width(text)) * cell;
        let width = f32::from(window.viewport_size().width);
        // The padding, the target's reserved width and the divider; a little slack covers
        // glyphs a fallback font draws wider.
        let reserved = GRID * 6.0 + GRID * 4.0 * 2.0 + 1.0 + (cell * 30.0).min(GRID * 120.0);
        bars::bottom_bar(
            self,
            colors,
            SystemTime::now(),
            BarRoom {
                // Three cells of slack cover glyphs a fallback font draws wider, as the hints
                // keep some.
                row: width - GRID * 6.0 - cell * 3.0,
                hints: (width - reserved) * 0.97,
                // The divider, and the row's gap on either side of it.
                divider: GRID * 4.0 * 2.0 + 1.0,
                inner_gap: GRID * 1.5,
                gap: GRID * 4.0,
            },
            cells,
        )
    }

    /// Where the code view starts in a window as wide as `window`: past the files pane and its
    /// divider while they show.
    fn code_left(&self, window: &Window) -> f32 {
        let width = f32::from(window.viewport_size().width);
        width - self.diff_width_in(width)
    }

    /// The status line's room in a window as wide as `window`: from the code view's left edge
    /// to the row's padding at its right end.
    pub(super) fn status_room(&self, window: &Window) -> StatusRoom {
        let width = f32::from(window.viewport_size().width);
        StatusRoom {
            budget: width - self.code_left(window) - GRID * 3.0,
            gap: GRID * 4.0,
            pill: PILL_PADDING * 2.0,
            notice: NOTICE_PADDING * 2.0,
        }
    }

    /// The status line, fitted by review-ui to its room, its text measured as it draws; see
    /// [`Self::status_room`].
    pub(super) fn status_line(&self, window: &Window, colors: &Palette) -> bars::Status {
        let room = self.status_room(window);
        bars::status(self, colors, Instant::now(), room, self.text_width(window))
    }

    /// The bottom bars: the status line, with the selected hunk's place at the code view's
    /// bottom-left corner and the status at its right end, then the version and which revision
    /// shows and how fresh it is at the left and the keys of this mode at the right, `? keys`
    /// last at the edge.
    fn render_bars(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = self.palette();
        let small = self.sizes().ui_size();
        let bars::BottomBar { label, hints } = self.bottom_bar(window, &colors);
        let code_left = self.code_left(window);
        let status = self.status_line(window, &colors);
        let divided = !hints.is_empty();
        let last = label.len().saturating_sub(1);
        let piece = |row, piece| self.around_piece(Pane::Bars, row, piece);
        let fitted = |piece| self.fitted_piece(Pane::Bars, 0, piece);
        v_flex()
            .flex_none()
            .text_size(px(small))
            .on_mouse_down(MouseButton::Left, Self::press_on(Pane::Bars, cx))
            .child(
                // Every piece at the place review-ui fitted it to, from the code view's left
                // edge; under the files pane the row is empty.
                div()
                    .relative()
                    .h(px(self.sizes().strip()))
                    .whitespace_nowrap()
                    .bg(to_gpui(status.background))
                    .border_t_1()
                    .border_color(to_gpui(colors.hairline))
                    .child(self.around_row(Pane::Bars, 0))
                    .children(status.pill.map(|pill| {
                        placed(code_left).child(
                            h_flex()
                                .h(relative(0.72))
                                .px(px(PILL_PADDING))
                                .rounded(px(GRID * 2.0))
                                .bg(to_gpui(pill.fill))
                                .child(fitted(Piece::new(pill.text, pill.ink))),
                        )
                    }))
                    .child(
                        placed(code_left + status.text_at)
                            .children(status.text.into_iter().map(fitted)),
                    )
                    .children(status.newer.map(|newer| {
                        placed(code_left + newer.at).child(
                            fitted(newer.text)
                                .px(px(NOTICE_PADDING))
                                .bg(to_gpui(newer.background)),
                        )
                    })),
            )
            .child(
                h_flex()
                    .h(px(self.sizes().strip()))
                    .px(px(GRID * 3.0))
                    .gap(px(GRID * 4.0))
                    .whitespace_nowrap()
                    .bg(to_gpui(colors.surface))
                    .child(self.around_row(Pane::Bars, 1))
                    .child(h_flex().flex_1().min_w_0().overflow_hidden().children(
                        label.into_iter().enumerate().map(|(index, label)| {
                            // Only the last part gives way, cut with an ellipsis.
                            if index == last {
                                piece(1, label).min_w_0().truncate()
                            } else {
                                piece(1, label).flex_none()
                            }
                        }),
                    ))
                    // The divider shows only beside hints, as the label's room counts it.
                    .children(divided.then(|| {
                        div()
                            .flex_none()
                            .w(px(1.0))
                            .h(relative(0.5))
                            .bg(to_gpui(colors.hairline))
                    }))
                    .children(hints.into_iter().map(|hint| {
                        h_flex()
                            .flex_none()
                            .gap(px(GRID * 1.5))
                            .child(piece(1, hint.keys))
                            .child(piece(1, hint.label))
                    })),
            )
    }

    /// The question whether to trust the checkout's code, in a card over a dimmed window.
    fn render_trust(&self) -> Option<impl IntoElement + use<>> {
        let colors = self.palette();
        let prompt = review_ui::paint::trust::trust_prompt(self, &colors)?;
        let keys_width = (self.sizes().ui_cell() * 5.0).round();
        // Each piece is a row of the overlay's text, counted down the card.
        let next = std::cell::Cell::new(0);
        let row = || next.replace(next.get() + 1);
        let piece = |row, piece| self.overlay_piece(row, piece);
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(to_gpui(colors.background.alpha(0.6)))
                .child(
                    v_flex()
                        .w(px(GRID * 140.0))
                        .max_w(relative(0.94))
                        .p(px(GRID * 6.0))
                        .gap(px(GRID * 3.0))
                        .bg(to_gpui(colors.surface))
                        .border_1()
                        .border_color(to_gpui(colors.hairline))
                        .text_size(px(self.sizes().ui_size()))
                        .child(piece(row(), prompt.title))
                        .children(prompt.body.into_iter().map(|body| piece(row(), body)))
                        .child(v_flex().pt(px(GRID * 2.0)).gap(px(GRID)).children(
                            prompt.choices.into_iter().map(|choice| {
                                let line = row();
                                h_flex()
                                    .items_start()
                                    .gap(px(GRID * 2.0))
                                    .child(piece(line, choice.key).w(px(keys_width)).flex_none())
                                    .child(piece(line, choice.label).flex_1().min_w_0())
                            }),
                        )),
                ),
        )
    }

    /// The `?` cheat sheet: every bound action by section, from the keymap in effect.
    fn render_help(&self, window: &Window) -> impl IntoElement + use<> {
        let colors = self.palette();
        let small = self.sizes().ui_size();
        let cell = self.sizes().ui_cell();
        // Each line is a row of the overlay's text, after the title's and the version's,
        // counted down one column after the other.
        let next = std::cell::Cell::new(2);
        let row = || next.replace(next.get() + 1);
        let piece = |row, piece| self.overlay_piece(row, piece);
        // As many columns, up to four, as leave each one its keys and room for their help.
        let (width, padding, gap) = (GRID * 360.0, GRID * 6.0, GRID * 8.0);
        let inner = width.min(f32::from(window.viewport_size().width) * 0.94) - padding * 2.0;
        let count = bars::help_column_count(inner, cell * bars::HELP_COLUMN_CELLS, gap);
        let keys_width = (cell * bars::HELP_KEYS_CELLS).round();
        let help = bars::help(self, &colors, count);
        let sheet = v_flex()
            .id("help-sheet")
            .track_scroll(&self.help_scroll)
            .min_h_0()
            .overflow_y_scroll()
            .p(px(padding))
            .gap(px(GRID * 4.0))
            .text_size(px(small))
            .child(
                v_flex()
                    .child(
                        // A narrow sheet puts the note under the title.
                        h_flex()
                            .flex_wrap()
                            .justify_between()
                            .gap_x(px(GRID * 4.0))
                            .child(piece(0, help.title))
                            .child(piece(0, help.note)),
                    )
                    .child(piece(1, help.version).truncate()),
            )
            .child(
                h_flex()
                    .items_start()
                    .gap(px(gap))
                    .children(help.columns.into_iter().map(|column| {
                        v_flex().flex_1().min_w_0().gap(px(GRID * 4.0)).children(
                            column.into_iter().map(|section| {
                                v_flex()
                                    .child(
                                        piece(row(), section.title)
                                            .pb(px(GRID * 0.5))
                                            .mb(px(GRID))
                                            .truncate()
                                            .border_b_1()
                                            .border_color(to_gpui(colors.hairline)),
                                    )
                                    .children(section.entries.into_iter().map(|entry| {
                                        // Help wraps rather than hiding its end.
                                        let line = row();
                                        h_flex()
                                            .items_start()
                                            .gap(px(GRID * 2.0))
                                            .child(
                                                piece(line, entry.keys)
                                                    .w(px(keys_width))
                                                    .flex_none()
                                                    .truncate(),
                                            )
                                            .child(piece(line, entry.help).flex_1().min_w_0())
                                    }))
                            }),
                        )
                    })),
            );
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(to_gpui(help.backdrop))
            .child(
                // The sheet's frame, its scrollbar showing that more follows when it does not
                // fit the window.
                v_flex()
                    .relative()
                    .w(px(width))
                    .max_w(relative(0.94))
                    .max_h_full()
                    .bg(to_gpui(colors.surface))
                    .border_1()
                    .border_color(to_gpui(colors.hairline))
                    .child(sheet)
                    .child(Scrollbar::vertical(&self.help_scroll).mode(ScrollbarMode::Always)),
            )
    }
}

impl ReviewApp {
    /// The scopes of the hunk header on row `row`, such as `impl Ledger › fn apply`: the outer
    /// ones cut first when space runs out.
    fn scope_title(&self, row: usize, scope: Scope) -> Div {
        let Scope { outer, inner } = scope;
        h_flex()
            .min_w_0()
            .whitespace_nowrap()
            .children(outer.map(|outer| self.note_piece(row, outer).min_w_0().truncate()))
            .child(self.note_piece(row, inner).flex_none())
    }
}

/// How strongly a scrollbar's thumb shows when the pointer is not on it.
const THUMB_ALPHA: f32 = 0.45;

/// gpui-component draws the scrollbars in its own theme's colors, dark whatever the review's
/// theme, so their thumbs take the review theme's faint text color instead: light on a light
/// theme as on a dark one, and quieter than any color that carries meaning.
fn sync_scrollbars(colors: &Palette, cx: &mut App) {
    let thumb = to_gpui(colors.faint.alpha(THUMB_ALPHA));
    if gpui_component::Theme::global(cx).scrollbar_thumb == thumb {
        return;
    }
    let theme = gpui_component::Theme::global_mut(cx);
    theme.colors.scrollbar_thumb = thumb;
    theme.colors.scrollbar_thumb_hover = to_gpui(colors.faint);
}

/// How far a capped end of a hunk's bar stops short of its row's edge, as a share of the row's
/// height, so two hunks' bars stand apart by half a row.
const CAP_INSET: f32 = 0.25;

/// The lane of the diff's vertical scrollbar where its thumb runs, which the ruler marks:
/// gpui-component's thumb is this wide, this far from the right edge.
const RULER_WIDTH: f32 = 6.0;
const RULER_INSET: f32 = 4.0;

/// The least height of a ruler mark, so a one-line hunk of a long file still shows.
const RULER_MIN_HEIGHT: f32 = 2.0;

/// The diff's ruler: `marks` along the scrollbar's track, under its thumb.
fn ruler(marks: Vec<code::RulerMark>) -> Div {
    div()
        .absolute()
        .top_0()
        .bottom_0()
        .right(px(RULER_INSET))
        .w(px(RULER_WIDTH))
        .children(marks.into_iter().map(|mark| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(relative(mark.start))
                .h(relative(mark.end - mark.start))
                .min_h(px(RULER_MIN_HEIGHT))
                .bg(to_gpui(mark.color))
        }))
}

/// A reviewed/total meter, for text cells `cell` pixels wide, its counts as `piece` lays them
/// out.
pub fn progress_meter(meter: Meter, cell: f32, piece: impl FnOnce(Piece) -> Div) -> Div {
    let Meter { bar, counts } = meter;
    h_flex()
        .flex_none()
        .gap(px(GRID * 2.0))
        .whitespace_nowrap()
        .child(
            div()
                .w(px((cell * METER_BAR_CELLS).round()))
                .h(px(GRID))
                .child(bar_parts(&bar)),
        )
        .child(piece(counts))
}

/// A bar's track with its filled shares: the reviewer's, then the share approved
/// automatically, and while it is short of done a pixel of track at its end, which the shares
/// shrink to make room for, so a bar at 99% never snaps to full.
fn bar_parts(bar: &Bar) -> Div {
    h_flex()
        .size_full()
        .bg(to_gpui(bar.track))
        .child(
            div()
                .h_full()
                .w(relative(bar.fraction - bar.auto))
                .bg(to_gpui(bar.fill)),
        )
        .child(
            div()
                .h_full()
                .w(relative(bar.auto))
                .bg(to_gpui(bar.auto_fill)),
        )
        .when(bar.fraction < 1.0, |parts| {
            parts.child(div().flex_none().w(px(1.0)))
        })
}

/// One labeled progress line of the files pane, with only the parts that fit, each as `piece`
/// lays it out.
///
/// Its text never wraps, so in the monospace font the bars of lines with equally long labels
/// line up at any font size.
fn progress_line(line: ProgressLine, piece: impl Fn(Piece) -> Div) -> Div {
    let ProgressLine {
        label,
        bar,
        counts,
        percent,
    } = line;
    let has_bar = bar.is_some();
    h_flex()
        .whitespace_nowrap()
        .gap(px(GRID * 2.0))
        .children(label.map(|label| piece(label).flex_none()))
        .children(bar.map(|bar| div().flex_1().min_w_0().h(px(GRID)).child(bar_parts(&bar))))
        .child(
            piece(counts)
                .flex_none()
                // Without the bar, the counts and the percent keep to the right edge.
                .when(!has_bar, gpui::Styled::ml_auto),
        )
        .children(percent.map(|percent| piece(percent).flex_none()))
}

/// A centered card for loading, empty and error states.
fn state_card(card: StateCard, colors: &Palette) -> impl IntoElement + use<> {
    v_flex()
        .max_w(px(560.0))
        .p(px(GRID * 6.0))
        .gap(px(GRID * 2.0))
        .bg(to_gpui(colors.surface))
        .border_1()
        .border_color(to_gpui(colors.hairline))
        .child(ink::piece(card.title))
        .child(ink::piece(card.detail))
}

impl ReviewApp {
    /// The frame's layout phase, before anything draws: what the scrollbars asked for, the
    /// geometry of the lists as gpui laid them out last, the model's layout in it, and the
    /// model's offsets mirrored into the lists' gpui handles.
    ///
    /// Returns whether an eased scroll runs.
    fn lay_out_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.relayout = false;
        let moves = self.take_scrollbars();
        if !moves.is_empty() {
            let Updated { effects, .. } = self.driver.update(|model| {
                for scrollbar in moves {
                    scrollbar.apply(model);
                }
            });
            self.run(effects, window, cx);
        }
        let width = self.diff_width_in(f32::from(window.viewport_size().width));
        self.follow_width(width);
        let pages = self.pages_viewport();
        if let Some(viewport) = pages {
            let Updated { effects, .. } = self.driver.update(|model| model.measure_pages(viewport));
            self.run(effects, window, cx);
        }
        let mut geometry = measure::measure(
            &self.lists.handles,
            self.lists_code_size,
            self.fonts.advance,
            self.diff_width,
        );
        geometry.drawn_code =
            self.code_widths
                .widths(&self.rows, self.code_size, self.look().style.syntax);
        let now = Instant::now();
        // Once the app closes, the frame keeps the last layout.
        let Updated {
            value: running,
            effects,
        } = self.driver.update(|model| model.layout(geometry, now));
        let running = running.unwrap_or(false);
        self.run(effects, window, cx);
        // Layout can end what held a capture back, such as a selection a resize cancelled.
        if self.publishes() {
            self.schedule_frame(window, cx, true);
        }
        self.lists_code_size = self.code_size;
        self.laid_out = Some(LaidOut::of(self.grid(), &geometry, pages));
        let model = self.driver.model();
        self.code_widths
            .follow(&model.rows, model.code_size, model.look().style.syntax);
        self.mirror_lists();
        running
    }

    /// An empty element after everything else that checks, once gpui laid the frame out, that
    /// the lists got the viewports and widths the layout phase expected; when they did not, as
    /// after a resize, the files pane fitting another tree, a bar coming or going, a list's
    /// first layout or a code size whose bars came out otherwise than the model worked out, the
    /// next frame lays out again.
    ///
    /// gpui lays the lists out only after the frame is built, so the layout phase can only
    /// run in the geometry of the frame before; this is the second pass for when that changed
    /// or painting revealed a wider line of code.
    fn relayout_check(
        &self,
        diff: Rc<FrameCell<Range<usize>>>,
        buffer: Rc<FrameCell<Range<usize>>>,
        picker: Rc<FrameCell<Range<usize>>>,
        platform_draw: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let this = cx.entity().downgrade();
        let after_paint = this.clone();
        let widest = Rc::clone(&self.code_widths.widest);
        let before = widest.get();
        canvas(
            move |_, window, cx| {
                this.update(cx, |this, cx| {
                    let geometry = measure::measure(
                        &this.lists.handles,
                        this.lists_code_size,
                        this.fonts.advance,
                        this.diff_width,
                    );
                    let laid_out =
                        LaidOut::of(this.grid_in(&geometry), &geometry, this.pages_viewport());
                    this.relayout = this.laid_out != Some(laid_out);
                    if this.relayout {
                        this.schedule_frame(window, cx, true);
                    }
                })
                .ok();
            },
            move |_, (), window, cx| {
                let changed = widest.get() != before;
                after_paint
                    .update(cx, |this, cx| {
                        if platform_draw {
                            let diff = diff.take();
                            this.note_bench_draw(diff.clone());
                            let mut frame = this.frame_targets(&review_ui::model::FrameCoverage {
                                diff,
                                buffer: buffer.take(),
                                picker: picker.take(),
                            });
                            if let Some((field, id, text)) = this.field_selection(cx) {
                                frame.field_selection(field, id, text);
                            }
                            this.awaiting_frame = Some(frame);
                            this.schedule_frame(window, cx, false);
                        }
                        this.relayout |= changed;
                        if changed {
                            this.schedule_frame(window, cx, true);
                        }
                    })
                    .ok();
            },
        )
        .absolute()
    }
}

impl Render for ReviewApp {
    #[expect(
        clippy::too_many_lines,
        reason = "one declarative layout with every action handler; splitting it would scatter them"
    )]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(bench) = &mut self.bench {
            bench.render_started = Some(Instant::now());
        }
        let platform_draw = std::mem::take(&mut self.platform_draw);
        self.painted.borrow_mut().clear();
        self.around.borrow_mut().clear();
        self.selected_regions.borrow_mut().clear();
        self.regions.begin_frame();
        let running = platform_draw && self.lay_out_frame(window, cx);
        if running || matches!(self.phase, Phase::Loading) || bars::flashing(self, Instant::now()) {
            self.schedule_frame(window, cx, true);
        }
        self.note_frame(window, cx);
        let colors = self.palette();
        sync_scrollbars(&colors, cx);
        let client_decorated = matches!(window.window_decorations(), Decorations::Client { .. });
        self.client_decorated = client_decorated;
        let sidebar_width = self.shown_sidebar_width(window);
        let sidebar = self.sidebar_shown().then(|| {
            (
                self.render_sidebar(sidebar_width, cx),
                self.render_divider(cx),
            )
        });
        self.images.retain(self.driver.model(), window);
        let diff = Rc::new(FrameCell::default());
        let buffer = Rc::new(FrameCell::default());
        let picker = Rc::new(FrameCell::default());
        let right = if self.mode == Mode::Buffer && self.buffer.is_some() {
            self.render_buffer(RowCoverage(Rc::clone(&buffer)), cx)
                .into_any_element()
        } else if self.viewing_pages() {
            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(self.render_file_header(window, cx))
                .child(self.render_pages(cx))
                .into_any_element()
        } else {
            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(self.render_file_header(window, cx))
                .children(self.render_comparison(window, cx))
                .child(self.render_diff(RowCoverage(Rc::clone(&diff)), cx))
                .into_any_element()
        };
        let bars = self.render_bars(window, cx);
        let find_bar = self.render_find_bar();
        let overlay = match self.overlay {
            Some(Overlay::Help) => Some(self.render_help(window).into_any_element()),
            Some(Overlay::Overview) => Some(
                div()
                    .absolute()
                    .inset_0()
                    .bg(to_gpui(colors.background))
                    .child(self.render_overview(cx))
                    .into_any_element(),
            ),
            Some(Overlay::Trust) => self.render_trust().map(IntoElement::into_any_element),
            // The picker and the settings list draw apart, in their own key contexts.
            Some(Overlay::Picker | Overlay::Settings) | None => None,
        };
        let mode_focus = match self.mode {
            Mode::Tree => self.tree_focus.clone(),
            Mode::Diff => self.diff_focus.clone(),
            Mode::Buffer => self.buffer_focus.clone(),
        };
        let content = v_flex()
            .font(self.fonts.code.clone())
            // Keys reach the key matcher here, after gpui ran the focused text field's own
            // bindings, if any.
            .capture_key_down(cx.listener(Self::key_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::right_click))
            .size_full()
            .bg(to_gpui(colors.background))
            .text_color(to_gpui(colors.text))
            .text_size(px(self.sizes().ui_size()))
            .when(client_decorated, |content| {
                content.child(super::chrome::title_bar(
                    self.render_title(cx),
                    self.sizes().ui_size(),
                    window,
                    &self.regions,
                    &colors,
                    cx.listener(|this, _: &gpui::ClickEvent, window, cx| {
                        this.dispatch(review_ui::model::Action::CloseWindow, window, cx);
                    }),
                ))
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .track_focus(&mode_focus)
                    .children(sidebar.map(|(sidebar, divider)| {
                        h_flex().h_full().flex_none().child(sidebar).child(divider)
                    }))
                    .child(right),
            )
            .children(find_bar)
            .child(bars)
            .children(overlay.map(|overlay| {
                // The overlay owns the pointer as well as the keyboard: nothing under it reacts,
                // and its own text selects.
                let owner = div()
                    .absolute()
                    .inset_0()
                    .occlude()
                    .track_focus(&self.overlay_focus);
                Self::follows_drags(owner, cx)
                    .on_mouse_down(MouseButton::Left, Self::press_on(Pane::Overlay, cx))
                    .child(overlay)
            }))
            .children(
                self.render_picker(RowCoverage(Rc::clone(&picker)), cx)
                    .map(|picker| {
                        // The picker owns the pointer and the keyboard too; its query or its list
                        // takes the keys, each in its own context.
                        let owner = div()
                            .absolute()
                            .inset_0()
                            .occlude()
                            .track_focus(&self.overlay_focus);
                        Self::follows_drags(owner, cx)
                            .on_mouse_down(MouseButton::Left, Self::press_on(Pane::Overlay, cx))
                            .child(picker)
                    }),
            )
            .children(self.render_settings(window, cx))
            .child(self.relayout_check(diff, buffer, picker, platform_draw, cx))
            .child(Self::around_check(cx))
            .child(Self::focus_follower(cx));
        window_border().child(content)
    }
}
