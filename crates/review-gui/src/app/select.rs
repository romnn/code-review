//! The mouse over text: finding the text under the pointer in the diff, the buffer and the
//! panes around them for the model's selection, and dragging the divider between the files and
//! the diff and the edge under the comparison.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui::prelude::*;
use gpui::{
    Bounds, Context, Div, Hsla, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, StyledText, TextLayout, Window, WrapBoundary, WrappedLineLayout, canvas, div, fill,
    point, px,
};
use gpui_component::scroll::ScrollbarHandle as _;
use review_ui::model::{
    Clickable, DrawnRow, DrawnText, Hit, Model, Pointer, Reach, TextPress, Updated, list_of,
};
use review_ui::paint::Piece;
use review_ui::paint::display::DisplayLine;
use review_ui::rows::Body;
use review_ui::text::{Column, Pane, SelectedText, TextPos, Value};

use crate::color::to_gpui;

use super::measure::{self, DIVIDER};
use super::{ReviewApp, scroll};

/// The text the last frame painted as selected, where a right click copies, each piece of it
/// where it shows.
pub(super) type SelectedRegions = Rc<RefCell<Vec<(Bounds<Pixels>, SelectedText)>>>;

/// An edge the mouse drags to resize a pane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Edge {
    /// The divider between the files and the diff.
    Divider,
    /// The edge under the comparison, which shows at `height` while it drags and is remembered
    /// only once it ends away from the height it started at.
    Comparison {
        /// Where the comparison starts, in logical pixels from the window's top.
        top: f32,
        /// The comparison's height when the drag started.
        pressed: f32,
        /// Its height now.
        height: f32,
    },
}

impl Edge {
    /// The comparison height to remember once the drag ends: none when the comparison ends
    /// up as high as it started, to the whole pixel remembered, as when a drag only moves
    /// sideways or a short window holds it at its largest, so a height remembered for a taller
    /// window stays.
    fn changed_height(self) -> Option<f32> {
        match self {
            Self::Comparison {
                pressed, height, ..
            } if (height - pressed).abs() >= 0.5 => Some(height),
            _ => None,
        }
    }
}

impl ReviewApp {
    /// The column of the diff at window position `x`: a half of the side-by-side diff, or the
    /// whole width.
    pub(super) fn column_at(&self, pane: Pane, x: Pixels) -> Column {
        if pane != Pane::Diff || !self.side_by_side() {
            return Column::Whole;
        }
        let viewport = self.lists.handles.diff.viewport_bounds();
        let frame = measure::frame(self.sizes().code_cell());
        let middle =
            viewport.left() + px(frame) + (viewport.size.width - px(frame + DIVIDER)) / 2.0;
        if x < middle {
            Column::Left
        } else {
            Column::Right
        }
    }

    /// Maps a window position over `pane` to a place in its text, reading a pair's line from
    /// `column`, and the screen row it is on, which may be past the last row: the place is
    /// then on the last row.
    pub(super) fn text_pos(
        &self,
        pane: Pane,
        column: Column,
        position: Point<Pixels>,
    ) -> Option<(TextPos, usize)> {
        let list = list_of(pane)?;
        let last_row = self.list_rows(list).checked_sub(1)?;
        let viewport = self.lists.handle(list).viewport_bounds();
        let y = f32::from(position.y - viewport.top()) + self.offset_px(list);
        let pointed = scroll::whole(y / self.sizes().row_height());
        let row = pointed.min(last_row);
        // A pair's line is painted in its half; any other row across the whole width.
        let shown = (pane == Pane::Diff)
            .then(|| self.rows.row_on_screen(row))
            .flatten();
        let painted_in = match shown.as_ref().map(|row| &row.body) {
            Some(Body::Pair(_)) => column,
            _ => Column::Whole,
        };
        // The byte of the painted text under the pointer; the layout is of the shown text,
        // whose placeholders and tabs are longer than what they stand for. One of the diff's
        // own rows is laid out as the text around the lists is.
        let note = shown
            .as_ref()
            .filter(|line| !line.is_code())
            .map(|line| line.piece.row);
        let byte = match note {
            // Nothing before its text, as on a hunk header's glyph.
            Some(note) => self.around.borrow().get(&(pane, note)).and_then(|shown| {
                let bounds = shown.hit()?;
                (position.x >= bounds.left())
                    .then(|| shown.col_at(point(position.x, bounds.center().y)))
            }),
            None => self
                .painted
                .borrow()
                .get(&(pane, painted_in, row))
                .map(|painted| {
                    let bounds = painted.layout.bounds();
                    let inside = point(position.x, bounds.center().y);
                    match painted.layout.index_for_position(inside) {
                        Ok(index) | Err(index) => painted.line.byte_at_shown(index),
                    }
                }),
        };
        let above = position.y < viewport.top();
        let pos = match pane {
            Pane::Diff => {
                let hit = match byte {
                    Some(byte) => Hit::Byte(byte),
                    None if above => Hit::Start,
                    None => Hit::End,
                };
                self.diff_pos(&shown?, column, hit)?
            }
            Pane::Source => {
                let len = self.copyable(pane, column, row).map_or(0, str::len);
                let col = match byte {
                    Some(byte) => byte,
                    None if above => 0,
                    None => len,
                };
                TextPos {
                    row,
                    col: col.min(len),
                }
            }
            Pane::Tree | Pane::Files | Pane::Header | Pane::Bars | Pane::Title | Pane::Overlay => {
                return None;
            }
        };
        Some((pos, pointed))
    }

    /// `piece` as text of row `row` of `pane`, one of the panes around the lists, laid out
    /// where the mouse finds it and its selection shows.
    pub(super) fn around_piece(&self, pane: Pane, row: usize, piece: Piece) -> Div {
        self.value_piece(pane, row, piece, None)
    }

    /// `piece` as [`Self::around_piece`] lays it out, showing the row's value `whole`, if any,
    /// perhaps shortened: a tree row's name, or a file's path, which shows in one piece or in
    /// two, its folder's and its name's.
    pub(super) fn value_piece(
        &self,
        pane: Pane,
        row: usize,
        piece: Piece,
        whole: Option<&str>,
    ) -> Div {
        let Piece {
            text,
            color,
            weight,
            italic,
        } = piece;
        self.around_text(pane, row, StyledText::new(text), whole)
            .text_color(to_gpui(self.selected_ink(pane, row, color)))
            .when_some(super::ink::weight(weight), gpui::Styled::font_weight)
            .when(italic, gpui::Styled::italic)
    }

