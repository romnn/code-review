//! The hayro engine, behind the `pdf-rust` feature without `pdf`: hayro-interpret runs a page's
//! content through a device that collects what its glyphs say, and hayro rasterizes the page,
//! in pure Rust, with no library to load.
//!
//! A page's text is what its glyphs map to, in the order its content draws them, each run of
//! glyphs once whether it is filled, stroked or both.
//! Whitespace a glyph maps to is kept as it is.
//! Between glyphs, a space shows where the next one starts clearly past the end of the last,
//! and a line break where it sits a line away across the direction they run in, both measured
//! in the font size and writing direction of the glyphs.
//! A glyph that maps to no text reads as U+FFFD and marks its page incomplete.
//!
//! The text is in drawing order, not reading order: columns a page draws line by line across
//! run together, right-to-left text reads in the order it was drawn, which need not be its
//! logical order, and widely letter-spaced text may read with spaces between its letters.
//!
//! hayro takes in a document's page tree as it opens it and cannot stop within a page, so the
//! bounds are checked between pages and glyph runs: past them, a page's text is no longer kept.

use std::hash::{BuildHasher as _, Hash as _, Hasher as _, RandomState};

use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::peniko::ImageAlphaType;
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{RenderCache, RenderSettings, render_into};
use hayro_interpret::font::{Glyph, GlyphRun};
use hayro_interpret::hayro_cmap::{BfString, WritingMode};
use hayro_interpret::hayro_syntax::page::Page;
use hayro_interpret::hayro_syntax::{LoadPdfError, Pdf};
use hayro_interpret::kurbo::{Affine, BezPath, Point, Rect, Vec2};
use hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, RectExt as _, RenderContent, SoftMask,
    TransformExt as _, interpret_page,
};

use super::{DPI, Fallback, MAX_CHARS, MAX_PAGE_CHARS, MAX_PAGES, PageRead};
use crate::images::{DISPLAY_EDGE, Decoded, Extent, Version};

/// hayro reads PDFs.
pub(super) const READS_PDFS: bool = true;

/// The password every PDF is opened with, which no PDF has.
///
/// hayro opens a PDF encrypted with an empty user password without asking, and cannot say
/// whether a document it opened is encrypted; with this password every encrypted PDF fails to
/// open, as pdfium's reading refuses each one, since its owner may have forbidden copying its
/// text.
const NO_PASSWORD: &str = "cr: a password no PDF has";

/// The units of PDF glyph space in an em, which a glyph's transform scales from.
const GLYPH_UNITS: f64 = 1000.0;

/// How far past the end of the last glyph the next one starts, in ems, beyond which a space
/// separates them: wider than a kerning pair's gap, narrower than a word space.
const SPACE_GAP: f64 = 0.15;

/// How far the next glyph sits across the direction glyphs run in, in ems, beyond which it
/// starts a new line: beyond a superscript or subscript, within a line's height.
const LINE_SHIFT: f64 = 0.5;

/// What a glyph that maps to no text reads as.
const UNMAPPED: char = '\u{fffd}';

/// Each page of the PDF `bytes` as hayro reads it, as [`super::extract`] says.
///
/// Within a page, it stops keeping text once it is no longer wanted, before the next glyph run.
pub(super) fn extract(
    bytes: &[u8],
    wanted: &dyn Fn() -> bool,
) -> Option<Result<Vec<PageRead>, Fallback>> {
    let pdf = match open(bytes) {
        Ok(pdf) => pdf,
        Err(fallback) => return Some(Err(fallback)),
    };
    let pages = pdf.pages();
    let count = u32::try_from(pages.len()).unwrap_or(u32::MAX);
    if count > MAX_PAGES {
        return Some(Err(Fallback::TooManyPages(count)));
    }
    // The text of a page's annotations is not its own, as pdfium's text of a page leaves it out.
    let settings = InterpreterSettings {
        render_content: RenderContent::PAGE,
        ..InterpreterSettings::default()
    };
    let cache = InterpreterCache::new();
    let mut left = MAX_CHARS;
    let mut read = Vec::new();
    for page in pages.iter() {
        if !wanted() {
            return None;
        }
        let Some(size) = size(page) else {
            return Some(Err(Fallback::Unreadable));
        };
        let mut text = Collector::new(MAX_PAGE_CHARS.min(left), wanted);
        let mut context = Context::new(
            Affine::IDENTITY,
            page.intersected_crop_box().to_kurbo(),
            &cache,
            page.xref(),
            settings.clone(),
        );
        interpret_page(page, &mut context, &mut text);
        match text.stopped {
            Some(Stop::Unwanted) => return None,
            Some(Stop::TooMuch) => return Some(Err(Fallback::TooMuchText)),
            None => {}
        }
        left = left.saturating_sub(text.chars);
        read.push(PageRead {
            text: text.text,
            complete: text.complete,
            size,
        });
    }
    Some(Ok(read))
}

