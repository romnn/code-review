//! The operations of [`Git`], each answered by libgit2 at the place it gets.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::history::is_shallow;
use super::import::import;
use super::objects::root_tree;
use super::{Libgit2, object_id, open};
use crate::error::Error;
use crate::git::blobs::{ReadBlobs, SizeBlobs};
use crate::git::ignore::JudgeIgnored;
use crate::git::operations::{
    CapturedTree, ConfigEntry, Git, Identity, ObjectCounts, Objects, PathAttribute, Place, Reached,
};
use crate::git::private::PrivatePlace;
use crate::git::{DiffRenames, GrepLine, RawChange, RefEntry, TreeBlob};
use crate::ids::ObjectId;
use crate::review::Commit;

impl Git for Libgit2 {
    fn current_common_dir(&self, place: &Place) -> Result<PathBuf, Error> {
        Self::common_dir_at(place)
    }

    fn prefix(&self, place: &Place, directory: &Path) -> Result<Option<String>, Error> {
        Self::prefix_at(place, directory)
    }

    fn object_format(&self, place: &Place) -> Result<String, Error> {
        // It opens no repository with another format.
        open(place).map(|_| "sha1".to_owned())
    }

    fn shared_config(&self, place: &Place) -> Result<Vec<ConfigEntry>, Error> {
        Self::shared_config_at(place)
    }

    fn config_value(&self, place: &Place, key: &str) -> Result<Option<String>, Error> {
        Self::config_value_at(place, key)
    }

    fn config_matching(
        &self,
        place: &Place,
        pattern: &str,
    ) -> Result<Vec<(String, String)>, Error> {
        Self::config_matching_at(place, pattern)
    }

    fn fetch_url(&self, place: &Place, remote: &str) -> Result<String, Error> {
        Self::fetch_url_at(place, remote)
    }

    fn advertised_refs(
        &self,
        place: &Place,
        remote: &str,
        refs: &[&str],
    ) -> Result<Vec<RefEntry>, Error> {
        Self::advertised_refs_at(place, remote, refs)
    }

    fn commit_at(&self, place: &Place, rev: &str) -> Result<Option<ObjectId>, Error> {
        Self::commit_named(place, rev)
    }

    fn object_at(&self, place: &Place, rev: &str) -> Result<Option<ObjectId>, Error> {
        Self::object_named(place, rev)
    }

    fn symbolic_ref(&self, place: &Place, name: &str) -> Result<Option<String>, Error> {
        Self::symbolic_ref_at(place, name)
    }

    fn upstream(&self, place: &Place, branch: &str) -> Result<Option<ObjectId>, Error> {
        Self::upstream_of(place, branch)
    }

    fn refs_under(&self, place: &Place, prefix: &str) -> Result<Vec<RefEntry>, Error> {
        Self::refs_below(place, prefix)
    }

    fn is_shallow(&self, place: &Place) -> Result<bool, Error> {
        is_shallow(place)
    }

    fn merge_bases(
        &self,
        place: &Place,
        target: &ObjectId,
        head: &ObjectId,
    ) -> Result<Vec<ObjectId>, Error> {
        Self::merge_bases_at(place, target, head)
    }

    fn is_ancestor(
        &self,
        place: &Place,
        ancestor: &ObjectId,
        descendant: &str,
    ) -> Result<bool, Error> {
        Self::is_ancestor_at(place, ancestor, descendant)
    }

    fn parents(&self, place: &Place, commit: &ObjectId) -> Result<Vec<ObjectId>, Error> {
        Self::parents_of(place, commit)
    }

    fn commits(
        &self,
        place: &Place,
        base: Option<&str>,
        head: &str,
        limit: usize,
    ) -> Result<Vec<Commit>, Error> {
        Self::commits_of(place, base, head, limit)
    }

    fn missing(&self, place: &Place, oids: &[ObjectId]) -> Result<Vec<ObjectId>, Error> {
        Self::missing_at(place, oids)
    }

    fn blob_size(&self, place: &Place, oid: &ObjectId) -> Result<u64, Error> {
        Self::blob_size_at(place, oid)
    }

    fn read_blobs(&self, place: &Place) -> Result<Box<dyn ReadBlobs>, Error> {
        Ok(Box::new(open(place)?))
    }

    fn size_blobs(&self, place: &Place) -> Result<Box<dyn SizeBlobs>, Error> {
        Ok(Box::new(open(place)?))
    }

    fn tree_of(&self, place: &Place, commit: &ObjectId) -> Result<ObjectId, Error> {
        object_id(root_tree(&open(place)?, commit)?.id())
    }

    fn resolve_trees(&self, place: &Place, snapshots: &[&ObjectId]) -> HashMap<ObjectId, ObjectId> {
        Self::trees_at(place, snapshots)
    }

    fn tree_file(
        &self,
        place: &Place,
        commit: &ObjectId,
        path: &str,
    ) -> Result<Option<ObjectId>, Error> {
        Self::tree_file_at(place, commit, path)
    }

    fn list_tree(
        &self,
        place: &Place,
        commit: &ObjectId,
        sized: bool,
    ) -> Result<Vec<TreeBlob>, Error> {
        Self::list_tree_at(place, commit, sized)
    }

