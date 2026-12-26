//! Searching a tree.

use std::process::Stdio;

use super::Cli;
use crate::error::Error;
use crate::git::{GrepLine, path_text};
use crate::ids::ObjectId;

impl Cli {
    pub(in crate::git) fn grep(
        &self,
        commit: &ObjectId,
        needle: &str,
        ignore_case: bool,
        limit: usize,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Vec<GrepLine>, Error> {
        use std::io::{BufRead as _, Read as _};
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        let mut command = self.command();
        // The user's configuration may turn on columns, colors and searching submodules.
        command.args([
            "grep",
            "-n",
            "-z",
            "-I",
            "--no-column",
            "--no-color",
            "--no-recurse-submodules",
            "--fixed-strings",
        ]);
        if ignore_case {
            command.arg("--ignore-case");
        }
        command
            .arg("-e")
            .arg(needle)
            .arg(commit.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let spawn_error = |source| Error::Spawn {
            program: "git",
            args: "grep".to_owned(),
            source,
        };
        let mut child = command.spawn().map_err(spawn_error)?;
        let (Some(stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
            child.kill().ok();
            child.wait().ok();
            return Err(spawn_error(std::io::Error::other("no pipes to git grep")));
        };
        let child = Mutex::new(child);
        let stop = |child: &Mutex<std::process::Child>| {
            if let Ok(mut child) = child.lock() {
                child.kill().ok();
            }
        };
        let finished = AtomicBool::new(false);
        let stopped = AtomicBool::new(false);
        let prefix = format!("{commit}:");
        let mut found = Vec::new();
        let errors = std::thread::scope(|scope| {
            let errors = scope.spawn(move || {
                let mut text = String::new();
                stderr.read_to_string(&mut text).ok();
                text
            });
            // Cancelling kills git even while it is silent, between lines.
            scope.spawn(|| {
                while !finished.load(Ordering::Relaxed) {
                    if cancel.load(Ordering::Relaxed) {
                        stopped.store(true, Ordering::Relaxed);
                        stop(&child);
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            });
            for line in std::io::BufReader::new(stdout).split(b'\n') {
                if cancel.load(Ordering::Relaxed) || found.len() >= limit {
                    stopped.store(true, Ordering::Relaxed);
                    stop(&child);
                    break;
                }
                let Ok(line) = line else {
                    break;
                };
                if let Some(hit) = grep_line(&line, &prefix) {
                    found.push(hit);
                }
            }
            finished.store(true, Ordering::Relaxed);
            errors.join().unwrap_or_default()
        });
        let status = child
            .into_inner()
            .map_err(|_| spawn_error(std::io::Error::other("git grep's handle was poisoned")))?
            .wait()
            .map_err(spawn_error)?;
        // Exit status 1 means nothing was found; a search stopped on purpose is not a failure.
        if stopped.load(Ordering::Relaxed) || status.success() || status.code() == Some(1) {
            return Ok(found);
        }
        Err(Error::CommandFailed {
            program: "git",
            args: format!("grep {needle}"),
            stderr: errors.trim().to_owned(),
        })
    }
}

/// One line of `git grep -n -z` output, `<commit>:<path>\0<line>\0<text>`, as a hit; `None`
/// for a line that is not one.
fn grep_line(line: &[u8], prefix: &str) -> Option<GrepLine> {
    let mut parts = line.splitn(3, |&byte| byte == 0);
    let (path, number, text) = (parts.next()?, parts.next()?, parts.next()?);
    let path = path_text(path.strip_prefix(prefix.as_bytes())?);
    let number: usize = std::str::from_utf8(number).ok()?.parse().ok()?;
    Some(GrepLine {
        path,
        line: number.saturating_sub(1),
        text: String::from_utf8_lossy(text)
            .trim_end_matches('\r')
            .to_owned(),
    })
}
