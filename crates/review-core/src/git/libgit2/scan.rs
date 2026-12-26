//! What differs in a working tree from its index.
//!
//! libgit2 compares them too, but passes over what it cannot handle without a word, such as a
//! folder the user may not look into, which a review must name.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use git2::{
    Config, Index, IndexEntry, IndexEntryExtendedFlag, IndexEntryFlag, IndexTime, Repository,
};

use super::attributes::Attributes;
use super::excludes::{Excludes, Rules, ignores};
use super::failed;
use super::files::{Files, GITLINK, Unreadable, commit_of};
use crate::error::Error;
use crate::git::operations::Place;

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

/// Lists the paths that differ in the working tree from `index`, the index of `clone`: modified,
/// deleted and untracked paths that are not ignored.
///
/// A submodule counts only when its commit moved, which is all a capture records of it.
pub(super) fn changed(
    place: &Place,
    clone: &Repository,
    files: &Files<'_>,
    index: &Index,
    attributes: &mut Attributes<'_>,
) -> Result<Changed, Error> {
    let config = clone.config().map_err(failed("read the configuration"))?;
    let sparse = config.get_bool("core.sparsecheckout").unwrap_or(false);
    let mut scan = Scan {
        files,
        attributes,
        signs: Signs::of(&config),
        tracked: Tracked::of(index),
        excludes: Excludes::of(place, clone, index, &files.at(b""))?,
        folders: HashMap::new(),
        changed: Changed::default(),
    };
    let written = index
        .path()
        .and_then(|path| path.metadata().ok())
        .and_then(|index| seconds(index.modified()));
    for entry in index.iter() {
        scan.compare(&entry, written, sparse)?;
    }
    let mut stack = scan.excludes.at_root()?;
    scan.untracked(&mut Vec::new(), &mut stack)?;
    Ok(scan.changed)
}

struct Scan<'a, 'source> {
    files: &'a Files<'a>,
    attributes: &'a mut Attributes<'source>,
    signs: Signs,
    tracked: Tracked,
    excludes: Excludes,
    /// Whether each folder a tracked file is in is one, all the way up, and not a link to one.
    folders: HashMap<Vec<u8>, bool>,
    changed: Changed,
}

impl Scan<'_, '_> {
    /// Compares a tracked file with its `entry` in the index, `written` then.
    fn compare(
        &mut self,
        entry: &IndexEntry,
        written: Option<u64>,
        sparse: bool,
    ) -> Result<(), Error> {
        let path = &entry.path;
        let at = self.files.at(path);
        let on_disk = at.symlink_metadata();
        let assumed = entry.flags & IndexEntryFlag::VALID.bits() != 0;
        if assumed || is_left_out(entry, sparse, on_disk.is_ok()) {
            return Ok(());
        }
        let metadata = match on_disk {
            Ok(metadata) if self.in_folders(path) => metadata,
            Err(err)
                if !matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                self.changed.unreadable.insert(path.clone());
                return Ok(());
            }
            // Gone, or beyond a link that took the place of its folder.
            _ => {
                self.changed.deleted.insert(path.clone());
                self.changed.paths.insert(path.clone());
                return Ok(());
            }
        };
        if metadata.is_dir() {
            match commit_of(&at) {
                Ok(Some(commit)) if commit == entry.id => return Ok(()),
                // A submodule that is not checked out is as the index has it.
                Ok(None) if entry.mode == GITLINK => return Ok(()),
                Ok(None) => {
                    self.changed.deleted.insert(path.clone());
                }
                Ok(Some(_)) => {}
                Err(Unreadable) => {
                    self.changed.unreadable.insert(path.clone());
                    return Ok(());
                }
            }
        } else if self.files.mode(path, &metadata) == entry.mode
            && self.signs.match_those_of(entry, &metadata)
        {
            // One as new as the index may have changed since within the same second, which only its
            // contents tell, and git leaves out the size of one it staged like that.
            if seconds(metadata.modified()) < written && entry.file_size != 0 {
                return Ok(());
            }
            let endings = self.attributes.endings(path)?;
            if let Ok(Some(now)) = self.files.stage(path, endings)
                && (now.mode, now.id) == (entry.mode, entry.id)
            {
                return Ok(());
            }
        }
        self.changed.paths.insert(path.clone());
        Ok(())
    }

    /// Whether every path above `path` is a folder.
    fn in_folders(&mut self, path: &[u8]) -> bool {
        let slash = path.iter().rposition(|&byte| byte == b'/');
        let folder = path.get(..slash.unwrap_or(0)).unwrap_or_default();
        if let Some(&known) = self.folders.get(folder) {
            return known;
        }
        let known = self.files.in_folders(path);
        self.folders.insert(folder.to_vec(), known);
        known
    }

    /// Adds what is untracked and not ignored below `folder`, for which the rules of `stack`
    /// hold.
    ///
    /// Another repository's files are its own, and only its commit is recorded.
    ///
    /// # Errors
    ///
    /// Returns an error when the working tree itself cannot be read.
    fn untracked(&mut self, folder: &mut Vec<u8>, stack: &mut Vec<Rules>) -> Result<(), Error> {
        let above = folder.len();
        let at = self.files.at(folder);
        let entries = match std::fs::read_dir(&at) {
            Ok(entries) => entries,
            // Gone meanwhile, which the next capture sees.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) if folder.is_empty() => return Err(Error::io("read", at, err)),
            Err(_) => {
                self.changed.unreadable.insert(folder.clone());
                return Ok(());
            }
        };
        for entry in entries {
            folder.truncate(above);
            let entry = entry.and_then(|entry| Ok((entry.file_type()?, entry.file_name())));
            let (kind, name) = match entry {
                Ok(entry) => entry,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) if folder.is_empty() => return Err(Error::io("read", at, err)),
                Err(_) => {
                    self.changed.unreadable.insert(folder.clone());
                    continue;
                }
            };
            if name == ".git" || !(kind.is_dir() || kind.is_file() || kind.is_symlink()) {
                continue;
            }
            folder.extend_from_slice(name.as_encoded_bytes());
            // A folder that took the place of a tracked file holds untracked files.
            let tracked = self.tracked.modes.get(folder.as_slice());
            if tracked.is_some_and(|&mode| !kind.is_dir() || mode == GITLINK)
                || ignores(stack, folder, kind.is_dir())
            {
                continue;
            }
            if !kind.is_dir() {
                self.changed.paths.insert(folder.clone());
                continue;
            }
            folder.push(b'/');
            // One around tracked files is a folder like any other.
            if is_repository(&at.join(name)) && !self.tracked.holds(folder) {
                folder.pop();
                self.changed.paths.insert(folder.clone());
                continue;
            }
            let rules = self.excludes.enter(folder, stack)?;
            self.untracked(folder, stack)?;
            if rules {
                stack.pop();
            }
        }
        folder.truncate(above);
        Ok(())
    }
}