    fn diff_tree(
        &self,
        place: &Place,
        base: &ObjectId,
        head: &ObjectId,
        renames: DiffRenames,
    ) -> Result<Vec<RawChange>, Error> {
        Self::diff_tree_at(place, base, head, renames)
    }

    fn diff_tree_batch(
        &self,
        place: &Place,
        tree_pairs: &[(&ObjectId, &ObjectId)],
        renames: DiffRenames,
        max_bytes: usize,
    ) -> Option<Vec<Vec<RawChange>>> {
        Self::diff_trees_at(place, tree_pairs, renames, max_bytes)
            .ok()
            .flatten()
    }

    fn attributes(
        &self,
        place: &Place,
        commit: &ObjectId,
        paths: &[&str],
        names: &[&str],
    ) -> Result<Vec<PathAttribute>, Error> {
        let found = Self::attributes_at(place, commit, paths, names, usize::MAX)?;
        Ok(found.unwrap_or_default())
    }

    fn attributes_bounded(
        &self,
        place: &Place,
        commit: &ObjectId,
        paths: &[&str],
        names: &[&str],
        max_bytes: usize,
    ) -> Option<Vec<PathAttribute>> {
        Self::attributes_at(place, commit, paths, names, max_bytes).ok()?
    }

    fn grep(
        &self,
        place: &Place,
        commit: &ObjectId,
        needle: &str,
        ignore_case: bool,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<GrepLine>, Error> {
        Self::grep_at(place, commit, needle, ignore_case, limit, cancel)
    }

    fn init(&self, place: PrivatePlace<'_>) -> Result<(), Error> {
        Self::init_at(place.get())
    }

    fn import(&self, to: PrivatePlace<'_>, from: &Place, roots: &[ObjectId]) -> Result<(), Error> {
        import(&open(to.get())?, &open(from)?, roots)
    }

    fn restore(&self, to: PrivatePlace<'_>, from: &Place, roots: &[ObjectId]) -> Result<(), Error> {
        Self::restore_into(to.get(), from, roots)
    }

    fn verify(&self, place: PrivatePlace<'_>, roots: &[ObjectId]) -> Result<(), Error> {
        Self::verify_at(place.get(), roots)
    }

    fn update_refs(
        &self,
        place: PrivatePlace<'_>,
        updates: &[(String, ObjectId)],
    ) -> Result<(), Error> {
        Self::update_refs_at(place.get(), updates)
    }

    fn delete_refs(&self, place: PrivatePlace<'_>, names: &[String]) -> Result<(), Error> {
        Self::delete_refs_at(place.get(), names)
    }

    fn capture(
        &self,
        archive: PrivatePlace<'_>,
        source: &Place,
        objects: Objects,
        extra_roots: &[ObjectId],
    ) -> Result<CapturedTree, Error> {
        Self::capture_at(archive.get(), source, objects, extra_roots)
    }

    fn judge_ignored(
        &self,
        archive: PrivatePlace<'_>,
        source: &Place,
    ) -> Result<Box<dyn JudgeIgnored>, Error> {
        Ok(Box::new(Self::judge_ignored_at(archive.get(), source)?))
    }

    fn write_empty_tree(&self, place: PrivatePlace<'_>) -> Result<ObjectId, Error> {
        Self::write_empty_tree_at(place.get())
    }

    fn write_commit(
        &self,
        place: PrivatePlace<'_>,
        tree: &ObjectId,
        parent: Option<&ObjectId>,
        identity: &Identity,
        message: &str,
    ) -> Result<ObjectId, Error> {
        Self::write_commit_at(place.get(), tree, parent, identity, message)
    }

    fn object_counts(&self, place: PrivatePlace<'_>) -> Result<ObjectCounts, Error> {
        Self::object_counts_at(place.get())
    }

    fn reach(&self, place: PrivatePlace<'_>, roots: &[ObjectId]) -> Result<Vec<Reached>, Error> {
        Self::reach_at(place.get(), roots)
    }

    fn stage_pack(
        &self,
        place: PrivatePlace<'_>,
        objects: &[&Reached],
        staged: &Path,
    ) -> Result<String, Error> {
        Self::stage_pack_at(place.get(), objects, staged)
    }

    fn blobs_alone(
        &self,
        _place: PrivatePlace<'_>,
        objects: &Path,
    ) -> Result<Option<Vec<(ObjectId, u64)>>, Error> {
        Self::blobs_alone_at(objects)
    }

    fn check_alone(&self, _place: PrivatePlace<'_>, objects: &Path) -> Result<(), Error> {
        Self::check_alone_at(objects)
    }

    fn verify_alone(
        &self,
        _place: PrivatePlace<'_>,
        objects: &Path,
        roots: &[ObjectId],
    ) -> Result<(), Error> {
        Self::verify_alone_at(objects, roots)
    }

    fn fetch(
        &self,
        place: PrivatePlace<'_>,
        remote: &str,
        refspecs: &[String],
        borrow: Option<&Place>,
        deepen: Option<u32>,
    ) -> Result<(), Error> {
        Self::fetch_into(place.get(), remote, refspecs, borrow, deepen)
    }

    fn seed(
        &self,
        place: PrivatePlace<'_>,
        source: &Place,
        tips: &[ObjectId],
    ) -> Result<(), Error> {
        Self::seed_into(place.get(), source, tips)
    }
}