/// Page `page` of the PDF `bytes` as hayro renders it, as [`super::render`] says.
///
/// It stops once the document is open and its page found, before it renders.
pub(super) fn render(
    bytes: &[u8],
    page: u32,
    wanted: &dyn Fn() -> bool,
) -> Option<Result<Decoded, Version>> {
    let format = format!("PDF page {}", page + 1);
    let unreadable = |format: String| Some(Err(Version::Unreadable(Some(format))));
    let Ok(pdf) = open(bytes) else {
        return unreadable(format);
    };
    let Some(page) = usize::try_from(page)
        .ok()
        .and_then(|page| pdf.pages().get(page))
    else {
        return unreadable(format);
    };
    let Some(size) = size(page) else {
        return unreadable(format);
    };
    let Some(raster) = raster(size) else {
        return unreadable(format);
    };
    if !wanted() {
        return None;
    }
    let mut context = RenderContext::new(raster.width, raster.height);
    // From the page's points, turned as its rotation says, to the raster's pixels.
    let scale = Affine::scale_non_uniform(
        f64::from(raster.width) / f64::from(size.width),
        f64::from(raster.height) / f64::from(size.height),
    );
    render_into(
        page,
        &RenderCache::new(),
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &mut context,
        scale * page.initial_transform(true).to_kurbo(),
    );
    context.flush();
    let mut pixmap = Pixmap::new(raster.width, raster.height);
    context.render_with(
        &mut pixmap,
        &mut Resources::default(),
        RasterizerSettings {
            target_init: TargetInit::Clear(WHITE),
            ..RasterizerSettings::default()
        },
    );
    let Some(image) = image::RgbaImage::from_raw(
        u32::from(raster.width),
        u32::from(raster.height),
        pixmap.take_rgba8(ImageAlphaType::Alpha),
    ) else {
        return unreadable(format);
    };
    Some(Ok(Decoded::sized(format, image, [size.width, size.height])))
}

/// The PDF `bytes`, opened only when it is not encrypted.
fn open(bytes: &[u8]) -> Result<Pdf, Fallback> {
    Pdf::new_with_password(bytes.to_vec(), NO_PASSWORD).map_err(|err| match err {
        LoadPdfError::Decryption(_) => Fallback::Encrypted,
        LoadPdfError::Invalid => Fallback::Unreadable,
    })
}

/// The size `page` displays at, in points, turned as its rotation says, when it is finite and
/// not empty.
fn size(page: &Page<'_>) -> Option<Extent> {
    let (width, height) = page.render_dimensions();
    let valid = |side: f32| side.is_finite() && side > 0.0;
    (valid(width) && valid(height)).then_some(Extent { width, height })
}

/// A raster's size in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Raster {
    width: u16,
    height: u16,
}

/// The raster a page of `size` renders into: at [`DPI`], fitted within [`DISPLAY_EDGE`], and at
/// least a pixel on each side, as pdfium's renders are; `None` when it has no finite size.
fn raster(size: Extent) -> Option<Raster> {
    let to_pixels = |points: f32| f64::from(points) * f64::from(DPI) / 72.0;
    let (width, height) = (to_pixels(size.width), to_pixels(size.height));
    if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
        return None;
    }
    let edge = f64::from(DISPLAY_EDGE);
    let scale = (edge / width.max(height)).min(1.0);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the finite side is rounded and clamped to at least 1 and at most the display \
                  edge, which a u16 holds"
    )]
    let fit = |pixels: f64| (pixels * scale).round().clamp(1.0, edge) as u32;
    Some(Raster {
        width: u16::try_from(fit(width)).ok()?,
        height: u16::try_from(fit(height)).ok()?,
    })
}

