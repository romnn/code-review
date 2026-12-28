//! Packing a private repository's objects.

use std::path::Path;

use git2::{Indexer, ObjectType, Odb, Oid, Repository};

use super::import::{Reached as Listed, closure, pack_of, write_with};
use super::{Libgit2, failed, object_id, oid, open};
use crate::error::Error;
use crate::git::operations::{ObjectCounts, Place, Reached};
use crate::ids::ObjectId;
use crate::store;

impl Libgit2 {
    pub(super) fn object_counts_at(place: &Place) -> Result<ObjectCounts, Error> {
        let mut counts = ObjectCounts { loose: 0, packs: 0 };
        for directory in store::entries(&place.paths.git_dir.join("objects"))? {
            let name = directory.file_name().and_then(|name| name.to_str());
            match name {
                Some("pack") => {
                    let packs = store::entries(&directory)?;
                    let packs = packs
                        .iter()
                        .filter(|file| file.extension().is_some_and(|ext| ext == "idx"));
                    counts.packs = packs.count() as u64;
                }
                Some(name) if name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit()) => {
                    counts.loose += store::entries(&directory)?.len() as u64;
                }
                _ => {}
            }
        }
        Ok(counts)
    }

    pub(super) fn reach_at(place: &Place, roots: &[ObjectId]) -> Result<Vec<Reached>, Error> {
        let repo = open(place)?;
        let odb = repo.odb().map_err(failed("open the objects"))?;
        let objects = closure(&repo, roots, &|_| false)?;
        let objects = objects.into_iter().map(|Listed { id, path }| {
            Ok(Reached {
                oid: object_id(id)?,
                path,
                blob: blob_size(&odb, id)?,
            })
        });
        objects.collect()
    }

    pub(super) fn stage_pack_at(
        place: &Place,
        objects: &[&Reached],
        staged: &Path,
    ) -> Result<String, Error> {
        let what = "write a pack";
        let repo = open(place)?;
        let objects = objects.iter().map(|object| {
            Ok(Listed {
                id: oid(&object.oid)?,
                path: object.path.clone(),
            })
        });
        let mut pack = pack_of(&repo, &objects.collect::<Result<Vec<_>, Error>>()?)?;
        store::create_dir(staged)?;
        // A private repository leaves out the parents of commits and the commits of submodules on
        // purpose, so the indexer must not look for what the objects reach; `verify_alone_at` looks
        // for every tree and blob of the snapshots.
        let mut indexer = Indexer::new(None, staged, 0o444, false).map_err(failed(what))?;
        write_with(&mut indexer, &mut pack, staged)?;
        let name = indexer.commit().map_err(failed(what))?;
        Ok(format!("pack-{name}"))
    }

    pub(super) fn verify_alone_at(objects: &Path, roots: &[ObjectId]) -> Result<(), Error> {
        let alone = Repository::from_odb(alone(objects)?).map_err(failed("open the objects"))?;
        closure(&alone, roots, &|_| false).map(drop)
    }

    pub(super) fn blobs_alone_at(objects: &Path) -> Result<Option<Vec<(ObjectId, u64)>>, Error> {
        let odb = alone(objects)?;
        let ids = all(&odb)?.into_iter();
        ids.map(|id| {
            let oid = object_id(id)?;
            Ok(blob_size(&odb, id)?.map(|size| (oid, size)))
        })
        .collect()
    }

    pub(super) fn check_alone_at(objects: &Path) -> Result<(), Error> {
        let odb = alone(objects)?;
        for id in all(&odb)? {
            // It compares what it reads with the ID.
            odb.read(id).map_err(failed("read an object"))?;
        }
        Ok(())
    }
}

/// The object database at `objects` alone.
fn alone(objects: &Path) -> Result<Odb<'static>, Error> {
    let what = "open the objects";
    let odb = Odb::new().map_err(failed(what))?;
    let path = objects
        .to_str()
        .ok_or_else(|| super::refused(what, format!("{} is not UTF-8", objects.display())))?;
    odb.add_disk_alternate(path).map_err(failed(what))?;
    Ok(odb)
}

/// The ID of every object in `odb`.
fn all(odb: &Odb<'_>) -> Result<Vec<Oid>, Error> {
    let mut ids = Vec::new();
    odb.foreach(|id| {
        ids.push(*id);
        true
    })
    .map_err(failed("list the objects"))?;
    Ok(ids)
}

/// The size of the object `id` of `odb` when it is a blob.
fn blob_size(odb: &Odb<'_>, id: Oid) -> Result<Option<u64>, Error> {
    let (size, kind) = odb.read_header(id).map_err(failed("read an object"))?;
    Ok((kind == ObjectType::Blob).then_some(size as u64))
}
