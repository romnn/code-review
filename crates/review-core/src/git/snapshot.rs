//! Synthetic snapshot commits capturing the working tree, written into a private repository.
//!
//! A capture reads the reviewed repository's working tree and index and writes nothing there:
//! it stages a copy of the index in a [`Scratch`] directory, with the private repository as the
//! only object database, after importing the objects of `HEAD` and of the index it lacks.

use std::collections::BTreeSet;
use std::process::Command;

use serde::Serialize;

use super::cli::{Cli, check_at};
use super::scratch::{Objects, Scratch};
use super::{Busy, PrivateRepo, Repo, path_text};
use crate::error::Error;
use crate::ids::ObjectId;

/// The fixed identity and date of snapshot commits, so that two captures of identical content on
/// the same `HEAD` produce the same commit and deduplicate.
const SNAPSHOT_ENV: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "code-review"),
    ("GIT_AUTHOR_EMAIL", "code-review@localhost"),
    ("GIT_AUTHOR_DATE", "2000-01-01T00:00:00+0000"),
    ("GIT_COMMITTER_NAME", "code-review"),
    ("GIT_COMMITTER_EMAIL", "code-review@localhost"),
    ("GIT_COMMITTER_DATE", "2000-01-01T00:00:00+0000"),
];

/// The tree a working-tree capture records, and the `HEAD` it was taken on.
struct WorktreeTree {
    tree: ObjectId,
    /// `None` when `HEAD` is unborn.
    head: Option<ObjectId>,
    left_out: LeftOut,
}

/// A capture of the working tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeCapture {
    /// The snapshot: a synthetic commit whose parent is `HEAD`, or `HEAD` itself when nothing is
    /// beyond it.
    pub commit: ObjectId,
    /// The changes it did not take.
    pub left_out: LeftOut,
}

/// The paths that differ in the working tree from their entry in the index, but whose staged
/// entry a capture kept, if they have one, rather than what is on disk.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LeftOut {
    /// Those, sorted, whose `filter` attribute is set, whose driver would have to run on them;
    /// they are captured once staged.
    ///
    /// A path counts as filtered when the attribute is set in the working tree's, the index's or
    /// `HEAD`'s attributes.
    /// A path whose file only looks changed to git, such as one touched without being edited,
    /// may be listed too.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub filtered: Vec<String>,
    /// Those, sorted, that git cannot read: what it refuses to add, such as a file the user may
    /// not read or a repository without a commit, and the folders it cannot look into, which end
    /// in `/`, with the tracked files in them, whether or not they changed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unreadable: Vec<String>,
}

impl LeftOut {
    /// Whether the capture left out `path`, itself or as part of a folder.
    #[must_use]
    pub fn contains(&self, path: &str) -> bool {
        let mut paths = self.filtered.iter().chain(&self.unreadable);
        paths.any(|left_out| {
            path.strip_prefix(left_out.as_str())
                .is_some_and(|rest| rest.is_empty() || left_out.ends_with('/'))
        })
    }

    /// Says that files under a filter driver, such as LFS, were not captured, or `None` when
    /// there are none.
    #[must_use]
    pub fn filtered_note(&self) -> Option<String> {
        match self.filtered.len() {
            0 => None,
            1 => Some("1 filtered file (such as LFS) not captured until staged".to_owned()),
            count => Some(format!(
                "{count} filtered files (such as LFS) not captured until staged"
            )),
        }
    }

    /// Says what was not captured because git cannot read it, or `None` when it read everything.
    #[must_use]
    pub fn unreadable_note(&self) -> Option<String> {
        match self.unreadable.as_slice() {
            [] => None,
            [path] => Some(format!("Not captured, git cannot read it: {path}")),
            [path, rest @ ..] => Some(format!(
                "Not captured, git cannot read them: {path} and {} more",
                rest.len()
            )),
        }
    }
}

