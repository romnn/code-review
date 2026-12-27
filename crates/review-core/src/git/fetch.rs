//! Fetches, which land in a transient private repository rather than the reviewed one.
//!
//! A pull request's commits, and the history a shallow clone lacks to find a merge base, are
//! fetched into a repository of cr's own whose commands run as the reviewed clone's do (see
//! [`CloneContext`]), so it reaches remotes as the reviewed repository does.
//! Only the endpoints a review records are imported from it into the review's archive; the
//! rest of what it fetched goes with it.

use std::path::Path;

#[cfg(doc)]
use super::operations::CloneContext;
use super::{PrivateRepo, RefEntry, Repo};
use crate::error::Error;
use crate::ids::ObjectId;

impl Repo {
    /// Reads the remote's advertised IDs for the given full refs in one exchange.
    pub(crate) fn advertised_refs(
        &self,
        remote: &str,
        refs: &[&str],
    ) -> Result<Vec<RefEntry>, Error> {
        self.git.advertised_refs(&self.place, remote, refs)
    }
}

/// A transient private repository that fetches land in, removed when dropped.
pub(crate) struct FetchRepo {
    private: PrivateRepo,
}

impl FetchRepo {
    /// Makes an empty transient repository under `root` for the reviewed repository `source`.
    pub(crate) fn new(root: &Path, source: &Repo) -> Result<Self, Error> {
        let path = root.join(crate::random::hex(12));
        Ok(Self {
            private: PrivateRepo::open(&path, source)?,
        })
    }

    /// Returns the repository for reading.
    pub(crate) fn repo(&self) -> &Repo {
        self.private.repo()
    }

    /// Fetches exactly `refspecs` from `remote`, a remote of the reviewed repository or a URL:
    /// no tags, no `FETCH_HEAD`, no submodules, every object whatever a partial clone filters,
    /// and an empty `--refmap`, so only the refspecs' own destinations move.
    ///
    /// With `borrow`, what that repository has is known here, so the remote is asked only for
    /// the rest; with `deepen`, a shallow history gets at least that many more commits.
    /// It reaches the remote over the transports the user allows, and as
    /// [`Repo::forbid_prompts`] has it.
    pub(crate) fn fetch(
        &self,
        remote: &str,
        refspecs: &[String],
        borrow: Option<&Repo>,
        deepen: Option<u32>,
    ) -> Result<(), Error> {
        let borrow = borrow.map(|repo| &*repo.place);
        self.repo()
            .git
            .fetch(self.private.place(), remote, refspecs, borrow, deepen)
    }

    /// Copies the history of `tips` the shallow `source` holds, with where it stops, so that
    /// the history can be deepened here.
    pub(crate) fn seed(&self, source: &Repo, tips: &[ObjectId]) -> Result<(), Error> {
        self.repo()
            .git
            .seed(self.private.place(), &source.place, tips)
    }

    /// Returns every merge base of `target` and `head`, best first, deepening the history from
    /// `remote` while the repository is shallow and has none.
    ///
    /// Deepening never asks the remote for the head: a working-tree snapshot or an unpublished
    /// local commit exists only locally.
    /// It deepens the shallow boundary instead, whose commits all came from the remote, plus
    /// the target.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoMergeBase`] when the histories are unrelated or cannot be deepened far
    /// enough.
    pub(crate) fn merge_bases(
        &self,
        target: &ObjectId,
        head: &ObjectId,
        remote: &str,
    ) -> Result<Vec<ObjectId>, Error> {
        for _ in 0..8 {
            match self.repo().merge_bases(target, head) {
                Err(Error::NoMergeBase { .. }) => {}
                found => return found,
            }
            if !self.repo().is_shallow()? || !self.deepen(remote, target) {
                break;
            }
        }
        Err(Error::NoMergeBase {
            target: target.clone(),
            head: head.clone(),
        })
    }

    /// Deepens the shallow history by 200 commits or more from the shallow boundary and from
    /// `target`.
    ///
    /// When the remote does not know one of the wanted commits (an unpublished target, or a
    /// boundary commit force-pushed away), the commits are fetched one by one and the unknown ones
    /// are dropped.
    /// Returns whether any fetch succeeded.
    fn deepen(&self, remote: &str, target: &ObjectId) -> bool {
        let shallow_file = self.private.path().join("shallow");
        let boundary = std::fs::read_to_string(&shallow_file).unwrap_or_default();
        let mut wants: Vec<String> = vec![target.as_str().to_owned()];
        wants.extend(
            boundary
                .lines()
                .filter(|line| !line.is_empty())
                .map(str::to_owned),
        );
        if self.fetch(remote, &wants, None, Some(200)).is_ok() {
            return true;
        }
        let mut deepened = false;
        for want in &wants {
            deepened |= self
                .fetch(remote, std::slice::from_ref(want), None, Some(200))
                .is_ok();
        }
        deepened
    }
}

impl PrivateRepo {
    /// Fetches what `roots` reach but a commit's parents and neither this repository nor `from`
    /// has, when `from` is a partial clone; returns whether it fetched anything.
    ///
    /// `from` is left as it is, so this fetches the same again for another review.
    #[tracing::instrument(skip_all)]
    pub(super) fn fetch_lacking(&self, from: &Repo, roots: &[ObjectId]) -> Result<bool, Error> {
        let Some(remote) = from.promisor()? else {
            return Ok(false);
        };
        // A root that is here has everything it reaches here.
        let roots = self.repo().missing(roots)?;
        let lacking = from.git.lacking(&from.place, &roots)?;
        let lacking = self.repo().missing(&lacking)?;
        if lacking.is_empty() {
            return Ok(false);
        }
        let wants: Vec<String> = lacking.iter().map(ToString::to_string).collect();
        let fetched = FetchRepo::new(&self.scratch(), from)?;
        // The remote is told of nothing the clone has: it would take that for whole.
        fetched
            .fetch(&remote, &wants, None, None)
            .and_then(|()| {
                let from = &fetched.repo().place;
                self.repo().git.import(self.place(), from, &lacking)
            })
            .map_err(|source| Error::PartialClone {
                remote,
                source: Box::new(source),
            })?;
        Ok(true)
    }
}

impl Repo {
    /// Returns the remote that promised a partial clone the objects it lacks, or `None` for a
    /// clone that is whole.
    fn promisor(&self) -> Result<Option<String>, Error> {
        let promisors = self
            .git
            .config_matching(&self.place, r"^remote\..+\.promisor$")?;
        Ok(promisors.iter().find_map(|(key, value)| {
            let name = key.strip_prefix("remote.")?.strip_suffix(".promisor")?;
            (value == "true").then(|| name.to_owned())
        }))
    }
}

impl Drop for FetchRepo {
    fn drop(&mut self) {
        // Every command that ran in it has exited; a repository left behind only takes space.
        if let Err(err) = std::fs::remove_dir_all(self.private.path()) {
            // ast-grep-ignore: no-explicit-drop
            drop(err);
        }
    }
}
