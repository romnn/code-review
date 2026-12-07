//! The histories a review last read, kept in memory, so a review that reads its history again
//! and again, as a live working-tree review does on every capture, derives only what is new.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

use crate::analysis::Analysis;
use crate::analysis::build::SharedEvidenceCache;
use crate::correspond::Correspondence;
use crate::error::Error;
use crate::history::{History, HistoryOrder, Links};
use crate::ids::ObjectId;
use crate::store::ReviewDir;
use crate::store::events::Event;
use crate::store::log::LogTail;

/// Maximum cached correspondences kept in memory per review.
const CORRESPONDENCE_CACHE_MAX_ENTRIES: usize = 32;

/// Maximum bytes of cached correspondences kept in memory per review.
const CORRESPONDENCE_CACHE_MAX_BYTES: usize = 16 << 20;

/// Key for a cached correspondence: the sealed digests of both analyses.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CorrespondenceKey {
    older: String,
    newer: String,
}

/// One entry in [`CorrespondenceCache`].
#[derive(Debug, Clone)]
struct CorrespondenceEntry {
    correspondence: Arc<Correspondence>,
    bytes: usize,
    tick: u64,
}

/// Bounded LRU cache of correspondences keyed by `(older.digest, newer.digest)`.
#[derive(Debug, Default)]
struct CorrespondenceCache {
    entries: HashMap<Arc<CorrespondenceKey>, CorrespondenceEntry>,
    order: BTreeMap<u64, Arc<CorrespondenceKey>>,
    retained_bytes: usize,
    clock: u64,
}

impl CorrespondenceCache {
    fn get(&mut self, older: &str, newer: &str) -> Option<Arc<Correspondence>> {
        if older.is_empty() || newer.is_empty() {
            return None;
        }
        let lookup = CorrespondenceKey {
            older: older.to_owned(),
            newer: newer.to_owned(),
        };
        let (stored_key, entry) = self.entries.get_key_value(&lookup)?;
        let stored_key = Arc::clone(stored_key);
        let old_tick = entry.tick;
        let correspondence = Arc::clone(&entry.correspondence);
        self.order.remove(&old_tick);
        self.clock += 1;
        let tick = self.clock;
        if let Some(entry) = self.entries.get_mut(&stored_key) {
            entry.tick = tick;
        }
        self.order.insert(tick, stored_key);
        Some(correspondence)
    }

    fn insert(&mut self, correspondence: Arc<Correspondence>) {
        if correspondence.older.is_empty() || correspondence.newer.is_empty() {
            return;
        }
        let key = CorrespondenceKey {
            older: correspondence.older.clone(),
            newer: correspondence.newer.clone(),
        };
        let bytes = size_of::<CorrespondenceKey>()
            + size_of::<CorrespondenceEntry>()
            + size_of::<Correspondence>()
            + key.older.len()
            + key.newer.len()
            + size_of_val(correspondence.links.as_slice());
        if bytes > CORRESPONDENCE_CACHE_MAX_BYTES {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.order.remove(&old.tick);
            self.retained_bytes = self.retained_bytes.saturating_sub(old.bytes);
        }
        while self.entries.len() >= CORRESPONDENCE_CACHE_MAX_ENTRIES
            || self.retained_bytes.saturating_add(bytes) > CORRESPONDENCE_CACHE_MAX_BYTES
        {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.retained_bytes = self.retained_bytes.saturating_sub(evicted.bytes);
            }
        }
        self.clock += 1;
        let tick = self.clock;
        let key = Arc::new(key);
        self.order.insert(tick, Arc::clone(&key));
        self.entries.insert(
            key,
            CorrespondenceEntry {
                correspondence,
                bytes,
                tick,
            },
        );
        self.retained_bytes += bytes;
    }
}

/// A history of the recorded revisions, with the reader of the log just past the last record
/// it applied.
#[derive(Debug, Clone)]
pub(super) struct Replayed {
    pub history: History,
    pub tail: LogTail,
}

impl Replayed {
    /// The history of nothing recorded, with a reader at the start of the log of the review in
    /// `dir`.
    pub(super) fn start(dir: &ReviewDir, order: HistoryOrder) -> Self {
        Self {
            history: History::empty(order),
            tail: LogTail::new(dir),
        }
    }
}

/// The log's records read before any history was derived from them, with the reader of the log
/// just past them.
#[derive(Debug, Clone)]
pub(super) struct Read {
    pub events: Vec<Event>,
    pub tail: LogTail,
}

/// Where a review's next read of its log goes on from.
pub(super) enum Start {
    /// The history read last, with the reader of the log at its version.
    Replayed(Arc<Replayed>),
    /// What was read of the log before any history was.
    Read(Arc<Read>),
}

