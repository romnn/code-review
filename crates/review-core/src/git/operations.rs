//! What the engine asks of git, whatever answers: [`Git`], and the plain data it works on.

use std::collections::{BTreeSet, HashMap};
use std::panic::RefUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::blobs::{ReadBlobs, SizeBlobs};
use super::ignore::JudgeIgnored;
use super::policy::CommandPolicy;
use super::private::PrivatePlace;
use super::{DiffRenames, GrepLine, RawChange, RefEntry, TreeBlob};
#[cfg(doc)]
use super::{LeftOut, PrivateRepo, Repo};
use crate::error::Error;
use crate::ids::ObjectId;
use crate::review::Commit;

/// Git as a tool: it answers for any repository, by the [`Place`] each operation gets.
///
/// An operation that writes takes a [`PrivatePlace`], which only a [`PrivateRepo`] has, so
/// nothing is ever written to the reviewed clone.
/// A question [`Repo`] or [`PrivateRepo`] asks under the same name is documented there.
/// It is unwind safe so that a [`Repo`], which is public, stays so.
pub(super) trait Git: std::fmt::Debug + Send + Sync + RefUnwindSafe {
    fn current_common_dir(&self, place: &Place) -> Result<PathBuf, Error>;
    fn prefix(&self, place: &Place, directory: &Path) -> Result<Option<String>, Error>;
    /// Returns the hash algorithm of the repository's objects, `sha1` or `sha256`.
    fn object_format(&self, place: &Place) -> Result<String, Error>;

    // Configuration and remotes
    /// Returns the configuration that a private repository serving the one at `place` takes of
    /// it: the one git reads there, includes and all, but what describes the repository itself
    /// or names a program to run, with `true` for a key without a value.
    fn shared_config(&self, place: &Place) -> Result<Vec<ConfigEntry>, Error>;
    fn config_value(&self, place: &Place, key: &str) -> Result<Option<String>, Error>;
    /// Returns the keys that match `pattern`, a POSIX extended regular expression, each with its
    /// value, in the order git reads them, without the keys that have none.
    ///
    /// The section and the variable of a key are in lowercase, what is between them as it is.
    fn config_matching(&self, place: &Place, pattern: &str)
    -> Result<Vec<(String, String)>, Error>;
    fn fetch_url(&self, place: &Place, remote: &str) -> Result<String, Error>;
    fn advertised_refs(
        &self,
        place: &Place,
        remote: &str,
        refs: &[&str],
    ) -> Result<Vec<RefEntry>, Error>;

    // Names and history
    fn commit_at(&self, place: &Place, rev: &str) -> Result<Option<ObjectId>, Error>;
    /// Returns the object `rev` names, or `None` when it names none.
    fn object_at(&self, place: &Place, rev: &str) -> Result<Option<ObjectId>, Error>;
    /// Returns the ref the symbolic ref `name` points to, or `None` when it is not set or no
    /// symbolic ref.
    fn symbolic_ref(&self, place: &Place, name: &str) -> Result<Option<String>, Error>;
    /// Returns the commit of the branch `branch` follows, or `None` when it follows none.
    fn upstream(&self, place: &Place, branch: &str) -> Result<Option<ObjectId>, Error>;
    fn refs_under(&self, place: &Place, prefix: &str) -> Result<Vec<RefEntry>, Error>;
    fn is_shallow(&self, place: &Place) -> Result<bool, Error>;
    /// Returns every merge base of `target` and `head`, best first, or none.
    fn merge_bases(
        &self,
        place: &Place,
        target: &ObjectId,
        head: &ObjectId,
    ) -> Result<Vec<ObjectId>, Error>;
    fn is_ancestor(
        &self,
        place: &Place,
        ancestor: &ObjectId,
        descendant: &str,
    ) -> Result<bool, Error>;
    fn parents(&self, place: &Place, commit: &ObjectId) -> Result<Vec<ObjectId>, Error>;
    /// Lists the commits in `base..head`, or every commit of `head` without a base, newest
    /// first, at most `limit`.
    fn commits(
        &self,
        place: &Place,
        base: Option<&str>,
        head: &str,
        limit: usize,
    ) -> Result<Vec<Commit>, Error>;

