//! Bounded parallel file-evidence jobs for [`super::Review::extend_history`].
//!
//! Only file-local evidence computation runs on worker threads.
//! Preparation, move and copy completion, correspondence, cache publication, and error surfacing
//! remain serial in log order on the calling thread.
//!
//! # Memory bound
//!
//! ## Reconciled speculative ledger
//!
//! Speculative revision preparation consumes only raw diffs already bounded by
//! [`GitSession::try_diff_tree_bounded`] (never the unbounded single-pair fallback), reserves
//! [`prepared_estimated_bytes_from_changes`] before running bounded `check-attr`, and defers any
//! revision whose attribute output exceeds [`MAX_BOUNDED_STDOUT_BYTES`] (`8 MiB`) to mandatory
//! front preparation (releasing its reservation and restoring the diff).
//! Each speculative file job reserves a pre-start estimate derived from [`LazyBatchCheck`] blob
//! sizes and occupies one of at most `max_workers` (`<= 8`) unreconciled in-flight slots.
//! When a worker finishes a job, it reconciles that job's [`BudgetCharge`] to the actual
//! [`file_entry_bytes`] of the retained [`CachedFile`] before releasing its in-flight slot.
//! [`Budget::try_reserve`] refuses all new speculative work while reconciled `live >= limit`.
//! The reconciled speculative ledger (speculative [`PreparedAnalysis`] key-list estimates plus
//! completed unconsumed [`CachedFile`] results) is therefore bounded by
//! `SPECULATIVE_BYTE_BUDGET + max_workers * one_job_worst_retained_bytes`.
//!
//! ## Memory outside the ledger
//!
//! Separate from the ledger, a replay also holds:
//! - Two Git policy diff-batch buffers capped at `8 MiB` of raw stdout each (configured and fixed
//!   rename policies) plus up to `8 MiB` of transient stdout during a speculative `check-attr`
//!   call, and the decoded [`crate::git::RawChange`] records with owned paths and OIDs for the
//!   buffered window.
//! - The mandatory front revision (never blocked by the speculative budget).
//! - Per-window metadata outside [`prepared_estimated_bytes_from_changes`]: pending
//!   [`FileEvidenceKey`] copies in file slots and `queued_keys`, slot vectors, and transient
//!   blob-size maps.
//! - Container high-water capacity retained across revisions after an earlier large revision.
//! - Active per-worker parse, diff, and formatting-proof working sets live before a job finishes
//!   and reconciles, plus existing bounded caches (`FileEvidenceCache`, `SharedParseCache`,
//!   `SharedBaseIndex`, `TreeMap`).
//!
//! Each of these is bounded by maximum revision size, worker count, and window length
//! (`LOOKAHEAD_REVISIONS = 16`), independent of total history length.
//!
//! # Git child cap
//!
//! Each worker owns at most one stack-local lazy `git cat-file --batch` reader and spawns no
//! other Git command.
//! Together with the calling thread's [`GitSession`] (at most one lazy `cat-file --batch` reader
//! plus one active one-shot Git child) and one lazy `git cat-file --batch-check` sizer, total
//! simultaneous Git child processes per replay (idle readers included) are strictly capped at
//! `MAX_REPLAY_WORKERS + 3` (`<= 11`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};

use parking_lot::{Condvar, Mutex};

use crate::analysis::build::{
    BoundedPrepare, CachedFile, FileEvidenceKey, PreparedAnalysis, SharedEvidenceCache,
    SharedParseCache, build_diff_with, compute_file_with, file_entry_bytes, prepare_analysis,
    prepared_estimated_bytes_from_changes, try_prepare_analysis_bounded,
};
use crate::analysis::{Alignment, AnalysisDraft};
use crate::error::Error;
use crate::git::{
    EntryType, GitSession, LazyBatchCheck, LazyBlobReader, MAX_BOUNDED_STDOUT_BYTES,
    MAX_TEXT_BLOB_BYTES, RawSide, Repo,
};
use crate::ids::ObjectId;

/// Maximum revisions prepared ahead of the revision currently being built, aligned with the
/// batched `git diff-tree --stdin` lookahead window.
const LOOKAHEAD_REVISIONS: usize = 16;

/// Maximum concurrent OS worker threads in one replay executor.
const MAX_REPLAY_WORKERS: usize = 8;

/// Reconciled byte threshold above which no further speculative revisions or file jobs are
/// admitted.
const SPECULATIVE_BYTE_BUDGET: usize = 64 << 20;

/// Exact [`MAX_TEXT_BLOB_BYTES`] ceiling as `usize`, checked at compile time.
const MAX_TEXT_BLOB_BYTES_USIZE: usize = 8 << 20;
const _: () = assert!(MAX_TEXT_BLOB_BYTES_USIZE as u64 == MAX_TEXT_BLOB_BYTES);

/// Fixed per-job pre-start charge overhead covering task metadata and small-file framing.
const FILE_JOB_OVERHEAD: usize = 4096;

/// Pre-start multiplier from known text blob bytes (`old + new`) to initial file job charge,
/// reconciled to [`file_entry_bytes`] when the worker produces its result.
const FILE_CHARGE_MULTIPLIER: usize = 4;

/// Shared byte budget across all speculative prepared metadata and file jobs in one replay.
///
/// Pre-start reservations require `live + bytes <= limit`.
/// Completed file jobs reconcile their charges to actual [`file_entry_bytes`], which may push
/// `live` above `limit`; while `live >= limit`, [`Self::try_reserve`] refuses all new work.
struct Budget {
    limit: usize,
    live: AtomicUsize,
    #[cfg(test)]
    peak: AtomicUsize,
}

