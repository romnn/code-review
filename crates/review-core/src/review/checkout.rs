//! The review of a checkout: whatever its working tree holds, on whatever branch, against the
//! base its subject resolves to on every capture.
//!
//! A checkout's review is one per working tree and clone. What a capture compares with is
//! observed with it, never stored as the review's target: the branch checked out, its `HEAD`,
//! its pull request when the caller found one, and the base that follows from them. A capture
//! reads all of it, and git's state, before and after itself, and is discarded when anything
//! moved in between.

use std::path::Path;

use serde::Serialize;

use super::github::{self, BranchPullRequest, CheckoutPullRequest, PullRequestState};
use super::{Review, ReviewTarget, RevisionInput, clone};
use crate::error::Error;
use crate::git::{Busy, Head, IndexStamp, Repo};
use crate::ids::ObjectId;

/// What a capture of a working tree was taken of, and compared with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Subject {
    /// The branch checked out, or `None` when `HEAD` is detached.
    pub branch: Option<String>,
    /// The commit `HEAD` is at, or `None` when its branch is unborn.
    pub head: Option<ObjectId>,
    /// What the base was resolved from.
    pub base: BaseRef,
    /// The branch's pull request, when the caller found one for this branch, whatever its
    /// state; only an open one decides the base.
    pub pull_request: Option<BranchPullRequest>,
    /// The base the open pull request names, such as `origin/develop`, when it is not
    /// available locally, so the base is the default branch instead.
    pub missing_base: Option<String>,
    /// How the checkout's history stands between the open pull request's base branch and the
    /// default branch of the same remote, when those are two branches and the choice between
    /// them says something; `None` when the pull request's base holds all the default branch's
    /// history the checkout has.
    pub ancestry: Option<Ancestry>,
}

/// Why a checkout whose open pull request targets another branch than the default branch is
/// compared with the base it is: see [`Subject::ancestry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Ancestry {
    /// The base is the default branch: the checkout's merge base with it strictly descends
    /// from its merge base with the pull request's base branch, so the checkout holds newer
    /// history of the default branch than that branch has, as after a rebase onto it once the
    /// branch's own base merged.
    Newer {
        /// The pull request's base branch, such as `origin/feat/a`.
        target: String,
    },
    /// The base stays the pull request's base branch, though neither merge base descends from
    /// the other, or one is not unique.
    Diverged {
        /// The default branch, such as `origin/main`.
        default: String,
    },
}

impl Subject {
    /// Describes what was captured against what, as a one-line header: `feat/x → origin/main`,
    /// `#12 feat/x → origin/main` while its pull request is open, `detached 1a2b3c4d →
    /// origin/main`, or `main → empty tree` before the first commit; `#12 feat/b → origin/main
    /// · PR targets feat/a` when the checkout holds newer history of the default branch than
    /// the pull request's base branch has.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut head = match (&self.branch, &self.head) {
            (Some(branch), Some(_)) => branch.clone(),
            (Some(branch), None) => format!("{branch} (no commits yet)"),
            (None, Some(commit)) => format!("detached {}", commit.short()),
            (None, None) => "detached".to_owned(),
        };
        if let Some(pull_request) = &self.pull_request {
            head = match pull_request.state {
                PullRequestState::Open => format!("#{} {head}", pull_request.number),
                PullRequestState::Merged => format!("{head} (#{} merged)", pull_request.number),
                PullRequestState::Closed => format!("{head} (#{} closed)", pull_request.number),
            };
        }
        let base = match &self.base {
            BaseRef::Empty {
                unrelated: Some(name),
            } => format!("empty tree (no history shared with {name})"),
            BaseRef::Empty { unrelated: None } => "empty tree".to_owned(),
            BaseRef::Shallow { name } => {
                format!("empty tree (history is shallow; fetch more to compare with {name})")
            }
            base => base.name().unwrap_or_default().to_owned(),
        };
        let target = self.pull_request.as_ref().map(|found| &found.base_branch);
        match (&self.missing_base, &self.ancestry, target) {
            (Some(missing), ..) => {
                format!("{head} → {base} (pull request base {missing} not available locally)")
            }
            (None, Some(Ancestry::Newer { .. }), Some(target)) => {
                format!("{head} → {base} · PR targets {target}")
            }
            _ => format!("{head} → {base}"),
        }
    }
}