    /// `color`, the ink of a piece on row `row` of `pane`, made to read on the selection's tint
    /// where the selection takes part of the row, since the selected part of it shows there.
    pub(super) fn selected_ink(
        &self,
        pane: Pane,
        row: usize,
        color: review_ui::color::Hsla,
    ) -> review_ui::color::Hsla {
        let selected = self.selection().is_some_and(|selection| {
            let (start, end) = selection.ordered();
            selection.pane == pane
                && start != end
                && (pane != Pane::Diff || start.row == end.row)
                && (start.row..=end.row).contains(&row)
        });
        if selected {
            let palette = self.palette();
            palette.readable(color, palette.selection_tint(self))
        } else {
            color
        }
    }

    /// `piece`, a line of text of row `row` of the overlay open, as the review shows text, laid
    /// out as [`Self::around_piece`] lays out a piece.
    pub(super) fn overlay_piece(&self, row: usize, piece: Piece) -> Div {
        self.around_piece(Pane::Overlay, row, super::ink::shown_text(piece))
    }

    /// `piece`, text of the diff's own row `row` from the review, such as a path, as the
    /// review shows it, laid out as [`Self::around_piece`] lays out a piece.
    pub(super) fn note_piece(&self, row: usize, piece: Piece) -> Div {
        self.around_piece(Pane::Diff, row, super::ink::shown_text(piece))
    }

    /// `styled` as text of row `row` of `pane`, as [`Self::around_piece`] lays out a piece,
    /// showing the row's value `whole`, if any, as [`Self::value_piece`] says.
    pub(super) fn around_text(
        &self,
        pane: Pane,
        row: usize,
        styled: StyledText,
        whole: Option<&str>,
    ) -> Div {
        let layout = styled.layout().clone();
        let whole = whole.map(str::to_owned);
        let (kept, read) = (Rc::clone(&self.around), Rc::clone(&self.around));
        // In the diff, only a selection of the row alone shows on one of its own rows: one
        // across rows copies the code alone.
        let selection = self.selection().filter(|selection| {
            let (start, end) = selection.ordered();
            selection.pane == pane && (pane != Pane::Diff || start.row == end.row)
        });
        let color = to_gpui(self.palette().selection_tint(self));
        let regions = Rc::clone(&self.selected_regions);
        // Kept once gpui places the text, with the part of the window it shows in, so a row
        // of a list measured without being drawn is never kept; the selected part paints over
        // the piece's background, under its text.
        let keep = canvas(
            move |_, window, _| {
                let mut kept = kept.borrow_mut();
                let shown = kept.entry((pane, row)).or_default();
                shown.pieces.push((layout, window.content_mask().bounds));
                let index = shown.pieces.len() - 1;
                if let Some(whole) = whole {
                    let value = shown.value.get_or_insert_with(|| RowValue {
                        whole,
                        pieces: Vec::new(),
                    });
                    value.pieces.push(index);
                }
                index
            },
            move |_, index, window, _| {
                let around = read.borrow();
                let (Some(selection), Some(shown)) = (selection, around.get(&(pane, row))) else {
                    return;
                };
                let (Some(bytes), Some((layout, _))) = (
                    selection.range_in_row(shown.row, shown.text.len()),
                    shown.pieces.get(index),
                ) else {
                    return;
                };
                if let Some(selected) = shown.layout_range(index, bytes.clone()) {
                    paint_selected(window, layout, selected, color);
                }
                // The title bar's right click opens the window menu.
                if pane != Pane::Title {
                    let painted = SelectedText {
                        selection,
                        column: Column::Whole,
                    };
                    regions.borrow_mut().extend(
                        shown
                            .bounds_of(index, bytes)
                            .map(|bounds| (bounds, painted)),
                    );
                }
            },
        );
        div().child(keep.absolute().inset_0()).child(styled)
    }

