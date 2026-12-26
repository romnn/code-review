//! Existence, types and sizes of objects through one long-lived `git cat-file --batch-check`
//! process.

use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use crate::error::Error;
use crate::git::Repo;
use crate::git::blobs::SizeBlobs;
use crate::ids::ObjectId;

/// How many OIDs [`BatchCheck`] sends before flushing and reading responses, keeping stdin and
/// stdout well below every platform's pipe buffer size.
const CHECK_CHUNK: usize = 64;

/// A persistent `git cat-file --batch-check` process answering object existence, type, and size
/// queries.
pub(in crate::git) struct BatchCheck {
    process: CheckProcess,
}

enum CheckProcess {
    Alive {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
        #[cfg(test)]
        permit: Option<crate::git::ChildPermit>,
    },
    Closed,
}

impl BatchCheck {
    pub(in crate::git) fn spawn(repo: &Repo) -> Result<Self, Error> {
        let mut child = repo
            .command()
            .args(["cat-file", "--batch-check"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|source| Error::Spawn {
                program: "git",
                args: "cat-file --batch-check".to_owned(),
                source,
            })?;
        #[cfg(test)]
        let permit = repo.acquire_child_permit();
        if let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) {
            return Ok(Self {
                process: CheckProcess::Alive {
                    child,
                    stdin,
                    stdout: BufReader::new(stdout),
                    #[cfg(test)]
                    permit,
                },
            });
        }
        drop(child.kill());
        drop(child.wait());
        #[cfg(test)]
        if let Some(permit) = permit {
            permit.reaped();
        }
        Err(Error::UnexpectedOutput {
            program: "git",
            command: "cat-file --batch-check".to_owned(),
            detail: "missing stdio pipe".to_owned(),
        })
    }

    /// Queries the type (`Some("blob" | "tree" | "commit" | "tag")`) of each OID in `oids`, or
    /// `None` when the object is missing.
    pub(in crate::git) fn types(
        &mut self,
        oids: &[ObjectId],
    ) -> Result<Vec<Option<ObjectKind>>, Error> {
        let mut results = Vec::with_capacity(oids.len());
        self.query_chunks(oids.iter(), |_, line| {
            if line.ends_with(" missing") || line.is_empty() {
                results.push(None);
                return Ok(());
            }
            let kind = line
                .split(' ')
                .nth(1)
                .and_then(ObjectKind::parse)
                .ok_or_else(|| Error::UnexpectedOutput {
                    program: "git",
                    command: "cat-file --batch-check".to_owned(),
                    detail: line.to_owned(),
                })?;
            results.push(Some(kind));
            Ok(())
        })?;
        Ok(results)
    }

    fn query_chunks<'a>(
        &mut self,
        oids: impl Iterator<Item = &'a ObjectId>,
        mut on_line: impl FnMut(&ObjectId, &str) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let outcome = (|| {
            let io_error = |source| Error::io("talk to git cat-file --batch-check", "", source);
            let CheckProcess::Alive { stdin, stdout, .. } = &mut self.process else {
                return Err(Error::UnexpectedOutput {
                    program: "git",
                    command: "cat-file --batch-check".to_owned(),
                    detail: "stdin closed".to_owned(),
                });
            };
            let oids: Vec<&ObjectId> = oids.collect();
            for chunk in oids.chunks(CHECK_CHUNK) {
                for oid in chunk {
                    writeln!(stdin, "{oid}").map_err(io_error)?;
                }
                stdin.flush().map_err(io_error)?;
                for &oid in chunk {
                    let mut line = String::new();
                    let read = stdout.read_line(&mut line).map_err(io_error)?;
                    if read == 0 {
                        return Err(Error::UnexpectedOutput {
                            program: "git",
                            command: "cat-file --batch-check".to_owned(),
                            detail: "unexpected EOF".to_owned(),
                        });
                    }
                    on_line(oid, line.trim_end())?;
                }
            }
            Ok(())
        })();
        if outcome.is_err() {
            self.close(true);
        }
        outcome
    }

    fn close(&mut self, kill: bool) {
        if let CheckProcess::Alive {
            mut child,
            stdin,
            stdout,
            #[cfg(test)]
            permit,
        } = std::mem::replace(&mut self.process, CheckProcess::Closed)
        {
            // Both pipes close before the reap, so git cannot block on them.
            // ast-grep-ignore: no-explicit-drop
            drop(stdin);
            // ast-grep-ignore: no-explicit-drop
            drop(stdout);
            if kill {
                drop(child.kill());
            }
            drop(child.wait());
            #[cfg(test)]
            if let Some(permit) = permit {
                permit.reaped();
            }
        }
    }
}

impl SizeBlobs for BatchCheck {
    fn blob_sizes(&mut self, oids: &[&ObjectId]) -> Result<HashMap<ObjectId, u64>, Error> {
        let mut sizes = HashMap::with_capacity(oids.len());
        self.query_chunks(oids.iter().copied(), |oid, line| {
            if line.ends_with(" missing") || line.is_empty() {
                return Ok(());
            }
            let mut fields = line.split(' ');
            if let (Some(_), Some("blob"), Some(size)) =
                (fields.next(), fields.next(), fields.next())
                && let Ok(bytes) = size.parse::<u64>()
            {
                sizes.insert(oid.clone(), bytes);
            }
            Ok(())
        })?;
        Ok(sizes)
    }
}

impl Drop for BatchCheck {
    fn drop(&mut self) {
        self.close(false);
    }
}

/// The type of a git object reported by `cat-file --batch-check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::git) enum ObjectKind {
    Blob,
    Tree,
    Commit,
    Tag,
}

impl ObjectKind {
    pub(in crate::git) fn parse(kind: &str) -> Option<Self> {
        match kind {
            "blob" => Some(Self::Blob),
            "tree" => Some(Self::Tree),
            "commit" => Some(Self::Commit),
            "tag" => Some(Self::Tag),
            _ => None,
        }
    }
}