    // Objects and trees
    fn missing(&self, place: &Place, oids: &[ObjectId]) -> Result<Vec<ObjectId>, Error>;
    fn blob_size(&self, place: &Place, oid: &ObjectId) -> Result<u64, Error>;
    fn read_blobs(&self, place: &Place) -> Result<Box<dyn ReadBlobs>, Error>;
    fn size_blobs(&self, place: &Place) -> Result<Box<dyn SizeBlobs>, Error>;
    fn tree_of(&self, place: &Place, commit: &ObjectId) -> Result<ObjectId, Error>;
    fn resolve_trees(&self, place: &Place, snapshots: &[&ObjectId]) -> HashMap<ObjectId, ObjectId>;
    fn tree_file(
        &self,
        place: &Place,
        commit: &ObjectId,
        path: &str,
    ) -> Result<Option<ObjectId>, Error>;
    /// Lists every blob of the tree of `commit`, with its size if `sized` and else with 0.
    fn list_tree(
        &self,
        place: &Place,
        commit: &ObjectId,
        sized: bool,
    ) -> Result<Vec<TreeBlob>, Error>;
    /// Lists the changed entries between two commits, finding renames as `renames` says.
    fn diff_tree(
        &self,
        place: &Place,
        base: &ObjectId,
        head: &ObjectId,
        renames: DiffRenames,
    ) -> Result<Vec<RawChange>, Error>;
    /// Lists the changed entries of many pairs of trees at once, or returns `None` when that
    /// fails or takes more than `max_bytes`; see [`Repo::try_diff_tree_batch`].
    fn diff_tree_batch(
        &self,
        place: &Place,
        tree_pairs: &[(&ObjectId, &ObjectId)],
        renames: DiffRenames,
        max_bytes: usize,
    ) -> Option<Vec<Vec<RawChange>>>;
    /// Looks up the attributes `names` of `paths` as the `.gitattributes` files of `commit` set
    /// them.
    fn attributes(
        &self,
        place: &Place,
        commit: &ObjectId,
        paths: &[&str],
        names: &[&str],
    ) -> Result<Vec<PathAttribute>, Error>;
    /// Does what [`Self::attributes`] does, or returns `None` when that fails or takes more than
    /// `max_bytes`.
    fn attributes_bounded(
        &self,
        place: &Place,
        commit: &ObjectId,
        paths: &[&str],
        names: &[&str],
        max_bytes: usize,
    ) -> Option<Vec<PathAttribute>>;
    fn grep(
        &self,
        place: &Place,
        commit: &ObjectId,
        needle: &str,
        ignore_case: bool,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<GrepLine>, Error>;

    // A private repository
    /// Creates the repository at `place`, bare and with its clone's object format.
    fn init(&self, place: PrivatePlace<'_>) -> Result<(), Error>;
    fn import(&self, to: PrivatePlace<'_>, from: &Place, roots: &[ObjectId]) -> Result<(), Error>;
    fn restore(&self, to: PrivatePlace<'_>, from: &Place, roots: &[ObjectId]) -> Result<(), Error>;
    fn verify(&self, place: PrivatePlace<'_>, roots: &[ObjectId]) -> Result<(), Error>;
    fn update_refs(
        &self,
        place: PrivatePlace<'_>,
        updates: &[(String, ObjectId)],
    ) -> Result<(), Error>;
    fn delete_refs(&self, place: PrivatePlace<'_>, names: &[String]) -> Result<(), Error>;
    /// Writes the tree a capture of the working tree at `source` records, importing
    /// `extra_roots` along; see [`PrivateRepo::capture_worktree`].
    ///
    /// Every question about `source` is asked with its configuration as it is now.
    fn capture(
        &self,
        archive: PrivatePlace<'_>,
        source: &Place,
        objects: Objects,
        extra_roots: &[ObjectId],
    ) -> Result<CapturedTree, Error>;
    /// Reads what git ignores in the working tree at `source`, as a capture judges it.
    fn judge_ignored(
        &self,
        archive: PrivatePlace<'_>,
        source: &Place,
    ) -> Result<Box<dyn JudgeIgnored>, Error>;
    /// Writes the empty tree and returns it.
    fn write_empty_tree(&self, place: PrivatePlace<'_>) -> Result<ObjectId, Error>;
    /// Writes a commit of `tree` by `identity`, whose parent is `parent` when there is one, and
    /// returns it.
    fn write_commit(
        &self,
        place: PrivatePlace<'_>,
        tree: &ObjectId,
        parent: Option<&ObjectId>,
        identity: &Identity,
        message: &str,
    ) -> Result<ObjectId, Error>;
    fn object_counts(&self, place: PrivatePlace<'_>) -> Result<ObjectCounts, Error>;
    /// Lists every object `roots` reach, themselves included, without a commit's parents.
    fn reach(&self, place: PrivatePlace<'_>, roots: &[ObjectId]) -> Result<Vec<Reached>, Error>;
    /// Writes `objects` into one pack with deltas in the directory `staged`, which it creates, and
    /// returns the pack's name, `pack-<hash>`.
    fn stage_pack(
        &self,
        place: PrivatePlace<'_>,
        objects: &[&Reached],
        staged: &Path,
    ) -> Result<String, Error>;
    /// Returns the blobs that the object database `objects` alone holds, each with its size, or
    /// `None` when it holds any other object.
    fn blobs_alone(
        &self,
        place: PrivatePlace<'_>,
        objects: &Path,
    ) -> Result<Option<Vec<(ObjectId, u64)>>, Error>;
    /// Checks that every object the packs of the object database `objects` name is there with the
    /// content its ID says.
    fn check_alone(&self, place: PrivatePlace<'_>, objects: &Path) -> Result<(), Error>;
    /// Checks that the object database `objects` alone holds every one of `roots` whole.
    fn verify_alone(
        &self,
        place: PrivatePlace<'_>,
        objects: &Path,
        roots: &[ObjectId],
    ) -> Result<(), Error>;
    /// Fetches `refspecs` from `remote`; see [`FetchRepo::fetch`](super::fetch::FetchRepo::fetch).
    fn fetch(
        &self,
        place: PrivatePlace<'_>,
        remote: &str,
        refspecs: &[String],
        borrow: Option<&Place>,
        deepen: Option<u32>,
    ) -> Result<(), Error>;
    /// Copies the history of `tips` that the shallow `source` holds, with where it stops.
    fn seed(&self, place: PrivatePlace<'_>, source: &Place, tips: &[ObjectId])
    -> Result<(), Error>;
}

/// A repository as [`Git`] works on it.
#[derive(Debug, Clone)]
pub(super) struct Place {
    pub paths: RepoPaths,
    pub policy: CommandPolicy,
    /// For a private repository, what its commands take of the clone it serves.
    pub clone: Option<Arc<CloneContext>>,
}

impl Place {
    /// The private repository in the directory `path`, which serves this one and takes its
    /// configuration, `config`, and its object format, `format`.
    pub(super) fn private(&self, path: &Path, config: Vec<ConfigEntry>, format: String) -> Self {
        let work_tree = self.paths.work_tree.as_ref();
        Self {
            paths: RepoPaths {
                work_tree: None,
                git_dir: path.to_path_buf(),
                common_dir: path.to_path_buf(),
            },
            policy: self.policy.clone(),
            clone: Some(Arc::new(CloneContext {
                config,
                dir: work_tree.unwrap_or(&self.paths.git_dir).clone(),
                format,
                #[cfg(test)]
                children: None,
            })),
        }
    }
}

/// Where a repository is.
#[derive(Debug, Clone)]
pub(super) struct RepoPaths {
    pub work_tree: Option<PathBuf>,
    pub git_dir: PathBuf,
    /// The directory holding objects and refs, shared by all worktrees of one clone.
    pub common_dir: PathBuf,
}

/// What a private repository's commands take of the reviewed clone they serve: its
/// configuration as git reads it there, in place of every configuration file but the private
/// repository's own, and the directory they run in, the clone's checkout or the git directory
/// of a bare clone, so that a relative path in that configuration means what it means there.
#[derive(Debug, Clone)]
pub(crate) struct CloneContext {
    pub config: Vec<ConfigEntry>,
    pub dir: PathBuf,
    /// The hash algorithm of the clone's objects, and so of its own: `sha1` or `sha256`.
    pub format: String,
    /// Optional per-replay child-process counter attached by tests.
    #[cfg(test)]
    pub children: Option<Arc<super::ChildCounter>>,
}

#[cfg(feature = "libgit2")]
impl CloneContext {
    /// The value of the setting `key`, whose section and variable are in lowercase.
    pub(super) fn setting(&self, key: &str) -> Option<String> {
        let mut set = self.config.iter().rev();
        let entry = set.find(|entry| entry.key.eq_ignore_ascii_case(key.as_bytes()))?;
        Some(String::from_utf8_lossy(&entry.value).into_owned())
    }
}

/// A key of a repository's configuration with its value, as git prints them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfigEntry {
    pub key: Vec<u8>,
    pub value: Vec<u8>,
}

/// An attribute of a path, as a commit's `.gitattributes` files set it.
pub(super) struct PathAttribute {
    pub path: String,
    pub name: String,
    pub value: AttributeValue,
}

/// What an attribute is set to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AttributeValue {
    Set,
    Unset,
    Unspecified,
    Text(String),
}

/// The directory of a private repository that holds the stand-ins.
pub(super) const SCRATCH: &str = "scratch";

/// Where a capture keeps the objects it imports and writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Objects {
    /// In the private repository, for a capture whose snapshot it keeps.
    Private,
    /// In an object database of the directory's own, removed with it, that reads the private
    /// repository's as an alternate, for a probe that keeps nothing.
    Disposable,
}

/// The tree a capture of a working tree records, and the `HEAD` it was taken on.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct CapturedTree {
    pub tree: ObjectId,
    /// `None` when `HEAD` is unborn.
    pub head: Option<ObjectId>,
    /// The changed paths under a filter driver, which keep their staged entry; see
    /// [`LeftOut::filtered`].
    pub filtered: BTreeSet<Vec<u8>>,
    /// The paths git cannot read; see
    /// [`LeftOut::unreadable`].
    pub unreadable: BTreeSet<Vec<u8>>,
}

/// Who a commit is by, and when it was made, in UTC.
pub(super) struct Identity {
    pub name: &'static str,
    pub email: &'static str,
    pub unix_seconds: i64,
}

/// An object of a private repository.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Reached {
    pub oid: ObjectId,
    /// The path a tree has it at, by which git pairs the versions of a file to delta one against
    /// the other, or nothing for a commit or a root tree.
    pub path: Vec<u8>,
    /// The size of a blob, or `None` for any other object.
    pub blob: Option<u64>,
}

/// How many loose objects and packs a repository holds.
pub(super) struct ObjectCounts {
    pub loose: u64,
    pub packs: u64,
}