impl PrivateRepo {
    /// Captures `source`'s working tree, staged and unstaged changes and untracked files that
    /// are not ignored, as a synthetic commit in this repository whose parent is `HEAD`, or as
    /// `HEAD` itself when nothing is beyond it; `extra_roots` are imported in the same combined
    /// archive import as `HEAD` and the index.
    ///
    /// The capture writes nothing to `source`: it works on a copy of the index in a directory
    /// of this repository's, with this repository as its only object
    /// database, and imports the objects of `HEAD`, `extra_roots` and the index this repository
    /// lacks first.
    /// Starting from the copy keeps git's stat cache, so unchanged files are not rehashed, and
    /// keeps sparse-checkout entries that are absent from disk.
    ///
    /// No filter driver runs: the capture records files' bytes as they are on disk, except that
    /// a file with a `filter` attribute, and one git cannot read, keeps its staged entry (see
    /// [`LeftOut`]).
    ///
    /// # Errors
    ///
    /// Returns [`Error::GitBusy`] with [`Busy::Unmerged`] when the index has unmerged paths,
    /// [`Error::MissingObject`] when `source` lacks an object its index or `HEAD` names, an
    /// error for a bare repository, and an error when any git step fails.
    #[tracing::instrument(name = "capture_worktree", skip_all, fields(extra = extra_roots.len()))]
    pub(crate) fn capture_worktree(
        &self,
        source: &Repo,
        extra_roots: &[ObjectId],
    ) -> Result<WorktreeCapture, Error> {
        let WorktreeTree {
            tree,
            head,
            left_out,
        } = self.worktree_tree_with(source, Objects::Private, extra_roots, &mut || Ok(()))?;
        // A working tree with nothing beyond `HEAD` is `HEAD`, so a capture of committed work
        // is the commit itself and deduplicates with a revision that recorded it.
        if let Some(head) = &head
            && self.repo().tree_of(head)? == tree
        {
            return Ok(WorktreeCapture {
                commit: head.clone(),
                left_out,
            });
        }
        Ok(WorktreeCapture {
            commit: self.snapshot_commit(
                &tree,
                head.as_ref(),
                "code-review working tree snapshot",
            )?,
            left_out,
        })
    }

    /// Returns the commit of the empty tree that a review of a working tree with nothing to
    /// compare it with uses as its base: a commit without parents, of the fixed identity and
    /// date, so it is the same commit every time.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot write the tree or the commit.
    pub(crate) fn empty_tree_commit(&self) -> Result<ObjectId, Error> {
        let mut hash_object = self.repo().cli.command();
        self.repo().cli.durable(&mut hash_object);
        let tree = Cli::run_command_with_input(
            hash_object,
            &["hash-object", "-w", "-t", "tree", "--stdin"],
            &[],
            &[0],
        )?;
        let tree = ObjectId::parse(String::from_utf8_lossy(&tree.stdout).trim())?;
        self.snapshot_commit(&tree, None, "code-review empty tree")
    }

    /// Writes a commit of `tree` with the fixed identity and date of snapshots, whose parent is
    /// `parent` when there is one.
    fn snapshot_commit(
        &self,
        tree: &ObjectId,
        parent: Option<&ObjectId>,
        message: &str,
    ) -> Result<ObjectId, Error> {
        let mut commit_tree = self.repo().cli.command();
        self.repo().cli.durable(&mut commit_tree);
        commit_tree.envs(SNAPSHOT_ENV);
        let mut args = vec![
            "-c".to_owned(),
            "commit.gpgSign=false".to_owned(),
            "commit-tree".to_owned(),
            tree.as_str().to_owned(),
            "-m".to_owned(),
            message.to_owned(),
        ];
        if let Some(parent) = parent {
            args.extend(["-p".to_owned(), parent.as_str().to_owned()]);
        }
        let commit = Cli::run_command(commit_tree, args)?;
        Ok(ObjectId::parse(
            String::from_utf8_lossy(&commit.stdout).trim(),
        )?)
    }

    /// Returns the tree a [`capture_worktree`](Self::capture_worktree) of `source` would record
    /// now, writing no commit and nothing into this repository: what it imports and writes goes
    /// with the directory it works in.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::capture_worktree`].
    pub(crate) fn capture_tree(&self, source: &Repo) -> Result<ObjectId, Error> {
        Ok(self.worktree_tree(source, Objects::Disposable)?.tree)
    }

