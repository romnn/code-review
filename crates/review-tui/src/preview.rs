//! A changed image as the terminal gets it: a small PNG of at most [`MAX_COLORS`] colors.
//!
//! The terminal may be at the far end of a slow connection, so what goes out is bounded in
//! bytes, whatever the image: [`encode`] gives up pixels until the PNG is within
//! [`MAX_BASE64_BYTES`], and the terminal scales it back up to the image's cells.

use std::borrow::Cow;
use std::collections::HashMap;

use image::{Rgba, RgbaImage};
use review_ui::images::{Drawing, resized};

/// The most base64 bytes one preview takes.
pub const MAX_BASE64_BYTES: usize = 128 * 1024;

/// The most colors a preview keeps, which a byte a pixel can name.
const MAX_COLORS: usize = 256;

/// A pixel that shows nothing.
const CLEAR: [u8; 4] = [0; 4];

/// `drawing` as a PNG `width` × `height` pixels large, or as much smaller as it takes to stay
/// within [`MAX_BASE64_BYTES`], with the spots of its changed pixels as large as that size asks
/// for.
pub fn encode(drawing: &Drawing, mut width: u32, mut height: u32) -> Option<Vec<u8>> {
    loop {
        let picture = drawing.picture(drawing.spot(width, height));
        let preview = if (width, height) == picture.dimensions() {
            picture
        } else {
            Cow::Owned(resized(&picture, width, height)?)
        };
        let png = indexed_png(&preview)?;
        let bytes = base64_simd::STANDARD.encoded_length(png.len());
        if bytes <= MAX_BASE64_BYTES {
            return Some(png);
        }
        // The bytes follow the pixels roughly, so each side gives up its share and a little more.
        #[expect(
            clippy::cast_precision_loss,
            reason = "a preview's bytes, far below 2^53"
        )]
        let scale = ((MAX_BASE64_BYTES as f64 / bytes as f64).sqrt() * 0.9).min(0.85);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a part of a side, within u32"
        )]
        let shrunk = |side: u32| ((f64::from(side) * scale) as u32).max(1);
        (width, height) = (shrunk(width), shrunk(height));
    }
}

/// `image` as a PNG whose pixels name one of at most [`MAX_COLORS`] colors.
fn indexed_png(image: &RgbaImage) -> Option<Vec<u8>> {
    let (colors, pixels) = reduced(image);
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, image.width(), image.height());
    encoder.set_color(png::ColorType::Indexed);
    encoder.set_depth(png::BitDepth::Eight);
    // Neighboring numbers name unrelated colors, so there is nothing for a filter to predict.
    encoder.set_filter(png::Filter::NoFilter);
    encoder.set_palette(
        colors
            .iter()
            .flat_map(|Rgba([red, green, blue, _])| [*red, *green, *blue])
            .collect::<Vec<_>>(),
    );
    encoder.set_trns(
        colors
            .iter()
            .map(|Rgba([.., alpha])| *alpha)
            .collect::<Vec<_>>(),
    );
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&pixels).ok()?;
    writer.finish().ok()?;
    Some(bytes)
}