impl Subject {
    /// Says why a capture of this subject has nothing to review, given the revision's base and
    /// head snapshots: `main is level with origin/main. Nothing to review; changes appear here
    /// as you make them.`, or that it is behind its base, has no commits yet, or is the local
    /// default branch that a commit lands on.
    #[must_use]
    pub fn nothing_to_review(&self, snapshot_base: &ObjectId, snapshot_head: &ObjectId) -> String {
        const LATER: &str = "changes appear here as you make them";
        let name = self.branch.as_deref().unwrap_or("HEAD");
        match &self.base {
            BaseRef::LocalDefault { name: default, .. }
                if self.branch.as_ref() == Some(default) =>
            {
                format!(
                    "Nothing to review: {name} is the default branch and there is no remote, so \
                     committing to it lands the work; {LATER}."
                )
            }
            _ if self.head.is_none() => {
                format!("Nothing to review: {name} has no commits yet; {LATER}.")
            }
            base => match (base.name(), base.commit()) {
                (Some(base_name), Some(commit)) if self.head.as_ref() == Some(commit) => {
                    format!("{name} is level with {base_name}. Nothing to review; {LATER}.")
                }
                // The merge base is the capture itself: everything the branch has, the base
                // has.
                (Some(base_name), Some(_)) if snapshot_base == snapshot_head => {
                    format!("{name} is behind {base_name}. Nothing to review; {LATER}.")
                }
                _ => format!("Nothing to review; {LATER}."),
            },
        }
    }
}

/// Says that `count` changed files under a filter driver, such as LFS, were kept at their
/// staged version rather than captured, or `None` when there are none.
#[must_use]
pub fn filtered_note(count: usize) -> Option<String> {
    match count {
        0 => None,
        1 => Some("1 filtered file (such as LFS) not captured until staged".to_owned()),
        count => Some(format!(
            "{count} filtered files (such as LFS) not captured until staged"
        )),
    }
}

/// Whether the ref `base` names `HEAD` or `branch`, the branch `HEAD` is on.
fn names_head(base: &str, branch: Option<&str>) -> bool {
    base == "HEAD"
        || branch.is_some_and(|branch| {
            base == branch || base.strip_prefix("refs/heads/") == Some(branch)
        })
}

/// What a capture's base was resolved from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BaseRef {
    /// The open pull request's base branch on the remote of its base repository.
    PullRequest {
        /// The remote-tracking branch, such as `origin/develop`.
        name: String,
        /// The commit it is at.
        commit: ObjectId,
    },
    /// The remote's default branch.
    RemoteDefault {
        /// The remote-tracking branch, such as `origin/main`.
        name: String,
        /// The commit it is at.
        commit: ObjectId,
    },
    /// The local default branch, when no remote has one; committing to it lands the work.
    LocalDefault {
        /// The branch, such as `main`.
        name: String,
        /// The commit it is at.
        commit: ObjectId,
    },
    /// The ref a review of the working tree against a fixed ref names.
    Given {
        /// The ref as given.
        name: String,
        /// The commit it resolves to.
        commit: ObjectId,
    },
    /// The empty tree: `HEAD` is unborn, there is no default branch, or `HEAD` shares no
    /// history with the branch named.
    Empty {
        /// The branch `HEAD` shares no history with, if that is why.
        unrelated: Option<String>,
    },
    /// The empty tree, because the clone is shallow and its history does not reach a commit
    /// `HEAD` shares with the branch named; fetching more history finds one.
    ///
    /// A capture never fetches, so the comparison waits for the reviewer to.
    Shallow {
        /// The branch, such as `origin/main`.
        name: String,
    },
}