    /// Writes the tree a capture of `source` records, from a copy of its index updated with
    /// every change in the working tree but those it leaves out, with every filter driver off,
    /// keeping what it imports and writes where `objects` says.
    fn worktree_tree(&self, source: &Repo, objects: Objects) -> Result<WorktreeTree, Error> {
        self.worktree_tree_with(source, objects, &[], &mut || Ok(()))
    }

    /// See [`Self::worktree_tree`]; `scanned` runs once the changed paths are known and before
    /// they are staged, where a test changes the working tree meanwhile.
    fn worktree_tree_with(
        &self,
        source: &Repo,
        objects: Objects,
        extra_roots: &[ObjectId],
        scanned: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<WorktreeTree, Error> {
        let scratch = Scratch::new_with_roots(self, source, objects, extra_roots)?;
        if scratch.unmerged() {
            return Err(Error::GitBusy(Busy::Unmerged));
        }
        let head = scratch.head().cloned();
        // Every command below reads the working tree or the copied index, and refreshing a
        // cached stat could run a clean filter on any tracked file; none can, since the
        // scratch's commands know no filter driver.
        let Changed {
            paths,
            deleted,
            mut unreadable,
        } = changed_paths(&scratch)?;
        let filtered = filtered_paths(&scratch, head.as_ref(), &paths)?;
        scanned()?;
        // Only the paths the scan found changed and unfiltered are staged, by name: a path that
        // changed since, maybe one under a filter driver, waits for the next capture rather
        // than going in as bytes no one classified.
        let unfiltered = |path: &&Vec<u8>| !filtered.contains(*path);
        // Deletions go first, by name alone: git reads nothing of a path it removes, so one
        // beyond a symbolic link that replaced its directory goes too, which `--remove` refuses.
        let removed: Vec<&[u8]> = deleted
            .iter()
            .filter(unfiltered)
            .map(Vec::as_slice)
            .collect();
        if !removed.is_empty() {
            tracing::info_span!("update_index_remove", count = removed.len()).in_scope(|| {
                Cli::run_command_with_paths(
                    scratch.command(),
                    &["update-index", "--force-remove", "-z", "--stdin"],
                    removed,
                    &[0],
                )
            })?;
        }
        // A path gone since the scan is removed, and one that turned from a file into a
        // directory, or back, replaces what was there.
        let added: Vec<&[u8]> = paths
            .iter()
            .filter(unfiltered)
            .filter(|path| !deleted.contains(*path))
            // An untracked nested repository is listed as a directory, `nested/`, and staged
            // as its commit.
            .map(|path| path.strip_suffix(b"/").unwrap_or(path))
            .collect();
        let refused = add(&scratch, &added)?;
        unreadable.extend(refused.into_iter().map(<[u8]>::to_vec));

        // Every object the index names is here, so writing the tree checks that the tree has
        // all it reaches.
        let tree = tracing::info_span!("write_tree")
            .in_scope(|| Cli::run_command(scratch.command(), ["write-tree"]))?;
        let tree = ObjectId::parse(String::from_utf8_lossy(&tree.stdout).trim())?;
        Ok(WorktreeTree {
            tree,
            head,
            left_out: LeftOut {
                filtered: filtered.iter().map(|path| path_text(path)).collect(),
                unreadable: unreadable.iter().map(|path| path_text(path)).collect(),
            },
        })
    }
}

/// Stages what is on disk at `paths` in the index `scratch` holds, and returns those git refuses,
/// such as a file the user may not read.
///
/// Git adds every path it is given or none, so a batch it refuses is halved until each path it
/// refuses stands alone.
///
/// # Errors
///
/// Returns an error when git fails for another reason than a path, such as an archive it cannot
/// write to, since the capture would then lack every change.
#[tracing::instrument(name = "update_index_add", skip_all, fields(count = paths.len()))]
fn add<'a>(scratch: &Scratch, paths: &[&'a [u8]]) -> Result<Vec<&'a [u8]>, Error> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let args = [
        "update-index",
        "--add",
        "--remove",
        "--replace",
        "-z",
        "--stdin",
    ];
    let given = paths.iter().copied();
    match Cli::run_command_with_paths(scratch.command(), &args, given, &[0]) {
        Ok(_) => Ok(Vec::new()),
        Err(Error::CommandFailed { stderr, .. })
            if stderr.contains("Unable to process path")
                && !stderr.contains("failed to insert into database") =>
        {
            if paths.len() == 1 {
                return Ok(paths.to_vec());
            }
            let (first, second) = paths.split_at(paths.len() / 2);
            let mut refused = add(scratch, first)?;
            refused.extend(add(scratch, second)?);
            Ok(refused)
        }
        Err(err) => Err(err),
    }
}

