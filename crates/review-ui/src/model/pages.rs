//! The selected file's pages when it is a PDF: reading both versions' page text in the
//! background, the page pair the navigator selects, and what the PDF's unit shows.
//!
//! A file whose content changed as one opaque unit is read once it shows, whether or not the
//! front end shows images, since the text diff needs none; only a PDF's pages are kept. The
//! same read decodes an image for the image comparison where the front end shows images, so
//! no blob is read twice.
//! A build without a PDF engine reads only that a file is a PDF, which its row then says it
//! cannot preview.
//!
//! Where the front end shows images and has no page viewer, a PDF's selected page pair renders
//! above its text until the reviewer hides it, for the rest of the session; nothing renders
//! while it is hidden.
//! review-gui shows the text alone and reads the pages as a document in the page viewer instead
//! (see the `viewer` module).
//! A PDF whose pages were read keeps both versions' bytes, which every page pair renders from.
//!
//! One job reads at a time, and the last read's first changed page pair shows first.
//! Terminal failures survive navigation in a bounded cache of blob pairs.
//! Other failures show for the current visit, and a revisit reads the pair again.
//! Review state is untouched: the PDF is one opaque unit, approved as a whole, and its page
//! rows are for reading.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Arc;

use review_core::Review;
use review_core::analysis::{FileUnit, UnitKind};

use super::Model;
use super::compare::{CompareResult, Compared, Running};
use super::compare::{Page, Pair, compare_versions, read};
use super::effects::{Because, Outcome, Subject};
use super::pool::Lane;
use super::viewer::{Kept, Viewer};
use crate::cancel::Cancellation;
use crate::images::{Comparison, Encoded, Version};
use crate::pdf::{Fallback, Pages, READS_PDFS, extract, is_pdf};
use crate::rows::{PdfRows, PdfShows};

/// The number of terminal failures kept across visits.
const MAX_PDF_FAILURES: usize = 64;

/// What reading a changed file's versions found.
#[derive(Debug, Clone)]
pub enum Read {
    /// Neither version is a PDF.
    NotPdf,
    /// The pages of both versions, and the bytes they render from.
    Pages {
        /// The pages.
        pages: Arc<Pages>,
        /// Both versions' bytes.
        versions: Arc<Versions>,
    },
}

/// Why a blob pair's PDF preview cannot show.
#[derive(Debug)]
pub enum Failure {
    /// A PDF that shows as a binary file for this visit.
    Binary(String),
    /// A PDF that hit a limit or failed inside the sandbox.
    Terminal(String),
    /// A PDF no engine reads, with what its row says instead.
    Unavailable(String),
    /// A version too large to read and none read as a PDF, and why: a PDF that says so when
    /// its path names one, and otherwise no PDF.
    TooLarge(String),
    /// An unreadable version whose format is known only if the path names a PDF.
    Unidentified(String),
}

/// Both versions of a PDF as its read found them, within the read's bounds; `None` for a
/// version the file does not have.
pub struct Versions {
    pub(super) base: Option<Vec<u8>>,
    pub(super) head: Option<Vec<u8>>,
}

impl std::fmt::Debug for Versions {
    /// The sizes alone, never the bytes.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let size = |bytes: &Option<Vec<u8>>| bytes.as_ref().map(Vec::len);
        formatter
            .debug_struct("Versions")
            .field("base", &size(&self.base))
            .field("head", &size(&self.head))
            .finish()
    }
}

/// A pair, with what reading its versions found.
#[derive(Debug)]
pub struct ReadPdf {
    /// The pair read.
    pair: Pair,
    /// What reading it found.
    pub(super) read: Result<Read, Failure>,
    /// What decoding its versions as images found, when the front end showed images, neither
    /// was a PDF and the pair was not compared already.
    pub(super) comparison: Option<Comparison>,
}

/// The selected PDF's pages, and the job that reads them.
#[derive(Debug, Default)]
pub(super) struct Pdfs {
    /// The pair the selected file shows, when its content is opaque.
    pub(super) wanted: Option<Pair>,
    /// The last successful read or the current visit's error.
    read: Option<(Pair, Result<Read, Failure>)>,
    /// Terminal failures by blob pair, oldest first.
    failed: VecDeque<(Pair, Failure)>,
    /// The job that reads a pair now.
    reading: Option<Running>,
    /// The page pair the navigator selects, by index into the pages read last.
    pub(super) page: usize,
    /// The page viewer, while it is open.
    pub(super) viewer: Option<Viewer>,
    /// The page pairs the viewer rendered.
    pub(super) kept: Kept,
}