    /// What keeps the bounds gpui placed row `row` of `pane` in, where a press lands on it:
    /// the row's child.
    pub(super) fn around_row(&self, pane: Pane, row: usize) -> impl IntoElement + use<> {
        let kept = Rc::clone(&self.around);
        canvas(
            move |bounds, window, _| {
                let area = bounds.intersect(&window.content_mask().bounds);
                kept.borrow_mut().entry((pane, row)).or_default().area = Some(area);
            },
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0()
    }

    /// The place in the text the last frame showed in `pane`, one of the panes around the
    /// lists, at window position `position`, in the row that shows there; with `clamp`, as a
    /// drag goes on, also off every row: in the nearest one, above them all at the start of
    /// the first and below them at the end of the last.
    fn around_pos(&self, pane: Pane, position: Point<Pixels>, clamp: bool) -> Option<TextPos> {
        let around = self.around.borrow();
        let mut rows: Vec<(&AroundRow, Bounds<Pixels>)> = around
            .iter()
            .filter(|((shown, _), _)| *shown == pane)
            .filter_map(|(_, shown)| Some((shown, shown.hit()?)))
            .collect();
        rows.sort_by_key(|&(shown, _)| shown.row);
        if let Some(&(shown, _)) = rows.iter().find(|(_, hit)| hit.contains(&position)) {
            let col = shown.col_at(position);
            return Some(TextPos {
                row: shown.row,
                col,
            });
        }
        if !clamp {
            return None;
        }
        let (&(first, top), &(last, bottom)) = (rows.first()?, rows.last()?);
        if position.y < top.top() {
            return Some(TextPos {
                row: first.row,
                col: 0,
            });
        }
        if position.y >= bottom.bottom() {
            return Some(TextPos {
                row: last.row,
                col: last.text.len(),
            });
        }
        // The row nearest by height, and of rows side by side, as a list's and a preview's, the
        // one nearest across.
        let off = |hit: &Bounds<Pixels>| {
            let y = position.y.max(hit.top()).min(hit.bottom());
            let x = position.x.max(hit.left()).min(hit.right());
            (
                f32::from((y - position.y).abs()),
                f32::from((x - position.x).abs()),
            )
        };
        let &(shown, _) = rows.iter().min_by(|(_, one), (_, other)| {
            let ((one_y, one_x), (other_y, other_x)) = (off(one), off(other));
            one_y.total_cmp(&other_y).then(one_x.total_cmp(&other_x))
        })?;
        Some(TextPos {
            row: shown.row,
            col: shown.col_at(position),
        })
    }

    /// An empty element after everything else that, once gpui laid the frame out, puts
    /// together each row of the panes around the lists and each of the diff's own rows from
    /// what shows of its pieces and hands the model their text; when that drops a selection
    /// whose text changed, the next frame shows it gone.
    ///
    /// A row that shows nothing is left out. The rows of a pane around the lists are the ones
    /// that show, one after the other from the first, whatever is scrolled away between them;
    /// the diff's own rows keep their places among its rows of code, which hand over no text.
    pub(super) fn around_check(cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity().downgrade();
        canvas(
            move |_, window, cx| {
                this.update(cx, |this, cx| {
                    let shown: Vec<_> = {
                        let mut around = this.around.borrow_mut();
                        around.retain(|_, row| row.finish());
                        let panes = Pane::AROUND.into_iter().chain([Pane::Diff]);
                        panes
                            .map(|pane| {
                                let mut placed: Vec<(&usize, &mut AroundRow)> = around
                                    .iter_mut()
                                    .filter(|((at, _), _)| *at == pane)
                                    .map(|((_, key), row)| (key, row))
                                    .collect();
                                placed.sort_unstable_by_key(|&(key, _)| *key);
                                let first = placed.first().map_or(0, |&(key, _)| *key);
                                let mut rows = Vec::new();
                                for (index, (key, shown)) in placed.into_iter().enumerate() {
                                    shown.row = if pane == Pane::Diff {
                                        *key
                                    } else {
                                        first + index
                                    };
                                    rows.resize(shown.row - first, DrawnRow::default());
                                    rows.push(DrawnRow {
                                        text: shown.text.clone(),
                                        value: shown.value(),
                                    });
                                }
                                (pane, DrawnText { first, rows })
                            })
                            .collect()
                    };
                    let Updated { value, effects } = this.driver.update(|model| {
                        shown.into_iter().fold(false, |dropped, (pane, rows)| {
                            model.show_text(pane, rows) || dropped
                        })
                    });
                    this.run(effects, window, cx);
                    if value == Some(true) {
                        this.schedule_frame(window, cx, true);
                    }
                })
                .ok();
            },
            |_, (), _, _| {},
        )
        .absolute()
    }

    /// A press on `pane`, handed to the model at the text under the pointer, with what it
    /// landed on that a click acts on.
    pub(super) fn mouse_down(
        &mut self,
        pane: Pane,
        target: Option<Clickable>,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.latency.pending = Some(Instant::now());
        self.released_on = None;
        // A shift-click extends a selection in its own column; anything else starts in the
        // column under the pointer.
        let column = match self.selection() {
            Some(selection) if event.modifiers.shift && selection.pane == pane => selection.column,
            _ => self.column_at(pane, event.position.x),
        };
        // Around the lists, a press lands only on a row the last frame placed.
        let found = match list_of(pane) {
            Some(_) => self.text_pos(pane, column, event.position),
            None => self
                .around_pos(pane, event.position, false)
                .map(|pos| (pos, pos.row)),
        };
        let Some((pos, screen)) = found else {
            return;
        };
        let press = TextPress {
            pane,
            column,
            pos,
            screen,
            extend: event.modifiers.shift,
            target,
            pointer: pointer(event.position),
        };
        self.update_model(window, cx, |model| model.press_text(press));
    }

    /// What a press of the main button on `pane`, one of the panes around the lists, does.
    pub(super) fn press_on(
        pane: Pane,
        cx: &mut Context<Self>,
    ) -> impl Fn(&MouseDownEvent, &mut Window, &mut gpui::App) + 'static {
        cx.listener(move |this, event, window, cx| this.mouse_down(pane, None, event, window, cx))
    }

    /// `element`, an overlay's row a click acts on as `target`: a press on it starts the press
    /// there, which the overlay's text under it does not then start again, and the button
    /// coming up over it says so to [`Self::mouse_up`], which its handler runs before.
    pub(super) fn clickable<E: InteractiveElement>(
        element: E,
        target: Clickable,
        cx: &mut Context<Self>,
    ) -> E {
        let released = target.clone();
        element
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event, window, cx| {
                    cx.stop_propagation();
                    this.mouse_down(Pane::Overlay, Some(target.clone()), event, window, cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, _, _, _| this.released_on = Some(released.clone())),
            )
    }

    /// `owner`, an element over the whole window that keeps the pointer from the window's own
    /// handlers under it, made to follow a press over it to the release itself.
    pub(super) fn follows_drags(owner: Div, cx: &mut Context<Self>) -> Div {
        owner
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::right_click))
    }

    /// A right click, handed to the model with the text the last frame painted as selected
    /// under the pointer, if any.
    pub(super) fn right_click(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let on = self
            .selected_regions
            .borrow()
            .iter()
            .find(|(bounds, _)| bounds.contains(&event.position))
            .map(|&(_, painted)| painted);
        self.update_model(window, cx, |model| model.right_click(on));
    }

    /// Drags an edge, or extends a drag selection, scrolling when the mouse leaves the pane.
    pub(super) fn mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(edge) = self.resizing {
            if event.pressed_button != Some(MouseButton::Left) {
                self.resizing = None;
                self.update_model(window, cx, |model| remember(model, edge));
                return;
            }
            match edge {
                Edge::Divider => {
                    let width = review_ui::panes::sidebar_width(
                        review_ui::panes::SidebarWidth::Set(f32::from(event.position.x)),
                        0.0,
                        f32::from(window.viewport_size().width),
                        self.sidebar_cell(),
                    );
                    self.update_model(window, cx, |model| model.set_sidebar_width(width));
                }
                Edge::Comparison { top, pressed, .. } => {
                    let height =
                        self.comparison_height(Some(f32::from(event.position.y) - top), window);
                    self.resizing = Some(Edge::Comparison {
                        top,
                        pressed,
                        height,
                    });
                    self.schedule_frame(window, cx, true);
                }
            }
            return;
        }
        let Some(pane) = self.pressed_pane() else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.update_model(window, cx, Model::cancel_press);
            return;
        }
        if let Some(list) = list_of(pane) {
            let viewport = self.lists.handle(list).viewport_bounds();
            let overshoot = if event.position.y < viewport.top() {
                f32::from(event.position.y - viewport.top())
            } else if event.position.y > viewport.bottom() {
                f32::from(event.position.y - viewport.bottom())
            } else {
                0.0
            };
            if overshoot != 0.0 {
                let rows = f64::from(overshoot.clamp(-60.0, 60.0)) / f64::from(self.row_px(list));
                self.update_model(window, cx, |model| model.scroll_list_by(list, rows));
            }
        }
        let column = self
            .selection()
            .map_or(Column::Whole, |selection| selection.column);
        let found = match list_of(pane) {
            Some(_) => self
                .text_pos(pane, column, event.position)
                .map(|(pos, _)| pos),
            None => self.around_pos(pane, event.position, true),
        };
        let at = pointer(event.position);
        let reach = found.map(Reach::to);
        self.update_model(window, cx, |model| model.drag_text(at, reach));
    }

    /// The button came up: an edge's drag is remembered, and the press on text ends, as a
    /// click where it ends where it began.
    pub(super) fn mouse_up(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let resized = self.resizing.take();
        let released_on = self.released_on.take();
        let at = pointer(event.position);
        self.update_model(window, cx, |model| {
            if let Some(edge) = resized {
                remember(model, edge);
            }
            model.release_text(at, released_on.as_ref());
        });
    }

    /// Starts dragging the divider, or resets the files' width on a double click.
    pub(super) fn press_divider(
        &mut self,
        click_count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if click_count >= 2 {
            self.resizing = None;
            self.update_model(window, cx, Model::reset_sidebar_width);
        } else {
            self.resizing = Some(Edge::Divider);
            cx.notify();
        }
    }

    /// Starts dragging the edge under the comparison, pressed at `y` in the window while the
    /// comparison is `height` high.
    pub(super) fn press_comparison_edge(&mut self, y: f32, height: f32, cx: &mut Context<Self>) {
        self.resizing = Some(Edge::Comparison {
            top: y - height,
            pressed: height,
            height,
        });
        cx.notify();
    }

    /// The comparison's height in `window`: `wanted` when its edge was dragged, or else its
    /// share of the window, within what the window leaves it beside the diff's least rows.
    pub(super) fn comparison_height(&self, wanted: Option<f32>, window: &Window) -> f32 {
        let height = f32::from(window.viewport_size().height);
        let sizes = self.sizes();
        review_ui::panes::comparison_height(
            wanted,
            height,
            sizes.comparison_room(height, self.client_decorated),
            sizes.bar(),
            sizes.comparison_rows(),
        )
    }

    /// Whether the comparison's edge has anywhere to go in `window`: not when the window leaves
    /// the comparison and the diff only their least heights.
    pub(super) fn comparison_drags(&self, window: &Window) -> bool {
        let height = f32::from(window.viewport_size().height);
        let sizes = self.sizes();
        let (least, most) = review_ui::panes::comparison_bounds(
            sizes.comparison_room(height, self.client_decorated),
            sizes.bar(),
            sizes.comparison_rows(),
        );
        most - least >= 1.0
    }
}

