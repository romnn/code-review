//! The hayro engine, behind the `pdf-rust` feature without `pdf`: hayro-interpret runs a page's
//! content through a device that collects what its glyphs say, and hayro rasterizes the page,
//! in pure Rust, with no library to load.
//!
//! A page's text is what its glyphs map to, in the order its content draws them; a glyph run
//! stroked right after a fill it repeats glyph for glyph, the same codes in the same places, each
//! mapped to the same text or each to none, reads once, as text both filled and stroked does.
//! Whitespace a glyph maps to is kept as it is.
//! Between glyphs, a space shows where the next one starts clearly past the end of the last,
//! and a line break where it sits a line away across the direction they run in, both measured
//! in the font size and writing direction of the glyphs.
//!
//! A page reads incomplete when its text may hold less than the page does: a glyph that maps to
//! no text, which reads as U+FFFD, a warning from hayro, such as a font it cannot load, and
//! content hayro leaves out without a warning, which is checked for apart from the reading: a
//! content stream or form that does not decode, and text shown in no font the resources name.
//! Content hayro's parser stops at, such as a syntax error partway through a content stream,
//! cannot be told apart from the end of the content through hayro's API, and text in optional
//! content hidden by default is left out as it is from the page's render.
//! A Type3 font's glyph procedures are neither read nor checked: a Type3 glyph reads as what its
//! font maps it to, and the procedure that draws it runs only as the page renders, so text a
//! procedure shows and content it leaves out never mark a page incomplete.
//!
//! The text is in drawing order, not reading order: columns a page draws line by line across
//! run together, right-to-left text reads in the order it was drawn, which need not be its
//! logical order, and widely letter-spaced text may read with spaces between its letters.
//!
//! hayro takes in a document's page tree as it opens it and interprets a page to its end once
//! it starts, so the bounds are checked between pages and before each glyph run: past them, the
//! page's text is no longer kept.
//! What hayro allocates within a page is bounded only by the blob's size; isolating the reading
//! in a process of its own is #194.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::peniko::ImageAlphaType;
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{RenderCache, RenderSettings, render_into};
use hayro_interpret::font::{Glyph, GlyphRun};
use hayro_interpret::hayro_cmap::{BfString, WritingMode};
use hayro_interpret::hayro_syntax::content::TypedIter;
use hayro_interpret::hayro_syntax::content::ops::TypedInstruction;
use hayro_interpret::hayro_syntax::object::dict::keys::{BBOX, CONTENTS, FORM, RESOURCES, SUBTYPE};
use hayro_interpret::hayro_syntax::object::{Array, Dict, Name, ObjectIdentifier, Stream};
use hayro_interpret::hayro_syntax::page::{Page, Resources as PageResources};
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

/// The deepest forms nest, as hayro interprets them: hayro leaves out a form nested deeper.
const MAX_FORM_DEPTH: u8 = 50;

