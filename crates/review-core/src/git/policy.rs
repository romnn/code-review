//! What an embedder sets for the commands run for a repository, git's and `gh`'s alike.

use std::ffi::OsString;
use std::process::Command;

/// Configuration every git command the engine runs gets, as `-c` options.
///
/// Hooks and a filesystem monitor are programs the repository's configuration names, and the
/// engine never runs them: it only reads the reviewed repository and writes its own.
/// An empty `core.fsmonitor` turns the monitor off in every version, while a git before 2.36 takes
/// `false` for the name of a program.
/// Git for Windows takes paths beyond 260 characters, such as those below a review's data.
pub(crate) const COMMAND_CONFIG: [&str; 6] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=",
    "-c",
    "core.longpaths=true",
];

/// Environment every git command the engine runs gets.
///
/// Replace refs would make an object ID stand for other content than its own, so the engine
/// reads objects as they are.
/// Git tries to fetch none of the objects a partial clone lacks, so reading one fails at once.
/// Git never asks for credentials on the terminal itself, and messages stay parseable.
pub(crate) const COMMAND_ENV: [(&str, &str); 4] = [
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GIT_NO_REPLACE_OBJECTS", "1"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("LC_ALL", "C"),
];

/// Environment of every command that reaches a remote for a repository whose commands may not
/// prompt: an empty `GIT_ASKPASS`, which git asks for credentials before `core.askPass` and
/// `SSH_ASKPASS` and which stands in for both, and no askpass helper for ssh, which asks one
/// when it has no terminal.
const NO_PROMPT_ENV: [(&str, &str); 2] = [("GIT_ASKPASS", ""), ("SSH_ASKPASS_REQUIRE", "never")];

/// The variables and the prompting of the commands run for a repository.
#[derive(Debug, Clone, Default)]
pub(crate) struct CommandPolicy {
    /// Variables added to the environment of every command run for the repository; see
    /// [`Repo::set_command_env`](super::Repo::set_command_env).
    pub(super) env: Vec<(OsString, OsString)>,
    /// Whether those commands may not prompt; see
    /// [`Repo::forbid_prompts`](super::Repo::forbid_prompts).
    pub(super) no_prompts: bool,
}

impl CommandPolicy {
    /// Adds the variables of [`Repo::set_command_env`](super::Repo::set_command_env) to `command`'s environment.
    pub(crate) fn apply_env(&self, command: &mut Command) {
        command.envs(self.env.iter().map(|(key, value)| (key, value)));
    }

    /// Prepares `command`, which reaches a remote, as [`Repo::forbid_prompts`](super::Repo::forbid_prompts) has it.
    pub(crate) fn prepare_remote(&self, command: &mut Command) {
        if self.no_prompts {
            command.envs(NO_PROMPT_ENV);
            without_terminal(command);
        }
    }
}

/// Runs `command` in a session of its own, which has no controlling terminal: opening
/// `/dev/tty` fails in it and in everything it runs.
#[cfg(unix)]
fn without_terminal(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;

    // SAFETY: between fork and exec, the child only calls `setsid`, which is async-signal-safe,
    // and builds its error without allocating.
    #[expect(
        unsafe_code,
        reason = "std has no stable way to start a process in a session of its own"
    )]
    unsafe {
        command.pre_exec(|| {
            rustix::process::setsid()
                .map(drop)
                .map_err(std::io::Error::from)
        });
    }
}

/// Starts `command` without a console, so that neither it nor what it runs can prompt on the
/// app's.
///
/// `DETACHED_PROCESS` rather than `CREATE_NO_WINDOW`, which gives the child a console of its
/// own, only hidden, that ssh would prompt on and wait for unseen.
/// Git for Windows starts its own children, ssh among them, detached in turn when it has no
/// console (`compat/mingw.c`), so none opens a console window either.
#[cfg(windows)]
fn without_terminal(command: &mut Command) {
    use std::os::windows::process::CommandExt as _;

    /// The process creation flag that starts a console program without its parent's console.
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    command.creation_flags(DETACHED_PROCESS);
}