/// Why a page's text stopped short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// It was no longer wanted.
    Unwanted,
    /// It held more characters than it may.
    TooMuch,
}

/// The device that collects a page's text as its content draws its glyphs.
struct Collector<'w> {
    /// The text so far.
    text: String,
    /// How many characters `text` holds.
    chars: usize,
    /// The most characters it may hold.
    limit: usize,
    /// Whether every glyph so far mapped to text.
    complete: bool,
    /// Where the last glyph was drawn, to place the next one against.
    pen: Option<Pen>,
    /// The last glyph run filled, which a stroke of the same glyphs right after draws again.
    filled: Option<u64>,
    /// Hashes a glyph run, to tell the stroke of the run just filled.
    hasher: RandomState,
    /// Whether the text is still wanted.
    wanted: &'w dyn Fn() -> bool,
    /// Why the text stopped short, once it did; it keeps nothing more after.
    stopped: Option<Stop>,
}

/// Where a glyph was drawn on the page.
#[derive(Debug, Clone, Copy)]
struct Pen {
    /// Its origin.
    origin: Point,
    /// Where the next glyph starts when nothing separates them, when its advance is known.
    end: Option<Point>,
    /// The direction glyphs run in, a unit vector.
    run: Vec2,
    /// Its font size, in page units.
    em: f64,
}

impl<'w> Collector<'w> {
    fn new(limit: usize, wanted: &'w dyn Fn() -> bool) -> Self {
        Self {
            text: String::new(),
            chars: 0,
            limit,
            complete: true,
            pen: None,
            filled: None,
            hasher: RandomState::new(),
            wanted,
            stopped: None,
        }
    }

