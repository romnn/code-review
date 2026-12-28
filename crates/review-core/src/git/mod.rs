//! The git layer: every repository access goes through the trait `Git`, which the installed git
//! answers.
//!
//! It produces verified, immutable inputs (object IDs and blob contents); everything after it is
//! pure analysis over object IDs.
//!
//! The reviewed repository is only ever read: a [`Repo`] has no command that writes.
//! Every command that writes runs against a private repository, one cr owns in its data
//! directory, which takes what it needs from the reviewed one by an explicit list of objects in
//! a pack of their own, and reads the reviewed clone's configuration as the clone reads it.

mod blobs;
#[cfg_attr(
    feature = "libgit2",
    expect(dead_code, reason = "libgit2 answers in place of the installed git")
)]
mod cli;
mod compact;
mod diff_tree;
pub(crate) mod fetch;
mod ignore;
#[cfg(feature = "libgit2")]
mod libgit2;
mod operations;
mod policy;
mod private;
mod refs;
mod session;
mod share;
mod snapshot;
mod state;

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use blobs::{Blob, BlobReader, MAX_TEXT_BLOB_BYTES};
pub(crate) use blobs::{LazyBatchCheck, LazyBlobReader};
#[cfg(test)]
pub(crate) use cli::ChildCounter;
#[cfg(test)]
pub(crate) use compact::Step;
pub use diff_tree::{ChangeStatus, EntryType, FileMode, RawChange, RawSide};
pub use ignore::{IgnoreRules, Ignores};
#[cfg(test)]
use operations::CloneContext;
use operations::{AttributeValue, Git, PathAttribute, Place};
pub(crate) use policy::{COMMAND_CONFIG, COMMAND_ENV, CommandPolicy};
pub(crate) use private::{PrivateRepo, refuse_inside};
pub(crate) use session::{GitSession, TreeMap};
pub(crate) use share::SharedPacks;
pub use snapshot::{LeftOut, WorktreeCapture};
pub(crate) use state::FileStamp;
pub use state::{BranchIdentity, Busy, Head};

use crate::error::Error;
use crate::ids::ObjectId;
use crate::review::Commit;
use crate::store::InUse;

/// How many commits [`Repo::commits`] lists at most.
const COMMITS: usize = 500;

/// The attributes that say whether a file is generated.
const GENERATED_ATTRIBUTES: [&str; 2] = ["linguist-generated", "diff"];

/// A file of a commit's tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeFile {
    /// Its path from the root of the tree.
    pub path: String,
    /// Its blob.
    pub oid: ObjectId,
}

/// A blob of a tree, as [`Repo::tree_blobs`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeBlob {
    /// Its path from the root of the tree, escaped when it is not UTF-8.
    pub path: String,
    /// Its blob.
    pub oid: ObjectId,
    /// Its size in bytes.
    pub size: u64,
}

/// A line that `git grep` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepLine {
    /// The file's path from the root of the tree.
    pub path: String,
    /// The zero-based line number.
    pub line: usize,
    /// The line's text, without its terminator.
    pub text: String,
}

/// How a comparison of two trees finds renames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(strum::EnumIter))]
pub(crate) enum DiffRenames {
    /// Configured rename detection (`-M`), matching [`Repo::diff_tree`].
    Configured,
    /// Fixed rename limit (`-M -l1000`), matching [`Repo::diff_tree_fixed`].
    Fixed,
    /// No rename detection, matching [`Repo::diff_tree_unrenamed`].
    None,
}

/// Maximum stdout bytes buffered from one speculative bounded Git policy command (`diff-tree
/// --stdin` or speculative `check-attr --stdin`) before terminating and falling back.
pub(crate) const MAX_BOUNDED_STDOUT_BYTES: usize = 8 << 20;

/// A git repository, addressed by its working tree or git directory, that commands only read.
///
/// It is the reviewed repository, or the reading side of a private repository, such as a
/// review's archive ([`crate::Review::snapshots`]).
#[derive(Debug, Clone)]
pub struct Repo {
    /// What answers questions about it.
    git: Arc<dyn Git>,
    place: Arc<Place>,
    /// For a review's archive, the review held open, which every reader of it holds too, so
    /// the review is not dropped while it reads.
    lease: Option<InUse>,
}

