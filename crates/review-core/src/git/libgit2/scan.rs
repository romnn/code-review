//! What differs in a working tree from its index.
//!
//! libgit2 compares them too, but passes over what it cannot handle without a word, such as a
//! folder the user may not look into, which a review must name.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use git2::{Index, IndexEntry, IndexEntryExtendedFlag, IndexEntryFlag, Repository};

use super::capture::{GITLINK, commit_of, stage};
use super::excludes::{Excludes, ignores};
use super::failed;
use crate::error::Error;

/// What an index tracks, by path.
#[derive(Debug)]
pub(super) struct Tracked {
    /// The mode of each entry.
    modes: BTreeMap<Vec<u8>, u32>,
}

impl Tracked {
    pub(super) fn of(index: &Index) -> Self {
        let entries = index.iter().map(|entry| (entry.path, entry.mode));
        Self {
            modes: entries.collect(),
        }
    }

    /// Whether `path` is tracked, or for a folder, which ends in `/`, any file in it.
    pub(super) fn holds(&self, path: &[u8]) -> bool {
        if self
            .modes
            .contains_key(path.strip_suffix(b"/").unwrap_or(path))
        {
            return true;
        }
        let next = self.modes.range(path.to_vec()..).next();
        path.ends_with(b"/") && next.is_some_and(|(next, _)| next.starts_with(path))
    }

    /// Whether `path` is below a submodule.
    pub(super) fn in_submodule(&self, path: &[u8]) -> bool {
        let slashes = path.iter().enumerate().filter(|&(_, &byte)| byte == b'/');
        slashes
            .filter(|&(at, _)| at + 1 < path.len())
            .filter_map(|(at, _)| self.modes.get(path.get(..at)?))
            .any(|&mode| mode == GITLINK)
    }
}

/// The paths that differ in the working tree from the index.
#[derive(Default)]
pub(super) struct Changed {
    /// Every one but the unreadable.
    pub paths: BTreeSet<Vec<u8>>,
    /// Those that are gone from the working tree.
    pub deleted: BTreeSet<Vec<u8>>,
    /// The folders the user may not look into, ending in `/`, and the tracked files in them.
    pub unreadable: BTreeSet<Vec<u8>>,
}

/// Lists the paths that differ in `work_tree` from `index`, the index of `clone`: modified,
/// deleted and untracked paths that are not ignored.
///
/// A submodule counts only when its commit moved, which is all a capture records of it.
/// To compare a file's contents it writes them into the objects of `memory`.
pub(super) fn changed(
    clone: &Repository,
    memory: &Repository,
    index: &Index,
    work_tree: &Path,
) -> Result<Changed, Error> {
    let mut scan = Scan {
        work_tree,
        tracked: Tracked::of(index),
        excludes: Excludes::of(clone, work_tree)?,
        folders: HashMap::new(),
        changed: Changed::default(),
    };
    let config = clone.config().map_err(failed("read the configuration"))?;
    let sparse = config.get_bool("core.sparsecheckout").unwrap_or(false);
    let written = index
        .path()
        .and_then(|path| path.metadata().ok())
        .and_then(|index| Stamp::of(&index));
    for entry in index.iter() {
        scan.compare(memory, index, &entry, written, sparse);
    }
    let mut stack = scan.excludes.at_root()?;
    scan.untracked(&mut Vec::new(), &mut stack)?;
    Ok(scan.changed)
}

struct Scan<'a> {
    work_tree: &'a Path,
    tracked: Tracked,
    excludes: Excludes,
    /// Whether each path above a tracked file is a folder, and not a link to one.
    folders: HashMap<Vec<u8>, bool>,
    changed: Changed,
}

