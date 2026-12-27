//! Synthetic snapshot commits capturing the working tree, written into a private repository.
//!
//! A capture reads the reviewed repository's working tree and index and writes nothing there:
//! it stages a copy of the index in a directory of cr's own, with the private repository as the
//! only object database, after importing the objects of `HEAD` and of the index it lacks.

use serde::Serialize;

#[cfg(doc)]
use super::Busy;
use super::operations::{CapturedTree, Identity, Objects};
use super::{PrivateRepo, Repo, path_text};
use crate::error::Error;
use crate::ids::ObjectId;

/// The fixed identity and date of snapshot commits, so that two captures of identical content on
/// the same `HEAD` produce the same commit and deduplicate.
const SNAPSHOT_IDENTITY: Identity = Identity {
    name: "code-review",
    email: "code-review@localhost",
    // 2000-01-01T00:00:00Z.
    unix_seconds: 946_684_800,
};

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
    /// [`Error::MissingObject`] when `source` lacks an object its index or `HEAD` names,
    /// [`Error::PartialClone`] when its remote does not give what it lacks as a partial clone, an
    /// error for a bare repository, and an error when any git step fails.
    #[tracing::instrument(name = "capture_worktree", skip_all, fields(extra = extra_roots.len()))]
    pub(crate) fn capture_worktree(
        &self,
        source: &Repo,
        extra_roots: &[ObjectId],
    ) -> Result<WorktreeCapture, Error> {
        let roots = || {
            // What only the index names was added here, so a partial clone has it.
            let head = source.git.commit_at(&source.place, "HEAD").ok().flatten();
            head.into_iter()
                .chain(extra_roots.iter().cloned())
                .collect()
        };
        let CapturedTree {
            tree,
            head,
            filtered,
            unreadable,
        } = self.with_lacking(source, &roots, || {
            self.repo()
                .git
                .capture(self.place(), &source.place, Objects::Private, extra_roots)
        })?;
        let left_out = LeftOut {
            filtered: filtered.iter().map(|path| path_text(path)).collect(),
            unreadable: unreadable.iter().map(|path| path_text(path)).collect(),
        };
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
        let tree = self.repo().git.write_empty_tree(self.place())?;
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
        self.repo()
            .git
            .write_commit(self.place(), tree, parent, &SNAPSHOT_IDENTITY, message)
    }

    /// Returns the tree a [`capture_worktree`](Self::capture_worktree) of `source` would record
    /// now, writing no commit and nothing into this repository: what it imports and writes goes
    /// with the directory it works in.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::capture_worktree`].
    pub(crate) fn capture_tree(&self, source: &Repo) -> Result<ObjectId, Error> {
        let captured =
            self.repo()
                .git
                .capture(self.place(), &source.place, Objects::Disposable, &[])?;
        Ok(captured.tree)
    }
}
