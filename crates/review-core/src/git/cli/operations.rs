//! The operations of [`Git`], each run by the installed git at the place it gets.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::blobs::BatchReader;
use super::check::BatchCheck;
use super::ignore::IgnoreCheck;
use super::{InstalledGit, capture, import};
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

impl Git for InstalledGit {
    fn current_common_dir(&self, place: &Place) -> Result<PathBuf, Error> {
        self.at(place).current_common_dir()
    }

    fn prefix(&self, place: &Place, directory: &Path) -> Result<Option<String>, Error> {
        self.at(place).prefix(directory)
    }

    fn object_format(&self, place: &Place) -> Result<String, Error> {
        self.at(place).object_format()
    }

    fn shared_config(&self, place: &Place) -> Result<Vec<ConfigEntry>, Error> {
        self.at(place).shared_config()
    }

    fn config_value(&self, place: &Place, key: &str) -> Result<Option<String>, Error> {
        self.at(place).config_value(key)
    }

    fn config_matching(
        &self,
        place: &Place,
        pattern: &str,
    ) -> Result<Vec<(String, String)>, Error> {
        self.at(place).config_matching(pattern)
    }

    fn fetch_url(&self, place: &Place, remote: &str) -> Result<String, Error> {
        self.at(place).fetch_url(remote)
    }

    fn advertised_refs(
        &self,
        place: &Place,
        remote: &str,
        refs: &[&str],
    ) -> Result<Vec<RefEntry>, Error> {
        self.at(place).advertised_refs(remote, refs)
    }

    fn commit_at(&self, place: &Place, rev: &str) -> Result<Option<ObjectId>, Error> {
        self.at(place).commit_at(rev)
    }

    fn object_at(&self, place: &Place, rev: &str) -> Result<Option<ObjectId>, Error> {
        self.at(place).object_at(rev)
    }

    fn symbolic_ref(&self, place: &Place, name: &str) -> Result<Option<String>, Error> {
        self.at(place).symbolic_ref(name)
    }

    fn upstream(&self, place: &Place, branch: &str) -> Result<Option<ObjectId>, Error> {
        self.at(place).upstream(branch)
    }

    fn refs_under(&self, place: &Place, prefix: &str) -> Result<Vec<RefEntry>, Error> {
        self.at(place).refs_under(prefix)
    }

    fn is_shallow(&self, place: &Place) -> Result<bool, Error> {
        self.at(place).is_shallow()
    }

    fn merge_bases(
        &self,
        place: &Place,
        target: &ObjectId,
        head: &ObjectId,
    ) -> Result<Vec<ObjectId>, Error> {
        self.at(place).merge_bases(target, head)
    }

    fn is_ancestor(
        &self,
        place: &Place,
        ancestor: &ObjectId,
        descendant: &str,
    ) -> Result<bool, Error> {
        self.at(place).is_ancestor(ancestor, descendant)
    }

    fn parents(&self, place: &Place, commit: &ObjectId) -> Result<Vec<ObjectId>, Error> {
        self.at(place).parents(commit)
    }

    fn commits(
        &self,
        place: &Place,
        base: Option<&str>,
        head: &str,
        limit: usize,
    ) -> Result<Vec<Commit>, Error> {
        self.at(place).commits(base, head, limit)
    }

    fn missing(&self, place: &Place, oids: &[ObjectId]) -> Result<Vec<ObjectId>, Error> {
        self.at(place).missing(oids)
    }

    fn blob_size(&self, place: &Place, oid: &ObjectId) -> Result<u64, Error> {
        self.at(place).blob_size(oid)
    }

    fn read_blobs(&self, place: &Place) -> Result<Box<dyn ReadBlobs>, Error> {
        Ok(Box::new(BatchReader::spawn(self.at(place))?))
    }

    fn size_blobs(&self, place: &Place) -> Result<Box<dyn SizeBlobs>, Error> {
        Ok(Box::new(BatchCheck::spawn(self.at(place))?))
    }

    fn tree_of(&self, place: &Place, commit: &ObjectId) -> Result<ObjectId, Error> {
        self.at(place).tree_of(commit)
    }

    fn resolve_trees(&self, place: &Place, snapshots: &[&ObjectId]) -> HashMap<ObjectId, ObjectId> {
        self.at(place).resolve_trees(snapshots)
    }

    fn tree_file(
        &self,
        place: &Place,
        commit: &ObjectId,
        path: &str,
    ) -> Result<Option<ObjectId>, Error> {
        self.at(place).tree_file(commit, path)
    }

    fn list_tree(
        &self,
        place: &Place,
        commit: &ObjectId,
        sized: bool,
    ) -> Result<Vec<TreeBlob>, Error> {
        self.at(place).list_tree(commit, sized)
    }

    fn diff_tree(
        &self,
        place: &Place,
        base: &ObjectId,
        head: &ObjectId,
        renames: DiffRenames,
    ) -> Result<Vec<RawChange>, Error> {
        self.at(place).diff_tree(base, head, renames)
    }

