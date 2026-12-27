//! The git command line, which answers the engine's questions about a repository.

mod attributes;
mod blobs;
mod capture;
mod check;
mod diff_tree;
mod fetch;
mod grep;
mod ignore;
mod import;
mod log;
mod operations;
mod pack;
mod read;
mod refs;
mod run;
mod scratch;
mod version;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

#[cfg(test)]
pub(crate) use run::{ChildCounter, ChildPermit};
use version::Version;

use super::operations::{ConfigEntry, Git, Place, RepoPaths};
use super::policy::{COMMAND_CONFIG, CommandPolicy};
use crate::error::Error;
#[cfg(doc)]
use crate::git::Repo;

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

/// Keys of the clone's configuration, by name, or by section for a name ending in `.`, that a
/// private repository's commands never take: those that describe the clone's own repository,
/// the includes already read, the hooks configuration defines, which `core.hooksPath` does not
/// turn off, the filter drivers and the command that lists the refs of a borrowed repository,
/// which no command cr runs may start, the setting `core.fsync` replaced, which has git warn on
/// every command, and how a new repository keeps its refs, since libgit2 cannot lock them in
/// tables.
const UNSHARED_CONFIG: [&str; 11] = [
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
    "init.defaultrefformat",
];

/// The installed git, as the engine's [`Git`].
#[derive(Debug)]
struct InstalledGit {
    /// Its version when the repository was opened.
    version: Version,
}

impl InstalledGit {
    fn at<'a>(&self, place: &'a Place) -> Cli<'a> {
        Cli {
            version: self.version,
            place,
            beside: None,
        }
    }
}

