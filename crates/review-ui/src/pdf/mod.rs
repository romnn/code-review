//! A changed PDF's pages: each version's page text and size, read within fixed bounds, the
//! pairs of pages the navigator steps through with each pair's text diff, and a page pair
//! rendered for the image comparison and the page viewer.
//!
//! One engine reads and renders, chosen as the crate is built: pdfium behind the `pdf` feature,
//! loaded the first time a PDF is read, never before, and otherwise hayro, in pure Rust, behind
//! `pdf-rust`.
//! Both versions of a PDF are therefore always read by the same engine.
//! A build with neither reads no PDF: a changed PDF's row says the build has no preview.
//! The bounds cap what cr reads and keeps: the blob's size before it is read, the page count
//! before any page's text is read, and each page's characters, before pdfium copies its text
//! out and as hayro's text grows.
//! What an engine allocates as it opens a document or works within a page is not capped, and a
//! read no longer wanted stops only between pages, and with hayro between glyph runs; isolating
//! that work is #194.
//!
//! A page's text is compared as extracted, in order, with only its line-break encodings made
//! one: nothing else is dropped, joined or reordered before deciding whether two pages say the
//! same, so different extracts never compare equal.
//! A page whose extract is incomplete, with glyphs that map to no text, could differ where its
//! text cannot say, so it never compares equal either.
//! A page's words are then aligned in order, and the changes read a sentence a row, with the
//! words that changed marked and characters that never show written out as the code rows write
//! them. Pages that differ only in a line break on one
//! side where the other has a space say only their line breaks differ; every other whitespace
//! shows. Pages whose sentences only moved, each exactly once, show the moved sentences where
//! they are now.
//!
//! Pages pair by their text: a text that is on exactly one page of each version, and not
//! blank, anchors those two pages to each other, and a pair whose order reverses against
//! another's was reordered. Between the anchors in order, the pages left pair by position
//! where both versions have as many, show as added or removed where only one has any, and as
//! unmatched otherwise.
//! Duplicated and blank pages, such as scanned ones, never anchor, nor do incomplete ones.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use review_core::analysis::Chunk;

use crate::images::{Decoded, Extent, Version};
use crate::rows::{MovedPassage, PageRows};

cfg_select! {
    feature = "pdf" => {
        mod pdfium;
        use self::pdfium as engine;
        // pdfium reads even where `pdf-rust` puts hayro in the build as well, unused.
        #[cfg(feature = "pdf-rust")]
        use {hayro as _, hayro_interpret as _};
    }
    feature = "pdf-rust" => {
        mod hayro;
        use self::hayro as engine;
    }
    _ => {
        mod no_engine;
        use self::no_engine as engine;
    }
}

/// Whether this build has an engine that reads and renders PDFs.
pub const READS_PDFS: bool = engine::READS_PDFS;

/// The most pages a version may have to be read.
pub const MAX_PAGES: u32 = 500;

/// The most characters one page may hold to be read.
#[cfg_attr(
    not(any(feature = "pdf", feature = "pdf-rust")),
    expect(dead_code, reason = "only an engine's reading meets it")
)]
pub const MAX_PAGE_CHARS: usize = 100_000;

/// The most characters a version's pages may hold together to be read.
#[cfg_attr(
    not(any(feature = "pdf", feature = "pdf-rust")),
    expect(dead_code, reason = "only an engine's reading meets it")
)]
pub const MAX_CHARS: usize = 1_000_000;

/// The resolution a page renders at, in dots per inch, within the comparison's display edge.
#[cfg_attr(
    not(any(feature = "pdf", feature = "pdf-rust")),
    expect(dead_code, reason = "only an engine renders pages")
)]
const DPI: u16 = 144;

/// Whether `bytes` are a PDF, by its header.
#[must_use]
pub fn is_pdf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"%PDF-")
}

/// Why a changed PDF shows no pages.
#[cfg_attr(
    not(feature = "pdf"),
    expect(
        dead_code,
        reason = "hayro never fails to start, and a build without an engine meets no page bound"
    )
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fallback {
    /// A blob larger than the comparison reads, with its size in bytes.
    TooLarge(u64),
    /// More pages than [`MAX_PAGES`], with the count.
    TooManyPages(u32),
    /// A page with more characters than [`MAX_PAGE_CHARS`], or pages with more than
    /// [`MAX_CHARS`] together.
    TooMuchText,
    /// An encrypted PDF, whether or not it opens without a password.
    Encrypted,
    /// A blob that could not be read, or a PDF the engine cannot load.
    Unreadable,
    /// No engine reads PDFs, with what the PDF's row says instead: pdfium could not be loaded,
    /// or the build has no engine.
    Unavailable(String),
}

impl Fallback {
    /// Why the version named `side` shows no pages, as the binary line says it, or, when no
    /// engine reads PDFs, what the PDF's row says instead.
    #[must_use]
    pub fn reason(&self, side: &str) -> String {
        match self {
            Self::TooLarge(bytes) => {
                let tenths = bytes / 100_000;
                format!(
                    "{side} too large to read ({}.{} MB)",
                    tenths / 10,
                    tenths % 10
                )
            }
            Self::TooManyPages(pages) => {
                format!("{side} has {pages} pages, more than {MAX_PAGES} to read")
            }
            Self::TooMuchText => format!("{side} has too much text to read"),
            Self::Encrypted => format!("{side} is encrypted"),
            Self::Unreadable => format!("{side} could not be read as a PDF"),
            Self::Unavailable(why) => why.clone(),
        }
    }
}

