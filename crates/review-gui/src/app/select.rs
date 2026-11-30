//! The mouse over text: finding the text under the pointer in the diff, the buffer and the
//! panes around them for the model's selection, and dragging the divider between the files and
//! the diff and the edge under the comparison.

use std::cell::{RefCell, RefMut};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::time::Instant;

use gpui::prelude::*;
use gpui::{
    Bounds, Context, Div, Hsla, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point,
    StyledText, TextLayout, Window, canvas, div, fill, point, px,
};
use gpui_component::scroll::ScrollbarHandle as _;
use review_ui::model::{Clickable, DrawnText, Hit, Model, TextPress, Updated, list_of};
use review_ui::paint::Piece;
use review_ui::rows::Body;
use review_ui::text::{Column, Pane, TextPos};

use crate::color::to_gpui;

use super::measure::{DIVIDER, FRAME};
use super::{ReviewApp, scroll};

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
        let middle =
            viewport.left() + px(FRAME) + (viewport.size.width - px(FRAME + DIVIDER)) / 2.0;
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
        let painted_in = match self.rows.row_on_screen(row).map(|row| &row.body) {
            Some(Body::Pair(_)) if pane == Pane::Diff => column,
            _ => Column::Whole,
        };
        // The byte of the painted text under the pointer; the layout is of the shown text,
        // whose placeholders and tabs are longer than what they stand for. One of the diff's
        // own rows is laid out as the text around the lists is.
        let note = match self.rows.screen.get(row) {
            Some(piece)
                if pane == Pane::Diff
                    && self
                        .rows
                        .rows
                        .get(piece.row)
                        .is_some_and(|row| !row.is_code()) =>
            {
                Some(piece.row)
            }
            _ => None,
        };
        let byte = match note {
            // Nothing before its text, as on a hunk header's glyph.
            Some(note) => self.around.borrow().get(&(pane, note)).and_then(|shown| {
                let bounds = shown
                    .pieces
                    .iter()
                    .map(TextLayout::bounds)
                    .reduce(|one, other| one.union(&other))?;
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
                self.diff_pos(row, column, hit)?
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
        let Piece {
            text,
            color,
            weight,
            italic,
        } = piece;
        self.around_text(pane, row, StyledText::new(text))
            .text_color(to_gpui(color))
            .when_some(super::ink::weight(weight), gpui::Styled::font_weight)
            .when(italic, gpui::Styled::italic)
    }

    /// `piece` as text of row `row` of the overlay open, as [`Self::around_piece`] lays out a
    /// piece.
    pub(super) fn overlay_piece(&self, row: usize, piece: Piece) -> Div {
        self.around_piece(Pane::Overlay, row, piece)
    }

    /// `piece`, text of the diff's own row `row` from the review, such as a path, as the
    /// review shows it, laid out as [`Self::around_piece`] lays out a piece.
    pub(super) fn note_piece(&self, row: usize, piece: Piece) -> Div {
        self.around_piece(Pane::Diff, row, super::ink::shown_text(piece))
    }

    /// `styled` as text of row `row` of `pane`, as [`Self::around_piece`] lays out a piece.
    pub(super) fn around_text(&self, pane: Pane, row: usize, styled: StyledText) -> Div {
        let layout = styled.layout().clone();
        let (kept, read) = (Rc::clone(&self.around), Rc::clone(&self.around));
        // In the diff, only a selection of the row alone shows on one of its own rows: one
        // across rows copies the code alone.
        let selection = self.selection.filter(|selection| {
            let (start, end) = selection.ordered();
            selection.pane == pane && (pane != Pane::Diff || start.row == end.row)
        });
        let color = to_gpui(self.palette().selection_tint(self));
        // Kept once gpui places the text where it shows, so a row of a list measured without
        // being drawn, or one scrolled out of its pane, is never kept; the selected part paints
        // over the piece's background, under its text.
        let keep = canvas(
            move |bounds, window, _| {
                let mut shown = keep_shown(&kept, (pane, row), bounds, window)?;
                shown.pieces.push(layout);
                Some(shown.pieces.len() - 1)
            },
            move |_, index, window, _| {
                let around = read.borrow();
                let (Some(selection), Some(index), Some(shown)) =
                    (selection, index, around.get(&(pane, row)))
                else {
                    return;
                };
                let (Some(layout), Some(&start)) =
                    (shown.pieces.get(index), shown.starts.get(index))
                else {
                    return;
                };
                let Some(bytes) = selection.range_in_row(shown.row, shown.text.len()) else {
                    return;
                };
                let from = bytes.start.max(start) - start;
                let to = bytes.end.min(start + layout.len()).saturating_sub(start);
                if from < to {
                    paint_selected(window, layout, from..to, color);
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
                if let Some(mut shown) = keep_shown(&kept, (pane, row), bounds, window) {
                    shown.bounds = Some(bounds);
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0()
    }

    /// The place in the text the last frame drew in `pane`, one of the panes around the lists,
    /// at window position `position`, in the part of a row that shows there; with `clamp`, as
    /// a drag goes on, also off every row: in the nearest one, above them all at the start of
    /// the first and below them at the end of the last.
    fn around_pos(&self, pane: Pane, position: Point<Pixels>, clamp: bool) -> Option<TextPos> {
        let around = self.around.borrow();
        let mut rows: Vec<(usize, &AroundRow, Bounds<Pixels>)> = around
            .iter()
            .filter(|((shown, _), _)| *shown == pane)
            .filter_map(|(_, shown)| {
                let text = shown.pieces.iter().map(TextLayout::bounds);
                let bounds = shown
                    .bounds
                    .or_else(|| text.reduce(|one, other| one.union(&other)))?
                    .intersect(&shown.clip);
                (!bounds.is_empty()).then_some((shown.row, shown, bounds))
            })
            .collect();
        rows.sort_by_key(|&(row, _, _)| row);
        if let Some(&(row, shown, _)) = rows
            .iter()
            .find(|(_, _, bounds)| bounds.contains(&position))
        {
            let col = shown.col_at(position);
            return Some(TextPos { row, col });
        }
        if !clamp {
            return None;
        }
        let (&(first, _, top), &(last, shown, bottom)) = (rows.first()?, rows.last()?);
        if position.y < top.top() {
            return Some(TextPos { row: first, col: 0 });
        }
        if position.y >= bottom.bottom() {
            let col = shown.text.len();
            return Some(TextPos { row: last, col });
        }
        let off = |bounds: &Bounds<Pixels>| {
            let y = position.y.clamp(bounds.top(), bounds.bottom());
            f32::from((y - position.y).abs())
        };
        let &(row, shown, bounds) = rows
            .iter()
            .min_by(|(_, _, one), (_, _, other)| off(one).total_cmp(&off(other)))?;
        let inside = point(
            position.x.clamp(bounds.left(), bounds.right() - px(1.0)),
            position.y.clamp(bounds.top(), bounds.bottom() - px(1.0)),
        );
        Some(TextPos {
            row,
            col: shown.col_at(inside),
        })
    }

    /// An empty element after everything else that, once gpui laid the frame out, puts
    /// together each row of the panes around the lists and each of the diff's own rows from
    /// its pieces and hands the model their text; when that drops a selection whose text
    /// changed, the next frame shows it gone. Only the rows that show are handed over, numbered
    /// as [`shown_rows`] says.
    pub(super) fn around_check(cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity().downgrade();
        canvas(
            move |_, window, cx| {
                let dropped = this
                    .update(cx, |this, cx| {
                        let mut around = this.around.borrow_mut();
                        for row in around.values_mut() {
                            (row.text, row.starts) = row_text(&row.pieces);
                        }
                        let panes = Pane::AROUND.into_iter().chain([Pane::Diff]);
                        let shown: Vec<_> = panes
                            .map(|pane| {
                                let mut placed: Vec<usize> = around
                                    .keys()
                                    .filter(|(at, _)| *at == pane)
                                    .map(|&(_, row)| row)
                                    .collect();
                                placed.sort_unstable();
                                let first = placed.first().copied().unwrap_or(0);
                                let mut rows = Vec::new();
                                for (key, row) in placed.iter().zip(shown_rows(pane, &placed)) {
                                    let Some(shown) = around.get_mut(&(pane, *key)) else {
                                        continue;
                                    };
                                    shown.row = row;
                                    rows.resize(row - first, String::new());
                                    rows.push(shown.text.clone());
                                }
                                (pane, DrawnText { first, rows })
                            })
                            .collect();
                        drop(around);
                        let Updated { value, effects } = this.driver.update(|model| {
                            shown.into_iter().fold(false, |dropped, (pane, rows)| {
                                model.show_text(pane, rows) || dropped
                            })
                        });
                        this.run(effects, window, cx);
                        value == Some(true)
                    })
                    .unwrap_or(false);
                if dropped {
                    window.request_animation_frame();
                }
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
        // A shift-click extends a selection in its own column; anything else starts in the
        // column under the pointer.
        let column = match self.selection {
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
            clicks: event.click_count,
            extend: event.modifiers.shift,
            target,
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

    /// What a press of the main button on `target`, in the overlay, does: it starts the press
    /// there, which the overlay's text under it does not then start again.
    pub(super) fn press_target(
        target: Clickable,
        cx: &mut Context<Self>,
    ) -> impl Fn(&MouseDownEvent, &mut Window, &mut gpui::App) + 'static {
        cx.listener(move |this, event, window, cx| {
            cx.stop_propagation();
            this.mouse_down(Pane::Overlay, Some(target.clone()), event, window, cx);
        })
    }

    /// `owner`, an element over the whole window that keeps the pointer from the window's own
    /// handlers under it, made to follow a drag over it to the release itself.
    pub(super) fn follows_drags(owner: Div, cx: &mut Context<Self>) -> Div {
        owner
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.mouse_up(window, cx)),
            )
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
                    cx.notify();
                }
            }
            return;
        }
        let Some(pane) = self.dragging else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.update_model(window, cx, Model::drop_drag);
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
            .selection
            .map_or(Column::Whole, |selection| selection.column);
        let found = match list_of(pane) {
            Some(_) => self
                .text_pos(pane, column, event.position)
                .map(|(pos, _)| pos),
            None => self.around_pos(pane, event.position, true),
        };
        if let Some(pos) = found
            && self
                .selection
                .is_some_and(|selection| selection.pane == pane && selection.head != pos)
        {
            self.update_model(window, cx, |model| model.drag_text(pane, pos));
        }
    }

    /// The button came up: an edge's drag is remembered, a dragged selection ends, and a press
    /// that selected nothing acts as a click.
    pub(super) fn mouse_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let resized = self.resizing.take();
        self.update_model(window, cx, |model| {
            if let Some(edge) = resized {
                remember(model, edge);
            }
            model.release_text();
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
    /// The part of the window it shows in, where its pane clips it.
    clip: Bounds<Pixels>,
    /// Where it was placed, where it is a row of its own; else it is where its pieces are.
    bounds: Option<Bounds<Pixels>>,
    /// Its pieces, in order.
    pieces: Vec<TextLayout>,
    /// Its text as drawn, once the frame is laid out; see [`row_text`].
    text: String,
    /// Where each piece's text starts in `text`.
    starts: Vec<usize>,
}

impl AroundRow {
    /// The byte of the row's text at `position`: in the piece placed there, or after the last
    /// piece placed before it in reading order, by both coordinates, as where labels wrap.
    ///
    /// A row of its own is one line, read by `position`'s x alone, so the padding above and
    /// below its text counts as the text beside it.
    fn col_at(&self, position: Point<Pixels>) -> usize {
        let mut col = 0;
        for (layout, &start) in self.pieces.iter().zip(&self.starts) {
            let bounds = layout.bounds();
            let position = if self.bounds.is_some() {
                let y = position.y.max(bounds.top()).min(bounds.bottom() - px(1.0));
                point(position.x, y)
            } else {
                position
            };
            if bounds.contains(&position) {
                let index = match layout.index_for_position(position) {
                    Ok(index) | Err(index) => index,
                };
                return start + index;
            }
            let before = bounds.bottom() <= position.y
                || (bounds.top() <= position.y && bounds.right() <= position.x);
            if before {
                col = col.max(start + layout.len());
            }
        }
        col
    }
}

/// The rows of `pane`'s text that the rows placed under `keys`, in order, are: around the
/// lists, one after the other from the first, whatever is scrolled away between them; in the
/// diff, its own rows, which keep their places among its rows of code.
fn shown_rows(pane: Pane, keys: &[usize]) -> Vec<usize> {
    let first = keys.first().copied().unwrap_or(0);
    if pane == Pane::Diff {
        keys.to_vec()
    } else {
        (first..).take(keys.len()).collect()
    }
}

/// The row `key` kept in `kept`, from the first of its parts gpui placed in `bounds` where it
/// shows in `window`; none for a part that shows nowhere, as one scrolled out of its pane.
fn keep_shown<'a>(
    kept: &'a RefCell<HashMap<(Pane, usize), AroundRow>>,
    key: (Pane, usize),
    bounds: Bounds<Pixels>,
    window: &Window,
) -> Option<RefMut<'a, AroundRow>> {
    let clip = window.content_mask().bounds;
    if bounds.intersect(&clip).is_empty() {
        return None;
    }
    Some(RefMut::map(kept.borrow_mut(), |kept| {
        let shown = kept.entry(key).or_default();
        shown.clip = clip;
        shown
    }))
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

/// A row's text as drawn from its laid-out `pieces`, a space between two with room between
/// them, and where each piece's text starts in it.
fn row_text(pieces: &[TextLayout]) -> (String, Vec<usize>) {
    let mut text = String::new();
    let mut starts = Vec::with_capacity(pieces.len());
    let mut end: Option<Pixels> = None;
    for layout in pieces {
        let left = layout.position_for_index(0).map(|at| at.x);
        // A piece apart from the one before, or on a line of its own, follows a space.
        if let (Some(end), Some(left)) = (end, left)
            && layout.len() > 0
            && (left - end).abs() > px(1.0)
        {
            text.push(' ');
        }
        starts.push(text.len());
        text.push_str(&layout.text());
        if layout.len() > 0 {
            end = layout.position_for_index(layout.len()).map(|at| at.x);
        }
    }
    (text, starts)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// An overlay hands over the rows it shows one after the other, so a drag from a picker's
    /// last entry on screen to its footer copies no lines for the entries scrolled away; the
    /// diff's own rows keep their places.
    #[test]
    fn rows_around_the_lists_follow_the_rows_shown() {
        let keys = [0, 1, 2, 300, 301];
        assert_eq!(shown_rows(Pane::Overlay, &keys), [0, 1, 2, 3, 4]);
        assert_eq!(shown_rows(Pane::Tree, &[4, 5, 6]), [4, 5, 6]);
        assert_eq!(shown_rows(Pane::Diff, &keys), keys);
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
