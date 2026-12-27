//! Watching a working tree for the changes a working-tree capture would record, so a review of
//! the working tree follows the disk.
//!
//! A change counts when it could change what a capture records or compares with: a file
//! created, written, removed, renamed or given other permissions where git does not ignore it;
//! the worktree's `index` or `HEAD` rewritten; git starting or finishing an operation that keeps
//! a capture waiting, such as a merge or a rebase; and a branch or remote-tracking ref moving,
//! made, renamed or removed, loose or in `packed-refs`, which a branch switch, a commit, a push
//! and a fetch all do.
//! A directory's own times and permissions never count, since git records neither.
//! Reads never count, so a capture, which reads the files it hashes and writes only into the
//! review's archive, never wakes the watch.
//! The git directory's other files never count either, such as refs under `refs/code-review/`
//! that earlier versions pinned captures with.
//!
//! On Linux and the BSDs every directory git does not ignore gets a watch of its own, found by
//! walking the tree level by level and asking git about each level's directories: a recursive
//! watch would also watch `target/` and `node_modules/`, a hundred thousand directories in a
//! large repository, and every write a build makes there.
//! On macOS and Windows one watch covers the whole tree at the cost of a handle, so events in
//! ignored directories arrive and git's rules filter them out instead.
//!
//! What a watch can miss (a ref moving without the index changing, a submodule's commit, events
//! dropped by the system) is caught by the periodic capture of whoever waits.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use notify::event::{
    AccessKind, AccessMode, CreateKind, EventKind, ModifyKind, RemoveKind, RenameMode,
};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher as _};
use parking_lot::Mutex;
use review_core::git::{IgnoreRules, Ignores};

/// How long the working tree must stay quiet before a burst of changes counts as one.
const QUIET: Duration = Duration::from_millis(150);

/// How long continuous writes run before emitting a bounded checkpoint, so a long-running
/// formatter publishes progress without starving the view or thrashing discarded captures.
const CHECKPOINT: Duration = Duration::from_secs(2);

/// Whether this platform watches every directory on its own; see the module documentation.
const PER_DIRECTORY: bool = !cfg!(any(target_os = "macos", windows));

/// Why a working tree cannot be watched.
#[derive(Debug, thiserror::Error)]
pub enum WatchError {
    /// The repository has no working tree.
    #[error("the repository has no working tree to watch")]
    NoWorkTree,
    /// The working tree or the git directory cannot be resolved.
    #[error("cannot resolve {path}")]
    Resolve {
        /// The directory.
        path: PathBuf,
        /// The cause.
        #[source]
        source: std::io::Error,
    },
    /// The system refused a watch, such as when its limit on watches is reached.
    #[error("cannot watch the working tree")]
    Notify(#[from] notify::Error),
    /// Git could not say which directories it ignores.
    #[error("cannot ask git which directories it ignores")]
    Git(#[from] review_core::Error),
}

/// What [`Waiter::wait`] saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Waited {
    /// A burst of changes started with something a capture would record: a capture taken
    /// meanwhile may have caught it half-made. [`Self::Changed`] follows once the burst
    /// settles, or [`Self::Checkpoint`] while continuous writes keep running.
    Stirred,
    /// Continuous writes lasted past [`CHECKPOINT`] without going quiet, so a bounded checkpoint
    /// capture may publish progress while the view stays marked updating.
    Checkpoint,
    /// A burst of changes settled, having changed something a capture would record.
    Changed,
    /// The [`Watch`] was dropped, so nothing will change any more.
    Closed,
}

/// How gathering the rest of an active burst ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BurstEnd {
    /// No event arrived for a full [`QUIET`] window.
    Settled,
    /// Continuous events reached [`CHECKPOINT`] without going quiet.
    Checkpoint,
    /// The [`Watch`] was dropped.
    Closed,
}

/// The clock a wait reads and how it receives the next event, so tests can script both.
trait WaitTiming {
    fn now(&self) -> Instant;

    fn recv_timeout(
        &mut self,
        events: &Receiver<notify::Result<Event>>,
        timeout: Duration,
    ) -> Result<notify::Result<Event>, RecvTimeoutError>;
}

/// The real clock and the watcher's own channel.
struct SystemTiming;

impl WaitTiming for SystemTiming {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn recv_timeout(
        &mut self,
        events: &Receiver<notify::Result<Event>>,
        timeout: Duration,
    ) -> Result<notify::Result<Event>, RecvTimeoutError> {
        events.recv_timeout(timeout)
    }
}

/// The watch on a working tree; dropping it stops watching and ends the [`Waiter`]'s wait.
pub struct Watch {
    shared: Arc<Shared>,
}

/// Waits for the changes a [`Watch`] sees, on a thread that may block for as long as the app
/// runs; it holds the watch only weakly, so it never keeps it alive.
pub struct Waiter {
    events: Receiver<notify::Result<Event>>,
    shared: Weak<Shared>,
    places: Places,
    /// What git ignores in the working tree.
    rules: IgnoreRules,
    /// The rules as last read, until the index or a `.gitignore` changes: reading them copies
    /// the index and looks up every object it names, which a file written all the time, such as
    /// a log, would ask for with each write.
    ignores: Option<Ignores>,
    /// Why the watch may have missed changes since the last wait, such as a refused watch.
    problem: Option<String>,
    /// The branches and remote-tracking branches `packed-refs` held when last read, so a
    /// rewrite that only packs or drops the refs of `refs/code-review/` does not count.
    packed: Vec<String>,
    /// When the burst that [`Waited::Stirred`] reported started, until it settles.
    stirred: Option<Instant>,
}

/// What the watch and its waiter share.
struct Shared {
    watcher: Mutex<RecommendedWatcher>,
    /// Whether a directory or ref directory could not be watched since the watch started, so
    /// a change there goes unseen.
    incomplete: AtomicBool,
    directories: Mutex<Directories>,
    places: Places,
    /// What git ignores in the working tree.
    rules: IgnoreRules,
}