/// A ref and the object it points to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefEntry {
    /// The full ref name.
    pub name: String,
    /// The object the ref points to.
    pub target: ObjectId,
}

/// A configured remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    /// The remote's name, such as `origin`.
    pub name: String,
    /// The URL it is configured to fetch from.
    pub url: String,
}

impl Repo {
    /// Opens the repository containing `path`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::GitTooOld`] when the installed git is too old, and an error when `path`
    /// is not inside a git repository or `git` cannot run.
    #[tracing::instrument(skip_all)]
    pub fn discover(path: &Path) -> Result<Self, Error> {
        let (git, place) = cfg_select! {
            feature = "libgit2" => libgit2::discover(path)?,
            _ => cli::discover(path)?,
        };
        Ok(Self {
            git,
            place: Arc::new(place),
            lease: None,
        })
    }

    /// Returns the absolute common git directory, which holds the objects and refs that every
    /// worktree of this clone shares.
    #[must_use]
    pub fn common_dir(&self) -> &Path {
        &self.place.paths.common_dir
    }

    /// Returns the absolute common git directory the working tree has now, or a bare
    /// repository's git directory, which is another than [`Self::common_dir`] once another
    /// clone took the working tree's place.
    ///
    /// # Errors
    ///
    /// Returns an error when the working tree is no longer in a repository.
    pub(crate) fn current_common_dir(&self) -> Result<PathBuf, Error> {
        self.git.current_common_dir(&self.place)
    }

    /// Returns the top-level working tree directory, if the repository has one.
    #[must_use]
    pub fn work_tree(&self) -> Option<&Path> {
        self.place.paths.work_tree.as_deref()
    }

    /// Returns the path from the root of a working tree of this clone to its directory
    /// `directory`, such as `src/app/` or nothing for the root itself, from which git takes a
    /// path argument; `None` when `directory` is in no working tree of this clone.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run, or when the path is not UTF-8.
    pub fn prefix(&self, directory: &Path) -> Result<Option<String>, Error> {
        self.git.prefix(&self.place, directory)
    }

    /// Returns the absolute git directory.
    #[must_use]
    pub fn git_dir(&self) -> &Path {
        &self.place.paths.git_dir
    }

    /// Sets `vars` in the environment of every `git` and `gh` command run for the repository
    /// from now on, replacing the variables set before, on top of the process's own
    /// environment.
    ///
    /// Git takes only the `GIT_*` variables that say how it reaches a remote and which
    /// configuration it reads, as of the process's own environment, never one that points it at
    /// another repository.
    pub fn set_command_env<K, V>(&mut self, vars: impl IntoIterator<Item = (K, V)>)
    where
        K: Into<OsString>,
        V: Into<OsString>,
    {
        Arc::make_mut(&mut self.place).policy.env = vars
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect();
    }

    /// Runs every command for the repository that reaches a remote from now on, its fetches and
    /// `gh`, so that nothing it runs can prompt.
    ///
    /// On Unix each runs in a session of its own, without the controlling terminal that git, ssh
    /// and credential helpers prompt on, whatever command the user set to run ssh.
    /// None asks an askpass helper either, which would prompt in a window.
    /// A command that would have to ask, such as a fetch that needs a passphrase, fails instead.
    /// No other command can prompt, since none reaches a remote.
    pub fn forbid_prompts(&mut self) {
        Arc::make_mut(&mut self.place).policy.no_prompts = true;
    }

    /// Returns what the commands run for the repository get of the variables and the prompting
    /// set for it.
    pub(crate) fn policy(&self) -> &CommandPolicy {
        &self.place.policy
    }

    /// Attaches a per-replay child-process counter for tests.
    #[cfg(test)]
    pub(crate) fn with_child_counter(&self, counter: Arc<ChildCounter>) -> Self {
        let mut repo = self.clone();
        let place = Arc::make_mut(&mut repo.place);
        let context = place
            .clone
            .as_deref()
            .expect("archive repo has clone context");
        place.clone = Some(Arc::new(CloneContext {
            children: Some(counter),
            ..context.clone()
        }));
        repo
    }

    /// Resolves `rev` to the commit it names.
    ///
    /// # Errors
    ///
    /// Returns an error when `rev` does not name a commit.
    pub fn resolve_commit(&self, rev: &str) -> Result<ObjectId, Error> {
        let commit = self.commit_at(rev).ok().flatten();
        commit.ok_or_else(|| Error::InvalidTarget(rev.to_owned()))
    }

