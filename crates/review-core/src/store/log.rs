//! The append-only event log: one newline-terminated JSON record per event.
//!
//! Writers serialize through `review.lock` and make each append complete or absent: the record and
//! its newline go out in one `write_all` followed by `sync_data` before success is reported.
//! A trailing record without a newline was never acknowledged, so the next writer truncates it.
//! Readers hold a shared lock on `review.lock` while they read, so they never observe a
//! truncation or an append in progress, and they only advance past complete records.
//!
//! The log only grows, so a reader keeps its place and a writer appends after what a reader
//! showed.
//! Another log in its place, such as a backup restored, breaks both: readers notice it where they
//! cheaply can, and a writer given what a reader read refuses to touch a log that no longer starts
//! with it, so a review ends rather than mixing two logs.

use sha2::{Digest as _, Sha256};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use super::ReviewDir;
use super::events::Event;
use crate::error::Error;

/// Holds `review.lock` until dropped: exclusively for writers, shared for readers.
pub struct LockGuard {
    file: File,
}

impl LockGuard {
    fn open(path: &Path) -> Result<File, std::io::Error> {
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
    }

    /// Blocks until the lock file at `path` is held exclusively.
    pub(crate) fn acquire(path: &Path) -> Result<Self, Error> {
        let file = Self::open(path).map_err(|source| Error::io("open", path, source))?;
        file.lock()
            .map_err(|source| Error::io("lock", path, source))?;
        Ok(Self { file })
    }

    /// Blocks until the lock file at `path` is held shared, or returns `None` when the review
    /// directory does not exist yet.
    fn acquire_shared(path: &Path) -> Result<Option<Self>, Error> {
        let file = match Self::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(Error::io("open", path, source)),
        };
        file.lock_shared()
            .map_err(|source| Error::io("lock", path, source))?;
        Ok(Some(Self { file }))
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        // Closing the file releases the lock as well; an explicit unlock only makes it prompt.
        if let Err(err) = self.file.unlock() {
            // ast-grep-ignore: no-explicit-drop
            drop(err);
        }
    }
}

/// How much of a log was read, with a digest of those bytes, which tells whether a log still
/// starts with them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Prefix {
    length: u64,
    digest: [u8; 32],
}

impl Prefix {
    /// The prefix that is all of `bytes`.
    pub(crate) fn of(bytes: &[u8]) -> Self {
        Self::digested(bytes.len(), &Sha256::new_with_prefix(bytes))
    }

    /// The prefix of `length` bytes, all that `digest` took in.
    fn digested(length: usize, digest: &Sha256) -> Self {
        Self {
            length: u64::try_from(length).unwrap_or(u64::MAX),
            digest: digest.clone().finalize().into(),
        }
    }

    /// The prefix of a log nothing was read from.
    pub(crate) fn empty() -> Self {
        Self::of(&[])
    }

    /// Returns how many bytes were read.
    pub(crate) fn length(&self) -> u64 {
        self.length
    }
}

/// The records appended to a log after a prefix of it, and the prefix of its complete records
/// they end.
#[derive(Debug)]
pub(crate) struct Appended {
    /// The records, in log order.
    pub events: Vec<Event>,
    /// The log's complete records, the ones a history extended by `events` has read.
    pub prefix: Prefix,
}

/// The log opened for appending, valid only while the lock is held.
pub(crate) struct LogWriter<'lock> {
    path: PathBuf,
    file: File,
    _lock: &'lock LockGuard,
}

impl<'lock> LogWriter<'lock> {
    /// Opens the log under `lock`, truncates an unacknowledged trailing record, and returns
    /// as well the event of every complete record.
    pub(crate) fn open(path: &Path, lock: &'lock LockGuard) -> Result<(Self, Vec<Event>), Error> {
        let (mut writer, bytes) = Self::read(path, lock)?;
        let complete = writer.acknowledged(&bytes)?;
        let events = parse_records(path, complete, || 0)?;
        Ok((writer, events))
    }