/// The working tree's directories to watch, on a platform that watches each on its own.
#[derive(Default)]
struct Directories {
    watched: HashSet<PathBuf>,
    /// Those the user may not read, until they open up.
    /// Git may still see a tracked file in one change.
    refused: HashSet<PathBuf>,
}

impl Directories {
    /// Watches `path`, whether it is watched already or not; one removed since it was found has
    /// nothing left to watch.
    fn watch(&mut self, watcher: &mut RecommendedWatcher, path: PathBuf) -> Result<(), WatchError> {
        self.watched.remove(&path);
        self.refused.remove(&path);
        let Err(err) = watcher.watch(&path, RecursiveMode::NonRecursive) else {
            self.watched.insert(path);
            return Ok(());
        };
        match &err.kind {
            notify::ErrorKind::PathNotFound => Ok(()),
            notify::ErrorKind::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied => {
                self.refused.insert(path);
                Ok(())
            }
            _ => Err(err.into()),
        }
    }

    /// Forgets the directories at and under the paths `gone`, whose watches the system dropped.
    fn forget(&mut self, gone: &[PathBuf]) {
        let stays = |directory: &PathBuf| !gone.iter().any(|path| directory.starts_with(path));
        self.watched.retain(stays);
        self.refused.retain(stays);
    }
}

/// Where the working tree and the git directories are, in the spelling the watches report.
#[derive(Clone)]
struct Places {
    work_tree: PathBuf,
    /// The worktree's own git directory, with its `HEAD` and `index`.
    git_dir: PathBuf,
    /// The git directory every worktree of the clone shares, with the refs; the same as
    /// `git_dir` for a clone's main worktree.
    common_dir: PathBuf,
}

/// The files in a worktree's git directory whose coming or going starts or ends an operation
/// that keeps a capture waiting; see [`review_core::Repo::busy`].
const BUSY_MARKERS: [&str; 6] = [
    "rebase-merge",
    "rebase-apply",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
];

/// The directories of refs a capture reads, under the common git directory: branches and
/// remote-tracking branches.
const REF_DIRECTORIES: [&str; 2] = ["refs/heads", "refs/remotes"];

impl Watch {
    /// Starts watching the working tree `rules` judge, and returns the watch with the waiter
    /// that waits on it.
    ///
    /// Changes start counting once this returns, so a capture taken afterwards misses nothing.
    ///
    /// # Errors
    ///
    /// Returns an error for a repository without a working tree, when the system refuses a
    /// watch, and when git cannot say which directories it ignores.
    pub fn start(rules: IgnoreRules) -> Result<(Self, Waiter), WatchError> {
        let repo = rules.repo();
        let work_tree = repo.work_tree().ok_or(WatchError::NoWorkTree)?;
        let places = Places {
            work_tree: spelled(work_tree)?,
            git_dir: spelled(repo.git_dir())?,
            common_dir: spelled(repo.common_dir())?,
        };
        let (sender, events) = channel();
        let watcher = notify::recommended_watcher(forward(sender))?;
        let shared = Arc::new(Shared {
            watcher: Mutex::new(watcher),
            incomplete: AtomicBool::new(false),
            directories: Mutex::default(),
            places: places.clone(),
            rules: rules.clone(),
        });
        shared.watch_all()?;
        let waiter = Waiter {
            packed: packed_refs(&places.common_dir),
            events,
            shared: Arc::downgrade(&shared),
            places,
            rules,
            ignores: None,
            problem: None,
            stirred: None,
        };
        Ok((Self { shared }, waiter))
    }

    /// Walks the working tree again and watches the directories git does not ignore now, and
    /// no others, catching what events can miss: a directory made while events were dropped, or
    /// one a changed ignore rule now includes.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot say which directories it ignores or a watch is refused.
    pub fn rewalk(&self) -> Result<(), WatchError> {
        self.shared
            .rewalk()
            .inspect_err(|_| self.shared.incomplete.store(true, Ordering::Relaxed))
    }

    /// Whether every directory the watch should cover is watched: while the user may not read
    /// one, and once one could not be watched for another reason, such as the system's limit on
    /// watches, a change there goes unseen, and a caller cannot rely on the watch to tell it
    /// about every change.
    #[must_use]
    pub fn covers_all(&self) -> bool {
        !self.shared.incomplete.load(Ordering::Relaxed)
            && self.shared.directories.lock().refused.is_empty()
    }
}

impl Waiter {
    /// Blocks until something a capture would record may have changed, or until the [`Watch`]
    /// is dropped.
    ///
    /// A burst of changes reports [`Waited::Stirred`] as soon as its first change that counts
    /// arrives, [`Waited::Checkpoint`] periodically while writes keep going without going quiet,
    /// and [`Waited::Changed`] once the burst settles.
    /// Events are judged as they arrive, each batch already queued at once.
    pub fn wait(&mut self) -> Waited {
        self.wait_until(None).unwrap_or(Waited::Closed)
    }

    /// Does what [`Self::wait`] does, giving up with `None` after `timeout`.
    pub fn wait_for(&mut self, timeout: Duration) -> Option<Waited> {
        self.wait_until(Some(Instant::now() + timeout))
    }

    /// Takes why the watch may have missed changes, which the caller reports once and makes up
    /// for with captures of its own.
    pub fn take_problem(&mut self) -> Option<String> {
        self.problem.take()
    }

    fn wait_until(&mut self, deadline: Option<Instant>) -> Option<Waited> {
        self.wait_with_timing(deadline, &mut SystemTiming)
    }