impl BaseRef {
    /// The name of the branch or ref, or `None` for the empty tree.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::PullRequest { name, .. }
            | Self::RemoteDefault { name, .. }
            | Self::LocalDefault { name, .. }
            | Self::Given { name, .. } => Some(name),
            Self::Empty { .. } | Self::Shallow { .. } => None,
        }
    }

    /// The commit the base was resolved to, or `None` for the empty tree.
    #[must_use]
    pub fn commit(&self) -> Option<&ObjectId> {
        match self {
            Self::PullRequest { commit, .. }
            | Self::RemoteDefault { commit, .. }
            | Self::LocalDefault { commit, .. }
            | Self::Given { commit, .. } => Some(commit),
            Self::Empty { .. } | Self::Shallow { .. } => None,
        }
    }
}

/// What a capture of the working tree came to.
pub(super) enum Observed {
    /// The capture, with nothing moved under it.
    Captured(Box<Captured>),
    /// Git is in the middle of an operation in the working tree.
    Busy(Busy),
    /// `HEAD`, the base or the index changed while the capture was taken, or two looks
    /// differed.
    Moved,
    /// The checkout is another clone now (see [`Review::verify_clone`]).
    Replaced,
}

/// How many times a capture looks at the working tree.
#[derive(Debug, Clone, Copy)]
pub(super) enum Looks {
    /// Once, for a caller that watches the working tree.
    Once,
    /// Twice, keeping the capture only when both looks saw the same.
    Twice,
}

/// A capture of the working tree and what it was taken of.
pub(super) struct Captured {
    /// The revision to show or record, whose snapshots [`Review::capture`] pinned.
    pub input: RevisionInput,
    /// What the capture was taken of and compared with.
    pub subject: Subject,
    /// See [`crate::WorktreeCapture::filtered`].
    pub filtered: Vec<String>,
}

/// What a capture reads before and after itself.
#[derive(PartialEq, Eq)]
struct Observation {
    /// What the capture is taken of, compared with the open pull request's base branch when it
    /// has one available locally.
    subject: Subject,
    /// The default branch of that pull request's remote, when it is another branch: the other
    /// base the capture may be compared with, read with the subject so that both tips are
    /// pinned.
    default: Option<Candidate>,
    index: Option<IndexStamp>,
}

/// A branch a capture may be compared with, and the commit it is at.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Candidate {
    /// The remote-tracking branch, such as `origin/main`.
    name: String,
    commit: ObjectId,
}

impl Review {
    /// Opens the review of the checkout `repo` is, creating its storage on first use: whatever
    /// its working tree holds, on whatever branch, keyed by its working tree and its clone (see
    /// [`ReviewTarget::Checkout`]).
    ///
    /// The clone's identity is kept in `data_dir`, bound to the path of its common git
    /// directory for good; every worktree of the clone shares it, and a clone made anew at the
    /// same path continues its review, without its trust (see [`Self::trusted`]).
    /// The first open after an earlier version kept the identity in the clone itself keeps it,
    /// when a review of the clone is stored.
    ///
    /// Opening records nothing, and a checkout with nothing to review opens all the same.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidTarget`] for a bare repository, which has no working tree, and
    /// an error when the clone's identity cannot be read or bound, or the review cannot be
    /// opened, as [`Self::open`] says.
    #[tracing::instrument(skip_all)]
    pub fn open_checkout(data_dir: &Path, repo: Repo) -> Result<Self, Error> {
        if repo.work_tree().is_none() {
            return Err(Error::InvalidTarget(
                "a bare repository has no checkout to review".to_owned(),
            ));
        }
        let data_dir =
            std::path::absolute(data_dir).map_err(|err| Error::io("resolve", data_dir, err))?;
        let clone = clone::ensure_clone_id(&data_dir, &repo)?;
        Self::open(&data_dir, repo, ReviewTarget::Checkout { clone })
    }

    /// Returns whether the repository is still the clone the review was opened on, which only a
    /// review of a checkout can stop being: when its worktree path is now a worktree of a
    /// clone at another path, or a clone made anew took the place of the one it was opened on.
    /// Opened again, the review of the clone made anew is this review.
    ///
    /// # Errors
    ///
    /// Returns an error when the clone's common git directory or its binding cannot be read.
    pub fn verify_clone(&self) -> Result<bool, Error> {
        match &self.meta.target {
            ReviewTarget::Checkout { clone } => {
                let current = clone::current(self.dir.data_dir(), &self.repo)?;
                Ok(current.id.as_ref() == Some(clone)
                    && self.directory.as_ref() == Some(&current.directory))
            }
            _ => Ok(true),
        }
    }

