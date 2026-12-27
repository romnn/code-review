//! The review's archive: a private repository holding every snapshot the review recorded, with
//! all it reaches, pinned by its refs, so the reviewed repository is only read.
//!
//! Every snapshot the log records is in the archive and pinned there, which every open checks
//! under the review's lock, importing from the reviewed repository any commit it lacks and
//! pinning any snapshot without its pin.
//! So a review an earlier version kept moves into its archive the first time it opens, from
//! the reviewed repository, where that version's refs still pin every snapshot, and a revision
//! such a version still running records later follows on the next open.
//! The first move counts only once the archive alone derives exactly the history the reviewed
//! repository does with the review's cache, which is what the reviewer saw; until then the
//! review opens as nothing, and the log and the reviewed repository stay as they were, so the
//! move is tried again on the next open.

use std::collections::HashSet;
use std::sync::Arc;

use serde::Deserialize;

use super::memo::Read;
use super::{Review, cached_analysis, record_alignment, recorded_alignment, revision_events};
use crate::analysis::build::analyze_with_cache;
use crate::analysis::{ANALYSIS_FORMAT, Alignment, Analysis, Proof};
use crate::correspond::{Link, Renames, correspond_before_archive};
use crate::error::Error;
use crate::git::{PrivateRepo, Repo};
use crate::history::{History, HistoryInput, HistoryOrder, Links};
use crate::ids::ObjectId;
use crate::store::events::Event;
use crate::store::log::{LockGuard, LogTail, Prefix};
use crate::store::{self, ReviewDir};

/// The file whose presence says the review moved into its archive.
pub(super) const CUTOVER: &str = "cutover";

impl Review {
    /// Opens the archive of the review in `dir` under its `lock`, creating it on first use,
    /// importing from `repo` every snapshot the log records whose commit it lacks, and pinning
    /// every one it does not pin; with it, what it read of the log, and how the review cuts its
    /// chunks as that read records, a new review's log recording [`Alignment::current`] first.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MissingObjects`] when `repo` lacks an object such a snapshot reaches,
    /// [`Error::ArchiveMismatch`] when the archive derives another history than `repo` on the
    /// first move, and an error when git or the log fails; the log and `repo` are left as they
    /// were.
    #[tracing::instrument(skip_all)]
    pub(super) fn open_archive(
        dir: &ReviewDir,
        repo: &Repo,
        lock: &LockGuard,
    ) -> Result<OpenedArchive, Error> {
        let archive = PrivateRepo::open(&dir.archive(), repo)?;
        let mut tail = LogTail::new(dir);
        let mut events = tail.read_locked(lock)?;
        if events.is_empty() {
            record_alignment(dir, lock)?;
            events = tail.read_locked(lock)?;
        }
        let alignment = recorded_alignment(&events);
        let revisions = revision_events(&dir.events(), &events, 0)?;
        let mut snapshots: Vec<ObjectId> = revisions
            .iter()
            .flat_map(|revision| [revision.base.clone(), revision.head.clone()])
            .collect();
        snapshots.sort();
        snapshots.dedup();
        let absent = archive.repo().missing(&snapshots)?;
        let cutover = dir.archive().join(CUTOVER);
        let moved = cutover.exists();
        // The archive reads alone from here on, with no way to the reviewed repository's
        // objects, so these checks see what a review will. A commit here whose tree or blobs
        // are not, as after a crash lost part of the archive, has them copied again.
        let checked = if moved { &absent } else { &snapshots };
        tracing::info_span!("import", snapshots = absent.len()).in_scope(|| {
            archive.import(repo, &absent)?;
            match archive.verify(checked) {
                Err(Error::MissingObjects(_)) => {
                    archive.restore(repo, checked)?;
                    archive.verify(checked)
                }
                verified => verified,
            }
        })?;
        // A pin can be lost while its objects stay, as when its publication was cut short.
        let pinned: HashSet<ObjectId> = archive
            .repo()
            .refs_under("refs/snap/")?
            .into_iter()
            .map(|pin| pin.target)
            .collect();
        let pins: Vec<(String, ObjectId)> = snapshots
            .iter()
            .filter(|oid| !pinned.contains(*oid))
            .map(|oid| (pin_ref(oid), oid.clone()))
            .collect();
        archive.update_refs(&pins)?;
        if !moved {
            if !revisions.is_empty() {
                let prefix = tail.prefix();
                let seen = tracing::info_span!("replay", from = "repository")
                    .in_scope(|| replay(repo, Some(dir), alignment, events.clone(), prefix))?;
                let derived = tracing::info_span!("replay", from = "archive")
                    .in_scope(|| replay(archive.repo(), None, alignment, events.clone(), prefix))?;
                if derived != seen {
                    return Err(Error::ArchiveMismatch {
                        path: dir.root().to_path_buf(),
                    });
                }
            }
            crate::store::write_atomic(&cutover, b"")?;
        }
        Ok(OpenedArchive {
            archive,
            alignment,
            read: Read { events, tail },
        })
    }
}