/// How one page pair's texts compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageKind {
    /// Both pages have the same text.
    Same,
    /// Neither page has any text, as a scanned page has none.
    NoText,
    /// The pages have the same words in the same order, with line breaks where the other has
    /// spaces.
    LineBreaks,
    /// The pages have the same sentences, some of them moved, each exactly once.
    Moved,
    /// The pages' text changed.
    Changed,
    /// Pages whose texts read alike, at least one of them incomplete, so they could differ in
    /// glyphs that map to no text.
    Incomplete,
    /// A page only the head has.
    Added,
    /// A page only the base has.
    Removed,
    /// Pages of the same text whose order among the pages reverses against another pair's.
    Reordered,
    /// A page with no page to pair with, among pages of both versions that do not pair up.
    Unmatched,
}

/// A page of each version, or of one, as the navigator steps through them.
#[derive(Debug, Clone, PartialEq)]
pub struct PagePair {
    /// The base's page, zero-based.
    pub base: Option<u32>,
    /// The head's page, zero-based.
    pub head: Option<u32>,
    /// How their texts compare.
    pub kind: PageKind,
    /// What their rows show: the changes from the base page's text to the head page's, a
    /// missing page's text empty, or the sentences that moved.
    pub rows: PageRows,
    /// Whether both pages' extracts are complete, as [`PageRead::complete`] says; a missing
    /// page's is.
    pub complete: bool,
}

/// A page as the engine reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct PageRead {
    /// Its text, as extracted.
    pub text: String,
    /// Whether the text holds all the page shows, as far as the engine can tell.
    ///
    /// hayro's extract is incomplete where a glyph maps to no text, which reads as U+FFFD, and
    /// where hayro leaves content out that can be told, as the `hayro` module says.
    /// pdfium's text API reports neither unmapped glyphs nor content it leaves out, so pdfium's
    /// pages are always complete: an unmapped glyph reads as whatever pdfium makes of it.
    pub complete: bool,
    /// Its width and height in points as it displays, turned as its rotation says, which is
    /// the size it renders at.
    pub size: Extent,
}

/// A changed PDF's pages, as reading both versions found them.
#[derive(Debug, Clone, PartialEq)]
pub struct Pages {
    /// How many pages the base has, none when it is absent.
    pub base: u32,
    /// How many pages the head has.
    pub head: u32,
    /// Every page of both, in pairs, in the head's order with the base's other pages where
    /// they fall.
    pub pairs: Vec<PagePair>,
    /// The size of each of the base's pages, as [`PageRead::size`] says.
    pub base_sizes: Vec<Extent>,
    /// The size of each of the head's pages.
    pub head_sizes: Vec<Extent>,
}

impl Pages {
    /// The pairs of `base`'s and `head`'s pages as extracted, each `None` for an absent
    /// version.
    #[must_use]
    pub fn of(base: Option<&[PageRead]>, head: Option<&[PageRead]>) -> Self {
        let read = |pages: Option<&[PageRead]>| -> Vec<PageText> {
            pages
                .unwrap_or_default()
                .iter()
                .map(|page| PageText {
                    text: page.text.replace("\r\n", "\n").replace('\r', "\n"),
                    complete: page.complete,
                })
                .collect()
        };
        let sizes = |pages: Option<&[PageRead]>| -> Vec<Extent> {
            pages
                .unwrap_or_default()
                .iter()
                .map(|page| page.size)
                .collect()
        };
        let (base_sizes, head_sizes) = (sizes(base), sizes(head));
        let (base, head) = (read(base), read(head));
        let count = |pages: &[PageText]| u32::try_from(pages.len()).unwrap_or(u32::MAX);
        // A missing page has no text, all of it read.
        let text = |pages: &[PageText], page: Option<usize>| -> PageText {
            page.and_then(|page| pages.get(page))
                .cloned()
                .unwrap_or(PageText {
                    text: String::new(),
                    complete: true,
                })
        };
        let pairs = pair(&base, &head)
            .into_iter()
            .map(|(old, new, kind)| {
                let (old_text, new_text) = (text(&base, old), text(&head, new));
                let (compared, rows) = compare(&old_text, &new_text);
                PagePair {
                    complete: old_text.complete && new_text.complete,
                    base: old.and_then(|page| u32::try_from(page).ok()),
                    head: new.and_then(|page| u32::try_from(page).ok()),
                    // Only a pair of pages compares as a pair; a page alone is added, removed
                    // or unmatched whatever its text.
                    kind: if old.is_some() && new.is_some() && kind != PageKind::Reordered {
                        compared
                    } else {
                        kind
                    },
                    rows,
                }
            })
            .collect();
        Self {
            base: count(&base),
            head: count(&head),
            pairs,
            base_sizes,
            head_sizes,
        }
    }