impl Pdfs {
    fn failure(&self, pair: &Pair) -> Option<&Failure> {
        self.failed
            .iter()
            .find_map(|(known, failure)| (known == pair).then_some(failure))
    }

    fn remember_failure(&mut self, pair: Pair, failure: Failure) {
        self.failed.retain(|(known, _)| known != &pair);
        if self.failed.len() == MAX_PDF_FAILURES {
            self.failed.pop_front();
        }
        self.failed.push_back((pair, failure));
    }

    /// Whether a job reads a pair now.
    pub(super) fn busy(&self) -> bool {
        self.reading.is_some()
    }

    /// Notes that the job reading a pair ended, whether or not what it found lands.
    pub(super) fn ended(&mut self) {
        self.reading = None;
    }

    /// The pages read for the pair the selected file shows.
    pub(super) fn pages(&self) -> Option<&Pages> {
        match &self.read {
            Some((pair, Ok(Read::Pages { pages, .. }))) if Some(pair) == self.wanted.as_ref() => {
                Some(pages)
            }
            _ => None,
        }
    }

    /// The bytes the page pairs of `pair`'s blobs render from, while they are the blobs read.
    pub(super) fn versions(&self, pair: &Pair) -> Option<Arc<Versions>> {
        match &self.read {
            Some((read, Ok(Read::Pages { versions, .. })))
                if read.base == pair.base && read.head == pair.head =>
            {
                Some(Arc::clone(versions))
            }
            _ => None,
        }
    }
}

impl Model {
    /// What reading `pair` found, once it was read.
    pub(super) fn read_pdf(&self, pair: &Pair) -> Option<Result<&Read, &Failure>> {
        let result = if let Some(failure) = self.pdfs.failure(pair) {
            Err(failure)
        } else {
            let (_, read) = self.pdfs.read.as_ref().filter(|(read, _)| read == pair)?;
            read.as_ref()
        };
        match result {
            Err(Failure::TooLarge(_) | Failure::Unidentified(_)) if !self.names_pdf() => {
                Some(Ok(&Read::NotPdf))
            }
            _ => Some(result),
        }
    }

    pub(super) fn pdf_failed(&mut self, mut pair: Pair, failure: Failure) {
        pair.page = None;
        let shown = self.pdfs.wanted.as_ref() == Some(&pair);
        match failure {
            Failure::Terminal(_) | Failure::TooLarge(_) => {
                if self
                    .pdfs
                    .read
                    .as_ref()
                    .is_some_and(|(read, _)| read == &pair)
                {
                    self.pdfs.read = None;
                }
                self.pdfs.remember_failure(pair, failure);
            }
            _ if shown && self.pdfs.failure(&pair).is_none() => {
                self.pdfs.read = Some((pair, Err(failure)));
            }
            _ => {}
        }
        if shown {
            self.close_viewer();
            self.pdfs.page = 0;
        }
    }

    /// Whether the selected file's name says it is a PDF.
    pub(super) fn names_pdf(&self) -> bool {
        self.selected
            .as_deref()
            .is_some_and(|path| path.to_ascii_lowercase().ends_with(".pdf"))
    }

    /// Follows the pair the selected file shows, when its content is opaque, and starts
    /// reading it unless it is read or another pair is being read.
    pub(super) fn follow_pdf(&mut self, wanted: Option<&Pair>) {
        self.pdfs.wanted = wanted.cloned();
        if let Some((pair, Err(_))) = &self.pdfs.read
            && Some(pair) != wanted
        {
            self.pdfs.read = None;
        }
        // The viewer belongs to the diff it opened over, and its renders to the PDF's blobs.
        let selected = self.selected.as_deref();
        if self
            .pdfs
            .viewer
            .as_ref()
            .is_some_and(|viewer| !viewer.shows(wanted, selected))
        {
            self.close_viewer();
        }
        self.pdfs.kept.retain(wanted);
        if let Some(running) = &self.pdfs.reading {
            running.follow(|pair| wanted == Some(pair));
        }
        let Some(pair) = wanted.cloned() else {
            return;
        };
        if self.read_pdf(&pair).is_some() || self.pdfs.reading.is_some() {
            return;
        }
        let (running, still) = Running::start(&pair);
        self.pdfs.reading = Some(running);
        // An image compared before, as when the reviewer comes back to it, is not decoded again.
        let decode = self.shows_images() && !self.images.holds(&pair);
        // Keyed by blobs, whose content never changes, so it lands whatever shows meanwhile.
        self.spawn_with(
            Lane::Selected,
            Subject::Always(Because::Content),
            move |parts| {
                let read = read_pages(&parts.review, &pair, decode, &still);
                Outcome::PdfRead(read.map(|(read, comparison)| {
                    Box::new(ReadPdf {
                        pair,
                        read,
                        comparison,
                    })
                }))
            },
        );
    }

