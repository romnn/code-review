//! Contents and sizes of blobs, read one after another from a source kept open for them.

use std::collections::HashMap;

use super::Repo;
use super::cli::blobs::BatchReader;
use super::cli::check::BatchCheck;
use crate::error::Error;
use crate::ids::ObjectId;
use crate::store::InUse;

/// Blobs larger than this are treated as opaque content instead of being diffed.
pub const MAX_TEXT_BLOB_BYTES: u64 = 8 * 1024 * 1024;

/// The content of a blob as far as analysis needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blob {
    /// The full content.
    Content(Vec<u8>),
    /// The blob exceeds [`MAX_TEXT_BLOB_BYTES`]; only its size was read.
    Oversized {
        /// The size in bytes.
        size: u64,
    },
}

/// Contents of a repository's blobs, one at a time.
pub(super) trait ReadBlobs: Send {
    /// Reads the blob `oid`; see [`BlobReader::read`].
    fn read(&mut self, oid: &ObjectId) -> Result<Blob, Error>;

    /// Whether it can still answer, which an error may have ended.
    fn is_alive(&self) -> bool;
}

/// Sizes of a repository's blobs, many at a time.
pub(super) trait SizeBlobs: Send {
    /// Returns the size in bytes of each of `oids`, omitting what is missing or no blob.
    fn blob_sizes(&mut self, oids: &[&ObjectId]) -> Result<HashMap<ObjectId, u64>, Error>;
}

/// Reads the contents of a repository's blobs, one at a time.
///
/// Partial clones fetch a missing object on request, so reading every blob analysis needs also
/// makes those objects local.
pub struct BlobReader {
    blobs: Box<dyn ReadBlobs>,
    // Fields drop in order, so the reader ends before the review may be let go.
    #[expect(
        dead_code,
        reason = "it holds the review whose archive it reads open for as long as it reads"
    )]
    lease: Option<InUse>,
}

impl BlobReader {
    pub(super) fn open(repo: &Repo) -> Result<Self, Error> {
        Ok(Self {
            blobs: Box::new(BatchReader::spawn(&repo.cli)?),
            lease: repo.lease.clone(),
        })
    }

    /// Reads the blob `oid`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MissingObject`] when the object does not exist, and an error when the
    /// object is not a blob or git fails.
    pub fn read(&mut self, oid: &ObjectId) -> Result<Blob, Error> {
        self.blobs.read(oid)
    }
}

/// A lazily started [`BlobReader`] owned by one analysis, correspondence, or replay.
///
/// Spawns `git cat-file --batch` on the first blob read, never on an empty checkout, and replaces
/// a reader whose child terminated after a stream error.
pub(crate) struct LazyBlobReader {
    repo: Repo,
    reader: Option<BlobReader>,
}

impl LazyBlobReader {
    /// Creates a lazy reader that spawns its own process on first use.
    pub(crate) fn new(repo: &Repo) -> Self {
        Self {
            repo: repo.clone(),
            reader: None,
        }
    }

    /// Returns the repository this reader reads from.
    pub(crate) fn repo(&self) -> &Repo {
        &self.repo
    }

    /// Reads the blob `oid`, spawning a reader on first use.
    pub(crate) fn read(&mut self, oid: &ObjectId) -> Result<Blob, Error> {
        self.reader()?.read(oid)
    }

    #[cfg(test)]
    pub(crate) fn reader_started(&self) -> bool {
        self.reader.is_some()
    }

    /// Returns the active reader, spawning one on first use or after termination.
    pub(crate) fn reader(&mut self) -> Result<&mut BlobReader, Error> {
        let active = match self.reader.take() {
            Some(reader) if reader.blobs.is_alive() => reader,
            _ => self.repo.blob_reader()?,
        };
        Ok(self.reader.insert(active))
    }
}

/// Sizes of blobs from a source started with the first question and reused across a replay.
pub(crate) struct LazyBatchCheck {
    repo: Repo,
    sizes: Option<Box<dyn SizeBlobs>>,
}

impl LazyBatchCheck {
    pub(crate) fn new(repo: &Repo) -> Self {
        Self {
            repo: repo.clone(),
            sizes: None,
        }
    }

    /// Queries blob byte sizes for `oids`, returning an empty map on spawn or protocol failure so
    /// callers fall back to conservative ceilings.
    pub(crate) fn blob_sizes(&mut self, oids: &[&ObjectId]) -> HashMap<ObjectId, u64> {
        if oids.is_empty() {
            return HashMap::new();
        }
        let sizes = if let Some(sizes) = self.sizes.as_mut() {
            sizes
        } else {
            let Ok(check) = BatchCheck::spawn(&self.repo.cli) else {
                return HashMap::new();
            };
            self.sizes.insert(Box::new(check))
        };
        if let Ok(sizes) = sizes.blob_sizes(oids) {
            sizes
        } else {
            self.sizes = None;
            HashMap::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;

    use super::*;
    use crate::testing;

    /// A source that an error has ended.
    struct Ended;

    impl ReadBlobs for Ended {
        fn read(&mut self, oid: &ObjectId) -> Result<Blob, Error> {
            Err(Error::MissingObject(oid.clone()))
        }

        fn is_alive(&self) -> bool {
            false
        }
    }

    /// [`LazyBlobReader`] spawns nothing until the first read, reuses one child across reads, and
    /// replaces one that can no longer answer on the next read.
    #[test]
    fn lazy_blob_reader_starts_lazily_and_replaces_terminated_child() -> eyre::Result<()> {
        let dir = testing::committed(&[("a.txt", "alpha\n"), ("b.txt", "beta\n")])?;
        let oid_a = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD:a.txt"])?)?;
        let oid_b = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD:b.txt"])?)?;
        let repo = Repo::discover(dir.path())?;

        let mut lazy = LazyBlobReader::new(&repo);
        assert!(!lazy.reader_started());
        assert_eq!(lazy.read(&oid_a)?, Blob::Content(b"alpha\n".to_vec()));
        assert!(lazy.reader_started());

        lazy.reader = Some(BlobReader {
            blobs: Box::new(Ended),
            lease: None,
        });
        assert_eq!(lazy.read(&oid_b)?, Blob::Content(b"beta\n".to_vec()));
        Ok(())
    }
}