/// At most [`MAX_COLORS`] colors for `image`, and which of them each pixel takes.
///
/// The group of colors furthest apart is halved until there are enough groups, and each group
/// becomes the average of its pixels. That leaves an entry near a color that few pixels have,
/// which a reducer that keeps the average error small gives up, and an image of few colors as it
/// is. Clear pixels are one entry of their own, whatever color they hold.
fn reduced(image: &RgbaImage) -> (Vec<Rgba<u8>>, Vec<u8>) {
    let (pixels, _) = image.as_chunks::<4>();
    // Neighbors often have one color, so each run of them is counted and looked up once.
    let runs: Vec<([u8; 4], usize)> = pixels
        .chunk_by(|one, other| one == other)
        .filter_map(|run| {
            let color = match *run.first()? {
                [.., 0] => CLEAR,
                color => color,
            };
            Some((color, run.len()))
        })
        .collect();
    let mut sorted = runs.clone();
    sorted.sort_unstable();
    let (clear, visible): (Vec<_>, Vec<_>) = sorted
        .chunk_by(|(one, _), (other, _)| one == other)
        .filter_map(|same| {
            let (color, _) = same.first()?;
            let pixels: usize = same.iter().map(|(_, pixels)| pixels).sum();
            Some((Rgba(*color), pixels as u64))
        })
        .partition(|(color, _)| color.0 == CLEAR);
    let mut groups: Vec<Group> = [clear, visible]
        .into_iter()
        .filter(|colors| !colors.is_empty())
        .map(Group::new)
        .collect();
    while groups.len() < MAX_COLORS {
        let widest = groups
            .iter()
            .enumerate()
            .max_by_key(|(_, group)| (group.span, group.pixels));
        let Some((at, Group { span: 1.., .. })) = widest else {
            break;
        };
        let halves = groups.swap_remove(at).halves();
        groups.extend(halves);
    }
    let named: HashMap<[u8; 4], u8> = (0..=u8::MAX)
        .zip(&groups)
        .flat_map(|(name, group)| group.colors.iter().map(move |(color, _)| (color.0, name)))
        .collect();
    (
        groups.iter().map(Group::average).collect(),
        runs.iter()
            .flat_map(|(color, pixels)| {
                std::iter::repeat_n(named.get(color).copied().unwrap_or_default(), *pixels)
            })
            .collect(),
    )
}

/// Colors that become one.
struct Group {
    /// Each color, and how many pixels have it.
    colors: Vec<(Rgba<u8>, u64)>,
    /// How many pixels have any of them.
    pixels: u64,
    /// The channel they are furthest apart in.
    channel: usize,
    /// How far apart they are in it.
    span: u8,
    /// The middle of their values in it.
    middle: u8,
}

impl Group {
    fn new(colors: Vec<(Rgba<u8>, u64)>) -> Self {
        let (mut channel, mut span, mut middle) = (0, 0, 0);
        for candidate in 0..4 {
            let (low, high) = colors
                .iter()
                .map(|(color, _)| color[candidate])
                .fold((u8::MAX, u8::MIN), |(low, high), value| {
                    (low.min(value), high.max(value))
                });
            if high.saturating_sub(low) > span {
                (channel, span, middle) = (candidate, high - low, low.midpoint(high));
            }
        }
        Self {
            pixels: colors.iter().map(|(_, pixels)| pixels).sum(),
            colors,
            channel,
            span,
            middle,
        }
    }

    /// The colors up to the middle of the channel they are furthest apart in, and those above.
    fn halves(self) -> [Self; 2] {
        let (low, high) = self
            .colors
            .into_iter()
            .partition(|(color, _)| color[self.channel] <= self.middle);
        [Self::new(low), Self::new(high)]
    }

