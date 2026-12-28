//! Keeping a private repository to what its refs reach: every snapshot they pin, whole and
//! without its parents, in one pack with deltas.
//!
//! Only a process that holds the review's lease alone compacts, so nothing else reads or writes
//! the repository meanwhile (see [`crate::store::InUse`]).
//! Git only writes the new pack, into a directory of its own; cr installs it beside the packs it
//! replaces and only then removes those and the loose objects, so a compaction cut short at any
//! point leaves every pinned object readable.

use std::ffi::OsStr;
use std::path::Path;

use super::PrivateRepo;
use super::operations::ObjectCounts;
use crate::error::Error;
use crate::ids::ObjectId;
use crate::store;

/// Loose objects beyond which a repository is due to be compacted, as git's `gc.auto` has it.
const LOOSE_OBJECTS: u64 = 6700;

/// Packs beyond which a repository is due to be compacted, as git's `gc.autoPackLimit` has it.
const PACKS: u64 = 50;

/// The file that names the packs the last compaction left, one per line, written once it is done,
/// so a repository a compaction never finished, such as one a move from an earlier version filled
/// with packs without deltas, is due.
///
/// Earlier versions left it empty.
const COMPACTED: &str = "compacted";

/// Where a compaction stands, for a test to cut it short there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(strum::EnumIter))]
pub(crate) enum Step {
    /// The new pack is written in its own directory; nothing is installed.
    Staged,
    /// The new pack is installed beside the packs it replaces.
    Installed,
    /// One of the packs it replaces is removed.
    Removed,
}

impl PrivateRepo {
    /// Whether the repository is due to be compacted: when no compaction of it ever finished,
    /// when it holds more loose objects or packs than git's own thresholds for collecting
    /// garbage allow, or, when space is `pressed`, when it holds anything but what the last
    /// compaction left.
    pub(crate) fn compaction_due(&self, pressed: bool) -> Result<bool, Error> {
        let marker = self.path().join(COMPACTED);
        let left = match std::fs::read_to_string(&marker) {
            Ok(left) => left,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(source) => return Err(Error::io("read", marker, source)),
        };
        let ObjectCounts { loose, packs } = self.repo().git.object_counts(self.place())?;
        Ok(if pressed {
            loose > 0 || !self.packs()?.iter().map(String::as_str).eq(left.lines())
        } else {
            loose > LOOSE_OBJECTS || packs > PACKS
        })
    }

    /// The file names of the repository's packs, in order.
    fn packs(&self) -> Result<Vec<String>, Error> {
        let mut packs: Vec<String> = store::entries(&self.objects().join("pack"))?
            .iter()
            .filter(|file| {
                file.extension()
                    .is_some_and(|extension| extension == "pack")
            })
            .filter_map(|file| Some(file.file_name()?.to_str()?.to_owned()))
            .collect();
        packs.sort();
        Ok(packs)
    }

    /// Packs every object `roots` reach, without a commit's parents, into one pack with deltas,
    /// and removes every other pack and loose object; the caller holds the review's lease alone.
    ///
    /// Git writes the pack into a directory under [`Self::scratch`], where it is checked to
    /// hold every root whole; cr then installs it and only then removes what it replaces.
    /// `step` runs at each [`Step`], and an error it returns ends the compaction there, as
    /// when cr is killed, leaving the directory for the next open to sweep.
    ///
    /// # Errors
    ///
    /// Returns an error when a root is not whole, or git or the file system fails.
    pub(crate) fn compact(
        &self,
        roots: &[ObjectId],
        step: &mut dyn FnMut(Step) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let pack_dir = self.objects().join("pack");
        let kept = if roots.is_empty() {
            None
        } else {
            let staged = self.scratch().join(crate::random::hex(12));
            let staged_packs = staged.join("pack");
            let name = self
                .repo()
                .git
                .stage_pack(self.place(), roots, &staged_packs)?;
            step(Step::Staged)?;
            self.repo().git.verify_alone(self.place(), &staged, roots)?;
            // What was checked replaces whatever has its name, the index last, since git takes
            // a pack for one once its index is there.
            for extension in ["pack", "rev", "idx"] {
                let file = format!("{name}.{extension}");
                let from = staged_packs.join(&file);
                if from.exists() {
                    install(&from, &pack_dir.join(&file))?;
                }
            }
            sync_dir(&pack_dir)?;
            step(Step::Installed)?;
            store::remove_read_only(&staged)?;
            Some(name)
        };
        let files = store::entries(&pack_dir)?;
        let mut replaced: Vec<&OsStr> = files
            .iter()
            .filter(|file| {
                file.extension()
                    .is_some_and(|extension| extension == "pack")
            })
            .filter_map(|file| file.file_stem())
            .filter(|name| kept.as_deref().is_none_or(|kept| *name != kept))
            .collect();
        replaced.sort();
        for name in replaced {
            // The index first, so git stops taking the pack for one before it goes.
            store::remove_read_only(&pack_dir.join(name).with_extension("idx"))?;
            for file in files.iter().filter(|file| file.file_stem() == Some(name)) {
                store::remove_read_only(file)?;
            }
            step(Step::Removed)?;
        }
        for directory in store::entries(&self.objects())? {
            let loose = directory
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.len() == 2 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
                });
            if loose {
                store::remove_read_only(&directory)?;
            }
        }
        store::write_atomic(
            &self.path().join(COMPACTED),
            self.packs()?.join("\n").as_bytes(),
        )
    }
}

