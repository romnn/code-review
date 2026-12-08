//! The comparison of the selected file's versions when they are images: which pair of blobs
//! the selected file shows, comparing it in the background, and whether the changed pixels
//! show over the head.
//!
//! A file is compared when its content changed as one opaque unit (binary, not UTF-8 or too
//! large to diff) between regular files; it shows a comparison once either version turns out
//! to be an image, and otherwise stays the binary file it was.
//! Review state is untouched: the opaque unit is approved as any unit is, and any change of
//! either blob reopens it, whatever the pixels.
//!
//! Nothing is read or decoded while the front end shows no images, as a terminal without an
//! image protocol does, where the file stays the binary file it was.
//!
//! From the moment a file that may be an image is selected, its comparison is pending, so the
//! front ends lay out its place at once and the rows below never move when it lands; it says
//! it is decoding only once that lasts, as every loading state does (see the `loading` module).
//!
//! One job compares at a time, and one comparison is kept, for the pair compared last, failures
//! included; the page viewer's renders take the same one job at a time (see the `viewer`
//! module).
//! A comparison lands only while its pair is still the one the selected file shows, so a late
//! one never shows under another file, and the pair shown now starts once the job before it
//! ends.
//! A job whose pair the selected file no longer shows stops before it reads, and before it
//! decodes or renders what it read, and lands nothing, so it holds back the pair shown now as
//! little as it can.

use review_core::analysis::{FileUnit, UnitKind};
use review_core::git::Blob;
use review_core::{ObjectId, Review};

use super::Model;
use super::effects::{Because, Outcome, Subject};
use super::pages::{Failure, Read, render_pair};
use super::pool::Lane;
use crate::cancel::Cancellation;
use crate::images::{Changes, Comparison, Encoded, MAX_BYTES};

/// The blobs of a changed file's base and head, in that order; either is absent for an
/// addition or a deletion.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Pair {
    /// The base's blob.
    pub base: Option<ObjectId>,
    /// The head's blob.
    pub head: Option<ObjectId>,
    /// For a PDF, the page of each version rendered and compared; none for an image.
    pub page: Option<Page>,
}

impl Pair {
    /// The file's blob IDs, without the render's page indices.
    pub(super) fn blobs(&self) -> (Option<&ObjectId>, Option<&ObjectId>) {
        (self.base.as_ref(), self.head.as_ref())
    }
}

/// The page of each version of a PDF that its comparison renders, zero-based; either is
/// absent for a page only one version has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Page {
    /// The base's page.
    pub base: Option<u32>,
    /// The head's page.
    pub head: Option<u32>,
}

/// A pair, with what comparing its versions found.
#[derive(Debug)]
pub struct Compared {
    /// The pair compared.
    pub pair: Pair,
    /// What comparing it found.
    pub comparison: Comparison,
}

/// The outcome of comparing an image or rendering a PDF page pair.
#[derive(Debug)]
pub enum CompareResult {
    /// The two versions were compared.
    Image(Compared),
    /// A terminal PDF render failure, with the pair the job rendered.
    Failed {
        /// The page pair whose render failed.
        pair: Pair,
        /// What the PDF's row shows.
        failure: Failure,
    },
}

/// The selected file's comparison, and the job that makes it.
#[derive(Debug)]
pub(super) struct Images {
    /// Whether the front end shows images.
    shown: bool,
    /// The pair the selected file shows, when it is compared.
    wanted: Option<Pair>,
    /// The pair compared last.
    compared: Option<Compared>,
    /// The job that compares a pair now.
    comparing: Option<Running>,
    /// Whether the changed pixels show over the head.
    changes: bool,
    /// Whether a PDF's selected page pair renders and shows, as the reviewer chose for the
    /// session; it does until they hide it.
    pages: bool,
}

impl Images {
    /// No comparison yet, for a front end that shows images when `shown`.
    pub(super) fn new(shown: bool) -> Self {
        Self {
            shown,
            wanted: None,
            compared: None,
            comparing: None,
            changes: false,
            pages: true,
        }
    }