    /// Returns the commit `rev` leads to, or `None` when it leads to none.
    pub(crate) fn commit_at(&self, rev: &str) -> Result<Option<ObjectId>, Error> {
        self.git.commit_at(&self.place, rev)
    }

    /// Returns every merge base of `target` and `head`, best first.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoMergeBase`] when the histories are unrelated, or a shallow clone does
    /// not hold the history they share.
    #[tracing::instrument(name = "git_merge_bases", skip_all)]
    pub fn merge_bases(&self, target: &ObjectId, head: &ObjectId) -> Result<Vec<ObjectId>, Error> {
        let bases = self.git.merge_bases(&self.place, target, head)?;
        if bases.is_empty() {
            return Err(Error::NoMergeBase {
                target: target.clone(),
                head: head.clone(),
            });
        }
        Ok(bases)
    }

    /// Returns whether the clone is shallow: its history stops at commits whose parents it does
    /// not have.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run.
    pub fn is_shallow(&self) -> Result<bool, Error> {
        self.git.is_shallow(&self.place)
    }

    /// Whether the repository has the history of its commits as they were made, neither cut
    /// short nor grafted.
    pub(crate) fn has_whole_history(&self) -> Result<bool, Error> {
        Ok(!self.is_shallow()? && !self.common_dir().join("info/grafts").exists())
    }

    /// Returns those of `oids` the repository does not have, in their order.
    pub(crate) fn missing(&self, oids: &[ObjectId]) -> Result<Vec<ObjectId>, Error> {
        self.git.missing(&self.place, oids)
    }

    /// Returns the tree of `commit`.
    ///
    /// # Errors
    ///
    /// Returns an error when `commit` is not a commit in the repository.
    pub fn tree_of(&self, commit: &ObjectId) -> Result<ObjectId, Error> {
        self.git.tree_of(&self.place, commit)
    }

    /// Returns the parents of `commit`, the first one first, or none for a root commit.
    ///
    /// # Errors
    ///
    /// Returns an error when `commit` is not a commit in the repository.
    pub(crate) fn parents(&self, commit: &ObjectId) -> Result<Vec<ObjectId>, Error> {
        self.git.parents(&self.place, commit)
    }

    /// Lists the changed entries between two commits, with rename detection.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails or prints output the engine cannot parse.
    pub fn diff_tree(&self, base: &ObjectId, head: &ObjectId) -> Result<Vec<RawChange>, Error> {
        self.git
            .diff_tree(&self.place, base, head, DiffRenames::Configured)
    }

    /// Lists the changed entries between two commits, as [`Self::diff_tree`] does, with rename
    /// detection that no configuration changes, so links between revisions computed again
    /// follow the renames they followed before.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::diff_tree`].
    pub(crate) fn diff_tree_fixed(
        &self,
        base: &ObjectId,
        head: &ObjectId,
    ) -> Result<Vec<RawChange>, Error> {
        self.git
            .diff_tree(&self.place, base, head, DiffRenames::Fixed)
    }

    /// Lists the changed entries between two commits without finding renames, which only
    /// compares the trees: a renamed file is a deletion and an addition.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::diff_tree`].
    pub fn diff_tree_unrenamed(
        &self,
        base: &ObjectId,
        head: &ObjectId,
    ) -> Result<Vec<RawChange>, Error> {
        self.git
            .diff_tree(&self.place, base, head, DiffRenames::None)
    }

    /// Resolves each snapshot in `snapshots`, a commit, a bare tree or an annotated tag, to its
    /// root tree, all at once.
    ///
    /// Missing objects are omitted; anything else that has no tree, such as a blob, returns an
    /// empty map so callers fall back to individual queries.
    pub(crate) fn resolve_trees(&self, snapshots: &[&ObjectId]) -> HashMap<ObjectId, ObjectId> {
        self.git.resolve_trees(&self.place, snapshots)
    }