/// A row of text in a pane around the lists, as the last frame laid it out.
#[derive(Default)]
pub(super) struct AroundRow {
    /// The row of its pane's text it is, as the model knows it; see
    /// [`ReviewApp::around_check`].
    row: usize,
    /// Where it shows, where it was placed as a row of its own.
    area: Option<Bounds<Pixels>>,
    /// Its pieces, in order, each with the part of the window it shows in.
    pieces: Vec<(TextLayout, Bounds<Pixels>)>,
    /// What shows of its text, once the frame is laid out; see [`Self::finish`].
    text: String,
    /// The characters of `text`, in order.
    chars: Vec<Char>,
    /// The value it shows, if any.
    value: Option<RowValue>,
}

/// The value a row shows, as [`ReviewApp::value_piece`] keeps it.
struct RowValue {
    /// The value whole.
    whole: String,
    /// The row's pieces that show it, one after the other.
    pieces: Vec<usize>,
}

/// A character of a row's text that shows whole: a shaped cluster, usually one character.
#[derive(Debug, Clone, PartialEq)]
struct Char {
    /// The piece it is in.
    piece: usize,
    /// Its bytes in the piece's text.
    in_piece: Range<usize>,
    /// Its bytes in the row's text.
    bytes: Range<usize>,
    /// Where it shows.
    bounds: Bounds<Pixels>,
}

/// A character of a piece's text where it was laid out, before what shows of it is known.
#[derive(Debug, PartialEq)]
pub(super) struct Laid {
    /// Its bytes in the piece's text.
    bytes: Range<usize>,
    /// Where it was laid out.
    bounds: Bounds<Pixels>,
}

/// A piece of a row as [`shown_text`] reads it: its text, its characters where they were laid
/// out, and the part of the window it shows in.
type LaidPiece = (String, Vec<Laid>, Bounds<Pixels>);

impl AroundRow {
    /// Puts together what shows of the row's text from its pieces, as [`shown_text`] does.
    ///
    /// Returns whether anything of the row shows.
    fn finish(&mut self) -> bool {
        let pieces: Vec<LaidPiece> = self
            .pieces
            .iter()
            .map(|(layout, clip)| {
                // A piece that shows nothing at all is not laid out again.
                if !layout.bounds().intersects(clip) {
                    return (String::new(), Vec::new(), *clip);
                }
                let laid = laid_out(
                    layout.bounds().origin,
                    layout.line_height(),
                    &layout.line_layouts(),
                );
                (layout.text(), laid, *clip)
            })
            .collect();
        let in_value = self.value.as_ref().map_or(&[][..], |value| &value.pieces);
        (self.text, self.chars) = shown_text(&pieces, in_value);
        // An empty row shows where it was placed whole, as a blank line of a paragraph does.
        !self.chars.is_empty()
            || self
                .pieces
                .iter()
                .any(|(layout, clip)| layout.len() == 0 && within(layout.bounds(), *clip))
    }

    /// The value the row shows, at the bytes of its text that show it.
    fn value(&self) -> Option<Value> {
        let value = self.value.as_ref()?;
        let mut shown = self
            .chars
            .iter()
            .filter(|char| value.pieces.contains(&char.piece));
        let first = shown.next()?;
        let last = shown.next_back().unwrap_or(first);
        Some(Value {
            bytes: first.bytes.start..last.bytes.end,
            whole: value.whole.clone(),
        })
    }

    /// Where a press lands on the row: where it was placed as a row of its own, or else where
    /// its characters show.
    fn hit(&self) -> Option<Bounds<Pixels>> {
        self.area.filter(|area| !area.is_empty()).or_else(|| {
            self.chars
                .iter()
                .map(|char| char.bounds)
                .reduce(|one, other| one.union(&other))
        })
    }

