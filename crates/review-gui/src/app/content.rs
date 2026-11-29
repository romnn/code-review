//! Text a reviewer may select outside the diff and the buffer: the tree's names and the values
//! the file header, the bottom bar, the title bar and the overview show; the pointer over them,
//! mapped through the text gpui laid out; and the right-click menu that copies.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    Bounds, Context, Div, HighlightStyle, MouseButton, MouseDownEvent, Pixels, Point, StyledText,
    TextLayout, anchored, canvas, deferred, div, point, px,
};
use gpui_component::v_flex;
use review_ui::model::{CopyItem, TextPress};
use review_ui::paint::{Piece, Source};
use review_ui::text::{Column, Pane, TextPos};

use super::render::GRID;
use super::{ReviewApp, ink};
use crate::color::to_gpui;

/// A piece a reviewer may select, as the last frame painted it.
#[derive(Clone)]
pub(super) struct Painted {
    /// Where its text comes from.
    source: Source,
    /// Its text as gpui laid it out.
    layout: TextLayout,
}

/// The pieces a reviewer may select that the last frame painted, in paint order.
pub(super) type Contents = Rc<RefCell<Vec<Painted>>>;

/// The right-click menu: where it opened, the row of the pane it opened over, and what it
/// offers.
pub(super) struct CopyMenu {
    position: Point<Pixels>,
    over: Option<Pane>,
    row: usize,
    items: Vec<CopyItem>,
}

/// The point of `bounds` nearest `position`, so a drag past a piece maps to its edge.
fn clamp(position: Point<Pixels>, bounds: Bounds<Pixels>) -> Point<Pixels> {
    point(
        position.x.clamp(bounds.left(), bounds.right()),
        position.y.clamp(bounds.top(), bounds.bottom() - px(1.0)),
    )
}

impl Painted {
    /// The place in its source's text at `position`, which lies within its bounds.
    fn pos(&self, position: Point<Pixels>) -> TextPos {
        let (Ok(index) | Err(index)) = self.layout.index_for_position(position);
        TextPos {
            row: self.source.row,
            col: self.source.byte_at_shown(index),
        }
    }
}

impl ReviewApp {
    /// `piece` as an element; one a reviewer may select shows the selection over it, is noted
    /// where it paints, and takes presses and right clicks on its text.
    pub(super) fn content(&self, piece: Piece, cx: &mut Context<Self>) -> Div {
        let Piece {
            text,
            color,
            weight,
            italic,
            source,
        } = piece;
        let element = div()
            .text_color(to_gpui(color))
            .when_some(ink::weight(weight), gpui::Styled::font_weight)
            .when(italic, gpui::Styled::italic);
        let Some(source) = source else {
            return element.child(text);
        };
        let selected = source.selected_shown(self.selection).map(|range| {
            let style = HighlightStyle {
                background_color: Some(to_gpui(self.palette().selection)),
                ..HighlightStyle::default()
            };
            (range, style)
        });
        let text = StyledText::new(text).with_highlights(selected);
        let layout = text.layout().clone();
        let contents = Rc::clone(&self.contents);
        // Noted once the text before it is laid out, so only what paints is ever hit.
        let note = canvas(
            move |_, _, _| {
                contents.borrow_mut().push(Painted {
                    source: *source,
                    layout,
                });
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full();
        element
            .relative()
            .child(text)
            .child(note)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    let Some(painted) = this.content_at(event.position) else {
                        return;
                    };
                    // The text has the press before the tree row or the title bar around it.
                    cx.stop_propagation();
                    let pos = painted.pos(event.position);
                    let press = TextPress {
                        pane: painted.source.pane,
                        column: Column::Whole,
                        pos,
                        screen: pos.row,
                        clicks: event.click_count,
                        extend: event.modifiers.shift,
                    };
                    this.update_model(window, cx, |model| model.press_text(press));
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    let Some(painted) = this.content_at(event.position) else {
                        return;
                    };
                    cx.stop_propagation();
                    let Source { pane, row, .. } = painted.source;
                    this.open_copy_menu(event.position, Some(pane), row, cx);
                }),
            )
    }

    /// The topmost piece a reviewer may select that the last frame painted at `position`.
    fn content_at(&self, position: Point<Pixels>) -> Option<Painted> {
        self.contents
            .borrow()
            .iter()
            .rev()
            .find(|painted| painted.layout.bounds().contains(&position))
            .cloned()
    }

    /// Where a drag of a selection in `pane` to `position` ends: in the piece of the pane the
    /// last frame painted nearest the pointer, a tree row's name or a part of a value, at its
    /// edge when the pointer is past it, so a selection stays in its source and never takes a
    /// tree row's indent or state column.
    pub(super) fn content_drag(&self, pane: Pane, position: Point<Pixels>) -> Option<TextPos> {
        let distance = |painted: &Painted| {
            let bounds = painted.layout.bounds();
            let nearest = clamp(position, bounds);
            let rows = f32::from((position.y - nearest.y).abs());
            let cells = f32::from((position.x - nearest.x).abs());
            (rows, cells)
        };
        let contents = self.contents.borrow();
        let painted = contents
            .iter()
            .filter(|painted| painted.source.pane == pane)
            .min_by(|first, second| {
                let (first_rows, first_cells) = distance(first);
                let (second_rows, second_cells) = distance(second);
                first_rows
                    .total_cmp(&second_rows)
                    .then(first_cells.total_cmp(&second_cells))
            })?;
        Some(painted.pos(clamp(position, painted.layout.bounds())))
    }

    /// Opens the right-click menu at `position` over row `row` of `over`, when it has anything
    /// to offer there.
    pub(super) fn open_copy_menu(
        &mut self,
        position: Point<Pixels>,
        over: Option<Pane>,
        row: usize,
        cx: &mut Context<Self>,
    ) {
        let items = self.copy_items(over);
        self.copy_menu = (!items.is_empty()).then_some(CopyMenu {
            position,
            over,
            row,
            items,
        });
        cx.notify();
    }

    /// The right-click menu, while it is open: a press anywhere else closes it.
    pub(super) fn render_copy_menu(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let menu = self.copy_menu.as_ref()?;
        let colors = self.palette();
        let CopyMenu {
            position,
            over,
            row,
            ..
        } = *menu;
        let items = menu.items.iter().map(|&item| {
            div()
                .id(item.label())
                .px(px(GRID * 3.0))
                .py(px(GRID))
                .cursor_pointer()
                .hover(|hovered| hovered.bg(to_gpui(colors.hairline)))
                .child(item.label())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.copy_menu = None;
                    this.update_model(window, cx, |model| model.copy_item(item, over, row));
                }))
        });
        let list = v_flex()
            .id("copy-menu")
            .occlude()
            .py(px(GRID))
            .bg(to_gpui(colors.raised))
            .border_1()
            .border_color(to_gpui(colors.hairline))
            .text_color(to_gpui(colors.text))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.copy_menu = None;
                cx.notify();
            }))
            .children(items);
        Some(deferred(
            anchored()
                .position(position)
                .snap_to_window_with_margin(px(GRID * 2.0))
                .child(list),
        ))
    }
}
