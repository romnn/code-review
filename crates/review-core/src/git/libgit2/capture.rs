//! Capturing a working tree, and what is ignored in it.
//!
//! The reviewed repository's index is read and never written, and its object database takes
//! nothing: what a capture writes goes into one in memory, from which the archive gets the
//! finished tree in one pack.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use git2::{AttrCheckFlags, Index, IndexEntryExtendedFlag, Odb, Repository};

use super::attributes::{ATTRIBUTES, attribute, refuse_quotes, with_index_of};
use super::excludes::{Excludes, Judge};
use super::files::{Files, GITLINK, Unreadable, os_path};
use super::import::{closure, import};
use super::objects::root_tree;
use super::scan::{Changed, Tracked, changed};
use super::{Libgit2, failed, object_id, open, refused};
use crate::error::Error;
use crate::git::Busy;
use crate::git::operations::{AttributeValue, CapturedTree, Objects, Place};
use crate::ids::ObjectId;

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

        let files = Files::new(&memory, &staged, work_tree)?;
        let Changed {
            paths,
            deleted,
            mut unreadable,
        } = changed(&clone, &files, &staged)?;
        let committed = head.as_ref().map(|head| with_index_of(source, head));
        refuse_unknown_attributes(&clone, &staged, &files, &paths)?;
        let filtered = filtered(&clone, committed.transpose()?.as_ref(), &paths)?;

        // The copy of the index that takes the changes.
        let what = "stage the changes";
        let mut index = Index::new().map_err(failed(what))?;
        for entry in staged.iter() {
            // A path `git add -N` only announced is in no tree.
            if entry.flags_extended & IndexEntryExtendedFlag::INTENT_TO_ADD.bits() == 0 {
                index.add(&entry).map_err(failed(what))?;
            }
        }
        // Deletions first, since a file may have taken the place of a folder.
        for path in deleted.iter().filter(|path| !filtered.contains(*path)) {
            remove(&mut index, path)?;
        }
        for path in paths.iter().filter(|path| !filtered.contains(*path)) {
            if deleted.contains(path) {
                continue;
            }
            match files.stage(path) {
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

/// Refuses attributes that libgit2 would read otherwise than git, in the files that hold those of
/// `paths` on disk and in `index`.
fn refuse_unknown_attributes(
    clone: &Repository,
    index: &Index,
    files: &Files<'_>,
    paths: &BTreeSet<Vec<u8>>,
) -> Result<(), Error> {
    let what = "look up attributes";
    let mut config = clone.config().map_err(failed(what))?;
    let config = config.snapshot().map_err(failed(what))?;
    let everywhere = [
        Some(clone.commondir().join("info/attributes")),
        config.get_path("core.attributesfile").ok(),
    ];
    let mut folders = BTreeSet::from([&b""[..]]);
    for path in paths {
        let slashes = path.iter().enumerate().filter(|&(_, &byte)| byte == b'/');
        folders.extend(slashes.filter_map(|(at, _)| path.get(..=at)));
    }
    let named = folders
        .into_iter()
        .map(|folder| [folder, ATTRIBUTES].concat());
    let (mut on_disk, mut staged) = (Vec::from_iter(everywhere.into_iter().flatten()), Vec::new());
    for file in named {
        on_disk.push(files.at(&file));
        staged.extend(index.get_path(&os_path(&file), 0));
    }
    for file in on_disk {
        // One that cannot be read holds no attributes for libgit2 either.
        if let Ok(text) = std::fs::read(&file) {
            refuse_quotes(&text, &file.display().to_string())?;
        }
    }
    for entry in staged {
        let blob = clone.find_blob(entry.id).map_err(failed(what))?;
        refuse_quotes(blob.content(), &String::from_utf8_lossy(&entry.path))?;
    }
    Ok(())
}

/// Returns those of `paths` whose `filter` attribute is set in the working tree's, the index's
/// or `head`'s attributes.
///
/// # Errors
///
/// Returns an error for a path that git would convert in a way that libgit2 does not know of or
/// gets wrong: from another encoding, or for its `ident` attribute.
fn filtered(
    clone: &Repository,
    head: Option<&Repository>,
    paths: &BTreeSet<Vec<u8>>,
) -> Result<BTreeSet<Vec<u8>>, Error> {
    let is_set = |repo: &Repository, path: &[u8], name: &str, flags: AttrCheckFlags| {
        attribute(repo, &os_path(path), name, flags)
            .map(|value| !matches!(value, AttributeValue::Unspecified | AttributeValue::Unset))
    };
    let mut places = vec![
        (clone, AttrCheckFlags::FILE_THEN_INDEX),
        (clone, AttrCheckFlags::INDEX_ONLY),
    ];
    places.extend(head.map(|head| (head, AttrCheckFlags::INDEX_ONLY)));
    let mut filtered = BTreeSet::new();
    for path in paths {
        for &(repo, flags) in &places {
            if is_set(repo, path, "filter", flags)? {
                filtered.insert(path.clone());
            }
        }
        for name in ["working-tree-encoding", "ident"] {
            if is_set(clone, path, name, AttrCheckFlags::FILE_THEN_INDEX)? {
                let path = String::from_utf8_lossy(path);
                let why = format!("libgit2 does not know the `{name}` attribute of {path}");
                return Err(refused("read a file", why));
            }
        }
    }
    Ok(filtered)
}

fn remove(index: &mut Index, path: &[u8]) -> Result<(), Error> {
    index
        .remove_path(&os_path(path))
        .map_err(failed("stage the changes"))
}