    /// Reads what a capture of the working tree would be taken of now, and the default branch
    /// it may be compared with instead of the open pull request's base branch.
    ///
    /// `pull_requests` are what the caller last found for the branches it looked up (see
    /// [`github::for_checkout`]); the branch's pull request is the one found for the branch
    /// checked out now, only while it pulls from and pushes to where it did then (see
    /// [`crate::BranchIdentity::tracks_the_same`]), and the others do not count.
    /// For a review of a checkout, the base is, in order:
    ///
    /// 1. while the branch's pull request is open, its base branch on the remote whose URL is
    ///    its base repository, unless [`Self::choose_base`] finds the checkout holds newer
    ///    history of that remote's default branch; when the pull request's base branch is not
    ///    available locally, [`Subject::missing_base`] says so and the next rule applies;
    /// 2. the remote's default branch, as [`Repo::default_branch_ref`] finds it;
    /// 3. the local default branch;
    /// 4. the empty tree, when `HEAD` is unborn, when there is no default branch, or when the
    ///    clone has no remote and the default branch is the one checked out, so that nothing
    ///    on it has been pushed.
    ///
    /// A review of the working tree against a fixed ref compares with that ref.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidTarget`] for a review that is not of a working tree, and an
    /// error when git fails or a fixed ref does not resolve.
    pub(super) fn subject(
        &self,
        pull_requests: &[CheckoutPullRequest],
    ) -> Result<(Subject, Option<Candidate>), Error> {
        let Head { branch, commit } = self.repo.head()?;
        let identity = match &branch {
            Some(branch) if !pull_requests.is_empty() => Some(self.repo.branch_identity(branch)?),
            _ => None,
        };
        let pull_request = pull_requests
            .iter()
            .find(|found| {
                identity
                    .as_ref()
                    .is_some_and(|identity| identity.tracks_the_same(&found.branch))
            })
            .and_then(|found| found.pull_request.as_ref());
        let mut missing_base = None;
        let mut default = None;
        let base = match &self.meta.target {
            // `HEAD` or the branch it is on, before its first commit, is the empty tree.
            ReviewTarget::Worktree { base }
                if commit.is_none() && names_head(base, branch.as_deref()) =>
            {
                BaseRef::Empty { unrelated: None }
            }
            ReviewTarget::Worktree { base } => BaseRef::Given {
                name: base.clone(),
                commit: self.repo.resolve_commit(base)?,
            },
            ReviewTarget::Checkout { .. } if commit.is_none() => BaseRef::Empty { unrelated: None },
            ReviewTarget::Checkout { .. } => {
                let open = pull_request
                    .filter(|pull_request| pull_request.state == PullRequestState::Open);
                let from_pull_request = match open {
                    Some(open) => match self.pull_request_base(open)? {
                        Ok((base, other)) => {
                            default = other;
                            Some(base)
                        }
                        Err(missing) => {
                            missing_base = Some(missing);
                            None
                        }
                    },
                    None => None,
                };
                match from_pull_request {
                    Some(base) => base,
                    None => self.default_base(branch.as_deref())?,
                }
            }
            ReviewTarget::PullRequest { .. } | ReviewTarget::Range { .. } => {
                return Err(Error::InvalidTarget(
                    "only a review of a working tree has a subject".to_owned(),
                ));
            }
        };
        let subject = Subject {
            branch,
            head: commit,
            base,
            pull_request: pull_request.cloned(),
            missing_base,
            ancestry: None,
        };
        Ok((subject, default))
    }