    /// The byte of the row's text at `position`: the character under it, or else the nearer
    /// edge of the character nearest to it on its line, or the end of the text before it in
    /// reading order.
    ///
    /// In a row of its own, the padding above and below its text counts as the line of text
    /// nearest to it.
    fn col_at(&self, position: Point<Pixels>) -> usize {
        let off_line = |char: &Char| {
            let y = position.y.max(char.bounds.top()).min(char.bounds.bottom());
            f32::from((y - position.y).abs())
        };
        let line = self
            .chars
            .iter()
            .find(|char| char.bounds.top() <= position.y && position.y < char.bounds.bottom())
            .or_else(|| {
                self.area?;
                self.chars
                    .iter()
                    .min_by(|one, other| off_line(one).total_cmp(&off_line(other)))
            })
            .map(|char| char.bounds);
        let on_line = |char: &&Char| {
            line.is_some_and(|line| {
                char.bounds.top() < line.bottom() && line.top() < char.bounds.bottom()
            })
        };
        let off = |char: &&Char| {
            let x = position.x.max(char.bounds.left()).min(char.bounds.right());
            f32::from((x - position.x).abs())
        };
        if let Some(char) = self
            .chars
            .iter()
            .filter(on_line)
            .min_by(|one, other| off(one).total_cmp(&off(other)))
        {
            return if position.x < char.bounds.right() {
                char.bytes.start
            } else {
                char.bytes.end
            };
        }
        self.chars
            .iter()
            .rfind(|char| char.bounds.bottom() <= position.y)
            .map_or(0, |char| char.bytes.end)
    }

    /// The bytes of piece `piece`'s text that show the row's bytes `bytes`.
    fn layout_range(&self, piece: usize, bytes: Range<usize>) -> Option<Range<usize>> {
        let mut shown = self.chars_of(piece, bytes);
        let first = shown.next()?;
        let last = shown.next_back().unwrap_or(first);
        Some(first.in_piece.start..last.in_piece.end)
    }

    /// Where the characters of piece `piece` that show the row's bytes `bytes` show.
    fn bounds_of(&self, piece: usize, bytes: Range<usize>) -> impl Iterator<Item = Bounds<Pixels>> {
        self.chars_of(piece, bytes).map(|char| char.bounds)
    }

    /// The characters of piece `piece` that show the row's bytes `bytes`, in order.
    fn chars_of(
        &self,
        piece: usize,
        bytes: Range<usize>,
    ) -> impl DoubleEndedIterator<Item = &Char> {
        self.chars.iter().filter(move |char| {
            char.piece == piece && bytes.start < char.bytes.end && char.bytes.start < bytes.end
        })
    }
}

/// The characters of a text laid out in `lines` from `origin`, each line `line` high, in the
/// text's order, each where gpui paints it, the line breaks between `lines` left out.
///
/// gpui keeps the glyphs in the order they show, which for text right to left is not the
/// text's: one pass over them finds where each shows, up to where the next one starts, and a
/// line that wraps going on below from its left edge at the glyph it wraps at. Put back in the
/// text's order, a character's bytes then run up to the next character's, and the glyphs that
/// show it together are where it shows.
pub(super) fn laid_out(
    origin: Point<Pixels>,
    line: Pixels,
    lines: &[Arc<WrappedLineLayout>],
) -> Vec<Laid> {
    let mut laid = Vec::new();
    // Where the line in hand starts, in the text and on screen.
    let (mut start, mut top) = (0, origin.y);
    for wrapped in lines {
        let layout = &wrapped.unwrapped_layout;
        let mut wraps = wrapped.wrap_boundaries.iter().peekable();
        let mut glyphs = layout
            .runs
            .iter()
            .enumerate()
            .flat_map(|(run_ix, run)| {
                run.glyphs
                    .iter()
                    .enumerate()
                    .map(move |(glyph_ix, glyph)| (WrapBoundary { run_ix, glyph_ix }, glyph))
            })
            .peekable();
        // Where the screen line in hand starts in the unwrapped line, and its top.
        let (mut left, mut y) = (px(0.0), top);
        // Each glyph's first byte and where it shows, in the order they show.
        let mut shown = Vec::new();
        while let Some((at, glyph)) = glyphs.next() {
            if wraps.next_if(|wrap| **wrap == at).is_some() {
                left = glyph.position.x;
                y += line;
            }
            let to = glyphs
                .peek()
                .map_or(layout.width, |(_, next)| next.position.x);
            shown.push((
                glyph.index,
                Bounds::from_corners(
                    point(origin.x + glyph.position.x - left, y),
                    point(origin.x + to - left, y + line),
                ),
            ));
        }
        shown.sort_by_key(|&(index, _)| index);
        let mut chars: Vec<(usize, Bounds<Pixels>)> = Vec::with_capacity(shown.len());
        for (index, bounds) in shown {
            match chars.last_mut() {
                Some((last, union)) if *last == index => *union = union.union(&bounds),
                _ => chars.push((index, bounds)),
            }
        }
        for (n, &(index, bounds)) in chars.iter().enumerate() {
            let end = chars.get(n + 1).map_or(layout.len, |&(next, _)| next);
            laid.push(Laid {
                bytes: start + index..start + end,
                bounds,
            });
        }
        // The next line starts below this one's last screen line.
        start += wrapped.len() + 1;
        top = y + line;
    }
    laid
}

/// The text a row shows of its `pieces` and its characters: those that show whole, in order,
/// a space between two pieces with room between them unless both are among `in_value`, the
/// pieces that show the row's value, such as a path's folder and its name.
/// A piece clipped short gives only what shows of it, and one in a strip too thin for a whole
/// character gives nothing.
fn shown_text(pieces: &[LaidPiece], in_value: &[usize]) -> (String, Vec<Char>) {
    let mut text = String::new();
    let mut chars: Vec<Char> = Vec::new();
    for (piece, (piece_text, laid, clip)) in pieces.iter().enumerate() {
        for Laid { bytes, bounds } in laid {
            let Some(char) = piece_text.get(bytes.clone()) else {
                continue;
            };
            if !within(*bounds, *clip) {
                continue;
            }
            // A piece apart from the text before, or on a line of its own, follows a space.
            if let Some(before) = chars.last()
                && before.piece != piece
                && !(in_value.contains(&before.piece) && in_value.contains(&piece))
                && (bounds.left() - before.bounds.right()).abs() > px(1.0)
            {
                text.push(' ');
            }
            let at = text.len();
            text.push_str(char);
            chars.push(Char {
                piece,
                in_piece: bytes.clone(),
                bytes: at..text.len(),
                bounds: *bounds,
            });
        }
    }
    (text, chars)
}

/// Whether `bounds` lie whole within `clip`.
fn within(bounds: Bounds<Pixels>, clip: Bounds<Pixels>) -> bool {
    clip.left() <= bounds.left()
        && bounds.right() <= clip.right()
        && clip.top() <= bounds.top()
        && bounds.bottom() <= clip.bottom()
}