/// Lists the paths that differ in the working tree from the index `scratch` holds: modified,
/// deleted and untracked paths that are not ignored.
///
/// A submodule counts only when its commit moved, which is all a capture records of it; git
/// never runs in its checkout to see whether it is dirty, since a filter driver configured
/// only there would run.
#[tracing::instrument(skip_all)]
fn changed_paths(scratch: &Scratch) -> Result<Changed, Error> {
    let modified = Cli::run_command(
        scratch.command(),
        [
            "diff-files",
            "-z",
            "--name-status",
            "--ignore-submodules=dirty",
        ],
    )?;
    let untracked = Cli::run_command(
        scratch.command(),
        [
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
            "--full-name",
            ":/",
        ],
    )?;
    // `diff-files -z --name-status` prints a status, then its path, each ending in NUL.
    let fields: Vec<&[u8]> = modified
        .stdout
        .split(|&byte| byte == 0)
        .filter(|field| !field.is_empty())
        .collect();
    let (records, _) = fields.as_chunks::<2>();
    let mut deleted = BTreeSet::new();
    let mut paths: Vec<Vec<u8>> = Vec::new();
    for [status, path] in records {
        if status.starts_with(b"D") {
            deleted.insert(path.to_vec());
        }
        paths.push(path.to_vec());
    }
    paths.extend(
        untracked
            .stdout
            .split(|&byte| byte == 0)
            .filter(|path| !path.is_empty())
            .map(<[u8]>::to_vec),
    );
    paths.sort();
    paths.dedup();
    let mut unreadable = BTreeSet::new();
    // Git also warns there about other things, such as a line of `.gitattributes`.
    let files = skipped(&modified.stderr, b"", b": ");
    unreadable.extend(files.into_iter().filter(|path| scratch.hides(path)));
    let folder = b"warning: could not open directory '";
    unreadable.extend(skipped(&untracked.stderr, folder, b"': "));
    Ok(Changed {
        paths,
        deleted,
        unreadable,
    })
}

/// The paths that git skipped, as it `said` on standard error: on each line `before`, the path,
/// `after` and the reason.
fn skipped(said: &[u8], before: &[u8], after: &[u8]) -> Vec<Vec<u8>> {
    said.split(|&byte| byte == b'\n')
        .filter_map(|line| {
            let line = line.strip_prefix(before)?;
            let end = line
                .windows(after.len())
                .rposition(|found| found == after)?;
            Some(line.get(..end)?.to_vec())
        })
        .collect()
}

/// The paths that differ in the working tree from the index.
struct Changed {
    /// Every one, sorted.
    paths: Vec<Vec<u8>>,
    /// Those git finds gone from the working tree, deleted or beyond a symbolic link.
    deleted: BTreeSet<Vec<u8>>,
    /// The folders git cannot look into, and the tracked files in them: it skips both, says so
    /// only on standard error, and exits with 0.
    unreadable: BTreeSet<Vec<u8>>,
}