    /// The open `pull_request`'s base branch on the remote of its base repository, with that
    /// remote's default branch when it is another branch; or the name the base branch would
    /// have when it is not available locally.
    fn pull_request_base(
        &self,
        pull_request: &BranchPullRequest,
    ) -> Result<Result<(BaseRef, Option<Candidate>), String>, Error> {
        let repository = &pull_request.base_repository;
        let branch = &pull_request.base_branch;
        let Some(remote) = github::matching_remote(
            &self.repo,
            &repository.host,
            &repository.owner,
            &repository.name,
        )?
        else {
            return Ok(Err(format!(
                "{}/{}:{branch}",
                repository.owner, repository.name
            )));
        };
        let name = format!("{remote}/{branch}");
        let Some(commit) = self
            .repo
            .ref_target(&format!("refs/remotes/{name}^{{commit}}"))?
        else {
            return Ok(Err(name));
        };
        // Only the default branch the remote named may override what the pull request names,
        // never one guessed by its name.
        let default = match self.repo.remote_head(&remote)? {
            Some(full) if full != format!("refs/remotes/{name}") => Some(Candidate {
                commit: self.repo.resolve_commit(&full)?,
                name: full
                    .strip_prefix("refs/remotes/")
                    .unwrap_or(&full)
                    .to_owned(),
            }),
            _ => None,
        };
        Ok(Ok((BaseRef::PullRequest { name, commit }, default)))
    }

    /// Compares the capture of `subject`, whose base is its open pull request's base branch,
    /// with the default branch `default` instead when the checkout holds newer history of it:
    /// when `HEAD`'s merge base with each is unique and the default branch's strictly
    /// descends from the other's, the default branch has history the checkout is built on
    /// that the pull request's base lacks. On equal histories, or with the pull request's base
    /// the newer, the base stays; when ancestry cannot tell, it stays too, and
    /// [`Subject::ancestry`] says so.
    ///
    /// Both tips are the ones the capture read before and after itself. Returns the merge base
    /// of the base it kept or chose, when it found it unique, which the capture compares with.
    fn choose_base(
        &self,
        subject: &mut Subject,
        default: Candidate,
    ) -> Result<Option<Vec<ObjectId>>, Error> {
        let (Some(head), Some(target)) = (&subject.head, subject.base.commit()) else {
            return Ok(None);
        };
        let unique = |tip: &ObjectId| match self.repo.merge_bases(tip, head) {
            Ok(bases) if bases.len() == 1 => Ok(bases.into_iter().next()),
            Ok(_) | Err(Error::NoMergeBase { .. }) => Ok(None),
            Err(err) => Err(err),
        };
        let (ours, theirs) = (unique(target)?, unique(&default.commit)?);
        let (Some(ours), Some(theirs)) = (ours.clone(), theirs) else {
            subject.ancestry = Some(Ancestry::Diverged {
                default: default.name,
            });
            return Ok(ours.map(|ours| vec![ours]));
        };
        if ours == theirs || self.repo.is_ancestor(&theirs, ours.as_str())? {
            return Ok(Some(vec![ours]));
        }
        if !self.repo.is_ancestor(&ours, theirs.as_str())? {
            subject.ancestry = Some(Ancestry::Diverged {
                default: default.name,
            });
            return Ok(Some(vec![ours]));
        }
        let target = subject.base.name().unwrap_or_default().to_owned();
        subject.base = BaseRef::RemoteDefault {
            name: default.name,
            commit: default.commit,
        };
        subject.ancestry = Some(Ancestry::Newer { target });
        Ok(Some(vec![theirs]))
    }

    /// The default branch, the remote's before the local one, or the empty tree without one.
    ///
    /// A clone without any remote has pushed nothing, so on its default branch, `branch`, all
    /// of it is unpushed and the base is the empty tree too.
    fn default_base(&self, branch: Option<&str>) -> Result<BaseRef, Error> {
        let Some(full) = self.repo.default_branch_ref()? else {
            return Ok(BaseRef::Empty { unrelated: None });
        };
        let commit = self.repo.resolve_commit(&full)?;
        if let Some(name) = full.strip_prefix("refs/remotes/") {
            return Ok(BaseRef::RemoteDefault {
                name: name.to_owned(),
                commit,
            });
        }
        let name = full.strip_prefix("refs/heads/").unwrap_or(&full);
        if branch == Some(name) && self.repo.remotes()?.is_empty() {
            return Ok(BaseRef::Empty { unrelated: None });
        }
        Ok(BaseRef::LocalDefault {
            name: name.to_owned(),
            commit,
        })
    }

