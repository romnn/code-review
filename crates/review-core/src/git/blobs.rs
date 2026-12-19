//! Blob reads through one long-lived `git cat-file --batch` process.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use super::Repo;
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

enum Process {
    Alive {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
        #[cfg(test)]
        permit: Option<super::ChildPermit>,
    },
    Closed,
}

enum ReadError {
    /// The protocol stream remains aligned at the next response header.
    Synced(Error),
    /// The protocol stream lost framing or hit an I/O error; the child must be terminated.
    Desynced(Error),
}

/// A `git cat-file --batch` process answering one request at a time.
///
/// Partial clones fetch a missing object on request, so reading every blob analysis needs also
/// makes those objects local.
pub struct BlobReader {
    process: Process,
    #[expect(
        dead_code,
        reason = "it holds the review whose archive it reads open for as long as it reads"
    )]
    lease: Option<InUse>,
}

impl BlobReader {
    pub(super) fn spawn(repo: &Repo) -> Result<Self, Error> {
        let mut child = repo
            .command()
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|source| Error::Spawn {
                program: "git",
                args: "cat-file --batch".to_owned(),
                source,
            })?;
        #[cfg(test)]
        let permit = repo.acquire_child_permit();
        let Some(stdin) = child.stdin.take() else {
            drop(child.kill());
            drop(child.wait());
            #[cfg(test)]
            if let Some(permit) = permit {
                permit.reaped();
            }
            return Err(Error::UnexpectedOutput {
                program: "git",
                command: "cat-file --batch".to_owned(),
                detail: "no stdin pipe".to_owned(),
            });
        };
        let Some(stdout) = child.stdout.take().map(BufReader::new) else {
            // Closing stdin first ends git even where the kill fails.
            // ast-grep-ignore: no-explicit-drop
            drop(stdin);
            drop(child.kill());
            drop(child.wait());
            #[cfg(test)]
            if let Some(permit) = permit {
                permit.reaped();
            }
            return Err(Error::UnexpectedOutput {
                program: "git",
                command: "cat-file --batch".to_owned(),
                detail: "no stdout pipe".to_owned(),
            });
        };
        Ok(Self {
            process: Process::Alive {
                child,
                stdin,
                stdout,
                #[cfg(test)]
                permit,
            },
            lease: repo.lease.clone(),
        })
    }

    /// Returns whether the backing `git cat-file --batch` child is still synchronized and usable.
    pub(crate) fn is_alive(&self) -> bool {
        matches!(self.process, Process::Alive { .. })
    }

    /// Reads the blob `oid`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MissingObject`] when the object does not exist, and an error when the
    /// object is not a blob or the process fails.
    pub fn read(&mut self, oid: &ObjectId) -> Result<Blob, Error> {
        let io_error = |source| Error::io("talk to git cat-file about", oid.as_str(), source);
        let result = match &mut self.process {
            Process::Alive { stdin, stdout, .. } => {
                if let Err(source) = writeln!(stdin, "{oid}").and_then(|()| stdin.flush()) {
                    Err(ReadError::Desynced(io_error(source)))
                } else {
                    read_response(stdout, oid)
                }
            }
            Process::Closed => {
                return Err(Error::UnexpectedOutput {
                    program: "git",
                    command: "cat-file --batch".to_owned(),
                    detail: "stdin closed".to_owned(),
                });
            }
        };
        match result {
            Ok(blob) => Ok(blob),
            Err(ReadError::Synced(err)) => Err(err),
            Err(ReadError::Desynced(err)) => {
                self.terminate();
                Err(err)
            }
        }
    }

    /// Closes both pipes, terminates the child, and reaps it so unread output cannot block.
    fn terminate(&mut self) {
        if let Process::Alive {
            mut child,
            stdin,
            stdout,
            #[cfg(test)]
            permit,
        } = std::mem::replace(&mut self.process, Process::Closed)
        {
            // Both pipes close before the kill and the reap, so git cannot block on them.
            // ast-grep-ignore: no-explicit-drop
            drop(stdin);
            // ast-grep-ignore: no-explicit-drop
            drop(stdout);
            drop(child.kill());
            drop(child.wait());
            #[cfg(test)]
            if let Some(permit) = permit {
                permit.reaped();
            }
        }
    }
}

