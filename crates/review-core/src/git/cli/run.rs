//! Running git: with input or without, and with its output bounded or whole.

use std::ffi::OsStr;
use std::process::{Command, Stdio};
#[cfg(test)]
use std::sync::Arc;

use super::Cli;
use crate::error::Error;

/// Raw output of a finished git command.
pub(super) struct Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Per-repository Git child-process counter for tests, avoiding process-global cross-test
/// interference and requiring explicit reaping after `wait`.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct ChildCounter {
    live: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl ChildCounter {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn live(&self) -> usize {
        self.live.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn peak(&self) -> usize {
        self.peak.load(std::sync::atomic::Ordering::Acquire)
    }

    fn acquire(self: &Arc<Self>) -> ChildPermit {
        let now = self.live.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
        self.peak
            .fetch_max(now, std::sync::atomic::Ordering::AcqRel);
        ChildPermit {
            counter: Arc::clone(self),
        }
    }
}

/// Token held by one live spawned Git child until `wait` completes.
///
/// Intentionally does not decrement on `Drop` so unwinding past a child's `wait` leaves
/// [`ChildCounter::live`] nonzero instead of masking an unreaped child.
#[cfg(test)]
pub(crate) struct ChildPermit {
    counter: Arc<ChildCounter>,
}

#[cfg(test)]
impl ChildPermit {
    pub(crate) fn reaped(self) {
        self.counter
            .live
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

impl Cli<'_> {
    #[cfg(test)]
    pub(super) fn child_counter(&self) -> Option<&Arc<ChildCounter>> {
        self.place
            .clone
            .as_deref()
            .and_then(|context| context.children.as_ref())
    }

    #[cfg(test)]
    pub(super) fn acquire_child_permit(&self) -> Option<ChildPermit> {
        self.child_counter().map(ChildCounter::acquire)
    }

    /// Runs a git command and returns its standard output.
    pub(super) fn run<I, S>(&self, args: I) -> Result<Output, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Self::run_command_tracked(
            self.command(),
            args,
            #[cfg(test)]
            self.child_counter(),
        )
    }

    pub(super) fn run_command<I, S>(command: Command, args: I) -> Result<Output, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Self::run_command_tracked(
            command,
            args,
            #[cfg(test)]
            None,
        )
    }

    pub(super) fn run_command_tracked<I, S>(
        mut command: Command,
        args: I,
        #[cfg(test)] children: Option<&Arc<ChildCounter>>,
    ) -> Result<Output, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<_> = args
            .into_iter()
            .map(|arg| arg.as_ref().to_owned())
            .collect();
        let shown = args
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        let spawn_err = |source| Error::Spawn {
            program: "git",
            args: shown.clone(),
            source,
        };
        let child = command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(spawn_err)?;
        #[cfg(test)]
        let permit = children.map(ChildCounter::acquire);
        let output = child.wait_with_output().map_err(spawn_err)?;
        #[cfg(test)]
        if let Some(permit) = permit {
            permit.reaped();
        }
        if !output.status.success() {
            return Err(Error::CommandFailed {
                program: "git",
                args: shown,
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        Ok(Output {
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    /// Runs a git command and returns its trimmed standard output as text.
    pub(super) fn run_text<I, S>(&self, args: I) -> Result<String, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let output = self.run(args)?;
        String::from_utf8(output.stdout)
            .map(|text| text.trim_end().to_owned())
            .map_err(|err| Error::UnexpectedOutput {
                program: "git",
                command: "rev-parse".to_owned(),
                detail: err.to_string(),
            })
    }

    /// Runs this repository's git command with `input` on stdin.
    pub(super) fn run_with_input(
        &self,
        args: &[&str],
        input: &[u8],
        success: &[i32],
    ) -> Result<Output, Error> {
        Self::run_command_with_input_tracked(
            self.command(),
            args,
            input,
            success,
            #[cfg(test)]
            self.child_counter(),
        )
    }

    /// Runs `command` with `args`, writing NUL-terminated `paths` to its standard input, and
    /// returns its standard output when it exits with one of the `success` codes.
    pub(super) fn run_command_with_paths<'a>(
        command: Command,
        args: &[&str],
        paths: impl IntoIterator<Item = &'a [u8]>,
        success: &[i32],
    ) -> Result<Output, Error> {
        Self::run_command_with_input(command, args, &nul_terminated(paths), success)
    }

    /// Runs `command` with `args`, writing `input` to its standard input, and returns its
    /// standard output when it exits with one of the `success` codes.
    pub(super) fn run_command_with_input(
        command: Command,
        args: &[&str],
        input: &[u8],
        success: &[i32],
    ) -> Result<Output, Error> {
        Self::run_command_with_input_tracked(
            command,
            args,
            input,
            success,
            #[cfg(test)]
            None,
        )
    }

    pub(super) fn run_command_with_input_tracked(
        mut command: Command,
        args: &[&str],
        input: &[u8],
        success: &[i32],
        #[cfg(test)] children: Option<&Arc<ChildCounter>>,
    ) -> Result<Output, Error> {
        use std::io::Write as _;

        let shown = args.join(" ");
        let spawn_err = |source| Error::Spawn {
            program: "git",
            args: shown.clone(),
            source,
        };
        let mut child = command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(spawn_err)?;
        #[cfg(test)]
        let permit = children.map(ChildCounter::acquire);
        // Feed stdin from a thread so a large input cannot deadlock against stdout.
        let stdin = child.stdin.take();
        let (output, written) = std::thread::scope(|scope| {
            let writer = scope.spawn(move || -> std::io::Result<()> {
                if let Some(mut stdin) = stdin {
                    stdin.write_all(input)?;
                }
                Ok(())
            });
            let output = child.wait_with_output();
            let written = writer.join();
            (output, written)
        });
        let output = output.map_err(spawn_err)?;
        #[cfg(test)]
        if let Some(permit) = permit {
            permit.reaped();
        }
        let written = written.map_err(|_| Error::UnexpectedOutput {
            program: "git",
            command: shown.clone(),
            detail: "stdin writer panicked".to_owned(),
        })?;
        // Check the child's exit status before any stdin `BrokenPipe` so an early-exiting child
        // reports its command failure and full stderr instead of a transport error.
        if !output
            .status
            .code()
            .is_some_and(|code| success.contains(&code))
        {
            return Err(Error::CommandFailed {
                program: "git",
                args: shown,
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        if let Err(source) = written {
            return Err(spawn_err(source));
        }
        Ok(Output {
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    /// Runs a speculative Git command with `input` on stdin and stdout capped at
    /// `max_stdout_bytes`.
    ///
    /// Returns `None` on spawn/I/O error, non-zero exit, any stderr diagnostic, or stdout
    /// exceeding `max_stdout_bytes` (terminating and reaping the child), so callers fall back to
    /// ordinary unbounded commands.
    pub(super) fn run_command_with_input_bounded(
        mut command: Command,
        args: &[&str],
        input: &[u8],
        max_stdout_bytes: usize,
        #[cfg(test)] children: Option<&Arc<ChildCounter>>,
    ) -> Option<Vec<u8>> {
        use std::io::{Read as _, Write as _};

        let mut child = command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;
        #[cfg(test)]
        let permit = children.map(ChildCounter::acquire);
        let (Some(mut stdin), Some(mut stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            drop(child.kill());
            drop(child.wait());
            #[cfg(test)]
            if let Some(permit) = permit {
                permit.reaped();
            }
            return None;
        };
        let (out, exceeded, stderr_bytes, written, status) = std::thread::scope(|scope| {
            let writer = scope.spawn(move || stdin.write_all(input));
            let err_reader = scope.spawn(move || std::io::copy(&mut stderr, &mut std::io::sink()));
            let mut out = Vec::new();
            let cap = u64::try_from(max_stdout_bytes)
                .unwrap_or(u64::MAX)
                .saturating_add(1);
            let read_res = stdout.by_ref().take(cap).read_to_end(&mut out);
            let exceeded = read_res.is_ok() && out.len() > max_stdout_bytes;
            // Closing stdout stops a git that writes past the cap.
            // ast-grep-ignore: no-explicit-drop
            drop(stdout);
            if exceeded || read_res.is_err() {
                drop(child.kill());
            }
            let status = child.wait();
            let written = writer.join();
            let stderr_bytes = err_reader.join();
            (
                read_res.map(|_| out),
                exceeded,
                stderr_bytes,
                written,
                status,
            )
        });
        let status = status.ok()?;
        #[cfg(test)]
        if let Some(permit) = permit {
            permit.reaped();
        }
        if exceeded || !status.success() {
            return None;
        }
        let stderr_bytes = stderr_bytes.ok()?.ok()?;
        if stderr_bytes != 0 {
            return None;
        }
        written.ok()?.ok()?;
        out.ok()
    }
}

/// Returns `paths` with a NUL after each, as git reads them with `-z --stdin`.
pub(super) fn nul_terminated<'a>(paths: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path);
        input.push(0);
    }
    input
}

#[cfg(all(test, unix))]
mod tests {
    use color_eyre::eyre;

    use super::*;
    use crate::git::Repo;
    use crate::git::cli::of;
    use crate::testing;

    /// A command that reaches a remote, for a repository whose commands may not prompt, has git
    /// ask no askpass helper for credentials, not even one `core.askPass` names, which git asks
    /// with its own prompt off, and fail instead.
    #[test]
    fn forbidden_prompts_ask_no_helper() -> eyre::Result<()> {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;

        let repo = testing::committed(&[("a.rs", "fn a() {}\n")])?;
        let asked = repo.path().join("asked");
        let helper = repo.path().join("askpass");
        let script = indoc::formatdoc! {"
            #!/bin/sh
            touch '{asked}'
            echo secret
        ", asked = asked.display()};
        std::fs::write(&helper, script)?;
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755))?;
        let helper = helper.display().to_string();
        testing::git(repo.path(), &["config", "core.askPass", &helper])?;
        let mut git = Repo::discover(repo.path())?;
        git.set_command_env([
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        git.forbid_prompts();

        let mut fill = of(&git).command();
        git.policy().prepare_remote(&mut fill);
        let mut fill = fill
            .args(["credential", "fill"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        fill.stdin
            .take()
            .ok_or_else(|| eyre::eyre!("no stdin"))?
            .write_all(b"protocol=https\nhost=example.invalid\n\n")?;
        let output = fill.wait_with_output()?;
        assert!(!output.status.success(), "{output:?}");
        assert!(!asked.exists(), "the helper was asked");
        Ok(())
    }

    /// When a child exits non-zero before reading all of a large stdin payload, the writer's
    /// `BrokenPipe` must not hide `Error::CommandFailed` and the child's stderr.
    #[test]
    fn run_command_with_input_reports_command_failed_before_broken_pipe() -> eyre::Result<()> {
        let dir = testing::committed(&[("a.rs", "fn a() {}\n")])?;
        let git = Repo::discover(dir.path())?;
        let large_input = vec![b'x'; 256 * 1024];
        let result = Cli::run_command_with_input(
            of(&git).command(),
            &["diff-tree", "--definitely-not-a-git-flag"],
            &large_input,
            &[0],
        );
        let Err(err) = result else {
            eyre::bail!("expected invalid diff-tree flag to fail");
        };
        assert!(
            matches!(err, Error::CommandFailed { ref stderr, .. } if !stderr.is_empty()),
            "expected CommandFailed with stderr, got {err:?}"
        );
        Ok(())
    }
}