    /// Opens the log as [`Self::open`] does, only while it still starts with `shown`, what a
    /// reader read for the caller to act on, and otherwise touches nothing; returns as well
    /// what was appended after `shown`, which a history read from `shown` extends to the log
    /// as it is now.
    ///
    /// It digests the log once and parses only what was appended, so what it costs beyond
    /// reading the log is the check that the log was not replaced.
    ///
    /// # Errors
    ///
    /// Returns [`Error::LogReplaced`] when the log no longer starts with `shown`.
    pub(crate) fn open_after(
        path: &Path,
        lock: &'lock LockGuard,
        shown: &Prefix,
    ) -> Result<(Self, Appended), Error> {
        let (mut writer, bytes) = Self::read(path, lock)?;
        let replaced = || Error::LogReplaced {
            path: path.to_path_buf(),
        };
        let read = usize::try_from(shown.length)
            .ok()
            .and_then(|length| bytes.get(..length))
            .ok_or_else(replaced)?;
        let mut digest = Sha256::new_with_prefix(read);
        if Prefix::digested(read.len(), &digest) != *shown {
            return Err(replaced());
        }
        let complete = writer.acknowledged(&bytes)?;
        let appended = complete.get(read.len()..).unwrap_or_default();
        digest.update(appended);
        let appended = Appended {
            events: parse_records(path, appended, || split_records(read).count())?,
            prefix: Prefix::digested(complete.len(), &digest),
        };
        Ok((writer, appended))
    }

    /// Opens the log's file under `lock` and returns as well everything in it.
    fn read(path: &Path, lock: &'lock LockGuard) -> Result<(Self, Vec<u8>), Error> {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .map_err(|source| Error::io("open", path, source))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|source| Error::io("read", path, source))?;
        let writer = Self {
            path: path.to_path_buf(),
            file,
            _lock: lock,
        };
        Ok((writer, bytes))
    }

    /// Truncates the unacknowledged trailing record that `bytes`, everything in the log, may
    /// end with, and returns the complete records before it.
    fn acknowledged<'bytes>(&mut self, bytes: &'bytes [u8]) -> Result<&'bytes [u8], Error> {
        let complete = bytes
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |newline| newline + 1);
        if complete < bytes.len() {
            self.file
                .set_len(u64::try_from(complete).unwrap_or(u64::MAX))
                .map_err(|source| Error::io("truncate", &self.path, source))?;
            self.file
                .sync_data()
                .map_err(|source| Error::io("sync", &self.path, source))?;
        }
        Ok(bytes.get(..complete).unwrap_or_default())
    }

    /// Appends `events` in one write and syncs them to disk before returning, so many take no
    /// longer than one; when the write fails, the log stays as it was.
    pub(crate) fn append(&mut self, events: &[Event]) -> Result<(), Error> {
        let mut records = Vec::new();
        for event in events {
            serde_json::to_writer(&mut records, event).map_err(|source| Error::Encode {
                what: "event",
                source,
            })?;
            records.push(b'\n');
        }
        let end = self
            .file
            .seek(SeekFrom::End(0))
            .map_err(|source| Error::io("seek", &self.path, source))?;
        if let Err(source) = self.file.write_all(&records) {
            // Some of them may be in the log already.
            self.file.set_len(end).ok();
            return Err(Error::io("append to", &self.path, source));
        }
        self.file
            .sync_data()
            .map_err(|source| Error::io("sync", &self.path, source))?;
        Ok(())
    }
}

/// Parses complete records; `before` counts the log's records before them, which only the line
/// number of an error message asks for.
fn parse_records(
    path: &Path,
    bytes: &[u8],
    before: impl Fn() -> usize,
) -> Result<Vec<Event>, Error> {
    split_records(bytes)
        .enumerate()
        .map(|(offset, record)| {
            serde_json::from_slice(record).map_err(|source| Error::CorruptLog {
                path: path.to_path_buf(),
                line: before() + offset + 1,
                source,
            })
        })
        .collect()
}

/// The records `bytes` hold, each with its newline.
fn split_records(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes.split_inclusive(|&byte| byte == b'\n')
}