    fn wait_with_timing(
        &mut self,
        deadline: Option<Instant>,
        timing: &mut impl WaitTiming,
    ) -> Option<Waited> {
        // The rest of a burst that stirred: it counts whatever else it holds, and what that
        // made, such as directories, is watched.
        if let Some(started) = self.stirred.take() {
            let mut rest = Vec::new();
            let outcome = self.gather(started, &mut rest, timing);
            if outcome == BurstEnd::Closed {
                return Some(Waited::Closed);
            }
            self.counts(rest);
            return Some(match outcome {
                BurstEnd::Settled => Waited::Changed,
                BurstEnd::Checkpoint => {
                    self.stirred = Some(timing.now());
                    Waited::Checkpoint
                }
                BurstEnd::Closed => Waited::Closed,
            });
        }
        loop {
            let first = match deadline {
                None => match self.events.recv() {
                    Ok(event) => event,
                    Err(_) => return Some(Waited::Closed),
                },
                Some(deadline) => {
                    let timeout = deadline.saturating_duration_since(timing.now());
                    match timing.recv_timeout(&self.events, timeout) {
                        Ok(event) => event,
                        Err(RecvTimeoutError::Timeout) => return None,
                        Err(RecvTimeoutError::Disconnected) => return Some(Waited::Closed),
                    }
                }
            };
            let started = timing.now();
            let mut batch = vec![first];
            loop {
                batch.extend(self.events.try_iter());
                if self.counts(std::mem::take(&mut batch)) {
                    self.stirred = Some(started);
                    return Some(Waited::Stirred);
                }
                if !self.gather_one(started, &mut batch, timing) {
                    return Some(Waited::Closed);
                }
                // The burst settled without a change that counts.
                if batch.is_empty() {
                    break;
                }
            }
        }
    }