    /// The hash of `run`'s glyphs, as `props` place them.
    fn fingerprint(&self, run: &GlyphRun<'_, '_>, props: &DrawProps<'_>) -> u64 {
        let mut hasher = self.hasher.build_hasher();
        for glyph in run.glyphs() {
            glyph.char_code().hash(&mut hasher);
            for coefficient in (props.transform * glyph.transform()).as_coeffs() {
                coefficient.to_bits().hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    /// Takes in each glyph of `run`, as `props` place them.
    fn glyphs(&mut self, run: &GlyphRun<'_, '_>, props: &DrawProps<'_>) {
        for glyph in run.glyphs() {
            let placed = props.transform * glyph.transform();
            let pen = Pen::of(placed, run.writing_mode(), advance(glyph));
            let mapped = glyph.as_unicode();
            let said = match &mapped {
                Some(BfString::Char(char)) => char.to_string(),
                Some(BfString::String(string)) => string.clone(),
                None => UNMAPPED.to_string(),
            };
            if mapped.is_none() {
                self.complete = false;
            }
            if let (Some(last), Some(pen)) = (self.pen, pen) {
                let explicit = said.starts_with(char::is_whitespace)
                    || self.text.ends_with(char::is_whitespace);
                match last.separator(&pen) {
                    Some('\n') if !self.text.ends_with('\n') => self.push("\n"),
                    Some(' ') if !explicit => self.push(" "),
                    _ => {}
                }
            }
            self.push(&said);
            self.pen = pen;
            if self.stopped.is_some() {
                return;
            }
        }
    }

    /// Appends `said` to the text, unless that would take it past its limit, when the text
    /// stops.
    fn push(&mut self, said: &str) {
        if self.stopped.is_some() {
            return;
        }
        let chars = self.chars.saturating_add(said.chars().count());
        if chars > self.limit {
            self.stopped = Some(Stop::TooMuch);
            return;
        }
        self.chars = chars;
        self.text.push_str(said);
    }
}

impl Pen {
    /// Where the glyph that `placed` maps from glyph space onto the page sits, in text written
    /// in `mode`, with its `advance` in glyph units where its font gives one; `None` when its
    /// size is not finite and positive.
    fn of(placed: Affine, mode: WritingMode, advance: Option<f32>) -> Option<Self> {
        let origin = placed * Point::ORIGIN;
        // The glyph's em upright, and a glyph unit along its baseline, on the page.
        // A substituted font may stretch its glyphs along their baseline to the widths the PDF
        // gives them, which the baseline vector includes and the upright one never does.
        let [a, b, c, d, _, _] = placed.as_coeffs();
        let upright = Vec2::new(c, d) * GLYPH_UNITS;
        let baseline = Vec2::new(a, b);
        let em = upright.hypot();
        if !(em.is_finite() && em > 0.0 && origin.is_finite()) {
            return None;
        }
        let (run, length) = match mode {
            WritingMode::Horizontal => {
                let run = baseline.normalize();
                let length = advance.map(|advance| f64::from(advance) * baseline.hypot());
                (run, length)
            }
            // A vertical font's glyphs run down their em, and most advance by one.
            WritingMode::Vertical => (-upright / em, Some(em)),
        };
        if !run.is_finite() {
            return None;
        }
        let end = length
            .filter(|length| length.is_finite())
            .map(|length| origin + run * length);
        Some(Self {
            origin,
            end,
            run,
            em,
        })
    }

    /// What separates this glyph from `next`, drawn after it: a line break where `next` sits
    /// a line away across the direction glyphs run in, a space where it starts clearly past
    /// this glyph's end or well before its start, and nothing otherwise.
    fn separator(&self, next: &Self) -> Option<char> {
        let em = self.em.max(next.em);
        let moved = next.origin - self.origin;
        let along = moved.dot(self.run);
        let across = (moved - self.run * along).hypot();
        if across > LINE_SHIFT * em {
            return Some('\n');
        }
        // Drawn back over more than an em of the line, the next glyph is not the next letter.
        if along < -em {
            return Some(' ');
        }
        let gap = self.end.map(|end| (next.origin - end).dot(self.run))?;
        (gap > SPACE_GAP * em).then_some(' ')
    }
}

/// The advance of `glyph` along its baseline in glyph units, when its font says it.
fn advance(glyph: &Glyph<'_>) -> Option<f32> {
    match glyph {
        Glyph::Outline(glyph) => glyph.advance_width(),
        Glyph::Type3(glyph) => glyph.advance_width(),
    }
}

impl<'a> Device<'a> for Collector<'_> {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, mode: &DrawMode) {
        if self.stopped.is_some() {
            return;
        }
        if !(self.wanted)() {
            self.stopped = Some(Stop::Unwanted);
            return;
        }
        let fingerprint = self.fingerprint(run, &props);
        // Text both filled and stroked comes as a fill, then a stroke of the same glyphs.
        let again = matches!(mode, DrawMode::Stroke(_)) && self.filled == Some(fingerprint);
        self.filled =
            matches!(mode, DrawMode::Fill(_) | DrawMode::FillAndStroke(..)).then_some(fingerprint);
        if !again {
            self.glyphs(run, &props);
        }
    }

    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}

    fn push_clip_path(&mut self, _: &ClipPath) {}