    /// Takes in what a job's reading found, if it ran to its end: keeps it while its pair is the
    /// one shown, showing its first changed page pair, and starts the pair shown now.
    pub(super) fn pdf_read(&mut self, read: Option<ReadPdf>) {
        let Some(read) = read else {
            let wanted = self.pdfs.wanted.clone();
            self.follow_pdf(wanted.as_ref());
            return;
        };
        let ReadPdf {
            pair,
            read,
            comparison,
        } = read;
        match read {
            Err(why) => self.pdf_failed(pair.clone(), why),
            Ok(read)
                if self.pdfs.wanted.as_ref() == Some(&pair)
                    && self.pdfs.failure(&pair).is_none() =>
            {
                self.pdfs.page = match &read {
                    Read::Pages { pages, .. } => pages.first_changed(),
                    Read::NotPdf => 0,
                };
                self.pdfs.read = Some((pair.clone(), Ok(read)));
            }
            Ok(_) => {}
        }
        if let Some(comparison) = comparison {
            self.compared(Some(CompareResult::Image(Compared { pair, comparison })));
        }
        self.rebuild_in_place();
    }

    /// The page pair the navigator selects, to render and compare.
    pub(super) fn selected_page(&self) -> Option<Page> {
        let pair = self.pdfs.pages()?.pairs.get(self.pdfs.page)?;
        Some(Page {
            base: pair.base,
            head: pair.head,
        })
    }

    /// Whether approving now approves a whole PDF: the selected file is a PDF whose pages
    /// were read, and in the diff its selected hunk is the PDF's unit, not a rename's.
    #[must_use]
    pub fn approves_pdf(&self) -> bool {
        if self.folder.is_some() || self.pdfs.pages().is_none() {
            return false;
        }
        if self.mode == super::Mode::Tree {
            return true;
        }
        let view = self
            .snapshot
            .as_ref()
            .and_then(crate::state::Snapshot::view);
        let unit = self.rows.hunks.get(self.hunk).map(|hunk| hunk.unit);
        view.zip(unit).is_some_and(|(view, unit)| {
            matches!(
                view.unit(unit).map(|record| &record.kind),
                Ok(UnitKind::File(
                    FileUnit::Binary | FileUnit::NotUtf8 | FileUnit::Oversized
                ))
            )
        })
    }

    /// What the navigator says of the selected page pair, such as `Base 2/8 → Head 4/9 ·
    /// reordered`.
    #[must_use]
    pub fn page_navigator(&self) -> Option<String> {
        self.pdfs.pages()?.describe(self.pdfs.page)
    }

    /// Whether the selected file is a PDF whose pages were read.
    #[must_use]
    pub fn shows_pdf(&self) -> bool {
        self.folder.is_none() && self.pdfs.pages().is_some()
    }

    /// What the selected PDF's unit shows, for its rows.
    pub(super) fn pdf_rows(&self, path: &str) -> Option<PdfRows> {
        let wanted = self
            .pdfs
            .wanted
            .as_ref()
            .filter(|_| self.folder.is_none())?;
        let shows = match self.read_pdf(wanted)? {
            Ok(Read::NotPdf) => return None,
            Err(
                Failure::Binary(why)
                | Failure::Terminal(why)
                | Failure::TooLarge(why)
                | Failure::Unidentified(why),
            ) => PdfShows::Binary(why.clone()),
            Err(Failure::Unavailable(why)) => PdfShows::Unavailable(why.clone()),
            Ok(Read::Pages { pages, .. }) => {
                let mut navigator = pages.describe(self.pdfs.page)?;
                if let Some(keys) = self.page_keys() {
                    write!(navigator, " · {keys}").ok();
                }
                PdfShows::Page {
                    navigator,
                    rows: pages.pairs.get(self.pdfs.page)?.rows.clone(),
                }
            }
        };
        Some(PdfRows {
            path: path.to_owned(),
            shows,
        })
    }