/// A reader that follows a review's log as it grows.
///
/// Each poll holds a shared lock on `review.lock`, so no writer can truncate or append while it
/// reads.
/// It advances only past complete records and keeps nothing of an incomplete trailing line (left by
/// a writer that died), so a partial record that a later writer truncates and replaces is read
/// correctly once complete.
/// It reads on only while the log is the one it read, as far as it can tell cheaply: the same
/// file where the platform tells files apart, at least as long, and ending what it read with
/// the same bytes.
#[derive(Debug, Clone)]
pub struct LogTail {
    path: PathBuf,
    lock: PathBuf,
    offset: u64,
    lines: usize,
    /// The last [`SUFFIX`] bytes read, which end the log at `offset`.
    suffix: Vec<u8>,
    /// The digest of every byte read.
    digest: Sha256,
    /// The file read, once one was.
    file: Option<FileId>,
}

/// How many of the bytes it read last a [`LogTail`] checks are still there.
const SUFFIX: usize = 64;

cfg_select! {
    unix => {
        /// A file's identity: its device and inode.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        struct FileId {
            device: u64,
            inode: u64,
        }

        impl FileId {
            fn of(metadata: &Metadata) -> Self {
                use std::os::unix::fs::MetadataExt as _;
                Self {
                    device: metadata.dev(),
                    inode: metadata.ino(),
                }
            }
        }
    }
    _ => {
        /// A file's identity where the platform has no device and inode: nothing, so that every
        /// file is the same.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        struct FileId {}

        impl FileId {
            fn of(_metadata: &Metadata) -> Self {
                Self {}
            }
        }
    }
}

impl LogTail {
    /// Starts reading the log of the review in `dir` from the beginning.
    #[must_use]
    pub fn new(dir: &ReviewDir) -> Self {
        Self {
            path: dir.events(),
            lock: dir.lock(),
            offset: 0,
            lines: 0,
            suffix: Vec::new(),
            digest: Sha256::new(),
            file: None,
        }
    }

    /// Returns how much of the log was read, with a digest of it.
    pub(crate) fn prefix(&self) -> Prefix {
        Prefix {
            length: self.offset,
            digest: self.digest.clone().finalize().into(),
        }
    }

