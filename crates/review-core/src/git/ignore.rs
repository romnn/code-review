//! Which paths of the working tree git ignores, as a working-tree capture sees them.

use std::collections::HashSet;

use super::{PrivateRepo, Repo};
use crate::error::Error;
use crate::store::InUse;

/// What git ignores in a reviewed checkout, judged as a working-tree capture judges it, on a
/// copy of its index in the review's archive, so asking writes nothing to the checkout.
#[derive(Debug, Clone)]
pub struct IgnoreRules {
    source: Repo,
    archive: PrivateRepo,
}

/// What git ignores in a reviewed checkout as its index and rules were when this was read; see
/// [`IgnoreRules::read`].
///
/// What its copy of the index needs from the reviewed repository it keeps in an object
/// database of its own, which goes with it, so asking adds nothing to the archive.
#[derive(Debug)]
pub struct Ignores {
    // Fields drop in order, so what the rules keep in the archive goes before the review may.
    rules: Box<dyn JudgeIgnored>,
    #[expect(
        dead_code,
        reason = "it holds the review whose archive the rules are kept in open"
    )]
    lease: Option<InUse>,
}

/// What git ignores of a working tree, by the rules and the index as they were at one moment.
pub(super) trait JudgeIgnored: std::fmt::Debug + Send {
    /// Returns those of `paths` that are ignored; see [`Ignores::ignored`].
    fn ignored(&self, paths: &mut dyn Iterator<Item = &str>) -> Result<HashSet<String>, Error>;
}

impl IgnoreRules {
    /// The rules of `source`'s checkout, read with copies of its index in `archive`.
    pub(crate) fn new(source: Repo, archive: PrivateRepo) -> Self {
        Self { source, archive }
    }

    /// Returns the reviewed repository.
    #[must_use]
    pub fn repo(&self) -> &Repo {
        &self.source
    }

    /// Reads the checkout's index and rules as they are now, for the questions of one moment,
    /// such as every level of one walk of the working tree.
    ///
    /// # Errors
    ///
    /// Returns an error for a repository without a working tree, and when git fails.
    pub fn read(&self) -> Result<Ignores, Error> {
        Ok(Ignores {
            rules: self.archive.with_lacking(&self.source, || {
                self.source
                    .git
                    .judge_ignored(self.archive.place(), &self.source.place)
            })?,
            lease: self.archive.repo().lease.clone(),
        })
    }
}

impl Ignores {
    /// Returns those of `paths` that git ignores and the index does not track, which a
    /// working-tree capture therefore leaves out.
    ///
    /// Paths are relative to the working tree, with `/` between components; a directory is
    /// asked about as `dir/`, so patterns that match only directories apply.
    /// The rules are git's own: `.gitignore` files, `info/exclude` and `core.excludesFile`.
    /// A tracked path is never ignored, since a capture records its changes whatever the
    /// rules say, and neither is a directory that holds a tracked file at any depth, so a
    /// walk that skips ignored directories still reaches every tracked file.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails, such as for a path inside a submodule.
    pub fn ignored<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> Result<HashSet<String>, Error> {
        let mut paths = paths.into_iter().peekable();
        if paths.peek().is_none() {
            return Ok(HashSet::new());
        }
        self.rules.ignored(&mut paths)
    }
}
