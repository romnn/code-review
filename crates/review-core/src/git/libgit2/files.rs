//! The files of a checkout, as they go into a tree.

use std::path::{Path, PathBuf};

use git2::{ErrorCode, Index, IndexEntry, IndexTime, Oid, Repository};

use super::endings::{Endings, is_text_with_crlf};
use super::failed;
use crate::error::Error;

pub(super) const FILE: u32 = 0o100_644;
const EXECUTABLE: u32 = 0o100_755;
pub(super) const SYMLINK: u32 = 0o120_000;
pub(super) const GITLINK: u32 = 0o160_000;

/// A path that cannot be read as it is on disk.
pub(super) struct Unreadable;

/// The files below `work_tree`, whose `index` says what they were staged as.
pub(super) struct Files<'a> {
    /// The repository that takes their contents.
    memory: &'a Repository,
    index: &'a Index,
    work_tree: &'a Path,
    /// Whether a file on disk says that it is executable.
    file_mode: bool,
    /// Whether symbolic links are links on disk, and not files with their targets.
    symlinks: bool,
}

impl<'a> Files<'a> {
    pub(super) fn new(
        memory: &'a Repository,
        index: &'a Index,
        work_tree: &'a Path,
    ) -> Result<Self, Error> {
        let what = "read the configuration";
        let mut config = memory.config().map_err(failed(what))?;
        let config = config.snapshot().map_err(failed(what))?;
        Ok(Self {
            memory,
            index,
            work_tree,
            file_mode: cfg!(unix) && config.get_bool("core.filemode").unwrap_or(true),
            symlinks: config.get_bool("core.symlinks").unwrap_or(true),
        })
    }

    /// Where `path` is on disk.
    pub(super) fn at(&self, path: &[u8]) -> PathBuf {
        self.work_tree.join(os_path(path))
    }

    /// Whether every path above `path` is a folder, and none a link to one.
    pub(super) fn in_folders(&self, path: &[u8]) -> bool {
        let path = os_path(path);
        let above = path.ancestors().skip(1);
        above
            .filter(|folder| !folder.as_os_str().is_empty())
            .all(|folder| {
                let folder = self.work_tree.join(folder).symlink_metadata();
                folder.is_ok_and(|folder| folder.is_dir())
            })
    }

    /// The text of the file of rules at `path`, such as a `.gitattributes`, or `None` where git would
    /// read none on disk: there is no file, or a link leads to it.
    pub(super) fn rules(&self, path: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let at = self.at(path);
        let is_file = || at.symlink_metadata().is_ok_and(|file| file.is_file());
        if self.in_folders(path) && is_file() {
            read_rules(&at)
        } else {
            Ok(None)
        }
    }

    /// Writes what is on disk at `path` into the objects of the repository, with its line `endings`
    /// changed, and returns its entry of the index, or `None` when nothing is there.
    pub(super) fn stage(
        &self,
        path: &[u8],
        endings: Endings,
    ) -> Result<Option<IndexEntry>, Unreadable> {
        // A link that took the place of a folder may lead out of the checkout.
        if !self.in_folders(path) {
            return Err(Unreadable);
        }
        let at = self.at(path);
        let metadata = match at.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(Unreadable),
        };
        let kind = metadata.file_type();
        let (mode, id) = if kind.is_symlink() {
            let target = std::fs::read_link(&at).map_err(|_| Unreadable)?;
            (
                SYMLINK,
                self.memory.blob(target.as_os_str().as_encoded_bytes()),
            )
        } else if kind.is_dir() {
            // A repository of its own is recorded by its commit; without one, there is nothing to
            // record.
            (GITLINK, Ok(commit_of(&at)?.ok_or(Unreadable)?))
        } else if kind.is_file() {
            let mode = self.mode(path, &metadata);
            let bytes = std::fs::read(&at).map_err(|_| Unreadable)?;
            let bytes = if mode == SYMLINK {
                bytes
            } else {
                endings.clean(bytes, || self.is_staged_with_crlf(path))
            };
            (mode, self.memory.blob(&bytes))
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
            id: id.map_err(|_| Unreadable)?,
            flags: 0,
            flags_extended: 0,
            path: path.to_vec(),
        }))
    }

    /// Whether the file of `entry` holds on disk, byte for byte, what it is staged with.
    pub(super) fn holds_what_is_staged(&self, entry: &IndexEntry) -> bool {
        let blob = self.memory.find_blob(entry.id);
        let bytes = std::fs::read(self.at(&entry.path));
        blob.is_ok_and(|blob| bytes.is_ok_and(|bytes| blob.content() == bytes))
    }

    /// Whether `path` is staged as text with a CRLF.
    fn is_staged_with_crlf(&self, path: &[u8]) -> bool {
        let entry = self.index.get_path(&os_path(path), 0);
        let blob = entry.and_then(|entry| self.memory.find_blob(entry.id).ok());
        blob.is_some_and(|blob| is_text_with_crlf(blob.content()))
    }

    /// The mode of the file or symbolic link at `path`, or the one it is staged with where the file
    /// system cannot tell.
    pub(super) fn mode(&self, path: &[u8], metadata: &std::fs::Metadata) -> u32 {
        if metadata.is_symlink() {
            return SYMLINK;
        }
        let staged = self.index.get_path(&os_path(path), 0);
        let staged = staged.map(|entry| entry.mode);
        if staged == Some(SYMLINK) && !self.symlinks {
            return SYMLINK;
        }
        let executable = if self.file_mode {
            is_executable(metadata)
        } else {
            staged == Some(EXECUTABLE)
        };
        if executable { EXECUTABLE } else { FILE }
    }
}

/// The `text` of a file without a byte order mark.
pub(super) fn without_mark(text: &[u8]) -> &[u8] {
    text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(text)
}

/// Reads a file of rules for git, without a byte order mark, or `None` where git goes on without
/// it: there is none, or the user may not read it.
pub(super) fn read_rules(file: &Path) -> Result<Option<Vec<u8>>, Error> {
    match std::fs::read(file) {
        Ok(text) => Ok(Some(without_mark(&text).to_vec())),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::NotADirectory
                    | std::io::ErrorKind::IsADirectory
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(Error::io("read", file, err)),
    }
}

/// Whether its owner may run the file, which only Unix knows of one.
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    cfg_select! {
        unix => {
            use std::os::unix::fs::PermissionsExt as _;
            metadata.permissions().mode() & 0o100 != 0
        }
        _ => {
            let _: &std::fs::Metadata = metadata;
            false
        }
    }
}

/// The commit checked out in the repository at `path`, or `None` where there is no repository or
/// it has no commit yet.
pub(super) fn commit_of(path: &Path) -> Result<Option<Oid>, Unreadable> {
    let head = Repository::open(path).and_then(|repo| Ok(repo.head()?.target()));
    match head {
        Ok(commit) => Ok(commit),
        Err(err) if matches!(err.code(), ErrorCode::NotFound | ErrorCode::UnbornBranch) => Ok(None),
        Err(_) => Err(Unreadable),
    }
}

/// `path` as the operating system has it: exactly on Unix, and as UTF-8 elsewhere.
pub(super) fn os_path(path: &[u8]) -> PathBuf {
    cfg_select! {
        unix => {
            use std::os::unix::ffi::OsStrExt as _;
            std::ffi::OsStr::from_bytes(path).into()
        }
        _ => String::from_utf8_lossy(path).into_owned().into(),
    }
}