    /// Whether a job compares a pair now.
    pub(super) fn busy(&self) -> bool {
        self.comparing.is_some()
    }

    /// Whether the comparison kept is `pair`'s.
    pub(super) fn holds(&self, pair: &Pair) -> bool {
        self.compared
            .as_ref()
            .is_some_and(|compared| compared.pair == *pair)
    }

    /// Notes that the job comparing a pair ended, whether or not what it found lands.
    pub(super) fn ended(&mut self) {
        self.comparing = None;
    }
}

/// A job that reads or compares a pair of the selected file, with its cancellation handle.
///
/// The pair is whatever names what the job reads: its blobs, or for a data view its blobs and
/// the format they are compared in.
#[derive(Debug)]
pub(super) struct Running<P = Pair> {
    pair: P,
    cancel: Cancellation,
}

impl<P: Clone> Running<P> {
    /// A job for `pair`, with what it asks at its boundaries: whether it is still wanted.
    pub(super) fn start(pair: &P) -> (Self, Cancellation) {
        let cancel = Cancellation::default();
        let running = Self {
            pair: pair.clone(),
            cancel: cancel.clone(),
        };
        (running, cancel)
    }

    /// Tells the job it is superseded unless `wanted` says its pair still shows; once told, it
    /// stays superseded, even if its pair shows again before it ends.
    pub(super) fn follow(&self, wanted: impl FnOnce(&P) -> bool) {
        if !wanted(&self.pair) {
            self.cancel.cancel();
        }
    }
}

impl Model {
    /// The selected file's comparison, once one of its versions turned out to be an image.
    #[must_use]
    pub fn comparison(&self) -> Option<&Compared> {
        let compared = self.images.compared.as_ref()?;
        let shown = self.images.shown && self.images.wanted.as_ref() == Some(&compared.pair);
        (shown && compared.comparison.has_image()).then_some(compared)
    }

    /// The pair the selected file shows, while the front end shows images.
    pub(crate) fn wanted_pair(&self) -> Option<&Pair> {
        self.images.wanted.as_ref().filter(|_| self.images.shown)
    }

    /// The pair the selected file waits for: a file that may be an image, while its versions
    /// are read and decoded.
    #[must_use]
    pub fn awaited_pair(&self) -> Option<&Pair> {
        let compared = self.images.compared.as_ref().map(|compared| &compared.pair);
        self.wanted_pair()
            .filter(|wanted| compared != Some(*wanted))
    }

    /// Whether the front end shows images, so a changed image is compared.
    #[must_use]
    pub fn shows_images(&self) -> bool {
        self.images.shown
    }

    /// Says whether the front end shows images now, as a terminal says once it is known to:
    /// while it does not, no image is read, decoded or shown.
    pub fn show_images(&mut self, shown: bool) {
        if self.images.shown != shown {
            self.images.shown = shown;
            self.compare_wanted();
        }
    }

    /// Whether a changed PDF's rendered page pair shows, as the reviewer chose.
    #[must_use]
    pub fn pages_shown(&self) -> bool {
        self.images.pages
    }

    /// Shows a changed PDF's rendered page pair from now on, or hides it.
    pub(super) fn flip_pages(&mut self) {
        self.images.pages = !self.images.pages;
    }

    /// Whether the changed pixels show over the head's image, where the versions have them.
    #[must_use]
    pub fn changed_pixels_shown(&self) -> bool {
        self.images.changes
    }

    /// Shows the changed pixels over the head from now on, or hides them.
    pub(super) fn flip_changed_pixels(&mut self) {
        self.images.changes = !self.images.changes;
    }