/// Moves the file `from`, which git wrote, to `to`, replacing any file there, once its content
/// is on disk; on Windows the move itself is too, and on Unix the caller syncs the directory.
fn install(from: &Path, to: &Path) -> Result<(), Error> {
    // Git writes its packs read-only, which Windows refuses to flush or replace.
    store::make_writable(from)?;
    if to.exists() {
        store::make_writable(to)?;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(from)
        .and_then(|file| file.sync_all())
        .map_err(|source| Error::io("sync", from, source))?;
    rename(from, to)
}

cfg_select! {
    windows => {
        /// Moves the file `from` to `to`, replacing any file there, with the move itself on disk.
        fn rename(from: &Path, to: &Path) -> Result<(), Error> {
            use std::os::windows::ffi::OsStrExt as _;

            use windows_sys::Win32::Storage::FileSystem::{
                MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
            };

            // Extended-length, as `std::fs::rename` passes them, so a path past `MAX_PATH` moves.
            let wide = |path: &Path| -> Result<Vec<u16>, Error> {
                let absolute = std::path::absolute(path)
                    .map_err(|source| Error::io("resolve", path, source))?;
                let absolute: Vec<u16> = absolute.as_os_str().encode_wide().collect();
                let mut extended = extended_length(&absolute);
                extended.push(0);
                Ok(extended)
            };
            let from_wide = wide(from)?;
            let to_wide = wide(to)?;
            // SAFETY: both are NUL-terminated wide strings that live through the call.
            #[expect(
                unsafe_code,
                reason = "std has no way to rename a file through to the disk"
            )]
            let moved = unsafe {
                MoveFileExW(
                    from_wide.as_ptr(),
                    to_wide.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            if moved == 0 {
                return Err(Error::io("move", from, std::io::Error::last_os_error()));
            }
            Ok(())
        }
    }
    _ => {
        /// Moves the file `from` to `to`, replacing any file there.
        fn rename(from: &Path, to: &Path) -> Result<(), Error> {
            std::fs::rename(from, to).map_err(|source| Error::io("move", from, source))
        }
    }
}

/// `absolute`, an absolute Windows path in UTF-16, as an extended-length one, which Windows
/// takes past `MAX_PATH`, as Rust's own file functions make it: `\\?\` before a drive's path
/// and in place of a device path's `\\.\`, `\\?\UNC\` in place of the `\\` that starts a
/// share's, and one already extended as it is.
#[cfg(any(windows, test))]
fn extended_length(absolute: &[u16]) -> Vec<u16> {
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().collect() };
    if absolute.starts_with(&wide(r"\\?\")) {
        return absolute.to_vec();
    }
    if let Some(device) = absolute.strip_prefix(wide(r"\\.\").as_slice()) {
        return [wide(r"\\?\").as_slice(), device].concat();
    }
    match absolute.strip_prefix(wide(r"\\").as_slice()) {
        Some(share) => [wide(r"\\?\UNC\").as_slice(), share].concat(),
        None => [wide(r"\\?\").as_slice(), absolute].concat(),
    }
}

/// Makes the entries of the directory at `path` durable, as renames into it are not by
/// themselves on Unix; Windows makes a rename durable by itself.
fn sync_dir(path: &Path) -> Result<(), Error> {
    if cfg!(unix) {
        std::fs::File::open(path)
            .and_then(|directory| directory.sync_all())
            .map_err(|source| Error::io("sync", path, source))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A drive's path, a device's and a share's become extended-length, and one already
    /// extended stays.
    #[test]
    fn windows_paths_become_extended_length() {
        let wide = |text: &str| -> Vec<u16> { text.encode_utf16().collect() };
        for (path, extended) in [
            (r"C:\data\pack-aa.idx", r"\\?\C:\data\pack-aa.idx"),
            (
                r"\\server\share\pack-aa.idx",
                r"\\?\UNC\server\share\pack-aa.idx",
            ),
            (r"\\?\C:\data\pack-aa.idx", r"\\?\C:\data\pack-aa.idx"),
            (r"\\.\C:\data\pack-aa.idx", r"\\?\C:\data\pack-aa.idx"),
        ] {
            assert_eq!(extended_length(&wide(path)), wide(extended), "{path}");
        }
    }
}