/// The pointer at window position `position`, now.
fn pointer(position: Point<Pixels>) -> Pointer {
    Pointer {
        x: f32::from(position.x),
        y: f32::from(position.y),
        time: Instant::now(),
    }
}

/// `styled`, a line of code that `line` shows, keeping in `regions` where the frame paints its
/// bytes `selected` as selected by `painted`, within what shows of it.
pub(super) fn selected_code(
    styled: StyledText,
    line: &DisplayLine,
    selected: &[Range<usize>],
    painted: Option<SelectedText>,
    regions: &SelectedRegions,
) -> Div {
    let Some(painted) = painted.filter(|_| !selected.is_empty()) else {
        return div().child(styled);
    };
    let layout = styled.layout().clone();
    let shown: Vec<Range<usize>> = selected
        .iter()
        .map(|bytes| line.shown(bytes.clone()))
        .collect();
    let regions = Rc::clone(regions);
    // Painted once gpui laid the line out, within the part of the window it shows in.
    let keep = canvas(
        |_, _, _| {},
        move |_, (), window, _| {
            let clip = window.content_mask().bounds;
            let height = layout.line_height();
            let mut regions = regions.borrow_mut();
            for bytes in &shown {
                let (Some(start), Some(end)) = (
                    layout.position_for_index(bytes.start),
                    layout.position_for_index(bytes.end),
                ) else {
                    continue;
                };
                let bounds =
                    Bounds::from_corners(start, point(end.x, start.y + height)).intersect(&clip);
                if !bounds.is_empty() {
                    regions.push((bounds, painted));
                }
            }
        },
    );
    div().child(keep.absolute().inset_0()).child(styled)
}

/// How far a glyph's edge may lie past an edge of its room and still count as within it, as
/// glyph edges land on fractions of a pixel.
pub(super) const SLACK: Pixels = px(0.5);

/// The bytes of a line's shown text cut off past each edge of its room.
#[derive(Debug, Default, PartialEq)]
pub(super) struct CutOff {
    /// Past the left edge.
    pub left: Vec<Range<usize>>,
    /// Past the right edge, or under the right marker.
    pub right: Vec<Range<usize>>,
}

/// The bytes of the characters `laid` that do not show whole in `room`, glyph by glyph, as
/// shaping can show text right to left in another order than its bytes': past its left edge,
/// and past its right edge, which moves `marker` pixels in where any of them runs past it.
pub(super) fn cut_off(laid: &[Laid], room: Bounds<Pixels>, marker: Pixels) -> CutOff {
    let cut = laid
        .iter()
        .any(|char| char.bounds.right() > room.right() + SLACK);
    let right = if cut {
        room.right() - marker
    } else {
        room.right()
    };
    let mut cut_off = CutOff::default();
    for char in laid {
        let side = if char.bounds.left() < room.left() - SLACK {
            &mut cut_off.left
        } else if char.bounds.right() > right + SLACK {
            &mut cut_off.right
        } else {
            continue;
        };
        match side.last_mut() {
            Some(last) if last.end == char.bytes.start => last.end = char.bytes.end,
            _ => side.push(char.bytes.clone()),
        }
    }
    cut_off
}

/// Takes the cell `at` a clip marker covers out of `regions`, each region it overlaps cut back
/// to its side of the marker, so a right click on the marker copies nothing.
pub(super) fn uncover(regions: &SelectedRegions, at: Bounds<Pixels>) {
    regions.borrow_mut().retain_mut(|(bounds, _)| {
        if !bounds.intersects(&at) {
            return true;
        }
        let (left, right) = if bounds.left() < at.left() {
            (bounds.left(), at.left())
        } else {
            (at.right(), bounds.right())
        };
        *bounds = Bounds::from_corners(point(left, bounds.top()), point(right, bounds.bottom()));
        left < right
    });
}

/// Paints the bytes `bytes` of `layout` on `color`, line by line where it wraps.
fn paint_selected(window: &mut Window, layout: &TextLayout, bytes: Range<usize>, color: Hsla) {
    let (Some(start), Some(end)) = (
        layout.position_for_index(bytes.start),
        layout.position_for_index(bytes.end),
    ) else {
        return;
    };
    let line = layout.line_height();
    let bounds = layout.bounds();
    let mut quad = |from: Point<Pixels>, to: Point<Pixels>| {
        window.paint_quad(fill(Bounds::from_corners(from, to), color));
    };
    if start.y == end.y {
        quad(start, point(end.x, end.y + line));
        return;
    }
    quad(start, point(bounds.right(), start.y + line));
    if end.y > start.y + line {
        quad(
            point(bounds.left(), start.y + line),
            point(bounds.right(), end.y),
        );
    }
    quad(point(bounds.left(), end.y), point(end.x, end.y + line));
}

/// Remembers the size `edge` set, once its drag ends.
fn remember(model: &mut Model, edge: Edge) {
    match edge {
        Edge::Divider => model.remember_layout(),
        Edge::Comparison { .. } => {
            if let Some(height) = edge.changed_height() {
                model.remember_comparison_height(height);
            }
        }
    }
}

/// A piece of text the last frame laid out, as tests read it.
#[cfg(test)]
#[derive(Debug)]
pub(super) struct ShownPiece {
    pub(super) text: String,
    pub(super) bounds: Bounds<Pixels>,
}

#[cfg(test)]
impl ReviewApp {
    /// Where the last frame placed row `row` of `pane`, one of the panes around the lists, and
    /// the pieces of text it laid out on it, in order.
    pub(super) fn shown_row(
        &self,
        pane: Pane,
        row: usize,
    ) -> Option<(Bounds<Pixels>, Vec<ShownPiece>)> {
        let around = self.around.borrow();
        let shown = around.get(&(pane, row))?;
        let pieces = shown
            .pieces
            .iter()
            .map(|(layout, _)| ShownPiece {
                text: layout.text(),
                bounds: layout.bounds(),
            })
            .collect();
        Some((shown.area?, pieces))
    }
}

#[cfg(test)]
mod tests {
    use gpui::{FontId, GlyphId, LineLayout, ShapedGlyph, ShapedRun};
    use indoc::indoc;
    use review_ui::text::{Line, Selection};

    use super::*;

    /// `text` as gpui shapes it in a font ten pixels a character, a glyph a character, wrapped
    /// before the characters `wraps` counts.
    fn shaped(text: &str, wraps: &[usize]) -> Arc<WrappedLineLayout> {
        let starts: Vec<usize> = text.char_indices().map(|(index, _)| index).collect();
        shaped_as(text, &starts, wraps)
    }

