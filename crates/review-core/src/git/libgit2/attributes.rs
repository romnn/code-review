//! Attributes as a commit's `.gitattributes` files set them.

use std::path::Path;

use git2::{AttrCheckFlags, AttrValue, Index, Repository};

use super::objects::root_tree;
use super::{Libgit2, failed, open};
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

/// The repository at `place` with the files of `commit` for its index, in memory: libgit2 looks
/// attributes up in an index, and not in a commit.
pub(super) fn with_index_of(place: &Place, commit: &ObjectId) -> Result<Repository, Error> {
    let what = "look up attributes";
    let repo = open(place)?;
    let mut index = Index::new().map_err(failed(what))?;
    index
        .read_tree(&root_tree(&repo, commit)?)
        .map_err(failed(what))?;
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