impl Budget {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            live: AtomicUsize::new(0),
            #[cfg(test)]
            peak: AtomicUsize::new(0),
        })
    }

    /// Reserves `bytes` before starting speculative work only when it fits within `self.limit`.
    fn try_reserve(self: &Arc<Self>, bytes: usize) -> Option<BudgetCharge> {
        let mut current = self.live.load(Ordering::Acquire);
        loop {
            let next = current.checked_add(bytes)?;
            if next > self.limit {
                return None;
            }
            match self.live.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    #[cfg(test)]
                    self.peak.fetch_max(next, Ordering::AcqRel);
                    return Some(BudgetCharge {
                        budget: Arc::clone(self),
                        bytes,
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }

    fn has_room(&self) -> bool {
        self.live.load(Ordering::Acquire) < self.limit
    }

    #[cfg(test)]
    fn live_bytes(&self) -> usize {
        self.live.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn peak_bytes(&self) -> usize {
        self.peak.load(Ordering::Acquire)
    }
}

/// Single-owner RAII charge attached directly to the work or result it accounts for.
struct BudgetCharge {
    budget: Arc<Budget>,
    bytes: usize,
}

impl BudgetCharge {
    /// Reconciles this charge to the actual retained bytes of the completed result.
    fn reconcile(&mut self, actual: usize) {
        if actual > self.bytes {
            let delta = actual - self.bytes;
            let now = self.budget.live.fetch_add(delta, Ordering::AcqRel) + delta;
            cfg_select! {
                test => {
                    self.budget.peak.fetch_max(now, Ordering::AcqRel);
                }
                _ => {
                    let _ = now;
                }
            }
        } else if self.bytes > actual {
            let delta = self.bytes - actual;
            self.budget.live.fetch_sub(delta, Ordering::AcqRel);
        }
        self.bytes = actual;
    }
}

impl Drop for BudgetCharge {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.budget.live.fetch_sub(self.bytes, Ordering::AcqRel);
        }
    }
}

/// RAII token capping simultaneous unreconciled in-flight file jobs at `max_workers`.
struct InFlightGuard {
    counter: Arc<AtomicUsize>,
}

impl InFlightGuard {
    fn try_acquire(counter: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        let mut current = counter.load(Ordering::Acquire);
        loop {
            if current >= limit {
                return None;
            }
            match counter.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(Self {
                        counter: Arc::clone(counter),
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Test-only tracker measuring actual retained [`CachedFile`] bytes independent of [`Budget`].
#[cfg(test)]
#[derive(Default)]
struct RetainedTracker {
    live: AtomicUsize,
    peak: AtomicUsize,
}

#[cfg(test)]
impl RetainedTracker {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn track(self: &Arc<Self>, bytes: usize) -> RetainedGuard {
        let now = self.live.fetch_add(bytes, Ordering::AcqRel) + bytes;
        self.peak.fetch_max(now, Ordering::AcqRel);
        RetainedGuard {
            tracker: Arc::clone(self),
            bytes,
        }
    }

    fn live(&self) -> usize {
        self.live.load(Ordering::Acquire)
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::Acquire)
    }
}

#[cfg(test)]
struct RetainedGuard {
    tracker: Arc<RetainedTracker>,
    bytes: usize,
}

#[cfg(test)]
impl Drop for RetainedGuard {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.tracker.live.fetch_sub(self.bytes, Ordering::AcqRel);
        }
    }
}

#[cfg(test)]
type FileHook = Arc<dyn Fn(&FileEvidenceKey) + Send + Sync>;

struct FileTask {
    key: FileEvidenceKey,
    parses: SharedParseCache,
    discarded: Arc<AtomicBool>,
    charge: BudgetCharge,
    in_flight: InFlightGuard,
    reply: mpsc::SyncSender<FileDone>,
    #[cfg(test)]
    hook: Option<FileHook>,
    #[cfg(test)]
    retained: Option<Arc<RetainedTracker>>,
}

struct FileDone {
    result: Result<CachedFile, Error>,
    charge: BudgetCharge,
    #[cfg(test)]
    retained: Option<RetainedGuard>,
}

struct QueueState {
    tasks: VecDeque<FileTask>,
    shutdown: bool,
}

struct ExecutorShared {
    queue: Mutex<QueueState>,
    wake: Condvar,
    cancelled: AtomicBool,
}

/// Capped pool of OS worker threads executing independent file-evidence jobs.
///
/// Each worker thread owns one stack-local [`LazyBlobReader`] and spawns no other Git child.
/// [`Drop`] cancels pending work, wakes all workers, and joins every OS thread before returning.
struct FileExecutor {
    shared: Arc<ExecutorShared>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl FileExecutor {
    fn new(repo: &Repo, workers: usize) -> Option<Self> {
        let shared = Arc::new(ExecutorShared {
            queue: Mutex::new(QueueState {
                tasks: VecDeque::new(),
                shutdown: false,
            }),
            wake: Condvar::new(),
            cancelled: AtomicBool::new(false),
        });
        let mut threads = Vec::with_capacity(workers);
        for _ in 0..workers {
            let repo = repo.clone();
            let shared = Arc::clone(&shared);
            let Ok(handle) = std::thread::Builder::new()
                .name("review-files".to_owned())
                .spawn(move || worker_loop(&repo, &shared))
            else {
                break;
            };
            threads.push(handle);
        }
        if threads.is_empty() {
            return None;
        }
        Some(Self { shared, threads })
    }

    fn submit(&self, task: FileTask) {
        let mut queue = self.shared.queue.lock();
        queue.tasks.push_back(task);
        self.shared.wake.notify_one();
    }
}

impl Drop for FileExecutor {
    fn drop(&mut self) {
        self.shared.cancelled.store(true, Ordering::Release);
        {
            let mut queue = self.shared.queue.lock();
            queue.shutdown = true;
            queue.tasks.clear();
            self.shared.wake.notify_all();
        }
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

fn worker_loop(repo: &Repo, shared: &Arc<ExecutorShared>) {
    let mut blobs = LazyBlobReader::new(repo);
    loop {
        let task = {
            let mut queue = shared.queue.lock();
            loop {
                if queue.shutdown {
                    return;
                }
                if let Some(task) = queue.tasks.pop_front() {
                    break task;
                }
                shared.wake.wait(&mut queue);
            }
        };
        if shared.cancelled.load(Ordering::Acquire) || task.discarded.load(Ordering::Acquire) {
            // Dropping `task` here releases its charge immediately without reading blobs.
            continue;
        }
        let FileTask {
            key,
            parses,
            mut charge,
            in_flight,
            reply,
            #[cfg(test)]
            hook,
            #[cfg(test)]
            retained,
            ..
        } = task;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(test)]
            if let Some(hook) = hook {
                hook(&key);
            }
            compute_file_with(&key, &mut blobs, Some(&parses), false)
        }))
        .unwrap_or_else(|_| Err(worker_panic_error()));
        let actual_bytes = result
            .as_ref()
            .map_or(0, |file| file_entry_bytes(&key, file));
        charge.reconcile(actual_bytes);
        // Release the unreconciled in-flight slot only after `charge` reflects the actual
        // retained payload so new admissions see the reconciled total.
        // ast-grep-ignore: no-explicit-drop
        drop(in_flight);
        #[cfg(test)]
        let retained_guard = retained.map(|tracker| tracker.track(actual_bytes));
        // Ownership of `charge` transfers with `result`; if the caller dropped `Receiver`,
        // `SendError(done)` drops both `result` and `charge` here after work has finished.
        let _ = reply.send(FileDone {
            result,
            charge,
            #[cfg(test)]
            retained: retained_guard,
        });
    }
}

enum QueuedFile {
    /// Not yet submitted to [`FileExecutor`]; `bytes` is the conservative pre-start charge.
    Pending { key: FileEvidenceKey, bytes: usize },
    /// Submitted to [`FileExecutor`]; one receiver owns the single result and its charge.
    InFlight(mpsc::Receiver<FileDone>),
}

/// Prepared revision plus its FIFO file-job slots.
struct PreparedSlot {
    rev_index: usize,
    base: ObjectId,
    head: ObjectId,
    prepared: PreparedAnalysis,
    /// Charge for speculative `prepared` metadata; drops together with this slot.
    prep_charge: Option<BudgetCharge>,
    files: Vec<Option<QueuedFile>>,
    next_unsubmitted: usize,
    /// Keys this revision registered in [`ReplaySession::queued_keys`], removed on consume/drop.
    queued_keys: Vec<FileEvidenceKey>,
    discarded: Arc<AtomicBool>,
}

impl PreparedSlot {
    fn discard(self) -> Vec<FileEvidenceKey> {
        self.discarded.store(true, Ordering::Release);
        self.queued_keys
    }
}

/// Active file slots separated from `PreparedAnalysis` while `build_diff_with` consumes keys.
struct ActiveFiles {
    files: Vec<Option<QueuedFile>>,
    next_unsubmitted: usize,
    next_consumed: usize,
    discarded: Arc<AtomicBool>,
    prep_charge: Option<BudgetCharge>,
}

/// Budgeted file-job submission state shared across the active revision and lookahead slots.
struct FilePool<'a> {
    repo: Repo,
    cache: &'a SharedEvidenceCache,
    budget: Arc<Budget>,
    in_flight: Arc<AtomicUsize>,
    executor: Option<FileExecutor>,
    executor_failed: bool,
    max_workers: usize,
    #[cfg(test)]
    on_file_start: Option<FileHook>,
    #[cfg(test)]
    retained_tracker: Option<Arc<RetainedTracker>>,
}

impl FilePool<'_> {
    fn can_parallelize(&self) -> bool {
        self.max_workers > 1 && !self.executor_failed
    }

    fn admit(
        &mut self,
        files: &mut [Option<QueuedFile>],
        next_unsubmitted: &mut usize,
        discarded: &Arc<AtomicBool>,
    ) -> bool {
        if !self.can_parallelize() {
            return false;
        }
        while let Some(slot) = files.get_mut(*next_unsubmitted) {
            let Some(QueuedFile::Pending { bytes, .. }) = slot.as_ref() else {
                *next_unsubmitted += 1;
                continue;
            };
            let bytes = *bytes;
            let Some(in_flight) = InFlightGuard::try_acquire(&self.in_flight, self.max_workers)
            else {
                return false;
            };
            let Some(charge) = self.budget.try_reserve(bytes) else {
                return false;
            };
            if self.executor.is_none() {
                if let Some(started) = FileExecutor::new(&self.repo, self.max_workers) {
                    self.executor = Some(started);
                } else {
                    self.executor_failed = true;
                    return false;
                }
            }
            let Some(pool) = self.executor.as_ref() else {
                return false;
            };
            let Some(QueuedFile::Pending { key, .. }) = slot.take() else {
                *next_unsubmitted += 1;
                continue;
            };
            let (reply, rx) = mpsc::sync_channel(1);
            pool.submit(FileTask {
                key,
                parses: self.cache.parses(),
                discarded: Arc::clone(discarded),
                charge,
                in_flight,
                reply,
                #[cfg(test)]
                hook: self.on_file_start.clone(),
                #[cfg(test)]
                retained: self.retained_tracker.clone(),
            });
            *slot = Some(QueuedFile::InFlight(rx));
            *next_unsubmitted += 1;
        }
        true
    }
}