    /// The pair to show first: the first whose text changed or that moved, else the first.
    #[must_use]
    pub fn first_changed(&self) -> usize {
        self.pairs
            .iter()
            .position(|pair| {
                !matches!(
                    pair.kind,
                    PageKind::Same | PageKind::NoText | PageKind::LineBreaks
                )
            })
            .unwrap_or(0)
    }

    /// What the navigator says of pair `index`, such as `Base 2/8 → Head 4/9 · reordered`.
    #[must_use]
    pub fn describe(&self, index: usize) -> Option<String> {
        let pair = self.pairs.get(index)?;
        let side = |name: &str, page: Option<u32>, count: u32| {
            page.map(|page| format!("{name} {}/{count}", page + 1))
        };
        let sides: Vec<String> = [
            side("Base", pair.base, self.base),
            side("Head", pair.head, self.head),
        ]
        .into_iter()
        .flatten()
        .collect();
        let kind = match pair.kind {
            PageKind::Same => "extracted text identical",
            PageKind::NoText => "no text extracted",
            PageKind::LineBreaks => "only the line breaks differ",
            PageKind::Moved => "same text, different order",
            PageKind::Changed => "text changed",
            PageKind::Incomplete => "extracted text incomplete",
            PageKind::Added => "added page",
            PageKind::Removed => "removed page",
            PageKind::Reordered => "reordered · extracted text identical",
            PageKind::Unmatched => "no page to compare with",
        };
        // Pages whose texts compare alike say they are incomplete in their kind.
        let incomplete = if pair.complete || pair.kind == PageKind::Incomplete {
            ""
        } else {
            " · extracted text incomplete"
        };
        Some(format!("{} · {kind}{incomplete}", sides.join(" → ")))
    }
}

/// A page's text as its pages pair and compare: as extracted, its line breaks made one.
#[derive(Clone)]
struct PageText {
    text: String,
    /// Whether every glyph mapped to text, as [`PageRead::complete`] says.
    complete: bool,
}

/// How often a text is on a page of each version, and the last page it is on in each.
#[derive(Default)]
struct Seen {
    base: usize,
    head: usize,
    base_page: usize,
    head_page: usize,
}

/// Pairs the pages `base` and `head`, by index, as the module says; each pair's kind is
/// [`PageKind::Same`] until [`compare`] says how its texts compare.
fn pair(base: &[PageText], head: &[PageText]) -> Vec<(Option<usize>, Option<usize>, PageKind)> {
    // The texts on exactly one page of each version, not blank, both pages complete.
    let mut seen: HashMap<&str, Seen> = HashMap::new();
    for (page, read) in base.iter().enumerate() {
        let entry = seen.entry(&read.text).or_default();
        entry.base += 1;
        entry.base_page = page;
    }
    for (page, read) in head.iter().enumerate() {
        let entry = seen.entry(&read.text).or_default();
        entry.head += 1;
        entry.head_page = page;
    }
    let complete =
        |pages: &[PageText], page: usize| pages.get(page).is_some_and(|read| read.complete);
    let mut anchors: Vec<(usize, usize)> = seen
        .iter()
        .filter(|&(text, seen)| {
            seen.base == 1
                && seen.head == 1
                && !text.trim().is_empty()
                && complete(base, seen.base_page)
                && complete(head, seen.head_page)
        })
        .map(|(_, seen)| (seen.base_page, seen.head_page))
        .collect();
    anchors.sort_unstable();
    let reordered: HashSet<(usize, usize)> = anchors
        .iter()
        .filter(|&&(old, new)| {
            anchors
                .iter()
                .any(|&(other_old, other_new)| (old < other_old) != (new < other_new))
        })
        .copied()
        .collect();
    let matched_base: HashSet<usize> = anchors.iter().map(|&(old, _)| old).collect();
    let moved: HashMap<usize, usize> = reordered.iter().map(|&(old, new)| (new, old)).collect();
    // Each gap before an anchor in order, then the anchor; the last gap ends with the pages.
    let end = (base.len(), head.len());
    let ends: Vec<(usize, usize)> = anchors
        .iter()
        .filter(|anchor| !reordered.contains(anchor))
        .copied()
        .chain([end])
        .collect();
    let mut pairs = Vec::new();
    let mut from = (0, 0);
    for (old, new) in ends {
        let free_base: Vec<usize> = (from.0..old)
            .filter(|page| !matched_base.contains(page))
            .collect();
        let free_head: Vec<usize> = (from.1..new)
            .filter(|page| !moved.contains_key(page))
            .collect();
        let mut by_head: HashMap<usize, (Option<usize>, PageKind)> = HashMap::new();
        if free_base.len() == free_head.len() {
            for (&old, &new) in free_base.iter().zip(&free_head) {
                by_head.insert(new, (Some(old), PageKind::Same));
            }
        } else {
            let (removed, added) = if free_base.is_empty() || free_head.is_empty() {
                (PageKind::Removed, PageKind::Added)
            } else {
                (PageKind::Unmatched, PageKind::Unmatched)
            };
            pairs.extend(free_base.iter().map(|&old| (Some(old), None, removed)));
            for &new in &free_head {
                by_head.insert(new, (None, added));
            }
        }
        for page in from.1..new {
            if let Some(&old) = moved.get(&page) {
                pairs.push((Some(old), Some(page), PageKind::Reordered));
            } else if let Some(&(old, kind)) = by_head.get(&page) {
                pairs.push((old, Some(page), kind));
            }
        }
        if (old, new) != end {
            pairs.push((Some(old), Some(new), PageKind::Same));
        }
        from = (old + 1, new + 1);
    }
    pairs
}

