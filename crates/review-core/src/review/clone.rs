//! A clone's identity, kept in cr's data: a random id bound to the path of the clone's common
//! git directory.
//!
//! Every worktree of a clone shares its common git directory and so its id; a clone at another
//! path has another.
//! The id of a path is never replaced, so nothing short of dropping a review makes it
//! unreachable: not a reboot or a remount that renumbers the device, not a build of cr that
//! reads the directory's creation time differently, and not a clone made anew at the path,
//! whose review continues, carrying marks only along correspondences.
//! What tells that directory apart from one made there before it guards trust instead
//! ([`directory`]): a grant holds only for the directory it was given in.
//! Nothing is written to the clone: a binding lives under `clones/` in the data directory.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{ReviewMeta, ReviewTarget};
use crate::error::Error;
use crate::git::Repo;
use crate::ids::ObjectId;
use crate::store;
use crate::store::events::CloneDirectory;
use crate::store::log::LockGuard;

/// The ref an earlier version named a clone's identity by, in the clone itself.
const LEGACY_CLONE_REF: &str = "refs/code-review/clone-id";

/// A clone's id and the common git directory it is bound to.
///
/// Earlier versions kept what the filesystem told the directory apart by as `identity`, and
/// bound a new id when it changed. A binding without it fails to parse for them, so they refuse
/// the clone rather than open another review of it or trust a grant made for another directory.
#[derive(Debug, Serialize, Deserialize)]
struct Binding {
    /// The common git directory, resolved.
    common_dir: PathBuf,
    id: ObjectId,
    /// An earlier version's identity, read only to write the binding again without it.
    #[serde(default, skip_serializing)]
    identity: Option<String>,
}

/// Where the binding of a clone is kept.
struct Located {
    /// The clone's common git directory, resolved.
    common_dir: PathBuf,
    /// The directory of every binding, `clones/` in the data directory.
    clones: PathBuf,
    /// The binding's file, named by a digest of the directory.
    file: PathBuf,
}

/// The clone `repo`'s checkout is in now.
pub(crate) struct Current {
    /// Its id, or `None` before [`ensure_clone_id`] bound one.
    pub(crate) id: Option<ObjectId>,
    /// Its common git directory.
    pub(crate) directory: CloneDirectory,
}

/// Returns the clone `repo`'s checkout is in now.
///
/// The checkout's common git directory is found anew each time, so a worktree path that
/// belongs to another clone now has that clone's id, whatever `repo` found when it was opened.
pub(crate) fn current(data_dir: &Path, repo: &Repo) -> Result<Current, Error> {
    let Located {
        common_dir, file, ..
    } = locate(data_dir, repo)?;
    Ok(Current {
        id: store::read_json::<Binding>(&file)?
            .filter(|bound| bound.common_dir == common_dir)
            .map(|bound| bound.id),
        directory: read_directory(&common_dir)?,
    })
}

/// Returns the id of the clone `repo`'s checkout is in, binding one on first use.
///
/// A path keeps its id for good, whatever directory is there now.
/// Only the first binding of a path adopts the id an earlier version kept in the clone's ref,
/// and only when a review of a checkout stored in `data_dir` has that id, its checkout is
/// still a worktree of this very clone, and no binding holds the id yet, so a copy of the
/// clone, which carries the ref too, never takes the review: not at another path, whichever is
/// opened first, nor with a worktree at the review's own path after the clone was bound.
/// Bindings are made one at a time, so of two first uses at once, the second takes the first's.
pub(crate) fn ensure_clone_id(data_dir: &Path, repo: &Repo) -> Result<ObjectId, Error> {
    let Located {
        common_dir,
        clones,
        file,
    } = locate(data_dir, repo)?;
    let _lock = LockGuard::acquire(&clones.join("bindings.lock"))?;
    let id = match store::read_json::<Binding>(&file)? {
        Some(bound) if bound.common_dir == common_dir => {
            if bound.identity.is_none() {
                return Ok(bound.id);
            }
            bound.id
        }
        // Another directory whose digest is the same.
        Some(_) => ObjectId::parse(&crate::random::hex(40))?,
        None => match adopted(data_dir, repo, &common_dir)?.filter(|legacy| !held(&clones, legacy))
        {
            Some(legacy) => legacy,
            None => ObjectId::parse(&crate::random::hex(40))?,
        },
    };
    let binding = Binding {
        common_dir,
        id: id.clone(),
        identity: None,
    };
    store::write_json_atomic(&file, &binding, "clone identity")?;
    Ok(id)
}

/// Returns what tells the common git directory of `repo`'s checkout apart from another
/// directory made at its path, which a grant of trust holds for.
pub(crate) fn directory(repo: &Repo) -> Result<CloneDirectory, Error> {
    read_directory(&common_dir(repo)?)
}

/// Returns the common git directory of `repo`'s checkout now, resolved.
fn common_dir(repo: &Repo) -> Result<PathBuf, Error> {
    let current = repo.current_common_dir()?;
    std::fs::canonicalize(&current).map_err(|err| Error::io("resolve", &current, err))
}

