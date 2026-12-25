//! The git layer: every repository access goes through the `git` CLI.
//!
//! It produces verified, immutable inputs (object IDs and blob contents); everything after it is
//! pure analysis over object IDs.
//!
//! The reviewed repository is only ever read: a [`Repo`] has no command that writes.
//! Every command that writes runs against a private repository, one cr owns in its data
//! directory, which takes what it needs from the reviewed one by an explicit list of objects in
//! a pack of their own, and reads the reviewed clone's configuration as the clone reads it.

mod attributes;
mod blobs;
mod compact;
mod diff_tree;
pub(crate) mod fetch;
mod ignore;
mod private;
mod refs;
mod scratch;
mod session;
mod snapshot;
mod state;
mod version;

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

pub(crate) use blobs::LazyBlobReader;
pub use blobs::{Blob, BlobReader, MAX_TEXT_BLOB_BYTES};
#[cfg(test)]
pub(crate) use compact::Step;
pub use diff_tree::{ChangeStatus, EntryType, FileMode, RawChange, RawSide};
pub use ignore::{IgnoreRules, Ignores};
pub(crate) use private::{LazyBatchCheck, PrivateRepo, refuse_inside};
pub(crate) use session::{GitSession, TreeMap};
pub use snapshot::{LeftOut, WorktreeCapture};
pub(crate) use state::IndexStamp;
pub use state::{BranchIdentity, Busy, Head};
use version::Version;

use crate::error::Error;
use crate::ids::ObjectId;
use crate::store::InUse;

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

/// Configuration every git command run in a private repository gets besides
/// [`COMMAND_CONFIG`], after the clone's so that it wins: the repository collects no garbage on
/// its own and keeps no reflogs, so what it holds and for how long is cr's decision, and it keeps
/// what it fetches as a pack (see [`FetchRepo::borrow`]).
const PRIVATE_CONFIG: [&str; 8] = [
    "-c",
    "gc.auto=0",
    "-c",
    "maintenance.auto=false",
    "-c",
    "core.logAllRefUpdates=false",
    "-c",
    "fetch.unpackLimit=1",
];

/// The attributes that say whether a file is generated.
const GENERATED_ATTRIBUTES: [&str; 2] = ["linguist-generated", "diff"];

/// How many files rename detection compares at most, fixed rather than `diff.renameLimit`.
const RENAME_LIMIT: &str = "-l1000";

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

/// The `GIT_*` variables that git commands keep of cr's environment and of the variables an
/// embedder sets, by name, or by prefix for a name ending in `_`: those that say how git reaches
/// a remote and where git's own programs are.
///
/// Every other `GIT_*` variable, such as `GIT_DIR`, `GIT_INDEX_FILE` or `GIT_CONFIG`, could
/// point a command at another repository, index, object database or configuration file than the
/// one it names, or have it write a trace, so none reaches git.
const TRANSPORT_ENV: [&str; 8] = [
    "GIT_ALLOW_PROTOCOL",
    "GIT_ASKPASS",
    "GIT_EXEC_PATH",
    "GIT_PROXY_COMMAND",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_SSH_VARIANT",
    "GIT_SSL_",
];

/// The `GIT_*` variables, named as in [`TRANSPORT_ENV`], that say which configuration git reads
/// besides a repository's own: commands of the reviewed repository keep them, and those of a
/// private repository take the clone's configuration as they made it instead.
const CONFIG_ENV: [&str; 6] = [
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_KEY_",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_VALUE_",
];

/// Keys of the clone's configuration, by name, or by section for a name ending in `.`, that a
/// private repository's commands never take: those that describe the clone's own repository,
/// the includes already read, the hooks configuration defines, which `core.hooksPath` does not
/// turn off, the filter drivers, which no command cr runs may start, and the setting
/// `core.fsync` replaced, which has git warn on every command.
const UNSHARED_CONFIG: [&str; 9] = [
    "core.bare",
    "core.fsyncobjectfiles",
    "core.repositoryformatversion",
    "core.worktree",
    "extensions.",
    "filter.",
    "hook.",
    "include.",
    "includeif.",
];

/// Environment of every command that reaches a remote for a repository whose commands may not
/// prompt: an empty `GIT_ASKPASS`, which git asks for credentials before `core.askPass` and
/// `SSH_ASKPASS` and which stands in for both, and no askpass helper for ssh, which asks one
/// when it has no terminal.
const NO_PROMPT_ENV: [(&str, &str); 2] = [("GIT_ASKPASS", ""), ("SSH_ASKPASS_REQUIRE", "never")];

/// A file of a commit's tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeFile {
    /// Its path from the root of the tree.
    pub path: String,
    /// Its blob.
    pub oid: ObjectId,
}

/// A blob of a tree, as [`Repo::tree_blobs`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeBlob {
    /// Its path from the root of the tree, escaped when it is not UTF-8.
    pub path: String,
    /// Its blob.
    pub oid: ObjectId,
    /// Its size in bytes.
    pub size: u64,
}

/// A line that `git grep` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepLine {
    /// The file's path from the root of the tree.
    pub path: String,
    /// The zero-based line number.
    pub line: usize,
    /// The line's text, without its terminator.
    pub text: String,
}

/// Rename detection policy for batched `git diff-tree --stdin` tree-pair comparisons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffRenames {
    /// Configured rename detection (`-M`), matching [`Repo::diff_tree`].
    Configured,
    /// Fixed rename limit (`-M -l1000`), matching [`Repo::diff_tree_fixed`].
    Fixed,
}

impl DiffRenames {
    fn options(self) -> &'static [&'static str] {
        match self {
            Self::Configured => &[],
            Self::Fixed => &[RENAME_LIMIT],
        }
    }
}

/// Maximum stdout bytes buffered from one speculative bounded Git policy command (`diff-tree
/// --stdin` or speculative `check-attr --stdin`) before terminating and falling back.
pub(crate) const MAX_BOUNDED_STDOUT_BYTES: usize = 8 << 20;

/// A git repository, addressed by its working tree or git directory, that commands only read.
///
/// It is the reviewed repository, or the reading side of a private repository, such as a
/// review's archive ([`crate::Review::snapshots`]).
#[derive(Debug, Clone)]
pub struct Repo {
    /// The installed git's version when the repository was opened.
    version: Version,
    work_tree: Option<PathBuf>,
    git_dir: PathBuf,
    /// The directory holding objects and refs, shared by all worktrees of one clone.
    common_dir: PathBuf,
    /// Variables added to the environment of every command run for the repository; see
    /// [`Self::set_command_env`].
    env: Vec<(OsString, OsString)>,
    /// Whether those commands may not prompt; see [`Self::forbid_prompts`].
    no_prompts: bool,
    /// For a private repository, what its commands take of the clone it serves; see
    /// [`Self::clone_context`].
    clone: Option<Arc<CloneContext>>,
    /// For a review's archive, the review held open, which every reader of it holds too, so
    /// the review is not dropped while it reads.
    lease: Option<InUse>,
}