    /// `text` shaped as glyphs ten pixels wide that show the characters starting at the bytes
    /// `starts`, in that order across, wrapped before the glyphs `wraps` counts.
    fn shaped_as(text: &str, starts: &[usize], wraps: &[usize]) -> Arc<WrappedLineLayout> {
        let mut x = 0.0;
        let glyphs = starts
            .iter()
            .map(|&index| {
                let position = point(px(x), px(0.0));
                x += 10.0;
                ShapedGlyph {
                    id: GlyphId(0),
                    position,
                    index,
                    is_emoji: false,
                }
            })
            .collect();
        let unwrapped_layout = LineLayout {
            width: px(x),
            runs: vec![ShapedRun {
                font_id: FontId(0),
                glyphs,
            }],
            len: text.len(),
            ..LineLayout::default()
        };
        Arc::new(WrappedLineLayout {
            unwrapped_layout: Arc::new(unwrapped_layout),
            wrap_boundaries: wraps
                .iter()
                .map(|&glyph_ix| WrapBoundary {
                    run_ix: 0,
                    glyph_ix,
                })
                .collect(),
            wrap_width: None,
        })
    }

    /// A piece of `text` laid out on one line from `x` across, at `y`, in lines twenty high,
    /// showing in `clip`.
    fn piece(text: &str, x: f32, y: f32, clip: Bounds<Pixels>) -> LaidPiece {
        let laid = laid_out(point(px(x), px(y)), px(20.0), &[shaped(text, &[])]);
        (text.to_owned(), laid, clip)
    }

    /// The part of the window from `left` to `right` and from `top` to `bottom`.
    fn clip(left: f32, top: f32, right: f32, bottom: f32) -> Bounds<Pixels> {
        Bounds::from_corners(point(px(left), px(top)), point(px(right), px(bottom)))
    }

    /// A row of `pieces`, placed in `area` when it is a row of its own.
    fn row(pieces: &[LaidPiece], area: Option<Bounds<Pixels>>) -> AroundRow {
        let (text, chars) = shown_text(pieces, &[]);
        AroundRow {
            area,
            text,
            chars,
            ..AroundRow::default()
        }
    }

    /// A piece its pane clips short, as the picker's preview cuts a long line, gives only the
    /// characters that show whole, so a selection can never take the hidden rest; pieces apart
    /// join with a space.
    #[test]
    fn a_clipped_piece_gives_only_what_shows() {
        let window = clip(0.0, 0.0, 1000.0, 100.0);
        let pieces = [
            piece("M", 0.0, 0.0, window),
            piece("src/engine.rs", 20.0, 0.0, clip(0.0, 0.0, 75.0, 100.0)),
        ];
        let (text, chars) = shown_text(&pieces, &[]);
        assert_eq!(text, "M src/e");
        assert_eq!(chars.len(), 6);

        // A selection of the row's bytes paints the piece's own.
        let shown = row(&pieces, None);
        assert_eq!(shown.layout_range(1, 2..5), Some(0..3));
        assert_eq!(shown.layout_range(0, 2..5), None);
    }

    /// The text a right click copies on is where the selected characters show, never the
    /// gap between two pieces nor what a piece's clip leaves out.
    #[test]
    fn selected_text_shows_where_its_characters_do() {
        let window = clip(0.0, 0.0, 1000.0, 100.0);
        let pieces = [
            piece("Space", 0.0, 0.0, window),
            piece("approve", 80.0, 0.0, clip(0.0, 0.0, 120.0, 100.0)),
        ];
        let shown = row(&pieces, None);
        assert_eq!(shown.text, "Space appr");
        let all = 0..shown.text.len();
        let bounds: Vec<_> = (0..2)
            .flat_map(|piece| shown.bounds_of(piece, all.clone()))
            .collect();
        assert_eq!(bounds.len(), 9, "five and the four that show whole");
        let at = |x: f32| point(px(x), px(5.0));
        let hit = |x: f32| bounds.iter().any(|bounds| bounds.contains(&at(x)));
        assert!(hit(5.0) && hit(45.0) && hit(85.0) && hit(115.0));
        assert!(!hit(65.0), "the gap");
        assert!(!hit(125.0), "past the clip");
    }

    /// A path that shows in two pieces, its folder cut at its start and its name, reads as one
    /// text though the folder's piece leaves room after it, so a drag over part of the path
    /// across the join copies it as it shows, and one over all of it copies the path whole.
    #[test]
    fn a_value_in_two_pieces_reads_as_one_text() {
        let window = clip(0.0, 0.0, 1000.0, 100.0);
        let pieces = [
            piece("M", 0.0, 0.0, window),
            piece("…plates/", 20.0, 0.0, window),
            piece("deployment.yaml", 106.0, 0.0, window),
            piece("+3", 280.0, 0.0, window),
        ];
        let (text, chars) = shown_text(&pieces, &[1, 2]);
        assert_eq!(text, "M …plates/deployment.yaml +3");
        let shown = AroundRow {
            text,
            chars,
            value: Some(RowValue {
                whole: "deploy/chart/templates/deployment.yaml".to_owned(),
                pieces: vec![1, 2],
            }),
            ..AroundRow::default()
        };
        let value = shown.value().unwrap();
        let line = |_| {
            Some(Line {
                text: &shown.text,
                skipped: &[],
                value: Some(&value),
            })
        };
        let copy = |from: usize, to: usize| {
            let at = |col| TextPos { row: 0, col };
            Selection {
                pane: Pane::Header,
                column: Column::Whole,
                anchor: at(from),
                head: at(to),
            }
            .text(line)
        };
        let start = shown.text.find("plates/").unwrap();
        assert_eq!(copy(start, start + "plates/deploy".len()), "plates/deploy");
        assert_eq!(
            copy(value.bytes.start, value.bytes.end),
            "deploy/chart/templates/deployment.yaml"
        );
    }

    /// A strip of a row thinner than a character, as a smooth scroll leaves at a pane's edge,
    /// gives no text, and a press beside it finds no byte rather than failing.
    #[test]
    fn a_sub_pixel_strip_gives_nothing() {
        let strip = clip(0.0, 19.5, 1000.0, 20.0);
        let pieces = [piece("Ctrl+P", 0.0, 0.0, strip)];
        let shown = row(&pieces, Some(strip));
        assert_eq!(shown.text, "");
        assert_eq!(shown.col_at(point(px(500.0), px(400.0))), 0);
    }