impl Scan<'_> {
    /// Compares a tracked file with its `entry` in the index, `written` then.
    fn compare(
        &mut self,
        memory: &Repository,
        index: &Index,
        entry: &IndexEntry,
        written: Option<Stamp>,
        sparse: bool,
    ) {
        let path = &entry.path;
        let at = self.work_tree.join(os_path(path));
        let assumed = entry.flags & IndexEntryFlag::VALID.bits() != 0;
        // A sparse checkout leaves such files out, and git takes one that is there all the same
        // for any other.
        let skipped = entry.flags_extended & IndexEntryExtendedFlag::SKIP_WORKTREE.bits() != 0
            && !(sparse && at.symlink_metadata().is_ok());
        if assumed || skipped {
            return;
        }
        let metadata = match at.symlink_metadata() {
            Ok(metadata) if self.in_folders(path) => metadata,
            Err(err)
                if !matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                self.changed.unreadable.insert(path.clone());
                return;
            }
            // Gone, or beyond a link that took the place of its folder.
            _ => {
                self.changed.deleted.insert(path.clone());
                self.changed.paths.insert(path.clone());
                return;
            }
        };
        if metadata.is_dir() {
            match commit_of(&at) {
                Some(commit) if commit == entry.id => return,
                // A submodule that is not checked out is as the index has it.
                None if entry.mode == GITLINK => return,
                None => {
                    self.changed.deleted.insert(path.clone());
                }
                Some(_) => {}
            }
        } else if is_as_staged(entry, &metadata) {
            // A file written as late as the index may have changed since within one tick of the
            // clock, which only its contents tell.
            let late = Stamp::of(&metadata) >= written;
            if !late {
                return;
            }
            if let Ok(Some(now)) = stage(memory, index, self.work_tree, path)
                && (now.mode, now.id) == (entry.mode, entry.id)
            {
                return;
            }
        }
        self.changed.paths.insert(path.clone());
    }

    /// Whether every path above `path` is a folder.
    fn in_folders(&mut self, path: &[u8]) -> bool {
        let Some(slash) = path.iter().rposition(|&byte| byte == b'/') else {
            return true;
        };
        let folder = path.get(..slash).unwrap_or_default();
        if let Some(&known) = self.folders.get(folder) {
            return known;
        }
        let at = self.work_tree.join(os_path(folder));
        let is_folder =
            self.in_folders(folder) && at.symlink_metadata().is_ok_and(|at| at.is_dir());
        self.folders.insert(folder.to_vec(), is_folder);
        is_folder
    }

    /// Adds what is untracked and not ignored below `folder`, for which the rules of `stack`
    /// hold.
    ///
    /// Another repository's files are its own, and only its commit is recorded.
    fn untracked(
        &mut self,
        folder: &mut Vec<u8>,
        stack: &mut Vec<ignore::gitignore::Gitignore>,
    ) -> Result<(), Error> {
        let entries = match std::fs::read_dir(self.work_tree.join(os_path(folder))) {
            Ok(entries) => entries,
            // Gone meanwhile, which the next capture sees.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => {
                self.changed.unreadable.insert(folder.clone());
                return Ok(());
            }
        };
        let above = folder.len();
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            if name == ".git" || !(kind.is_dir() || kind.is_file() || kind.is_symlink()) {
                continue;
            }
            folder.truncate(above);
            folder.extend_from_slice(name.as_encoded_bytes());
            let at = entry.path();
            // A folder that took the place of a tracked file holds untracked files.
            let tracked = self.tracked.modes.get(folder.as_slice());
            if tracked.is_some_and(|&mode| !kind.is_dir() || mode == GITLINK)
                || ignores(stack, &at, kind.is_dir())
            {
                continue;
            }
            if !kind.is_dir() || is_repository(&at) {
                self.changed.paths.insert(folder.clone());
                continue;
            }
            folder.push(b'/');
            let rules = self.excludes.enter(&at, stack)?;
            self.untracked(folder, stack)?;
            if rules {
                stack.pop();
            }
        }
        folder.truncate(above);
        Ok(())
    }
}

/// Whether the folder at `path` is the working tree of another repository.
fn is_repository(path: &Path) -> bool {
    let git = path.join(".git");
    git.is_file() || git.join("HEAD").symlink_metadata().is_ok()
}

/// The time a file was changed, in seconds and nanoseconds since 1970.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Stamp(u64, u32);

impl Stamp {
    fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        let since = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some(Self(since.as_secs(), since.subsec_nanos()))
    }
}

/// Whether a file has the size, dates and place on disk that `entry` was staged with, so its
/// contents need no look.
///
/// The index holds the low 32 bits of each.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the index holds the low 32 bits"
)]
fn is_as_staged(entry: &IndexEntry, metadata: &std::fs::Metadata) -> bool {
    let modified = Stamp::of(metadata).is_some_and(|Stamp(seconds, nanoseconds)| {
        entry.mtime.seconds().cast_unsigned() == seconds as u32
            && entry.mtime.nanoseconds() == nanoseconds
    });
    modified && entry.file_size == metadata.len() as u32 && is_in_place(entry, metadata)
}

#[cfg(unix)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "the index holds the low 32 bits"
)]
fn is_in_place(entry: &IndexEntry, metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;

    let executable = |mode: u32| mode & 0o100 != 0;
    entry.ctime.seconds().cast_unsigned() == metadata.ctime().cast_unsigned() as u32
        && entry.ino == metadata.ino() as u32
        && metadata.is_symlink() == (entry.mode == super::capture::SYMLINK)
        && (metadata.is_symlink() || executable(entry.mode) == executable(metadata.mode()))
}

#[cfg(not(unix))]
fn is_in_place(_entry: &IndexEntry, _metadata: &std::fs::Metadata) -> bool {
    true
}

/// `path` as the operating system has it: exactly on Unix, and as UTF-8 elsewhere.
pub(super) fn os_path(path: &[u8]) -> PathBuf {
    cfg_select! {
        unix => {
            use std::os::unix::ffi::OsStrExt as _;
            std::ffi::OsStr::from_bytes(path).into()
        }
        _ => String::from_utf8_lossy(path).into_owned().into(),
    }
}
