//! Packs of files that several private repositories share, each through a hard link of its own.
//!
//! Every repository keeps all its objects in its own directory, and the file system keeps a pack
//! for as long as any of them has it, so nothing owns a shared pack or has to collect it.
//! Only packs of blobs alone are shared: a blob reaches nothing, so having one more never makes a
//! commit or a tree look whole that is not.
//! Packs never change once written, so linking one needs nothing from the repository it is in,
//! which may be in use; one that is gone meanwhile is not linked.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use super::PrivateRepo;
use crate::error::Error;
use crate::ids::ObjectId;
use crate::store;

/// How many bytes of files are worth a pack of their own, which another repository may link.
pub(super) const WORTH: u64 = 16 << 20;

/// The packs that private repositories may share.
#[derive(Debug, Default)]
pub(crate) struct SharedPacks {
    /// The pack directories of the repositories.
    directories: Vec<PathBuf>,
    /// The blobs of each pack looked into so far, by the pack's name, each with its size, or
    /// `None` for a pack that holds anything else.
    known: HashMap<String, Option<Vec<(ObjectId, u64)>>>,
}

impl SharedPacks {
    /// The packs of the private repositories at `repositories`.
    pub(crate) fn of(repositories: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            directories: repositories
                .into_iter()
                .map(|repository| repository.join("objects/pack"))
                .collect(),
            known: HashMap::new(),
        }
    }
}

impl PrivateRepo {
    /// Links into the object database `staged` the packs, of this repository and among `shared`,
    /// that hold enough of the blobs `needed`, by their sizes, and mostly those; takes what they
    /// hold out of `needed`, and returns the packs' names.
    ///
    /// The pack that holds the most goes first, so repositories with the same files end up with
    /// the same packs, whichever was compacted first.
    pub(super) fn link_shared(
        &self,
        shared: &mut SharedPacks,
        needed: &mut HashMap<ObjectId, u64>,
        staged: &Path,
    ) -> Result<Vec<String>, Error> {
        let own = self.objects().join("pack");
        let mut packs: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for directory in std::iter::once(&own).chain(&shared.directories) {
            for name in names(directory)? {
                packs.entry(name).or_default().push(directory.clone());
            }
        }
        let git = &self.repo().git;
        let looked = self.scratch().join(crate::random::hex(12));
        packs.retain(|name, directories| {
            shared.known.contains_key(name) || link(name, directories, &looked.join(name))
        });
        for name in packs.keys() {
            if !shared.known.contains_key(name) {
                let blobs = git.blobs_alone(self.place(), &looked.join(name))?;
                shared.known.insert(name.clone(), blobs);
            }
        }

        let mut linked = Vec::new();
        loop {
            let sizes = |(name, _): (&String, _)| {
                let blobs = shared.known.get(name)?.as_ref()?;
                let held: u64 = blobs.iter().map(|(_, size)| size).sum();
                let wanted = blobs.iter().filter_map(|(oid, _)| needed.get(oid));
                let wanted: u64 = wanted.sum();
                (wanted >= WORTH && wanted >= held / 4 * 3).then(|| (wanted, name.clone()))
            };
            let Some((_, name)) = packs.iter().filter_map(sizes).max() else {
                break;
            };
            let directories = packs.remove(&name).unwrap_or_default();
            let alone = looked.join("chosen").join(&name);
            let sound = link(&name, &directories, &alone)
                && (directories.contains(&own) || git.check_alone(self.place(), &alone).is_ok());
            if sound && link(&name, &[alone.join("pack")], staged) {
                for (oid, _) in shared.known.get(&name).into_iter().flatten().flatten() {
                    needed.remove(oid);
                }
                linked.push(name);
            }
        }
        store::remove_read_only(&looked)?;
        Ok(linked)
    }
}

#[cfg(test)]
impl PrivateRepo {
    /// Whether every object in the repository's packs has the content its ID says.
    pub(crate) fn sound(&self) -> bool {
        let objects = self.objects();
        self.repo().git.check_alone(self.place(), &objects).is_ok()
    }
}

/// The names of the packs in `directory`, without their extension.
pub(super) fn names(directory: &Path) -> Result<Vec<String>, Error> {
    let files = store::entries(directory)?.into_iter();
    Ok(files
        .filter(|file| {
            file.extension()
                .is_some_and(|extension| extension == "pack")
        })
        .filter_map(|file| Some(file.file_stem()?.to_str()?.to_owned()))
        .collect())
}

/// Links the pack `name` from the first of `directories` that has it into the object database
/// `objects`, the index last, and returns whether that worked, which it does not on a file system
/// without hard links.
fn link(name: &str, directories: &[PathBuf], objects: &Path) -> bool {
    let to = objects.join("pack");
    store::create_dir(&to).is_ok()
        && directories.iter().any(|from| {
            ["pack", "idx"].iter().all(|extension| {
                let file = format!("{name}.{extension}");
                std::fs::hard_link(from.join(&file), to.join(&file)).is_ok()
            })
        })
}
