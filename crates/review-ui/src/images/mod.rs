//! The comparison of a changed image's two versions: each decoded within fixed bounds, and
//! where both have one size, the head with the pixels that changed tinted.
//!
//! It takes a pair of encoded versions rather than a file, so anything that renders to pixels
//! can feed the same comparison.
//! Every bound is checked before the memory it guards is taken: the blob's size before it is
//! read, and the image's pixels and decoded size before it is decoded.
//! The rasters a comparison keeps are at most [`DISPLAY_EDGE`] pixels on their long side, which
//! any front end can draw as they are.
//! The changed pixels are found and counted at full size, and which they are is kept beside the
//! head rather than tinted in it: the tint of a few blends into the pixels around them as the
//! picture shrinks to the screen, so a [`Drawing`] tints a spot around each, as large as it takes
//! at the size the picture shows at.

use std::borrow::Cow;
use std::io::Cursor;
use std::sync::Arc;

use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
use image::codecs::gif::GifDecoder;
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;
use image::{
    AnimationDecoder, DynamicImage, GrayImage, ImageDecoder, ImageFormat, Luma, RgbaImage,
};

/// The largest blob the comparison reads, in bytes: the engine's ceiling for diffing a blob.
pub const MAX_BYTES: u64 = review_core::git::MAX_TEXT_BLOB_BYTES;

/// The most pixels one version may have to be decoded: 4096 × 4096.
pub const MAX_PIXELS: u64 = 4096 * 4096;

/// The most memory one version's decoder may take, in bytes, which a 16-bit image of
/// [`MAX_PIXELS`] needs.
pub const MAX_DECODED: u64 = 256 * 1024 * 1024;

/// The longest side of a raster the comparison keeps, in pixels.
pub const DISPLAY_EDGE: u32 = 2048;

/// The tint over a changed pixel, as RGBA: magenta, which few images use, so it stands out.
const TINT: [u8; 4] = [255, 0, 255, 255];

/// How much of the tint a changed pixel takes, out of 255, and the least alpha it keeps.
const TINT_WEIGHT: u8 = 160;

/// How many pixels of the screen a changed pixel tints at least, each way, so the reviewer finds
/// a single one.
const SPOT: u32 = 4;

/// A raster to draw, RGBA with 8 bits a channel and straight alpha.
pub type Raster = Arc<RgbaImage>;

/// Which pixels of a raster cover one that changed, as large as the raster: those not black.
pub type Marks = Arc<GrayImage>;

/// How large a spot a changed pixel tints at least, in the raster's pixels: a picture shown in
/// whole cells of a terminal can be stretched, so each side has its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spot {
    /// Its width.
    pub width: u32,
    /// Its height.
    pub height: u32,
}

/// A raster as it draws: with its changed pixels tinted while they show.
#[derive(Debug, Clone, PartialEq)]
pub struct Drawing {
    /// The raster.
    pub raster: Raster,
    /// The pixels to tint.
    pub marks: Option<Marks>,
}

impl Drawing {
    /// Whether both draw the same raster and marks, told by where they are held.
    #[must_use]
    pub fn same(&self, other: &Self) -> bool {
        let marks = match (&self.marks, &other.marks) {
            (Some(marks), Some(other)) => Arc::ptr_eq(marks, other),
            (None, None) => true,
            _ => false,
        };
        marks && Arc::ptr_eq(&self.raster, &other.raster)
    }

    /// The spot of a changed pixel when the raster shows `width` × `height` pixels large: the
    /// pixel alone once it is as large.
    #[must_use]
    pub fn spot(&self, width: u32, height: u32) -> Spot {
        let along = |side: u32, shown: u32| match self.marks {
            Some(_) => (SPOT * side).div_ceil(shown.max(1)),
            None => 1,
        };
        Spot {
            width: along(self.raster.width(), width),
            height: along(self.raster.height(), height),
        }
    }

