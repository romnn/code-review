//! Copying objects from one repository into another.

use std::cell::RefCell;
use std::collections::HashSet;
use std::io::Write;
use std::path::Path;

use git2::{ObjectType, Oid, PackBuilder, Repository};

use super::{Libgit2, failed, object_id, oid, open, present};
use crate::error::Error;
use crate::git::operations::Place;
use crate::ids::ObjectId;

/// An object and the path a tree has it at, which pairs the versions of a file in a pack.
pub(super) struct Reached {
    pub id: Oid,
    pub path: Vec<u8>,
}

impl Libgit2 {
    pub(super) fn restore_into(to: &Place, from: &Place, roots: &[ObjectId]) -> Result<(), Error> {
        let (to, from) = (open(to)?, open(from)?);
        let odb = to.odb().map_err(failed("open the objects"))?;
        let mut objects = closure(&from, roots, &|_| false)?;
        objects.retain(|object| !odb.exists(object.id));
        copy(&to, &from, &objects)
    }

    pub(super) fn lacking_at(place: &Place, roots: &[ObjectId]) -> Result<Vec<ObjectId>, Error> {
        let repo = open(place)?;
        let odb = repo.odb().map_err(failed("open the objects"))?;
        let lacking = RefCell::new(Vec::new());
        closure(&repo, roots, &|id| {
            let absent = !odb.exists(id);
            if absent {
                lacking.borrow_mut().push(id);
            }
            absent
        })?;
        lacking.into_inner().into_iter().map(object_id).collect()
    }

    pub(super) fn verify_at(place: &Place, roots: &[ObjectId]) -> Result<(), Error> {
        closure(&open(place)?, roots, &|_| false).map(drop)
    }
}

/// Makes `roots` and everything they reach but a commit's parents present in `to`, copying what
/// is missing from `from` in one pack; see [`PrivateRepo::import`](crate::git::PrivateRepo::import).
///
/// An object already in `to` has everything it reaches there, since packs arrive whole, so
/// nothing below it is looked at.
pub(super) fn import(to: &Repository, from: &Repository, roots: &[ObjectId]) -> Result<(), Error> {
    let odb = to.odb().map_err(failed("open the objects"))?;
    let objects = closure(from, roots, &|id| odb.exists(id))?;
    copy(to, from, &objects)
}

/// Returns every object `roots` reach, themselves included, but a commit's parents and the
/// commits submodules name, each once and without what is below one that `skip` says to skip.
pub(super) fn closure(
    repo: &Repository,
    roots: &[ObjectId],
    skip: &dyn Fn(Oid) -> bool,
) -> Result<Vec<Reached>, Error> {
    let what = "find what an object reaches";
    let odb = repo.odb().map_err(failed("open the objects"))?;
    let mut seen = HashSet::new();
    let mut objects = Vec::new();
    let mut next: Vec<Reached> = Vec::new();
    for root in roots {
        next.push(Reached {
            id: oid(root)?,
            path: Vec::new(),
        });
    }
    // Last in, first out, so the roots are taken in their order.
    next.reverse();
    while let Some(object) = next.pop() {
        if !seen.insert(object.id) || skip(object.id) {
            continue;
        }
        let id = object_id(object.id)?;
        let (_, kind) = present(odb.read_header(object.id), &id, what)?;
        match kind {
            ObjectType::Commit => {
                let commit = present(repo.find_commit(object.id), &id, what)?;
                next.push(Reached {
                    id: commit.tree_id(),
                    path: Vec::new(),
                });
            }
            ObjectType::Tag => {
                let tag = present(repo.find_tag(object.id), &id, what)?;
                next.push(Reached {
                    id: tag.target_id(),
                    path: Vec::new(),
                });
            }
            ObjectType::Tree => {
                let tree = present(repo.find_tree(object.id), &id, what)?;
                for entry in &tree {
                    // A submodule.
                    if entry.kind() == Some(ObjectType::Commit) {
                        continue;
                    }
                    let mut path = object.path.clone();
                    if !path.is_empty() {
                        path.push(b'/');
                    }
                    path.extend_from_slice(entry.name_bytes());
                    next.push(Reached {
                        id: entry.id(),
                        path,
                    });
                }
            }
            ObjectType::Blob | ObjectType::Any => {}
        }
        objects.push(object);
    }
    Ok(objects)
}

/// Copies `objects` from `from` into `to` in one pack, which shows as a whole.
fn copy(to: &Repository, from: &Repository, objects: &[Reached]) -> Result<(), Error> {
    if objects.is_empty() {
        return Ok(());
    }
    let mut pack = pack_of(from, objects)?;
    write_pack(to, &mut pack)
}

/// A pack of `objects` of `repo`, still to be written.
pub(super) fn pack_of<'repo>(
    repo: &'repo Repository,
    objects: &[Reached],
) -> Result<PackBuilder<'repo>, Error> {
    let what = "pack objects";
    let mut pack = repo.packbuilder().map_err(failed(what))?;
    for object in objects {
        // The name only helps to find similar objects.
        let name = std::str::from_utf8(&object.path)
            .ok()
            .filter(|name| !name.is_empty());
        pack.insert_object(object.id, name).map_err(failed(what))?;
    }
    Ok(pack)
}

/// Writes `pack` with `writer`, which puts it at `to`.
pub(super) fn write_with(
    writer: &mut impl Write,
    pack: &mut PackBuilder<'_>,
    to: &Path,
) -> Result<(), Error> {
    let mut written = Ok(());
    let packed = pack.foreach(|bytes| {
        written = writer.write_all(bytes);
        written.is_ok()
    });
    written.map_err(|err| Error::io("write a pack into", to, err))?;
    packed.map_err(failed("write a pack"))
}

/// Writes `pack` into the object database of `to`.
pub(super) fn write_pack(to: &Repository, pack: &mut PackBuilder<'_>) -> Result<(), Error> {
    let what = "write a pack";
    let odb = to.odb().map_err(failed("open the objects"))?;
    let mut writer = odb.packwriter().map_err(failed(what))?;
    write_with(&mut writer, pack, to.path())?;
    writer.commit().map_err(failed(what))?;
    Ok(())
}