/// How the page text `old` compares with `new`, each as extracted with its line breaks made
/// one, and the rows that show it.
///
/// Where either is incomplete, the glyphs that map to no text could differ: texts that read
/// alike, or differ only in their line breaks, are [`PageKind::Incomplete`], and passages in
/// another order are changed, never moved, since a move says the passage is the same.
fn compare(old: &PageText, new: &PageText) -> (PageKind, PageRows) {
    let none = || PageRows::Edits(Arc::new(Vec::new()));
    let complete = old.complete && new.complete;
    let alike = if complete {
        PageKind::Same
    } else {
        PageKind::Incomplete
    };
    let (old, new) = (old.text.as_str(), new.text.as_str());
    if old.trim().is_empty() && new.trim().is_empty() && complete {
        return (PageKind::NoText, none());
    }
    if old == new {
        return (alike, none());
    }
    // A line break where the other has a space is the only difference passed over; every other
    // whitespace shows, as extracted.
    let (old, new) = (old.replace('\n', " "), new.replace('\n', " "));
    if old == new {
        let kind = if complete {
            PageKind::LineBreaks
        } else {
            alike
        };
        return (kind, none());
    }
    let (old, new) = (rows(&old), rows(&new));
    let chunks = Chunk::between(&old, &new);
    let passages = if complete {
        moved(&old, &new, &chunks)
    } else {
        None
    };
    match passages {
        Some(passages) => (PageKind::Moved, PageRows::Moved(Arc::new(passages))),
        None => (PageKind::Changed, PageRows::Edits(Arc::new(chunks))),
    }
}

/// The passages `chunks` only moved, from `old` to `new`, at their new places, when each of
/// them was taken out in one place and put back unchanged in one other, and its text is
/// nowhere else on either side; `None` when anything else changed or a match is ambiguous.
fn moved(old: &str, new: &str, chunks: &[Chunk]) -> Option<Vec<MovedPassage>> {
    let once = |text: &str, passage: &str| text.matches(passage).count() == 1;
    let removed: Vec<&Chunk> = chunks
        .iter()
        .filter(|chunk| chunk.added.is_empty())
        .collect();
    let added: Vec<&Chunk> = chunks
        .iter()
        .filter(|chunk| chunk.removed.is_empty())
        .collect();
    if removed.is_empty() || removed.len() + added.len() != chunks.len() {
        return None;
    }
    if removed.len() != added.len() {
        return None;
    }
    added
        .into_iter()
        .map(|arrived| {
            let passage = arrived.added.as_str();
            let left = removed
                .iter()
                .find(|left| left.removed == passage)
                .filter(|_| once(old, passage) && once(new, passage))?;
            Some(MovedPassage {
                chunk: arrived.clone(),
                from: left.old.start,
            })
        })
        .collect()
}

/// `text`, with no line breaks, as rows to read, a sentence a row: a row ends after `.`, `!`
/// or `?` before a space and more text, and takes that space. Nothing else changes, so two texts
/// have the same rows exactly when they are the same, and the rows draw characters that never
/// show as the code rows do.
fn rows(text: &str) -> String {
    let mut rows = String::new();
    let mut chars = text.chars().peekable();
    while let Some(char) = chars.next() {
        rows.push(char);
        if matches!(char, '.' | '!' | '?') && chars.next_if_eq(&' ').is_some() {
            // A space the text ends on stays, so `A. ` never reads as `A.`.
            rows.push(if chars.peek().is_some() { '\n' } else { ' ' });
        }
    }
    if !rows.is_empty() && !rows.ends_with('\n') {
        rows.push('\n');
    }
    rows
}

/// Each page of the PDF `bytes` as the engine reads it, within the bounds, or why the PDF shows
/// no pages instead; runs in the background.
///
/// Before each page it asks whether its text is still `wanted`, and once it is not, it stops
/// and returns `None`.
pub fn extract(bytes: &[u8], wanted: &dyn Fn() -> bool) -> Option<Result<Vec<PageRead>, Fallback>> {
    engine::extract(bytes, wanted)
}

/// Page `page` of the PDF `bytes` rendered on white within the comparison's display edge, or
/// what shows in its place; runs in the background.
///
/// Its size is the page's in points, so pages of other sizes are never compared
/// pixel by pixel, even where both renders reach the display edge at one size.
/// Once the page is no longer `wanted` as the engine has the document open, before it renders,
/// it returns `None`.
pub(crate) fn render(
    bytes: &[u8],
    page: u32,
    wanted: &dyn Fn() -> bool,
) -> Option<Result<Decoded, Version>> {
    engine::render(bytes, page, wanted)
}

/// Tiny PDFs written out for tests, which only an engine reads.
#[cfg(all(test, any(feature = "pdf", feature = "pdf-rust")))]
pub(crate) mod testing;

