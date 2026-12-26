//! Attributes as a commit's `.gitattributes` files set them.

use std::path::Path;

use git2::{AttrCheckFlags, AttrValue, Index, Repository};

use super::objects::root_tree;
use super::{Libgit2, failed, object_id, open, present, refused};
use crate::error::Error;
use crate::git::operations::{AttributeValue, PathAttribute, Place};
use crate::ids::ObjectId;

impl Libgit2 {
    pub(super) fn attributes_at(
        place: &Place,
        commit: &ObjectId,
        paths: &[&str],
        names: &[&str],
    ) -> Result<Vec<PathAttribute>, Error> {
        let repo = with_index_of(place, commit)?;
        let mut attributes = Vec::with_capacity(paths.len() * names.len());
        for &path in paths {
            for &name in names {
                attributes.push(PathAttribute {
                    path: path.to_owned(),
                    name: name.to_owned(),
                    value: attribute(&repo, path.as_ref(), name, AttrCheckFlags::INDEX_ONLY)?,
                });
            }
        }
        Ok(attributes)
    }
}

/// The name of the files that hold attributes.
pub(super) const ATTRIBUTES: &[u8] = b".gitattributes";

/// Refuses attributes, the `text` of `file`, with a pattern in quotes, which libgit2 takes for
/// another one: a change could count as none, or as one of a generated file.
pub(super) fn refuse_quotes(text: &[u8], file: &str) -> Result<(), Error> {
    let mut lines = text.split(|&byte| byte == b'\n');
    if lines.any(|line| line.trim_ascii_start().starts_with(b"\"")) {
        let why = format!("libgit2 does not know the pattern in quotes in {file}");
        return Err(refused("look up attributes", why));
    }
    Ok(())
}

/// The repository at `place` with the files of `commit` for its index, in memory: libgit2 looks
/// attributes up in an index, and not in a commit.
pub(super) fn with_index_of(place: &Place, commit: &ObjectId) -> Result<Repository, Error> {
    let what = "look up attributes";
    let repo = open(place)?;
    let mut index = Index::new().map_err(failed(what))?;
    index
        .read_tree(&root_tree(&repo, commit)?)
        .map_err(failed(what))?;
    for entry in index.iter() {
        if entry.path == ATTRIBUTES || entry.path.ends_with(b"/.gitattributes") {
            let id = object_id(entry.id)?;
            let blob = present(repo.find_blob(entry.id), &id, what)?;
            refuse_quotes(blob.content(), &String::from_utf8_lossy(&entry.path))?;
        }
    }
    repo.set_index(&mut index).map_err(failed(what))?;
    Ok(repo)
}

/// The value of the attribute `name` of `path`, looked up where `flags` say.
pub(super) fn attribute(
    repo: &Repository,
    path: &Path,
    name: &str,
    flags: AttrCheckFlags,
) -> Result<AttributeValue, Error> {
    let value = repo
        .get_attr_bytes(path, name, flags)
        .map_err(failed("look up attributes"))?;
    Ok(match AttrValue::from_bytes(value) {
        AttrValue::True => AttributeValue::Set,
        AttrValue::False => AttributeValue::Unset,
        AttrValue::Unspecified => AttributeValue::Unspecified,
        AttrValue::String(text) => AttributeValue::Text(text.to_owned()),
        AttrValue::Bytes(bytes) => {
            AttributeValue::Text(String::from_utf8_lossy(bytes).into_owned())
        }
    })
}