/// Replay-scoped session owning the calling-thread [`GitSession`], persistent [`LazyBatchCheck`],
/// reconciled [`Budget`], capped [`FileExecutor`], and bounded file-evidence lookahead queue.
pub(super) struct ReplaySession<'a> {
    alignment: Alignment,
    git: GitSession,
    batch_check: LazyBatchCheck,
    pool: FilePool<'a>,
    lookahead_limit: usize,
    lookahead: VecDeque<Box<PreparedSlot>>,
    /// File keys already queued by active or lookahead revisions so later lookahead revisions
    /// wait for the shared `FileEvidenceCache` instead of recomputing the same file.
    queued_keys: HashSet<FileEvidenceKey>,
    next_to_admit: usize,
    /// Revision whose speculative `check-attr` exceeded [`MAX_BOUNDED_STDOUT_BYTES`] or failed,
    /// deferred until it becomes the mandatory front so lookahead does not retry it repeatedly.
    deferred_prepare: Option<usize>,
    provisional_index: Option<usize>,
    #[cfg(test)]
    attr_stdout_limit: usize,
    #[cfg(test)]
    deferred_log: Option<Arc<Mutex<Vec<usize>>>>,
}

impl<'a> ReplaySession<'a> {
    /// Creates a replay session starting with zero worker threads and zero lookahead.
    pub(super) fn new(repo: Repo, alignment: Alignment, cache: &'a SharedEvidenceCache) -> Self {
        let max_workers = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(MAX_REPLAY_WORKERS);
        let git = GitSession::with_trees(&repo, cache.trees());
        let batch_check = LazyBatchCheck::new(&repo);
        Self {
            alignment,
            git,
            batch_check,
            pool: FilePool {
                repo,
                cache,
                budget: Budget::new(SPECULATIVE_BYTE_BUDGET),
                in_flight: Arc::new(AtomicUsize::new(0)),
                executor: None,
                executor_failed: false,
                max_workers,
                #[cfg(test)]
                on_file_start: None,
                #[cfg(test)]
                retained_tracker: None,
            },
            lookahead_limit: LOOKAHEAD_REVISIONS,
            lookahead: VecDeque::new(),
            queued_keys: HashSet::new(),
            next_to_admit: 0,
            deferred_prepare: None,
            provisional_index: None,
            #[cfg(test)]
            attr_stdout_limit: MAX_BOUNDED_STDOUT_BYTES,
            #[cfg(test)]
            deferred_log: None,
        }
    }

    /// Maximum simultaneous Git child processes (idle persistent readers included) for a replay
    /// running with `workers` worker threads.
    #[cfg(test)]
    pub(super) const fn max_git_children(workers: usize) -> usize {
        // `workers` persistent worker readers + 1 caller lazy reader + 1 caller lazy `BatchCheck`
        // + 1 caller synchronous one-shot command.
        workers + 3
    }

    #[cfg(test)]
    pub(super) fn with_limits(
        mut self,
        lookahead_limit: usize,
        byte_budget: usize,
        max_workers: usize,
    ) -> Self {
        self.lookahead_limit = lookahead_limit.max(1);
        self.pool.budget = Budget::new(byte_budget);
        self.pool.max_workers = max_workers.clamp(1, MAX_REPLAY_WORKERS);
        self
    }

    #[cfg(test)]
    pub(super) fn with_file_hook(mut self, hook: FileHook) -> Self {
        self.pool.on_file_start = Some(hook);
        self
    }

    #[cfg(test)]
    fn with_retained_tracker(mut self, tracker: Arc<RetainedTracker>) -> Self {
        self.pool.retained_tracker = Some(tracker);
        self
    }

    #[cfg(test)]
    fn with_attr_stdout_limit(
        mut self,
        limit: usize,
        deferred_log: Arc<Mutex<Vec<usize>>>,
    ) -> Self {
        self.attr_stdout_limit = limit;
        self.deferred_log = Some(deferred_log);
        self
    }

    #[cfg(test)]
    fn budget_handle(&self) -> Arc<Budget> {
        Arc::clone(&self.pool.budget)
    }

    /// Records the index of the provisional revision (always the last revision when present).
    pub(super) fn set_provisional(&mut self, provisional_index: Option<usize>) {
        self.provisional_index = provisional_index;
    }

    /// Attaches upcoming analysis and correspondence snapshot pairs to the calling-thread
    /// [`GitSession`].
    pub(super) fn set_plan(
        &mut self,
        analysis_pairs: Vec<(ObjectId, ObjectId)>,
        correspond_pairs: Vec<(ObjectId, ObjectId)>,
    ) {
        self.git.plan_diffs(analysis_pairs, correspond_pairs);
    }

    /// Borrows the calling-thread [`GitSession`] for serial completion and correspondence.
    pub(super) fn git_mut(&mut self) -> &mut GitSession {
        &mut self.git
    }

    /// Discards any prefetched revision at or before `rev_index` when satisfied from memo or disk.
    pub(super) fn skip_cached(&mut self, rev_index: usize) {
        self.discard_before(rev_index + 1);
    }

    /// Builds [`AnalysisDraft`] for a recorded revision at `rev_index`, consuming from lookahead
    /// or preparing inline.
    pub(super) fn build_revision(
        &mut self,
        rev_index: usize,
        base: &ObjectId,
        head: &ObjectId,
    ) -> Result<AnalysisDraft, Error> {
        self.discard_before(rev_index);
        let slot = if self
            .lookahead
            .front()
            .is_some_and(|slot| slot.rev_index == rev_index)
            && let Some(slot) = self.lookahead.pop_front()
        {
            *slot
        } else {
            self.next_to_admit = self.next_to_admit.max(rev_index + 1);
            let prepared = prepare_analysis(&mut self.git, base, head, self.alignment)?;
            self.slot_from_prepared(rev_index, base.clone(), head.clone(), prepared, None, false)
        };
        self.build_slot(slot)
    }

    /// Builds [`AnalysisDraft`] for an already-prepared provisional revision after its inputs
    /// digest missed the provisional cache.
    pub(super) fn build_prepared(
        &mut self,
        rev_index: usize,
        base: &ObjectId,
        head: &ObjectId,
        prepared: PreparedAnalysis,
    ) -> Result<AnalysisDraft, Error> {
        self.next_to_admit = self.next_to_admit.max(rev_index + 1);
        let slot =
            self.slot_from_prepared(rev_index, base.clone(), head.clone(), prepared, None, false);
        self.build_slot(slot)
    }

    fn build_slot(&mut self, slot: PreparedSlot) -> Result<AnalysisDraft, Error> {
        let PreparedSlot {
            base,
            head,
            prepared,
            prep_charge,
            files,
            next_unsubmitted,
            queued_keys,
            discarded,
            ..
        } = slot;
        let mut active_files = ActiveFiles {
            files,
            next_unsubmitted,
            next_consumed: 0,
            discarded,
            prep_charge,
        };
        let all_admitted = self.admit_active_files(&mut active_files);
        if all_admitted {
            self.admit_lookahead_files();
        }

        let repo = self.pool.repo.clone();
        let alignment = self.alignment;
        let cache = self.pool.cache;
        let draft = build_diff_with(
            &repo,
            &base,
            &head,
            alignment,
            prepared,
            Some(cache),
            |idx, key| self.resolve_file(&mut active_files, idx, key),
        );
        active_files.discarded.store(true, Ordering::Release);
        drop(active_files.prep_charge.take());
        // The revision's queued files and their charges go before more lookahead is admitted.
        // ast-grep-ignore: no-explicit-drop
        drop(active_files);
        self.untrack_keys(queued_keys);
        if draft.is_ok() {
            // Advance lookahead by at most one bounded revision so workers stay fed while the
            // caller runs serial move completion and correspondence for this revision.
            let all_admitted = self.admit_lookahead_files();
            if all_admitted
                && self.pool.can_parallelize()
                && self.lookahead_limit > 1
                && self.lookahead.len() < self.lookahead_limit - 1
                && self.pool.budget.has_room()
            {
                let _ = self.prepare_next_speculative();
                self.admit_lookahead_files();
            }
        }
        draft
    }