#[cfg(test)]
mod tests {
    use super::*;

    /// Pages as the reading finds them, each 200 × 280 points large, every glyph mapped.
    fn texts(pages: &[&str]) -> Vec<PageRead> {
        pages
            .iter()
            .map(|page| PageRead {
                text: (*page).to_owned(),
                complete: true,
                size: Extent {
                    width: 200.0,
                    height: 280.0,
                },
            })
            .collect()
    }

    /// Each pair's pages, one-based as the navigator numbers them, and kind.
    fn paired(base: &[&str], head: &[&str]) -> Vec<(Option<u32>, Option<u32>, PageKind)> {
        Pages::of(Some(&texts(base)), Some(&texts(head)))
            .pairs
            .into_iter()
            .map(|pair| {
                (
                    pair.base.map(|page| page + 1),
                    pair.head.map(|page| page + 1),
                    pair.kind,
                )
            })
            .collect()
    }

    /// An inserted page only shifts the pages after it, which stay in order, and a page whose
    /// text changed pairs by position between the anchors around it.
    #[test]
    fn an_inserted_page_is_added_and_the_rest_stay_in_order() {
        use PageKind::{Added, Changed, Same, Unmatched};
        assert_eq!(
            paired(&["a\n", "b\n", "c\n"], &["a\n", "new\n", "b\n", "c\n"]),
            [
                (Some(1), Some(1), Same),
                (None, Some(2), Added),
                (Some(2), Some(3), Same),
                (Some(3), Some(4), Same),
            ]
        );
        assert_eq!(
            paired(&["a\n", "b\n", "c\n"], &["a\n", "b2\n", "c\n"]),
            [
                (Some(1), Some(1), Same),
                (Some(2), Some(2), Changed),
                (Some(3), Some(3), Same),
            ]
        );
        // A changed page beside an inserted one has no anchor to pair by, so both versions'
        // pages there are unmatched.
        assert_eq!(
            paired(&["a\n", "b\n", "c\n"], &["a\n", "new\n", "b2\n", "c\n"]),
            [
                (Some(1), Some(1), Same),
                (Some(2), None, Unmatched),
                (None, Some(2), Unmatched),
                (None, Some(3), Unmatched),
                (Some(3), Some(4), Same),
            ]
        );
    }

    /// Two pages that swap places are both reordered, while the pages around them stay in
    /// order, and the navigator says so.
    #[test]
    fn swapped_pages_are_reordered() {
        use PageKind::{Reordered, Same};
        let base = ["a\n", "b\n", "c\n", "d\n"];
        let head = ["a\n", "c\n", "b\n", "d\n"];
        assert_eq!(
            paired(&base, &head),
            [
                (Some(1), Some(1), Same),
                (Some(3), Some(2), Reordered),
                (Some(2), Some(3), Reordered),
                (Some(4), Some(4), Same),
            ]
        );
        let pages = Pages::of(Some(&texts(&base)), Some(&texts(&head)));
        assert_eq!(pages.first_changed(), 1);
        assert_eq!(
            pages.describe(1).as_deref(),
            Some("Base 3/4 → Head 2/4 · reordered · extracted text identical")
        );
    }

    /// Blank pages, as scanned ones read, and duplicated pages anchor nothing: they pair by
    /// position where the counts agree and are unmatched where they do not, and every page
    /// stays reachable.
    #[test]
    fn blank_and_duplicated_pages_never_anchor() {
        use PageKind::{NoText, Same, Unmatched};
        assert_eq!(
            paired(&["", ""], &["", ""]),
            [(Some(1), Some(1), NoText), (Some(2), Some(2), NoText)]
        );
        assert_eq!(
            paired(&["", "", "x\n"], &["", "x\n"]),
            [
                (Some(1), None, Unmatched),
                (Some(2), None, Unmatched),
                (None, Some(1), Unmatched),
                (Some(3), Some(2), Same),
            ]
        );
        let unmatched = paired(&["dup\n", "dup\n"], &["dup\n", "dup\n", "dup\n"]);
        assert_eq!(
            unmatched,
            [
                (Some(1), None, Unmatched),
                (Some(2), None, Unmatched),
                (None, Some(1), Unmatched),
                (None, Some(2), Unmatched),
                (None, Some(3), Unmatched),
            ]
        );
    }

    /// The kind and rows of one page pair, base `old` and head `new`.
    fn compared(old: &str, new: &str) -> (PageKind, PageRows) {
        let pages = Pages::of(Some(&texts(&[old])), Some(&texts(&[new])));
        let pair = pages.pairs.into_iter().next().unwrap();
        (pair.kind, pair.rows)
    }

    /// The changes rows show, or a panic naming what shows instead.
    fn edits(rows: &PageRows) -> &[Chunk] {
        match rows {
            PageRows::Edits(chunks) => chunks,
            PageRows::Moved(_) => panic!("passages moved: {rows:?}"),
        }
    }