/// A review's archive as [`Review::open_archive`] opens it, with what it read of the log.
pub(super) struct OpenedArchive {
    pub archive: PrivateRepo,
    /// How the review cuts its chunks, as the log it read records.
    pub alignment: Alignment,
    /// The log it read, which the review's first history goes on from, so a log replaced since
    /// is found replaced rather than read under this one's alignment.
    pub read: Read,
}

/// The ref of the archive that pins snapshot `oid` for the review's recorded history.
pub(super) fn pin_ref(oid: &ObjectId) -> String {
    format!("refs/snap/{oid}")
}

/// Derives the history of `events`, read up to `prefix`, from `repo`'s objects, writing
/// nothing: with the cache in `cache`, as versions before the archive derived it, the
/// analyses and the links it holds read as they wrote them and renames found as git's
/// configuration has them, and without, as the archive derives links.
/// Both replays use the chronological order and carry rules the legacy version showed.
fn replay(
    repo: &Repo,
    cache: Option<&ReviewDir>,
    alignment: Alignment,
    events: Vec<Event>,
    prefix: Prefix,
) -> Result<History, Error> {
    History::empty(HistoryOrder::Recorded).extended(HistoryInput {
        events,
        prefix,
        provisional: false,
        analysis: &mut |revision| {
            let span = tracing::info_span!("analysis", cached = tracing::field::Empty);
            let _entered = span.enter();
            let cached = cache
                .and_then(|dir| cached_analysis(dir, &revision.base, &revision.head, alignment));
            span.record("cached", cached.is_some());
            match cached {
                Some(cached) => Ok(crate::RevisionAnalysis::Complete(Arc::new(cached))),
                None => Ok(crate::RevisionAnalysis::Complete(Arc::new(
                    analyze_with_cache(repo, &revision.base, &revision.head, alignment, None)?,
                ))),
            }
        },
        // The rules before archives link nothing reformatted.
        reformatted: &|_, units| Ok(vec![Proof::Unproven; units.len()]),
        links: &|_, older, newer| {
            let (Some(older), Some(newer)) = (older.sealed(), newer.sealed()) else {
                return Err(Error::InvalidTarget(
                    "archive replay requires sealed analyses".to_owned(),
                ));
            };
            let span = tracing::info_span!("links", cached = tracing::field::Empty);
            let _entered = span.enter();
            let cached = cache.and_then(|dir| legacy_links(dir, older, newer));
            span.record("cached", cached.is_some());
            let renames = match cache {
                Some(_) => Renames::Configured,
                None => Renames::Fixed,
            };
            let links = match cached {
                Some(cached) => cached,
                None => correspond_before_archive(repo, older, newer, renames)?.links,
            };
            Ok(Arc::new(Links::new(
                &links,
                older.units.len(),
                newer.units.len(),
            )))
        },
    })
}

/// The correspondence format of the versions before the archive.
const LEGACY_CORRESPONDENCE_FORMAT: u32 = 3;

/// A correspondence as the versions before the archive cached it, naming the format of the
/// analyses whose units it links.
#[derive(Deserialize)]
struct LegacyCorrespondence {
    format: u32,
    analysis_format: u32,
    links: Vec<Link>,
}

/// The links between `older` and `newer` a version before the archive cached in `dir`, when it
/// cached them for analyses of this version's format: what the reviewer saw, which the move into
/// the archive compares with.
fn legacy_links(dir: &ReviewDir, older: &Analysis, newer: &Analysis) -> Option<Vec<Link>> {
    let path = dir.correspondence([&older.base, &older.head], [&newer.base, &newer.head]);
    let legacy = store::read_json::<LegacyCorrespondence>(&path)
        .ok()
        .flatten()?;
    (legacy.format == LEGACY_CORRESPONDENCE_FORMAT && legacy.analysis_format == ANALYSIS_FORMAT)
        .then_some(legacy.links)
}
