//! The version of the installed git, and which options it takes.
//!
//! Systems in wide use ship a git that is years old, so an option newer than
//! [`Version::OLDEST`] needs a method here that says since when git has it, and another way
//! for the versions before.

use std::process::Command;

use super::Cli;
use crate::error::Error;

/// The version of the installed git.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::git) struct Version {
    major: u32,
    minor: u32,
}

impl Version {
    /// The oldest git the engine runs with, which is Ubuntu 22.04's.
    ///
    /// `task test:old-git` runs the engine's tests with it.
    pub(in crate::git) const OLDEST: Self = Self::new(2, 34);

    const fn new(major: u32, minor: u32) -> Self {
        Self { major, minor }
    }

    /// Asks the installed git for its version with `command`, a git command whose arguments are
    /// still to come.
    ///
    /// # Errors
    ///
    /// Returns [`Error::GitTooOld`] for a version before [`Self::OLDEST`], and an error when
    /// git cannot run or prints no version.
    pub(in crate::git) fn installed(command: Command) -> Result<Self, Error> {
        let output = Cli::run_command(command, ["--version"])?;
        Self::supported(&String::from_utf8_lossy(&output.stdout))
    }

    /// Reads a supported version from `printed`, the output of `git --version`, such as
    /// `git version 2.39.5 (Apple Git-154)`.
    fn supported(printed: &str) -> Result<Self, Error> {
        let number = printed.split_whitespace().nth(2).unwrap_or_default();
        let mut parts = number.split('.').map(str::parse);
        let (Some(Ok(major)), Some(Ok(minor))) = (parts.next(), parts.next()) else {
            return Err(Error::UnexpectedOutput {
                program: "git",
                command: "--version".to_owned(),
                detail: format!("no version in {:?}", printed.trim()),
            });
        };
        let version = Self::new(major, minor);
        if version < Self::OLDEST {
            return Err(Error::GitTooOld {
                installed: number.to_owned(),
                oldest: format!("{}.{}", Self::OLDEST.major, Self::OLDEST.minor),
            });
        }
        Ok(version)
    }

    /// Whether `git ls-files` takes `--sparse`.
    pub(in crate::git) fn lists_sparse_directories(self) -> bool {
        self >= Self::new(2, 35)
    }

    /// Whether git takes `core.fsync`, which replaced `core.fsyncObjectFiles`.
    pub(in crate::git) fn reads_core_fsync(self) -> bool {
        self >= Self::new(2, 36)
    }

    /// Whether git takes `batch` for `core.fsyncMethod`.
    pub(in crate::git) fn syncs_in_batches(self) -> bool {
        self >= Self::new(2, 37)
    }

    /// Whether `git check-attr` takes `--source`.
    pub(in crate::git) fn checks_attributes_of_a_commit(self) -> bool {
        self >= Self::new(2, 40)
    }
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;

    use super::*;

    /// The versions git, Apple and Git for Windows print are read by their numbers.
    #[test]
    fn a_printed_version_is_read() -> eyre::Result<()> {
        for (printed, version) in [
            ("git version 2.34.1\n", Version::new(2, 34)),
            ("git version 2.39.5 (Apple Git-154)\n", Version::new(2, 39)),
            ("git version 2.45.1.windows.1\n", Version::new(2, 45)),
            ("git version 2.100.0-rc1\n", Version::new(2, 100)),
            ("git version 3.0.0\n", Version::new(3, 0)),
        ] {
            assert_eq!(Version::supported(printed)?, version, "{printed}");
        }
        Ok(())
    }

    /// An unsupported git is refused by a message that says which one is needed.
    #[test]
    fn an_older_git_is_refused() {
        let refused = |printed| Version::supported(printed).map_err(|err| err.to_string());
        assert_eq!(
            refused("git version 2.30.2\n"),
            Err("git 2.30.2 is too old: install git 2.34 or newer".to_owned())
        );
        assert_eq!(
            refused("what\n"),
            Err(r#"unexpected output from git --version: no version in "what""#.to_owned())
        );
    }
}