    /// Extracts that differ never compare equal: a line break that splits a word or a token,
    /// labels and values that swapped, and a character that never shows each show a change.
    #[test]
    fn different_extracts_never_compare_equal() {
        let lines = |lines: &[&str]| lines.join("\n");
        for (old, new) in [
            (lines(&["They re-", "signed."]), lines(&["They resigned."])),
            (lines(&["Pass -", "force."]), lines(&["Pass -force."])),
            (
                lines(&["From", "Paris", "To", "Rome"]),
                lines(&["From", "Rome", "To", "Paris"]),
            ),
            (lines(&["ab"]), lines(&["a\u{200c}b"])),
            // A joiner and the same written out are other text.
            (lines(&["a\u{200c}b"]), lines(&["a⟨U+200C⟩b"])),
            // Whitespace other than a line break shows.
            (lines(&["A B"]), lines(&["A  B"])),
            (lines(&["A\tB"]), lines(&["A B"])),
            // A space after the last sentence is text too.
            (lines(&["A."]), lines(&["A. "])),
        ] {
            let (kind, rows) = compared(&old, &new);
            assert_eq!(kind, PageKind::Changed, "{old:?} → {new:?}");
            assert!(!edits(&rows).is_empty(), "{old:?} → {new:?}");
        }
        // The joiner is kept, for the rows to write out, never dropped.
        let (_, rows) = compared("ab", "a\u{200c}b");
        assert_eq!(edits(&rows)[0].added, "a\u{200c}b\n");
    }

    /// Identical text, text with nothing on it, and text wrapped onto other lines show no rows,
    /// and the navigator says which.
    #[test]
    fn rewrapped_and_identical_text_show_no_rows() {
        let wrapped = (
            &["The quick brown fox", "jumps over the dog."].join("\r\n"),
            &["The quick brown", "fox jumps over", "the dog."].join("\n"),
        );
        for ((old, new), kind, said) in [
            (
                (&"Same text.".to_owned(), &"Same text.".to_owned()),
                PageKind::Same,
                "extracted text identical",
            ),
            (
                (&String::new(), &" ".to_owned()),
                PageKind::NoText,
                "no text extracted",
            ),
            (wrapped, PageKind::LineBreaks, "only the line breaks differ"),
        ] {
            let pages = Pages::of(Some(&texts(&[old])), Some(&texts(&[new])));
            let pair = &pages.pairs[0];
            assert_eq!(pair.kind, kind);
            assert_eq!(edits(&pair.rows).len(), 0);
            assert_eq!(
                pages.describe(0),
                Some(format!("Base 1/1 → Head 1/1 · {said}"))
            );
        }
    }

    /// Paragraphs that swapped are the same text in another order: the one that moved shows
    /// where it is now, with where it was.
    #[test]
    fn swapped_paragraphs_are_moved() {
        let paragraphs = |first: &str, second: &str| [first, second].join("\n");
        let (kind, rows) = compared(
            &paragraphs("A one.", "B two."),
            &paragraphs("B two.", "A one."),
        );
        assert_eq!(kind, PageKind::Moved);
        let PageRows::Moved(passages) = rows else {
            panic!("nothing moved: {rows:?}");
        };
        assert_eq!(passages.len(), 1);
        assert_eq!(
            (passages[0].chunk.added.as_str(), passages[0].from),
            ("A one.\n", 0)
        );
        // A space more in the moved paragraph is an edit, never a move alone.
        let (kind, rows) = compared(
            &paragraphs("A one.", "B two."),
            &paragraphs("B two.", "A  one."),
        );
        assert_eq!(kind, PageKind::Changed);
        assert!(edits(&rows).iter().any(|chunk| chunk.added == "A  one.\n"));
        // A sentence that is there twice makes the move ambiguous: ordered edits instead.
        let (kind, _) = compared("A. B. A.", "B. A. A. C.");
        assert_eq!(kind, PageKind::Changed);
    }

    /// One changed word is one changed sentence, with only that word marked.
    #[test]
    fn a_changed_word_marks_only_itself() {
        let (kind, rows) = compared(
            "The fox is quick. It sleeps.",
            "The fox is slow. It sleeps.",
        );
        assert_eq!(kind, PageKind::Changed);
        let chunks = edits(&rows);
        assert_eq!(chunks.len(), 1);
        let chunk = &chunks[0];
        assert_eq!(
            (chunk.removed.as_str(), chunk.added.as_str()),
            ("The fox is quick.\n", "The fox is slow.\n")
        );
        let marked: Vec<&str> = chunk
            .added_highlights()
            .into_iter()
            .map(|range| &chunk.added[range])
            .collect();
        assert_eq!(marked, ["slow"]);
    }

