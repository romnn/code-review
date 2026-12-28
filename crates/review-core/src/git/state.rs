//! What git is doing in a working tree: its `HEAD`, whether an operation is under way there, and
//! when its index last changed, which a capture reads before and after itself so that nothing
//! moved under it unnoticed.

use std::fmt;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::Repo;
use crate::error::Error;
use crate::ids::ObjectId;

/// What `HEAD` is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Head {
    /// The checked-out branch's name, such as `feat/x`, or `None` when `HEAD` is detached.
    pub branch: Option<String>,
    /// The commit `HEAD` is at, or `None` when its branch is unborn.
    pub commit: Option<ObjectId>,
}

/// What decides which pull request a branch has: the branch, where it pulls from and pushes
/// to, and the commits it is at there, which a push moves.
///
/// A pull request is of the remote branch a local one is pushed to, which is not always the one it
/// pulls, such as `main` for a branch made from it, nor of the same name; or the branch pulls the
/// pull request's own ref, as `gh pr checkout` sets up. So two branches are the same only when all
/// of this is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchIdentity {
    /// The local branch, such as `feat/x`.
    pub branch: String,
    /// `branch.<name>.remote`: the remote it pulls from, if set.
    pub remote: Option<String>,
    /// `branch.<name>.merge`: the ref it pulls, such as `refs/heads/topic` or
    /// `refs/pull/7/head`, if set.
    pub merge: Option<String>,
    /// The remote it pushes to, when one is set apart from where it pulls from:
    /// `branch.<name>.pushRemote`, or else `remote.pushDefault`.
    pub push_remote: Option<String>,
    /// The commit its upstream is at, if it has one.
    pub upstream: Option<ObjectId>,
    /// The commits the branches of the same name are at on the remotes that have one, one of which
    /// a push moves, whichever remote it goes to.
    pub on_remotes: Vec<ObjectId>,
}

impl BranchIdentity {
    /// Whether `other` is this branch, pulling from and pushing to the same, so it has the same
    /// pull request: equal but for the commits it is at there, which every push and fetch moves.
    #[must_use]
    pub fn tracks_the_same(&self, other: &Self) -> bool {
        self.branch == other.branch
            && self.remote == other.remote
            && self.merge == other.merge
            && self.push_remote == other.push_remote
    }
}

/// An operation git is in the middle of in a working tree, during which a capture would record
/// a state nobody meant to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Busy {
    /// Another git command holds `index.lock`.
    IndexLocked,
    /// A merge stopped before committing.
    Merge,
    /// A cherry-pick stopped before committing.
    CherryPick,
    /// A revert stopped before committing.
    Revert,
    /// A rebase is under way.
    Rebase,
    /// A bisect is under way.
    Bisect,
    /// The index has unmerged paths, as after a stash that did not apply cleanly.
    Unmerged,
}

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::IndexLocked => "another git command is running",
            Self::Merge => "merge in progress",
            Self::CherryPick => "cherry-pick in progress",
            Self::Revert => "revert in progress",
            Self::Rebase => "rebase in progress",
            Self::Bisect => "bisect in progress",
            Self::Unmerged => "unmerged paths",
        })
    }
}

/// The files and directories in a worktree's git directory whose presence means git is busy.
const BUSY_MARKERS: [(&str, Busy); 7] = [
    ("index.lock", Busy::IndexLocked),
    ("rebase-merge", Busy::Rebase),
    ("rebase-apply", Busy::Rebase),
    ("MERGE_HEAD", Busy::Merge),
    ("CHERRY_PICK_HEAD", Busy::CherryPick),
    ("REVERT_HEAD", Busy::Revert),
    ("BISECT_LOG", Busy::Bisect),
];

/// The modification time and size of a file git writes, which every command that writes it changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileStamp {
    modified: SystemTime,
    len: u64,
}

impl Repo {
    /// Reads what `HEAD` is: the branch it names, if any, and its commit, if it has one.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run or prints output the engine cannot parse.
    pub fn head(&self) -> Result<Head, Error> {
        let branch = match self.git.symbolic_ref(&self.place, "HEAD") {
            Ok(name) => name.map(|name| {
                name.strip_prefix("refs/heads/")
                    .map_or_else(|| name.clone(), str::to_owned)
            }),
            // A checkout that is gone has no commit either.
            Err(Error::CommandFailed { .. }) => None,
            Err(err) => return Err(err),
        };
        Ok(Head {
            branch,
            commit: self.ref_target("HEAD")?,
        })
    }

