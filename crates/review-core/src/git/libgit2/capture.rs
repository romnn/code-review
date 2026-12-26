//! Capturing a working tree, and what is ignored in it.
//!
//! The reviewed repository's index is read and never written, and its object database takes
//! nothing: what a capture writes goes into one in memory, from which the archive gets the
//! finished tree in one pack.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use git2::{AttrCheckFlags, Index, IndexEntry, IndexTime, Odb, Repository};

use super::attributes::attribute;
use super::excludes::{Excludes, Judge};
use super::import::{closure, import};
use super::objects::root_tree;
use super::scan::{Changed, Tracked, changed, os_path};
use super::{Libgit2, failed, object_id, open, refused};
use crate::error::Error;
use crate::git::Busy;
use crate::git::operations::{AttributeValue, CapturedTree, Objects, Place};
use crate::ids::ObjectId;

const FILE: u32 = 0o100_644;
const EXECUTABLE: u32 = 0o100_755;
pub(super) const SYMLINK: u32 = 0o120_000;
pub(super) const GITLINK: u32 = 0o160_000;

/// How many entries of an in-memory object database are asked before those on disk.
const IN_MEMORY_FIRST: i32 = 1000;

impl Libgit2 {
    pub(super) fn capture_at(
        archive: &Place,
        source: &Place,
        objects: Objects,
        extra_roots: &[ObjectId],
    ) -> Result<CapturedTree, Error> {
        let clone = open(source)?;
        let work_tree = checkout(source)?;
        let head = Self::commit_named(source, "HEAD")?;
        let staged = read_index(&clone, head.as_ref())?;
        let mut roots: Vec<ObjectId> = head.iter().chain(extra_roots).cloned().collect();
        for entry in staged.iter().filter(|entry| entry.mode != GITLINK) {
            roots.push(object_id(entry.id)?);
        }

        // An object database that reads the archive's and writes only in memory.
        let what = "open the objects";
        let odb = Odb::new().map_err(failed(what))?;
        let archived = archive.paths.git_dir.join("objects");
        let path = archived
            .to_str()
            .ok_or_else(|| refused(what, format!("{} is not UTF-8", archived.display())))?;
        odb.add_disk_alternate(path).map_err(failed(what))?;
        odb.add_new_mempack_backend(IN_MEMORY_FIRST)
            .map_err(failed(what))?;
        match objects {
            Objects::Private => import(&open(archive)?, &clone, &roots)?,
            Objects::Disposable => bring(&odb, &clone, &roots)?,
        }
        odb.refresh().map_err(failed(what))?;
        let memory = open(source)?;
        memory.set_odb(&odb).map_err(failed(what))?;

        let Changed {
            paths,
            deleted,
            mut unreadable,
        } = changed(&clone, &memory, &staged, work_tree)?;
        let filtered = filtered(&clone, source, head.as_ref(), &paths)?;

        // The copy of the index that takes the changes.
        let what = "stage the changes";
        let mut index = Index::new().map_err(failed(what))?;
        for entry in staged.iter() {
            index.add(&entry).map_err(failed(what))?;
        }
        // Deletions first, since a file may have taken the place of a folder.
        for path in deleted.iter().filter(|path| !filtered.contains(*path)) {
            remove(&mut index, path)?;
        }
        for path in paths.iter().filter(|path| !filtered.contains(*path)) {
            if deleted.contains(path) {
                continue;
            }
            match stage(&memory, &staged, work_tree, path) {
                Ok(Some(entry)) => index.add(&entry).map_err(failed(what))?,
                // Gone since the scan.
                Ok(None) => remove(&mut index, path)?,
                Err(Unreadable) => {
                    unreadable.insert(path.clone());
                }
            }
        }
        let tree = index
            .write_tree_to(&memory)
            .map_err(failed("write a tree"))?;
        let tree = object_id(tree)?;
        if objects == Objects::Private {
            import(&open(archive)?, &memory, std::slice::from_ref(&tree))?;
        }
        Ok(CapturedTree {
            tree,
            head,
            filtered,
            unreadable,
        })
    }

    pub(super) fn judge_ignored_at(source: &Place) -> Result<Judge, Error> {
        let repo = open(source)?;
        let work_tree = checkout(source)?;
        let head = Self::commit_named(source, "HEAD")?;
        let index = read_index(&repo, head.as_ref())?;
        Ok(Judge {
            excludes: Excludes::of(&repo, work_tree)?,
            tracked: Tracked::of(&index),
        })
    }
}

fn checkout(source: &Place) -> Result<&PathBuf, Error> {
    let work_tree = source.paths.work_tree.as_ref();
    work_tree
        .ok_or_else(|| Error::InvalidTarget("a bare repository has no working tree".to_owned()))
}

/// Reads the index of `clone`, or the tree of `head` where it has none yet.
///
/// # Errors
///
/// Returns [`Error::GitBusy`] when a path is unmerged, and an error for a split or a sparse index,
/// which libgit2 cannot read.
fn read_index(clone: &Repository, head: Option<&ObjectId>) -> Result<Index, Error> {
    let what = "read the index";
    let index = clone.index().map_err(failed(what))?;
    if index.has_conflicts() {
        return Err(Error::GitBusy(Busy::Unmerged));
    }
    if index.path().is_some_and(Path::exists) {
        return Ok(index);
    }
    let mut index = Index::new().map_err(failed(what))?;
    if let Some(head) = head {
        index
            .read_tree(&root_tree(clone, head)?)
            .map_err(failed(what))?;
    }
    Ok(index)
}

