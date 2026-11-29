//! A changed image's comparison above its diff: each version beside the other under its label,
//! and the line under both, as [`review_ui::paint::images`] says.
//!
//! gpui draws a raster as a [`RenderImage`] of BGRA pixels: each of the model's rasters is
//! converted on a thread of its own the first time it would draw, its place staying empty until
//! the conversion lands, and installed once; a few convert at a time, and the rest wait for a
//! later frame.
//! A converted raster the model let go of, the comparison's or the page viewer's, is dropped at
//! once, from the sprite atlas too, while a conversion still running stays until it lands, so a
//! raster the model holds again meanwhile never converts twice.
//! An image draws only for a raster of the comparison shown, never under another file.

use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::prelude::*;
use gpui::{
    Context, Div, MouseButton, MouseDownEvent, ObjectFit, RenderImage, Window, div, img, px,
};
use gpui_component::{h_flex, v_flex};
use review_ui::images::{DISPLAY_EDGE, Raster};
use review_ui::model::Model;
use review_ui::paint::Palette;
use review_ui::paint::images::{self, VersionPaint};

use super::render::GRID;
use super::select::Edge;
use super::{ReviewApp, ink};
use crate::color::to_gpui;

/// A raster as gpui draws it.
struct Rendered {
    /// The model's raster, held so no other raster takes its address while it is cached.
    raster: Raster,
    /// Its image, once converted.
    image: Option<Arc<RenderImage>>,
}

/// What [`Images::find`] found for a raster.
enum Found {
    /// Its image, ready to draw.
    Ready(Arc<RenderImage>),
    /// Its conversion runs.
    Converting,
    /// Nothing yet: its conversion is to start.
    Start,
}

/// How many rasters convert at a time, so a viewer full of pages never holds a copy of every
/// page at once on top of the model's.
const CONVERTING: usize = 2;

/// The rasters converted for gpui.
#[derive(Default)]
pub(super) struct Images {
    rendered: Vec<Rendered>,
    /// Whether a raster this frame drew waits for a conversion to start, as many converting as
    /// may.
    deferred: bool,
}

impl Images {
    /// Drops the converted rasters the model no longer holds, from the sprite atlas too, as a
    /// frame starts.
    pub(super) fn retain(&mut self, model: &Model, window: &mut Window) {
        self.deferred = false;
        let held: Vec<&Raster> = model
            .comparison()
            .into_iter()
            .flat_map(|compared| compared.comparison.rasters())
            .chain(model.page_rasters())
            .collect();
        for image in self.release(&held) {
            // A failure leaves the image in the atlas, which only costs its memory.
            window.drop_image(image).ok();
        }
    }

    /// Lets go of the converted rasters not `held`, keeping the conversions still running;
    /// returns their images, to drop from the atlas.
    fn release(&mut self, held: &[&Raster]) -> Vec<Arc<RenderImage>> {
        let mut released = Vec::new();
        self.rendered.retain(|rendered| {
            let Some(image) = &rendered.image else {
                return true;
            };
            let keep = held
                .iter()
                .any(|raster| Arc::ptr_eq(raster, &rendered.raster));
            if !keep {
                released.push(Arc::clone(image));
            }
            keep
        });
        released
    }

    /// Whether a conversion runs or waits to start, which QA mode waits for.
    pub(super) fn converting(&self) -> bool {
        self.deferred
            || self
                .rendered
                .iter()
                .any(|rendered| rendered.image.is_none())
    }

    /// What there is of `raster`'s image, noting the conversion that [`Found::Start`] asks for,
    /// unless as many convert as may, which leaves it to a later frame.
    fn find(&mut self, raster: &Raster) -> Found {
        let found = self
            .rendered
            .iter()
            .find(|rendered| Arc::ptr_eq(&rendered.raster, raster));
        match found.map(|rendered| rendered.image.clone()) {
            Some(Some(image)) => Found::Ready(image),
            Some(None) => Found::Converting,
            None => {
                let converting = self
                    .rendered
                    .iter()
                    .filter(|rendered| rendered.image.is_none());
                if converting.count() >= CONVERTING {
                    self.deferred = true;
                    return Found::Converting;
                }
                self.rendered.push(Rendered {
                    raster: Arc::clone(raster),
                    image: None,
                });
                Found::Start
            }
        }
    }

