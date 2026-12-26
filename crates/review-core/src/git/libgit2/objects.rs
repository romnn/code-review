//! Blobs and trees.

use std::collections::HashMap;

use git2::{ErrorCode, ObjectType, Oid, Repository, Tree, TreeEntry};

use super::{Libgit2, failed, found, object_id, oid, open, present};
use crate::error::Error;
use crate::git::blobs::{Blob, MAX_TEXT_BLOB_BYTES, ReadBlobs, SizeBlobs};
use crate::git::operations::Place;
use crate::git::{TreeBlob, path_text};
use crate::ids::ObjectId;

/// The kind of a tree entry that names a commit of another repository.
const GITLINK: i32 = 0o160_000;

impl Libgit2 {
    pub(super) fn missing_at(place: &Place, oids: &[ObjectId]) -> Result<Vec<ObjectId>, Error> {
        if oids.is_empty() {
            return Ok(Vec::new());
        }
        let repo = open(place)?;
        let odb = repo.odb().map_err(failed("open the objects"))?;
        let mut missing = Vec::new();
        for id in oids {
            if !odb.exists(oid(id)?) {
                missing.push(id.clone());
            }
        }
        Ok(missing)
    }

    pub(super) fn blob_size_at(place: &Place, id: &ObjectId) -> Result<u64, Error> {
        let repo = open(place)?;
        let odb = repo.odb().map_err(failed("open the objects"))?;
        let (size, _) = present(odb.read_header(oid(id)?), id, "read an object's size")?;
        Ok(size as u64)
    }

    pub(super) fn trees_at(place: &Place, snapshots: &[&ObjectId]) -> HashMap<ObjectId, ObjectId> {
        let mut trees = HashMap::with_capacity(snapshots.len());
        let Ok(repo) = open(place) else {
            return trees;
        };
        for &snapshot in snapshots {
            match root_tree(&repo, snapshot) {
                Ok(tree) => {
                    if let Ok(tree) = object_id(tree.id()) {
                        trees.insert(snapshot.clone(), tree);
                    }
                }
                Err(Error::MissingObject(_)) => {}
                Err(_) => return HashMap::new(),
            }
        }
        trees
    }

    pub(super) fn tree_file_at(
        place: &Place,
        commit: &ObjectId,
        path: &str,
    ) -> Result<Option<ObjectId>, Error> {
        let repo = open(place)?;
        let mut tree = root_tree(&repo, commit)?;
        let mut names = path.split('/').peekable();
        while let Some(name) = names.next() {
            let entry = tree.get_name_bytes(name.as_bytes());
            let Some((kind, id)) = entry.map(|entry| (entry.kind(), entry.id())) else {
                return Ok(None);
            };
            if names.peek().is_none() {
                return match kind {
                    Some(ObjectType::Blob) => Ok(Some(object_id(id)?)),
                    _ => Ok(None),
                };
            }
            if kind != Some(ObjectType::Tree) {
                return Ok(None);
            }
            tree = present(repo.find_tree(id), &object_id(id)?, "read a tree")?;
        }
        Ok(None)
    }

    pub(super) fn list_tree_at(
        place: &Place,
        commit: &ObjectId,
        sized: bool,
    ) -> Result<Vec<TreeBlob>, Error> {
        let repo = open(place)?;
        let odb = repo.odb().map_err(failed("open the objects"))?;
        let mut blobs = Vec::new();
        walk(
            &repo,
            &root_tree(&repo, commit)?,
            &mut Vec::new(),
            &mut |path, entry| {
                let id = object_id(entry.id())?;
                let size = if sized {
                    let header = odb.read_header(entry.id());
                    present(header, &id, "read an object's size")?.0 as u64
                } else {
                    0
                };
                blobs.push(TreeBlob {
                    path: path_text(path),
                    oid: id,
                    size,
                });
                Ok(true)
            },
        )?;
        Ok(blobs)
    }
}

/// The root tree of `snapshot`, a commit, a tree, or a tag of one.
pub(super) fn root_tree<'repo>(
    repo: &'repo Repository,
    snapshot: &ObjectId,
) -> Result<Tree<'repo>, Error> {
    let object = present(
        repo.find_object(oid(snapshot)?, None),
        snapshot,
        "read an object",
    )?;
    object
        .peel_to_tree()
        .map_err(failed("find a commit's tree"))
}

/// What a [`walk`] calls with the path and the entry of each blob; it goes on while `true`.
type OnBlob<'a> = dyn FnMut(&[u8], &TreeEntry<'_>) -> Result<bool, Error> + 'a;

/// Calls `blob` with each file and symbolic link below `tree`, in the tree's order, with its
/// path, which starts with `path`, until it returns `false`; returns whether it never did.
pub(super) fn walk(
    repo: &Repository,
    tree: &Tree<'_>,
    path: &mut Vec<u8>,
    blob: &mut OnBlob<'_>,
) -> Result<bool, Error> {
    let above = path.len();
    for entry in tree {
        path.extend_from_slice(entry.name_bytes());
        let go_on = match entry.kind() {
            Some(ObjectType::Tree) => {
                path.push(b'/');
                let id = object_id(entry.id())?;
                let below = present(repo.find_tree(entry.id()), &id, "read a tree")?;
                walk(repo, &below, path, blob)?
            }
            _ if entry.filemode() == GITLINK => true,
            _ => blob(path, &entry)?,
        };
        path.truncate(above);
        if !go_on {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Blobs of a repository that stays open.
pub(super) struct OpenRepository {
    repo: Repository,
}

impl OpenRepository {
    pub(super) fn new(place: &Place) -> Result<Self, Error> {
        Ok(Self { repo: open(place)? })
    }

    fn header(&self, id: Oid) -> Result<Option<(usize, ObjectType)>, Error> {
        let odb = self.repo.odb().map_err(failed("open the objects"))?;
        found(odb.read_header(id), "read an object")
    }
}

impl ReadBlobs for OpenRepository {
    fn read(&mut self, id: &ObjectId) -> Result<Blob, Error> {
        let raw = oid(id)?;
        let Some((size, kind)) = self.header(raw)? else {
            return Err(Error::MissingObject(id.clone()));
        };
        if kind != ObjectType::Blob {
            return Err(Error::UnexpectedOutput {
                program: "libgit2",
                command: "read a blob".to_owned(),
                detail: format!("{id} is a {kind}"),
            });
        }
        if size as u64 > MAX_TEXT_BLOB_BYTES {
            return Ok(Blob::Oversized { size: size as u64 });
        }
        let odb = self.repo.odb().map_err(failed("open the objects"))?;
        let object = present(odb.read(raw), id, "read a blob")?;
        Ok(Blob::Content(object.data().to_vec()))
    }

    fn is_alive(&self) -> bool {
        true
    }
}

impl SizeBlobs for OpenRepository {
    fn blob_sizes(&mut self, oids: &[&ObjectId]) -> Result<HashMap<ObjectId, u64>, Error> {
        let mut sizes = HashMap::with_capacity(oids.len());
        for &id in oids {
            if let Some((size, ObjectType::Blob)) = self.header(oid(id)?)? {
                sizes.insert(id.clone(), size as u64);
            }
        }
        Ok(sizes)
    }
}

/// Whether an error says that a name leads to no object rather than that reading failed.
pub(super) fn names_nothing(err: &git2::Error) -> bool {
    matches!(
        err.code(),
        ErrorCode::NotFound | ErrorCode::InvalidSpec | ErrorCode::Ambiguous | ErrorCode::Peel
    )
}