/// What the memo keeps.
#[derive(Debug, Clone, Default)]
struct Kept {
    replayed: Option<Arc<Replayed>>,
    /// What was read of the log before any history was, as a window's first view reads it; the
    /// history read next starts from it rather than from the log's start, so it finds the log
    /// replaced since.
    read: Option<Arc<Read>>,
    /// An analysis read or computed before any history was, which the history read next takes
    /// rather than reading or computing it again.
    analysis: Option<Arc<Analysis>>,
    /// The last history read with a provisional revision on top of a recorded one.
    live: Option<Arc<History>>,
    /// Whether the log was found replaced, which ends the review for every clone.
    replaced: bool,
}

/// The memo every clone of a review shares.
///
/// Its lock is held only to take or put whole histories, which are shared, not copied; clones
/// read their histories outside it, so a slow read never holds up another, and two clones
/// reading at once may each derive the same records, which only costs deriving them twice.
#[derive(Debug, Clone, Default)]
pub(super) struct Memo {
    kept: Arc<Mutex<Kept>>,
    evidence: SharedEvidenceCache,
    correspondences: Arc<Mutex<CorrespondenceCache>>,
}

impl Memo {
    /// Returns the bounded file-local evidence cache shared across captures of this review.
    pub(super) fn evidence_cache(&self) -> &SharedEvidenceCache {
        &self.evidence
    }

    /// Returns a cached correspondence for the two sealed analyses, if present.
    pub(super) fn correspondence(
        &self,
        older: &Analysis,
        newer: &Analysis,
    ) -> Option<Arc<Correspondence>> {
        self.correspondences
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&older.digest, &newer.digest)
    }

    /// Stores `correspondence` in the bounded digest-keyed cache.
    pub(super) fn keep_correspondence(&self, correspondence: Arc<Correspondence>) {
        self.correspondences
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(correspondence);
    }
    /// Returns where the next read of the log goes on from, or `None` before anything was read.
    ///
    /// Both are taken under one lock: a clone that keeps its history meanwhile drops what was
    /// read before it, and a read that found neither would start the log over, taking a log
    /// replaced since for the one the review opened.
    pub(super) fn start(&self) -> Option<Start> {
        let kept = self.lock();
        kept.replayed
            .clone()
            .map(Start::Replayed)
            .or_else(|| kept.read.clone().map(Start::Read))
    }

    /// Keeps `replayed` unless a history of more of the log is kept; what was read before any
    /// history was goes, as the history has it.
    pub(super) fn keep_replayed(&self, replayed: Arc<Replayed>) {
        let mut kept = self.lock();
        if kept
            .replayed
            .as_ref()
            .is_none_or(|kept| kept.history.version() <= replayed.history.version())
        {
            kept.replayed = Some(replayed);
        }
        kept.read = None;
        kept.analysis = None;
    }

    /// Keeps `read`, the log as read before any history was.
    pub(super) fn keep_read(&self, read: Arc<Read>) {
        self.lock().read = Some(read);
    }

    /// Keeps `analysis`, read or computed before any history was.
    pub(super) fn keep_analysis(&self, analysis: Arc<Analysis>) {
        self.lock().analysis = Some(analysis);
    }

    /// Returns the last history read with a provisional revision on top.
    pub(super) fn live(&self) -> Option<Arc<History>> {
        self.lock().live.clone()
    }

    /// Keeps `history`, which ends in a provisional revision, in place of the last one.
    pub(super) fn keep_live(&self, history: Arc<History>) {
        self.lock().live = Some(history);
    }

    /// Whether a clone found the log replaced; see [`Error::LogReplaced`].
    pub(super) fn replaced(&self) -> bool {
        self.lock().replaced
    }

    /// Notes that `result` found the log replaced, if it did, for every clone.
    pub(super) fn note_replaced<T>(&self, result: Result<T, Error>) -> Result<T, Error> {
        if let Err(Error::LogReplaced { .. }) = &result {
            self.lock().replaced = true;
        }
        result
    }

    /// Returns the analysis of `base` against `head` that a kept history has, or that was kept
    /// before any history was read.
    pub(super) fn analysis(&self, base: &ObjectId, head: &ObjectId) -> Option<Arc<Analysis>> {
        let kept = self.lock().clone();
        kept.histories()
            .find_map(|history| history.analysis_of(base, head))
            .or_else(|| {
                kept.analysis
                    .as_ref()
                    .filter(|analysis| &analysis.base == base && &analysis.head == head)
            })
            .map(Arc::clone)
    }

    /// Returns the links between revisions analyzed as `older` and `newer` that a
    /// kept history has.
    pub(super) fn links(&self, older: &Analysis, newer: &Analysis) -> Option<Arc<Links>> {
        let kept = self.lock().clone();
        kept.histories()
            .find_map(|history| history.links_between(older, newer))
            .map(Arc::clone)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Kept> {
        // A panic while holding the memo leaves at worst a history read before the latest,
        // which a reader extends by the records it lacks.
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Kept {
    fn histories(&self) -> impl Iterator<Item = &History> {
        self.live
            .as_deref()
            .into_iter()
            .chain(self.replayed.as_deref().map(|replayed| &replayed.history))
    }
}