    /// Lists the changed entries of each of the resolved `(base_tree, head_tree)` pairs, finding
    /// renames as `renames` says, all at once.
    ///
    /// Any failure, and a result of more than [`MAX_BOUNDED_STDOUT_BYTES`], returns `None` so
    /// the caller takes the ordinary [`Self::diff_tree`] path.
    pub(crate) fn try_diff_tree_batch(
        &self,
        tree_pairs: &[(&ObjectId, &ObjectId)],
        renames: DiffRenames,
    ) -> Option<Vec<Vec<RawChange>>> {
        self.git
            .diff_tree_batch(&self.place, tree_pairs, renames, MAX_BOUNDED_STDOUT_BYTES)
    }

    /// Lists the commits in `base..head`, or every commit of `head` without a base, newest
    /// first, at most 500.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn commits(&self, base: Option<&str>, head: &str) -> Result<Vec<Commit>, Error> {
        self.git.commits(&self.place, base, head, COMMITS)
    }

    /// Returns the object `name` points to, or `None` when the ref does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error when git prints output the engine cannot parse.
    pub fn ref_target(&self, name: &str) -> Result<Option<ObjectId>, Error> {
        self.git.object_at(&self.place, name)
    }

    /// Returns whether `ancestor` is `descendant` or one of its ancestors; an object that does
    /// not resolve counts as not.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot be run.
    pub fn is_ancestor(&self, ancestor: &ObjectId, descendant: &str) -> Result<bool, Error> {
        self.git.is_ancestor(&self.place, ancestor, descendant)
    }

    /// Lists every ref under `prefix` with its target.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails or prints output the engine cannot parse.
    pub fn refs_under(&self, prefix: &str) -> Result<Vec<RefEntry>, Error> {
        self.git.refs_under(&self.place, prefix)
    }

    /// Opens a reader for many blobs, one after another.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run.
    pub fn blob_reader(&self) -> Result<BlobReader, Error> {
        BlobReader::open(self)
    }

    /// Returns the size in bytes of the object `oid`, without reading its content, which a
    /// [`BlobReader`] streams through its pipe even for a blob it does not keep.
    ///
    /// # Errors
    ///
    /// Returns an error when the object does not exist or git prints no size.
    pub fn blob_size(&self, oid: &ObjectId) -> Result<u64, Error> {
        self.git.blob_size(&self.place, oid)
    }

    /// Returns the blob at `path` in the tree of `commit`, taking `path` literally, or `None`
    /// when the tree holds no file there.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails or prints output the engine cannot parse.
    pub fn tree_file(&self, commit: &ObjectId, path: &str) -> Result<Option<ObjectId>, Error> {
        self.git.tree_file(&self.place, commit, path)
    }

    /// Lists every blob of the tree of `commit` (regular files and symlinks) with its object.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails or prints output the engine cannot parse.
    pub fn tree_files(&self, commit: &ObjectId) -> Result<Vec<TreeFile>, Error> {
        Ok(self
            .git
            .list_tree(&self.place, commit, false)?
            .into_iter()
            .map(|TreeBlob { path, oid, .. }| TreeFile { path, oid })
            .collect())
    }

    /// Lists every blob of the tree of `commit`, each with its size, which git reads from the
    /// object's header without its content.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails or prints output the engine cannot parse.
    pub fn tree_blobs(&self, commit: &ObjectId) -> Result<Vec<TreeBlob>, Error> {
        self.git.list_tree(&self.place, commit, true)
    }

    /// Finds the lines of the tree of `commit` that contain `needle` as a fixed string, in path
    /// and line order, ignoring case when `ignore_case` is set. Binary files are skipped. Stops
    /// after `limit` lines, and once `cancel` is set, which kills git within a few milliseconds
    /// even while it prints nothing; a stopped search returns what it found so far.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run, or fails other than by finding nothing.
    pub fn grep(
        &self,
        commit: &ObjectId,
        needle: &str,
        ignore_case: bool,
        limit: usize,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Vec<GrepLine>, Error> {
        self.git
            .grep(&self.place, commit, needle, ignore_case, limit, cancel)
    }

    /// Reads `linguist-generated` and `diff` attributes of `paths` from the `.gitattributes`
    /// files at commit `rev`.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails or prints output the engine cannot parse.
    pub fn generated_attributes(
        &self,
        rev: &ObjectId,
        paths: &[&str],
    ) -> Result<HashMap<String, bool>, Error> {
        let attributes = self
            .git
            .attributes(&self.place, rev, paths, &GENERATED_ATTRIBUTES)?;
        Ok(generated(attributes))
    }

    /// Reads `linguist-generated` and `diff` attributes of `paths` at `rev`, returning `None` on
    /// failure and for a result of more than `max_bytes`, so callers defer to
    /// [`Self::generated_attributes`].
    pub(crate) fn try_generated_attributes_bounded(
        &self,
        rev: &ObjectId,
        paths: &[&str],
        max_bytes: usize,
    ) -> Option<HashMap<String, bool>> {
        self.git
            .attributes_bounded(&self.place, rev, paths, &GENERATED_ATTRIBUTES, max_bytes)
            .map(generated)
    }

    /// Returns the repository's default remote, which a shallow clone deepens from and whose
    /// default branch is the repository's: `origin`, or else the first remote.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn default_remote(&self) -> Result<Option<String>, Error> {
        let remotes = self.remotes()?;
        let origin = remotes.iter().find(|remote| remote.name == "origin");
        Ok(origin.or(remotes.first()).map(|remote| remote.name.clone()))
    }

    /// Lists the remotes that have a URL, by name, with the one git fetches from as configured,
    /// before any `insteadOf` rewrite, which `fetch_url` applies.
    ///
    /// They come from the configuration, since `git remote` also lists a remote that only has
    /// other settings, such as a `remote.origin.prune` for every repository.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn remotes(&self) -> Result<Vec<Remote>, Error> {
        let mut urls: BTreeMap<String, String> = BTreeMap::new();
        for (key, url) in self
            .git
            .config_matching(&self.place, r"^remote\..+\.url$")?
        {
            // The remote's name, which may hold dots, is between `remote.` and `.url`.
            let Some(name) = key
                .strip_prefix("remote.")
                .and_then(|rest| rest.strip_suffix(".url"))
            else {
                continue;
            };
            // Git fetches from a remote's first URL and only pushes to the others, and an empty
            // one takes back those before it.
            if url.is_empty() {
                urls.remove(name);
            } else {
                urls.entry(name.to_owned()).or_insert(url);
            }
        }
        Ok(urls
            .into_iter()
            .map(|(name, url)| Remote { name, url })
            .collect())
    }

    /// Returns the URL git fetches the remote `name` from, after any `insteadOf` rewrite.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub(crate) fn fetch_url(&self, name: &str) -> Result<String, Error> {
        self.git.fetch_url(&self.place, name)
    }

    /// Returns the value of the git configuration `key` for the repository, such as
    /// `core.sshCommand`, or `None` when it is not set.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run.
    pub fn config_value(&self, key: &str) -> Result<Option<String>, Error> {
        self.git.config_value(&self.place, key)
    }

    /// Returns the current branch name, or `None` on a detached HEAD.
    ///
    /// # Errors
    ///
    /// Returns an error when git fails.
    pub fn current_branch(&self) -> Result<Option<String>, Error> {
        let head = self.git.symbolic_ref(&self.place, "HEAD")?;
        Ok(head.and_then(|name| name.strip_prefix("refs/heads/").map(str::to_owned)))
    }

    /// Returns the short name of the repository's default branch, such as `origin/main`, or
    /// `None` when there is none to find; see [`Self::default_branch_ref`].
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run or prints output the engine cannot parse.
    pub fn default_branch(&self) -> Result<Option<String>, Error> {
        Ok(self.default_branch_ref()?.map(|name| {
            name.strip_prefix("refs/remotes/")
                .or_else(|| name.strip_prefix("refs/heads/"))
                .unwrap_or(&name)
                .to_owned()
        }))
    }

    /// Returns the full ref of the repository's default branch, such as
    /// `refs/remotes/origin/main`, or `None` when there is none to find.
    ///
    /// It is the branch `<remote>/HEAD` points to, or else the first of `<remote>/main`,
    /// `<remote>/master`, `main` and `master` that exists, where `<remote>` is the
    /// [default remote](Self::default_remote), or `origin` without one.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run or prints output the engine cannot parse.
    pub fn default_branch_ref(&self) -> Result<Option<String>, Error> {
        // Remote-tracking refs left without their remote are `origin`'s, if anyone's.
        let remote = self
            .default_remote()?
            .unwrap_or_else(|| "origin".to_owned());
        if let Some(name) = self.remote_default_branch(&remote)? {
            return Ok(Some(name));
        }
        for name in ["refs/heads/main", "refs/heads/master"] {
            if self.commit_at(name)?.is_some() {
                return Ok(Some(name.to_owned()));
            }
        }
        Ok(None)
    }

    /// Returns the full ref of `remote`'s default branch, such as `refs/remotes/origin/main`:
    /// the branch `<remote>/HEAD` points to, or else the first of `<remote>/main` and
    /// `<remote>/master` that exists.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run or prints output the engine cannot parse.
    pub fn remote_default_branch(&self, remote: &str) -> Result<Option<String>, Error> {
        if let Some(name) = self.remote_head(remote)? {
            return Ok(Some(name));
        }
        for name in [
            format!("refs/remotes/{remote}/main"),
            format!("refs/remotes/{remote}/master"),
        ] {
            if self.commit_at(&name)?.is_some() {
                return Ok(Some(name));
            }
        }
        Ok(None)
    }

    /// Returns the full ref `<remote>/HEAD` points to, such as `refs/remotes/origin/main`, when it
    /// is set and resolves to a commit: the default branch the remote itself named, as a clone
    /// or `git remote set-head` records it.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot run or prints output the engine cannot parse.
    pub fn remote_head(&self, remote: &str) -> Result<Option<String>, Error> {
        let name = format!("refs/remotes/{remote}/HEAD");
        let target = match self.git.symbolic_ref(&self.place, &name) {
            Ok(Some(target)) => target,
            Ok(None) | Err(Error::CommandFailed { .. }) => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(self.commit_at(&target)?.map(|_| target))
    }
}