    fn diff_tree_batch(
        &self,
        place: &Place,
        tree_pairs: &[(&ObjectId, &ObjectId)],
        renames: DiffRenames,
        max_bytes: usize,
    ) -> Option<Vec<Vec<RawChange>>> {
        self.at(place)
            .diff_tree_batch(tree_pairs, renames, max_bytes)
    }

    fn attributes(
        &self,
        place: &Place,
        commit: &ObjectId,
        paths: &[&str],
        names: &[&str],
    ) -> Result<Vec<PathAttribute>, Error> {
        self.at(place).attributes(commit, paths, names)
    }

    fn attributes_bounded(
        &self,
        place: &Place,
        commit: &ObjectId,
        paths: &[&str],
        names: &[&str],
        max_bytes: usize,
    ) -> Option<Vec<PathAttribute>> {
        self.at(place)
            .attributes_bounded(commit, paths, names, max_bytes)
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
        self.at(place)
            .grep(commit, needle, ignore_case, limit, cancel)
    }

    fn init(&self, place: PrivatePlace<'_>) -> Result<(), Error> {
        self.at(place.get()).init()
    }

    fn import(&self, to: PrivatePlace<'_>, from: &Place, roots: &[ObjectId]) -> Result<(), Error> {
        import::import(self.at(to.get()), self.at(from), roots)
    }

    fn restore(&self, to: PrivatePlace<'_>, from: &Place, roots: &[ObjectId]) -> Result<(), Error> {
        import::restore(self.at(to.get()), self.at(from), roots)
    }

    fn verify(&self, place: PrivatePlace<'_>, roots: &[ObjectId]) -> Result<(), Error> {
        self.at(place.get()).closure(roots).map(drop)
    }

    fn update_refs(
        &self,
        place: PrivatePlace<'_>,
        updates: &[(String, ObjectId)],
    ) -> Result<(), Error> {
        self.at(place.get()).update_refs(updates)
    }

    fn delete_refs(&self, place: PrivatePlace<'_>, names: &[String]) -> Result<(), Error> {
        self.at(place.get()).delete_refs(names)
    }

    fn capture(
        &self,
        archive: PrivatePlace<'_>,
        source: &Place,
        objects: Objects,
        extra_roots: &[ObjectId],
    ) -> Result<CapturedTree, Error> {
        let (archive, source) = (self.at(archive.get()), self.at(source));
        capture::capture(archive, source, objects, extra_roots, &mut || Ok(()))
    }

    fn judge_ignored(
        &self,
        archive: PrivatePlace<'_>,
        source: &Place,
    ) -> Result<Box<dyn JudgeIgnored>, Error> {
        let (archive, source) = (self.at(archive.get()), self.at(source));
        Ok(Box::new(IgnoreCheck::new(archive, source)?))
    }

    fn write_empty_tree(&self, place: PrivatePlace<'_>) -> Result<ObjectId, Error> {
        self.at(place.get()).write_empty_tree()
    }

    fn write_commit(
        &self,
        place: PrivatePlace<'_>,
        tree: &ObjectId,
        parent: Option<&ObjectId>,
        identity: &Identity,
        message: &str,
    ) -> Result<ObjectId, Error> {
        self.at(place.get())
            .write_commit(tree, parent, identity, message)
    }

    fn object_counts(&self, place: PrivatePlace<'_>) -> Result<ObjectCounts, Error> {
        self.at(place.get()).object_counts()
    }

    fn reach(&self, place: PrivatePlace<'_>, roots: &[ObjectId]) -> Result<Vec<Reached>, Error> {
        self.at(place.get()).reach(roots)
    }

    fn stage_pack(
        &self,
        place: PrivatePlace<'_>,
        objects: &[&Reached],
        staged: &Path,
    ) -> Result<String, Error> {
        self.at(place.get()).stage_pack(objects, staged)
    }

    fn blobs_alone(
        &self,
        place: PrivatePlace<'_>,
        objects: &Path,
    ) -> Result<Option<Vec<(ObjectId, u64)>>, Error> {
        self.at(place.get()).blobs_alone(objects)
    }

    fn check_alone(&self, place: PrivatePlace<'_>, objects: &Path) -> Result<(), Error> {
        self.at(place.get()).check_alone(objects)
    }

    fn verify_alone(
        &self,
        place: PrivatePlace<'_>,
        objects: &Path,
        roots: &[ObjectId],
    ) -> Result<(), Error> {
        self.at(place.get()).verify_alone(objects, roots)
    }

    fn fetch(
        &self,
        place: PrivatePlace<'_>,
        remote: &str,
        refspecs: &[String],
        borrow: Option<&Place>,
        deepen: Option<u32>,
    ) -> Result<(), Error> {
        let borrow = borrow.map(|source| self.at(source));
        self.at(place.get()).fetch(remote, refspecs, borrow, deepen)
    }

    fn seed(
        &self,
        place: PrivatePlace<'_>,
        source: &Place,
        tips: &[ObjectId],
    ) -> Result<(), Error> {
        self.at(place.get()).seed(self.at(source), tips)
    }
}