    fn resolve_file(
        &mut self,
        active: &mut ActiveFiles,
        idx: usize,
        key: &FileEvidenceKey,
    ) -> Result<CachedFile, Error> {
        // Release any earlier slots that `build_diff_with` satisfied from cache.
        while active.next_consumed < idx {
            if let Some(slot) = active.files.get_mut(active.next_consumed) {
                *slot = None;
            }
            active.next_consumed += 1;
        }
        active.next_consumed = idx + 1;

        let slot = active.files.get_mut(idx).and_then(Option::take);
        match slot {
            Some(QueuedFile::InFlight(rx)) => {
                let done = match rx.try_recv() {
                    Ok(done) => done,
                    Err(mpsc::TryRecvError::Empty) => self.wait_for_file(&rx, active)?,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        return Err(worker_disconnected_error());
                    }
                };
                let FileDone {
                    result,
                    charge,
                    #[cfg(test)]
                    retained,
                } = done;
                // The charge goes before more files are admitted under the budget.
                #[cfg(test)]
                {
                    // ast-grep-ignore: no-explicit-drop
                    drop(retained);
                }
                // ast-grep-ignore: no-explicit-drop
                drop(charge);
                if result.is_ok() {
                    let all_admitted = self.admit_active_files(active);
                    if all_admitted {
                        self.admit_lookahead_files();
                    }
                }
                result
            }
            Some(QueuedFile::Pending { .. }) | None => {
                // Single-worker fallback, cache-evicted peek hit, or a single file whose
                // conservative charge exceeded the remaining budget: run inline on the caller.
                let parses = self.pool.cache.parses();
                let file = compute_file_with(key, self.git.blobs(), Some(&parses), false)?;
                active.next_unsubmitted = active.next_unsubmitted.max(idx + 1);
                let all_admitted = self.admit_active_files(active);
                if all_admitted {
                    self.admit_lookahead_files();
                }
                Ok(file)
            }
        }
    }

    fn wait_for_file(
        &mut self,
        rx: &mpsc::Receiver<FileDone>,
        active: &mut ActiveFiles,
    ) -> Result<FileDone, Error> {
        // Top up lookahead while waiting for `rx`, checking `rx` between every prepared revision
        // so the current revision never stalls behind unrelated Git preparation once ready.
        while self.pool.can_parallelize()
            && self.lookahead_limit > 1
            && self.lookahead.len() < self.lookahead_limit - 1
            && self.pool.budget.has_room()
        {
            match rx.try_recv() {
                Ok(done) => return Ok(done),
                Err(mpsc::TryRecvError::Disconnected) => return Err(worker_disconnected_error()),
                Err(mpsc::TryRecvError::Empty) => {}
            }
            let all_admitted = self.admit_active_files(active) && self.admit_lookahead_files();
            if !all_admitted {
                break;
            }
            if !self.prepare_next_speculative() {
                break;
            }
            self.admit_lookahead_files();
        }
        rx.recv().map_err(|_| worker_disconnected_error())
    }

    fn prepare_next_speculative(&mut self) -> bool {
        if !self.pool.budget.has_room() {
            return false;
        }
        let next_idx = self.next_to_admit;
        if Some(next_idx) == self.provisional_index || self.deferred_prepare == Some(next_idx) {
            return false;
        }
        let Some((base, head)) = self
            .git
            .planned_analysis(next_idx)
            .map(|(base, head)| (base.clone(), head.clone()))
        else {
            return false;
        };
        // Speculative preparation uses only the bounded tree-pair batch window and never falls
        // back to an unbounded single-pair `git diff-tree` before reserving budget.
        let Some(changes) = self.git.try_diff_tree_bounded(&base, &head) else {
            return false;
        };
        let prep_bytes = prepared_estimated_bytes_from_changes(&changes);
        let Some(prep_charge) = self.pool.budget.try_reserve(prep_bytes) else {
            self.git.restore_diff_tree(base, head, changes);
            return false;
        };
        let attr_limit = cfg_select! {
            test => self.attr_stdout_limit,
            _ => MAX_BOUNDED_STDOUT_BYTES,
        };
        match try_prepare_analysis_bounded(
            &self.pool.repo,
            &base,
            &head,
            self.alignment,
            changes,
            attr_limit,
        ) {
            BoundedPrepare::Ready(prepared) => {
                let slot = self.slot_from_prepared(
                    next_idx,
                    base,
                    head,
                    prepared,
                    Some(prep_charge),
                    true,
                );
                self.lookahead.push_back(Box::new(slot));
                self.next_to_admit = next_idx + 1;
                true
            }
            BoundedPrepare::Deferred(changes) => {
                // The deferred preparation's charge goes before anything else is reserved.
                // ast-grep-ignore: no-explicit-drop
                drop(prep_charge);
                self.git.restore_diff_tree(base, head, changes);
                self.deferred_prepare = Some(next_idx);
                #[cfg(test)]
                if let Some(log) = &self.deferred_log {
                    log.lock().push(next_idx);
                }
                false
            }
        }
    }

    fn slot_from_prepared(
        &mut self,
        rev_index: usize,
        base: ObjectId,
        head: ObjectId,
        prepared: PreparedAnalysis,
        prep_charge: Option<BudgetCharge>,
        speculative: bool,
    ) -> PreparedSlot {
        let keys = prepared.keys();
        let mut miss_indices = Vec::new();
        for (idx, key) in keys.iter().enumerate() {
            if !self.pool.cache.peek_hit(key) && !self.queued_keys.contains(key) {
                miss_indices.push(idx);
            }
        }
        let has_next_planned =
            self.lookahead_limit > 1 && self.git.planned_analysis(rev_index + 1).is_some();
        let should_parallelize = self.pool.can_parallelize()
            && (speculative || miss_indices.len() >= 2 || has_next_planned);

        let mut queued_keys = Vec::new();
        let (files, next_unsubmitted) = if should_parallelize && !miss_indices.is_empty() {
            let sizes = self.query_miss_blob_sizes(keys, &miss_indices);
            let mut files: Vec<Option<QueuedFile>> = (0..keys.len()).map(|_| None).collect();
            for idx in miss_indices {
                if let (Some(key), Some(slot)) = (keys.get(idx), files.get_mut(idx)) {
                    let bytes = file_job_charge(key, &sizes);
                    if self.queued_keys.insert(key.clone()) {
                        queued_keys.push(key.clone());
                    }
                    *slot = Some(QueuedFile::Pending {
                        key: key.clone(),
                        bytes,
                    });
                }
            }
            (files, 0)
        } else {
            (Vec::new(), keys.len())
        };

        PreparedSlot {
            rev_index,
            base,
            head,
            prepared,
            prep_charge,
            files,
            next_unsubmitted,
            queued_keys,
            discarded: Arc::new(AtomicBool::new(false)),
        }
    }

    fn query_miss_blob_sizes(
        &mut self,
        keys: &[FileEvidenceKey],
        miss_indices: &[usize],
    ) -> HashMap<ObjectId, u64> {
        let mut unique = HashSet::new();
        let mut oids = Vec::new();
        for &idx in miss_indices {
            let Some(key) = keys.get(idx) else {
                continue;
            };
            for side in [&key.change().old, &key.change().new] {
                if let Some(side) = side
                    && !matches!(side.mode.entry_type(), EntryType::Submodule)
                    && unique.insert(&side.oid)
                {
                    oids.push(&side.oid);
                }
            }
        }
        self.batch_check.blob_sizes(&oids)
    }

    fn admit_active_files(&mut self, active: &mut ActiveFiles) -> bool {
        self.pool.admit(
            &mut active.files,
            &mut active.next_unsubmitted,
            &active.discarded,
        )
    }

    fn admit_lookahead_files(&mut self) -> bool {
        for slot in &mut self.lookahead {
            if !self
                .pool
                .admit(&mut slot.files, &mut slot.next_unsubmitted, &slot.discarded)
            {
                return false;
            }
        }
        true
    }

    fn untrack_keys(&mut self, keys: Vec<FileEvidenceKey>) {
        for key in keys {
            self.queued_keys.remove(&key);
        }
    }

    fn discard_before(&mut self, rev_index: usize) {
        while self
            .lookahead
            .front()
            .is_some_and(|slot| slot.rev_index < rev_index)
        {
            if let Some(slot) = self.lookahead.pop_front() {
                let keys = slot.discard();
                self.untrack_keys(keys);
            }
        }
        self.next_to_admit = self.next_to_admit.max(rev_index);
    }
}

/// Computes the conservative pre-start byte charge for one file-evidence job from known blob
/// sizes.
fn file_job_charge(key: &FileEvidenceKey, sizes: &HashMap<ObjectId, u64>) -> usize {
    let side_text_bytes = |side: &Option<RawSide>| -> usize {
        let Some(side) = side else {
            return 0;
        };
        if matches!(side.mode.entry_type(), EntryType::Submodule) {
            return 0;
        }
        match sizes.get(&side.oid).copied() {
            Some(bytes) if bytes > MAX_TEXT_BLOB_BYTES => 0,
            Some(bytes) => usize::try_from(bytes).unwrap_or(MAX_TEXT_BLOB_BYTES_USIZE),
            None => MAX_TEXT_BLOB_BYTES_USIZE,
        }
    };
    let text_bytes =
        side_text_bytes(&key.change().old).saturating_add(side_text_bytes(&key.change().new));
    key.estimated_bytes()
        .saturating_add(FILE_JOB_OVERHEAD)
        .saturating_add(text_bytes.saturating_mul(FILE_CHARGE_MULTIPLIER))
}

