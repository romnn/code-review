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
    /// The packs of the private repositories at `repositories`, but for those a symbolic link leads
    /// out of the data directory `data_dir`, or none on Windows, where a pack that another review
    /// reads can be neither replaced nor removed under any of its names.
    pub(crate) fn of(data_dir: &Path, repositories: impl IntoIterator<Item = PathBuf>) -> Self {
        let directories = repositories.into_iter().map(|at| at.join("objects/pack"));
        Self {
            directories: directories
                .filter(|packs| cfg!(unix) && store::contained(data_dir, packs))
                .collect(),
            known: HashMap::new(),
        }
    }

    /// Which of the packs `names` holds the most of the blobs `needed`, by their sizes, among those
    /// that hold enough of them and little else.
    fn best<'names>(
        &self,
        names: impl Iterator<Item = &'names String>,
        needed: &HashMap<ObjectId, u64>,
    ) -> Option<String> {
        let mut best = None;
        for name in names {
            let Some(Some(blobs)) = self.known.get(name) else {
                continue;
            };
            let (mut held, mut wanted) = (0, 0);
            for (oid, size) in blobs {
                held += size;
                if needed.contains_key(oid) {
                    wanted += size;
                }
            }
            if wanted >= WORTH && wanted >= held / 4 * 3 {
                best = best.max(Some((wanted, name)));
            }
        }
        best.map(|(_, name)| name.clone())
    }
}

/// A pack linked into a staging directory.
pub(super) struct Linked {
    /// Its name, without an extension.
    pub(super) name: String,
    /// Whether it is the repository's own, where it stays.
    pub(super) own: bool,
}

impl PrivateRepo {
    /// Links into the object database `staged` the packs, of this repository and among `shared`,
    /// that hold enough of the blobs `needed`, by their sizes, and mostly those, and takes what
    /// they hold out of `needed`.
    ///
    /// Each was read whole and compared with its object IDs, the repository's own too, since what
    /// it holds goes everywhere else. One that cannot be read is passed over.
    pub(super) fn link_shared(
        &self,
        shared: &mut SharedPacks,
        needed: &mut HashMap<ObjectId, u64>,
        staged: &Path,
    ) -> Result<Vec<Linked>, Error> {
        let git = &self.repo().git;
        let own = self.objects().join("pack");
        // A pack is named after an object ID of the repository's format.
        let format = needed.keys().next().map(|oid| oid.as_str().len());
        let mut packs: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for directory in std::iter::once(&own).chain(&shared.directories) {
            // What cannot be listed offers nothing.
            for name in names(directory).unwrap_or_default() {
                if name.strip_prefix("pack-").map(str::len) == format {
                    packs.entry(name).or_default().push(directory.clone());
                }
            }
        }
        let looked = self.scratch().join(crate::random::hex(12));
        for (name, directories) in &packs {
            if !shared.known.contains_key(name) {
                let blobs = directories.iter().find_map(|directory| {
                    let alone = link(name, directory, &looked)?;
                    let blobs = git.blobs_alone(self.place(), &alone).ok()?;
                    // An older git lists nothing of a pack whose index is damaged.
                    (blobs != Some(Vec::new())).then_some(blobs)
                });
                shared.known.insert(name.clone(), blobs.flatten());
            }
        }

        let mut linked = Vec::new();
        // The pack that holds the most goes first.
        while let Some(name) = shared.best(packs.keys(), needed) {
            let directories = packs.remove(&name).unwrap_or_default();
            let sound = directories.into_iter().find_map(|directory| {
                let alone = link(&name, &directory, &looked)?;
                git.check_alone(self.place(), &alone).ok()?;
                Some((alone, directory == own))
            });
            let Some((alone, own)) = sound else {
                continue;
            };
            store::create_dir(&staged.join("pack"))?;
            for file in files(&name) {
                super::compact::rename(
                    &alone.join("pack").join(&file),
                    &staged.join("pack").join(&file),
                )?;
            }
            for (oid, _) in shared.known.get(&name).into_iter().flatten().flatten() {
                needed.remove(oid);
            }
            linked.push(Linked { name, own });
        }
        store::remove_read_only(&looked)?;
        Ok(linked)
    }
}

#[cfg(all(test, unix))]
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
        .filter_map(|file| {
            let name = file.file_name()?.to_str()?.strip_suffix(".pack")?;
            Some(name.to_owned())
        })
        .collect())
}

/// The files of the pack `name`, the index last, since git takes a pack for one once that is there.
pub(super) fn files(name: &str) -> [String; 2] {
    ["pack", "idx"].map(|extension| format!("{name}.{extension}"))
}

/// Links the pack `name` in `directory` into an object database of its own under `looked`, or
/// returns `None` where a file of it is gone, the file system has no hard links, or a file is a
/// symbolic link, whose target the archive would not keep.
fn link(name: &str, directory: &Path, looked: &Path) -> Option<PathBuf> {
    let alone = looked.join(crate::random::hex(12));
    store::create_dir(&alone.join("pack")).ok()?;
    for file in files(name) {
        let from = directory.join(&file);
        std::fs::symlink_metadata(&from)
            .ok()
            .filter(std::fs::Metadata::is_file)?;
        std::fs::hard_link(from, alone.join("pack").join(&file)).ok()?;
    }
    Some(alone)
}
