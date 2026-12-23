//! A changed image's comparison above its diff: each version beside the other under its label,
//! and the line under both, as [`review_ui::paint::images`] says.
//!
//! gpui draws a raster as a [`RenderImage`] of BGRA pixels: each of the model's drawings is
//! converted on a thread of its own the first time it would draw, its place staying empty until
//! the conversion lands, and installed once; a few convert at a time, and the rest wait for a
//! later frame.
//! One with tinted pixels converts again when it shows at a size that asks for larger or smaller
//! spots, the image before showing until that lands.
//! A converted drawing whose raster the model let go of, the comparison's or the page viewer's,
//! is dropped at once, from the sprite atlas too, while a conversion still running stays until
//! it lands, so a raster the model holds again meanwhile never converts twice.
//! An image draws only for a raster of the comparison shown, never under another file.

use std::borrow::Cow;
use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::prelude::*;
use gpui::{
    Context, Div, MouseButton, MouseDownEvent, ObjectFit, RenderImage, Window, div, img, px,
};
use gpui_component::{h_flex, v_flex};
use image::RgbaImage;
use review_ui::images::{DISPLAY_EDGE, Drawing, Extent, Raster, Spot, fitted};
use review_ui::model::Model;
use review_ui::paint::Palette;
use review_ui::paint::images::{self, VersionPaint};
use review_ui::scroll;

use super::render::GRID;
use super::select::Edge;
use super::{ReviewApp, ink};
use crate::color::to_gpui;

/// A drawing as gpui draws it.
struct Rendered {
    /// What the model draws, held so nothing else takes its address while it is cached.
    drawing: Drawing,
    /// The spot of its changed pixels in the last conversion that started.
    spot: Spot,
    /// Whether that conversion still runs.
    converting: bool,
    /// Its image, once a conversion landed.
    image: Option<Arc<RenderImage>>,
}

/// How many rasters convert at a time, so a viewer full of pages never holds a copy of every
/// page at once on top of the model's.
const CONVERTING: usize = 2;

/// The drawings converted for gpui.
#[derive(Default)]
pub(super) struct Images {
    rendered: Vec<Rendered>,
    /// The images that others with other spots replaced, to drop from the atlas.
    replaced: Vec<Arc<RenderImage>>,
    /// Whether a drawing this frame drew waits for a conversion to start, as many converting as
    /// may.
    deferred: bool,
}

impl Images {
    /// Drops the converted drawings whose raster the model no longer holds, from the sprite
    /// atlas too, and the images replaced since, as a frame starts.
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

    /// Lets go of the converted drawings whose raster is not `held`, keeping those that still
    /// convert; returns their images and those replaced, to drop from the atlas.
    fn release(&mut self, held: &[&Raster]) -> Vec<Arc<RenderImage>> {
        let mut released = std::mem::take(&mut self.replaced);
        self.rendered.retain_mut(|rendered| {
            let keep = rendered.converting
                || held
                    .iter()
                    .any(|raster| Arc::ptr_eq(raster, &rendered.drawing.raster));
            if !keep {
                released.extend(rendered.image.take());
            }
            keep
        });
        released
    }

    /// Whether a conversion runs or waits to start, which QA mode waits for.
    pub(super) fn converting(&self) -> bool {
        self.deferred || self.rendered.iter().any(|rendered| rendered.converting)
    }

    /// Whether the conversion of `drawing` with spots as large as `spot` is to start, noting it
    /// as running then: it has none yet or one with other spots, none of it runs, and no more
    /// convert than may, which otherwise leaves it to a later frame.
    fn starts(&mut self, drawing: &Drawing, spot: Spot) -> bool {
        let converting = self.rendered.iter().filter(|rendered| rendered.converting);
        let full = converting.count() >= CONVERTING;
        let found = self.find(drawing);
        if found.is_some_and(|rendered| rendered.converting || rendered.spot == spot) {
            return false;
        }
        if full {
            self.deferred = true;
            return false;
        }
        match self.find(drawing) {
            Some(rendered) => {
                rendered.spot = spot;
                rendered.converting = true;
            }
            None => self.rendered.push(Rendered {
                drawing: drawing.clone(),
                spot,
                converting: true,
                image: None,
            }),
        }
        true
    }

    /// `drawing`'s entry, if it ever converted.
    fn find(&mut self, drawing: &Drawing) -> Option<&mut Rendered> {
        self.rendered
            .iter_mut()
            .find(|rendered| rendered.drawing.same(drawing))
    }

    /// Installs `image`, which the running conversion of `drawing` made.
    fn install(&mut self, drawing: &Drawing, image: Arc<RenderImage>) {
        if let Some(rendered) = self.find(drawing) {
            rendered.converting = false;
            let replaced = rendered.image.replace(image);
            self.replaced.extend(replaced);
        }
    }