    /// The raster with a spot tinted for every changed pixel: the tile it falls in, of tiles at
    /// least as large as `spot`.
    #[must_use]
    pub fn picture(&self, spot: Spot) -> Cow<'_, RgbaImage> {
        let Some(marks) = &self.marks else {
            return Cow::Borrowed(&self.raster);
        };
        let (width, height) = self.raster.dimensions();
        let columns = (width / spot.width).max(1);
        let rows = (height / spot.height).max(1);
        let tile = |x: u32, y: u32| (part(x, width, columns), part(y, height, rows));
        let mut tiles = GrayImage::new(columns, rows);
        for (x, y, marked) in marks.enumerate_pixels() {
            if marked.0 != [0] {
                let (column, row) = tile(x, y);
                tiles.put_pixel(column, row, *marked);
            }
        }
        let mut picture = (*self.raster).clone();
        for (x, y, pixel) in picture.enumerate_pixels_mut() {
            let (column, row) = tile(x, y);
            if tiles.get_pixel(column, row).0 != [0] {
                pixel.0 = tinted(pixel.0);
            }
        }
        Cow::Owned(picture)
    }
}

/// One version as the job read it from git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Encoded {
    /// The file has no such version: it was added, or deleted.
    Absent,
    /// The blob's content.
    Bytes(Vec<u8>),
    /// A blob larger than [`MAX_BYTES`], with its size, left unread.
    TooLarge(u64),
    /// The blob could not be read.
    Unreadable,
}

/// One version of the file as the comparison shows it.
#[derive(Debug, Clone, PartialEq)]
pub enum Version {
    /// The file has no such version: it was added, or deleted.
    Absent,
    /// The version decoded.
    Image(Picture),
    /// A blob larger than [`MAX_BYTES`], with its size in bytes, which was not read.
    TooLarge(u64),
    /// An image with more pixels than [`MAX_PIXELS`], or one that would take more than
    /// [`MAX_DECODED`] to decode, which was not decoded.
    TooManyPixels(Size),
    /// An image that could not be decoded, in the format named when it was recognized, or a
    /// blob that could not be read.
    Unreadable(Option<String>),
    /// Content in no image format the comparison knows.
    NotImage,
}

/// An image's format and size in pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Size {
    /// The format, such as `PNG`.
    pub format: String,
    /// The width: in pixels, or a PDF page's in points.
    pub width: u32,
    /// The height, in the width's unit.
    pub height: u32,
}

/// A decoded version.
#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    /// Its format and full size.
    pub size: Size,
    /// The image, fitted within [`DISPLAY_EDGE`]: the first frame of an animation.
    pub raster: Raster,
    /// Whether it was decoded as an animation, of which only the first frame shows and is
    /// compared: every GIF, an APNG and an animated WebP.
    pub first_frame: bool,
}

/// What changed between the versions' pixels.
#[derive(Debug, Clone, PartialEq)]
pub enum Changes {
    /// Both versions decoded at one size, as they show: an animation's first frame, and a still
    /// image turned as its orientation says.
    Pixels {
        /// Which pixels of the head's raster cover one that differs, a pixel that became
        /// transparent included.
        marks: Marks,
        /// How many pixels differ.
        changed: u64,
        /// How many pixels each version has.
        total: u64,
    },
    /// Both versions decoded, at different sizes, so no pixels are compared.
    Sizes,
    /// Fewer than two versions decoded.
    None,
}

/// A changed image's two versions, and what changed between their pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    /// The base's version.
    pub base: Version,
    /// The head's version.
    pub head: Version,
    /// What changed between them.
    pub changes: Changes,
}

impl Comparison {
    /// Compares `base` with `head`, decoding each within the bounds; runs in the background.
    #[must_use]
    pub fn of(base: Encoded, head: Encoded) -> Self {
        Self::between(decode(base), decode(head))
    }

    /// Compares two versions already decoded, or each the version it shows instead, as a
    /// rendered PDF page is; runs in the background.
    pub(crate) fn between(base: Result<Decoded, Version>, head: Result<Decoded, Version>) -> Self {
        let changes = match (&base, &head) {
            (Ok(base), Ok(head))
                if base.image.dimensions() == head.image.dimensions()
                    && base.extent.map(f64::to_bits) == head.extent.map(f64::to_bits) =>
            {
                let (marks, changed) = differing(&base.image, &head.image);
                let (width, height) = head.image.dimensions();
                Changes::Pixels {
                    marks: Arc::new(marks),
                    changed,
                    total: u64::from(width) * u64::from(height),
                }
            }
            (Ok(_), Ok(_)) => Changes::Sizes,
            _ => Changes::None,
        };
        Self {
            base: base.map_or_else(|version| version, Decoded::shown),
            head: head.map_or_else(|version| version, Decoded::shown),
            changes,
        }
    }