    /// Reads what decides which pull request `branch` has; see [`BranchIdentity`].
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run or prints output the engine cannot parse.
    pub fn branch_identity(&self, branch: &str) -> Result<BranchIdentity, Error> {
        let settings = self.git.config_matching(
            &self.place,
            r"^(branch\..*\.(remote|merge|pushremote)|remote\.pushdefault)$",
        )?;
        // The last value of a key wins, as in git.
        let value = |key: &str| {
            let mut named = settings.iter().filter(|(name, _)| name == key);
            named.next_back().map(|(_, value)| value.clone())
        };
        let mut on_remotes = Vec::new();
        for remote in self.remotes()? {
            on_remotes.extend(self.ref_target(&format!("refs/remotes/{}/{branch}", remote.name))?);
        }
        Ok(BranchIdentity {
            branch: branch.to_owned(),
            remote: value(&format!("branch.{branch}.remote")),
            merge: value(&format!("branch.{branch}.merge")),
            push_remote: value(&format!("branch.{branch}.pushremote"))
                .or_else(|| value("remote.pushdefault")),
            upstream: self.git.upstream(&self.place, branch)?,
            on_remotes,
        })
    }

    /// Returns the operation git is in the middle of in this worktree, or `None` when it is
    /// idle: a lock on the index, a merge, cherry-pick or revert that stopped, or a rebase or
    /// bisect under way.
    ///
    /// Unmerged paths in the index are found by the capture that reads a copy of it, which
    /// fails with [`Error::GitBusy`] and [`Busy::Unmerged`]; reading the index here would
    /// date a split index's shared file anew.
    ///
    /// # Errors
    ///
    /// Returns an error when the git directory cannot be read.
    pub fn busy(&self) -> Result<Option<Busy>, Error> {
        for (marker, busy) in BUSY_MARKERS {
            let path = self.git_dir().join(marker);
            match std::fs::symlink_metadata(&path) {
                Ok(_) => return Ok(Some(busy)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => return Err(Error::io("read", path, source)),
            }
        }
        Ok(None)
    }

    /// Returns the real index's stamp, or `None` when there is no index.
    pub(crate) fn index_stamp(&self) -> Result<Option<FileStamp>, Error> {
        self.stamp("index")
    }

    /// Returns the stamp of what `HEAD` is, which every switch writes anew, so one there and back
    /// shows too.
    pub(crate) fn head_stamp(&self) -> Result<Option<FileStamp>, Error> {
        self.stamp("HEAD")
    }

    /// Returns the stamp of the file `name` in the git directory, or `None` when there is none.
    fn stamp(&self, name: &str) -> Result<Option<FileStamp>, Error> {
        let path = self.git_dir().join(name);
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(Error::io("read", path, source)),
        };
        let modified = metadata
            .modified()
            .map_err(|source| Error::io("read", &path, source))?;
        Ok(Some(FileStamp {
            modified,
            len: metadata.len(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A branch named `branch` that pulls `merge` from `origin`.
    fn tracking(branch: &str, merge: Option<&str>) -> BranchIdentity {
        BranchIdentity {
            branch: branch.to_owned(),
            remote: merge.map(|_| "origin".to_owned()),
            merge: merge.map(str::to_owned),
            push_remote: None,
            upstream: None,
            on_remotes: Vec::new(),
        }
    }

    /// Two branches that pull the same ref, such as `main`, are each pushed under their own name.
    #[test]
    fn a_branch_tracks_the_same_only_under_its_own_name() {
        let topic = tracking("topic", Some("refs/heads/main"));
        assert!(topic.tracks_the_same(&tracking("topic", Some("refs/heads/main"))));
        assert!(!topic.tracks_the_same(&tracking("other", Some("refs/heads/main"))));
        assert!(!topic.tracks_the_same(&tracking("topic", Some("refs/heads/topic"))));
        assert!(!tracking("a", None).tracks_the_same(&tracking("b", None)));
        assert!(tracking("a", None).tracks_the_same(&tracking("a", None)));
    }
}