    /// The image of `drawing`, once converted, to show as large as `shown`, a small one grown
    /// for sharpness when `grow`; the first time, and once that size asks for other spots, the
    /// conversion starts on a thread of its own, and the image before shows until it lands.
    pub(super) fn image(
        &mut self,
        drawing: &Drawing,
        shown: Extent,
        grow: bool,
        window: &Window,
        cx: &mut Context<ReviewApp>,
    ) -> Option<Arc<RenderImage>> {
        let device = |side: f32| {
            u32::try_from(scroll::whole(side * window.scale_factor())).unwrap_or(u32::MAX)
        };
        let spot = drawing.spot(device(shown.width), device(shown.height));
        if self.starts(drawing, spot) {
            let (sender, receiver) = futures_channel::oneshot::channel();
            std::thread::spawn({
                let drawing = drawing.clone();
                move || {
                    // The window is gone once the app quits; nothing waits for this.
                    sender.send(bgra(drawing.picture(spot), grow)).ok();
                }
            });
            let drawing = drawing.clone();
            cx.spawn(async move |this, cx| {
                let Ok(image) = receiver.await else {
                    return;
                };
                this.update(cx, |this, cx| {
                    this.images.install(&drawing, image);
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        self.find(drawing)?.image.clone()
    }
}

/// `picture` as gpui draws it, its red and blue swapped; when `grow`, a small one grown by a
/// whole number of pixels for each, as large as fits the display edge, so gpui, which samples
/// smoothly, only scales it down and its pixels stay sharp.
fn bgra(picture: Cow<'_, RgbaImage>, grow: bool) -> Arc<RenderImage> {
    let (width, height) = picture.dimensions();
    let factor = if grow {
        (DISPLAY_EDGE / width.max(height).max(1)).max(1)
    } else {
        1
    };
    let mut pixels = if factor > 1 {
        image::imageops::resize(
            &*picture,
            width * factor,
            height * factor,
            image::imageops::FilterType::Nearest,
        )
    } else {
        picture.into_owned()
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
        // The images take what the bars and the hairline leave.
        let pane = self.diff_width_in(f32::from(window.viewport_size().width));
        let room = Extent {
            width: ((pane - gap * 3.0) / 2.0).max(0.0),
            height: (height - bar * 2.0 - 1.0).max(0.0),
        };
        let base = self.comparison_half(&shown.base, room, &colors, window, cx);
        let head = self.comparison_half(&shown.head, room, &colors, window, cx);
        let status = h_flex()
            .h(px(bar))
            .whitespace_nowrap()
            .children(shown.status.into_iter().map(ink::piece));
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
                .child(
                    h_flex()
                        .h(px(room.height))
                        .gap(px(gap))
                        .child(base)
                        .child(head),
                )
                .child(status)
                .child(edge),
        )
    }

    /// One version's half, `room` large: its raster fitted into it, or what shows in its place.
    fn comparison_half(
        &mut self,
        version: &VersionPaint,
        room: Extent,
        colors: &Palette,
        window: &Window,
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
        match (&version.drawing, &version.note) {
            // Empty until its first conversion lands.
            (Some(drawing), _) => {
                let shown = fitted(drawing.raster.width(), drawing.raster.height(), room);
                half.children(
                    self.images
                        .image(drawing, shown, true, window, cx)
                        .map(|image| img(image).object_fit(ObjectFit::Contain).size_full()),
                )
            }
            (None, Some(note)) => half.child(ink::piece(note.clone())),
            (None, None) => half,
        }
    }
}

#[cfg(test)]
mod tests {
    use image::GrayImage;

    use super::*;

    fn drawing() -> Drawing {
        Drawing {
            raster: Arc::new(RgbaImage::new(8, 8)),
            marks: Some(Arc::new(GrayImage::new(8, 8))),
        }
    }

    fn spot(side: u32) -> Spot {
        Spot {
            width: side,
            height: side,
        }
    }

    fn converted(drawing: &Drawing, spot: Spot) -> Arc<RenderImage> {
        bgra(drawing.picture(spot), true)
    }

    /// A raster the model lets go of while it converts and then holds again converts once, and
    /// it goes, from the atlas too, as soon as the model lets go of it, while another raster
    /// still converts.
    #[test]
    fn a_conversion_is_kept_until_it_lands() {
        let shown = drawing();
        let mut images = Images::default();
        assert!(images.starts(&shown, spot(1)));

        assert_eq!(images.release(&[]).len(), 0);
        assert!(
            !images.starts(&shown, spot(1)),
            "a second conversion started"
        );
        let image = converted(&shown, spot(1));
        images.install(&shown, Arc::clone(&image));
        assert!(!images.starts(&shown, spot(1)), "it converted again");

        let next = drawing();
        assert!(images.starts(&next, spot(1)));
        let released = images.release(&[&next.raster]);
        assert_eq!(released.len(), 1);
        assert!(released.iter().all(|gone| Arc::ptr_eq(gone, &image)));
        assert!(images.find(&next).is_some_and(|next| next.converting));
    }

    /// A drawing whose changed pixels are due other spots keeps its image until the one with
    /// those lands and replaces it, and converts again when others yet are due by then.
    #[test]
    fn an_image_with_other_spots_replaces_the_one_before() {
        let shown = drawing();
        let mut images = Images::default();
        let before = converted(&shown, spot(1));
        assert!(images.starts(&shown, spot(1)));
        images.install(&shown, Arc::clone(&before));

        assert!(images.starts(&shown, spot(2)));
        assert!(
            !images.starts(&shown, spot(3)),
            "two conversions of one drawing"
        );
        assert_eq!(images.release(&[&shown.raster]).len(), 0);
        let image = images.find(&shown).and_then(|shown| shown.image.clone());
        assert!(image.is_some_and(|image| Arc::ptr_eq(&image, &before)));

        images.install(&shown, converted(&shown, spot(2)));
        let released = images.release(&[&shown.raster]);
        assert_eq!(released.len(), 1);
        assert!(released.iter().all(|gone| Arc::ptr_eq(gone, &before)));
        assert!(images.starts(&shown, spot(3)));
    }

    /// A small raster grows by whole pixels, each a sharp block of its color, up to the display
    /// edge.
    #[test]
    fn a_small_raster_grows_sharp() {
        let mut raster = RgbaImage::new(2, 1);
        raster.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        raster.put_pixel(1, 0, image::Rgba([0, 0, 255, 255]));
        let grown = bgra(Cow::Owned(raster), true);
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