/// The installed git, and the place of the repository containing `path`.
pub(super) fn discover(path: &Path) -> Result<(Arc<dyn Git>, Place), Error> {
    let mut place = Place {
        paths: RepoPaths {
            work_tree: Some(path.to_path_buf()),
            git_dir: PathBuf::new(),
            common_dir: PathBuf::new(),
        },
        policy: CommandPolicy::default(),
        clone: None,
    };
    let unversioned = Cli {
        version: Version::OLDEST,
        place: &place,
        beside: None,
    };
    let git = InstalledGit {
        version: Version::installed(unversioned.unbound())?,
    };
    let probe = git.at(&place);
    let git_dir = probe.run_text(["rev-parse", "--absolute-git-dir"])?;
    let common_dir = probe.run_text(["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let bare = probe.run_text(["rev-parse", "--is-bare-repository"])? == "true";
    let work_tree = if bare {
        None
    } else {
        Some(PathBuf::from(
            probe.run_text(["rev-parse", "--show-toplevel"])?,
        ))
    };
    place.paths = RepoPaths {
        work_tree,
        git_dir: PathBuf::from(git_dir),
        common_dir: PathBuf::from(common_dir),
    };
    Ok((Arc::new(git), place))
}

/// The installed git, run for one place.
#[derive(Debug, Clone, Copy)]
struct Cli<'a> {
    version: Version,
    place: &'a Place,
    /// Another repository whose objects the commands read too, but not its settings; see
    /// [`Self::beside`].
    beside: Option<&'a Place>,
}

impl<'a> Cli<'a> {
    /// Has the commands of this private repository, which may write no objects, read those of
    /// `other` too.
    ///
    /// Asked for an object that a partial clone lacks, some versions of git try to fetch it and
    /// fail for that. Here nothing says that `other` is a partial clone, so the object is only
    /// missing.
    fn beside(self, other: Cli<'a>) -> Self {
        Self {
            beside: Some(other.place),
            ..self
        }
    }
}

impl Cli<'_> {
    /// Creates the private repository this runs for, bare.
    fn init(&self) -> Result<(), Error> {
        // No template, which could name hooks or alternates of its own.
        let format = format!("--object-format={}", self.object_format()?);
        let mut init = self.unbound();
        self.durable(&mut init);
        init.args(["init", "--quiet", "--bare", "--template=", &format])
            .arg(&self.place.paths.git_dir);
        Self::run_command(init, [] as [&str; 0])?;
        Ok(())
    }

    /// Has `command`, a git command that writes to a private repository and whose subcommand is
    /// still to come, write durably: what it writes reaches the disk before git reports it
    /// written, so a revision the log records never names an object or a pin that a crash lost.
    ///
    /// A git without `core.fsync` cannot do so for refs, so with one a crash can lose the pin.
    fn durable(&self, command: &mut Command) {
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
    fn command(&self) -> Command {
        let mut command = self.unbound();
        self.bind(&mut command);
        if let Some(other) = self.beside {
            let objects = other.paths.common_dir.join("objects");
            command.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", quoted(&objects));
        }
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
        match &self.place.paths.work_tree {
            Some(work_tree) => command.arg("-C").arg(work_tree),
            None => command.arg("--git-dir").arg(&self.place.paths.git_dir),
        };
    }

    /// Returns a `git` command bound to no repository, as [`Self::base`] makes it, that may use no
    /// transport.
    ///
    /// It reaches no remote whatever git's version and configuration, not even for an object a
    /// partial clone lacks, which some versions and paths fetch despite `GIT_NO_LAZY_FETCH`.
    fn unbound(&self) -> Command {
        let mut command = self.base();
        command.env("GIT_ALLOW_PROTOCOL", "");
        command
    }

    /// Returns a `git` command bound to no repository, with [`COMMAND_CONFIG`] and the environment
    /// that [`CommandPolicy::set_env`] sets.
    ///
    /// A private repository's command runs in the clone's directory, and reads the clone's
    /// configuration, after the repository's own, and no other: no global or system file,
    /// which the clone's configuration already holds as it read them, and nothing it would
    /// evaluate again where the private repository is, such as a conditional include on the git
    /// directory.
    fn base(&self) -> Command {
        let private = self.place.clone.is_some();
        let mut command = Command::new("git");
        if let Some(clone) = &self.place.clone {
            command.arg("-C").arg(&clone.dir);
        }
        command.args(COMMAND_CONFIG);
        self.place.policy.set_env(&mut command, private);
        if self.place.clone.is_none() {
            // Git reads the index even to compare trees or look up attributes in one, and dates
            // a split index's shared file anew as it does. The reviewed repository's commands
            // need no index, so they read none: the path names no file, and none writes one.
            let no_index = format!("cr-no-index-{}", crate::random::hex(12));
            command.env("GIT_INDEX_FILE", std::env::temp_dir().join(no_index));
        }
        if let Some(clone) = &self.place.clone {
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

    /// Returns the configuration that a private repository serving this repository takes of it:
    /// the one git reads here, includes and all, but the keys [`UNSHARED_CONFIG`] names, with
    /// `true` for a key without a value.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot read the configuration.
    fn shared_config(&self) -> Result<Vec<ConfigEntry>, Error> {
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
                // A private repository has all of what it has, whichever remote fills a partial clone.
                let shared = shared
                    && !(lowered.starts_with(b"remote.")
                        && (lowered.ends_with(b".promisor")
                            || lowered.ends_with(b".partialclonefilter")));
                shared.then(|| ConfigEntry {
                    key: key.to_vec(),
                    value: value.to_vec(),
                })
            });
        Ok(entries.collect())
    }
}

/// `path` in quotes, as git reads one of a list whose separator it may hold.
fn quoted(path: &Path) -> OsString {
    let mut quoted = vec![b'"'];
    for &byte in path.as_os_str().as_encoded_bytes() {
        if matches!(byte, b'"' | b'\\') {
            quoted.push(b'\\');
        }
        quoted.push(byte);
    }
    quoted.push(b'"');
    os_string(&quoted)
}

/// `bytes` as an `OsString`: exactly on Unix, where any bytes are, and as UTF-8 elsewhere,
/// where git's own output is.
fn os_string(bytes: &[u8]) -> OsString {
    cfg_select! {
        unix => {
            use std::os::unix::ffi::OsStrExt as _;
            std::ffi::OsStr::from_bytes(bytes).to_owned()
        }
        _ => String::from_utf8_lossy(bytes).into_owned().into(),
    }
}

/// The installed git, run for the place of `repo`.
#[cfg(test)]
fn of(repo: &super::Repo) -> Cli<'_> {
    Cli {
        version: Version::installed(Command::new("git")).expect("git is installed"),
        place: &repo.place,
        beside: None,
    }
}
