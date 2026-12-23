//! The page viewer, in place of the diff while it shows: the line over its rows with the control
//! back to the text, and each row [`review_ui::paint::pages`] lays out, base beside head.
//!
//! The viewport is measured as gpui lays it out and handed to the model in the next frame's
//! layout phase, which lays the rows out again when it changed; a frame that finds it changed
//! lays out again, as one whose lists moved does.
//! The wheel over it scrolls every row and pans both columns together, a mouse wheel's notches
//! gliding as over the lists.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use gpui::prelude::*;
use gpui::{
    Context, Div, IsZero as _, Pixels, ScrollEvent, ScrollSource, Size, Stateful, Window, canvas,
    div, img, px,
};
use gpui_component::{h_flex, v_flex};
use review_ui::model::{Action, Viewport};
use review_ui::paint::pages::{self, PagePlace, SidePaint};
use review_ui::paint::{Palette, Piece};

use super::images::device_pixels;
use super::render::GRID;
use super::{ReviewApp, ink, scroll};
use crate::color::to_gpui;

/// The room above each row, under the last, and around and between the columns.
const GAP: f32 = GRID * 3.0;

/// The room on either side of a [`view_pages_button`]'s label.
const BUTTON_PADDING: f32 = GRID * 2.0;

/// The width a [`view_pages_button`] labelled `label` takes with the window's text `cell` wide.
pub(super) fn view_pages_width(label: &str, cell: f32) -> f32 {
    review_ui::scroll::float(review_ui::paint::display::display_width(label)) * cell
        + 2.0 * BUTTON_PADDING
}

/// The page viewer's viewport as gpui laid it out last.
pub(super) type Measured = Rc<Cell<Option<Size<Pixels>>>>;

/// A control labelled `label` that opens the page viewer, or closes it, as `P` does.
pub(super) fn view_pages_button(
    label: &'static str,
    colors: &Palette,
    cx: &mut Context<ReviewApp>,
) -> Stateful<Div> {
    // The label keeps the width of its text, so a test sees where it ends.
    div()
        .id(label)
        .flex()
        .px(px(BUTTON_PADDING))
        .text_color(to_gpui(colors.accent))
        .cursor_pointer()
        .hover(|button| button.bg(to_gpui(colors.hairline)))
        .debug_selector(|| "view-pages".to_owned())
        .child(
            div()
                .flex_none()
                .debug_selector(|| "view-pages-label".to_owned())
                .child(label),
        )
        .on_click(cx.listener(|this, _, window, cx| {
            this.dispatch(Action::ViewPages, window, cx);
        }))
}

impl ReviewApp {
    /// The page viewer's viewport as gpui laid it out last, with the label and gap sizes the
    /// rows are laid out in, while the viewer shows.
    pub(super) fn pages_viewport(&self) -> Option<Viewport> {
        let size = self.pages_measured.get().filter(|_| self.viewing_pages())?;
        Some(Viewport {
            width: f32::from(size.width),
            height: f32::from(size.height),
            label: self.sizes().bar(),
            gap: GAP,
        })
    }

    /// The page viewer: the line over its rows and the rows in view.
    pub(super) fn render_pages(&mut self, window: &Window, cx: &mut Context<Self>) -> Div {
        let colors = self.palette();
        let shown = pages::pages(self, &colors);
        let bar = self.sizes().bar();
        let back = view_pages_button("Back to the text", &colors, cx);
        let header = h_flex()
            .flex_none()
            .h(px(bar))
            .px(px(GAP))
            .gap(px(GRID * 2.0))
            .whitespace_nowrap()
            .bg(to_gpui(colors.surface))
            .text_size(px(self.sizes().ui_size()))
            .children(
                shown
                    .iter()
                    .flat_map(|shown| shown.header.clone())
                    .map(ink::piece),
            )
            .child(div().flex_1())
            .child(back);
        let measured = Rc::clone(&self.pages_measured);
        let measure = canvas(
            move |bounds, _, _| measured.set(Some(bounds.size)),
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0();
        let app = cx.entity().downgrade();
        let wheel = scroll::wheel_capture(app, |this, event, line_height, window, cx| {
            this.wheel_pages(event, line_height, window, cx);
        });
        let mut viewport = div()
            .id("pages")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .bg(to_gpui(colors.background))
            .text_size(px(self.sizes().ui_size()))
            .child(measure)
            .child(wheel);
        for row in shown.map(|shown| shown.rows).unwrap_or_default() {
            for side in [&row.base, &row.head] {
                viewport = viewport.children(self.page_side(side, bar, &colors, window, cx));
            }
        }
        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(header)
            .child(viewport)
    }

    /// One side of a row: its label, its page with its render once converted, and what shows in
    /// the page's place.
    fn page_side(
        &mut self,
        side: &SidePaint,
        label: f32,
        colors: &Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<Div> {
        let at = side.label_at;
        let mut drawn = vec![
            h_flex()
                .absolute()
                .left(px(at.x))
                .top(px(at.y))
                .h(px(label))
                .whitespace_nowrap()
                .children(side.label.iter().cloned().map(ink::piece)),
        ];
        let note = |note: &Piece| ink::piece(note.clone());
        match side.page {
            Some(PagePlace { clip, page }) => {
                // At the raster's own size: the page draws scaled anyway, and a copy grown for
                // sharpness would take several times its memory for every page kept.
                let shown = device_pixels(page.size.width, window);
                let image = side
                    .drawing
                    .as_ref()
                    .and_then(|drawing| self.images.image(drawing, shown, false, cx));
                let page = div()
                    .absolute()
                    .left(px(page.origin.x - clip.origin.x))
                    .top_0()
                    .w(px(page.size.width))
                    .h(px(page.size.height))
                    .flex()
                    .items_center()
                    .justify_center()
                    // The hairline's tone until the page renders, as the comparison's halves,
                    // and around it after, so a white page shows its edge on a light theme.
                    .bg(to_gpui(colors.hairline))
                    .border_1()
                    .border_color(to_gpui(colors.hairline))
                    .children(image.map(|image| img(image).size_full()))
                    .children(side.note.as_ref().map(note));
                drawn.push(
                    div()
                        .absolute()
                        .left(px(clip.origin.x))
                        .top(px(clip.origin.y))
                        .w(px(clip.size.width))
                        .h(px(clip.size.height))
                        .overflow_hidden()
                        .child(page),
                );
            }
            None => drawn.extend(
                side.note
                    .as_ref()
                    .map(|shown| note(shown).absolute().left(px(at.x)).top(px(at.y + label))),
            ),
        }
        drawn
    }

    /// The wheel over the page viewer, `line_height` pixels to a line: a sideways turn, or one
    /// with Shift, pans, and the larger of a diagonal turn's moves goes. A mouse wheel's notches
    /// glide, as over the lists.
    fn wheel_pages(
        &mut self,
        event: &ScrollEvent,
        line_height: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta = event.delta.pixel_delta(line_height);
        let (across, down) = if event.modifiers.shift && delta.x.is_zero() {
            (delta.y, Pixels::ZERO)
        } else if delta.x.abs() > delta.y.abs() {
            (delta.x, Pixels::ZERO)
        } else {
            (Pixels::ZERO, delta.y)
        };
        // A touchpad's or a touchscreen's scroll moves by its pixels, with momentum of its own.
        let glide =
            (!event.delta.precise() && event.source != ScrollSource::Touch).then(Instant::now);
        self.update_model(window, cx, |model| {
            model.wheel_pages(-f32::from(down), -f32::from(across), glide);
        });
    }
}
