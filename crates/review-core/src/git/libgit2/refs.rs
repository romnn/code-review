//! What cr writes into a private repository by name: refs, and the commits it makes itself.

use git2::{ObjectType, RepositoryInitOptions, Signature, Time};

use super::{Libgit2, failed, found, object_id, oid, open, present, refused};
use crate::error::Error;
use crate::git::operations::{Identity, Place};
use crate::ids::ObjectId;

impl Libgit2 {
    pub(super) fn init_at(place: &Place) -> Result<(), Error> {
        let what = "create a repository";
        let format = place.clone.as_ref().map(|clone| clone.format.as_str());
        if let Some(format) = format.filter(|&format| format != "sha1") {
            return Err(refused(
                what,
                format!("libgit2 cannot read {format} objects"),
            ));
        }
        let mut options = RepositoryInitOptions::new();
        // No template, which could name hooks or alternates of its own.
        options.bare(true).external_template(false);
        git2::Repository::init_opts(&place.paths.git_dir, &options)
            .map(drop)
            .map_err(failed(what))
    }

    pub(super) fn update_refs_at(
        place: &Place,
        updates: &[(String, ObjectId)],
    ) -> Result<(), Error> {
        if updates.is_empty() {
            return Ok(());
        }
        let what = "move refs";
        let repo = open(place)?;
        let odb = repo.odb().map_err(failed("open the objects"))?;
        let mut transaction = repo.transaction().map_err(failed(what))?;
        // Every ref is locked and every object is here before the first ref moves.
        for (name, target) in updates {
            if !odb.exists(oid(target)?) {
                return Err(refused(what, format!("{name}: no object {target}")));
            }
            transaction.lock_ref(name).map_err(failed(what))?;
        }
        for (name, target) in updates {
            transaction
                .set_target(name, oid(target)?, None, "")
                .map_err(failed(what))?;
        }
        transaction.commit().map_err(failed(what))
    }

    pub(super) fn delete_refs_at(place: &Place, names: &[String]) -> Result<(), Error> {
        let what = "delete refs";
        let repo = open(place)?;
        let mut there = Vec::new();
        for name in names {
            if found(repo.find_reference(name), what)?.is_some() {
                there.push(name);
            }
        }
        if there.is_empty() {
            return Ok(());
        }
        let mut transaction = repo.transaction().map_err(failed(what))?;
        for name in &there {
            transaction.lock_ref(name).map_err(failed(what))?;
        }
        for name in &there {
            transaction.remove(name).map_err(failed(what))?;
        }
        transaction.commit().map_err(failed(what))
    }

    pub(super) fn write_empty_tree_at(place: &Place) -> Result<ObjectId, Error> {
        let repo = open(place)?;
        let odb = repo.odb().map_err(failed("open the objects"))?;
        let tree = odb.write(ObjectType::Tree, &[]);
        object_id(tree.map_err(failed("write a tree"))?)
    }

    pub(super) fn write_commit_at(
        place: &Place,
        tree: &ObjectId,
        parent: Option<&ObjectId>,
        identity: &Identity,
        message: &str,
    ) -> Result<ObjectId, Error> {
        let what = "write a commit";
        let repo = open(place)?;
        let time = Time::new(identity.unix_seconds, 0);
        let by = Signature::new(identity.name, identity.email, &time).map_err(failed(what))?;
        let tree = present(repo.find_tree(oid(tree)?), tree, what)?;
        let parent = parent
            .map(|parent| present(repo.find_commit(oid(parent)?), parent, what))
            .transpose()?;
        let parents: Vec<_> = parent.iter().collect();
        // `git commit-tree -m` ends the message with a newline.
        let commit = repo.commit(None, &by, &by, &format!("{message}\n"), &tree, &parents);
        object_id(commit.map_err(failed(what))?)
    }
}