    fn push_clip_rect(&mut self, _: &Rect) {}

    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}

    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}

    fn pop_clip(&mut self) {}

    fn pop_transparency_group(&mut self) {}

    fn draw_rect(&mut self, _: &Rect, _: DrawProps<'a>, _: &DrawMode) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::Comparison;
    use crate::pdf::testing::{boxed, drawn, pdf};
    use crate::pdf::{PageKind, Pages};

    /// Each page of `pdf` as hayro reads it.
    fn read(pdf: &[u8]) -> Vec<PageRead> {
        extract(pdf, &|| true).unwrap().unwrap()
    }

    /// The text of each page of `pdf`.
    fn texts(pdf: &[u8]) -> Vec<String> {
        read(pdf).into_iter().map(|page| page.text).collect()
    }

    /// A glyph that maps to no text reads as U+FFFD and marks its page incomplete, so the page
    /// anchors nothing, though its text is on one page of each version, and never reads as
    /// unchanged; a page whose glyphs all map is complete.
    #[test]
    fn an_unmapped_glyph_makes_its_page_incomplete() {
        use PageKind::{Incomplete, Same, Unmatched};
        let cover = "BT /F1 12 Tf 20 260 Td (Cover) Tj ET";
        let unmapped = "BT /F2 12 Tf 20 260 Td (BAD) Tj ET";
        let base = read(&drawn(&[cover, unmapped]));
        let head = read(&drawn(&[
            cover,
            "BT /F1 12 Tf 20 260 Td (New) Tj ET",
            unmapped,
        ]));
        assert_eq!(
            base.iter()
                .map(|page| (page.text.as_str(), page.complete))
                .collect::<Vec<_>>(),
            [("Cover", true), ("B\u{fffd}D", false)]
        );
        let kinds = |base: &[PageRead], head: &[PageRead]| -> Vec<PageKind> {
            Pages::of(Some(base), Some(head))
                .pairs
                .iter()
                .map(|pair| pair.kind)
                .collect()
        };
        assert_eq!(kinds(&base, &head), [Same, Unmatched, Unmatched, Unmatched]);
        assert_eq!(kinds(&base, &base), [Same, Incomplete]);
    }

    /// A gap past a glyph's advance reads as a space unless whitespace is drawn there, a
    /// kerning pair's gap does not, a line drawn a line lower reads as a line break, and a
    /// raised figure does not.
    #[test]
    fn spaces_and_line_breaks_are_inferred() {
        let pdf = drawn(&[
            "BT /F1 12 Tf 20 260 Td [(Hello) -300 (world)] TJ ET",
            "BT /F1 12 Tf 20 260 Td [(Hello ) -300 (world)] TJ ET",
            "BT /F1 12 Tf 20 260 Td (Left) Tj 100 0 Td (Right) Tj ET",
            "BT /F1 12 Tf 20 260 Td [(W) 60 (orl) -50 (d)] TJ ET",
            "BT /F1 12 Tf 20 260 Td (One) Tj 0 -14 Td (Two) Tj ET",
            "BT /F1 12 Tf 20 260 Td (x) Tj 5 Ts (2) Tj ET",
        ]);
        let lines = ["One", "Two"].join("\n");
        assert_eq!(
            texts(&pdf),
            [
                "Hello world",
                "Hello world",
                "Left Right",
                "World",
                &lines,
                "x2"
            ]
        );
    }

    /// A page's raster is at least a pixel on each side and at most the display edge on its
    /// longest, as its points at the resolution say, and a page with no finite, positive size
    /// has none; a page wider than a 32-bit float holds neither reads nor renders, and a thin
    /// one renders a pixel wide, as `a_thin_page_renders_a_pixel_wide` shows.
    #[test]
    fn page_sizes_and_rasters_stay_bounded() {
        let raster_of = |width, height| {
            raster(Extent { width, height }).map(|raster| (raster.width, raster.height))
        };
        assert_eq!(raster_of(200.0, 280.0), Some((400, 560)));
        assert_eq!(raster_of(1.0, 5000.0), Some((1, 2048)));
        assert_eq!(raster_of(100_000.0, 100_000.0), Some((2048, 2048)));
        assert_eq!(raster_of(f32::MAX, 1.0), Some((2048, 1)));
        for (width, height) in [
            (f32::INFINITY, 280.0),
            (200.0, f32::NAN),
            (0.0, 280.0),
            (-200.0, 280.0),
        ] {
            assert_eq!(raster_of(width, height), None, "{width} × {height}");
        }
        let wide = boxed(&["Wide"], &format!("0 0 1{} 280", "0".repeat(40)));
        assert_eq!(extract(&wide, &|| true), Some(Err(Fallback::Unreadable)));
        assert!(matches!(
            render(&wide, 0, &|| true),
            Some(Err(Version::Unreadable(_)))
        ));
    }

    /// A page renders its text in dark pixels on white.
    #[test]
    fn a_page_renders_its_text() {
        let rendered = render(&pdf(&["Hello"]), 0, &|| true).unwrap();
        let Version::Image(picture) = Comparison::between(rendered, Err(Version::Absent)).base
        else {
            panic!("the page did not render");
        };
        let pixels: Vec<&image::Rgba<u8>> = picture.raster.pixels().collect();
        assert!(pixels.iter().any(|pixel| pixel.0 == [255, 255, 255, 255]));
        assert!(
            pixels
                .iter()
                .any(|pixel| pixel.0[0] < 128 && pixel.0[3] == 255)
        );
    }
}