    /// A row of its own takes presses over all of it, wherever its pieces' panes clip them: a
    /// setting's description cut short at the panel's edge leaves its label clickable, and a
    /// press on the label lands on its bytes.
    #[test]
    fn a_truncated_description_keeps_its_label_clickable() {
        let area = clip(0.0, 0.0, 300.0, 20.0);
        let pieces = [
            piece("compact", 0.0, 0.0, area),
            piece(
                "rows as tight as they go",
                100.0,
                0.0,
                clip(100.0, 0.0, 160.0, 20.0),
            ),
        ];
        let shown = row(&pieces, Some(area));
        assert_eq!(shown.text, "compact rows a");
        let label = point(px(22.0), px(10.0));
        assert!(shown.hit().is_some_and(|hit| hit.contains(&label)));
        assert_eq!(shown.col_at(label), 2);
        assert_eq!(shown.col_at(point(px(290.0), px(10.0))), shown.text.len());
    }

    /// Where a line wraps, the character it wraps at starts the next screen line at its left
    /// edge, as gpui paints it, and a press there lands on it; a line after a line break goes
    /// on below the wrapped one.
    #[test]
    fn a_wrapped_line_goes_on_below_at_its_left_edge() {
        let origin = point(px(100.0), px(40.0));
        let lines = [shaped("ab cd", &[3]), shaped("ef", &[])];
        let laid = laid_out(origin, px(20.0), &lines);
        let at = |bytes: Range<usize>| {
            let laid = laid.iter().find(|laid| laid.bytes == bytes).unwrap();
            let Bounds { origin, size } = laid.bounds;
            (origin.x, origin.y, size.width)
        };
        assert_eq!(at(2..3), (px(120.0), px(40.0), px(10.0)), "the space");
        assert_eq!(
            at(3..4),
            (px(100.0), px(60.0), px(10.0)),
            "c begins the next"
        );
        assert_eq!(at(4..5), (px(110.0), px(60.0), px(10.0)));
        assert_eq!(
            at(6..7),
            (px(100.0), px(80.0), px(10.0)),
            "e below the break"
        );
        assert_eq!(laid.len(), 7);

        let area = clip(100.0, 40.0, 300.0, 100.0);
        let text = indoc! {"
            ab cd
            ef"};
        let shown = row(&[(text.to_owned(), laid, area)], Some(area));
        assert_eq!(shown.text, "ab cdef");
        assert_eq!(shown.col_at(point(px(103.0), px(70.0))), 3, "on c");
        assert_eq!(shown.col_at(point(px(103.0), px(45.0))), 0, "on a");
        assert_eq!(shown.col_at(point(px(103.0), px(98.0))), 5, "on e");
    }

    /// Text right to left within text left to right shows its glyphs in another order than
    /// the text's, and each character still has its own bytes, once, where it shows: a line
    /// selected whole gives exactly its text.
    #[test]
    fn text_right_to_left_keeps_its_bytes_in_order() {
        let text = "a אב b";
        // `a`, the space, then `ב` left of `א`, the space and `b`.
        let laid = laid_out(
            point(px(0.0), px(0.0)),
            px(20.0),
            &[shaped_as(text, &[0, 1, 4, 2, 6, 7], &[])],
        );
        let at: Vec<(Range<usize>, Pixels)> = laid
            .iter()
            .map(|laid| (laid.bytes.clone(), laid.bounds.left()))
            .collect();
        assert_eq!(
            at,
            [
                (0..1, px(0.0)),
                (1..2, px(10.0)),
                (2..4, px(30.0)),
                (4..6, px(20.0)),
                (6..7, px(40.0)),
                (7..8, px(50.0)),
            ]
        );
        let area = clip(0.0, 0.0, 100.0, 20.0);
        let shown = row(&[(text.to_owned(), laid, area)], Some(area));
        assert_eq!(shown.text, text);
        assert_eq!(shown.col_at(point(px(33.0), px(10.0))), 2, "on א");
    }

    /// Text right to left is cut off glyph by glyph where it shows, not as a run of its bytes:
    /// panned past `ב` with `א` still showing, `ב` is cut off on the left but `א` is not, and a
    /// right edge through the run cuts off `א` while `ב` shows.
    #[test]
    fn text_right_to_left_is_cut_off_where_it_shows() {
        // `a`, the space, `ב`, `א`, the space and `b`, ten pixels each from the left.
        let laid = laid_out(
            point(px(0.0), px(0.0)),
            px(20.0),
            &[shaped_as("a אב b", &[0, 1, 4, 2, 6, 7], &[])],
        );
        assert_eq!(
            cut_off(&laid, clip(25.0, 0.0, 100.0, 20.0), px(10.0)),
            CutOff {
                left: vec![0..2, 4..6],
                right: Vec::new(),
            }
        );
        // Cut on the right, which moves the edge in by the marker's ten pixels.
        assert_eq!(
            cut_off(&laid, clip(0.0, 0.0, 45.0, 20.0), px(10.0)),
            CutOff {
                left: Vec::new(),
                right: vec![2..4, 6..8],
            }
        );
    }

    /// A character shaped as several glyphs, as a combining mark can be, is one character.
    #[test]
    fn glyphs_of_one_character_make_one() {
        let mut shaped = Arc::into_inner(shaped("ab", &[])).unwrap();
        let mut layout = Arc::into_inner(shaped.unwrapped_layout).unwrap();
        let mut glyphs = std::mem::take(&mut layout.runs[0].glyphs).into_vec();
        let first = glyphs[0].clone();
        glyphs.insert(
            1,
            ShapedGlyph {
                position: point(px(4.0), px(0.0)),
                ..first
            },
        );
        layout.runs[0].glyphs = glyphs.into_iter().collect();
        shaped.unwrapped_layout = Arc::new(layout);
        let laid = laid_out(point(px(0.0), px(0.0)), px(20.0), &[Arc::new(shaped)]);
        let bytes: Vec<Range<usize>> = laid.iter().map(|laid| laid.bytes.clone()).collect();
        assert_eq!(bytes, [0..1, 1..2]);
        assert_eq!(laid[0].bounds.size.width, px(10.0));
    }

    /// A drag of the comparison's edge is remembered only when it changed the height, so one
    /// that a short window held at its largest keeps the taller height remembered before.
    #[test]
    fn only_a_changed_comparison_height_is_remembered() {
        let drag = |pressed, height| Edge::Comparison {
            top: 67.0,
            pressed,
            height,
        };
        assert_eq!(drag(450.0, 450.0).changed_height(), None);
        assert_eq!(drag(450.0, 450.2).changed_height(), None);
        assert_eq!(drag(450.0, 520.0).changed_height(), Some(520.0));
        assert_eq!(Edge::Divider.changed_height(), None);
    }
}