    /// A page with a glyph that maps to no text anchors nothing, though its text is on one page
    /// of each version, and never reads as unchanged, though its text reads alike or differs
    /// only in its line breaks; where its text differs, even only in its order, it changed.
    #[test]
    fn incomplete_pages_never_anchor_or_compare_equal() {
        use PageKind::{Changed, Incomplete, Same, Unmatched};
        let unmapped = |pages: &[&str], page: usize| {
            let mut read = texts(pages);
            read[page].complete = false;
            read
        };
        let paired = |base: &[PageRead], head: &[PageRead]| {
            Pages::of(Some(base), Some(head))
                .pairs
                .into_iter()
                .map(|pair| {
                    (
                        pair.base.map(|page| page + 1),
                        pair.head.map(|page| page + 1),
                        pair.kind,
                    )
                })
                .collect::<Vec<_>>()
        };
        // Complete, the second page anchors and the inserted one is added; incomplete, nothing
        // pairs the pages around the insertion.
        let base = ["Cover", "B\u{fffd}D"];
        let head = ["Cover", "Inserted", "B\u{fffd}D"];
        assert_eq!(
            paired(&unmapped(&base, 1), &unmapped(&head, 2)),
            [
                (Some(1), Some(1), Same),
                (Some(2), None, Unmatched),
                (None, Some(2), Unmatched),
                (None, Some(3), Unmatched),
            ]
        );
        // The same text on both sides, or with other line breaks.
        let broken = ["A", "\u{fffd}"].join("\n");
        for (old, new) in [
            ("B\u{fffd}D", "B\u{fffd}D"),
            ("A \u{fffd}", broken.as_str()),
        ] {
            let pairs = paired(&unmapped(&[old], 0), &texts(&[new]));
            assert_eq!(pairs, [(Some(1), Some(1), Incomplete)], "{old:?} → {new:?}");
        }
        let swapped = Pages::of(
            Some(&unmapped(&[&["One \u{fffd}.", "Two."].join("\n")], 0)),
            Some(&texts(&[&["Two.", "One \u{fffd}."].join("\n")])),
        );
        assert_eq!(swapped.pairs[0].kind, Changed);
        assert_ne!(edits(&swapped.pairs[0].rows), []);
        let pages = Pages::of(
            Some(&unmapped(&["B\u{fffd}D"], 0)),
            Some(&texts(&["B\u{fffd}D"])),
        );
        assert_eq!(pages.first_changed(), 0);
        assert_eq!(
            pages.describe(0).as_deref(),
            Some("Base 1/1 → Head 1/1 · extracted text incomplete")
        );
        let pages = Pages::of(Some(&unmapped(&["B\u{fffd}D"], 0)), Some(&texts(&["BED"])));
        assert_eq!(pages.pairs[0].kind, Changed);
        assert_eq!(edits(&pages.pairs[0].rows)[0].added, "BED\n");
    }

    /// A page whose text changed where it maps and is incomplete elsewhere says both, so the
    /// edit shown never hides that the text may differ where it does not map.
    #[test]
    fn a_changed_incomplete_page_says_both() {
        let unmapped = |text: &str| {
            let mut read = texts(&[text]);
            read[0].complete = false;
            read
        };
        let pages = Pages::of(
            Some(&unmapped("Alpha \u{fffd} beta.")),
            Some(&unmapped("Alpha \u{fffd} gamma.")),
        );
        assert_eq!(pages.pairs[0].kind, PageKind::Changed);
        assert_eq!(
            pages.describe(0).as_deref(),
            Some("Base 1/1 → Head 1/1 · text changed · extracted text incomplete")
        );
        // A complete pair says only how its text compares.
        let pages = Pages::of(
            Some(&texts(&["Alpha beta."])),
            Some(&texts(&["Alpha gamma."])),
        );
        assert_eq!(
            pages.describe(0).as_deref(),
            Some("Base 1/1 → Head 1/1 · text changed")
        );
    }

    /// An encrypted PDF never reads or renders, even one whose user password is empty, which
    /// either engine could open without asking.
    #[cfg(any(feature = "pdf", feature = "pdf-rust"))]
    #[test]
    fn an_encrypted_pdf_that_opens_without_a_password_is_refused() {
        let pdf = testing::OPENS_WITHOUT_PASSWORD;
        assert_eq!(extract(pdf, &|| true), Some(Err(Fallback::Encrypted)));
        assert!(matches!(
            render(pdf, 0, &|| true),
            Some(Err(Version::Unreadable(_)))
        ));
    }

    /// An added or deleted PDF is all added or removed pages, each its whole text.
    #[test]
    fn a_new_pdf_is_all_added_pages() {
        let pages = Pages::of(None, Some(&texts(&["one", "two"])));
        assert_eq!(pages.base, 0);
        assert!(pages.pairs.iter().all(|pair| pair.kind == PageKind::Added));
        assert_eq!(edits(&pages.pairs[1].rows)[0].added, "two\n");
        assert_eq!(pages.describe(1).as_deref(), Some("Head 2/2 · added page"));
    }

