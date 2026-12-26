//! Differences between two trees.

use std::collections::HashMap;

use git2::{Delta, DiffDelta, DiffFindOptions, DiffFormat, DiffOptions, Oid, Repository};

use super::objects::root_tree;
use super::{Libgit2, failed, object_id, open, refused};
use crate::error::Error;
use crate::git::diff_tree::FileMode;
use crate::git::operations::Place;
use crate::git::{ChangeStatus, DiffRenames, RawChange, RawSide, path_text};
use crate::ids::ObjectId;

/// How many files rename detection compares at most: fixed, or where the configuration sets
/// none, as git has it.
const RENAME_LIMIT: usize = 1000;

impl Libgit2 {
    pub(super) fn diff_tree_at(
        place: &Place,
        base: &ObjectId,
        head: &ObjectId,
        renames: DiffRenames,
    ) -> Result<Vec<RawChange>, Error> {
        changes(&open(place)?, base, head, rename_limit(place, renames)?)
    }

    pub(super) fn diff_trees_at(
        place: &Place,
        pairs: &[(&ObjectId, &ObjectId)],
        renames: DiffRenames,
        max_bytes: usize,
    ) -> Result<Option<Vec<Vec<RawChange>>>, Error> {
        let repo = open(place)?;
        let limit = rename_limit(place, renames)?;
        let mut bytes = 0;
        let mut batches = Vec::with_capacity(pairs.len());
        for &(base, head) in pairs {
            let changes = changes(&repo, base, head, limit)?;
            for change in &changes {
                let sides = [&change.old, &change.new].into_iter().flatten();
                bytes += sides
                    .map(|side| side.path.len() + side.oid.as_str().len())
                    .sum::<usize>();
            }
            if bytes > max_bytes {
                return Ok(None);
            }
            batches.push(changes);
        }
        Ok(Some(batches))
    }
}

/// How many files to compare to find renames, or `None` to find none.
fn rename_limit(place: &Place, renames: DiffRenames) -> Result<Option<usize>, Error> {
    match renames {
        DiffRenames::None => Ok(None),
        DiffRenames::Fixed => Ok(Some(RENAME_LIMIT)),
        DiffRenames::Configured => {
            let key = "diff.renamelimit";
            let set = match &place.clone {
                Some(clone) => clone.setting(key),
                None => Libgit2::config_value_at(place, key)?,
            };
            let limit = set
                .and_then(|limit| limit.parse().ok())
                .unwrap_or(RENAME_LIMIT);
            // Git takes zero for no limit.
            Ok(Some(if limit == 0 { usize::MAX } else { limit }))
        }
    }
}

fn changes(
    repo: &Repository,
    base: &ObjectId,
    head: &ObjectId,
    rename_limit: Option<usize>,
) -> Result<Vec<RawChange>, Error> {
    let what = "compare two trees";
    let (base, head) = (root_tree(repo, base)?, root_tree(repo, head)?);
    let mut options = DiffOptions::new();
    options.include_typechange(true);
    let mut diff = repo
        .diff_tree_to_tree(Some(&base), Some(&head), Some(&mut options))
        .map_err(failed(what))?;
    let mut similarities = HashMap::new();
    if let Some(limit) = rename_limit {
        // Git compares each deleted file with each added one or, beyond the limit squared, only
        // finds those moved as they are.
        let [deleted, added] = left_to_compare(&diff);
        let within = deleted.saturating_mul(added) <= limit.saturating_mul(limit);
        let mut find = DiffFindOptions::new();
        find.renames(true)
            .rename_threshold(50)
            .rename_limit(usize::MAX)
            .exact_match_only(!within);
        diff.find_similar(Some(&mut find)).map_err(failed(what))?;
        similarities = similarity_of_renames(&diff)?;
    }
    let mut changes = Vec::new();
    for delta in diff.deltas() {
        let similarity = delta
            .new_file()
            .path_bytes()
            .and_then(|path| similarities.get(path).copied());
        let sort = delta
            .new_file()
            .path_bytes()
            .or(delta.old_file().path_bytes());
        changes.push((
            sort.unwrap_or_default().to_vec(),
            change(&delta, similarity)?,
        ));
    }
    // In the order of the paths, as git lists them.
    changes.sort_by(|(one, _), (other, _)| one.cmp(other));
    Ok(changes.into_iter().map(|(_, change)| change).collect())
}

/// How many files are deleted and added in `diff` besides those moved as they are.
fn left_to_compare(diff: &git2::Diff<'_>) -> [usize; 2] {
    let mut deleted: HashMap<Oid, usize> = HashMap::new();
    for delta in diff.deltas() {
        if delta.status() == Delta::Deleted {
            *deleted.entry(delta.old_file().id()).or_default() += 1;
        }
    }
    let mut added = 0;
    for delta in diff.deltas() {
        if delta.status() == Delta::Added {
            match deleted.get_mut(&delta.new_file().id()) {
                Some(same) if *same > 0 => *same -= 1,
                _ => added += 1,
            }
        }
    }
    [deleted.values().sum(), added]
}

/// The similarity in percent of each renamed file, by its new path.
///
/// The bindings give no access to it, but a patch names it in its header.
fn similarity_of_renames(diff: &git2::Diff<'_>) -> Result<HashMap<Vec<u8>, u8>, Error> {
    let mut similarities = HashMap::new();
    if diff.deltas().all(|delta| delta.status() != Delta::Renamed) {
        return Ok(similarities);
    }
    diff.print(DiffFormat::PatchHeader, |delta, _, line| {
        if delta.status() == Delta::Renamed
            && let Some(path) = delta.new_file().path_bytes()
            && let Some(similarity) =
                String::from_utf8_lossy(line.content())
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("similarity index ")?
                            .strip_suffix('%')?
                            .parse()
                            .ok()
                    })
        {
            similarities.insert(path.to_vec(), similarity);
        }
        true
    })
    .map_err(failed("read how similar renamed files are"))?;
    Ok(similarities)
}

fn change(delta: &DiffDelta<'_>, similarity: Option<u8>) -> Result<RawChange, Error> {
    let side = |file: git2::DiffFile<'_>| -> Result<RawSide, Error> {
        Ok(RawSide {
            path: path_text(file.path_bytes().unwrap_or_default()),
            mode: FileMode::new(u32::from(file.mode())),
            oid: object_id(file.id())?,
        })
    };
    let (old, new) = (delta.old_file(), delta.new_file());
    let unexpected = |detail: String| refused("compare two trees", detail);
    let (old, new, status) = match delta.status() {
        Delta::Added => (None, Some(side(new)?), ChangeStatus::Added),
        Delta::Deleted => (Some(side(old)?), None, ChangeStatus::Deleted),
        Delta::Modified => (Some(side(old)?), Some(side(new)?), ChangeStatus::Modified),
        Delta::Typechange => (
            Some(side(old)?),
            Some(side(new)?),
            ChangeStatus::TypeChanged,
        ),
        Delta::Renamed => {
            let similarity =
                similarity.ok_or_else(|| unexpected("a rename without a similarity".to_owned()))?;
            let status = ChangeStatus::Renamed { similarity };
            (Some(side(old)?), Some(side(new)?), status)
        }
        other => return Err(unexpected(format!("a change of the kind {other:?}"))),
    };
    Ok(RawChange { old, new, status })
}