/// Copies what `roots` reach in `from` and `odb` lacks into `odb`, which keeps it in memory.
fn bring(odb: &Odb<'_>, from: &Repository, roots: &[ObjectId]) -> Result<(), Error> {
    let what = "copy an object";
    let theirs = from.odb().map_err(failed(what))?;
    for object in closure(from, roots, &|id| odb.exists(id))? {
        let object = theirs.read(object.id).map_err(failed(what))?;
        odb.write(object.kind(), object.data())
            .map_err(failed(what))?;
    }
    Ok(())
}

/// Returns those of `paths` whose `filter` attribute is set in the working tree's, the index's
/// or `head`'s attributes.
///
/// # Errors
///
/// Returns an error for a path that git would convert from another encoding, which libgit2 does
/// not know of.
fn filtered(
    clone: &Repository,
    source: &Place,
    head: Option<&ObjectId>,
    paths: &BTreeSet<Vec<u8>>,
) -> Result<BTreeSet<Vec<u8>>, Error> {
    let set = |value: &AttributeValue| {
        !matches!(value, AttributeValue::Unspecified | AttributeValue::Unset)
    };
    let mut filtered = BTreeSet::new();
    let mut committed: BTreeMap<&str, &Vec<u8>> = BTreeMap::new();
    for path in paths {
        let at = os_path(path);
        for flags in [AttrCheckFlags::FILE_THEN_INDEX, AttrCheckFlags::INDEX_ONLY] {
            if set(&attribute(clone, &at, "filter", flags)?) {
                filtered.insert(path.clone());
            }
            if set(&attribute(clone, &at, "working-tree-encoding", flags)?) {
                return Err(refused(
                    "read a file",
                    format!("libgit2 cannot convert the encoding of {}", at.display()),
                ));
            }
        }
        if let Ok(path_text) = std::str::from_utf8(path) {
            committed.insert(path_text, path);
        }
    }
    if let Some(head) = head {
        let names: Vec<&str> = committed.keys().copied().collect();
        for found in Libgit2::attributes_at(source, head, &names, &["filter"])? {
            if set(&found.value)
                && let Some(&path) = committed.get(found.path.as_str())
            {
                filtered.insert(path.clone());
            }
        }
    }
    Ok(filtered)
}

/// A path that cannot be read as it is on disk.
pub(super) struct Unreadable;

/// Writes what is on disk at `path` into the objects of `memory`, and returns its entry of the
/// index, or `None` when nothing is there.
pub(super) fn stage(
    memory: &Repository,
    staged: &Index,
    work_tree: &Path,
    path: &[u8],
) -> Result<Option<IndexEntry>, Unreadable> {
    let at = work_tree.join(os_path(path));
    let metadata = match at.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Unreadable),
    };
    let before = staged.get_path(&os_path(path), 0).map(|entry| entry.mode);
    let kind = metadata.file_type();
    let (mode, id) = if kind.is_symlink() {
        let target = std::fs::read_link(&at).map_err(|_| Unreadable)?;
        let target = target.as_os_str().as_encoded_bytes();
        (SYMLINK, memory.blob(target).map_err(|_| Unreadable)?)
    } else if kind.is_dir() {
        // A repository of its own is recorded by its commit; without one, there is nothing to
        // record.
        (GITLINK, commit_of(&at).ok_or(Unreadable)?)
    } else if kind.is_file() {
        let mode = file_mode(memory, &metadata, before);
        // A checkout without symbolic links has their targets in files.
        let id = if mode == SYMLINK {
            let target = std::fs::read(&at).map_err(|_| Unreadable)?;
            memory.blob(&target)
        } else {
            memory.blob_path(&at)
        };
        (mode, id.map_err(|_| Unreadable)?)
    } else {
        return Err(Unreadable);
    };
    Ok(Some(IndexEntry {
        ctime: IndexTime::new(0, 0),
        mtime: IndexTime::new(0, 0),
        dev: 0,
        ino: 0,
        mode,
        uid: 0,
        gid: 0,
        file_size: 0,
        id,
        flags: 0,
        flags_extended: 0,
        path: path.to_vec(),
    }))
}

/// The mode of a file on disk, or the one it had `before` where the checkout says that the file
/// system cannot tell.
fn file_mode(repo: &Repository, metadata: &std::fs::Metadata, before: Option<u32>) -> u32 {
    let holds = |key: &str| {
        let config = repo.config().and_then(|mut config| config.snapshot());
        config
            .and_then(|config| config.get_bool(key))
            .unwrap_or(true)
    };
    if before == Some(SYMLINK) && !holds("core.symlinks") {
        return SYMLINK;
    }
    let executable = if cfg!(unix) && holds("core.filemode") {
        is_executable(metadata)
    } else {
        before == Some(EXECUTABLE)
    };
    if executable { EXECUTABLE } else { FILE }
}

/// Whether its owner may run the file.
#[cfg(unix)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;

    metadata.permissions().mode() & 0o100 != 0
}

/// Whether its owner may run the file, which files do not say here.
#[cfg(not(unix))]
fn is_executable(_metadata: &std::fs::Metadata) -> bool {
    false
}

/// The commit checked out in the repository at `path`, or `None` where there is none.
pub(super) fn commit_of(path: &Path) -> Option<git2::Oid> {
    let repo = Repository::open(path).ok()?;
    let head = repo.head().ok()?;
    head.target()
}

fn remove(index: &mut Index, path: &[u8]) -> Result<(), Error> {
    index
        .remove_path(&os_path(path))
        .map_err(failed("stage the changes"))
}