    /// Every raster the comparison holds: each decoded version's.
    pub fn rasters(&self) -> impl Iterator<Item = &Raster> {
        [&self.base, &self.head]
            .into_iter()
            .filter_map(|version| match version {
                Version::Image(picture) => Some(&picture.raster),
                _ => None,
            })
    }

    /// How many bytes its rasters and marks take.
    pub(crate) fn bytes(&self) -> usize {
        let marks = match &self.changes {
            Changes::Pixels { marks, .. } => marks.as_raw().len(),
            Changes::Sizes | Changes::None => 0,
        };
        self.rasters()
            .map(|raster| raster.as_raw().len())
            .sum::<usize>()
            + marks
    }

    /// Whether either version is an image, decoded or not, so the comparison is worth showing;
    /// otherwise the file shows as any other binary file does.
    #[must_use]
    pub fn has_image(&self) -> bool {
        [&self.base, &self.head].into_iter().any(|version| {
            matches!(
                version,
                Version::Image(_) | Version::TooManyPixels(_) | Version::Unreadable(Some(_))
            )
        })
    }
}

/// A version decoded at its full size, before it is fitted.
pub(crate) struct Decoded {
    size: Size,
    image: RgbaImage,
    first_frame: bool,
    /// The version's size exactly, which `size` rounds for its label: pixels for an image,
    /// points for a PDF page.
    extent: [f64; 2],
}

impl Decoded {
    /// `image`, a still raster in the format `format` names, within the decoding bounds, of
    /// a document whose size, such as a page's in points, is `[width, height]`.
    #[cfg(feature = "pdf")]
    pub(crate) fn sized(format: String, image: RgbaImage, [width, height]: [f32; 2]) -> Self {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a document's size, rounded for its label, positive and far below u32::MAX"
        )]
        let rounded = |side: f32| side.round().max(0.0) as u32;
        Self {
            size: Size {
                format,
                width: rounded(width),
                height: rounded(height),
            },
            image,
            first_frame: false,
            extent: [f64::from(width), f64::from(height)],
        }
    }

    /// The version as the comparison shows it, fitted within [`DISPLAY_EDGE`].
    fn shown(self) -> Version {
        let (width, height) = fit(self.image.width(), self.image.height());
        let raster = if self.image.dimensions() == (width, height) {
            self.image
        } else {
            resized(&self.image, width, height).unwrap_or(self.image)
        };
        Version::Image(Picture {
            size: self.size,
            raster: Arc::new(raster),
            first_frame: self.first_frame,
        })
    }
}

/// Decodes `encoded` within the bounds, or says why it shows no image.
///
/// Each format's decoder takes the bounds as it is made, and the image's header says its size
/// before any pixel is decoded.
/// An animation shows its first frame, an APNG's first animation frame rather than its default
/// image, and a still image as its orientation says it shows.
pub(crate) fn decode(encoded: Encoded) -> Result<Decoded, Version> {
    let bytes = match encoded {
        Encoded::Absent => return Err(Version::Absent),
        Encoded::TooLarge(bytes) => return Err(Version::TooLarge(bytes)),
        Encoded::Unreadable => return Err(Version::Unreadable(None)),
        Encoded::Bytes(bytes) => bytes,
    };
    let mut reader = image::ImageReader::new(Cursor::new(bytes.as_slice()))
        .with_guessed_format()
        .map_err(|_| Version::Unreadable(None))?;
    let Some(format) = reader.format() else {
        return Err(Version::NotImage);
    };
    let name = format_name(format);
    let unreadable = |_| Version::Unreadable(Some(name.clone()));
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODED);
    let cursor = || Cursor::new(bytes.as_slice());
    // A GIF is decoded as an animation whether it has one frame or more.
    let (image, first_frame) = match format {
        ImageFormat::Png => {
            let decoder = PngDecoder::with_limits(cursor(), limits).map_err(unreadable)?;
            bounded(&decoder, &name)?;
            if decoder.is_apng().map_err(unreadable)? {
                first_frame(decoder.apng().map_err(unreadable)?).map(|image| (image, true))
            } else {
                still(decoder).map(|image| (image, false))
            }
        }
        ImageFormat::Gif => {
            let mut decoder = GifDecoder::new(cursor()).map_err(unreadable)?;
            decoder.set_limits(limits).map_err(unreadable)?;
            bounded(&decoder, &name)?;
            first_frame(decoder).map(|image| (image, true))
        }
        ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(cursor()).map_err(unreadable)?;
            decoder.set_limits(limits).map_err(unreadable)?;
            bounded(&decoder, &name)?;
            if decoder.has_animation() {
                first_frame(decoder).map(|image| (image, true))
            } else {
                still(decoder).map(|image| (image, false))
            }
        }
        _ => {
            reader.limits(limits);
            let decoder = reader.into_decoder().map_err(unreadable)?;
            bounded(&decoder, &name)?;
            still(decoder).map(|image| (image, false))
        }
    }
    .map_err(unreadable)?;
    let (width, height) = image.dimensions();
    Ok(Decoded {
        size: Size {
            format: name.clone(),
            width,
            height,
        },
        image,
        first_frame,
        extent: [f64::from(width), f64::from(height)],
    })
}

