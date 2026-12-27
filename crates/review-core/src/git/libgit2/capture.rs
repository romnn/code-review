//! Capturing a working tree, and what is ignored in it.
//!
//! The reviewed repository's index is read and never written, and its object database takes
//! nothing: what a capture writes goes into one in memory, from which the archive gets the
//! finished tree in one pack.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use git2::{Index, IndexEntryExtendedFlag, Odb, Repository};

use super::attributes::{Attributes, Source};
use super::excludes::{Excludes, Judge};
use super::files::{Files, GITLINK, Unreadable, os_path};
use super::import::{closure, import};
use super::objects::root_tree;
use super::scan::{Changed, Tracked, changed};
use super::{Libgit2, failed, object_id, open, refused};
use crate::error::Error;
use crate::git::Busy;
use crate::git::operations::{CapturedTree, Objects, Place};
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
        let clone = open_beside(archive, source)?;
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
        add_objects_of(archive, &odb)?;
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
        let on_disk = Source::WorkTree(&files, &staged);
        let mut on_disk = Attributes::open(source, &clone, on_disk)?;
        let Changed {
            paths,
            deleted,
            mut unreadable,
        } = changed(source, &clone, &files, &staged, &mut on_disk)?;
        let mut views = vec![on_disk];
        views.push(Attributes::open(source, &clone, Source::Index(&staged))?);
        let committed = head.as_ref().map(|head| root_tree(&clone, head));
        let committed = committed.transpose()?;
        if let Some(tree) = &committed {
            views.push(Attributes::open(source, &clone, Source::Commit(tree))?);
        }
        let filtered = filtered(views, &paths)?;

        // The copy of the index that takes the changes.
        let what = "stage the changes";
        let mut index = Index::new().map_err(failed(what))?;
        for entry in staged.iter() {
            // A path `git add -N` only announced is in no tree.
            if entry.flags_extended & IndexEntryExtendedFlag::INTENT_TO_ADD.bits() == 0 {
                index.add(&entry).map_err(failed(what))?;
            }
        }
        // Deletions first, since a file may have taken the place of a folder, and a deleted
        // `.gitattributes` holds no longer.
        for path in deleted.iter().filter(|path| !filtered.contains(*path)) {
            remove(&mut index, path)?;
        }
        let mut taken = Vec::new();
        let mut attributes = Attributes::open(source, &clone, Source::WorkTree(&files, &index))?;
        for path in paths.difference(&deleted) {
            if filtered.contains(path) {
                continue;
            }
            match files.stage(path, attributes.endings(path)?) {
                Ok(entry) => taken.push((path, entry)),
                Err(Unreadable) => {
                    unreadable.insert(path.clone());
                }
            }
        }
        for (path, entry) in taken {
            match entry {
                Some(entry) => index.add(&entry).map_err(failed(what))?,
                // Gone since the scan.
                None => remove(&mut index, path)?,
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

    pub(super) fn judge_ignored_at(archive: &Place, source: &Place) -> Result<Judge, Error> {
        let repo = open_beside(archive, source)?;
        let work_tree = checkout(source)?;
        let head = Self::commit_named(source, "HEAD")?;
        let index = read_index(&repo, head.as_ref())?;
        Ok(Judge {
            excludes: Excludes::of(source, &repo, &index, work_tree)?,
            tracked: Tracked::of(&index),
        })
    }
}

/// Opens the clone at `source` to read the objects of `archive` besides its own, where those are
/// that a partial clone lacks.
fn open_beside(archive: &Place, source: &Place) -> Result<Repository, Error> {
    let clone = open(source)?;
    add_objects_of(archive, &clone.odb().map_err(failed("open the objects"))?)?;
    Ok(clone)
}

/// Has `odb` read the objects of `archive` too, which it notes only in memory.
fn add_objects_of(archive: &Place, odb: &Odb<'_>) -> Result<(), Error> {
    let what = "open the objects";
    let objects = archive.paths.git_dir.join("objects");
    let path = objects
        .to_str()
        .ok_or_else(|| refused(what, format!("{} is not UTF-8", objects.display())))?;
    odb.add_disk_alternate(path).map_err(failed(what))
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

/// Returns those of `paths` whose `filter` attribute is set in any of `views`.
fn filtered(
    mut views: Vec<Attributes<'_>>,
    paths: &BTreeSet<Vec<u8>>,
) -> Result<BTreeSet<Vec<u8>>, Error> {
    let mut filtered = BTreeSet::new();
    for path in paths {
        for attributes in &mut views {
            if attributes.of(path)?.has("filter") {
                filtered.insert(path.clone());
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