fn worker_panic_error() -> Error {
    Error::UnexpectedOutput {
        program: "review",
        command: "replay".to_owned(),
        detail: "replay file worker panicked".to_owned(),
    }
}

fn worker_disconnected_error() -> Error {
    Error::UnexpectedOutput {
        program: "review",
        command: "replay".to_owned(),
        detail: "replay file worker disconnected".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::Path;
    use std::sync::Barrier;

    use color_eyre::eyre;
    use indoc::{formatdoc, indoc};

    use super::*;
    use crate::git::ChildCounter;
    use crate::history::History;
    use crate::review::{HistoryBatch, Preparation, Review, RevisionInput};
    use crate::store::log::LogTail;
    use crate::{ReviewTarget, testing};

    fn clear_analysis_cache(review: &Review) -> eyre::Result<()> {
        let dir = review.dir.root().join("analysis");
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        Ok(())
    }

    fn delete_archive_blob(archive_git: &Path, oid: &str) -> eyre::Result<()> {
        let pack_dir = archive_git.join("objects/pack");
        if pack_dir.exists() {
            let mut packs = Vec::new();
            for entry in std::fs::read_dir(&pack_dir)? {
                let path = entry?.path();
                if path.extension().is_some_and(|ext| ext == "pack") {
                    packs.push(std::fs::read(&path)?);
                    std::fs::remove_file(&path)?;
                    let idx = path.with_extension("idx");
                    if idx.exists() {
                        std::fs::remove_file(&idx)?;
                    }
                }
            }
            for pack_bytes in packs {
                let mut child = std::process::Command::new("git")
                    .arg("--git-dir")
                    .arg(archive_git)
                    .arg("unpack-objects")
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::piped())
                    .spawn()?;
                if let Some(mut stdin) = child.stdin.take() {
                    use std::io::Write as _;
                    stdin.write_all(&pack_bytes)?;
                }
                let output = child.wait_with_output()?;
                assert!(
                    output.status.success(),
                    "git unpack-objects failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
        let loose = archive_git.join("objects").join(&oid[..2]).join(&oid[2..]);
        assert!(loose.exists(), "expected unpacked loose blob at {loose:?}");
        std::fs::remove_file(&loose)?;
        Ok(())
    }

    struct MultiFixture {
        _dir: tempfile::TempDir,
        data: tempfile::TempDir,
        repo: Repo,
        target: ReviewTarget,
        pairs: Vec<(ObjectId, ObjectId)>,
    }

    fn multi_revision_fixture(revisions: usize) -> eyre::Result<MultiFixture> {
        let dir = testing::committed(&[
            (
                "lib.rs",
                indoc! {"
                    fn alpha() -> u32 {
                        let a = 1;
                        let b = 2;
                        let c = 3;
                        a + b + c
                    }
                "},
            ),
            ("other.rs", "fn other() -> u32 { 0 }\n"),
        ])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        let mut pairs = Vec::with_capacity(revisions);
        for step in 1..=revisions {
            for slot in 0..4 {
                let path = dir.path().join(format!("mod_{slot}.rs"));
                std::fs::write(
                    &path,
                    formatdoc! {"
                        fn f_{slot}_{step}() -> u32 {{
                            let x = {step};
                            let y = {slot};
                            x + y
                        }}
                    "},
                )?;
            }
            if step == revisions {
                std::fs::write(
                    dir.path().join("moved.rs"),
                    indoc! {"
                        fn alpha() -> u32 {
                            let a = 1;
                            let b = 2;
                            let c = 3;
                            a + b + c
                        }
                    "},
                )?;
                std::fs::write(dir.path().join("lib.rs"), "fn replaced() -> u32 { 9 }\n")?;
            }
            testing::git(dir.path(), &["add", "."])?;
            testing::git(dir.path(), &["commit", "-m", &format!("r{step}")])?;
            let head = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
            pairs.push((base.clone(), head));
        }
        let repo = Repo::discover(dir.path())?;
        let data = tempfile::tempdir()?;
        let target = ReviewTarget::Range {
            base: base.as_str().to_owned(),
            head: pairs
                .last()
                .expect("at least one revision")
                .1
                .as_str()
                .to_owned(),
        };
        let review = Review::open(data.path(), repo.clone(), target.clone())?;
        for (base, head) in &pairs {
            review.record_revision(RevisionInput {
                base: base.clone(),
                head: head.clone(),
                target: None,
                merge_bases: Vec::new(),
            })?;
        }
        Ok(MultiFixture {
            _dir: dir,
            data,
            repo,
            target,
            pairs,
        })
    }

    /// A missing blob in revision 2 surfaces only when revision 2 is consumed, after revision 1
    /// completes and publishes, preserving the typed [`Error::MissingObjects`] in both parallel and
    /// inline modes.
    #[test]
    fn later_file_failure_surfaces_only_when_consumed_after_earlier_publishes() -> eyre::Result<()>
    {
        let dir = testing::committed(&[("a.rs", "fn a() -> u32 { 1 }\n")])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;

        std::fs::write(dir.path().join("a.rs"), "fn a() -> u32 { 2 }\n")?;
        testing::git(dir.path(), &["add", "."])?;
        testing::git(dir.path(), &["commit", "-m", "r1"])?;
        let head1 = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;

        std::fs::write(dir.path().join("b.rs"), "fn b() -> u32 { 99 }\n")?;
        testing::git(dir.path(), &["add", "."])?;
        testing::git(dir.path(), &["commit", "-m", "r2"])?;
        let head2 = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        let missing_oid = testing::git(dir.path(), &["rev-parse", "HEAD:b.rs"])?;

        std::fs::write(dir.path().join("c.rs"), "fn c() -> u32 { 3 }\n")?;
        testing::git(dir.path(), &["add", "."])?;
        testing::git(dir.path(), &["commit", "-m", "r3"])?;
        let head3 = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;

        let repo = Repo::discover(dir.path())?;
        let data = tempfile::tempdir()?;
        let target = ReviewTarget::Range {
            base: base.as_str().to_owned(),
            head: head3.as_str().to_owned(),
        };
        let archive = {
            let review = Review::open(data.path(), repo.clone(), target.clone())?;
            for head in [&head1, &head2, &head3] {
                review.record_revision(RevisionInput {
                    base: base.clone(),
                    head: head.clone(),
                    target: None,
                    merge_bases: Vec::new(),
                })?;
            }
            review.dir.archive()
        };
        // Remove the blob while no review has the archive open: Windows cannot delete a mapped pack.
        delete_archive_blob(&archive, &missing_oid)?;

        let review = Review::open(data.path(), repo, target)?;

        let mut tail = LogTail::new(&review.dir);
        let events = tail.poll()?;
        let prefix = tail.prefix();

        for workers in [4, 1] {
            let fresh = Review::open(data.path(), review.repo.clone(), review.target().clone())?;
            clear_analysis_cache(&fresh)?;
            let progress_log = RefCell::new(Vec::new());
            let session = ReplaySession::new(
                fresh.archive.repo().clone(),
                fresh.alignment,
                fresh.memo.evidence_cache(),
            )
            .with_limits(8, SPECULATIVE_BYTE_BUDGET, workers);
            let result = fresh.extend_history_with_session(
                &History::empty(fresh.history_order()),
                HistoryBatch {
                    events: events.clone(),
                    prefix,
                    provisional: None,
                },
                &|step| progress_log.borrow_mut().push(step.replayed),
                Preparation::Synchronous,
                session,
            );
            match result {
                Err(Error::MissingObjects(oids)) => {
                    assert_eq!(
                        oids.iter().map(ObjectId::as_str).collect::<Vec<_>>(),
                        [missing_oid.as_str()]
                    );
                }
                other => panic!(
                    "expected typed MissingObjects for rev 2 (workers={workers}), got {other:?}"
                ),
            }
            assert_eq!(
                *progress_log.borrow(),
                vec![0, 1],
                "rev 1 must complete before rev 2 fails (workers={workers})"
            );
            assert!(
                fresh.dir.analysis(&base, &head1).exists(),
                "rev 1 must publish before rev 2 fails (workers={workers})"
            );
            assert!(
                !fresh.dir.analysis(&base, &head2).exists(),
                "failing rev 2 must not publish (workers={workers})"
            );
        }
        Ok(())
    }

    fn large_files_fixture() -> eyre::Result<MultiFixture> {
        let pad = "x".repeat(4096);
        let make_blob = |tag: usize| -> String {
            use std::fmt::Write as _;
            let mut out = String::with_capacity(260 * 4120);
            for line in 0..256 {
                let _ = writeln!(out, "line_{line:04}_{pad}");
            }
            let _ = writeln!(out, "tail_revision_{tag}_{pad}");
            out
        };
        // Each file is ~1 MiB old + ~1 MiB new => ~8.5 MiB conservative charge (4x text bytes).
        let old_text = make_blob(0);
        let init: Vec<(String, String)> = (0..6)
            .map(|i| (format!("big_{i}.txt"), old_text.clone()))
            .collect();
        let init_refs: Vec<(&str, &str)> = init
            .iter()
            .map(|(name, body)| (name.as_str(), body.as_str()))
            .collect();
        let dir = testing::committed(&init_refs)?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        for i in 0..6 {
            std::fs::write(dir.path().join(format!("big_{i}.txt")), make_blob(i + 1))?;
        }
        testing::git(dir.path(), &["add", "."])?;
        testing::git(dir.path(), &["commit", "-m", "large-edits"])?;
        let head = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        let repo = Repo::discover(dir.path())?;
        let data = tempfile::tempdir()?;
        let target = ReviewTarget::Range {
            base: base.as_str().to_owned(),
            head: head.as_str().to_owned(),
        };
        let review = Review::open(data.path(), repo.clone(), target.clone())?;
        review.record_revision(RevisionInput {
            base: base.clone(),
            head: head.clone(),
            target: None,
            merge_bases: Vec::new(),
        })?;
        Ok(MultiFixture {
            _dir: dir,
            data,
            repo,
            target,
            pairs: vec![(base, head)],
        })
    }

    /// Pre-start charges from known blob sizes strictly bound live bytes and concurrent active
    /// large-file workers, and a single file exceeding the budget still succeeds inline.
    #[test]
    fn charge_bounds_live_bytes_and_concurrency_on_large_files() -> eyre::Result<()> {
        let fixture = large_files_fixture()?;
        let review = Review::open(
            fixture.data.path(),
            fixture.repo.clone(),
            fixture.target.clone(),
        )?;
        clear_analysis_cache(&review)?;

        let mut tail = LogTail::new(&review.dir);
        let events = tail.poll()?;
        let prefix = tail.prefix();

        // Budget of 20 MiB allows at most two ~8.5 MiB file jobs concurrently despite 4 workers.
        let budget_limit = 20 << 20;
        let active_now = Arc::new(AtomicUsize::new(0));
        let active_peak = Arc::new(AtomicUsize::new(0));
        let hook_now = Arc::clone(&active_now);
        let hook_peak = Arc::clone(&active_peak);
        let session = ReplaySession::new(
            review.archive.repo().clone(),
            review.alignment,
            review.memo.evidence_cache(),
        )
        .with_limits(4, budget_limit, 4)
        .with_file_hook(Arc::new(move |_| {
            let now = hook_now.fetch_add(1, Ordering::AcqRel) + 1;
            hook_peak.fetch_max(now, Ordering::AcqRel);
            std::thread::sleep(std::time::Duration::from_millis(20));
            hook_now.fetch_sub(1, Ordering::AcqRel);
        }));
        let budget = session.budget_handle();
        let history = review.extend_history_with_session(
            &History::empty(review.history_order()),
            HistoryBatch {
                events: events.clone(),
                prefix,
                provisional: None,
            },
            &|_| {},
            Preparation::Synchronous,
            session,
        )?;
        assert_eq!(history.revisions().len(), 1);
        assert!(
            budget.peak_bytes() <= budget_limit,
            "live bytes {} exceeded budget {}",
            budget.peak_bytes(),
            budget_limit
        );
        assert!(
            budget.peak_bytes() >= 14 << 20,
            "expected large-file charges to reach >=14 MiB, got {}",
            budget.peak_bytes()
        );
        assert_eq!(budget.live_bytes(), 0, "all charges must release on return");
        assert!(
            active_peak.load(Ordering::Acquire) <= 2,
            "at most 2 large files may run concurrently under 20 MiB cap, saw {}",
            active_peak.load(Ordering::Acquire)
        );

        // Tight budget smaller than a single file (1 MiB): every file falls back inline cleanly.
        let tiny_budget = 1 << 20;
        clear_analysis_cache(&review)?;
        let fresh = Review::open(fixture.data.path(), fixture.repo, fixture.target)?;
        let session = ReplaySession::new(
            fresh.archive.repo().clone(),
            fresh.alignment,
            fresh.memo.evidence_cache(),
        )
        .with_limits(4, tiny_budget, 4);
        let tiny_handle = session.budget_handle();
        let inline = fresh.extend_history_with_session(
            &History::empty(fresh.history_order()),
            HistoryBatch {
                events,
                prefix,
                provisional: None,
            },
            &|_| {},
            Preparation::Synchronous,
            session,
        )?;
        assert_eq!(inline, history);
        assert!(tiny_handle.peak_bytes() <= tiny_budget);
        assert_eq!(tiny_handle.live_bytes(), 0);
        Ok(())
    }

    /// Per-replay Git child counts stay within `W + 3` (counting idle persistent readers, the
    /// persistent `BatchCheck` sizer, and caller-side base-index scans) and reap to zero on
    /// return, isolated per replay instance.
    #[cfg_attr(feature = "libgit2", ignore = "libgit2 starts no processes to count")]
    #[test]
    fn per_replay_git_child_count_respects_cap_and_reaps_on_return() -> eyre::Result<()> {
        let fixture_a = multi_revision_fixture(5)?;
        let fixture_b = multi_revision_fixture(5)?;

        let run_counted = |fixture: &MultiFixture,
                           workers: usize|
         -> eyre::Result<(usize, usize)> {
            let review = Review::open(
                fixture.data.path(),
                fixture.repo.clone(),
                fixture.target.clone(),
            )?;
            clear_analysis_cache(&review)?;
            let mut tail = LogTail::new(&review.dir);
            let events = tail.poll()?;
            let prefix = tail.prefix();
            let counter = ChildCounter::new();
            let tracked_repo = review
                .archive
                .repo()
                .with_child_counter(Arc::clone(&counter));
            let session =
                ReplaySession::new(tracked_repo, review.alignment, review.memo.evidence_cache())
                    .with_limits(8, SPECULATIVE_BYTE_BUDGET, workers);
            let _ = review.extend_history_with_session(
                &History::empty(review.history_order()),
                HistoryBatch {
                    events,
                    prefix,
                    provisional: None,
                },
                &|_| {},
                Preparation::Synchronous,
                session,
            )?;
            Ok((counter.peak(), counter.live()))
        };

        // Run two independent replays concurrently in the same process to prove counter isolation.
        let (res_a, res_b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| run_counted(&fixture_a, 4));
            let b = scope.spawn(|| run_counted(&fixture_b, 2));
            (a.join().expect("thread a"), b.join().expect("thread b"))
        });
        let (peak_a, live_a) = res_a?;
        let (peak_b, live_b) = res_b?;
        assert!(
            peak_a > 0 && peak_a <= ReplaySession::max_git_children(4),
            "4-worker replay peak {peak_a} exceeded cap {}",
            ReplaySession::max_git_children(4)
        );
        assert_eq!(live_a, 0, "4-worker replay leaked {live_a} Git children");
        assert!(
            peak_b > 0 && peak_b <= ReplaySession::max_git_children(2),
            "2-worker replay peak {peak_b} exceeded cap {}",
            ReplaySession::max_git_children(2)
        );
        assert_eq!(live_b, 0, "2-worker replay leaked {live_b} Git children");
        Ok(())
    }

    /// A worker panic in a speculative revision surfaces only on its owning revision after earlier
    /// revisions publish, and discarding a speculative revision with a running job keeps that
    /// job's charge live until the worker finishes.
    #[test]
    fn worker_panic_surfaces_in_order_and_discarded_job_keeps_charge_until_done() -> eyre::Result<()>
    {
        let fixture = multi_revision_fixture(4)?;
        let review = Review::open(
            fixture.data.path(),
            fixture.repo.clone(),
            fixture.target.clone(),
        )?;
        clear_analysis_cache(&review)?;
        let mut tail = LogTail::new(&review.dir);
        let events = tail.poll()?;
        let prefix = tail.prefix();

        // Panic on revision 4's file (`moved.rs`).
        let progress_log = RefCell::new(Vec::new());
        let session = ReplaySession::new(
            review.archive.repo().clone(),
            review.alignment,
            review.memo.evidence_cache(),
        )
        .with_limits(8, SPECULATIVE_BYTE_BUDGET, 4)
        .with_file_hook(Arc::new(|key| {
            if key
                .change()
                .new
                .as_ref()
                .is_some_and(|side| side.path == "moved.rs")
            {
                panic!("simulated worker panic on rev 4");
            }
        }));
        let result = review.extend_history_with_session(
            &History::empty(review.history_order()),
            HistoryBatch {
                events,
                prefix,
                provisional: None,
            },
            &|step| progress_log.borrow_mut().push(step.replayed),
            Preparation::Synchronous,
            session,
        );
        assert!(result.is_err(), "panicking rev 4 must return an error");
        assert_eq!(*progress_log.borrow(), vec![0, 1, 2, 3]);
        for (base, head) in &fixture.pairs[..3] {
            assert!(review.dir.analysis(base, head).exists());
        }
        assert!(
            !review
                .dir
                .analysis(&fixture.pairs[3].0, &fixture.pairs[3].1)
                .exists()
        );

        // Direct test of Finding 9: discarding a running file job keeps its charge live until the
        // worker exits.
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let budget = Budget::new(SPECULATIVE_BYTE_BUDGET);
        let executor = FileExecutor::new(review.archive.repo(), 2).expect("executor");
        let discarded = Arc::new(AtomicBool::new(false));
        let mut git = review.git_session();
        let prepared = prepare_analysis(
            &mut git,
            &fixture.pairs[0].0,
            &fixture.pairs[0].1,
            review.alignment,
        )?;
        let key = prepared.keys()[0].clone();
        let charge = budget.try_reserve(1 << 20).expect("reserve");
        let in_flight = Arc::new(AtomicUsize::new(0));
        let in_flight_guard = InFlightGuard::try_acquire(&in_flight, 2).expect("in-flight slot");
        let (reply, rx) = mpsc::sync_channel(1);
        let s = Arc::clone(&started);
        let r = Arc::clone(&release);
        executor.submit(FileTask {
            key,
            parses: review.memo.evidence_cache().parses(),
            discarded: Arc::clone(&discarded),
            charge,
            in_flight: in_flight_guard,
            reply,
            hook: Some(Arc::new(move |_| {
                s.wait();
                r.wait();
            })),
            retained: None,
        });
        started.wait();
        // Simulate caller skipping the revision (disk hit) while the worker is still computing.
        discarded.store(true, Ordering::Release);
        // ast-grep-ignore: no-explicit-drop
        drop(rx);
        assert_eq!(
            budget.live_bytes(),
            1 << 20,
            "charge must remain live while worker is still running"
        );
        release.wait();
        // Shutting the executor down joins the worker, which drops the result and its charge.
        // ast-grep-ignore: no-explicit-drop
        drop(executor);
        assert_eq!(
            budget.live_bytes(),
            0,
            "charge must release once worker finishes and drops result"
        );
        Ok(())
    }

    /// Parallel lookahead (`16`), per-revision (`1`), and inline (`workers = 1`) all produce the
    /// exact same [`History`].
    #[test]
    fn parallel_lookahead_and_per_revision_match_inline_history() -> eyre::Result<()> {
        let fixture = multi_revision_fixture(6)?;
        let run_mode = |lookahead: usize, workers: usize| -> eyre::Result<History> {
            let review = Review::open(
                fixture.data.path(),
                fixture.repo.clone(),
                fixture.target.clone(),
            )?;
            clear_analysis_cache(&review)?;
            let mut tail = LogTail::new(&review.dir);
            let events = tail.poll()?;
            let prefix = tail.prefix();
            let session = ReplaySession::new(
                review.archive.repo().clone(),
                review.alignment,
                review.memo.evidence_cache(),
            )
            .with_limits(lookahead, SPECULATIVE_BYTE_BUDGET, workers);
            let history = review.extend_history_with_session(
                &History::empty(review.history_order()),
                HistoryBatch {
                    events,
                    prefix,
                    provisional: None,
                },
                &|_| {},
                Preparation::Synchronous,
                session,
            )?;
            Ok(history)
        };
        let inline = run_mode(1, 1)?;
        let per_rev = run_mode(1, 4)?;
        let lookahead = run_mode(16, 4)?;
        assert_eq!(per_rev, inline);
        assert_eq!(lookahead, inline);
        Ok(())
    }

    fn tab_expansion_fixture(revisions: usize) -> eyre::Result<MultiFixture> {
        // Plain-text file (~64 KiB per side): replacing the space before every one-byte token
        // with a tab produces ~65,500 edit records (>2.6 MiB retained) from a ~520 KiB pre-start
        // reservation (>5x expansion).
        let space_line = "a ".repeat(128);
        let tab_line = "a\t".repeat(128);
        let make_side = |use_tabs: bool, tag: usize| -> String {
            use std::fmt::Write as _;
            let row = if use_tabs { &tab_line } else { &space_line };
            let mut out = String::with_capacity(72_000);
            for block in 0..64 {
                for _ in 0..4 {
                    out.push_str(row);
                    out.push('\n');
                }
                let _ = writeln!(out, "anchor_block_{block:02}");
            }
            let _ = writeln!(out, "revision_tag_{tag}");
            out
        };
        let base_body = make_side(false, 0);
        let init: Vec<(String, String)> = (1..=revisions)
            .map(|step| (format!("tab_{step:02}.txt"), base_body.clone()))
            .collect();
        let init_refs: Vec<(&str, &str)> = init
            .iter()
            .map(|(name, body)| (name.as_str(), body.as_str()))
            .collect();
        let dir = testing::committed(&init_refs)?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        let mut pairs = Vec::with_capacity(revisions);
        for step in 1..=revisions {
            std::fs::write(
                dir.path().join(format!("tab_{step:02}.txt")),
                make_side(true, step),
            )?;
            testing::git(dir.path(), &["add", "."])?;
            testing::git(dir.path(), &["commit", "-m", &format!("tab-{step}")])?;
            let head = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
            pairs.push((base.clone(), head));
        }
        let repo = Repo::discover(dir.path())?;
        let data = tempfile::tempdir()?;
        let target = ReviewTarget::Range {
            base: base.as_str().to_owned(),
            head: pairs
                .last()
                .expect("at least one revision")
                .1
                .as_str()
                .to_owned(),
        };
        let review = Review::open(data.path(), repo.clone(), target.clone())?;
        for (base, head) in &pairs {
            review.record_revision(RevisionInput {
                base: base.clone(),
                head: head.clone(),
                target: None,
                merge_bases: Vec::new(),
            })?;
        }
        Ok(MultiFixture {
            _dir: dir,
            data,
            repo,
            target,
            pairs,
        })
    }

    /// Reconciling each file job's charge to actual retained bytes prevents edit-script expansion
    /// (space -> tab before every 1-byte token) across look-ahead revisions from outrunning the
    /// stated bound `budget + max_workers * one_job_worst_retained_bytes`.
    #[test]
    fn reconciled_budget_bounds_retained_bytes_on_expanding_edit_scripts() -> eyre::Result<()> {
        let revisions = 8;
        let workers = 2;
        let budget_limit = 4 << 20;
        let fixture = tab_expansion_fixture(revisions)?;
        let review = Review::open(
            fixture.data.path(),
            fixture.repo.clone(),
            fixture.target.clone(),
        )?;
        clear_analysis_cache(&review)?;

        // Measure one file's pre-start estimate vs actual retained `CachedFile` bytes directly.
        let actual_one_file = {
            let mut git = review.git_session();
            let sample_prepared = prepare_analysis(
                &mut git,
                &fixture.pairs[0].0,
                &fixture.pairs[0].1,
                review.alignment,
            )?;
            let sample_key = sample_prepared.keys()[0].clone();
            let mut check = LazyBatchCheck::new(review.archive.repo());
            let oids: Vec<&ObjectId> = [&sample_key.change().old, &sample_key.change().new]
                .into_iter()
                .flatten()
                .map(|side| &side.oid)
                .collect();
            let sizes = check.blob_sizes(&oids);
            let prestart_bytes = file_job_charge(&sample_key, &sizes);
            let sample_file = compute_file_with(&sample_key, git.blobs(), None, false)?;
            let actual_one_file = file_entry_bytes(&sample_key, &sample_file);
            assert!(
                actual_one_file > prestart_bytes * 4,
                "expected tab fixture to expand >4x past pre-start estimate ({prestart_bytes} -> {actual_one_file})"
            );
            actual_one_file
        };

        let mut tail = LogTail::new(&review.dir);
        let events = tail.poll()?;
        let prefix = tail.prefix();
        let retained = RetainedTracker::new();
        let session = ReplaySession::new(
            review.archive.repo().clone(),
            review.alignment,
            review.memo.evidence_cache(),
        )
        .with_limits(revisions, budget_limit, workers)
        .with_retained_tracker(Arc::clone(&retained))
        .with_file_hook(Arc::new(|key| {
            // Delay the first revision briefly so workers race ahead into look-ahead revisions.
            if key
                .change()
                .new
                .as_ref()
                .is_some_and(|side| side.path == "tab_01.txt")
            {
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
        }));
        let budget = session.budget_handle();
        let history = review.extend_history_with_session(
            &History::empty(review.history_order()),
            HistoryBatch {
                events,
                prefix,
                provisional: None,
            },
            &|_| {},
            Preparation::Synchronous,
            session,
        )?;
        assert_eq!(history.revisions().len(), revisions);

        // Actual retained result bytes (measured directly from results, independent of the
        // budget ledger) must satisfy the stated bound `budget + max_workers * actual_one_file`
        // and stay strictly below what an unthrottled 8-revision look-ahead would retain.
        let stated_bound = budget_limit + workers * actual_one_file;
        let peak_retained = retained.peak();
        assert!(
            peak_retained > 0 && peak_retained <= stated_bound,
            "actual retained bytes {peak_retained} exceeded stated bound {stated_bound} (budget={budget_limit}, workers={workers}, one_file={actual_one_file})"
        );
        assert!(
            peak_retained < 5 * actual_one_file,
            "reconciled budget must halt look-ahead well below all {revisions} revisions ({peak_retained} vs {})",
            revisions * actual_one_file
        );
        assert_eq!(retained.live(), 0);
        assert_eq!(budget.live_bytes(), 0);
        Ok(())
    }

    fn large_attr_fixture() -> eyre::Result<MultiFixture> {
        let dir = testing::committed(&[("base.rs", "fn base() -> u32 { 0 }\n")])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        let mut pairs = Vec::with_capacity(4);

        // r0 and r1: ordinary revisions well below the 4 KiB attribute stdout cap.
        for step in 0..2 {
            std::fs::write(
                dir.path().join(format!("s{step}_a.rs")),
                format!("fn s{step}_a() -> u32 {{ {step} }}\n"),
            )?;
            std::fs::write(
                dir.path().join(format!("s{step}_b.rs")),
                format!("fn s{step}_b() -> u32 {{ {step} }}\n"),
            )?;
            testing::git(dir.path(), &["add", "."])?;
            testing::git(dir.path(), &["commit", "-m", &format!("r{step}")])?;
            let head = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
            pairs.push((base.clone(), head));
        }

        // r2: custom ~1,800-byte `diff` attribute repeated across 4 paths (>7 KiB stdout),
        // exceeding the 4 KiB speculative cap, alongside a real `linguist-generated=true` entry.
        let long_diff = "v".repeat(1800);
        std::fs::write(
            dir.path().join(".gitattributes"),
            formatdoc! {"
                *.rs diff={long_diff}
                gen_0.rs linguist-generated=true
            "},
        )?;
        for idx in 0..4 {
            let name = if idx == 0 {
                "gen_0.rs".to_owned()
            } else {
                format!("attr_{idx}.rs")
            };
            std::fs::write(
                dir.path().join(name),
                format!("fn attr_{idx}() -> u32 {{ {idx} }}\n"),
            )?;
        }
        testing::git(dir.path(), &["add", "."])?;
        testing::git(dir.path(), &["commit", "-m", "r2-large-attrs"])?;
        let head2 = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        pairs.push((base.clone(), head2));

        // r3: trims `.gitattributes` back below the cap so speculative preparation resumes cleanly
        // after r2 is prepared at the front.
        std::fs::write(
            dir.path().join(".gitattributes"),
            "gen_0.rs linguist-generated=true\n",
        )?;
        std::fs::write(dir.path().join("tail.rs"), "fn tail() -> u32 { 3 }\n")?;
        testing::git(dir.path(), &["add", "."])?;
        testing::git(dir.path(), &["commit", "-m", "r3-tail"])?;
        let head3 = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        pairs.push((base.clone(), head3));

        let repo = Repo::discover(dir.path())?;
        let data = tempfile::tempdir()?;
        let target = ReviewTarget::Range {
            base: base.as_str().to_owned(),
            head: pairs[3].1.as_str().to_owned(),
        };
        let review = Review::open(data.path(), repo.clone(), target.clone())?;
        for (pair_base, pair_head) in &pairs {
            review.record_revision(RevisionInput {
                base: pair_base.clone(),
                head: pair_head.clone(),
                target: None,
                merge_bases: Vec::new(),
            })?;
        }
        Ok(MultiFixture {
            _dir: dir,
            data,
            repo,
            target,
            pairs,
        })
    }

    /// A later revision whose speculative `git check-attr` output exceeds the stdout cap is
    /// deferred (releasing its reservation, restoring its diff, and reaping the killed Git child),
    /// then prepared normally at the front with results identical to serial replay.
    #[test]
    fn speculative_check_attr_overflow_defers_to_front_with_identical_result() -> eyre::Result<()> {
        let fixture = large_attr_fixture()?;
        let review = Review::open(
            fixture.data.path(),
            fixture.repo.clone(),
            fixture.target.clone(),
        )?;
        let mut tail = LogTail::new(&review.dir);
        let events = tail.poll()?;
        let prefix = tail.prefix();

        // Serial baseline (no lookahead, 1 worker).
        let serial_review = Review::open(
            fixture.data.path(),
            fixture.repo.clone(),
            fixture.target.clone(),
        )?;
        clear_analysis_cache(&serial_review)?;
        let serial_session = ReplaySession::new(
            serial_review.archive.repo().clone(),
            serial_review.alignment,
            serial_review.memo.evidence_cache(),
        )
        .with_limits(1, SPECULATIVE_BYTE_BUDGET, 1);
        let serial = serial_review.extend_history_with_session(
            &History::empty(serial_review.history_order()),
            HistoryBatch {
                events: events.clone(),
                prefix,
                provisional: None,
            },
            &|_| {},
            Preparation::Synchronous,
            serial_session,
        )?;

        // Parallel lookahead with a 4 KiB speculative `check-attr` cap.
        let parallel_review = Review::open(fixture.data.path(), fixture.repo, fixture.target)?;
        clear_analysis_cache(&parallel_review)?;
        let counter = ChildCounter::new();
        let tracked_repo = parallel_review
            .archive
            .repo()
            .with_child_counter(Arc::clone(&counter));
        let deferred = Arc::new(Mutex::new(Vec::new()));
        let parallel_session = ReplaySession::new(
            tracked_repo,
            parallel_review.alignment,
            parallel_review.memo.evidence_cache(),
        )
        .with_limits(8, SPECULATIVE_BYTE_BUDGET, 4)
        .with_attr_stdout_limit(4096, Arc::clone(&deferred));
        let budget = parallel_session.budget_handle();
        let parallel = parallel_review.extend_history_with_session(
            &History::empty(parallel_review.history_order()),
            HistoryBatch {
                events,
                prefix,
                provisional: None,
            },
            &|_| {},
            Preparation::Synchronous,
            parallel_session,
        )?;

        assert_eq!(parallel, serial);
        let deferred_revs = deferred.lock().clone();
        assert_eq!(
            deferred_revs,
            vec![2],
            "only r2 exceeds the 4 KiB attribute stdout cap and must defer once to the front"
        );
        let rev2_view = parallel.view(parallel.revisions()[2].number)?;
        let rev2_gen = rev2_view
            .files()
            .into_iter()
            .find(|file| file.path == "gen_0.rs")
            .expect("gen_0.rs present in rev 2");
        assert_eq!(
            rev2_gen.change.noise,
            Some(crate::analysis::NoiseCategory::Generated),
            "front preparation must preserve linguist-generated attribute on deferred revision"
        );
        assert_eq!(budget.live_bytes(), 0);
        assert!(
            counter.peak() <= ReplaySession::max_git_children(4),
            "git child peak {} exceeded cap {}",
            counter.peak(),
            ReplaySession::max_git_children(4)
        );
        assert_eq!(counter.live(), 0, "killed check-attr child must be reaped");
        Ok(())
    }
}