/// Refuses the image `decoder` reads, in the format `name`, when it has more pixels than
/// [`MAX_PIXELS`] or would take more than [`MAX_DECODED`] to decode.
fn bounded(decoder: &impl ImageDecoder, name: &str) -> Result<(), Version> {
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MAX_PIXELS || decoder.total_bytes() > MAX_DECODED {
        return Err(Version::TooManyPixels(Size {
            format: name.to_owned(),
            width,
            height,
        }));
    }
    Ok(())
}

/// The still image `decoder` reads, turned as its orientation says it shows.
fn still(mut decoder: impl ImageDecoder) -> image::ImageResult<RgbaImage> {
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image.into_rgba8())
}

/// The first frame of the animation `decoder` reads, the only one decoded.
fn first_frame<'a>(decoder: impl AnimationDecoder<'a>) -> image::ImageResult<RgbaImage> {
    let frame = decoder.into_frames().next().ok_or_else(|| {
        image::ImageError::Parameter(image::error::ParameterError::from_kind(
            image::error::ParameterErrorKind::NoMoreData,
        ))
    })??;
    Ok(frame.into_buffer())
}

/// The name a label gives `format`, such as `PNG`.
fn format_name(format: ImageFormat) -> String {
    match format {
        ImageFormat::Jpeg => "JPEG".to_owned(),
        ImageFormat::WebP => "WebP".to_owned(),
        other => other.extensions_str().first().map_or_else(
            || format!("{other:?}"),
            |extension| extension.to_uppercase(),
        ),
    }
}

/// Which pixels of the raster `head` is kept as cover one that differs from `base`'s, and how
/// many differ; both are the same size.
fn differing(base: &RgbaImage, head: &RgbaImage) -> (GrayImage, u64) {
    let (width, height) = head.dimensions();
    let (columns, rows) = fit(width, height);
    let mut marks = GrayImage::new(columns, rows);
    let mut changed = 0;
    for ((x, y, shown), was) in head.enumerate_pixels().zip(base.pixels()) {
        if shown != was {
            changed += 1;
            let (column, row) = (part(x, width, columns), part(y, height, rows));
            marks.put_pixel(column, row, Luma([u8::MAX]));
        }
    }
    (marks, changed)
}

/// Which of `parts` parts, as equal as can be, of `whole` pixels the one at `at` falls in.
fn part(at: u32, whole: u32, parts: u32) -> u32 {
    let part = u64::from(at) * u64::from(parts) / u64::from(whole);
    u32::try_from(part).unwrap_or(parts - 1)
}

/// `color` with [`TINT_WEIGHT`] of the tint, and at least the tint's weight in alpha, so a pixel
/// that became transparent shows the tint too.
fn tinted([red, green, blue, alpha]: [u8; 4]) -> [u8; 4] {
    let [tint_red, tint_green, tint_blue, _] = TINT;
    let weight = u16::from(TINT_WEIGHT);
    let blend = |channel: u8, tint: u8| {
        let mixed = (u16::from(channel) * (255 - weight) + u16::from(tint) * weight) / 255;
        u8::try_from(mixed).unwrap_or(u8::MAX)
    };
    [
        blend(red, tint_red),
        blend(green, tint_green),
        blend(blue, tint_blue),
        alpha.max(TINT_WEIGHT),
    ]
}