/// Whether a checkout, `sparse` or not, leaves out the file of `entry`: git takes one that
/// `is_there` in a sparse checkout all the same for any other.
pub(super) fn is_left_out(entry: &IndexEntry, sparse: bool, is_there: bool) -> bool {
    let skipped = entry.flags_extended & IndexEntryExtendedFlag::SKIP_WORKTREE.bits() != 0;
    skipped && !(sparse && is_there)
}

/// Whether the folder at `path` is the working tree of another repository.
fn is_repository(path: &Path) -> bool {
    let git = path.join(".git");
    git.is_file() || git.join("HEAD").symlink_metadata().is_ok()
}

/// `time` in seconds since 1970.
fn seconds(time: std::io::Result<SystemTime>) -> Option<u64> {
    Some(time.ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

/// Which signs on disk tell git that a file is no longer the one that was staged.
///
/// The rule is git's own to the letter, dates by the second included: a file that git takes for
/// changed gets its line endings by the rules of today, and any other keeps those it has.
struct Signs {
    /// Whether any change of the file counts, such as one of its permissions.
    any_change: bool,
    /// Whether its owner and its place on the disk count.
    place: bool,
}

impl Signs {
    fn of(config: &Config) -> Self {
        let set = config.get_string("core.checkstat");
        let place = !set.is_ok_and(|set| set.eq_ignore_ascii_case("minimal"));
        Self {
            any_change: place && config.get_bool("core.trustctime").unwrap_or(true),
            place,
        }
    }

    /// Whether the signs of a file are those that `entry` was staged with.
    fn match_those_of(&self, entry: &IndexEntry, metadata: &std::fs::Metadata) -> bool {
        let staged = |time: IndexTime| u64::from(time.seconds().cast_unsigned());
        let inode = Inode::of(metadata);
        seconds(metadata.modified()).map(low) == Some(staged(entry.mtime))
            && u64::from(entry.file_size) == low(metadata.len())
            && (!self.any_change || staged(entry.ctime) == inode.changed)
            && (!self.place || (entry.uid, entry.gid) == (inode.user, inode.group))
            && (!self.place || u64::from(entry.ino) == inode.number)
    }
}

/// The low 32 bits of `number`, which the index holds.
fn low(number: u64) -> u64 {
    number & u64::from(u32::MAX)
}

/// What else than its contents git takes from the file system about a file.
struct Inode {
    /// When it was last changed in any way, in seconds since 1970.
    changed: u64,
    user: u32,
    group: u32,
    number: u64,
}

impl Inode {
    fn of(metadata: &std::fs::Metadata) -> Self {
        cfg_select! {
            unix => {{
                use std::os::unix::fs::MetadataExt as _;
                Self {
                    changed: low(metadata.ctime().cast_unsigned()),
                    user: metadata.uid(),
                    group: metadata.gid(),
                    number: low(metadata.ino()),
                }
            }}
            // Git for Windows takes the date of its creation, and nothing else.
            _ => Self {
                changed: seconds(metadata.created()).map(low).unwrap_or_default(),
                user: 0,
                group: 0,
                number: 0,
            },
        }
    }
}
