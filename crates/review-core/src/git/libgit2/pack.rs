//! Packing a private repository's objects.

use std::path::Path;

use git2::{Indexer, Odb, Repository};

use super::import::{closure, pack_of, write_with};
use super::{Libgit2, failed, open};
use crate::error::Error;
use crate::git::operations::{ObjectCounts, Place};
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

    pub(super) fn stage_pack_at(
        place: &Place,
        roots: &[ObjectId],
        staged: &Path,
    ) -> Result<String, Error> {
        let what = "write a pack";
        let repo = open(place)?;
        let objects = closure(&repo, roots, &|_| false)?;
        let mut pack = pack_of(&repo, &objects)?;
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
        let what = "open the objects";
        let odb = Odb::new().map_err(failed(what))?;
        let path = objects
            .to_str()
            .ok_or_else(|| super::refused(what, format!("{} is not UTF-8", objects.display())))?;
        odb.add_disk_alternate(path).map_err(failed(what))?;
        let alone = Repository::from_odb(odb).map_err(failed(what))?;
        closure(&alone, roots, &|_| false).map(drop)
    }
}