    /// Returns the byte offset just past the last complete record read.
    #[must_use]
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Reads the complete records appended since the last call.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptLog`] for a corrupt complete record, and [`Error::LogReplaced`]
    /// when the log is not the one read: gone, shorter, another file, or no longer ending what
    /// was read as it did.
    /// Blocks while a writer holds the lock.
    #[tracing::instrument(name = "read_log", skip_all)]
    pub fn poll(&mut self) -> Result<Vec<Event>, Error> {
        let Some(_lock) = LockGuard::acquire_shared(&self.lock)? else {
            return Ok(Vec::new());
        };
        self.read_complete_records()
    }

    /// Reads the complete records appended since the last call under `lock`, a writer's, as
    /// [`Self::poll`] does under a shared one, changing nothing: an unacknowledged trailing
    /// record stays for the next writer to remove.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::poll`].
    pub(crate) fn read_locked(&mut self, _lock: &LockGuard) -> Result<Vec<Event>, Error> {
        self.read_complete_records()
    }

    fn read_complete_records(&mut self) -> Result<Vec<Event>, Error> {
        let replaced = || Error::LogReplaced {
            path: self.path.clone(),
        };
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return if self.offset == 0 {
                    Ok(Vec::new())
                } else {
                    Err(replaced())
                };
            }
            Err(source) => return Err(Error::io("open", &self.path, source)),
        };
        let metadata = file
            .metadata()
            .map_err(|source| Error::io("stat", &self.path, source))?;
        let file_id = Some(FileId::of(&metadata));
        if metadata.len() < self.offset || (self.offset > 0 && file_id != self.file) {
            return Err(replaced());
        }
        // The last bytes read are read again, to check they are still where they were.
        let suffix = u64::try_from(self.suffix.len()).unwrap_or(u64::MAX);
        file.seek(SeekFrom::Start(self.offset.saturating_sub(suffix)))
            .map_err(|source| Error::io("seek", &self.path, source))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|source| Error::io("read", &self.path, source))?;
        let Some(unread) = bytes.strip_prefix(self.suffix.as_slice()) else {
            return Err(replaced());
        };
        let complete = unread
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |newline| newline + 1);
        let records = unread.get(..complete).unwrap_or_default();
        let events = parse_records(&self.path, records, || self.lines)?;
        self.digest.update(records);
        let read = bytes
            .get(..self.suffix.len() + complete)
            .unwrap_or_default();
        self.suffix = read
            .get(read.len().saturating_sub(SUFFIX)..)
            .unwrap_or_default()
            .to_vec();
        self.file = file_id;
        self.offset += u64::try_from(complete).unwrap_or(u64::MAX);
        self.lines += events.len();
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;

    use super::*;

    /// A complete record, spaced as no serializer writes it, so only the bytes on disk digest
    /// to its prefix.
    const RECORD: &str = "{ \"event\" : \"trust\", \"trusted\" : true, \"at\" : 1 }\n";

    /// A writer opened after what was shown never parses it again: a line that is no record
    /// stops only a writer that reads the whole log, and one appended since is found at its
    /// line in the log.
    #[test]
    fn what_was_shown_is_not_parsed_again() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("events.jsonl");
        let shown = "never a record\n";
        std::fs::write(&path, format!("{shown}{RECORD}"))?;
        let lock = LockGuard::acquire(&dir.path().join("review.lock"))?;

        let whole = LogWriter::open(&path, &lock);
        assert!(matches!(whole, Err(Error::CorruptLog { line: 1, .. })));
        let (_, after) = LogWriter::open_after(&path, &lock, &Prefix::of(shown.as_bytes()))?;
        assert!(matches!(after.events.as_slice(), [Event::Trust(_)]));

        std::fs::write(&path, format!("{RECORD}{shown}"))?;
        let appended = LogWriter::open_after(&path, &lock, &Prefix::of(RECORD.as_bytes()));
        assert!(matches!(appended, Err(Error::CorruptLog { line: 2, .. })));
        Ok(())
    }

    /// The prefix an approval's writer returns is of the complete records exactly as the log
    /// holds them, spacing and all, without the unacknowledged record it truncated.
    #[test]
    fn an_approval_reads_the_prefix_of_the_complete_records() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("events.jsonl");
        std::fs::write(&path, format!(r#"{RECORD}{{"event":"#))?;
        let lock = LockGuard::acquire(&dir.path().join("review.lock"))?;

        let (_, appended) = LogWriter::open_after(&path, &lock, &Prefix::empty())?;
        let [event] = appended.events.as_slice() else {
            eyre::bail!("one complete record");
        };
        let mut canonical = serde_json::to_vec(event)?;
        canonical.push(b'\n');
        assert_eq!(appended.prefix, Prefix::of(RECORD.as_bytes()));
        assert_ne!(
            appended.prefix,
            Prefix::of(&canonical),
            "the record as written, not as parsed"
        );
        assert_eq!(std::fs::read_to_string(&path)?, RECORD, "the tail is gone");
        Ok(())
    }

    /// A writer opened after what was shown hands back only the records appended since, so
    /// what derives the log's state from them replays nothing that was read before.
    #[test]
    fn a_writer_reads_only_what_was_appended_since_it_showed() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("events.jsonl");
        let appended = r#"{"event":"trust","trusted":false,"at":2}"#;
        std::fs::write(&path, format!("{RECORD}{appended}\n"))?;
        let lock = LockGuard::acquire(&dir.path().join("review.lock"))?;

        let (_, after) = LogWriter::open_after(&path, &lock, &Prefix::of(RECORD.as_bytes()))?;
        let [Event::Trust(trust)] = after.events.as_slice() else {
            eyre::bail!("only the appended record, got {:?}", after.events);
        };
        assert!(!trust.trusted);
        assert_eq!(after.prefix, Prefix::of(std::fs::read(&path)?.as_slice()));
        Ok(())
    }

    /// A log that no longer starts with what was shown is left as it is: neither its
    /// unacknowledged record truncated nor anything appended.
    #[test]
    fn an_approval_on_a_replaced_log_touches_nothing() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("events.jsonl");
        let replaced = format!(r#"{RECORD}{{"event":"#);
        std::fs::write(&path, &replaced)?;
        let lock = LockGuard::acquire(&dir.path().join("review.lock"))?;
        let shown = Prefix::of(b"{\"event\":\"trust\",\"trusted\":false,\"at\":1}\n");

        let opened = LogWriter::open_after(&path, &lock, &shown);
        assert!(matches!(opened, Err(Error::LogReplaced { .. })));
        assert_eq!(std::fs::read_to_string(&path)?, replaced);
        Ok(())
    }
}