    /// The keys that step through the pages and show or hide them, such as `} next page ·
    /// { previous · P shows the pages`, the last only where the front end shows images; or,
    /// where the pages open in the viewer, the key that opens it.
    fn page_keys(&self) -> Option<String> {
        let key = |action: &str| {
            self.settings
                .keymap
                .iter()
                .find(|binding| {
                    binding.action == action && binding.area == crate::keymap::Area::Diff
                })
                .and_then(|binding| binding.keys.first())
                .map(|key| crate::keymap::display(key))
        };
        let mut keys = format!(
            "{} next page · {} previous",
            key("NextPage")?,
            key("PreviousPage")?
        );
        if self.settings.front_end.capabilities().page_viewer {
            if let Some(view) = key("ViewPages") {
                write!(keys, " · {view} views the pages").ok();
            }
        } else if let Some(toggle) = key("TogglePages").filter(|_| self.shows_images()) {
            let what = if self.pages_shown() { "hides" } else { "shows" };
            write!(keys, " · {toggle} {what} the pages").ok();
        }
        Some(keys)
    }

    /// `P`, `}` or `{`: what `action`, one of them, does to a changed PDF's pages, or, in the
    /// viewer, `}` or `{` to its page pairs.
    pub(super) fn page_key(&mut self, action: super::Action) {
        match action {
            super::Action::NextPage if self.viewing_pages() => self.step_viewer(true),
            super::Action::PreviousPage if self.viewing_pages() => self.step_viewer(false),
            super::Action::NextPage => self.step_page(true),
            super::Action::PreviousPage => self.step_page(false),
            _ => self.toggle_pages(),
        }
    }

    /// `P`: shows or hides a changed PDF's rendered page pair, for every PDF from now on, or
    /// says why there is none.
    fn toggle_pages(&mut self) {
        if !self.shows_pdf() {
            self.set_status("Only a changed PDF has pages to show.");
        } else if !self.shows_images() {
            self.set_status("This terminal shows no images, so a PDF shows its text alone.");
        } else {
            self.flip_pages();
            self.rebuild();
        }
    }

    /// `}` and `{`: shows the next or previous page pair of the selected PDF, from the top of
    /// its rows, since the rows of the page before say nothing of this one.
    fn step_page(&mut self, forward: bool) {
        let Some(count) = self.pdfs.pages().map(|pages| pages.pairs.len()) else {
            self.set_status("Only a changed PDF has pages to step through.");
            return;
        };
        let next = if forward {
            Some(self.pdfs.page + 1).filter(|&next| next < count)
        } else {
            self.pdfs.page.checked_sub(1)
        };
        let Some(next) = next else {
            self.set_status(if forward {
                "This is the last page."
            } else {
                "This is the first page."
            });
            return;
        };
        self.pdfs.page = next;
        self.drop_list_selection();
        self.pending_nav
            .set_landing(super::selected::ViewLanding::StepPage);
        self.request_layout();
    }
}