    /// Gathers the events of the burst that `started` into `events` until the working tree stays
    /// quiet for [`QUIET`], continuous writes reach [`CHECKPOINT`], or the watch closes.
    fn gather(
        &self,
        started: Instant,
        events: &mut Vec<notify::Result<Event>>,
        timing: &mut impl WaitTiming,
    ) -> BurstEnd {
        loop {
            let until_checkpoint = CHECKPOINT.saturating_sub(timing.now().duration_since(started));
            if until_checkpoint.is_zero() {
                events.extend(self.events.try_iter());
                return BurstEnd::Checkpoint;
            }
            let wait = until_checkpoint.min(QUIET);
            match timing.recv_timeout(&self.events, wait) {
                Ok(event) => {
                    events.push(event);
                    events.extend(self.events.try_iter());
                }
                Err(RecvTimeoutError::Timeout) => {
                    if wait == QUIET {
                        return BurstEnd::Settled;
                    }
                    if timing.now().duration_since(started) >= CHECKPOINT {
                        return BurstEnd::Checkpoint;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return BurstEnd::Closed,
            }
        }
    }

    /// Waits for the next event of an uncounted burst that `started`, adding it to `events`, and
    /// adds nothing once the burst settled; returns false once the watch is gone.
    fn gather_one(
        &self,
        started: Instant,
        events: &mut Vec<notify::Result<Event>>,
        timing: &mut impl WaitTiming,
    ) -> bool {
        let left = CHECKPOINT
            .saturating_sub(timing.now().duration_since(started))
            .min(QUIET);
        if left.is_zero() {
            return true;
        }
        match timing.recv_timeout(&self.events, left) {
            Ok(event) => events.push(event),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return false,
        }
        true
    }

    /// Whether a burst of events changed anything a capture records; watches the directories
    /// it made along the way.
    fn counts(&mut self, burst: Vec<notify::Result<Event>>) -> bool {
        let mut counts = false;
        let mut index = false;
        let mut rewalk = false;
        let mut paths: Vec<String> = Vec::new();
        let mut made: Vec<String> = Vec::new();
        let mut gone: Vec<PathBuf> = Vec::new();
        let mut refs_made: Vec<PathBuf> = Vec::new();
        for event in burst {
            let event = match event {
                Ok(event) => event,
                Err(err) => {
                    self.problem = Some(err.to_string());
                    counts = true;
                    rewalk = true;
                    continue;
                }
            };
            if event.need_rescan() || event.paths.is_empty() {
                counts = true;
                rewalk = true;
                continue;
            }
            for path in &event.paths {
                match self.places.classify(path) {
                    Place::WorkTree(relative) => {
                        // A directory removed or moved away loses its watch; one made at its
                        // path later needs a new one.
                        if matches!(
                            event.kind,
                            EventKind::Remove(_)
                                | EventKind::Modify(ModifyKind::Name(
                                    RenameMode::From | RenameMode::Any
                                ))
                        ) {
                            gone.push(path.clone());
                        }
                        if self.only_touched(event.kind, path) {
                            continue;
                        }
                        if relative.rsplit('/').next() == Some(".gitignore") {
                            counts = true;
                            rewalk = true;
                        }
                        // A directory is asked about as `dir/`, so rules for directories apply.
                        if is_directory(event.kind, path) {
                            made.push(relative.clone());
                            paths.push(format!("{relative}/"));
                        } else {
                            paths.push(relative);
                        }
                    }
                    place => {
                        index |= matches!(place, Place::GitInput);
                        counts |= self.git_counts(&place, event.kind, path, &mut refs_made);
                    }
                }
            }
        }
        if index || rewalk {
            self.ignores = None;
        }
        if !paths.is_empty() {
            match self.ignored(&paths) {
                Ok(ignored) => {
                    counts |= paths.iter().any(|path| !ignored.contains(path));
                    made.retain(|directory| !ignored.contains(&format!("{directory}/")));
                }
                // A path git cannot judge, such as one inside a submodule, counts.
                Err(_) => counts = true,
            }
        }
        // A ref directory made since the watch started, such as `refs/remotes` on the first
        // fetch, is watched from now on; one made under a watched one already is.
        if let Some(shared) = self.shared.upgrade()
            && let Err(err) = refs_made
                .iter()
                .try_for_each(|directory| shared.watch_refs_at(directory))
        {
            self.problem = Some(format!("{err}: {}", causes(&err)));
            counts = true;
            if let Some(shared) = self.shared.upgrade() {
                shared.incomplete.store(true, Ordering::Relaxed);
            }
        }
        if PER_DIRECTORY && let Some(shared) = self.shared.upgrade() {
            shared.directories.lock().forget(&gone);
            let watched = if rewalk {
                shared.rewalk()
            } else {
                made.iter()
                    .filter(|directory| {
                        is_plain_directory(&shared.places.work_tree.join(directory))
                    })
                    .try_for_each(|directory| shared.watch_under(directory))
            };
            if let Err(err) = watched {
                self.problem = Some(format!("{err}: {}", causes(&err)));
                counts = true;
                shared.incomplete.store(true, Ordering::Relaxed);
            }
        }
        counts
    }
}

impl Waiter {
    /// Whether an event at `path` is about nothing but a directory's times or permissions, which
    /// git records none of: an entry made in or removed from a directory has an event of its
    /// own, and Windows reports a directory's new modification time, at times seconds late.
    ///
    /// Where a watch was refused at or under the directory, its new permissions may allow it.
    fn only_touched(&self, kind: EventKind, path: &Path) -> bool {
        let refused = |shared: Arc<Shared>| {
            let directories = shared.directories.lock();
            directories
                .refused
                .iter()
                .any(|refused| refused.starts_with(path))
        };
        matches!(kind, EventKind::Modify(kind) if !matches!(kind, ModifyKind::Name(_)))
            && is_plain_directory(path)
            && !self.shared.upgrade().is_some_and(refused)
    }

    /// Returns those of `paths` that git ignores, by the rules as last read.
    fn ignored(&mut self, paths: &[String]) -> Result<HashSet<String>, review_core::Error> {
        let rules = match &mut self.ignores {
            Some(rules) => rules,
            unread => unread.insert(self.rules.read()?),
        };
        rules.ignored(paths.iter().map(String::as_str))
    }

    /// Whether an event at `path` in a git directory, at `place`, changed what a capture
    /// records or compares with; a ref directory it made joins `refs_made`.
    fn git_counts(
        &mut self,
        place: &Place,
        kind: EventKind,
        path: &Path,
        refs_made: &mut Vec<PathBuf>,
    ) -> bool {
        match place {
            Place::GitInput => true,
            // Every git command that reads the index takes its lock; only one that goes away
            // can end a wait for it, and one that becomes the index rewrites the index, which
            // counts on its own.
            Place::IndexLock => matches!(
                kind,
                EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
            ),
            Place::Ref => {
                if matches!(kind, EventKind::Create(_)) && is_plain_directory(path) {
                    refs_made.push(path.to_path_buf());
                }
                true
            }
            Place::PackedRefs => {
                let packed = packed_refs(&self.places.common_dir);
                let changed = packed != self.packed;
                self.packed = packed;
                changed
            }
            Place::WorkTree(_) | Place::Elsewhere => false,
        }
    }
}

impl Shared {
    /// Registers the first watches.
    fn watch_all(&self) -> Result<(), WatchError> {
        let places = &self.places;
        {
            let mut watcher = self.watcher.lock();
            // On its own on every platform, so that a tree nobody can watch fails the start.
            let mode = if PER_DIRECTORY {
                RecursiveMode::NonRecursive
            } else {
                RecursiveMode::Recursive
            };
            watcher.watch(&places.work_tree, mode)?;
            // Inside the working tree, a recursive watch covers the git directory already.
            if PER_DIRECTORY || !places.git_dir.starts_with(&places.work_tree) {
                watcher.watch(&places.git_dir, RecursiveMode::NonRecursive)?;
            }
            if places.common_dir != places.git_dir
                && (PER_DIRECTORY || !places.common_dir.starts_with(&places.work_tree))
            {
                watcher.watch(&places.common_dir, RecursiveMode::NonRecursive)?;
            }
            // `refs` itself, so a ref directory made later is seen and watched then.
            watcher.watch(&places.common_dir.join("refs"), RecursiveMode::NonRecursive)?;
        }
        for directory in REF_DIRECTORIES {
            let path = places.common_dir.join(directory);
            if path.is_dir() {
                self.watch_refs_at(&path)?;
            }
        }
        if PER_DIRECTORY {
            self.watch_under("")?;
        }
        Ok(())
    }

    /// Watches the ref directory `path` and every directory under it, when it is one of
    /// [`REF_DIRECTORIES`]; the watch follows the directories made in it later.
    fn watch_refs_at(&self, path: &Path) -> Result<(), WatchError> {
        let watched = REF_DIRECTORIES
            .iter()
            .any(|directory| path == self.places.common_dir.join(directory));
        if !watched {
            return Ok(());
        }
        match self.watcher.lock().watch(path, RecursiveMode::Recursive) {
            Ok(()) => Ok(()),
            // Removed again since it was made.
            Err(err) if matches!(err.kind, notify::ErrorKind::PathNotFound) => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    /// Watches `directory`, relative to the working tree (empty for its root), and every
    /// directory under it that git does not ignore.
    fn watch_under(&self, directory: &str) -> Result<(), WatchError> {
        let found = walk(&self.rules, &self.places.work_tree, directory)?;
        let mut watcher = self.watcher.lock();
        let mut directories = self.directories.lock();
        for path in found {
            if !directories.watched.contains(&path) {
                directories.watch(&mut watcher, path)?;
            }
        }
        Ok(())
    }

    /// See [`Watch::rewalk`].
    ///
    /// Every directory found is watched again, not only those missing from the set: one
    /// removed and made again at the same path while its events were lost is a new directory
    /// the old watch does not cover.
    fn rewalk(&self) -> Result<(), WatchError> {
        if !PER_DIRECTORY {
            return Ok(());
        }
        let found: HashSet<PathBuf> = walk(&self.rules, &self.places.work_tree, "")?
            .into_iter()
            .collect();
        let mut watcher = self.watcher.lock();
        let mut directories = self.directories.lock();
        directories.refused.clear();
        for gone in directories
            .watched
            .difference(&found)
            .cloned()
            .collect::<Vec<_>>()
        {
            // The system dropped the watch of a removed directory already.
            watcher.unwatch(&gone).ok();
            directories.watched.remove(&gone);
        }
        for path in found {
            directories.watch(&mut watcher, path)?;
        }
        Ok(())
    }
}

/// Where an event's path is.
enum Place {
    /// The git directory's `index` or `HEAD`, which a capture reads, or a marker of an
    /// operation that keeps a capture waiting.
    GitInput,
    /// The worktree's `index.lock`.
    IndexLock,
    /// A branch or remote-tracking ref, or a directory of them.
    Ref,
    /// The common git directory's `packed-refs`, or its lock.
    PackedRefs,
    /// A path of the working tree, relative to it with `/` between components.
    WorkTree(String),
    /// Anywhere else: the git directory's other files, a nested repository's own git
    /// directory, or outside both.
    Elsewhere,
}

impl Places {
    fn classify(&self, path: &Path) -> Place {
        if let Ok(inside) = path.strip_prefix(&self.common_dir) {
            if REF_DIRECTORIES
                .iter()
                .any(|directory| inside.starts_with(directory))
            {
                return Place::Ref;
            }
            // Any other ref, such as the pins under `refs/code-review`.
            if inside.starts_with("refs") {
                return Place::Elsewhere;
            }
            if inside == Path::new("packed-refs") || inside == Path::new("packed-refs.lock") {
                return Place::PackedRefs;
            }
        }
        if let Ok(inside) = path.strip_prefix(&self.git_dir) {
            if inside == Path::new("index.lock") {
                return Place::IndexLock;
            }
            let input = inside == Path::new("index")
                || inside == Path::new("HEAD")
                || BUSY_MARKERS
                    .iter()
                    .any(|marker| inside == Path::new(marker));
            return if input {
                Place::GitInput
            } else {
                Place::Elsewhere
            };
        }
        if path.starts_with(&self.common_dir) {
            return Place::Elsewhere;
        }
        let Ok(relative) = path.strip_prefix(&self.work_tree) else {
            return Place::Elsewhere;
        };
        let mut parts = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(part) if part == ".git" => return Place::Elsewhere,
                Component::Normal(part) => parts.push(part.to_string_lossy()),
                _ => return Place::Elsewhere,
            }
        }
        if parts.is_empty() {
            return Place::Elsewhere;
        }
        Place::WorkTree(parts.join("/"))
    }
}

/// The branches and remote-tracking branches `packed-refs` in `common_dir` holds, with their
/// targets, as its lines; none when it cannot be read.
fn packed_refs(common_dir: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(common_dir.join("packed-refs")) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| {
            line.split_once(' ').is_some_and(|(_, name)| {
                REF_DIRECTORIES
                    .iter()
                    .any(|directory| name.starts_with(&format!("{directory}/")))
            })
        })
        .map(str::to_owned)
        .collect()
}

/// The event handler: drops what only reads, and forwards the rest to the waiter.
fn forward(sender: Sender<notify::Result<Event>>) -> impl Fn(notify::Result<Event>) + Send {
    move |event| {
        if let Ok(event) = &event
            && matches!(event.kind, EventKind::Access(access) if access != AccessKind::Close(AccessMode::Write))
        {
            return;
        }
        // The waiter is gone once the watch is no longer waited on.
        sender.send(event).ok();
    }
}

/// Whether the event is about a directory that exists now: one made, moved in or opened up.
fn is_directory(kind: EventKind, path: &Path) -> bool {
    match kind {
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder) => true,
        EventKind::Create(_) | EventKind::Modify(_) => is_plain_directory(path),
        _ => false,
    }
}