fn locate(data_dir: &Path, repo: &Repo) -> Result<Located, Error> {
    let common_dir = common_dir(repo)?;
    let mut name = crate::analysis::hex_digest(common_dir.to_string_lossy().as_bytes());
    name.truncate(16);
    let clones = data_dir.join("clones");
    crate::git::refuse_inside(&clones, repo)?;
    store::create_dir(&clones)?;
    Ok(Located {
        common_dir,
        file: clones.join(format!("{name}.json")),
        clones,
    })
}

/// Whether a binding in `clones` holds `id`.
///
/// Only published bindings count: a temporary file a crash left behind before its rename never
/// bound anything.
fn held(clones: &Path, id: &ObjectId) -> bool {
    std::fs::read_dir(clones)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
        })
        .any(|entry| {
            store::read_json::<Binding>(&entry.path())
                .is_ok_and(|bound| bound.is_some_and(|bound| &bound.id == id))
        })
}

/// The id an earlier version named `repo`'s clone by, when a review of a checkout stored in
/// `data_dir` has it and its checkout is a worktree of the clone whose common git directory is
/// `common_dir`, resolved.
fn adopted(data_dir: &Path, repo: &Repo, common_dir: &Path) -> Result<Option<ObjectId>, Error> {
    let Some(legacy) = repo.ref_target(LEGACY_CLONE_REF)? else {
        return Ok(None);
    };
    let reviews = data_dir.join("reviews");
    let entries = match std::fs::read_dir(&reviews) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(Error::io("read", reviews, err)),
    };
    for entry in entries {
        let entry = entry.map_err(|err| Error::io("read", &reviews, err))?;
        // A review that cannot be read, or whose checkout is gone or another clone's, is not
        // this clone's as far as anyone can tell.
        if let Ok(Some(meta)) = store::read_json::<ReviewMeta>(&entry.path().join("review.json"))
            && meta.target
                == (ReviewTarget::Checkout {
                    clone: legacy.clone(),
                })
            && let Ok(checkout) = Repo::discover(&meta.repo)
            && std::fs::canonicalize(checkout.common_dir()).is_ok_and(|its| its == common_dir)
        {
            return Ok(Some(legacy));
        }
    }
    Ok(None)
}

/// What tells the directory at `path` apart from another made there: its inode, and its
/// creation time where the filesystem keeps one, so an inode reused by a new directory still
/// differs.
#[cfg(unix)]
fn read_directory(path: &Path) -> Result<CloneDirectory, Error> {
    use std::os::unix::fs::MetadataExt as _;

    let metadata = std::fs::metadata(path).map_err(|err| Error::io("read", path, err))?;
    Ok(CloneDirectory {
        inode: metadata.ino(),
        created: created(path, &metadata),
    })
}

/// The creation time of the directory at `path`, in nanoseconds since the Unix epoch.
///
/// Read with `statx`, as std reads it only on glibc, so a musl build would see none where a
/// glibc build sees one.
#[cfg(target_os = "linux")]
fn created(path: &Path, _: &std::fs::Metadata) -> Option<u64> {
    use rustix::fs::{AtFlags, CWD, StatxFlags, statx};

    let read = statx(CWD, path, AtFlags::empty(), StatxFlags::BTIME).ok()?;
    if !StatxFlags::from_bits_retain(read.stx_mask).contains(StatxFlags::BTIME) {
        return None;
    }
    let seconds = u64::try_from(read.stx_btime.tv_sec).ok()?;
    seconds
        .checked_mul(1_000_000_000)?
        .checked_add(u64::from(read.stx_btime.tv_nsec))
}

/// The creation time of the directory `metadata` describes, in nanoseconds since the Unix
/// epoch.
#[cfg(all(unix, not(target_os = "linux")))]
fn created(_: &Path, metadata: &std::fs::Metadata) -> Option<u64> {
    let created = metadata.created().ok()?;
    u64::try_from(
        created
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos(),
    )
    .ok()
}

/// What tells the directory at `path` apart from another made there: its file index, whose
/// sequence number changes when NTFS reuses the record.
#[cfg(windows)]
fn read_directory(path: &Path) -> Result<CloneDirectory, Error> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;

    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
    };

    // Opening a directory takes the flag that backup programs open one with.
    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|err| Error::io("open", path, err))?;
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open for as long as `directory` lives, and `information` is a
    // structure of the type the call writes.
    #[expect(
        unsafe_code,
        reason = "std has no stable way to read a directory's file index"
    )]
    let read =
        unsafe { GetFileInformationByHandle(directory.as_raw_handle(), &raw mut information) };
    if read == 0 {
        return Err(Error::io("read", path, std::io::Error::last_os_error()));
    }
    let index =
        (u64::from(information.nFileIndexHigh) << 32) | u64::from(information.nFileIndexLow);
    Ok(CloneDirectory {
        inode: index,
        created: None,
    })
}