/// Parses one `git cat-file --batch` response for `oid` from `stdout`.
fn read_response(stdout: &mut BufReader<ChildStdout>, oid: &ObjectId) -> Result<Blob, ReadError> {
    let io_error = |source| {
        ReadError::Desynced(Error::io(
            "talk to git cat-file about",
            oid.as_str(),
            source,
        ))
    };
    let mut header = String::new();
    stdout.read_line(&mut header).map_err(io_error)?;
    let header = header.trim_end();
    if header.is_empty() {
        return Err(ReadError::Desynced(Error::MissingObject(oid.clone())));
    }
    if header.ends_with(" missing") {
        return Err(ReadError::Synced(Error::MissingObject(oid.clone())));
    }
    let unexpected = || Error::UnexpectedOutput {
        program: "git",
        command: "cat-file --batch".to_owned(),
        detail: header.to_owned(),
    };
    let mut fields = header.split(' ');
    let (Some(_), Some(kind), Some(size)) = (fields.next(), fields.next(), fields.next()) else {
        return Err(ReadError::Desynced(unexpected()));
    };
    let size: u64 = size
        .parse()
        .map_err(|_| ReadError::Desynced(unexpected()))?;

    // The content is followed by one newline, which is consumed together with it.
    if size > MAX_TEXT_BLOB_BYTES || kind != "blob" {
        let expected = size + 1;
        let drained =
            std::io::copy(&mut stdout.take(expected), &mut std::io::sink()).map_err(io_error)?;
        if drained != expected {
            return Err(ReadError::Desynced(unexpected()));
        }
        if kind != "blob" {
            return Err(ReadError::Synced(unexpected()));
        }
        return Ok(Blob::Oversized { size });
    }
    let length = usize::try_from(size).map_err(|_| ReadError::Desynced(unexpected()))?;
    let mut content = vec![0; length + 1];
    stdout.read_exact(&mut content).map_err(io_error)?;
    content.pop();
    Ok(Blob::Content(content))
}

impl Drop for BlobReader {
    fn drop(&mut self) {
        if let Process::Alive {
            mut child,
            stdin,
            stdout,
            #[cfg(test)]
            permit,
        } = std::mem::replace(&mut self.process, Process::Closed)
        {
            // Close both pipes before reaping so git exits instead of blocking on unread output.
            // ast-grep-ignore: no-explicit-drop
            drop(stdin);
            // ast-grep-ignore: no-explicit-drop
            drop(stdout);
            if let Err(err) = child.wait() {
                // Nothing can be done about a failed reap during drop.
                // ast-grep-ignore: no-explicit-drop
                drop(err);
            }
            #[cfg(test)]
            if let Some(permit) = permit {
                permit.reaped();
            }
        }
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
            Some(reader) if reader.is_alive() => reader,
            _ => self.repo.blob_reader()?,
        };
        Ok(self.reader.insert(active))
    }
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;

    use super::*;
    use crate::testing;

    /// Dropping or terminating a [`BlobReader`] while `git cat-file --batch` is blocked writing a
    /// response larger than the OS pipe buffer closes both pipes and reaps it without hanging.
    #[test]
    fn blob_reader_drop_and_terminate_do_not_hang_with_unread_large_response() -> eyre::Result<()> {
        let large = "x".repeat(256 * 1024);
        let dir = testing::committed(&[("large.txt", &large)])?;
        let large_oid =
            ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD:large.txt"])?)?;
        let repo = Repo::discover(dir.path())?;

        // Write a request whose 256 KiB response exceeds the stdout pipe buffer and drop unread.
        {
            let mut reader = repo.blob_reader()?;
            if let Process::Alive { stdin, .. } = &mut reader.process {
                writeln!(stdin, "{large_oid}")?;
                stdin.flush()?;
            }
        }

        // Repeat with explicit `terminate()`, confirming the process marks itself closed and reaps.
        let mut reader = repo.blob_reader()?;
        if let Process::Alive { stdin, .. } = &mut reader.process {
            writeln!(stdin, "{large_oid}")?;
            stdin.flush()?;
        }
        reader.terminate();
        assert!(!reader.is_alive());
        Ok(())
    }

    /// [`LazyBlobReader`] spawns nothing until the first read, reuses one child across reads, and
    /// replaces a terminated child on the next read.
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

        // Simulate a terminated child and verify the next read spawns a fresh one transparently.
        lazy.reader()?.terminate();
        assert_eq!(lazy.read(&oid_b)?, Blob::Content(b"beta\n".to_vec()));
        assert!(lazy.reader()?.is_alive());
        Ok(())
    }
}