/// Reads a pair's PDF text or decodes its image versions when requested.
/// Reports terminal failures even after the reviewer has moved on.
#[tracing::instrument(skip_all)]
fn read_pages(
    review: &Review,
    pair: &Pair,
    decode: bool,
    wanted: &Cancellation,
) -> Option<(Result<Read, Failure>, Option<Comparison>)> {
    if !wanted.wanted() {
        return None;
    }
    let (base, head) = read(review, pair, crate::images::MAX_BYTES);
    let sides = [(&base, "base"), (&head, "head")];
    let known_pdf = sides.into_iter().find_map(|(version, _)| match version {
        Encoded::Bytes(bytes) if is_pdf(bytes) => Some(bytes),
        _ => None,
    });
    let large = sides.into_iter().find_map(|(version, side)| match version {
        Encoded::TooLarge(size) => Fallback::TooLarge(*size).reason(side),
        _ => None,
    });
    let Some(pdf) = known_pdf else {
        let failure = large.map(Failure::TooLarge).or_else(|| {
            sides.into_iter().find_map(|(version, side)| match version {
                Encoded::Unreadable => Fallback::Unreadable.reason(side).map(Failure::Unidentified),
                _ => None,
            })
        });
        let read = failure.map_or(Ok(Read::NotPdf), Err);
        let comparison = if decode && wanted.wanted() {
            compare_versions(base, head, &|| wanted.wanted())
        } else {
            None
        };
        return (read.is_err() || wanted.wanted()).then_some((read, comparison));
    };

    if !READS_PDFS {
        let why = extract(pdf, wanted)?.err()?.reason("PDF")?;
        return Some((Err(Failure::Unavailable(why)), None));
    }
    if let Some(why) = large {
        return Some((Err(Failure::Terminal(why)), None));
    }

    let texts = |version: &Encoded| match version {
        Encoded::Absent => Some(Ok(None)),
        Encoded::Bytes(bytes) => extract(bytes, wanted).map(|pages| pages.map(Some)),
        Encoded::TooLarge(_) | Encoded::Unreadable => Some(Err(Fallback::Unreadable)),
    };
    let failed = |fallback: Fallback, side| {
        let failure = match fallback {
            Fallback::Unavailable(why) => Failure::Unavailable(why),
            Fallback::TooManyPages(_) | Fallback::TooMuchText | Fallback::Sandbox(_) => {
                Failure::Terminal(fallback.reason(side)?)
            }
            fallback => Failure::Binary(fallback.reason(side)?),
        };
        Some((Err(failure), None))
    };
    let base_pages = match texts(&base)? {
        Ok(pages) => pages,
        Err(fallback) => return failed(fallback, "base"),
    };
    let head_pages = match texts(&head)? {
        Ok(pages) => pages,
        Err(fallback) => return failed(fallback, "head"),
    };
    wanted.wanted().then(|| {
        let bytes = |version| match version {
            Encoded::Bytes(bytes) => Some(bytes),
            _ => None,
        };
        let pages = Arc::new(Pages::of(base_pages.as_deref(), head_pages.as_deref()));
        let versions = Arc::new(Versions {
            base: bytes(base),
            head: bytes(head),
        });
        (Ok(Read::Pages { pages, versions }), None)
    })
}

/// Renders the page pair in the background. A sandbox failure ends the file's preview.
pub(super) fn render_pair(
    versions: &Versions,
    page: Page,
    wanted: &Cancellation,
) -> Option<Result<Comparison, Failure>> {
    let side = |bytes: Option<&Vec<u8>>, page: Option<u32>, side| {
        if !wanted.wanted() {
            return None;
        }
        let (Some(bytes), Some(page)) = (bytes, page) else {
            return Some(Ok(Err(Version::Absent)));
        };
        Some(match crate::pdf::render(bytes, page, wanted)? {
            Ok(decoded) => Ok(Ok(decoded)),
            Err(failure @ Fallback::Sandbox(_)) => Err(Failure::Terminal(failure.reason(side)?)),
            Err(Fallback::Unavailable(why)) => Err(Failure::Unavailable(why)),
            Err(_) => Ok(Err(Version::Unreadable(Some(format!(
                "PDF page {}",
                page + 1
            ))))),
        })
    };
    let base = match side(versions.base.as_ref(), page.base, "base")? {
        Ok(base) => base,
        Err(why) => return Some(Err(why)),
    };
    match side(versions.head.as_ref(), page.head, "head")? {
        Err(why) => Some(Err(why)),
        Ok(head) => wanted.wanted().then(|| Ok(Comparison::between(base, head))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use review_core::ObjectId;

    /// A repeat refreshes the failure's place in the queue, and adding a new pair evicts
    /// the oldest failure once the queue is full.
    #[test]
    fn terminal_failures_evict_the_oldest_pair() {
        let pair = |number| Pair {
            base: None,
            head: Some(ObjectId::parse(&format!("{number:040x}")).unwrap()),
            page: None,
        };
        let mut pdfs = Pdfs::default();
        let mut remember = |number| {
            pdfs.remember_failure(
                pair(number),
                Failure::Terminal("exceeded the PDF memory limit".to_owned()),
            );
        };
        for number in 0..MAX_PDF_FAILURES {
            remember(number);
        }
        remember(0);
        remember(MAX_PDF_FAILURES);
        assert_eq!(pdfs.failed.len(), MAX_PDF_FAILURES);
        assert!(pdfs.failure(&pair(1)).is_none());
        assert!(pdfs.failure(&pair(0)).is_some());
        assert!(pdfs.failure(&pair(MAX_PDF_FAILURES)).is_some());
    }
}