    /// Captures the working tree of the review's own clone, looking `looks` times, into the
    /// archive; `pull_requests` are as [`Self::subject`] takes them.
    ///
    /// The capture derives no history: the revision and what it was taken of stand on their
    /// own.
    /// Its objects stay in the archive for as long as anything holds the review, which only an
    /// open that has it to itself compacts.
    /// Nothing is captured while git is busy in the working tree, when something the capture
    /// depends on moved while it was taken, when the checkout is not the review's clone
    /// before or after, and while the data directory retains more than its limit
    /// ([`Error::StorageFull`]); `captured` runs between the looks and that last check, where a
    /// test makes something happen meanwhile.
    pub(super) fn capture(
        &self,
        pull_requests: &[CheckoutPullRequest],
        looks: Looks,
        captured: &mut dyn FnMut() -> Result<(), Error>,
    ) -> Result<Observed, Error> {
        if !self.verify_clone()? {
            return Ok(Observed::Replaced);
        }
        // A capture writes into the archive, which the data directory's limit may refuse.
        self.admit()?;
        let observed = match looks {
            Looks::Once => self.look(pull_requests)?,
            Looks::Twice => self.look_twice(pull_requests)?,
        };
        captured()?;
        let Observed::Captured(capture) = observed else {
            return Ok(observed);
        };
        if !self.verify_clone()? {
            return Ok(Observed::Replaced);
        }
        Ok(Observed::Captured(capture))
    }

    /// Looks at the working tree once and returns the revision it makes against its subject's
    /// base, unless git is busy in it or something the capture depends on moved while it was
    /// taken.
    ///
    /// Both snapshots are in the archive with everything they reach once it returns.
    #[tracing::instrument(skip_all)]
    fn look(&self, pull_requests: &[CheckoutPullRequest]) -> Result<Observed, Error> {
        let before = match tracing::info_span!("observe", when = "before")
            .in_scope(|| self.observe(pull_requests))?
        {
            Ok(before) => before,
            Err(busy) => return Ok(Observed::Busy(busy)),
        };
        // When the base commit is already known locally, resolve its merge bases up front so the
        // best merge base shares a single combined archive import with `HEAD` and the index.
        let pre_merge_bases = match (
            &before.default,
            &before.subject.head,
            before.subject.base.commit(),
        ) {
            (None, Some(head), Some(target)) => self.repo.merge_bases(target, head).ok(),
            _ => None,
        };
        let extra_roots: Vec<ObjectId> = pre_merge_bases
            .as_ref()
            .and_then(|bases| bases.first())
            .cloned()
            .into_iter()
            .collect();
        let capture = match self.archive.capture_worktree(&self.repo, &extra_roots) {
            Ok(capture) => capture,
            Err(Error::GitBusy(busy)) => return Ok(Observed::Busy(busy)),
            Err(err) => return Err(err),
        };
        let after = match tracing::info_span!("observe", when = "after")
            .in_scope(|| self.observe(pull_requests))?
        {
            Ok(after) => after,
            Err(busy) => return Ok(Observed::Busy(busy)),
        };
        if after != before {
            return Ok(Observed::Moved);
        }
        let Observation {
            mut subject,
            default,
            ..
        } = after;
        let chosen = match default {
            Some(default) => self.choose_base(&mut subject, default)?,
            None => None,
        };
        let head = capture.commit;
        let checkout = matches!(self.meta.target, ReviewTarget::Checkout { .. });
        // The checkout's review never fetches while it captures: a fetch has no deadline, and
        // the capture is what the window waits on. A review of the working tree against a
        // fixed ref deepens a shallow clone, as a review of a range does.
        let deepen_from = if checkout {
            None
        } else {
            self.repo.default_remote()?
        };
        let compared = match subject.base.commit() {
            Some(target) => {
                let merge_bases = match (chosen, pre_merge_bases) {
                    (Some(merge_bases), _) => self.import_best(merge_bases),
                    // `after == before`, so `pre_merge_bases` was computed for these exact commits
                    // and its best merge base was already imported alongside `HEAD` and the index.
                    (None, Some(merge_bases)) => Ok(merge_bases),
                    (None, None) => {
                        self.capture_merge_bases(target, &subject, &head, deepen_from.as_deref())
                    }
                };
                match merge_bases {
                    Ok(merge_bases) => Some((target.clone(), merge_bases)),
                    Err(Error::NoMergeBase { .. }) if checkout => {
                        let name = subject.base.name().map(str::to_owned);
                        subject.base = match name {
                            // The shared history may be beyond what a shallow clone holds.
                            Some(name) if self.repo.is_shallow()? => BaseRef::Shallow { name },
                            // Work that shares no history with the default branch, such as an
                            // orphan branch, is all new.
                            unrelated => BaseRef::Empty { unrelated },
                        };
                        None
                    }
                    Err(err) => return Err(err),
                }
            }
            None => None,
        };
        let input = match compared {
            Some((target, merge_bases)) => RevisionInput {
                base: merge_bases
                    .first()
                    .cloned()
                    .ok_or_else(|| Error::NoMergeBase {
                        target: target.clone(),
                        head: head.clone(),
                    })?,
                head,
                target: Some(target),
                merge_bases,
            },
            None => RevisionInput {
                base: self.archive.empty_tree_commit()?,
                head,
                target: None,
                merge_bases: Vec::new(),
            },
        };
        Ok(Observed::Captured(Box::new(Captured {
            input,
            subject,
            filtered: capture.filtered,
        })))
    }

