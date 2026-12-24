//! Looking up attributes as a commit's `.gitattributes` files set them.

use std::path::PathBuf;
use std::process::Command;

use super::Repo;
use super::version::Version;
use crate::error::Error;
use crate::ids::ObjectId;

/// Has `run` look up `attributes` as the `.gitattributes` files of `commit` set them, giving it
/// a command of the repository `command` makes commands for and the arguments of a
/// `git check-attr` that reads NUL-terminated paths from its standard input.
///
/// # Errors
///
/// Returns an error when git cannot read the commit.
pub(super) fn check_at<T>(
    version: Version,
    command: impl Fn() -> Command,
    commit: &ObjectId,
    attributes: &[&str],
    run: impl FnOnce(Command, &[&str]) -> T,
) -> Result<T, Error> {
    let mut args = vec!["check-attr", "-z", "--stdin"];
    let mut check = command();
    if version.checks_attributes_of_a_commit() {
        args.extend(["--source", commit.as_str()]);
        args.extend(attributes);
        return Ok(run(check, &args));
    }
    // An older git looks attributes up in an index only, so it gets one of the commit.
    let index = CommitIndex::new(command(), commit)?;
    index.select(&mut check);
    args.push("--cached");
    args.extend(attributes);
    Ok(run(check, &args))
}

/// A temporary index that holds a commit's files, removed when dropped.
struct CommitIndex {
    path: PathBuf,
}

impl CommitIndex {
    /// Has `command`, a git command whose subcommand is still to come, write the index.
    fn new(mut command: Command, commit: &ObjectId) -> Result<Self, Error> {
        let name = format!("cr-index-{}", crate::random::hex(12));
        let index = Self {
            path: std::env::temp_dir().join(name),
        };
        index.select(&mut command);
        Repo::run_command(command, ["read-tree", commit.as_str()])?;
        Ok(index)
    }

    /// Has `command` use the index, whole even in a sparse checkout: there, git would write a
    /// sparse index, whose trees go into the repository's object database, and would ignore the
    /// `.gitattributes` files outside of the checkout.
    fn select(&self, command: &mut Command) {
        command
            .env("GIT_INDEX_FILE", &self.path)
            .args(["-c", "core.sparseCheckout=false"]);
    }
}

impl Drop for CommitIndex {
    fn drop(&mut self) {
        // An index left behind only takes space.
        if let Err(err) = std::fs::remove_file(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.path.display(), %err, "could not remove an index");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::time::SystemTime;

    use color_eyre::eyre;

    use super::*;
    use crate::testing;

    /// Returns when each file below `dir` was last modified.
    fn dated(dir: &Path) -> eyre::Result<BTreeMap<PathBuf, SystemTime>> {
        let mut files = BTreeMap::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                files.extend(dated(&entry.path())?);
            } else {
                files.insert(entry.path(), entry.metadata()?.modified()?);
            }
        }
        Ok(files)
    }

    /// Without `--source`, git finds the attributes a commit sets on a path outside of the sparse
    /// checkout, whatever later commits, the index and the working tree say of it, writes nothing
    /// into the repository, and leaves no index behind.
    #[test]
    fn a_commits_attributes_are_found_without_source() -> eyre::Result<()> {
        let dir = testing::committed(&[
            ("in/a.rs", "fn a() {}\n"),
            ("out/.gitattributes", "*.key filter=crypt\n"),
            ("out/deep/a.key", "ciphertext\n"),
        ])?;
        let commit = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        testing::git(dir.path(), &["rm", "-q", "out/.gitattributes"])?;
        testing::git(dir.path(), &["commit", "-q", "-m", "no attributes"])?;
        // Only `init` takes the two options in every version.
        testing::git(
            dir.path(),
            &["sparse-checkout", "init", "--cone", "--sparse-index"],
        )?;
        testing::git(dir.path(), &["sparse-checkout", "set", "in"])?;
        let repo = Repo::discover(dir.path())?;
        let before = dated(repo.git_dir())?;

        let mut index = None;
        let output = check_at(
            Version::OLDEST,
            || repo.command(),
            &commit,
            &["filter"],
            |command, args| {
                index = command
                    .get_envs()
                    .find(|(name, _)| *name == "GIT_INDEX_FILE")
                    .and_then(|(_, path)| path.map(PathBuf::from));
                let paths: [&[u8]; 2] = [b"in/a.rs", b"out/deep/a.key"];
                Repo::run_command_with_paths(command, args, paths, &[0])
            },
        )??;

        assert_eq!(
            String::from_utf8(output.stdout)?.replace('\0', " "),
            "in/a.rs filter unspecified out/deep/a.key filter crypt "
        );
        assert_eq!(dated(repo.git_dir())?, before);
        let index = index.ok_or_else(|| eyre::eyre!("no index was named"))?;
        assert!(!index.exists(), "{} is left behind", index.display());
        Ok(())
    }
}