/// The size in which a `width` × `height` image is kept: at most [`DISPLAY_EDGE`] pixels on its
/// long side.
fn fit(width: u32, height: u32) -> (u32, u32) {
    let long = width.max(height);
    if long <= DISPLAY_EDGE {
        return (width, height);
    }
    let scaled = |side: u32| {
        let side = u64::from(side) * u64::from(DISPLAY_EDGE) / u64::from(long);
        u32::try_from(side).unwrap_or(DISPLAY_EDGE).max(1)
    };
    (scaled(width), scaled(height))
}

/// `image` at `width` × `height` pixels: smoothed when either side shrinks, and else each the
/// nearest of the image's own, so a small icon's edges stay sharp.
#[must_use]
pub fn resized(image: &RgbaImage, width: u32, height: u32) -> Option<RgbaImage> {
    let shrinks = width < image.width() || height < image.height();
    let options = ResizeOptions::new().resize_alg(if shrinks {
        // The sharpest filter without negative weights, which would draw rims around text.
        ResizeAlg::Convolution(FilterType::Hamming)
    } else {
        ResizeAlg::Nearest
    });
    let mut resized = RgbaImage::new(width, height);
    Resizer::new().resize(image, &mut resized, &options).ok()?;
    Some(resized)
}

/// A width and height in a front end's units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Extent {
    /// The width.
    pub width: f32,
    /// The height.
    pub height: f32,
}

/// The extent a raster `width` × `height` pixels large takes scaled to fill `room` without
/// leaving it, keeping its aspect.
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    reason = "pixel sizes within the decoding bounds, far below 2^24, where f32 is exact"
)]
pub fn fitted(width: u32, height: u32, room: Extent) -> Extent {
    if width == 0 || height == 0 {
        return Extent {
            width: 0.0,
            height: 0.0,
        };
    }
    let (width, height) = (width as f32, height as f32);
    let scale = (room.width / width).min(room.height / height).max(0.0);
    Extent {
        width: width * scale,
        height: height * scale,
    }
}

#[cfg(test)]
mod tests {
    use image::Rgba;

    use super::*;