/// Whether each path of `attributes` is generated: `linguist-generated` set or true, or `diff`
/// unset.
fn generated(attributes: Vec<PathAttribute>) -> HashMap<String, bool> {
    let mut generated: HashMap<String, bool> = HashMap::new();
    for PathAttribute { path, name, value } in attributes {
        let says_so = match name.as_str() {
            "linguist-generated" => match value {
                AttributeValue::Set => true,
                AttributeValue::Text(text) => text == "true",
                AttributeValue::Unset | AttributeValue::Unspecified => false,
            },
            "diff" => value == AttributeValue::Unset,
            _ => false,
        };
        *generated.entry(path).or_default() |= says_so;
    }
    generated
}

/// The text that names `path` in a review: `path` itself, or escaped when it is not UTF-8.
///
/// A path that itself looks escaped is escaped too, so no two paths share a name.
fn path_text(path: &[u8]) -> String {
    match std::str::from_utf8(path) {
        Ok(path) if !path.contains(r"\x") => path.to_owned(),
        _ => crate::text::escape_bytes(path),
    }
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;
    use strum::IntoEnumIterator as _;

    use super::*;
    use crate::testing;

    /// A detached `HEAD` is on no branch, while a checkout that is gone is an error and not a
    /// detached `HEAD`.
    #[test]
    fn a_checkout_that_is_gone_has_no_current_branch_to_tell() -> eyre::Result<()> {
        let repo = testing::committed(&[("a.rs", "fn a() {}\n")])?;
        let checkout = repo.path().join("checkout");
        let path = checkout.display().to_string();
        testing::git(repo.path(), &["worktree", "add", "-q", "-b", "side", &path])?;
        let git = Repo::discover(&checkout)?;
        assert_eq!(git.current_branch()?.as_deref(), Some("side"));
        testing::git(&checkout, &["checkout", "-q", "--detach"])?;
        assert_eq!(git.current_branch()?, None);
        std::fs::remove_dir_all(&checkout)?;
        assert!(git.current_branch().is_err());
        Ok(())
    }

    /// A blob's size comes without its content, and an object that does not exist has none.
    #[test]
    fn a_blob_size_needs_no_content() -> eyre::Result<()> {
        let repo = testing::committed(&[("a.rs", "fn a() {}\n")])?;
        let git = Repo::discover(repo.path())?;
        let blob = ObjectId::parse(&testing::git(repo.path(), &["rev-parse", "HEAD:a.rs"])?)?;
        assert_eq!(git.blob_size(&blob)?, 10);
        let missing = ObjectId::parse(&"1".repeat(40))?;
        assert!(git.blob_size(&missing).is_err());
        Ok(())
    }

    /// Resolving snapshots to root trees and feeding tree pairs to `git diff-tree --stdin` handles
    /// commits, bare trees (including `HEAD~2^{tree}` following `HEAD~2..HEAD~1`), empty diffs,
    /// and reversed pairs under both rename policies; diagnostics and stdout overruns return
    /// `None` so callers fall back to the ordinary path.
    #[test]
    fn tree_pair_batch_handles_bare_tree_after_commit_pair_and_falls_back_on_limit()
    -> eyre::Result<()> {
        let dir = testing::committed(&[("a.rs", "fn a() { 1 }\n")])?;
        let c1 = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        std::fs::write(dir.path().join("a.rs"), "fn a() { 2 }\n")?;
        std::fs::write(dir.path().join("b.rs"), "fn b() {}\n")?;
        testing::git(dir.path(), &["add", "."])?;
        testing::git(dir.path(), &["commit", "-m", "second"])?;
        let c2 = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        std::fs::write(dir.path().join("a.rs"), "fn a() { 3 }\n")?;
        std::fs::write(dir.path().join("c.rs"), "fn c() {}\n")?;
        testing::git(dir.path(), &["add", "."])?;
        testing::git(dir.path(), &["commit", "-m", "third"])?;
        let c3 = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;

        testing::git(
            dir.path(),
            &["tag", "-a", "v2", "-m", "annotated", c2.as_str()],
        )?;
        let tag = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "v2"])?)?;

        let git = Repo::discover(dir.path())?;
        let c1_tree = git.tree_of(&c1)?;
        let blob = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD:a.rs"])?)?;
        let missing = ObjectId::parse(&"1".repeat(40))?;

        let resolved = git.resolve_trees(&[&c1, &c2, &c3, &c1_tree, &tag, &missing]);
        let t1 = resolved
            .get(&c1)
            .ok_or_else(|| eyre::eyre!("missing c1 tree"))?;
        let t2 = resolved
            .get(&c2)
            .ok_or_else(|| eyre::eyre!("missing c2 tree"))?;
        let t3 = resolved
            .get(&c3)
            .ok_or_else(|| eyre::eyre!("missing c3 tree"))?;
        let tag_tree = resolved
            .get(&tag)
            .ok_or_else(|| eyre::eyre!("missing annotated tag tree"))?;
        assert_eq!(resolved.get(&c1_tree), Some(&c1_tree));
        assert_eq!(t1, &c1_tree);
        assert_eq!(tag_tree, t2);
        assert!(!resolved.contains_key(&missing));
        // A blob cannot peel to `^{tree}` and writes a git diagnostic, so the batch falls back.
        assert_eq!(git.resolve_trees(&[&c1, &blob]).len(), 0);

        let tree_pairs = [(t1, t2), (&c1_tree, t3), (tag_tree, t3), (t3, t3), (t3, t1)];
        let snapshot_pairs = [
            (&c1, &c2),
            (&c1_tree, &c3),
            (&tag, &c3),
            (&c3, &c3),
            (&c3, &c1),
        ];
        for renames in DiffRenames::iter() {
            let batched = git
                .try_diff_tree_batch(&tree_pairs, renames)
                .ok_or_else(|| eyre::eyre!("expected tree-pair batch to succeed"))?;
            for (got, (base, head)) in batched.iter().zip(snapshot_pairs) {
                let expected = match renames {
                    DiffRenames::Configured => git.diff_tree(base, head)?,
                    DiffRenames::Fixed => git.diff_tree_fixed(base, head)?,
                    DiffRenames::None => git.diff_tree_unrenamed(base, head)?,
                };
                assert_eq!(got, &expected);
            }
            assert_ne!(batched[1].len(), 0);
            assert_eq!(batched[3].len(), 0);
        }

        // Stdout exceeding the configured cap terminates git cleanly and returns `None`.
        assert!(
            git.git
                .diff_tree_batch(&git.place, &tree_pairs, DiffRenames::Configured, 32)
                .is_none()
        );
        // Any stderr diagnostic (such as an invalid tree OID) returns `None` for fallback.
        assert!(
            git.try_diff_tree_batch(&[(t1, t2), (&missing, t3)], DiffRenames::Configured)
                .is_none()
        );
        Ok(())
    }
}