/// The most forms the check of one page's content enters, each form counted once for each font
/// state, resources and depth it is drawn with; past them, the page reads as incomplete.
const MAX_FORMS: usize = 1000;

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
    // Whether hayro warned while it read the page, as it does where it cannot load a font.
    let warned = Arc::new(AtomicBool::new(false));
    // The text of a page's annotations is not its own, as pdfium's text of a page leaves it out.
    let settings = InterpreterSettings {
        render_content: RenderContent::PAGE,
        warning_sink: Arc::new({
            let warned = Arc::clone(&warned);
            move |_| warned.store(true, Ordering::Relaxed)
        }),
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
        let warned = warned.swap(false, Ordering::Relaxed);
        left = left.saturating_sub(text.chars);
        read.push(PageRead {
            text: text.text,
            complete: text.complete && !warned && shows_whole(page),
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
///
/// hayro decrypts a PDF whose user password is empty without saying it did, and has no way to
/// say whether a document is encrypted, so any PDF whose bytes hold the name `/Encrypt`, which
/// the trailer of every encrypted PDF has, is refused before hayro opens it, as pdfium's reading
/// refuses every encrypted PDF: its owner may have forbidden copying its text.
/// A PDF that holds the name for another reason, such as in uncompressed text, is refused too.
fn open(bytes: &[u8]) -> Result<Pdf, Fallback> {
    if names_encrypt(bytes) {
        return Err(Fallback::Encrypted);
    }
    Pdf::new(bytes.to_vec()).map_err(|err| match err {
        LoadPdfError::Decryption(_) => Fallback::Encrypted,
        LoadPdfError::Invalid => Fallback::Unreadable,
    })
}

/// Whether `bytes` hold the PDF name `/Encrypt`, however its characters are escaped.
fn names_encrypt(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .enumerate()
        .filter(|&(_, &byte)| byte == b'/')
        .any(|(slash, _)| name_is(bytes.get(slash + 1..).unwrap_or_default(), b"Encrypt"))
}

/// Whether the PDF name whose characters, after its slash, start `name` is `expected`, with
/// each `#` and two hex digits read as the character they escape.
fn name_is(mut name: &[u8], expected: &[u8]) -> bool {
    // PDF's whitespace and delimiters, which end a name.
    let ends = |byte: u8| b"\0\t\n\x0c\r ()<>[]{}/%".contains(&byte);
    let hex = |digit: u8| match digit {
        b'a'..=b'f' => digit - b'a' + 10,
        b'A'..=b'F' => digit - b'A' + 10,
        _ => digit - b'0',
    };
    let mut expected = expected.iter();
    loop {
        let (decoded, rest) = match name {
            [b'#', high, low, rest @ ..] if high.is_ascii_hexdigit() && low.is_ascii_hexdigit() => {
                ((hex(*high) << 4) | hex(*low), rest)
            }
            [byte, rest @ ..] if !ends(*byte) => (*byte, rest),
            _ => return expected.next().is_none(),
        };
        if expected.next() != Some(&decoded) {
            return false;
        }
        name = rest;
    }
}

/// Whether hayro took in all of `page`'s content, as far as can be told: every content stream
/// of the page decodes, and its content draws only forms that decode and shows text only in
/// fonts its resources name. hayro leaves out what does not, without a warning.
fn shows_whole(page: &Page<'_>) -> bool {
    let raw = page.raw();
    let decodes = if let Some(stream) = raw.get::<Stream<'_>>(CONTENTS) {
        stream.decoded_data().is_ok()
    } else if let Some(streams) = raw.get::<Array<'_>>(CONTENTS) {
        // The streams in order up to the first that is none or does not decode, which are all
        // of the array's items when every one is a stream that decodes.
        let decoded = streams
            .iter::<Stream<'_>>()
            .take_while(|stream| stream.decoded_data().is_ok())
            .count();
        decoded == streams.raw_iter().count()
    } else {
        !raw.contains_key(CONTENTS)
    };
    decodes && Scan::default().content(page.typed_operations(), page.resources(), None, false, 0)
}

/// The check of a page's content for what hayro leaves out of it without a warning.
#[derive(Default)]
struct Scan {
    /// How many forms the check entered.
    forms: usize,
    /// The forms that passed, each with whether a font was set as it was drawn, the form whose
    /// resources it was drawn with, none for the page's, and how many forms deep it was drawn:
    /// drawn the same way again, it passes again. Drawn deeper, it may nest past hayro's depth.
    passed: HashSet<(ObjectIdentifier, bool, Option<ObjectIdentifier>, u8)>,
}

impl Scan {
    /// Whether `ops`, drawn with `resources`, the page's or those of the form `scope`, a font
    /// the resources name set or not as `font` says, `depth` forms deep, shows text only in
    /// such fonts and draws only forms that decode.
    fn content(
        &mut self,
        mut ops: TypedIter<'_>,
        resources: &PageResources<'_>,
        scope: Option<ObjectIdentifier>,
        font: bool,
        depth: u8,
    ) -> bool {
        // Whether such a font is set, in each saved graphics state and, last, the current one.
        let mut fonts = vec![font];
        while let Some(op) = ops.next() {
            let current = fonts.last().copied().unwrap_or(false);
            match op {
                TypedInstruction::SaveState(_) => fonts.push(current),
                TypedInstruction::RestoreState(_) if fonts.len() > 1 => {
                    fonts.pop();
                }
                TypedInstruction::TextFont(font) => {
                    if let Some(slot) = fonts.last_mut() {
                        *slot = resources.get_font(font.0).is_some();
                    }
                }
                TypedInstruction::ShowText(_)
                | TypedInstruction::NextLineAndShowText(_)
                | TypedInstruction::ShowTextWithParameters(_)
                | TypedInstruction::ShowTexts(_)
                    if !current =>
                {
                    return false;
                }
                TypedInstruction::XObject(name)
                    if !self.form(name.0, resources, scope, current, depth) =>
                {
                    return false;
                }
                _ => {}
            }
        }
        true
    }

    /// Whether the external object `name` of `resources`, the page's or those of the form
    /// `scope`, drawn with a font set as `font` says, takes in all its content: one that is no
    /// form shows no text, and a form must decode, nest within hayro's depth, and pass
    /// [`Self::content`].
    fn form(
        &mut self,
        name: &Name<'_>,
        resources: &PageResources<'_>,
        scope: Option<ObjectIdentifier>,
        font: bool,
        depth: u8,
    ) -> bool {
        let Some(stream) = resources.get_x_object(name) else {
            return true;
        };
        let dict = stream.dict();
        if dict
            .get::<Name<'_>>(SUBTYPE)
            .is_none_or(|subtype| &*subtype != FORM)
        {
            return true;
        }
        let own = dict.get::<Dict<'_>>(RESOURCES).map(PageResources::new);
        // A form without resources of its own draws with those it is drawn with.
        let scope = if own.is_some() {
            Some(stream.obj_id())
        } else {
            scope
        };
        let drawn = (stream.obj_id(), font, scope, depth);
        if self.passed.contains(&drawn) {
            return true;
        }
        self.forms += 1;
        if self.forms > MAX_FORMS || depth >= MAX_FORM_DEPTH || dict.get::<[f32; 4]>(BBOX).is_none()
        {
            return false;
        }
        let Ok(decoded) = stream.decoded_data() else {
            return false;
        };
        let passed = self.content(
            TypedIter::new(&decoded),
            own.as_ref().unwrap_or(resources),
            scope,
            font,
            depth + 1,
        );
        if passed {
            self.passed.insert(drawn);
        }
        passed
    }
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
///
/// hayro gives a device no text rendering mode: text both filled and stroked comes as a fill,
/// then a stroke of the same run. So each run is read in full before any of it is taken into
/// the text, and a stroke right after a fill that it repeats glyph for glyph is not taken.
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
    /// The glyph run filled last.
    filled: Run,
    /// Whether `filled` is the run drawn last, which a stroke right after it may repeat.
    just_filled: bool,
    /// The glyph run being drawn.
    run: Run,
    /// Whether the text is still wanted.
    wanted: &'w dyn Fn() -> bool,
    /// Why the text stopped short, once it did; it keeps nothing more after.
    stopped: Option<Stop>,
}

/// A glyph run as read, before any of it is taken into the text.
#[derive(Debug, Default)]
struct Run {
    /// Each glyph, in the order drawn.
    glyphs: Vec<RunGlyph>,
    /// The text the glyphs say, one after another.
    said: String,
    /// How many characters `said` holds.
    chars: usize,
}

/// A glyph of a run as read.
#[derive(Debug)]
struct RunGlyph {
    /// The character code that drew it.
    code: u32,
    /// The bits of the transform that places it on the page.
    place: [u64; 6],
    /// Whether it maps to text; one that does not says U+FFFD.
    mapped: bool,
    /// Where what it says ends in the run's text.
    end: usize,
    /// Where it was drawn, to place the next glyph against.
    pen: Option<Pen>,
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
            filled: Run::default(),
            just_filled: false,
            run: Run::default(),
            wanted,
            stopped: None,
        }
    }

    /// Takes the run read last into the text, glyph by glyph, with the separators the glyphs'
    /// places call for; the text stops when it would hold more characters than it may.
    fn take(&mut self) {
        let run = std::mem::take(&mut self.run);
        let mut start = 0;
        for glyph in &run.glyphs {
            let said = run.said.get(start..glyph.end).unwrap_or_default();
            start = glyph.end;
            if !glyph.mapped {
                self.complete = false;
            }
            if let (Some(last), Some(pen)) = (self.pen, glyph.pen) {
                let explicit = said.starts_with(char::is_whitespace)
                    || self.text.ends_with(char::is_whitespace);
                match last.separator(&pen) {
                    Some('\n') if !self.text.ends_with('\n') => self.push("\n"),
                    Some(' ') if !explicit => self.push(" "),
                    _ => {}
                }
            }
            self.push(said);
            self.pen = glyph.pen;
            if self.stopped.is_some() {
                break;
            }
        }
        self.run = run;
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

impl Run {
    /// Reads each glyph of `run`, as `props` place them, in place of the run read before.
    ///
    /// It stops past `limit` characters: a run that says more never fits a page's text, so it
    /// repeats no run that was taken in.
    fn read(&mut self, run: &GlyphRun<'_, '_>, props: &DrawProps<'_>, limit: usize) {
        self.glyphs.clear();
        self.said.clear();
        self.chars = 0;
        for glyph in run.glyphs() {
            if self.chars > limit {
                return;
            }
            let placed = props.transform * glyph.transform();
            let mapped = glyph.as_unicode();
            let before = self.said.len();
            match &mapped {
                Some(BfString::Char(char)) => self.said.push(*char),
                Some(BfString::String(string)) => self.said.push_str(string),
                None => self.said.push(UNMAPPED),
            }
            self.chars += self.said.get(before..).unwrap_or_default().chars().count();
            self.glyphs.push(RunGlyph {
                code: glyph.char_code(),
                place: placed.as_coeffs().map(f64::to_bits),
                mapped: mapped.is_some(),
                end: self.said.len(),
                pen: Pen::of(placed, run.writing_mode(), advance(glyph)),
            });
        }
    }

    /// Whether this run draws the glyphs `other` drew, by the same codes in the same places,
    /// each mapped to the same text or each to none.
    fn repeats(&self, other: &Self) -> bool {
        let same = |glyph: &RunGlyph, other: &RunGlyph| {
            (glyph.code, glyph.place, glyph.mapped, glyph.end)
                == (other.code, other.place, other.mapped, other.end)
        };
        self.said == other.said
            && self.glyphs.len() == other.glyphs.len()
            && self
                .glyphs
                .iter()
                .zip(&other.glyphs)
                .all(|(glyph, other)| same(glyph, other))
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
        self.run.read(run, &props, self.limit);
        let repeat = matches!(mode, DrawMode::Stroke(_))
            && self.just_filled
            && self.run.repeats(&self.filled);
        if !repeat {
            self.take();
        }
        self.just_filled = matches!(mode, DrawMode::Fill(_) | DrawMode::FillAndStroke(..));
        if self.just_filled {
            std::mem::swap(&mut self.filled, &mut self.run);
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
    use crate::pdf::MAX_PAGE_CHARS;
    use crate::pdf::testing::{OPENS_WITHOUT_PASSWORD, Part, boxed, chained, drawn, in_parts, pdf};

    /// Each page of `pdf` as hayro reads it.
    fn read(pdf: &[u8]) -> Vec<PageRead> {
        extract(pdf, &|| true).unwrap().unwrap()
    }

    /// The text of each page of `pdf`.
    fn texts(pdf: &[u8]) -> Vec<String> {
        read(pdf).into_iter().map(|page| page.text).collect()
    }

    /// Whether each page of `pdf` reads complete.
    fn completes(pdf: &[u8]) -> Vec<bool> {
        read(pdf).iter().map(|page| page.complete).collect()
    }

    /// A glyph that maps to no text reads as U+FFFD and marks its page incomplete; a page whose
    /// glyphs all map is complete.
    #[test]
    fn an_unmapped_glyph_reads_as_a_replacement_character() {
        let pdf = drawn(&[
            "BT /F1 12 Tf 20 260 Td (Cover) Tj ET",
            "BT /F2 12 Tf 20 260 Td (BAD) Tj ET",
        ]);
        assert_eq!(texts(&pdf), ["Cover", "B\u{fffd}D"]);
        assert_eq!(completes(&pdf), [true, false]);
    }

    /// Content hayro leaves out marks its page incomplete: a content stream that does not
    /// decode, text in a font the page does not name or before any font is set, as after the
    /// state that set one is restored, text in a font hayro cannot load, and a form whose content
    /// does not decode; what hayro does read stays.
    #[test]
    fn omitted_content_marks_its_page_incomplete() {
        let kept = "BT /F1 12 Tf 20 260 Td (Kept) Tj ET";
        let pdf = in_parts(&[
            &[Part::Drawn(kept), Part::Corrupt],
            &[Part::Drawn("BT /F9 12 Tf 20 260 Td (Gone) Tj ET")],
            &[Part::Drawn("BT 20 260 Td (Bare) Tj ET")],
            &[Part::Drawn("q /F1 12 Tf Q BT 20 260 Td (Lost) Tj ET")],
            &[Part::Drawn("BT /F4 12 Tf 20 260 Td (Odd) Tj ET")],
            &[Part::Drawn("/Fx Do")],
            // Complete: a font set before a saved state lasts in it, a form shows its text, and
            // a form drawn more often than the check enters forms is checked once.
            &[Part::Drawn("BT /F1 12 Tf ET q BT 20 260 Td (Kept) Tj ET Q")],
            &[Part::Drawn("/Fg Do")],
            &[Part::Drawn(&"/Fg Do ".repeat(MAX_FORMS + 1))],
        ]);
        assert_eq!(
            completes(&pdf),
            [false, false, false, false, false, false, true, true, true]
        );
        let texts = texts(&pdf);
        assert_eq!(texts[0], "Kept");
        assert_eq!(texts[7], "Form");
    }

    /// A run stroked right after a fill of the same codes in the same places, in a font that maps
    /// them to other text, is text of its own.
    #[test]
    fn same_codes_in_other_fonts_read_as_their_own_text() {
        let pdf = drawn(&[
            "BT /F1 12 Tf 20 260 Td (A) Tj ET BT 1 Tr /F3 12 Tf 20 260 Td (A) Tj ET",
            // The same text filled, then stroked, reads once.
            "BT /F1 12 Tf 20 260 Td (A) Tj ET BT 1 Tr /F1 12 Tf 20 260 Td (A) Tj ET",
        ]);
        assert_eq!(texts(&pdf), ["AB", "A"]);
    }

    /// A form drawn within hayro's depth reads, and drawn again deeper than hayro nests forms,
    /// where hayro leaves it out, marks its page incomplete, though it read whole nearer the
    /// page.
    #[test]
    fn a_form_drawn_again_past_hayro_s_depth_marks_its_page_incomplete() {
        let deepest = chained(usize::from(MAX_FORM_DEPTH) - 1);
        let past = chained(usize::from(MAX_FORM_DEPTH));
        assert_eq!(texts(&deepest), ["Form Form"]);
        assert_eq!(completes(&deepest), [true]);
        assert_eq!(texts(&past), ["Form"]);
        assert_eq!(completes(&past), [false]);
    }

    /// Text filled and stroked whose fill takes the last characters a page may hold reads: its
    /// stroke counts for nothing.
    #[test]
    fn a_filled_and_stroked_run_that_fills_the_page_s_quota_reads() {
        let text = "x".repeat(MAX_PAGE_CHARS);
        let pdf = drawn(&[&format!("BT /F1 1 Tf 0 10 Td 2 Tr ({text}) Tj ET")]);
        assert_eq!(texts(&pdf), [text]);
    }

    /// A stroke of the codes a fill drew in the same places that maps to no text, where the
    /// fill's font maps them to U+FFFD, is no repeat of it: its page is incomplete.
    #[test]
    fn an_unmapped_stroke_never_repeats_a_replacement_character() {
        let pdf = drawn(&[
            "BT /F5 12 Tf 20 260 Td (A) Tj ET BT 1 Tr /F2 12 Tf 20 260 Td (A) Tj ET",
            "BT /F5 12 Tf 20 260 Td (A) Tj ET",
        ]);
        assert_eq!(completes(&pdf), [false, true]);
    }

    /// hayro would decrypt a PDF whose user password is empty, so its refusal is the engine's.
    #[test]
    fn hayro_could_open_the_encrypted_fixture() {
        assert!(Pdf::new(OPENS_WITHOUT_PASSWORD.to_vec()).is_ok());
    }

    /// The name `/Encrypt` is found however its characters are escaped, and only as a whole
    /// name.
    #[test]
    fn the_encrypt_name_is_found_as_a_name() {
        for (bytes, named) in [
            (&b"trailer << /Root 1 0 R /Encrypt 5 0 R >>"[..], true),
            (b"<</Encr#79pt 5 0 R>>", true),
            (b"/#45ncrypt", true),
            (b"/EncryptMetadata false", false),
            (b"/Enc", false),
            (b"(Encrypt) Tj", false),
        ] {
            assert_eq!(
                names_encrypt(bytes),
                named,
                "{}",
                String::from_utf8_lossy(bytes)
            );
        }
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
    /// has none; a page wider than a 32-bit float holds neither reads nor renders.
    #[test]
    fn page_sizes_and_rasters_stay_bounded() {
        let raster_of = |width, height| {
            raster(Extent { width, height }).map(|raster| (raster.width, raster.height))
        };
        assert_eq!(raster_of(200.0, 280.0), Some((400, 560)));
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
