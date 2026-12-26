//! The git command line, which answers the engine's questions about a repository.

mod attributes;
pub(super) mod blobs;
pub(super) mod capture;
pub(super) mod check;
mod fetch;
mod grep;
pub(super) mod ignore;
pub(super) mod import;
mod log;
mod pack;
mod read;
mod refs;
mod run;
pub(super) mod scratch;
mod version;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

pub(super) use pack::ObjectCounts;
pub(super) use refs::Identity;
#[cfg(test)]
pub(crate) use run::{ChildCounter, ChildPermit};
use version::Version;

use super::policy::CommandPolicy;
use crate::error::Error;
#[cfg(doc)]
use crate::git::Repo;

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
/// its own and keeps no reflogs, so what it holds and for how long is cr's decision.
const PRIVATE_CONFIG: [&str; 6] = [
    "-c",
    "gc.auto=0",
    "-c",
    "maintenance.auto=false",
    "-c",
    "core.logAllRefUpdates=false",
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
/// turn off, the filter drivers and the command that lists the refs of a borrowed repository,
/// which no command cr runs may start, and the setting `core.fsync` replaced, which has git warn
/// on every command.
const UNSHARED_CONFIG: [&str; 10] = [
    "core.alternaterefscommand",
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

/// Where a repository is.
#[derive(Debug, Clone)]
pub(super) struct RepoPaths {
    pub work_tree: Option<PathBuf>,
    pub git_dir: PathBuf,
    /// The directory holding objects and refs, shared by all worktrees of one clone.
    pub common_dir: PathBuf,
}

/// The installed git, run for one repository.
#[derive(Debug, Clone)]
pub(super) struct Cli {
    /// Git's version when the repository was opened.
    pub version: Version,
    pub paths: RepoPaths,
    pub policy: CommandPolicy,
    /// For a private repository, what its commands take of the clone it serves; see
    /// [`Self::clone_context`].
    pub clone: Option<Arc<CloneContext>>,
}

/// What a private repository's commands take of the reviewed clone they serve: its
/// configuration as git reads it there, in place of every configuration file but the private
/// repository's own, and the directory they run in, the clone's checkout or the git directory
/// of a bare clone, so that a relative path in that configuration means what it means there.
#[derive(Debug, Clone)]
pub(crate) struct CloneContext {
    pub config: Vec<ConfigEntry>,
    pub dir: PathBuf,
    /// The hash algorithm of the clone's objects, and so of its own: `sha1` or `sha256`.
    pub format: String,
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

impl Cli {
    /// The installed git, run for the repository containing `path`.
    pub(in crate::git) fn discover(path: &Path) -> Result<Self, Error> {
        let mut probe = Self {
            version: Version::OLDEST,
            paths: RepoPaths {
                work_tree: Some(path.to_path_buf()),
                git_dir: PathBuf::new(),
                common_dir: PathBuf::new(),
            },
            policy: CommandPolicy::default(),
            clone: None,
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
        probe.paths = RepoPaths {
            work_tree,
            git_dir: PathBuf::from(git_dir),
            common_dir: PathBuf::from(common_dir),
        };
        Ok(probe)
    }

    /// The same git, run for the private repository at `path`, which serves this repository and
    /// has its object format, `format`.
    pub(in crate::git) fn private(&self, path: &Path, format: String) -> Result<Self, Error> {
        Ok(Self {
            version: self.version,
            paths: RepoPaths {
                work_tree: None,
                git_dir: path.to_path_buf(),
                common_dir: path.to_path_buf(),
            },
            policy: self.policy.clone(),
            clone: Some(Arc::new(self.clone_context(format)?)),
        })
    }

    /// Creates the private repository this runs for, bare.
    pub(in crate::git) fn init(&self) -> Result<(), Error> {
        // No template, which could name hooks or alternates of its own.
        let format = format!("--object-format={}", self.object_format()?);
        let mut init = self.unbound();
        self.durable(&mut init);
        init.args(["init", "--quiet", "--bare", "--template=", &format])
            .arg(&self.paths.git_dir);
        Self::run_command(init, [] as [&str; 0])?;
        Ok(())
    }

    /// Has `command`, a git command that writes to a private repository and whose subcommand is
    /// still to come, write durably: what it writes reaches the disk before git reports it
    /// written, so a revision the log records never names an object or a pin that a crash lost.
    ///
    /// A git without `core.fsync` cannot do so for refs, so with one a crash can lose the pin.
    pub(in crate::git) fn durable(&self, command: &mut Command) {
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

    /// Returns a `git` command bound to this repository, as [`Self::unbound`] makes it.
    pub(in crate::git) fn command(&self) -> Command {
        let mut command = self.unbound();
        self.bind(&mut command);
        command
    }

    /// Returns a `git` command bound to this repository, as [`Self::unbound`] makes it, but
    /// that may use the transports the user allows: one that fetches.
    pub(in crate::git) fn git(&self) -> Command {
        let mut command = self.base();
        self.bind(&mut command);
        command
    }

    /// Has `command` run in this repository.
    pub(in crate::git) fn bind(&self, command: &mut Command) {
        match &self.paths.work_tree {
            Some(work_tree) => command.arg("-C").arg(work_tree),
            None => command.arg("--git-dir").arg(&self.paths.git_dir),
        };
    }

    /// Returns a `git` command bound to no repository, with [`COMMAND_CONFIG`], [`COMMAND_ENV`]
    /// and the environment the repository's commands get, that may use no transport.
    ///
    /// It reaches no remote whatever git's version and configuration, not even for an object a
    /// partial clone lacks, which some versions and paths fetch despite `GIT_NO_LAZY_FETCH`.
    pub(in crate::git) fn unbound(&self) -> Command {
        let mut command = self.base();
        command.env("GIT_ALLOW_PROTOCOL", "");
        command
    }

    /// Returns a `git` command bound to no repository, with [`COMMAND_CONFIG`], [`COMMAND_ENV`]
    /// and the variables of [`Repo::set_command_env`], and of `GIT_*` variables only the ones
    /// [`TRANSPORT_ENV`] and [`CONFIG_ENV`] name.
    ///
    /// A private repository's command runs in the clone's directory, and reads the clone's
    /// configuration, after the repository's own, and no other: no global or system file,
    /// which the clone's configuration already holds as it read them, and nothing it would
    /// evaluate again where the private repository is, such as a conditional include on the git
    /// directory.
    pub(in crate::git) fn base(&self) -> Command {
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
            self.policy
                .env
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
    pub(in crate::git) fn clone_context(&self, format: String) -> Result<CloneContext, Error> {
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
        let work_tree = self.paths.work_tree.as_ref();
        Ok(CloneContext {
            config: entries.collect(),
            dir: work_tree.unwrap_or(&self.paths.git_dir).clone(),
            format,
            #[cfg(test)]
            children: None,
        })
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
pub(super) fn os_string(bytes: &[u8]) -> OsString {
    cfg_select! {
        unix => {
            use std::os::unix::ffi::OsStrExt as _;
            OsStr::from_bytes(bytes).to_owned()
        }
        _ => String::from_utf8_lossy(bytes).into_owned().into(),
    }
}