    /// `image` encoded as `format`.
    fn bytes(image: &RgbaImage, format: ImageFormat) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(image.clone())
            .write_to(&mut bytes, format)
            .unwrap();
        bytes.into_inner()
    }

    /// `image` encoded as `format`, as the job reads a version.
    fn encoded(image: &RgbaImage, format: ImageFormat) -> Encoded {
        Encoded::Bytes(bytes(image, format))
    }

    /// A `width` × `height` image of one opaque color.
    fn filled(width: u32, height: u32, color: [u8; 4]) -> RgbaImage {
        RgbaImage::from_pixel(width, height, Rgba(color))
    }

    /// The decoded version's picture, or a panic naming what came instead.
    fn picture(version: &Version) -> &Picture {
        match version {
            Version::Image(picture) => picture,
            other => panic!("not an image: {other:?}"),
        }
    }

    /// Versions of one size count the pixels that changed, and the head tints exactly those, a
    /// pixel that became transparent included.
    #[test]
    fn same_sizes_count_and_tint_the_changed_pixels() {
        let base = filled(4, 3, [10, 20, 30, 255]);
        let mut head = base.clone();
        head.put_pixel(1, 1, Rgba([200, 20, 30, 255]));
        head.put_pixel(3, 2, Rgba([0, 0, 0, 0]));
        let comparison = Comparison::of(
            encoded(&base, ImageFormat::Png),
            encoded(&head, ImageFormat::Png),
        );

        let Changes::Pixels {
            marks,
            changed,
            total,
        } = &comparison.changes
        else {
            panic!("no pixels compared: {:?}", comparison.changes);
        };
        assert_eq!((*changed, *total), (2, 12));
        let drawing = Drawing {
            raster: Arc::clone(&picture(&comparison.head).raster),
            marks: Some(Arc::clone(marks)),
        };
        // Large enough on screen, exactly the changed pixels are tinted.
        let tinted = drawing.picture(drawing.spot(16, 12));
        // Unchanged pixels keep the head's color; changed ones lean to the tint, and the one
        // that became transparent shows it.
        assert_eq!(tinted.get_pixel(0, 0), head.get_pixel(0, 0));
        assert_ne!(tinted.get_pixel(1, 1), head.get_pixel(1, 1));
        assert_eq!(tinted.get_pixel(2, 1), head.get_pixel(2, 1));
        assert!(
            tinted.get_pixel(3, 2).0[3] > 0,
            "a cleared pixel shows no tint"
        );

        let base = picture(&comparison.base);
        assert_eq!(
            base.size,
            Size {
                format: "PNG".to_owned(),
                width: 4,
                height: 3
            }
        );
        assert!(!base.first_frame);
        assert!(comparison.has_image());
    }

    /// Versions of other sizes compare no pixels; versions whose bytes differ but whose pixels
    /// do not count none changed.
    #[test]
    fn other_sizes_and_identical_pixels() {
        let small = filled(2, 2, [1, 2, 3, 255]);
        let large = filled(3, 2, [1, 2, 3, 255]);
        let resized = Comparison::of(
            encoded(&small, ImageFormat::Png),
            encoded(&large, ImageFormat::Png),
        );
        assert_eq!(resized.changes, Changes::Sizes);

        // The same pixels as a PNG and as a BMP: other bytes, nothing changed.
        let same = Comparison::of(
            encoded(&small, ImageFormat::Png),
            encoded(&small, ImageFormat::Bmp),
        );
        let Changes::Pixels { changed, .. } = same.changes else {
            panic!("no pixels compared: {:?}", same.changes);
        };
        assert_eq!(changed, 0);
        assert_eq!(picture(&same.head).size.format, "BMP");
    }

    /// An addition or a deletion shows the absent version as absent and compares nothing.
    #[test]
    fn an_absent_version_compares_nothing() {
        let image = filled(2, 2, [9, 9, 9, 255]);
        let added = Comparison::of(Encoded::Absent, encoded(&image, ImageFormat::Jpeg));
        assert_eq!(added.base, Version::Absent);
        assert_eq!(picture(&added.head).size.format, "JPEG");
        assert_eq!(added.changes, Changes::None);
        let deleted = Comparison::of(encoded(&image, ImageFormat::Gif), Encoded::Absent);
        assert_eq!(deleted.head, Version::Absent);
        assert_eq!(picture(&deleted.base).size.format, "GIF");
    }

    /// Bounds hold before anything large is read or decoded: an oversized blob stays unread,
    /// and an image with too many pixels is not decoded but keeps its size for its label.
    #[test]
    fn bounds_refuse_before_decoding() {
        let large = Comparison::of(Encoded::TooLarge(MAX_BYTES + 1), Encoded::Absent);
        assert_eq!(large.base, Version::TooLarge(MAX_BYTES + 1));
        // Neither version is known to be an image, so the file shows as binary.
        assert!(!large.has_image());

        // A BMP's headers, which claim 5000 × 5000 pixels of 24 bits, with no pixels after them.
        let mut huge = b"BM".to_vec();
        for field in [54_u32, 0, 54, 40, 5000, 5000] {
            huge.extend(field.to_le_bytes());
        }
        huge.extend(1_u16.to_le_bytes());
        huge.extend(24_u16.to_le_bytes());
        huge.extend([0; 24]);
        let comparison = Comparison::of(Encoded::Bytes(huge), Encoded::Absent);
        assert_eq!(
            comparison.base,
            Version::TooManyPixels(Size {
                format: "BMP".to_owned(),
                width: 5000,
                height: 5000
            })
        );
        assert!(comparison.has_image());
    }

    /// A large image is fitted within the display edge, keeping its aspect, while its label
    /// keeps the full size.
    #[test]
    fn large_images_fit_the_display_edge() {
        // A BMP, which writes fast, as large as the edge is long.
        let wide = filled(3000, 300, [5, 5, 5, 255]);
        let comparison = Comparison::of(encoded(&wide, ImageFormat::Bmp), Encoded::Absent);
        let base = picture(&comparison.base);
        assert_eq!((base.size.width, base.size.height), (3000, 300));
        assert_eq!(base.raster.dimensions(), (DISPLAY_EDGE, 204));
    }

    /// Content in no image format, and an image that does not decode, each say so; only the
    /// latter is worth a comparison.
    #[test]
    fn non_images_and_broken_images() {
        let text = Comparison::of(
            Encoded::Bytes(b"LOGO\0binary".to_vec()),
            Encoded::Unreadable,
        );
        assert_eq!(text.base, Version::NotImage);
        assert_eq!(text.head, Version::Unreadable(None));
        assert!(!text.has_image());

        let mut png = bytes(&filled(8, 8, [1, 1, 1, 255]), ImageFormat::Png);
        png.truncate(40);
        let broken = Comparison::of(Encoded::Bytes(png), Encoded::Absent);
        assert_eq!(broken.base, Version::Unreadable(Some("PNG".to_owned())));
        assert!(broken.has_image());
    }

    /// A GIF of one frame for each of `colors`, 2 × 2 pixels.
    fn gif(colors: &[[u8; 4]]) -> Encoded {
        use image::codecs::gif::GifEncoder;
        use image::{Delay, Frame};

        let mut bytes = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut bytes);
            for &color in colors {
                let delay = Delay::from_saturating_duration(std::time::Duration::from_millis(100));
                let frame = Frame::from_parts(filled(2, 2, color), 0, 0, delay);
                encoder.encode_frame(frame).unwrap();
            }
        }
        Encoded::Bytes(bytes)
    }

    /// A still GIF and an animation whose first frame is the same image, as when a still image
    /// becomes an animation: only the first frames are compared, and they show no difference,
    /// while both say they were compared by their first frame.
    #[test]
    fn an_animation_compares_its_first_frame() {
        let sky = [142, 202, 230, 255];
        let deep = [33, 158, 188, 255];
        let comparison = Comparison::of(gif(&[sky]), gif(&[sky, deep]));
        assert!(picture(&comparison.base).first_frame);
        let head = picture(&comparison.head);
        assert!(head.first_frame);
        assert_eq!(head.raster.get_pixel(0, 0).0, sky);
        assert!(matches!(
            comparison.changes,
            Changes::Pixels { changed: 0, .. }
        ));
    }

    /// An APNG shows and compares its first animation frame, not the default image shown in
    /// its place by programs that know no animation.
    #[test]
    fn an_apng_shows_its_first_animation_frame() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 2);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_animated(2, 0).unwrap();
            encoder.set_sep_def_img(true).unwrap();
            let mut writer = encoder.write_header().unwrap();
            // The default image, then the animation's two frames.
            for color in [[255, 0, 0, 255], [0, 0, 255, 255], [0, 255, 0, 255]] {
                writer.write_image_data(&color.repeat(4)).unwrap();
            }
        }
        let comparison = Comparison::of(Encoded::Bytes(bytes), Encoded::Absent);
        let base = picture(&comparison.base);
        assert!(base.first_frame);
        assert_eq!(base.raster.get_pixel(0, 0).0, [0, 0, 255, 255]);
    }

    /// A version whose pixels are the base's but whose orientation turns them shows turned, so
    /// the comparison never claims the versions show alike.
    #[test]
    fn orientation_turns_an_image_before_it_is_compared() {
        use image::ImageEncoder as _;
        use image::codecs::png::PngEncoder;

        let base = RgbaImage::from_fn(4, 2, |x, _| {
            Rgba([u8::try_from(x).unwrap() * 60, 0, 0, 255])
        });
        // A TIFF header and one entry: orientation 6, turned a quarter clockwise.
        let exif = [
            b"MM\0\x2a\0\0\0\x08\0\x01".as_slice(),
            &[0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0],
            &[0, 0, 0, 0],
        ]
        .concat();
        let mut turned = Vec::new();
        let mut encoder = PngEncoder::new(&mut turned);
        encoder.set_exif_metadata(exif).unwrap();
        encoder
            .write_image(base.as_raw(), 4, 2, image::ExtendedColorType::Rgba8)
            .unwrap();
        let comparison = Comparison::of(encoded(&base, ImageFormat::Png), Encoded::Bytes(turned));
        let head = picture(&comparison.head);
        assert_eq!((head.size.width, head.size.height), (2, 4));
        assert_eq!(comparison.changes, Changes::Sizes);
    }

    /// A raster fits its room by its tighter side.
    #[test]
    fn rasters_fit_their_room() {
        let room = Extent {
            width: 100.0,
            height: 30.0,
        };
        // Scales of a quarter and of five, which floats hold exactly.
        assert_eq!(
            fitted(400, 120, room),
            Extent {
                width: 100.0,
                height: 30.0
            }
        );
        assert_eq!(
            fitted(
                4,
                2,
                Extent {
                    width: 20.0,
                    height: 30.0
                }
            ),
            Extent {
                width: 20.0,
                height: 10.0
            }
        );
    }

    /// One changed pixel tints a spot that can be found at every size the image shows at, at its
    /// place alone, on the picture's edges too.
    #[test]
    fn one_changed_pixel_shows_at_every_size() {
        // Larger than a raster is kept, and thin, so the test stays fast.
        let (from_width, from_height) = (3001, 200);
        let base = filled(from_width, from_height, [250, 250, 250, 255]);
        for (x, y) in [(0, 0), (1234, 101), (3000, 199)] {
            let mut head = base.clone();
            head.put_pixel(x, y, Rgba([249, 250, 250, 255]));
            let comparison = Comparison::of(
                encoded(&base, ImageFormat::Png),
                encoded(&head, ImageFormat::Png),
            );
            let Changes::Pixels { marks, changed, .. } = &comparison.changes else {
                panic!("no pixels compared: {:?}", comparison.changes);
            };
            assert_eq!(*changed, 1);
            let drawing = Drawing {
                raster: Arc::clone(&picture(&comparison.head).raster),
                marks: Some(Arc::clone(marks)),
            };
            // The last as thin as whole cells of a terminal can make it
            for (width, height) in [(2048, 136), (873, 58), (301, 20), (873, 20)] {
                let tinted = drawing.picture(drawing.spot(width, height));
                let shown = resized(&tinted, width, height).unwrap();
                let mut pixels = 0;
                for (at_x, at_y, pixel) in shown.enumerate_pixels() {
                    // At least half of the tint
                    if pixel[1] > 170 {
                        continue;
                    }
                    pixels += 1;
                    assert!(
                        at_x.abs_diff(x * width / from_width) <= SPOT * 2
                            && at_y.abs_diff(y * height / from_height) <= SPOT * 2,
                        "{at_x}, {at_y} of {width} × {height} for {x}, {y}"
                    );
                }
                assert!(
                    pixels >= (SPOT - 1) * (SPOT - 1),
                    "{pixels} pixels of {width} × {height} for {x}, {y}"
                );
            }
        }
    }

    /// An image that grows shows its own pixels larger, never blends of them, and one that
    /// shrinks blends them without the color a transparent pixel holds.
    #[test]
    fn resizing_keeps_colors_true() {
        let mut image = filled(4, 4, [200, 20, 30, 255]);
        image.put_pixel(1, 1, Rgba([10, 20, 250, 255]));
        let grown = resized(&image, 12, 8).unwrap();
        for (x, y, pixel) in grown.enumerate_pixels() {
            assert_eq!(pixel, image.get_pixel(x / 3, y / 2), "at {x}, {y}");
        }

        // Growing one side skips no pixels of the other, which shrinks.
        let mut thin = filled(9, 2, [0, 0, 0, 255]);
        thin.put_pixel(0, 0, Rgba([255, 255, 255, 255]));
        thin.put_pixel(0, 1, Rgba([255, 255, 255, 255]));
        let banner = resized(&thin, 3, 9).unwrap();
        assert!(banner.pixels().any(|pixel| pixel[0] > 0), "a line is gone");

        let clear = RgbaImage::from_fn(8, 8, |x, _| {
            Rgba(if x % 2 == 0 {
                [200, 20, 30, 255]
            } else {
                [0, 255, 0, 0]
            })
        });
        for Rgba([red, green, blue, alpha]) in resized(&clear, 2, 2).unwrap().pixels() {
            assert!(
                red.abs_diff(200) <= 2 && green.abs_diff(20) <= 2 && blue.abs_diff(30) <= 2,
                "the hidden color shows: {red}, {green}, {blue}"
            );
            assert!((110..=145).contains(alpha), "alpha {alpha}");
        }
    }
}