    /// Follows the selected file's pair in `view`, as its rows are laid out, and starts
    /// comparing it unless it is compared or another pair is being compared.
    pub(super) fn follow_comparison(&mut self, view: &review_core::Changes<'_>) {
        let opaque = match (&self.folder, &self.selected) {
            (None, Some(path)) => opaque_pair(view, path),
            _ => None,
        };
        self.follow_pdf(opaque.as_ref());
        // A PDF compares its selected page pair once its pages are read, until the reviewer
        // hides it, where its pages do not open in the page viewer; one that shows as a binary
        // file compares nothing.
        let viewer = self.settings.front_end.capabilities().page_viewer;
        let shows_pages = self.images.pages && !viewer;
        let wanted = opaque.and_then(|pair| match self.read_pdf(&pair) {
            Some(Ok(Read::Pages { .. })) => shows_pages.then(|| Pair {
                page: self.selected_page(),
                ..pair
            }),
            Some(Err(_)) => None,
            Some(Ok(Read::NotPdf)) | None => Some(pair),
        });
        if wanted != self.images.wanted {
            self.images.wanted = wanted;
            self.follow_renders();
        }
        self.compare_wanted();
    }

    /// Tells the job that compares or renders a pair now that it is superseded, unless the
    /// comparison or the viewer still shows its pair.
    pub(super) fn follow_renders(&self) {
        if let Some(running) = &self.images.comparing {
            running.follow(|pair| {
                self.images.wanted.as_ref() == Some(pair) || self.page_pair_shown(pair)
            });
        }
    }

    /// Starts comparing the pair the selected file shows, unless it is compared already or a
    /// job compares another.
    fn compare_wanted(&mut self) {
        let Some(pair) = self.images.wanted.clone().filter(|_| self.images.shown) else {
            return;
        };
        let done = self
            .images
            .compared
            .as_ref()
            .is_some_and(|compared| compared.pair == pair);
        // Whether a file is a PDF is known only once its pages are read.
        let unread = pair.page.is_none() && self.read_pdf(&pair).is_none();
        if done || unread || self.images.comparing.is_some() {
            return;
        }
        self.start_comparing(pair);
    }

    /// Starts the one job that compares `pair` or renders its pages, a PDF's from the bytes its
    /// read kept.
    pub(super) fn start_comparing(&mut self, pair: Pair) {
        let (running, wanted) = Running::start(&pair);
        self.images.comparing = Some(running);
        let pages = pair.page.zip(self.pdfs.versions(&pair));
        // Keyed by blobs, whose content never changes, so it lands whatever shows meanwhile and
        // `compared` decides whether it still applies.
        self.spawn_with(
            Lane::Selected,
            Subject::Always(Because::Content),
            move |parts| {
                let result = if let Some((page, versions)) = pages {
                    render_pair(&versions, page, &wanted).map(|result| match result {
                        Ok(comparison) => CompareResult::Image(Compared { pair, comparison }),
                        Err(failure) => CompareResult::Failed { pair, failure },
                    })
                } else {
                    compare(&parts.review, pair, &|| wanted.wanted()).map(CompareResult::Image)
                };
                Outcome::Compared(result.map(Box::new))
            },
        );
    }

    /// Takes in what a job's comparison found, if it ran to its end: keeps it while its pair is
    /// the one shown, or in the viewer's renders while the viewer shows its pages, and starts
    /// the pair shown now.
    pub(super) fn compared(&mut self, compared: Option<CompareResult>) {
        match compared {
            Some(CompareResult::Image(compared)) => {
                if self.images.wanted.as_ref() == Some(&compared.pair) {
                    self.images.compared = Some(compared);
                } else {
                    self.page_pair_rendered(compared);
                }
            }
            Some(CompareResult::Failed { pair, failure }) => {
                self.pdf_failed(pair, failure);
                self.rebuild_in_place();
            }
            None => {}
        }
        self.compare_wanted();
        self.render_pages();
    }

    /// `o`: shows or hides the changed pixels over the head, or says why there are none.
    pub(super) fn toggle_changed_pixels(&mut self) {
        if self.viewing_pages() {
            self.toggle_viewer_pixels();
            return;
        }
        let changes = self
            .comparison()
            .map(|compared| &compared.comparison.changes);
        let refusal = match changes {
            Some(Changes::Pixels { changed: 1.., .. }) => {
                self.flip_changed_pixels();
                return;
            }
            Some(Changes::Pixels { .. }) => "The compared images show no pixel differences.",
            Some(Changes::Sizes) => "The versions differ in size, so no pixels are compared.",
            Some(Changes::None)
                if self
                    .images
                    .wanted
                    .as_ref()
                    .is_some_and(|pair| pair.page.is_some()) =>
            {
                "The page is in one version only, so no pixels are compared."
            }
            Some(Changes::None) => "Only one version is an image, so no pixels are compared.",
            None if !self.images.shown => {
                "This terminal shows no images, so a changed image shows as a binary file."
            }
            None => "Only a changed image has changed pixels to show.",
        };
        self.set_status(refusal);
    }
}