    /// Every merge base of `target` and `head`, the capture of `subject`, as
    /// [`Self::merge_bases`] finds them.
    ///
    /// A capture's history is its `HEAD`'s, which is its parent, so they are found among the
    /// reviewed repository's commits; a capture on an unborn `HEAD` has none.
    #[tracing::instrument(skip_all)]
    fn capture_merge_bases(
        &self,
        target: &ObjectId,
        subject: &Subject,
        head: &ObjectId,
        deepen_from: Option<&str>,
    ) -> Result<Vec<ObjectId>, Error> {
        match &subject.head {
            Some(ancestry) => self.merge_bases(target, ancestry, deepen_from, &|_| Ok(())),
            None => Err(Error::NoMergeBase {
                target: target.clone(),
                head: head.clone(),
            }),
        }
    }

    /// Imports the best of `merge_bases`, which [`Self::choose_base`] found, into the archive,
    /// as [`Self::merge_bases`] does with those it finds.
    fn import_best(&self, merge_bases: Vec<ObjectId>) -> Result<Vec<ObjectId>, Error> {
        if let Some(best) = merge_bases.first() {
            self.archive
                .import(&self.repo, std::slice::from_ref(best))?;
        }
        Ok(merge_bases)
    }

    /// Looks at the working tree twice and returns the second look when both observed the
    /// same: the subject (branch, `HEAD`, pull request and the commit the base resolved to),
    /// the snapshot pair and the filtered paths; when they differ, the capture was
    /// [`Observed::Moved`].
    ///
    /// Each look already discards itself when something moved while it ran; the second one
    /// also catches a change that settled between the reads, such as an editor that saved one
    /// file of several, which a single look cannot tell from a finished state.
    /// It stands in for a watch on the working tree, which tells a caller that follows it
    /// about such a change.
    fn look_twice(&self, pull_requests: &[CheckoutPullRequest]) -> Result<Observed, Error> {
        let first = match self.look(pull_requests)? {
            Observed::Captured(first) => first,
            missed => return Ok(missed),
        };
        let second = match self.look(pull_requests)? {
            Observed::Captured(second) => second,
            missed => return Ok(missed),
        };
        let same = first.input == second.input
            && first.subject == second.subject
            && first.filtered == second.filtered;
        Ok(if same {
            Observed::Captured(second)
        } else {
            Observed::Moved
        })
    }

    /// Reads git's state in the working tree, or what it is busy with.
    fn observe(
        &self,
        pull_requests: &[CheckoutPullRequest],
    ) -> Result<Result<Observation, Busy>, Error> {
        if let Some(busy) = self.repo.busy()? {
            return Ok(Err(busy));
        }
        let index = self.repo.index_stamp()?;
        let (subject, default) = self.subject(pull_requests)?;
        Ok(Ok(Observation {
            subject,
            default,
            index,
        }))
    }
}