/// Whether `path` is a directory itself, not a link to one, which git records as the link:
/// changed in place, as Windows can turn a directory into a link, the link counts as a file.
fn is_plain_directory(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
}

/// Every directory at or under `start`, relative to `work_tree` (empty for its root), that git
/// does not ignore, as absolute paths: one `git check-ignore` per level of the tree, all on one
/// reading of the index.
///
/// Symbolic links are not followed, since git records the link itself; nested repositories
/// and submodules are left out, since a capture records only their commit.
fn walk(rules: &IgnoreRules, work_tree: &Path, start: &str) -> Result<Vec<PathBuf>, WatchError> {
    let copy = rules.read()?;
    let mut found = vec![work_tree.join(start)];
    let mut level = vec![start.to_owned()];
    while !level.is_empty() {
        let mut children: Vec<String> = Vec::new();
        for directory in &level {
            // A directory removed or unreadable since it was found has nothing to watch.
            let Ok(entries) = std::fs::read_dir(work_tree.join(directory)) else {
                continue;
            };
            for entry in entries.flatten() {
                let is_directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
                if !is_directory || entry.file_name() == ".git" {
                    continue;
                }
                if entry.path().join(".git").exists() {
                    continue;
                }
                let name = entry.file_name();
                let child = match name.to_str() {
                    Some(name) if directory.is_empty() => name.to_owned(),
                    Some(name) => format!("{directory}/{name}"),
                    // Git cannot be asked about a name that is not UTF-8, so it is watched,
                    // though not what is under it.
                    None => {
                        found.push(entry.path());
                        continue;
                    }
                };
                children.push(child);
            }
        }
        let asked: Vec<String> = children.iter().map(|child| format!("{child}/")).collect();
        let ignored = copy.ignored(asked.iter().map(String::as_str))?;
        level = children
            .into_iter()
            .filter(|child| !ignored.contains(&format!("{child}/")))
            .collect();
        found.extend(level.iter().map(|child| work_tree.join(child)));
    }
    Ok(found)
}

/// `path` as the watches report it: the system's own spelling on macOS, where `/var` is
/// `/private/var`, and as given on Windows, where canonical paths take a `\\?\` prefix the
/// watches do not report.
fn spelled(path: &Path) -> Result<PathBuf, WatchError> {
    if cfg!(windows) {
        return Ok(path.to_path_buf());
    }
    path.canonicalize().map_err(|source| WatchError::Resolve {
        path: path.to_path_buf(),
        source,
    })
}