    /// Installs `image`, converted from `raster`, unless it has one; returns whether it did.
    fn install(&mut self, raster: &Raster, image: Arc<RenderImage>) -> bool {
        let converting = self
            .rendered
            .iter_mut()
            .find(|rendered| Arc::ptr_eq(&rendered.raster, raster) && rendered.image.is_none());
        let Some(rendered) = converting else {
            return false;
        };
        rendered.image = Some(image);
        true
    }

    /// The image of `raster`, once converted; the first time, the conversion starts on a
    /// thread of its own.
    pub(super) fn image(
        &mut self,
        raster: &Raster,
        cx: &mut Context<ReviewApp>,
    ) -> Option<Arc<RenderImage>> {
        match self.find(raster) {
            Found::Ready(image) => return Some(image),
            Found::Converting => return None,
            Found::Start => {}
        }
        let (sender, receiver) = futures_channel::oneshot::channel();
        std::thread::spawn({
            let raster = Arc::clone(raster);
            move || {
                // The window is gone once the app quits; nothing waits for this.
                sender.send(bgra(&raster)).ok();
            }
        });
        let raster = Arc::clone(raster);
        cx.spawn(async move |this, cx| {
            let Ok(image) = receiver.await else {
                return;
            };
            this.update(cx, |this, cx| {
                if this.images.install(&raster, image) {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        None
    }
}

/// `raster` as gpui draws it: a small one grown by a whole number of pixels for each, as large
/// as fits the display edge, so gpui, which samples smoothly, only scales it
/// down and its pixels stay sharp; and its red and blue swapped.
fn bgra(raster: &Raster) -> Arc<RenderImage> {
    let (width, height) = raster.dimensions();
    let factor = (DISPLAY_EDGE / width.max(height).max(1)).max(1);
    let mut pixels = if factor > 1 {
        image::imageops::resize(
            &**raster,
            width * factor,
            height * factor,
            image::imageops::FilterType::Nearest,
        )
    } else {
        (**raster).clone()
    };
    let (rgba, _) = pixels.as_chunks_mut::<4>();
    for [red, _, blue, _] in rgba {
        std::mem::swap(red, blue);
    }
    Arc::new(RenderImage::new(vec![image::Frame::new(pixels)]))
}

impl ReviewApp {
    /// The comparison above the diff, while the selected file's versions are images or may be:
    /// the labels, both versions fitted into halves of the pane, and the line under them, as
    /// high as [`review_ui::panes::comparison_height`] says whatever it shows, so the rows below
    /// never move when it lands. Its bottom edge drags to set that height.
    pub(super) fn render_comparison(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let colors = self.palette();
        let shown = images::comparison(self, &colors)?;
        let bar = self.sizes().bar();
        let gap = GRID * 3.0;
        let (wanted, active) = match self.resizing {
            Some(Edge::Comparison { height, .. }) => (Some(height), true),
            _ => (self.driver.model().layout.comparison, false),
        };
        let height = self.comparison_height(wanted, window);
        let accent = to_gpui(colors.accent);
        // The bottom edge: a hairline with a wider grip, which lights while it drags; a window
        // with no room to move it gets the hairline alone.
        let drags = self.comparison_drags(window);
        let line = div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .h(px(1.0))
            .bg(if active {
                accent
            } else {
                to_gpui(colors.hairline)
            });
        let edge = div()
            .id("comparison-edge")
            .group("comparison-edge")
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .h(px(GRID + 1.0))
            .child(if drags {
                line.group_hover("comparison-edge", |line| line.bg(accent))
            } else {
                line
            })
            .when(drags, |edge| {
                edge.cursor(gpui::CursorStyle::ResizeUpDown)
                    .child(self.regions.mark("comparison-edge", "ns-resize"))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.press_comparison_edge(f32::from(event.position.y), height, cx);
                        }),
                    )
            });
        let base = self.comparison_half(&shown.base, &colors, cx);
        let head = self.comparison_half(&shown.head, &colors, cx);
        // A PDF's pages open in the viewer from here as `P` opens them.
        let view = self
            .shows_pdf()
            .then(|| super::pages::view_pages_button("View pages", &colors, cx));
        let status = h_flex()
            .h(px(bar))
            .whitespace_nowrap()
            .children(shown.status.into_iter().map(ink::piece))
            .child(div().flex_1())
            .children(view);
        let label = |version: &VersionPaint| {
            h_flex()
                .flex_1()
                .min_w_0()
                .gap(px(GRID * 2.0))
                .whitespace_nowrap()
                .child(ink::piece(version.name.clone()))
                .child(ink::piece(version.detail.clone()).min_w_0().truncate())
        };
        Some(
            v_flex()
                .relative()
                .flex_none()
                .w_full()
                .px(px(gap))
                .h(px(height))
                .overflow_hidden()
                .bg(to_gpui(colors.surface))
                .text_size(px(self.sizes().ui_size()))
                .child(
                    h_flex()
                        .h(px(bar))
                        .gap(px(gap))
                        .child(label(&shown.base))
                        .child(label(&shown.head)),
                )
                // The images take what the bars and the hairline leave.
                .child(
                    h_flex()
                        .h(px((height - bar * 2.0 - 1.0).max(0.0)))
                        .gap(px(gap))
                        .child(base)
                        .child(head),
                )
                .child(status)
                .child(edge),
        )
    }

    /// One version's half: its raster fitted into it, or what shows in its place.
    fn comparison_half(
        &mut self,
        version: &VersionPaint,
        colors: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let half = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            // The hairline's tone, so a white page or image stands out in a light theme too.
            .bg(to_gpui(colors.hairline));
        match (&version.raster, &version.note) {
            // Empty until the raster's conversion lands.
            (Some(raster), _) => half.children(
                self.images
                    .image(raster, cx)
                    .map(|image| img(image).object_fit(ObjectFit::Contain).size_full()),
            ),
            (None, Some(note)) => half.child(ink::piece(note.clone())),
            (None, None) => half,
        }
    }
}

#[cfg(test)]
mod tests {
    use image::RgbaImage;

    use super::*;

    /// A raster the model lets go of while it converts and then holds again converts once, its
    /// image is installed once, and it goes, from the atlas too, as soon as the model lets go
    /// of it, while another raster still converts.
    #[test]
    fn a_conversion_is_kept_until_it_lands_and_installed_once() {
        let raster: Raster = Arc::new(RgbaImage::new(2, 2));
        let mut images = Images::default();
        assert!(matches!(images.find(&raster), Found::Start));

        assert_eq!(images.release(&[]).len(), 0);
        assert!(
            matches!(images.find(&raster), Found::Converting),
            "a second conversion started"
        );
        let first = bgra(&raster);
        assert!(images.install(&raster, Arc::clone(&first)));
        assert!(
            !images.install(&raster, bgra(&raster)),
            "an installed image was replaced"
        );
        assert!(matches!(images.find(&raster), Found::Ready(image) if Arc::ptr_eq(&image, &first)));

        let next: Raster = Arc::new(RgbaImage::new(3, 3));
        assert!(matches!(images.find(&next), Found::Start));
        let released = images.release(&[&next]);
        assert_eq!(released.len(), 1);
        assert!(released.iter().all(|image| Arc::ptr_eq(image, &first)));
        assert!(matches!(images.find(&next), Found::Converting));
    }

    /// A small raster grows by whole pixels, each a sharp block of its color, up to the display
    /// edge.
    #[test]
    fn a_small_raster_grows_sharp() {
        let mut raster = RgbaImage::new(2, 1);
        raster.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        raster.put_pixel(1, 0, image::Rgba([0, 0, 255, 255]));
        let grown = bgra(&Arc::new(raster));
        let frame = grown.as_bytes(0).unwrap();
        let factor = DISPLAY_EDGE / 2;
        assert_eq!(grown.size(0).width.0, i32::try_from(2 * factor).unwrap());
        // BGRA: the last pixel of the red block and the first of the blue one.
        let pixel = |x: u32| {
            let at = usize::try_from(x * 4).unwrap();
            frame.get(at..at + 4).unwrap().to_vec()
        };
        assert_eq!(pixel(factor - 1), [0, 0, 255, 255]);
        assert_eq!(pixel(factor), [255, 0, 0, 255]);
    }
}