    /// The engine reads each page's text, every glyph mapped, with its lines ending in
    /// newlines, refuses an encrypted PDF and one with too many pages, and renders a page within
    /// the display edge.
    #[cfg(any(feature = "pdf", feature = "pdf-rust"))]
    #[test]
    fn the_engine_reads_renders_and_refuses() {
        let pdf = testing::pdf(&[&["Hello", "world"].join("\n"), "second page"]);
        let wanted = || true;
        let read = extract(&pdf, &wanted).unwrap().unwrap();
        let texts: Vec<String> = read
            .iter()
            .map(|page| page.text.replace("\r\n", "\n"))
            .collect();
        assert_eq!(
            texts,
            [["Hello", "world"].join("\n"), "second page".to_owned()]
        );
        assert!(read.iter().all(|page| page.complete));
        // Each page's size in points, which its render's size follows.
        let page = Extent {
            width: 200.0,
            height: 280.0,
        };
        let sizes: Vec<Extent> = read.iter().map(|page| page.size).collect();
        assert_eq!(sizes, [page, page]);
        // A page its rotation turns reads turned, which is how it renders.
        let turned = testing::turned(&["Turned"]);
        let read = extract(&turned, &wanted).unwrap().unwrap();
        assert_eq!(
            read.iter().map(|page| page.size).collect::<Vec<_>>(),
            [Extent {
                width: 280.0,
                height: 200.0
            }]
        );
        let rendered = render(&turned, 0, &wanted).unwrap().ok().unwrap();
        let version = crate::images::Comparison::between(Ok(rendered), Err(Version::Absent));
        let crate::images::Version::Image(picture) = version.base else {
            panic!("the turned page did not render");
        };
        assert_eq!(picture.raster.dimensions(), (560, 400));
        assert_eq!(
            extract(&testing::encrypted(&["secret"]), &wanted),
            Some(Err(Fallback::Encrypted))
        );
        let many = vec![""; usize::try_from(MAX_PAGES).unwrap() + 1];
        assert_eq!(
            extract(&testing::pdf(&many), &wanted),
            Some(Err(Fallback::TooManyPages(MAX_PAGES + 1)))
        );
        assert_eq!(
            extract(b"%PDF-1.4 broken", &wanted),
            Some(Err(Fallback::Unreadable))
        );
        // A read no longer wanted stops before its first page.
        assert_eq!(extract(&pdf, &|| false), None);
        let rendered = render(&pdf, 1, &wanted).unwrap().ok().unwrap();
        let version = crate::images::Comparison::between(Ok(rendered), Err(Version::Absent));
        let crate::images::Version::Image(picture) = version.base else {
            panic!("the page did not render");
        };
        assert_eq!(picture.size.format, "PDF page 2");
        assert_eq!((picture.size.width, picture.size.height), (200, 280));
        assert_eq!(picture.raster.dimensions(), (400, 560));
    }

    /// Text filled and stroked at once reads once, text only stroked or drawn invisibly, as a
    /// scan's recognized text is, reads too, and a run stroked right after another of as many
    /// glyphs was filled is text of its own.
    #[cfg(any(feature = "pdf", feature = "pdf-rust"))]
    #[test]
    fn filled_and_stroked_text_reads_once() {
        let pdf = testing::drawn(&[
            "BT /F1 12 Tf 20 260 Td 2 Tr (Both) Tj ET",
            "BT /F1 12 Tf 20 260 Td 1 Tr (Outline) Tj ET",
            "BT /F1 12 Tf 20 260 Td 3 Tr (Hidden) Tj ET",
            "BT /F1 12 Tf 20 260 Td (ab) Tj 1 Tr (cd) Tj ET",
        ]);
        let texts: Vec<String> = extract(&pdf, &|| true)
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|page| page.text)
            .collect();
        assert_eq!(texts, ["Both", "Outline", "Hidden", "abcd"]);
    }

    /// With both engines built, pdfium reads: it maps a glyph hayro would read as U+FFFD, and
    /// marks no page incomplete.
    #[cfg(all(feature = "pdf", feature = "pdf-rust"))]
    #[test]
    fn pdfium_wins_when_both_engines_are_built() {
        let pdf = testing::drawn(&["BT /F2 12 Tf 20 260 Td (BAD) Tj ET"]);
        let read = extract(&pdf, &|| true).unwrap().unwrap();
        assert!(read[0].complete, "{read:?}");
    }

    /// A page far narrower than it is tall renders a pixel wide, labeled with its size in
    /// points.
    #[cfg(any(feature = "pdf", feature = "pdf-rust"))]
    #[test]
    fn a_thin_page_renders_a_pixel_wide() {
        let thin = render(&testing::boxed(&["Thin"], "0 0 1 5000"), 0, &|| true).unwrap();
        let version = crate::images::Comparison::between(thin, Err(Version::Absent));
        let crate::images::Version::Image(picture) = version.base else {
            panic!("the thin page did not render");
        };
        assert_eq!(picture.raster.dimensions(), (1, 2048));
        assert_eq!((picture.size.width, picture.size.height), (1, 5000));
    }

    /// Pages of other sizes in one aspect, both rendered at the display edge, compare no
    /// pixels: their sizes differ.
    #[cfg(any(feature = "pdf", feature = "pdf-rust"))]
    #[test]
    fn pages_of_other_sizes_compare_no_pixels() {
        let compared = |base: (f32, f32), head: (f32, f32)| {
            let render = |(width, height)| {
                render(&testing::sized(&["Same"], width, height), 0, &|| true).unwrap()
            };
            crate::images::Comparison::between(render(base), render(head)).changes
        };
        assert_eq!(
            compared((2000.0, 2800.0), (4000.0, 5600.0)),
            crate::images::Changes::Sizes
        );
        // A tenth of a point apart: one raster size and one label, other pages all the same.
        assert_eq!(
            compared((600.1, 800.0), (600.2, 800.0)),
            crate::images::Changes::Sizes
        );
    }
}