/// The causes under `err`, joined by `: `.
fn causes(err: &dyn std::error::Error) -> String {
    let mut text = Vec::new();
    let mut source = err.source();
    while let Some(cause) = source {
        text.push(cause.to_string());
        source = cause.source();
    }
    text.join(": ")
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::Write as _;
    use std::process::Command;

    use notify::event::MetadataKind;
    use review_core::{Repo, Review};

    use super::*;

    /// Long enough for any platform to deliver an event; a wait that should wake does so well
    /// within it.
    const DELIVERED: Duration = Duration::from_secs(10);

    /// How long a wait that should not wake is given to wake anyway.
    const SILENT: Duration = Duration::from_millis(1500);

    struct Tree {
        dir: tempfile::TempDir,
        /// Where the private repository lives, outside the tree.
        data: tempfile::TempDir,
    }

    impl Tree {
        /// A repository with an ignored `target/` full of directories, and tracked `src/`.
        fn new() -> Self {
            let tree = Self {
                dir: tempfile::tempdir().unwrap(),
                data: tempfile::tempdir().unwrap(),
            };
            tree.git(&["init", "--quiet", "--initial-branch=main"]);
            tree.write(
                ".gitignore",
                indoc::indoc! {"
                    target/
                    *.log
                "},
            );
            tree.write("src/lib.rs", "fn main() {}\n");
            tree.write("src/nested/deep/mod.rs", "\n");
            for index in 0..40 {
                std::fs::create_dir_all(tree.path(&format!("target/debug/build/{index}"))).unwrap();
            }
            tree.git(&["add", "--all"]);
            tree.git(&["commit", "--quiet", "--no-verify", "-m", "start"]);
            tree
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.dir.path().join(relative)
        }

        /// Writes a file through to the disk, as git does below with `core.fsync`: Windows
        /// reports a write's new size and time when its cache is flushed, which can be seconds
        /// later, while a wait expects quiet.
        fn write(&self, relative: &str, text: &str) {
            let path = self.path(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut file = std::fs::File::create(path).unwrap();
            file.write_all(text.as_bytes()).unwrap();
            file.sync_all().unwrap();
        }

        fn git(&self, args: &[&str]) {
            let status = Command::new("git")
                .arg("-C")
                .arg(self.dir.path())
                .args(["-c", "core.fsync=all"])
                .args(args)
                .envs(crate::testing::GIT_ENV)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }

        /// A review of the tree's checkout, stored outside the tree.
        fn review(&self) -> Review {
            Review::open_checkout(self.data.path(), Repo::discover(self.dir.path()).unwrap())
                .unwrap()
        }

        /// Watches the tree once the system has reported everything its setup did.
        ///
        /// A loaded host reports that seconds later, but in order, so it is over when a file
        /// written after it is reported.
        fn watch(&self) -> (Watch, Waiter) {
            let (watch, mut waiter) = Watch::start(self.review().ignore_rules()).unwrap();
            self.write("src/watched.rs", "\n");
            loop {
                let event = waiter.events.recv_timeout(DELIVERED).unwrap().unwrap();
                let mut paths = event.paths.iter();
                if paths.any(|path| path.ends_with("src/watched.rs")) {
                    break;
                }
            }
            settle(&mut waiter);
            (watch, waiter)
        }
    }

    /// Waits out whatever the last edit still delivers.
    fn settle(waiter: &mut Waiter) {
        while waiter.wait_for(Duration::from_millis(500)).is_some() {}
    }

    /// Asserts that `what` stirs the watch and settles into a change; a loaded host can stretch
    /// the burst past [`CHECKPOINT`], so checkpoints on the way are progress, not a failure.
    fn wakes(waiter: &mut Waiter, what: &str) {
        assert_eq!(waiter.wait_for(DELIVERED), Some(Waited::Stirred), "{what}");
        let mut outcome = waiter.wait_for(DELIVERED);
        while outcome == Some(Waited::Checkpoint) {
            outcome = waiter.wait_for(DELIVERED);
        }
        assert_eq!(outcome, Some(Waited::Changed), "{what}");
        settle(waiter);
    }

    fn stays_asleep(waiter: &mut Waiter, what: &str) {
        assert_eq!(waiter.wait_for(SILENT), None, "{what}");
    }

    /// Records every event the system reports under the tree, unfiltered, so a wait that woke
    /// when it should not can show what woke it.
    fn record(tree: &Tree) -> (RecommendedWatcher, Arc<Mutex<Vec<String>>>) {
        let reported = Arc::new(Mutex::new(Vec::new()));
        let mut watcher = notify::recommended_watcher({
            let reported = Arc::clone(&reported);
            move |event: notify::Result<Event>| {
                reported.lock().push(match event {
                    Ok(event) => format!("{:?} {:?}", event.kind, event.paths),
                    Err(err) => err.to_string(),
                });
            }
        })
        .unwrap();
        watcher
            .watch(tree.dir.path(), RecursiveMode::Recursive)
            .unwrap();
        (watcher, reported)
    }

    /// On a platform that watches directory by directory, exactly the directories git does not
    /// ignore are watched: none of the build output's.
    #[test]
    fn only_directories_git_keeps_are_watched() {
        if !PER_DIRECTORY {
            return;
        }
        let tree = Tree::new();
        let (watch, _waiter) = tree.watch();
        let root = spelled(tree.dir.path()).unwrap();
        let watched = watch.shared.directories.lock().watched.clone();
        let expected: HashSet<PathBuf> = ["", "src", "src/nested", "src/nested/deep"]
            .into_iter()
            .map(|relative| root.join(relative))
            .collect();
        assert_eq!(watched, expected);
    }

    /// Every change a capture would record wakes the wait, and nothing it would leave out does.
    #[test]
    fn changes_a_capture_records_wake_the_wait() {
        let tree = Tree::new();
        let (_watch, mut waiter) = tree.watch();

        tree.write("target/debug/build/3/out.o", "binary");
        tree.write("build.log", "noise");
        // Git records no directory's time, which Windows reports when an entry is made in it.
        // It is set only where each directory is watched on its own, whose events say just
        // that: FSEvents carries a just-made directory's creation onto its later events, and a
        // directory's creation counts.
        if PER_DIRECTORY {
            std::fs::File::open(tree.path("src/nested"))
                .unwrap()
                .set_modified(std::time::SystemTime::UNIX_EPOCH)
                .unwrap();
        }
        stays_asleep(
            &mut waiter,
            "writes git ignores, and a directory's new time",
        );

        tree.write("src/lib.rs", "fn main() { edited(); }\n");
        wakes(&mut waiter, "an edit to a tracked file");
        tree.write("src/new.rs", "\n");
        wakes(&mut waiter, "a new untracked file");
        tree.write("fresh/inner/one.rs", "\n");
        wakes(&mut waiter, "a new directory");
        tree.write("fresh/inner/one.rs", "edited\n");
        wakes(
            &mut waiter,
            "an edit in a directory made after the watch started",
        );
        std::fs::rename(tree.path("src/new.rs"), tree.path("src/renamed.rs")).unwrap();
        wakes(&mut waiter, "a rename");
        std::fs::remove_file(tree.path("src/renamed.rs")).unwrap();
        wakes(&mut waiter, "a removal");
        tree.write(".gitignore", "target/\n");
        wakes(&mut waiter, "an ignore rule");
        tree.git(&["add", "src/lib.rs"]);
        wakes(&mut waiter, "staging, which rewrites the index");
    }

    /// A directory removed and made again at the same path is watched again, so an edit in it
    /// wakes the wait.
    #[test]
    fn a_directory_made_again_is_watched_again() {
        let tree = Tree::new();
        let (_watch, mut waiter) = tree.watch();
        std::fs::remove_dir_all(tree.path("src/nested")).unwrap();
        std::fs::create_dir_all(tree.path("src/nested/deep")).unwrap();
        wakes(&mut waiter, "the directory made again");
        tree.write("src/nested/deep/mod.rs", "edited\n");
        wakes(&mut waiter, "an edit in the directory made again");
    }

    /// A link to a directory is a file to git: made, it counts and is never walked as a
    /// directory, and changed in place, it counts, though the directory it names is unchanged.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_directory_counts_as_a_file() {
        let tree = Tree::new();
        let (_watch, mut waiter) = tree.watch();
        std::os::unix::fs::symlink("nested", tree.path("src/linked")).unwrap();
        wakes(&mut waiter, "a link made");
        // Walked as a directory, the link would have git asked about the paths beyond it.
        assert_eq!(waiter.take_problem(), None);
        let touched = Command::new("touch")
            .arg("-h")
            .arg(tree.path("src/linked"))
            .status()
            .unwrap();
        assert!(touched.success());
        wakes(&mut waiter, "a link changed in place");
    }

    /// A directory made later that cannot be watched, here one nobody may read, leaves the
    /// watch short of covering the tree, and it says so.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_directory_that_cannot_be_watched_leaves_the_watch_short() {
        use std::os::unix::fs::DirBuilderExt as _;

        let tree = Tree::new();
        let (watch, mut waiter) = tree.watch();
        assert!(watch.covers_all());
        std::fs::DirBuilder::new()
            .mode(0o000)
            .create(tree.path("src/sealed"))
            .unwrap();
        if std::fs::read_dir(tree.path("src/sealed")).is_ok() {
            eprintln!("skipped: permissions do not apply to this user");
            return;
        }
        wakes(&mut waiter, "a directory made");
        assert!(!watch.covers_all());
    }

    /// A directory the user may not read leaves the rest watched, though the watch is short of
    /// covering the tree, and is watched with those under it once it opens up: one locked when
    /// the watch starts, and one locked, wholly or against entering it, when the tree is walked
    /// again.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_directory_is_watched_once_it_can_be_looked_into() {
        use std::os::unix::fs::PermissionsExt as _;

        let tree = Tree::new();
        let set_mode = |mode| {
            let permissions = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(tree.path("src/sealed"), permissions).unwrap();
        };
        tree.write("src/sealed/inner/one.rs", "\n");
        set_mode(0o000);
        if std::fs::read_dir(tree.path("src/sealed")).is_ok() {
            eprintln!("skipped: permissions do not apply to this user");
            return;
        }
        let (watch, mut waiter) = tree.watch();
        assert!(!watch.covers_all());
        for locked in [0o000, 0o444] {
            set_mode(locked);
            watch.rewalk().unwrap();
            settle(&mut waiter);
            assert!(!watch.covers_all());
            tree.write("src/lib.rs", &format!("// {locked:o}\n"));
            wakes(&mut waiter, "an edit beside the sealed directory");

            set_mode(0o755);
            wakes(&mut waiter, "the directory opened up");
            assert!(watch.covers_all());
            tree.write("src/sealed/inner/one.rs", &format!("// {locked:o}\n"));
            wakes(&mut waiter, "an edit under it");
        }
    }

    /// New permissions of a nested repository, of which git records only the commit, are no
    /// reason to look into it.
    ///
    /// The test makes the event itself: macOS carries a just-made directory's creation onto
    /// its later events, and a directory's creation counts.
    #[test]
    fn a_nested_repository_is_never_looked_into() {
        let tree = Tree::new();
        tree.write("vendor/lib/one.rs", "\n");
        tree.git(&["init", "--quiet", "vendor/lib"]);
        let (_watch, mut waiter) = tree.watch();
        let permissions = EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any));
        let event = Event::new(permissions).add_path(waiter.places.work_tree.join("vendor/lib"));
        assert!(!waiter.counts(vec![Ok(event)]));
    }

    /// Writes to an ignored file are judged by one copy of the rules, until the index or a rule
    /// changes the answer.
    #[test]
    fn one_copy_of_the_rules_lasts_until_they_change() {
        let tree = Tree::new();
        let review = tree.review();
        let (_watch, mut waiter) = tree.watch();
        // The edit after each write to the log says that the write was judged.
        let mut copies_after = |text: &str| -> Vec<PathBuf> {
            tree.write("debug.log", text);
            tree.write("src/lib.rs", text);
            wakes(&mut waiter, "an edit after the log");
            let scratch = review.snapshots().git_dir().join("scratch");
            let entries = std::fs::read_dir(scratch).unwrap();
            entries.map(|entry| entry.unwrap().path()).collect()
        };
        let first = copies_after("one\n");
        assert_eq!(first.len(), 1);
        assert_eq!(copies_after("two\n"), first);

        tree.git(&["add", "--force", "debug.log"]);
        wakes(&mut waiter, "the log staged in spite of its rule");
        tree.write("debug.log", "three\n");
        wakes(&mut waiter, "the log, which git tracks now");

        tree.write(".gitignore", "target/\n");
        wakes(&mut waiter, "a rule");
        tree.write("other.log", "one\n");
        wakes(&mut waiter, "a log no rule ignores any more");
    }

    /// A capture reads the working tree and the index, and writes only into a private
    /// repository, so it never wakes the wait and never triggers the next.
    #[test]
    fn a_capture_never_wakes_the_wait() {
        let tree = Tree::new();
        tree.write("src/lib.rs", "fn main() { dirty(); }\n");
        tree.write("src/untracked.rs", "\n");
        let (_watch, mut waiter) = tree.watch();
        let (_recorder, reported) = record(&tree);
        let review = tree.review();
        review.refresh().unwrap();
        review.refresh().unwrap();
        assert_eq!(
            waiter.wait_for(SILENT),
            None,
            "a capture woke the wait; the system reported {:#?}",
            reported.lock()
        );
    }

    /// Branches and remote-tracking branches moving wake the wait, loose or packed, and so do
    /// git starting and finishing an operation; the refs that pin captures never do.
    #[test]
    fn refs_and_operations_wake_the_wait() {
        let tree = Tree::new();
        let (_watch, mut waiter) = tree.watch();

        tree.git(&[
            "update-ref",
            "refs/code-review/key/live/session/head",
            "HEAD",
        ]);
        tree.git(&["update-ref", "-d", "refs/code-review/key/live/session/head"]);
        stays_asleep(&mut waiter, "a pin made and removed");

        tree.git(&["checkout", "--quiet", "-b", "feat/x"]);
        wakes(&mut waiter, "a new branch checked out");
        tree.git(&["branch", "--quiet", "other"]);
        wakes(&mut waiter, "a branch made, in a directory made before");
        tree.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        wakes(&mut waiter, "the first remote-tracking branch");
        tree.git(&[
            "commit",
            "--quiet",
            "--no-verify",
            "--allow-empty",
            "-m",
            "next",
        ]);
        wakes(&mut waiter, "a commit");
        tree.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        wakes(&mut waiter, "a fetch moving a remote-tracking branch");
        tree.git(&["pack-refs", "--all"]);
        wakes(&mut waiter, "packing the refs");
        tree.git(&["update-ref", "refs/remotes/origin/main", "HEAD~1"]);
        wakes(&mut waiter, "a packed remote-tracking branch moved");

        tree.write(
            ".git/MERGE_HEAD",
            "0000000000000000000000000000000000000000\n",
        );
        wakes(&mut waiter, "a merge stopping");
        std::fs::remove_file(tree.path(".git/MERGE_HEAD")).unwrap();
        wakes(&mut waiter, "a merge finishing");
    }

    /// Dropping the watch ends a wait that would otherwise block for good.
    #[test]
    fn dropping_the_watch_ends_the_wait() {
        let tree = Tree::new();
        let (watch, mut waiter) = tree.watch();
        let waiting = std::thread::spawn(move || waiter.wait());
        std::thread::sleep(Duration::from_millis(100));
        // Dropping the watch is what this test checks.
        // ast-grep-ignore: no-explicit-drop
        drop(watch);
        assert_eq!(waiting.join().unwrap(), Waited::Closed);
    }

    struct ScriptedWrites {
        now: Instant,
        arrivals: VecDeque<Instant>,
        event: Event,
    }

    impl WaitTiming for ScriptedWrites {
        fn now(&self) -> Instant {
            self.now
        }

        fn recv_timeout(
            &mut self,
            _events: &Receiver<notify::Result<Event>>,
            timeout: Duration,
        ) -> Result<notify::Result<Event>, RecvTimeoutError> {
            let deadline = self.now + timeout;
            if let Some(&next) = self.arrivals.front()
                && next <= deadline
            {
                self.now = next;
                self.arrivals.pop_front();
                return Ok(Ok(self.event.clone()));
            }
            self.now = deadline;
            Err(RecvTimeoutError::Timeout)
        }
    }

    /// Continuous writes lasting past [`CHECKPOINT`] emit [`Waited::Stirred`], then
    /// [`Waited::Checkpoint`] while writes continue, and [`Waited::Changed`] once they go quiet.
    #[test]
    fn continuous_writes_emit_checkpoint_then_settled_change() {
        let tree = Tree::new();
        let (_sender, events) = channel();
        let mut waiter = Waiter {
            events,
            shared: Weak::new(),
            places: Places {
                work_tree: tree.path(""),
                git_dir: tree.path(".git"),
                common_dir: tree.path(".git"),
            },
            rules: tree.review().ignore_rules(),
            ignores: None,
            problem: None,
            packed: Vec::new(),
            stirred: None,
        };
        let started = Instant::now();
        let checkpoint = started + CHECKPOINT;
        let gap = QUIET / 2;
        let mut arrivals = VecDeque::new();
        let mut last_write = started;
        while last_write <= checkpoint {
            arrivals.push_back(last_write);
            last_write += gap;
        }
        arrivals.push_back(last_write);
        let mut timing = ScriptedWrites {
            now: started,
            arrivals,
            event: Event::new(EventKind::Modify(ModifyKind::Any)).add_path(tree.path("src/lib.rs")),
        };
        let deadline = Some(last_write + QUIET * 2);

        assert_eq!(
            waiter.wait_with_timing(deadline, &mut timing),
            Some(Waited::Stirred)
        );
        assert_eq!(timing.now, started);
        assert_eq!(
            waiter.wait_with_timing(deadline, &mut timing),
            Some(Waited::Checkpoint)
        );
        assert_eq!(timing.now, checkpoint);
        assert_eq!(
            waiter.wait_with_timing(deadline, &mut timing),
            Some(Waited::Changed)
        );
        assert_eq!(timing.now, last_write + QUIET);
    }
}