    /// The average color of the group's pixels.
    fn average(&self) -> Rgba<u8> {
        Rgba(std::array::from_fn(|channel| {
            let sum: u64 = self
                .colors
                .iter()
                .map(|(color, pixels)| u64::from(color[channel]) * pixels)
                .sum();
            u8::try_from((sum + self.pixels / 2) / self.pixels).unwrap_or(u8::MAX)
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use image::{GrayImage, Luma};

    use super::*;

    /// `width` × `height` opaque pixels of random colors, which compress worst.
    fn noise(width: u32, height: u32) -> RgbaImage {
        let mut state: u64 = 0xdead_beef_cafe_babe;
        RgbaImage::from_fn(width, height, |_, _| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let [red, green, blue, ..] = state.to_be_bytes();
            Rgba([red, green, blue, 255])
        })
    }

    fn drawing(raster: RgbaImage) -> Drawing {
        Drawing {
            raster: Arc::new(raster),
            marks: None,
        }
    }

    fn decoded(png: &[u8]) -> RgbaImage {
        image::load_from_memory(png).unwrap().into_rgba8()
    }

    /// An image that compresses well keeps the pixels asked for; one that does not gives up as
    /// many as it takes to stay within the bytes.
    #[test]
    fn a_preview_stays_within_its_bytes() {
        let flat = RgbaImage::from_pixel(1000, 600, Rgba([20, 90, 160, 255]));
        let png = encode(&drawing(flat), 900, 540).unwrap();
        assert_eq!(decoded(&png).dimensions(), (900, 540));

        let png = encode(&drawing(noise(1000, 600)), 900, 540).unwrap();
        let bytes = base64_simd::STANDARD.encoded_length(png.len());
        assert!(bytes <= MAX_BASE64_BYTES, "{bytes} bytes");
        let (width, height) = decoded(&png).dimensions();
        assert!(width < 900 && height < 540, "{width} × {height}");
    }

    /// One changed pixel keeps its tint in the preview of a photograph that had to give up pixels
    /// and colors, across as many of them as in one that did not.
    #[test]
    fn one_changed_pixel_shows_in_a_smaller_preview() {
        let mut marks = GrayImage::new(1000, 600);
        marks.put_pixel(500, 300, Luma([255]));
        let photograph = Drawing {
            marks: Some(Arc::new(marks)),
            ..drawing(noise(1000, 600))
        };
        let shown = decoded(&encode(&photograph, 900, 540).unwrap());
        let (width, height) = shown.dimensions();
        assert!(width < 900);
        let tinted = shown
            .enumerate_pixels()
            .filter(|(x, y, _)| x.abs_diff(width / 2) <= 4 && y.abs_diff(height / 2) <= 4)
            .filter(|(_, _, Rgba([red, green, blue, _]))| *red > 140 && *green < 120 && *blue > 140)
            .count();
        assert!(tinted >= 9, "{tinted} pixels in the tint");
    }

    /// An image of 256 colors keeps every one, whatever its transparency.
    #[test]
    fn few_colors_stay_as_they_are() {
        let image = RgbaImage::from_fn(16, 16, |x, y| {
            let value = u8::try_from(y * 16 + x).unwrap();
            Rgba([value, value.wrapping_mul(3), 255 - value, value.max(1)])
        });
        assert_eq!(decoded(&indexed_png(&image).unwrap()), image);
    }

    /// Clear pixels stay clear beside faint ones of more colors than there are entries, and the
    /// colors they hold take none of the entries.
    #[test]
    fn clear_pixels_stay_clear() {
        let mut image = noise(64, 64);
        for (x, _, pixel) in image.enumerate_pixels_mut() {
            pixel[3] = if x < 32 { 0 } else { 31 };
        }
        let shown = decoded(&indexed_png(&image).unwrap());
        for (x, y, pixel) in shown.enumerate_pixels() {
            assert_eq!(pixel[3], image.get_pixel(x, y)[3], "at {x}, {y}");
        }
        let faint: std::collections::HashSet<_> =
            shown.pixels().filter(|pixel| pixel[3] > 0).collect();
        assert_eq!(faint.len(), MAX_COLORS - 1);
    }

    /// A few pixels in the tint of a change, or transparent, still look so among all others.
    #[test]
    fn rare_colors_stay_close() {
        let mut image = noise(256, 256);
        for (x, y) in [(4, 4), (5, 4), (4, 5), (5, 5)] {
            image.put_pixel(x, y, Rgba([255, 0, 255, 255]));
            image.put_pixel(x + 64, y, Rgba([0, 0, 0, 0]));
        }
        let shown = decoded(&indexed_png(&image).unwrap());
        let Rgba([red, green, blue, alpha]) = *shown.get_pixel(4, 4);
        assert!(
            red > 215 && green < 40 && blue > 215 && alpha == 255,
            "the tint became {red}, {green}, {blue}, {alpha}"
        );
        assert_eq!(shown.get_pixel(68, 4)[3], 0);
    }
}
