//! Contents of blobs through one long-lived `git cat-file --batch` process.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use super::Cli;
use crate::error::Error;
use crate::git::blobs::{Blob, MAX_TEXT_BLOB_BYTES, ReadBlobs};
use crate::ids::ObjectId;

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
pub(super) struct BatchReader {
    process: Process,
}

impl BatchReader {
    pub(super) fn spawn(cli: Cli<'_>) -> Result<Self, Error> {
        let mut child = cli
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
        let permit = cli.acquire_child_permit();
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
        })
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

impl ReadBlobs for BatchReader {
    fn read(&mut self, oid: &ObjectId) -> Result<Blob, Error> {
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

    fn is_alive(&self) -> bool {
        matches!(self.process, Process::Alive { .. })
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
        return Err(ReadError::Desynced(Error::MissingObjects(vec![
            oid.clone(),
        ])));
    }
    if header.ends_with(" missing") {
        return Err(ReadError::Synced(Error::MissingObjects(vec![oid.clone()])));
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

impl Drop for BatchReader {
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

#[cfg(test)]
mod tests {
    use color_eyre::eyre;

    use super::*;
    use crate::git::Repo;
    use crate::git::cli::of;
    use crate::testing;

    /// Dropping or terminating a [`BatchReader`] while `git cat-file --batch` is blocked writing a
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
            let mut reader = BatchReader::spawn(of(&repo))?;
            if let Process::Alive { stdin, .. } = &mut reader.process {
                writeln!(stdin, "{large_oid}")?;
                stdin.flush()?;
            }
        }

        // Repeat with explicit `terminate()`, confirming the process marks itself closed and reaps.
        let mut reader = BatchReader::spawn(of(&repo))?;
        if let Process::Alive { stdin, .. } = &mut reader.process {
            writeln!(stdin, "{large_oid}")?;
            stdin.flush()?;
        }
        reader.terminate();
        assert!(!reader.is_alive());
        Ok(())
    }
}