/// What a private repository's commands take of the reviewed clone they serve: its
/// configuration as git reads it there, in place of every configuration file but the private
/// repository's own, and the directory they run in, the clone's checkout or the git directory
/// of a bare clone, so that a relative path in that configuration means what it means there.
#[derive(Debug)]
pub(crate) struct CloneContext {
    pub config: Vec<ConfigEntry>,
    pub dir: PathBuf,
    /// Optional per-replay child-process counter attached by tests.
    #[cfg(test)]
    pub children: Option<Arc<ChildCounter>>,
}

/// A key of a repository's configuration with its value, as git prints them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigEntry {
    pub key: Vec<u8>,
    pub value: Vec<u8>,
}

/// A ref and the object it points to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefEntry {
    /// The full ref name.
    pub name: String,
    /// The object the ref points to.
    pub target: ObjectId,
}

/// A configured remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    /// The remote's name, such as `origin`.
    pub name: String,
    /// The URL it is configured to fetch from.
    pub url: String,
}

/// Raw output of a finished git command.
struct Output {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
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

impl Repo {
    /// Opens the repository containing `path`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::GitTooOld`] when the installed git is too old, and an error when `path`
    /// is not inside a git repository or `git` cannot run.
    #[tracing::instrument(skip_all)]
    pub fn discover(path: &Path) -> Result<Self, Error> {
        let mut probe = Self {
            version: Version::OLDEST,
            work_tree: Some(path.to_path_buf()),
            git_dir: PathBuf::new(),
            common_dir: PathBuf::new(),
            env: Vec::new(),
            no_prompts: false,
            clone: None,
            lease: None,
        };
        probe.version = Version::installed(probe.unbound())?;
        let git_dir = probe.run_text(["rev-parse", "--absolute-git-dir"])?;
        let common_dir =
            probe.run_text(["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        let bare = probe.run_text(["rev-parse", "--is-bare-repository"])? == "true";
        let work_tree = if bare {
            None
        } else {
            Some(PathBuf::from(
                probe.run_text(["rev-parse", "--show-toplevel"])?,
            ))
        };
        Ok(Self {
            version: probe.version,
            work_tree,
            git_dir: PathBuf::from(git_dir),
            common_dir: PathBuf::from(common_dir),
            env: Vec::new(),
            no_prompts: false,
            clone: None,
            lease: None,
        })
    }

    /// Returns the absolute common git directory, which holds the objects and refs that every
    /// worktree of this clone shares.
    #[must_use]
    pub fn common_dir(&self) -> &Path {
        &self.common_dir
    }

    /// Returns the absolute common git directory the working tree has now, or a bare
    /// repository's git directory, which is another than [`Self::common_dir`] once another
    /// clone took the working tree's place.
    ///
    /// # Errors
    ///
    /// Returns an error when the working tree is no longer in a repository.
    pub(crate) fn current_common_dir(&self) -> Result<PathBuf, Error> {
        self.run_text(["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .map(PathBuf::from)
    }

    /// Returns the top-level working tree directory, if the repository has one.
    #[must_use]
    pub fn work_tree(&self) -> Option<&Path> {
        self.work_tree.as_deref()
    }

    /// Returns the path from the root of a working tree of this clone to its directory
    /// `directory`, such as `src/app/` or nothing for the root itself, from which git takes a
    /// path argument; `None` when `directory` is in no working tree of this clone.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run, or when the path is not UTF-8.
    pub fn prefix(&self, directory: &Path) -> Result<Option<String>, Error> {
        let probe = Self {
            work_tree: Some(directory.to_path_buf()),
            ..self.clone()
        };
        let args = [
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--show-prefix",
        ];
        match probe.run_text(args) {
            Ok(text) => {
                let (common_dir, prefix) = text.split_once('\n').unwrap_or((&text, ""));
                let ours = Path::new(common_dir) == self.common_dir;
                Ok(ours.then(|| prefix.to_owned()))
            }
            // No repository is there.
            Err(Error::CommandFailed { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Returns the absolute git directory.
    #[must_use]
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// Sets `vars` in the environment of every `git` and `gh` command run for the repository
    /// from now on, replacing the variables set before, on top of the process's own
    /// environment.
    ///
    /// Git takes only the `GIT_*` variables that say how it reaches a remote and which
    /// configuration it reads, as of the process's own environment, never one that points it at
    /// another repository.
    pub fn set_command_env<K, V>(&mut self, vars: impl IntoIterator<Item = (K, V)>)
    where
        K: Into<OsString>,
        V: Into<OsString>,
    {
        self.env = vars
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect();
    }

    /// Has `command`, a git command that writes to a private repository and whose subcommand is
    /// still to come, write durably: what it writes reaches the disk before git reports it
    /// written, so a revision the log records never names an object or a pin that a crash lost.
    ///
    /// A git without `core.fsync` cannot do so for refs, so with one a crash can lose the pin.
    pub(crate) fn durable(&self, command: &mut Command) {
        let settings: &[&str] = if self.version.syncs_in_batches() {
            // A capture can write thousands of objects.
            &[
                "core.fsync=objects,derived-metadata,reference",
                "core.fsyncMethod=batch",
            ]
        } else if self.version.reads_core_fsync() {
            &[
                "core.fsync=objects,derived-metadata,reference",
                "core.fsyncMethod=fsync",
            ]
        } else {
            &["core.fsyncObjectFiles=true"]
        };
        for setting in settings {
            command.args(["-c", setting]);
        }
    }

    /// Adds the variables of [`Self::set_command_env`] to `command`'s environment.
    pub(crate) fn apply_env(&self, command: &mut Command) {
        command.envs(self.env.iter().map(|(key, value)| (key, value)));
    }

    /// Runs every command for the repository that reaches a remote from now on, its fetches and
    /// `gh`, so that nothing it runs can prompt.
    ///
    /// On Unix each runs in a session of its own, without the controlling terminal that git, ssh
    /// and credential helpers prompt on, whatever command the user set to run ssh.
    /// None asks an askpass helper either, which would prompt in a window.
    /// A command that would have to ask, such as a fetch that needs a passphrase, fails instead.
    /// No other command can prompt, since none reaches a remote.
    pub fn forbid_prompts(&mut self) {
        self.no_prompts = true;
    }

    /// Prepares `command`, which reaches a remote, as [`Self::forbid_prompts`] has it.
    pub(crate) fn prepare_remote(&self, command: &mut Command) {
        if self.no_prompts {
            command.envs(NO_PROMPT_ENV);
            without_terminal(command);
        }
    }

    /// Returns a `git` command bound to this repository, as [`Self::unbound`] makes it.
    pub(crate) fn command(&self) -> Command {
        let mut command = self.unbound();
        self.bind(&mut command);
        command
    }

    /// Returns a `git` command bound to this repository, as [`Self::unbound`] makes it, but
    /// that may use the transports the user allows: one that fetches.
    fn git(&self) -> Command {
        let mut command = self.base();
        self.bind(&mut command);
        command
    }

    /// Has `command` run in this repository.
    fn bind(&self, command: &mut Command) {
        match &self.work_tree {
            Some(work_tree) => command.arg("-C").arg(work_tree),
            None => command.arg("--git-dir").arg(&self.git_dir),
        };
    }

    /// Returns a `git` command bound to no repository, with [`COMMAND_CONFIG`], [`COMMAND_ENV`]
    /// and the environment the repository's commands get, that may use no transport.
    ///
    /// It reaches no remote whatever git's version and configuration, not even for an object a
    /// partial clone lacks, which some versions and paths fetch despite `GIT_NO_LAZY_FETCH`.
    pub(crate) fn unbound(&self) -> Command {
        let mut command = self.base();
        command.env("GIT_ALLOW_PROTOCOL", "");
        command
    }

    /// Returns a `git` command bound to no repository, with [`COMMAND_CONFIG`], [`COMMAND_ENV`]
    /// and the variables of [`Self::set_command_env`], and of `GIT_*` variables only the ones
    /// [`TRANSPORT_ENV`] and [`CONFIG_ENV`] name.
    ///
    /// A private repository's command runs in the clone's directory, and reads the clone's
    /// configuration, after the repository's own, and no other: no global or system file,
    /// which the clone's configuration already holds as it read them, and nothing it would
    /// evaluate again where the private repository is, such as a conditional include on the git
    /// directory.
    fn base(&self) -> Command {
        let private = self.clone.is_some();
        let mut command = Command::new("git");
        if let Some(clone) = &self.clone {
            command.arg("-C").arg(&clone.dir);
        }
        for (name, _) in std::env::vars_os() {
            if !kept_env(&name, private) {
                command.env_remove(name);
            }
        }
        command.args(COMMAND_CONFIG);
        command.envs(
            self.env
                .iter()
                .filter(|(name, _)| kept_env(name, private))
                .map(|(name, value)| (name, value)),
        );
        command.envs(COMMAND_ENV);
        if self.clone.is_none() {
            // Git reads the index even to compare trees or look up attributes in one, and dates
            // a split index's shared file anew as it does. The reviewed repository's commands
            // need no index, so they read none: the path names no file, and none writes one.
            let no_index = format!("cr-no-index-{}", crate::random::hex(12));
            command.env("GIT_INDEX_FILE", std::env::temp_dir().join(no_index));
        }
        if let Some(clone) = &self.clone {
            command
                .args(PRIVATE_CONFIG)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_COUNT", clone.config.len().to_string());
            for (index, ConfigEntry { key, value }) in clone.config.iter().enumerate() {
                command
                    .env(format!("GIT_CONFIG_KEY_{index}"), os_string(key))
                    .env(format!("GIT_CONFIG_VALUE_{index}"), os_string(value));
            }
        }
        command
    }

    /// Returns what a private repository serving this repository takes of it: the
    /// configuration git reads here, includes and all, but the keys [`UNSHARED_CONFIG`] names,
    /// with `true` for a key without a value, and the working tree, or the git directory of a
    /// bare repository.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot read the configuration.
    pub(crate) fn clone_context(&self) -> Result<Arc<CloneContext>, Error> {
        let output = self.run(["config", "--list", "--includes", "-z"])?;
        // `key NL value NUL`, or `key NUL` for a key without a value.
        let entries = output
            .stdout
            .split(|&byte| byte == 0)
            .filter(|entry| !entry.is_empty())
            .filter_map(|entry| {
                let (key, value) = match entry.iter().position(|&byte| byte == b'\n') {
                    Some(newline) => {
                        let (key, rest) = entry.split_at(newline);
                        (key, rest.get(1..).unwrap_or_default())
                    }
                    None => (entry, &b"true"[..]),
                };
                let lowered = key.to_ascii_lowercase();
                let shared = !UNSHARED_CONFIG.iter().any(|unshared| {
                    let unshared = unshared.as_bytes();
                    if unshared.ends_with(b".") {
                        lowered.starts_with(unshared)
                    } else {
                        lowered == unshared
                    }
                });
                shared.then(|| ConfigEntry {
                    key: key.to_vec(),
                    value: value.to_vec(),
                })
            });
        Ok(Arc::new(CloneContext {
            config: entries.collect(),
            dir: self.work_tree().unwrap_or(self.git_dir()).to_path_buf(),
            #[cfg(test)]
            children: None,
        }))
    }

    /// Returns the hash algorithm of the repository's objects, `sha1` or `sha256`.
    pub(crate) fn object_format(&self) -> Result<String, Error> {
        self.run_text(["rev-parse", "--show-object-format"])
    }

    /// Attaches a per-replay child-process counter for tests.
    #[cfg(test)]
    pub(crate) fn with_child_counter(&self, counter: Arc<ChildCounter>) -> Self {
        let mut cloned = self.clone();
        let ctx = cloned
            .clone
            .as_deref()
            .expect("archive repo has clone context");
        cloned.clone = Some(Arc::new(CloneContext {
            config: ctx.config.clone(),
            dir: ctx.dir.clone(),
            children: Some(counter),
        }));
        cloned
    }

    #[cfg(test)]
    fn child_counter(&self) -> Option<&Arc<ChildCounter>> {
        self.clone
            .as_deref()
            .and_then(|context| context.children.as_ref())
    }

    #[cfg(test)]
    pub(crate) fn acquire_child_permit(&self) -> Option<ChildPermit> {
        self.child_counter().map(ChildCounter::acquire)
    }

    /// Runs a git command and returns its standard output.
    fn run<I, S>(&self, args: I) -> Result<Output, Error>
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

    fn run_command<I, S>(command: Command, args: I) -> Result<Output, Error>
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

    fn run_command_tracked<I, S>(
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
    fn run_text<I, S>(&self, args: I) -> Result<String, Error>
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

    /// Resolves `rev` to the commit it names.
    ///
    /// # Errors
    ///
    /// Returns an error when `rev` does not name a commit.
    pub fn resolve_commit(&self, rev: &str) -> Result<ObjectId, Error> {
        let spec = format!("{rev}^{{commit}}");
        let text = self
            .run_text([
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &spec,
            ])
            .map_err(|_| Error::InvalidTarget(rev.to_owned()))?;
        Ok(ObjectId::parse(&text)?)
    }

    /// Returns every merge base of `target` and `head`, best first.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoMergeBase`] when the histories are unrelated, or a shallow clone does
    /// not hold the history they share.
    #[tracing::instrument(name = "git_merge_bases", skip_all)]
    pub fn merge_bases(&self, target: &ObjectId, head: &ObjectId) -> Result<Vec<ObjectId>, Error> {
        let bases = match self.run(["merge-base", "--all", target.as_str(), head.as_str()]) {
            Ok(output) => parse_oid_lines(&output.stdout)?,
            // `git merge-base` exits with 1 when there is none.
            Err(Error::CommandFailed { .. }) => Vec::new(),
            Err(err) => return Err(err),
        };
        if bases.is_empty() {
            return Err(Error::NoMergeBase {
                target: target.clone(),
                head: head.clone(),
            });
        }
        Ok(bases)
    }

    /// Returns whether the clone is shallow: its history stops at commits whose parents it does
    /// not have.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run.
    pub fn is_shallow(&self) -> Result<bool, Error> {
        Ok(self.run_text(["rev-parse", "--is-shallow-repository"])? == "true")
    }

    /// Whether the repository has the history of its commits as they were made, neither cut
    /// short nor grafted.
    pub(crate) fn has_whole_history(&self) -> Result<bool, Error> {
        Ok(!self.is_shallow()? && !self.common_dir().join("info/grafts").exists())
    }

    /// Returns those of `oids` the repository does not have, in their order.
    #[tracing::instrument(name = "git_missing", skip_all, fields(oids = oids.len()))]
    pub(crate) fn missing(&self, oids: &[ObjectId]) -> Result<Vec<ObjectId>, Error> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        let input = object_lines(oids);
        let output = self.run_with_input(
            &["cat-file", "--batch-check", "--buffer"],
            input.as_bytes(),
            &[0],
        )?;
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.strip_suffix(" missing"))
            .map(|oid| ObjectId::parse(oid).map_err(Error::from))
            .collect()
    }

    /// Returns every object `roots` reach, themselves included, but a commit's parents: its
    /// tree, every tree below it and every blob, without the commits gitlinks name.
    ///
    /// # Errors
    ///
    /// Returns [`Error::MissingObject`] when the repository lacks one of them, and an error when
    /// git fails.
    #[tracing::instrument(name = "git_closure", skip_all, fields(roots = roots.len()))]
    pub(crate) fn closure(&self, roots: &[ObjectId]) -> Result<Vec<ObjectId>, Error> {
        if roots.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(missing) = self.missing(roots)?.into_iter().next() {
            return Err(Error::MissingObject(missing));
        }
        let input = object_lines(roots);
        let output = self.run_with_input(
            &[
                "rev-list",
                "--objects",
                "--no-walk=unsorted",
                "--missing=print",
                "--stdin",
            ],
            input.as_bytes(),
            &[0],
        )?;
        // `<object> [<path>]`, or `?<object>` for one the repository lacks.
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| {
                let first = line.split(' ').next().unwrap_or_default();
                match first.strip_prefix('?') {
                    Some(missing) => Err(Error::MissingObject(ObjectId::parse(missing)?)),
                    None => Ok(ObjectId::parse(first)?),
                }
            })
            .collect()
    }

    /// Returns the tree of `commit`.
    ///
    /// # Errors
    ///
    /// Returns an error when `commit` is not a commit in the repository.
    pub fn tree_of(&self, commit: &ObjectId) -> Result<ObjectId, Error> {
        let text = self.run_text([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{commit}^{{tree}}"),
        ])?;
        Ok(ObjectId::parse(&text)?)
    }

    /// Returns the parents of `commit`, the first one first, or none for a root commit.
    ///
    /// # Errors
    ///
    /// Returns an error when `commit` is not a commit in the repository.
    pub(crate) fn parents(&self, commit: &ObjectId) -> Result<Vec<ObjectId>, Error> {
        // `rev-parse` prints an option it does not take, `--end-of-options` among them, as it
        // is, and an object ID never reads as an option.
        let output = self.run(["rev-parse", &format!("{commit}^@")])?;
        parse_oid_lines(&output.stdout)
    }

    /// Lists the changed entries between two commits, with rename detection.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails or prints output the engine cannot parse.
    pub fn diff_tree(&self, base: &ObjectId, head: &ObjectId) -> Result<Vec<RawChange>, Error> {
        self.diff_tree_with(base, head, &[])
    }

    /// Lists the changed entries between two commits, as [`Self::diff_tree`] does, with rename
    /// detection that no configuration changes, so links between revisions computed again
    /// follow the renames they followed before.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::diff_tree`].
    pub(crate) fn diff_tree_fixed(
        &self,
        base: &ObjectId,
        head: &ObjectId,
    ) -> Result<Vec<RawChange>, Error> {
        self.diff_tree_with(base, head, &[RENAME_LIMIT])
    }

    /// Lists the changed entries between two commits without finding renames, which only
    /// compares the trees: a renamed file is a deletion and an addition.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::diff_tree`].
    pub fn diff_tree_unrenamed(
        &self,
        base: &ObjectId,
        head: &ObjectId,
    ) -> Result<Vec<RawChange>, Error> {
        self.diff_tree_with(base, head, &["--no-renames"])
    }

    /// Resolves each snapshot in `snapshots` to its root tree (`<oid>^{tree}`) via one
    /// `git cat-file --batch-check` process.
    ///
    /// Commits, bare trees, and annotated tags all resolve to `tree <oid>`.
    /// Missing objects are omitted; any stderr diagnostic (such as a blob that cannot peel to a
    /// tree) or unexpected line count returns an empty map so callers fall back to individual
    /// queries.
    pub(crate) fn resolve_trees(&self, snapshots: &[&ObjectId]) -> HashMap<ObjectId, ObjectId> {
        if snapshots.is_empty() {
            return HashMap::new();
        }
        let mut input = String::with_capacity(snapshots.len() * 72);
        for snapshot in snapshots {
            input.push_str(snapshot.as_str());
            input.push_str("^{tree}\n");
        }
        let Ok(output) = self.run_with_input(
            &[
                "cat-file",
                "--batch-check=%(objecttype) %(objectname)",
                "--buffer",
            ],
            input.as_bytes(),
            &[0],
        ) else {
            return HashMap::new();
        };
        if !output.stderr.is_empty() {
            return HashMap::new();
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        if lines.len() != snapshots.len() {
            return HashMap::new();
        }
        let mut trees = HashMap::with_capacity(snapshots.len());
        for (&snapshot, line) in snapshots.iter().zip(lines) {
            if let Some(tree) = line
                .strip_prefix("tree ")
                .and_then(|resolved| ObjectId::parse(resolved).ok())
            {
                trees.insert(snapshot.clone(), tree);
            }
        }
        trees
    }

    /// Runs `git diff-tree --stdin` on resolved `(base_tree, head_tree)` pairs using Git's
    /// documented tree-pair protocol under `renames`.
    ///
    /// Any command failure, non-empty stderr diagnostic, stdout exceeding
    /// [`MAX_BOUNDED_STDOUT_BYTES`], or unexpected header or record returns `None` so the
    /// caller takes the ordinary [`Self::diff_tree_with`] path.
    pub(crate) fn try_diff_tree_batch(
        &self,
        tree_pairs: &[(&ObjectId, &ObjectId)],
        renames: DiffRenames,
    ) -> Option<Vec<Vec<RawChange>>> {
        self.try_diff_tree_batch_bounded(tree_pairs, renames, MAX_BOUNDED_STDOUT_BYTES)
    }

    fn try_diff_tree_batch_bounded(
        &self,
        tree_pairs: &[(&ObjectId, &ObjectId)],
        renames: DiffRenames,
        max_stdout_bytes: usize,
    ) -> Option<Vec<Vec<RawChange>>> {
        if tree_pairs.is_empty() {
            return Some(Vec::new());
        }
        let mut args = vec!["diff-tree", "-r", "-z", "--raw", "-M"];
        args.extend(renames.options());
        args.extend(["--no-abbrev", "--no-ext-diff", "--stdin"]);
        let mut input = String::with_capacity(tree_pairs.len() * 130);
        for &(base_tree, head_tree) in tree_pairs {
            input.push_str(base_tree.as_str());
            input.push(' ');
            input.push_str(head_tree.as_str());
            input.push('\n');
        }
        let stdout = Self::run_command_with_input_bounded(
            self.command(),
            &args,
            input.as_bytes(),
            max_stdout_bytes,
            #[cfg(test)]
            self.child_counter(),
        )?;
        diff_tree::parse_tree_batch(&stdout, tree_pairs).ok()
    }

    /// Lists the changed entries between two commits with the diff options `options`.
    fn diff_tree_with(
        &self,
        base: &ObjectId,
        head: &ObjectId,
        options: &[&str],
    ) -> Result<Vec<RawChange>, Error> {
        let mut args = vec!["diff-tree", "-r", "-z", "--raw", "-M"];
        args.extend(options);
        args.extend(["--no-abbrev", "--no-ext-diff", base.as_str(), head.as_str()]);
        let output = self.run(args)?;
        diff_tree::parse(&output.stdout)
    }

    /// Lists the commits in `base..head`, or every commit of `head` without a base, newest
    /// first, at most 500.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn commits(
        &self,
        base: Option<&str>,
        head: &str,
    ) -> Result<Vec<crate::review::Commit>, Error> {
        let range = match base {
            Some(base) => format!("{base}..{head}"),
            None => head.to_owned(),
        };
        let output = self.run([
            "log",
            "--max-count=500",
            // The user's configuration may turn it on, and it prints above each commit.
            "--no-show-signature",
            crate::review::LOG_FORMAT,
            &range,
            "--",
        ])?;
        Ok(crate::review::parse_log(&String::from_utf8_lossy(
            &output.stdout,
        )))
    }

    /// Returns the object `name` points to, or `None` when the ref does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error when git prints output the engine cannot parse.
    pub fn ref_target(&self, name: &str) -> Result<Option<ObjectId>, Error> {
        match self.run(["rev-parse", "--verify", "--quiet", name]) {
            Ok(output) => Ok(parse_oid_lines(&output.stdout)?.into_iter().next()),
            Err(Error::CommandFailed { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Returns whether `ancestor` is `descendant` or one of its ancestors; an object that does
    /// not resolve counts as not.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot be run.
    pub fn is_ancestor(&self, ancestor: &ObjectId, descendant: &str) -> Result<bool, Error> {
        match self.run(["merge-base", "--is-ancestor", ancestor.as_str(), descendant]) {
            Ok(_) => Ok(true),
            Err(Error::CommandFailed { .. }) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Lists every ref under `prefix` with its target.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails or prints output the engine cannot parse.
    pub fn refs_under(&self, prefix: &str) -> Result<Vec<RefEntry>, Error> {
        let output = self.run(["for-each-ref", "--format=%(refname) %(objectname)", prefix])?;
        let text = String::from_utf8_lossy(&output.stdout);
        text.lines()
            .map(|line| {
                let (name, oid) = line
                    .rsplit_once(' ')
                    .ok_or_else(|| Error::UnexpectedOutput {
                        program: "git",
                        command: "for-each-ref".to_owned(),
                        detail: line.to_owned(),
                    })?;
                Ok(RefEntry {
                    name: name.to_owned(),
                    target: ObjectId::parse(oid)?,
                })
            })
            .collect()
    }

    /// Starts a long-lived `git cat-file --batch` reader.
    ///
    /// # Errors
    ///
    /// Returns an error when the process cannot be started.
    pub fn blob_reader(&self) -> Result<BlobReader, Error> {
        BlobReader::spawn(self)
    }

    /// Returns the size in bytes of the object `oid`, without reading its content, which a
    /// [`BlobReader`] streams through its pipe even for a blob it does not keep.
    ///
    /// # Errors
    ///
    /// Returns an error when the object does not exist or git prints no size.
    pub fn blob_size(&self, oid: &ObjectId) -> Result<u64, Error> {
        let text = self.run_text(["cat-file", "-s", oid.as_str()])?;
        text.parse().map_err(|_| Error::UnexpectedOutput {
            program: "git",
            command: "cat-file -s".to_owned(),
            detail: text,
        })
    }

    /// Returns the blob at `path` in the tree of `commit`, taking `path` literally, or `None`
    /// when the tree holds no file there.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails or prints output the engine cannot parse.
    pub fn tree_file(&self, commit: &ObjectId, path: &str) -> Result<Option<ObjectId>, Error> {
        let output = self.run([
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            "--full-tree",
            commit.as_str(),
            "--",
            path,
        ])?;
        // `<mode> <type> <object>\t<path>`, for the one entry at `path`, if any.
        let entry = output
            .stdout
            .split(|&byte| byte == 0)
            .next()
            .unwrap_or_default();
        let Some(tab) = entry.iter().position(|&byte| byte == b'\t') else {
            return Ok(None);
        };
        let (meta, named) = entry.split_at(tab);
        if named.get(1..) != Some(path.as_bytes()) {
            return Ok(None);
        }
        let meta = String::from_utf8_lossy(meta);
        match meta.split(' ').collect::<Vec<_>>().as_slice() {
            [_, "blob", oid] => Ok(Some(ObjectId::parse(oid)?)),
            _ => Ok(None),
        }
    }

    /// Lists every blob of the tree of `commit` (regular files and symlinks) with its object.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails or prints output the engine cannot parse.
    pub fn tree_files(&self, commit: &ObjectId) -> Result<Vec<TreeFile>, Error> {
        Ok(self
            .list_tree(commit, false)?
            .into_iter()
            .map(|TreeBlob { path, oid, .. }| TreeFile { path, oid })
            .collect())
    }

    /// Lists every blob of the tree of `commit`, each with its size, which git reads from the
    /// object's header without its content.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails or prints output the engine cannot parse.
    pub fn tree_blobs(&self, commit: &ObjectId) -> Result<Vec<TreeBlob>, Error> {
        self.list_tree(commit, true)
    }

    fn list_tree(&self, commit: &ObjectId, sized: bool) -> Result<Vec<TreeBlob>, Error> {
        let mut args = vec!["ls-tree", "-r", "-z", "--full-tree"];
        if sized {
            args.push("-l");
        }
        args.push(commit.as_str());
        let output = self.run(args)?;
        let unexpected = |detail: &str| Error::UnexpectedOutput {
            program: "git",
            command: "ls-tree".to_owned(),
            detail: detail.to_owned(),
        };
        let mut files = Vec::new();
        for entry in output
            .stdout
            .split(|&byte| byte == 0)
            .filter(|entry| !entry.is_empty())
        {
            // `<mode> <type> <object>\t<path>`; only the path may be other than ASCII.
            let tab = entry
                .iter()
                .position(|&byte| byte == b'\t')
                .ok_or_else(|| unexpected(&String::from_utf8_lossy(entry)))?;
            let (meta, path) = entry.split_at(tab);
            let meta = std::str::from_utf8(meta).map_err(|err| unexpected(&err.to_string()))?;
            let path = path_text(path.get(1..).unwrap_or_default());
            // With `-l`, the size follows the object, padded with spaces.
            let mut fields = meta.split_whitespace();
            let (Some(_mode), Some(kind), Some(oid)) =
                (fields.next(), fields.next(), fields.next())
            else {
                return Err(unexpected(meta));
            };
            if kind != "blob" {
                continue;
            }
            let size = if sized {
                let size = fields.next().ok_or_else(|| unexpected(meta))?;
                size.parse().map_err(|_| unexpected(meta))?
            } else {
                0
            };
            files.push(TreeBlob {
                path,
                oid: ObjectId::parse(oid).map_err(|err| unexpected(&err.to_string()))?,
                size,
            });
        }
        Ok(files)
    }

    /// Finds the lines of the tree of `commit` that contain `needle` as a fixed string, in path
    /// and line order, ignoring case when `ignore_case` is set. Binary files are skipped. Stops
    /// after `limit` lines, and once `cancel` is set, which kills git within a few milliseconds
    /// even while it prints nothing; a stopped search returns what it found so far.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run, or fails other than by finding nothing.
    pub fn grep(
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

    /// Reads `linguist-generated` and `diff` attributes of `paths` from the `.gitattributes`
    /// files at commit `rev`.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails or prints output the engine cannot parse.
    pub fn generated_attributes(
        &self,
        rev: &ObjectId,
        paths: &[&str],
    ) -> Result<HashMap<String, bool>, Error> {
        if paths.is_empty() {
            return Ok(HashMap::new());
        }
        let input = nul_terminated(paths.iter().map(|path| path.as_bytes()));
        let output = attributes::check_at(
            self.version,
            || self.command(),
            rev,
            &GENERATED_ATTRIBUTES,
            |command, args| {
                Self::run_command_with_input_tracked(
                    command,
                    args,
                    &input,
                    &[0],
                    #[cfg(test)]
                    self.child_counter(),
                )
            },
        )??;
        Ok(parse_generated_attributes(&output.stdout))
    }

    /// Reads `linguist-generated` and `diff` attributes of `paths` at `rev` with stdout capped at
    /// `max_stdout_bytes`, returning `None` on overflow, stderr diagnostics, or failure so callers
    /// defer to [`Self::generated_attributes`].
    pub(crate) fn try_generated_attributes_bounded(
        &self,
        rev: &ObjectId,
        paths: &[&str],
        max_stdout_bytes: usize,
    ) -> Option<HashMap<String, bool>> {
        if paths.is_empty() {
            return Some(HashMap::new());
        }
        let input = nul_terminated(paths.iter().map(|path| path.as_bytes()));
        let stdout = attributes::check_at(
            self.version,
            || self.command(),
            rev,
            &GENERATED_ATTRIBUTES,
            |command, args| {
                Self::run_command_with_input_bounded(
                    command,
                    args,
                    &input,
                    max_stdout_bytes,
                    #[cfg(test)]
                    self.child_counter(),
                )
            },
        )
        .ok()??;
        Some(parse_generated_attributes(&stdout))
    }

    /// Runs this repository's git command with `input` on stdin.
    fn run_with_input(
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
    fn run_command_with_paths<'a>(
        command: Command,
        args: &[&str],
        paths: impl IntoIterator<Item = &'a [u8]>,
        success: &[i32],
    ) -> Result<Output, Error> {
        Self::run_command_with_input(command, args, &nul_terminated(paths), success)
    }

    /// Runs `command` with `args`, writing `input` to its standard input, and returns its
    /// standard output when it exits with one of the `success` codes.
    fn run_command_with_input(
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

    fn run_command_with_input_tracked(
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
    fn run_command_with_input_bounded(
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

    /// Returns the repository's default remote, which a shallow clone deepens from and whose
    /// default branch is the repository's: `origin`, or else the first remote.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn default_remote(&self) -> Result<Option<String>, Error> {
        let remotes = self.remotes()?;
        let origin = remotes.iter().find(|remote| remote.name == "origin");
        Ok(origin.or(remotes.first()).map(|remote| remote.name.clone()))
    }

    /// Lists the remotes that have a URL, by name, with the one git fetches from as configured,
    /// before any `insteadOf` rewrite, which [`Self::fetch_url`] applies.
    ///
    /// They come from the configuration, since `git remote` also lists a remote that only has
    /// other settings, such as a `remote.origin.prune` for every repository.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn remotes(&self) -> Result<Vec<Remote>, Error> {
        // `git config --get-regexp` exits with 1 when nothing matches.
        let output = Self::run_command_with_paths(
            self.command(),
            &["config", "-z", "--get-regexp", r"^remote\..+\.url$"],
            [],
            &[0, 1],
        )?;
        let mut urls: BTreeMap<String, String> = BTreeMap::new();
        for record in output.stdout.split(|&byte| byte == 0) {
            // A record is `key NL value`, with the remote's name, which may hold dots, between
            // `remote.` and `.url`.
            let Some((name, url)) = std::str::from_utf8(record).ok().and_then(|text| {
                let (key, url) = text.split_once('\n')?;
                Some((key.strip_prefix("remote.")?.strip_suffix(".url")?, url))
            }) else {
                continue;
            };
            // Git fetches from a remote's first URL and only pushes to the others, and an empty
            // one takes back those before it.
            if url.is_empty() {
                urls.remove(name);
            } else {
                urls.entry(name.to_owned())
                    .or_insert_with(|| url.to_owned());
            }
        }
        Ok(urls
            .into_iter()
            .map(|(name, url)| Remote { name, url })
            .collect())
    }

    /// Returns the URL git fetches the remote `name` from, after any `insteadOf` rewrite.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub(crate) fn fetch_url(&self, name: &str) -> Result<String, Error> {
        self.run_text(["ls-remote", "--get-url", "--", name])
    }

    /// Returns the value of the git configuration `key` for the repository, such as
    /// `core.sshCommand`, or `None` when it is not set.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run.
    pub fn config_value(&self, key: &str) -> Result<Option<String>, Error> {
        match self.run_text(["config", "--get", key]) {
            Ok(value) => Ok(Some(value)),
            // `git config --get` fails for a key that is not set.
            Err(Error::CommandFailed { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Returns the current branch name, or `None` on a detached HEAD.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn current_branch(&self) -> Result<Option<String>, Error> {
        let name = self.run_text(["branch", "--show-current"])?;
        Ok((!name.is_empty()).then_some(name))
    }

    /// Returns the short name of the repository's default branch, such as `origin/main`, or
    /// `None` when there is none to find; see [`Self::default_branch_ref`].
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run or prints output the engine cannot parse.
    pub fn default_branch(&self) -> Result<Option<String>, Error> {
        Ok(self.default_branch_ref()?.map(|name| {
            name.strip_prefix("refs/remotes/")
                .or_else(|| name.strip_prefix("refs/heads/"))
                .unwrap_or(&name)
                .to_owned()
        }))
    }

    /// Returns the full ref of the repository's default branch, such as
    /// `refs/remotes/origin/main`, or `None` when there is none to find.
    ///
    /// It is the branch `<remote>/HEAD` points to, or else the first of `<remote>/main`,
    /// `<remote>/master`, `main` and `master` that exists, where `<remote>` is the
    /// [default remote](Self::default_remote), or `origin` without one.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run or prints output the engine cannot parse.
    pub fn default_branch_ref(&self) -> Result<Option<String>, Error> {
        // Remote-tracking refs left without their remote are `origin`'s, if anyone's.
        let remote = self
            .default_remote()?
            .unwrap_or_else(|| "origin".to_owned());
        if let Some(name) = self.remote_default_branch(&remote)? {
            return Ok(Some(name));
        }
        for name in ["refs/heads/main", "refs/heads/master"] {
            if self.ref_target(&format!("{name}^{{commit}}"))?.is_some() {
                return Ok(Some(name.to_owned()));
            }
        }
        Ok(None)
    }

    /// Returns the full ref of `remote`'s default branch, such as `refs/remotes/origin/main`:
    /// the branch `<remote>/HEAD` points to, or else the first of `<remote>/main` and
    /// `<remote>/master` that exists.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run or prints output the engine cannot parse.
    pub fn remote_default_branch(&self, remote: &str) -> Result<Option<String>, Error> {
        if let Some(name) = self.remote_head(remote)? {
            return Ok(Some(name));
        }
        for name in [
            format!("refs/remotes/{remote}/main"),
            format!("refs/remotes/{remote}/master"),
        ] {
            if self.ref_target(&format!("{name}^{{commit}}"))?.is_some() {
                return Ok(Some(name));
            }
        }
        Ok(None)
    }

    /// Returns the full ref `<remote>/HEAD` points to, such as `refs/remotes/origin/main`, when it
    /// is set and resolves to a commit: the default branch the remote itself named, as a clone
    /// or `git remote set-head` records it.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run or prints output the engine cannot parse.
    pub fn remote_head(&self, remote: &str) -> Result<Option<String>, Error> {
        let target = match self.run_text([
            "symbolic-ref",
            "--quiet",
            &format!("refs/remotes/{remote}/HEAD"),
        ]) {
            Ok(target) => target,
            // Not set, or not a symbolic ref.
            Err(Error::CommandFailed { .. }) => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(self
            .ref_target(&format!("{target}^{{commit}}"))?
            .map(|_| target))
    }
}

/// Whether git commands keep the variable `name` of cr's environment or of the variables an
/// embedder sets: any but `GIT_*`, and of those only what [`TRANSPORT_ENV`] names, and what
/// [`CONFIG_ENV`] names unless the command runs in a `private` repository.
///
/// Names compare without case, as Windows has them.
fn kept_env(name: &OsStr, private: bool) -> bool {
    let name = name.to_string_lossy().to_ascii_uppercase();
    if !name.starts_with("GIT_") {
        return true;
    }
    let named = |names: &[&str]| {
        names.iter().any(|listed| {
            if listed.ends_with('_') {
                name.starts_with(listed)
            } else {
                name == *listed
            }
        })
    };
    named(&TRANSPORT_ENV) || (!private && named(&CONFIG_ENV))
}

/// `bytes` as an `OsString`: exactly on Unix, where any bytes are, and as UTF-8 elsewhere,
/// where git's own output is.
fn os_string(bytes: &[u8]) -> OsString {
    cfg_select! {
        unix => {
            use std::os::unix::ffi::OsStrExt as _;
            OsStr::from_bytes(bytes).to_owned()
        }
        _ => String::from_utf8_lossy(bytes).into_owned().into(),
    }
}

/// The text that names `path` in a review: `path` itself, or escaped when it is not UTF-8.
///
/// A path that itself looks escaped is escaped too, so no two paths share a name.
fn path_text(path: &[u8]) -> String {
    match std::str::from_utf8(path) {
        Ok(path) if !path.contains(r"\x") => path.to_owned(),
        _ => crate::text::escape_bytes(path),
    }
}

/// `oids` one per line, as git reads objects on its standard input.
pub(crate) fn object_lines(oids: &[ObjectId]) -> String {
    let mut lines = String::with_capacity(oids.len() * 65);
    for oid in oids {
        lines.push_str(oid.as_str());
        lines.push('\n');
    }
    lines
}

fn parse_oid_lines(stdout: &[u8]) -> Result<Vec<ObjectId>, Error> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| ObjectId::parse(line.trim()).map_err(Error::from))
        .collect()
}

/// Returns `paths` with a NUL after each, as git reads them with `-z --stdin`.
fn nul_terminated<'a>(paths: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path);
        input.push(0);
    }
    input
}

/// Parses `check-attr -z` output (`path NUL attribute NUL value NUL`) into whether each path is
/// generated: `linguist-generated` set or true, or `diff` unset.
fn parse_generated_attributes(stdout: &[u8]) -> HashMap<String, bool> {
    let mut generated: HashMap<String, bool> = HashMap::new();
    let fields: Vec<&[u8]> = stdout.split(|&byte| byte == 0).collect();
    let (records, _) = fields.as_chunks::<3>();
    for [path, attribute, value] in records {
        let path = String::from_utf8_lossy(path).into_owned();
        let is_generated = matches!(
            (*attribute, *value),
            (b"linguist-generated", b"set" | b"true") | (b"diff", b"unset")
        );
        *generated.entry(path).or_default() |= is_generated;
    }
    generated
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

#[cfg(all(test, unix))]
mod tests {
    use color_eyre::eyre;

    use super::*;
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

        let mut fill = git.command();
        git.prepare_remote(&mut fill);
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

    /// A blob's size comes without its content, and an object that does not exist has none.
    #[test]
    fn a_blob_size_needs_no_content() -> eyre::Result<()> {
        let repo = testing::committed(&[("a.rs", "fn a() {}\n")])?;
        let git = Repo::discover(repo.path())?;
        let blob = ObjectId::parse(&testing::git(repo.path(), &["rev-parse", "HEAD:a.rs"])?)?;
        assert_eq!(git.blob_size(&blob)?, 10);
        let missing = ObjectId::parse(&"1".repeat(40))?;
        assert!(git.blob_size(&missing).is_err());
        Ok(())
    }

    /// Resolving snapshots to root trees and feeding tree pairs to `git diff-tree --stdin` handles
    /// commits, bare trees (including `HEAD~2^{tree}` following `HEAD~2..HEAD~1`), empty diffs,
    /// and reversed pairs under both rename policies; diagnostics and stdout overruns return
    /// `None` so callers fall back to the ordinary path.
    #[test]
    fn tree_pair_batch_handles_bare_tree_after_commit_pair_and_falls_back_on_limit()
    -> eyre::Result<()> {
        let dir = testing::committed(&[("a.rs", "fn a() { 1 }\n")])?;
        let c1 = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        std::fs::write(dir.path().join("a.rs"), "fn a() { 2 }\n")?;
        std::fs::write(dir.path().join("b.rs"), "fn b() {}\n")?;
        testing::git(dir.path(), &["add", "."])?;
        testing::git(dir.path(), &["commit", "-m", "second"])?;
        let c2 = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        std::fs::write(dir.path().join("a.rs"), "fn a() { 3 }\n")?;
        std::fs::write(dir.path().join("c.rs"), "fn c() {}\n")?;
        testing::git(dir.path(), &["add", "."])?;
        testing::git(dir.path(), &["commit", "-m", "third"])?;
        let c3 = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;

        testing::git(
            dir.path(),
            &["tag", "-a", "v2", "-m", "annotated", c2.as_str()],
        )?;
        let tag = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "v2"])?)?;

        let git = Repo::discover(dir.path())?;
        let c1_tree = git.tree_of(&c1)?;
        let blob = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD:a.rs"])?)?;
        let missing = ObjectId::parse(&"1".repeat(40))?;

        let resolved = git.resolve_trees(&[&c1, &c2, &c3, &c1_tree, &tag, &missing]);
        let t1 = resolved
            .get(&c1)
            .ok_or_else(|| eyre::eyre!("missing c1 tree"))?;
        let t2 = resolved
            .get(&c2)
            .ok_or_else(|| eyre::eyre!("missing c2 tree"))?;
        let t3 = resolved
            .get(&c3)
            .ok_or_else(|| eyre::eyre!("missing c3 tree"))?;
        let tag_tree = resolved
            .get(&tag)
            .ok_or_else(|| eyre::eyre!("missing annotated tag tree"))?;
        assert_eq!(resolved.get(&c1_tree), Some(&c1_tree));
        assert_eq!(t1, &c1_tree);
        assert_eq!(tag_tree, t2);
        assert!(!resolved.contains_key(&missing));
        // A blob cannot peel to `^{tree}` and writes a git diagnostic, so the batch falls back.
        assert_eq!(git.resolve_trees(&[&c1, &blob]).len(), 0);

        let tree_pairs = [(t1, t2), (&c1_tree, t3), (tag_tree, t3), (t3, t3), (t3, t1)];
        let snapshot_pairs = [
            (&c1, &c2),
            (&c1_tree, &c3),
            (&tag, &c3),
            (&c3, &c3),
            (&c3, &c1),
        ];
        for renames in [DiffRenames::Configured, DiffRenames::Fixed] {
            let batched = git
                .try_diff_tree_batch(&tree_pairs, renames)
                .ok_or_else(|| eyre::eyre!("expected tree-pair batch to succeed"))?;
            for (got, (base, head)) in batched.iter().zip(snapshot_pairs) {
                let expected = match renames {
                    DiffRenames::Configured => git.diff_tree(base, head)?,
                    DiffRenames::Fixed => git.diff_tree_fixed(base, head)?,
                };
                assert_eq!(got, &expected);
            }
            assert_ne!(batched[1].len(), 0);
            assert_eq!(batched[3].len(), 0);
        }

        // Stdout exceeding the configured cap terminates git cleanly and returns `None`.
        assert!(
            git.try_diff_tree_batch_bounded(&tree_pairs, DiffRenames::Configured, 32)
                .is_none()
        );
        // Any stderr diagnostic (such as an invalid tree OID) returns `None` for fallback.
        assert!(
            git.try_diff_tree_batch(&[(t1, t2), (&missing, t3)], DiffRenames::Configured)
                .is_none()
        );
        Ok(())
    }

    /// When a child exits non-zero before reading all of a large stdin payload, the writer's
    /// `BrokenPipe` must not hide `Error::CommandFailed` and the child's stderr.
    #[test]
    fn run_command_with_input_reports_command_failed_before_broken_pipe() -> eyre::Result<()> {
        let dir = testing::committed(&[("a.rs", "fn a() {}\n")])?;
        let git = Repo::discover(dir.path())?;
        let large_input = vec![b'x'; 256 * 1024];
        let result = Repo::run_command_with_input(
            git.command(),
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