/// The pair `path` shows in `view` when its content changed as one opaque unit and each of
/// its versions is a regular file.
fn opaque_pair(view: &review_core::Changes<'_>, path: &str) -> Option<Pair> {
    let units = view.units_of_file(path);
    let file = view.file(*units.first()?).ok()?;
    let opaque = units.iter().any(|&unit| {
        matches!(
            view.unit(unit).map(|record| &record.kind),
            Ok(UnitKind::File(
                FileUnit::Binary | FileUnit::NotUtf8 | FileUnit::Oversized
            ))
        )
    });
    let regular = [&file.old, &file.new]
        .into_iter()
        .flatten()
        .all(super::is_regular);
    (opaque && regular).then(|| Pair {
        base: file.old.as_ref().map(|side| side.oid.clone()),
        head: file.new.as_ref().map(|side| side.oid.clone()),
        page: None,
    })
}

/// Reads and compares `pair`'s versions, or renders and compares a PDF's pages; runs in the
/// background, and ends with nothing before it reads, decodes or renders once it is no longer
/// `wanted`.
#[tracing::instrument(skip_all)]
fn compare(review: &Review, pair: Pair, wanted: &dyn Fn() -> bool) -> Option<Compared> {
    if !wanted() {
        return None;
    }
    let (base, head) = read(review, &pair, MAX_BYTES);
    if !wanted() {
        return None;
    }
    let comparison = compare_versions(base, head, wanted)?;
    Some(Compared { pair, comparison })
}

/// Decodes versions read as `base` and `head` and compares them; once they are no longer
/// `wanted` after the base, it ends with nothing before the head.
pub(super) fn compare_versions(
    base: Encoded,
    head: Encoded,
    wanted: &dyn Fn() -> bool,
) -> Option<Comparison> {
    let base = crate::images::decode(base);
    if !wanted() {
        return None;
    }
    Some(Comparison::between(base, crate::images::decode(head)))
}

/// Reads `pair`'s versions, each of at most `ceiling` bytes; runs in the background.
///
/// Each blob's size is looked up before it is read, since a reader streams a blob past its
/// ceiling through its pipe to skip it.
pub(super) fn read(review: &Review, pair: &Pair, ceiling: u64) -> (Encoded, Encoded) {
    let repo = review.snapshots();
    let mut reader = repo.blob_reader().ok();
    let mut read = |oid: Option<&ObjectId>| {
        let Some(oid) = oid else {
            return Encoded::Absent;
        };
        match repo.blob_size(oid) {
            Ok(size) if size > ceiling => Encoded::TooLarge(size),
            Ok(_) => match reader.as_mut().map(|reader| reader.read(oid)) {
                Some(Ok(Blob::Content(bytes))) => Encoded::Bytes(bytes),
                Some(Ok(Blob::Oversized { size })) => Encoded::TooLarge(size),
                Some(Err(_)) | None => Encoded::Unreadable,
            },
            Err(_) => Encoded::Unreadable,
        }
    };
    (read(pair.base.as_ref()), read(pair.head.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A comparison the reviewer moves past while it decodes the base stops before the head.
    #[test]
    fn a_comparison_superseded_between_its_versions_stops() {
        let mut png = Vec::new();
        image::RgbaImage::new(1, 1)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let compared = |wanted: bool| {
            let version = || Encoded::Bytes(png.clone());
            compare_versions(version(), version(), &|| wanted)
        };
        assert!(compared(true).is_some_and(|comparison| comparison.has_image()));
        assert_eq!(compared(false), None, "the comparison went on to the head");
    }
}