/// Returns those of `paths` whose `filter` attribute is set in the working tree's, the
/// index's or `HEAD`'s attributes, sorted.
#[tracing::instrument(skip_all, fields(paths = paths.len()))]
fn filtered_paths(
    scratch: &Scratch,
    head: Option<&ObjectId>,
    paths: &[Vec<u8>],
) -> Result<BTreeSet<Vec<u8>>, Error> {
    let mut filtered = BTreeSet::new();
    if paths.is_empty() {
        return Ok(filtered);
    }
    let mut look_up = |command: Command, args: &[&str]| -> Result<(), Error> {
        let output =
            Cli::run_command_with_paths(command, args, paths.iter().map(Vec::as_slice), &[0])?;
        let fields: Vec<&[u8]> = output.stdout.split(|&byte| byte == 0).collect();
        let (records, _) = fields.as_chunks::<3>();
        for [path, _, value] in records {
            if !matches!(*value, b"unspecified" | b"unset") {
                filtered.insert(path.to_vec());
            }
        }
        Ok(())
    };
    look_up(
        scratch.command(),
        &["check-attr", "-z", "--stdin", "filter"],
    )?;
    look_up(
        scratch.command(),
        &["check-attr", "-z", "--stdin", "--cached", "filter"],
    )?;
    if let Some(head) = head {
        check_at(
            scratch.version(),
            || scratch.command(),
            head,
            &["filter"],
            look_up,
        )??;
    }
    Ok(filtered)
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;

    use super::*;
    use crate::testing;

    /// A file under a filter driver that the scan found clean and that changes before the
    /// capture stages what changed keeps its staged entry: its bytes on disk, which no filter
    /// cleaned, never go in.
    #[test]
    fn a_filtered_file_changed_after_the_scan_is_not_captured() -> eyre::Result<()> {
        let repo = testing::committed(&[
            (".gitattributes", "secret filter=crypt\n"),
            ("secret", "ciphertext\n"),
            ("a.rs", "fn a() {}\n"),
        ])?;
        testing::git(repo.path(), &["config", "filter.crypt.clean", "cat"])?;
        std::fs::write(repo.path().join("a.rs"), "fn a() { edited(); }\n")?;
        let git = Repo::discover(repo.path())?;
        let (_data, private) = testing::private(&git)?;
        let staged = testing::git(repo.path(), &["rev-parse", "HEAD:secret"])?;

        let captured = private.worktree_tree_with(&git, Objects::Private, &[], &mut || {
            std::fs::write(repo.path().join("secret"), "plaintext\n")
                .map_err(|source| Error::io("write", repo.path().join("secret"), source))
        })?;
        let tree = captured.tree.as_str();
        let blob = |spec: &str| testing::git(private.path(), &["rev-parse", spec]);
        assert_eq!(blob(&format!("{tree}:secret"))?, staged);
        let committed = testing::git(repo.path(), &["rev-parse", "HEAD:a.rs"])?;
        assert_ne!(
            blob(&format!("{tree}:a.rs"))?,
            committed,
            "the edit the scan found is captured"
        );
        Ok(())
    }

    /// An archive that cannot take an object fails the capture, rather than have it name every
    /// changed file as one git cannot read.
    #[cfg(unix)]
    #[test]
    fn an_archive_that_cannot_be_written_fails_the_capture() -> eyre::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        let repo = testing::committed(&[("a.rs", "fn a() {}\n")])?;
        let git = Repo::discover(repo.path())?;
        let (_data, private) = testing::private(&git)?;
        private.worktree_tree(&git, Objects::Private)?;
        std::fs::write(repo.path().join("a.rs"), "fn a() { edited(); }\n")?;
        let objects = private.objects();
        let set_mode = |mode| {
            let folders = std::fs::read_dir(&objects)?.map(|entry| Ok(entry?.path()));
            let folders: Vec<_> = folders.collect::<std::io::Result<_>>()?;
            for folder in folders.iter().chain([&objects]) {
                std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode))?;
            }
            std::io::Result::Ok(())
        };
        set_mode(0o555)?;
        if std::fs::write(objects.join("probe"), "").is_ok() {
            eprintln!("skipped: permissions do not apply to this user");
            return Ok(());
        }
        let captured = private.worktree_tree(&git, Objects::Private);
        set_mode(0o755)?;
        assert!(captured.is_err());
        Ok(())
    }
}
