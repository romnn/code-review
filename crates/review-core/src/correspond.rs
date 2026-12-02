//! Correspondence between the units of two revisions.
//!
//! Review state never moves by content alone.
//! A unit of the newer revision corresponds to a unit of the older one only when the older unit's
//! position maps onto it through line diffs of the two heads (for added lines) or the two bases
//! (for removed lines and insertion points).
//!
//! A file whose base entry and head entry (path, mode and object ID) are the same on both
//! revisions has the same diff on both, so its units correspond one to one, each to the unit with
//! the same evidence, and are **unchanged**.
//! This keeps even indistinguishable repeated edits reviewed when the same tree is committed, or
//! when a rebase touches only other files.
//!
//! Otherwise a correspondence is **unchanged**, the only kind that carries a mark, when all of
//! these hold:
//!
//! - the file mapping is unambiguous and the link is one-to-one (no merge, no split);
//! - the file's base entry is the same, or the chunk's base footprint has a unique unchanged
//!   anchor in the same file;
//! - the file's head mode is the same on both revisions, and so is its head path unless the newer
//!   revision renames the file, whose rename unit then reviews the path; for a file absent from
//!   both bases its whole head entry is the same, path included, so an added file never carries
//!   through a head-side rename;
//! - both sides of the change are byte-for-byte equal, and so are its context lines;
//! - the footprints map exactly on both sides, with an insertion point between unchanged
//!   anchors, or a complete JSON array element remains anchored at an edge of a shared gap;
//! - the unit is distinguishable: its change appears once in the file on both revisions, or its
//!   context lines tell it apart from every identical change.
//!
//! A file unit is unchanged only when its file's base entry is the same on both revisions, and so
//! are its head path and mode, or its whole head entry for a unit that asserts content (binary,
//! symlink, submodule and the like) or for a file absent from both bases.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::analysis::{
    Analysis, CONTEXT_LINES, Chunk, EntrySide, FileChange, FileUnit, LineRange, Unit, UnitKind,
};
use crate::error::Error;
use crate::git::{Blob, BlobReader, ChangeStatus, Repo};
use crate::ids::{ObjectId, UnitIndex};
use crate::syntax::Language;
use crate::text::{LineMap, split_lines};

/// The version of the correspondence format and algorithm.
///
/// Version 5 carries uniquely anchored text changes across edits to their base files.
pub const CORRESPONDENCE_FORMAT: u32 = 5;

/// Renames are ambiguous when more candidates than this would need comparing.
const MAX_RENAME_CANDIDATES: usize = 64;

/// How a unit of the newer revision relates to a unit of the older one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    /// The same change at a trusted position; review state carries over.
    Unchanged,
    /// The change differs; the unit is changed since reviewed and gets an interdiff.
    Changed,
    /// The change is equal but its position cannot be trusted, so it is reviewed again.
    Untrusted,
    /// A merge, split or ambiguous file mapping; review state and notes do not carry over.
    Ambiguous,
}

/// One link between a revision and its predecessor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// The unit in the older revision.
    pub older: UnitIndex,
    /// The unit in the newer revision.
    pub newer: UnitIndex,
    /// The kind of link.
    pub kind: LinkKind,
}

/// The links between a revision and its predecessor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Correspondence {
    /// The [`CORRESPONDENCE_FORMAT`] this was computed with.
    pub format: u32,
    /// The [`Analysis::digest`] of the older analysis, whose units the links' `older` index.
    pub older: String,
    /// The [`Analysis::digest`] of the newer analysis, whose units the links' `newer` index.
    pub newer: String,
    /// Every link, sorted by newer then older unit.
    pub links: Vec<Link>,
}

/// Where a path of one snapshot went in the next.
struct PathMap {
    renames: HashMap<String, String>,
    deleted: HashSet<String>,
    ambiguous: HashSet<String>,
}

/// A mapped path, and whether the rename that produced it was ambiguous.
struct MappedPath<'a> {
    path: &'a str,
    ambiguous: bool,
}

impl PathMap {
    fn identity() -> Self {
        Self {
            renames: HashMap::new(),
            deleted: HashSet::new(),
            ambiguous: HashSet::new(),
        }
    }

    fn map<'a>(&'a self, path: &'a str) -> Option<MappedPath<'a>> {
        if self.deleted.contains(path) {
            return None;
        }
        Some(MappedPath {
            path: self.renames.get(path).map_or(path, String::as_str),
            ambiguous: self.ambiguous.contains(path),
        })
    }
}

/// Reads and caches blob texts by object ID.
struct Texts {
    reader: BlobReader,
    cache: HashMap<ObjectId, Option<String>>,
}

impl Texts {
    fn get(&mut self, oid: &ObjectId) -> Result<Option<&str>, Error> {
        if !self.cache.contains_key(oid) {
            let text = match self.reader.read(oid)? {
                Blob::Content(bytes) => String::from_utf8(bytes).ok(),
                Blob::Oversized { .. } => None,
            };
            self.cache.insert(oid.clone(), text);
        }
        Ok(self.cache.get(oid).and_then(Option::as_deref))
    }
}

/// How a correspondence finds the files renamed between revisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Renames {
    /// Within a limit no configuration changes, so links computed again follow the renames
    /// they followed before.
    Fixed,
    /// As git's configuration has it, as versions before the archive found them.
    Configured,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rules {
    Current,
    BeforeArchive(Renames),
}

impl Rules {
    fn renames(self) -> Renames {
        match self {
            Self::Current => Renames::Fixed,
            Self::BeforeArchive(renames) => renames,
        }
    }
}

/// Computes the links from the units of `older` to the units of `newer`.
///
/// # Errors
///
/// Returns an error when git fails or a needed object is missing.
pub fn correspond(
    repo: &Repo,
    older: &Analysis,
    newer: &Analysis,
) -> Result<Correspondence, Error> {
    correspond_with(repo, older, newer, Rules::Current)
}

/// Computes links with the rules the reviewer saw before archives were introduced.
///
/// # Errors
///
/// Returns the errors of [`correspond`].
pub(crate) fn correspond_before_archive(
    repo: &Repo,
    older: &Analysis,
    newer: &Analysis,
    renames: Renames,
) -> Result<Correspondence, Error> {
    correspond_with(repo, older, newer, Rules::BeforeArchive(renames))
}

fn correspond_with(
    repo: &Repo,
    older: &Analysis,
    newer: &Analysis,
    rules: Rules,
) -> Result<Correspondence, Error> {
    let mut texts = Texts {
        reader: repo.blob_reader()?,
        cache: HashMap::new(),
    };
    let renames = rules.renames();
    let head_map = path_map(repo, &mut texts, &older.head, &newer.head, renames)?;
    let base_map = path_map(repo, &mut texts, &older.base, &newer.base, renames)?;
    let pairs = file_pairs(older, newer, &head_map, &base_map);

    // Candidate edges, each with the index of the file pair whose line maps produced it.
    let mut edges: BTreeMap<Edge, usize> = BTreeMap::new();
    // Edges between units of files that are the same on both revisions, with equal evidence.
    let mut identical: BTreeSet<Edge> = BTreeSet::new();
    let mut pair_maps = Vec::with_capacity(pairs.len());
    for (pair_index, pair) in pairs.iter().enumerate() {
        let (Some(older_file), Some(newer_file)) =
            (older.files.get(pair.older), newer.files.get(pair.newer))
        else {
            pair_maps.push(SideMaps::default());
            continue;
        };
        let maps = SideMaps {
            head: side_map(
                &mut texts,
                pair.head,
                older_file.new.as_ref(),
                newer_file.new.as_ref(),
            )?,
            base: side_map(
                &mut texts,
                pair.base,
                older_file.old.as_ref(),
                newer_file.old.as_ref(),
            )?,
        };
        let found = chunk_edges(older, older_file, newer, newer_file, &maps)
            .into_iter()
            .chain(file_unit_edges(older, older_file, newer, newer_file));
        for edge in found {
            edges.insert(edge, pair_index);
        }
        if !pair.ambiguous && same_file(older_file, newer_file) {
            for edge in identical_edges(older, older_file, newer, newer_file) {
                edges.insert(edge, pair_index);
                identical.insert(edge);
            }
        }
        pair_maps.push(maps);
    }

    // A unit paired with its identical counterpart has no other candidate: any other edge
    // touching it would only make it look like a merge or a split.
    let identical_older: HashSet<UnitIndex> = identical.iter().map(|edge| edge.older).collect();
    let identical_newer: HashSet<UnitIndex> = identical.iter().map(|edge| edge.newer).collect();
    edges.retain(|edge, _| {
        identical.contains(edge)
            || !(identical_older.contains(&edge.older) || identical_newer.contains(&edge.newer))
    });

    let mut predecessors: HashMap<UnitIndex, usize> = HashMap::new();
    let mut successors: HashMap<UnitIndex, usize> = HashMap::new();
    for edge in edges.keys() {
        *successors.entry(edge.older).or_default() += 1;
        *predecessors.entry(edge.newer).or_default() += 1;
    }
    let older_duplicates = Duplicates::new(older);
    let newer_duplicates = Duplicates::new(newer);
    let mut links: Vec<Link> = edges
        .iter()
        .map(|(edge, &pair_index)| {
            let one_to_one = predecessors.get(&edge.newer) == Some(&1)
                && successors.get(&edge.older) == Some(&1);
            let ambiguous_files = pairs.get(pair_index).is_none_or(|pair| pair.ambiguous);
            let kind = match pair_maps.get(pair_index) {
                _ if identical.contains(edge) => LinkKind::Unchanged,
                Some(maps) if one_to_one && !ambiguous_files => classify(
                    &Side {
                        analysis: older,
                        unit: edge.older,
                        duplicates: &older_duplicates,
                    },
                    &Side {
                        analysis: newer,
                        unit: edge.newer,
                        duplicates: &newer_duplicates,
                    },
                    maps,
                    rules,
                    &texts,
                ),
                _ => LinkKind::Ambiguous,
            };
            Link {
                older: edge.older,
                newer: edge.newer,
                kind,
            }
        })
        .collect();
    links.sort_by_key(|link| (link.newer, link.older));
    Ok(Correspondence {
        format: CORRESPONDENCE_FORMAT,
        older: older.digest.clone(),
        newer: newer.digest.clone(),
        links,
    })
}

/// Maps the paths of snapshot `from` to snapshot `to` through git's rename detection.
fn path_map(
    repo: &Repo,
    texts: &mut Texts,
    from: &ObjectId,
    to: &ObjectId,
    renames: Renames,
) -> Result<PathMap, Error> {
    let mut map = PathMap::identity();
    if from == to {
        return Ok(map);
    }
    let changes = match renames {
        Renames::Fixed => repo.diff_tree_fixed(from, to)?,
        Renames::Configured => repo.diff_tree(from, to)?,
    };
    let sources: Vec<_> = changes
        .iter()
        .filter(|change| {
            matches!(
                change.status,
                ChangeStatus::Deleted | ChangeStatus::Renamed { .. }
            )
        })
        .filter_map(|change| change.old.clone())
        .collect();
    let destinations: Vec<_> = changes
        .iter()
        .filter(|change| {
            matches!(
                change.status,
                ChangeStatus::Added | ChangeStatus::Renamed { .. }
            )
        })
        .filter_map(|change| change.new.clone())
        .collect();
    for change in &changes {
        match (&change.status, &change.old, &change.new) {
            (ChangeStatus::Deleted, Some(old), _) => {
                map.deleted.insert(old.path.clone());
            }
            (ChangeStatus::Renamed { similarity }, Some(old), Some(new)) => {
                map.renames.insert(old.path.clone(), new.path.clone());
                let ambiguous = if *similarity == 100 {
                    sources
                        .iter()
                        .any(|other| other.path != old.path && other.oid == old.oid)
                        || destinations
                            .iter()
                            .any(|other| other.path != new.path && other.oid == new.oid)
                } else {
                    inexact_rename_is_ambiguous(texts, old, new, &sources, &destinations)?
                };
                if ambiguous {
                    map.ambiguous.insert(old.path.clone());
                }
            }
            _ => {}
        }
    }
    Ok(map)
}

/// Decides whether another source or destination is at least as similar as the chosen pair.
///
/// The similarity is a line-multiset estimate rather than git's exact score, so ties and near
/// ties count as ambiguous, which only ever reopens more code.
fn inexact_rename_is_ambiguous(
    texts: &mut Texts,
    old: &crate::git::RawSide,
    new: &crate::git::RawSide,
    sources: &[crate::git::RawSide],
    destinations: &[crate::git::RawSide],
) -> Result<bool, Error> {
    if sources.len() + destinations.len() > MAX_RENAME_CANDIDATES {
        return Ok(true);
    }
    let Some(old_text) = texts.get(&old.oid)?.map(str::to_owned) else {
        return Ok(true);
    };
    let Some(new_text) = texts.get(&new.oid)?.map(str::to_owned) else {
        return Ok(true);
    };
    let chosen = similarity(&old_text, &new_text);
    for other in destinations.iter().filter(|other| other.path != new.path) {
        let Some(other_text) = texts.get(&other.oid)? else {
            continue;
        };
        if similarity(&old_text, other_text) >= chosen {
            return Ok(true);
        }
    }
    for other in sources.iter().filter(|other| other.path != old.path) {
        let Some(other_text) = texts.get(&other.oid)? else {
            continue;
        };
        if similarity(other_text, &new_text) >= chosen {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Returns the share of common lines, as per mille, between two texts.
fn similarity(left: &str, right: &str) -> usize {
    let mut counts: HashMap<&str, isize> = HashMap::new();
    for line in left.lines() {
        *counts.entry(line).or_default() += 1;
    }
    let mut common: usize = 0;
    for line in right.lines() {
        if let Some(count) = counts.get_mut(line)
            && *count > 0
        {
            *count -= 1;
            common += 1;
        }
    }
    let total = left.lines().count() + right.lines().count();
    (2000 * common).checked_div(total).unwrap_or(1000)
}

/// Which sides link an older file to a newer one.
#[derive(Debug, Clone, Default)]
struct FilePair {
    older: usize,
    newer: usize,
    head: bool,
    base: bool,
    ambiguous: bool,
}

fn file_pairs(
    older: &Analysis,
    newer: &Analysis,
    head_map: &PathMap,
    base_map: &PathMap,
) -> Vec<FilePair> {
    let by_new_path: HashMap<&str, usize> = newer
        .files
        .iter()
        .enumerate()
        .filter_map(|(index, file)| Some((file.new.as_ref()?.path.as_str(), index)))
        .collect();
    let by_old_path: HashMap<&str, usize> = newer
        .files
        .iter()
        .enumerate()
        .filter_map(|(index, file)| Some((file.old.as_ref()?.path.as_str(), index)))
        .collect();
    let mut pairs: BTreeMap<(usize, usize), FilePair> = BTreeMap::new();
    for (older_index, file) in older.files.iter().enumerate() {
        let sides = [
            (file.new.as_ref(), head_map, &by_new_path, true),
            (file.old.as_ref(), base_map, &by_old_path, false),
        ];
        for (side, map, index, is_head) in sides {
            let Some(mapped) = side.and_then(|side| map.map(&side.path)) else {
                continue;
            };
            let Some(&newer_index) = index.get(mapped.path) else {
                continue;
            };
            let pair = pairs
                .entry((older_index, newer_index))
                .or_insert_with(|| FilePair {
                    older: older_index,
                    newer: newer_index,
                    ..FilePair::default()
                });
            pair.ambiguous |= mapped.ambiguous;
            if is_head {
                pair.head = true;
            } else {
                pair.base = true;
            }
        }
    }
    pairs.into_values().collect()
}

/// Line maps between the head files and between the base files of a file pair.
#[derive(Debug, Clone, Default)]
struct SideMaps {
    head: Option<LineMap>,
    base: Option<LineMap>,
}

/// A candidate link between an older and a newer unit, ordered by older then newer unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Edge {
    older: UnitIndex,
    newer: UnitIndex,
}

fn side_map(
    texts: &mut Texts,
    linked: bool,
    older: Option<&crate::analysis::EntrySide>,
    newer: Option<&crate::analysis::EntrySide>,
) -> Result<Option<LineMap>, Error> {
    let (true, Some(older), Some(newer)) = (linked, older, newer) else {
        return Ok(None);
    };
    let Some(older_text) = texts.get(&older.oid)?.map(str::to_owned) else {
        return Ok(None);
    };
    if older.oid == newer.oid {
        return Ok(Some(LineMap::identity(split_lines(&older_text).len())));
    }
    let Some(newer_text) = texts.get(&newer.oid)? else {
        return Ok(None);
    };
    Ok(Some(LineMap::new(
        &split_lines(&older_text),
        &split_lines(newer_text),
    )))
}

/// A probe into the newer file: a mapped line or a mapped insertion point.
enum Probe {
    Line(usize),
    Gap(usize),
}

fn probes(map: &LineMap, range: LineRange) -> Vec<Probe> {
    if range.len == 0 {
        return map
            .gap_lenient(range.start)
            .map(Probe::Gap)
            .into_iter()
            .collect();
    }
    range
        .range()
        .filter_map(|line| map.line(line))
        .map(Probe::Line)
        .collect()
}

fn hits(probe: &Probe, range: LineRange) -> bool {
    match *probe {
        Probe::Line(line) => range.range().contains(&line),
        Probe::Gap(gap) if range.len == 0 => gap == range.start,
        Probe::Gap(gap) => range.start <= gap && gap <= range.end(),
    }
}

/// A chunk unit of a file.
struct ChunkRef<'a> {
    unit: UnitIndex,
    chunk: &'a Chunk,
}

fn chunk_units<'a>(
    analysis: &'a Analysis,
    file: &'a FileChange,
) -> impl Iterator<Item = ChunkRef<'a>> {
    file.units.iter().filter_map(|&unit| {
        Some(ChunkRef {
            unit,
            chunk: analysis.unit(unit)?.chunk()?,
        })
    })
}

/// Finds candidate links between the chunks of two paired files.
fn chunk_edges(
    older: &Analysis,
    older_file: &FileChange,
    newer: &Analysis,
    newer_file: &FileChange,
    maps: &SideMaps,
) -> BTreeSet<Edge> {
    let newer_chunks: Vec<ChunkRef<'_>> = chunk_units(newer, newer_file).collect();
    let mut edges = BTreeSet::new();
    for older_ref in chunk_units(older, older_file) {
        let sides = [
            (maps.head.as_ref(), older_ref.chunk.new, true),
            (maps.base.as_ref(), older_ref.chunk.old, false),
        ];
        for (map, range, is_head) in sides {
            let Some(map) = map else {
                continue;
            };
            for probe in probes(map, range) {
                let position = |chunk: &Chunk| if is_head { chunk.new } else { chunk.old };
                let first = newer_chunks.partition_point(|newer_ref| {
                    let target = position(newer_ref.chunk);
                    match probe {
                        Probe::Line(line) => target.end() <= line,
                        Probe::Gap(gap) => target.end() < gap,
                    }
                });
                for newer_ref in newer_chunks.get(first..).unwrap_or_default().iter().take(2) {
                    if hits(&probe, position(newer_ref.chunk)) {
                        edges.insert(Edge {
                            older: older_ref.unit,
                            newer: newer_ref.unit,
                        });
                    }
                }
            }
        }
    }
    edges
}

/// Pairs file units of the same kind in two paired files.
fn file_unit_edges(
    older: &Analysis,
    older_file: &FileChange,
    newer: &Analysis,
    newer_file: &FileChange,
) -> Vec<Edge> {
    let file_units = |analysis: &Analysis, file: &FileChange| -> Vec<FileUnitRef> {
        file.units
            .iter()
            .filter_map(|&unit| match analysis.unit(unit)?.kind {
                UnitKind::File(kind) => Some(FileUnitRef { unit, kind }),
                UnitKind::Chunk(_) => None,
            })
            .collect()
    };
    let newer_units = file_units(newer, newer_file);
    let mut edges = Vec::new();
    for older_unit in file_units(older, older_file) {
        for newer_unit in newer_units
            .iter()
            .filter(|newer_unit| newer_unit.kind == older_unit.kind)
        {
            edges.push(Edge {
                older: older_unit.unit,
                newer: newer_unit.unit,
            });
        }
    }
    edges
}

/// A file unit of a file.
struct FileUnitRef {
    unit: UnitIndex,
    kind: FileUnit,
}

/// Returns whether two entries are the same: the same path, mode and object, or both absent.
pub(crate) fn same_entry(older: Option<&EntrySide>, newer: Option<&EntrySide>) -> bool {
    match (older, newer) {
        (None, None) => true,
        (Some(older), Some(newer)) => {
            older.path == newer.path && older.mode == newer.mode && older.oid == newer.oid
        }
        _ => false,
    }
}

/// Returns whether a file's base entry and head entry are both the same on two revisions, so
/// its diff is too.
fn same_file(older: &FileChange, newer: &FileChange) -> bool {
    same_entry(older.old.as_ref(), newer.old.as_ref())
        && same_entry(older.new.as_ref(), newer.new.as_ref())
}

/// Pairs each unit of a file that is the same on both revisions with the unit of equal evidence.
///
/// Evidence includes the unit's line ranges, so even identical repeated edits pair with
/// themselves rather than with each other.
/// A digest that is not unique within its file pairs nothing and leaves the unit to the
/// positional rules.
fn identical_edges(
    older: &Analysis,
    older_file: &FileChange,
    newer: &Analysis,
    newer_file: &FileChange,
) -> Vec<Edge> {
    let digests = |analysis: &Analysis, file: &FileChange| -> HashMap<String, Option<UnitIndex>> {
        let mut digests: HashMap<String, Option<UnitIndex>> = HashMap::new();
        for &unit in &file.units {
            if let Some(digest) = analysis.evidence_digest(unit) {
                digests
                    .entry(digest)
                    .and_modify(|found| *found = None)
                    .or_insert(Some(unit));
            }
        }
        digests
    };
    let newer_digests = digests(newer, newer_file);
    digests(older, older_file)
        .into_iter()
        .filter_map(|(digest, older_unit)| {
            Some(Edge {
                older: older_unit?,
                newer: (*newer_digests.get(&digest)?)?,
            })
        })
        .collect()
}

/// A chunk's change within its file, optionally with its context digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ChangeKey<'a> {
    file: usize,
    removed: &'a str,
    added: &'a str,
    context: Option<&'a str>,
}

impl<'a> ChangeKey<'a> {
    fn new(unit: &Unit, chunk: &'a Chunk, with_context: bool) -> Self {
        Self {
            file: unit.file,
            removed: &chunk.removed,
            added: &chunk.added,
            context: with_context.then_some(chunk.context.as_str()),
        }
    }
}

/// Counts of identical changes per file, to decide whether a unit is distinguishable.
struct Duplicates<'a> {
    counts: HashMap<ChangeKey<'a>, usize>,
}

impl<'a> Duplicates<'a> {
    fn new(analysis: &'a Analysis) -> Self {
        let mut counts: HashMap<ChangeKey<'a>, usize> = HashMap::new();
        for unit in &analysis.units {
            if let Some(chunk) = unit.chunk() {
                for with_context in [false, true] {
                    *counts
                        .entry(ChangeKey::new(unit, chunk, with_context))
                        .or_default() += 1;
                }
            }
        }
        Self { counts }
    }

    /// Returns whether no other chunk in the file has the same change.
    fn unique(&self, unit: &Unit, chunk: &Chunk) -> bool {
        self.counts.get(&ChangeKey::new(unit, chunk, false)) == Some(&1)
    }

    /// Returns whether no other chunk in the file has the same change and context.
    fn unique_in_context(&self, unit: &Unit, chunk: &Chunk) -> bool {
        self.counts.get(&ChangeKey::new(unit, chunk, true)) == Some(&1)
    }
}

/// One end of a link, with what is needed to judge it.
struct Side<'a> {
    analysis: &'a Analysis,
    unit: UnitIndex,
    duplicates: &'a Duplicates<'a>,
}

fn classify(
    older: &Side<'_>,
    newer: &Side<'_>,
    maps: &SideMaps,
    rules: Rules,
    texts: &Texts,
) -> LinkKind {
    let (Some(older_unit), Some(newer_unit)) = (
        older.analysis.unit(older.unit),
        newer.analysis.unit(newer.unit),
    ) else {
        return LinkKind::Ambiguous;
    };
    let (Some(older_file), Some(newer_file)) = (
        older.analysis.file_of(older_unit),
        newer.analysis.file_of(newer_unit),
    ) else {
        return LinkKind::Ambiguous;
    };
    match (&older_unit.kind, &newer_unit.kind) {
        (UnitKind::Chunk(older_chunk), UnitKind::Chunk(newer_chunk)) => {
            if older_chunk.removed != newer_chunk.removed || older_chunk.added != newer_chunk.added
            {
                return LinkKind::Changed;
            }
            let base_unchanged = same_entry(older_file.old.as_ref(), newer_file.old.as_ref());
            let head_side = if base_unchanged {
                HeadSide::Mode
            } else {
                HeadSide::PathAndMode
            };
            if older_chunk.context != newer_chunk.context
                || !stable_head(older_file, newer_file, head_side)
            {
                return LinkKind::Untrusted;
            }
            let head_exact = exact(
                maps.head.as_ref(),
                older_file.new.is_some(),
                newer_file.new.is_some(),
                older_chunk.new,
                newer_chunk.new,
            );
            let distinguishable = (older.duplicates.unique(older_unit, older_chunk)
                && newer.duplicates.unique(newer_unit, newer_chunk))
                || (older.duplicates.unique_in_context(older_unit, older_chunk)
                    && newer.duplicates.unique_in_context(newer_unit, newer_chunk));
            if !head_exact || !distinguishable {
                return LinkKind::Untrusted;
            }
            let base_exact = if base_unchanged {
                exact(
                    maps.base.as_ref(),
                    older_file.old.is_some(),
                    newer_file.old.is_some(),
                    older_chunk.old,
                    newer_chunk.old,
                )
            } else {
                rules == Rules::Current
                    && same_base_path_and_mode(older_file, newer_file)
                    && replayed_base(
                        older_chunk,
                        newer_chunk,
                        older_file,
                        newer_file,
                        maps,
                        texts,
                    )
            };
            if base_exact {
                LinkKind::Unchanged
            } else {
                LinkKind::Untrusted
            }
        }
        (UnitKind::File(older_kind), UnitKind::File(newer_kind)) => {
            if older_kind == newer_kind && file_unit_stable(*older_kind, older_file, newer_file) {
                LinkKind::Unchanged
            } else {
                LinkKind::Changed
            }
        }
        _ => LinkKind::Ambiguous,
    }
}

fn same_base_path_and_mode(older: &FileChange, newer: &FileChange) -> bool {
    match (&older.old, &newer.old) {
        (Some(older), Some(newer)) => older.path == newer.path && older.mode == newer.mode,
        _ => false,
    }
}

fn replayed_base(
    older: &Chunk,
    newer: &Chunk,
    older_file: &FileChange,
    newer_file: &FileChange,
    maps: &SideMaps,
    texts: &Texts,
) -> bool {
    let Some(base) = &maps.base else {
        return false;
    };
    let before = |start: usize| start.saturating_sub(CONTEXT_LINES)..start;
    let after = |end: usize| end..end.saturating_add(CONTEXT_LINES);
    if exact(Some(base), true, true, older.old, newer.old) {
        let context = |range: LineRange| before(range.start).start..after(range.end()).end;
        return base.anchored(context(older.old), context(newer.old))
            && (older.old.len != 0 || base.anchored_gap(older.old.start));
    }

    // At a shared gap, only a complete array element can carry.
    // An attribute may instead attach to an upstream item that starts with the same lines.
    let (Some(span), Some(head)) = (base.gap_span(older.old.start), &maps.head) else {
        return false;
    };
    older.old.len == 0
        && newer.old.len == 0
        && head.has_unique_line(&older.new.range())
        && ((span.start == newer.old.start
            && base.anchored(before(older.old.start), before(newer.old.start)))
            || (span.end == newer.old.start
                && base.anchored(after(older.old.start), after(newer.old.start))))
        && same_json_array(older, newer, older_file, newer_file, head, texts)
}

fn same_json_array(
    older: &Chunk,
    newer: &Chunk,
    older_file: &FileChange,
    newer_file: &FileChange,
    head: &LineMap,
    texts: &Texts,
) -> bool {
    if older_file.language != Some(Language::Json) || newer_file.language != Some(Language::Json) {
        return false;
    }
    let array = |chunk: &Chunk, file: &FileChange| {
        let entry = file.new.as_ref()?;
        json_array_of_insertion(texts.cache.get(&entry.oid)?.as_deref()?, chunk)
    };
    match (array(older, older_file), array(newer, newer_file)) {
        (Some(older), Some(newer)) => {
            head.has_unique_line(&(older.row..older.row + 1))
                && head.line(older.row) == Some(newer.row)
                && older.column == newer.column
        }
        _ => false,
    }
}

/// Finds the array of an insertion that consists of one full value followed by its comma.
fn json_array_of_insertion(text: &str, chunk: &Chunk) -> Option<tree_sitter::Point> {
    let first_line = text
        .split_inclusive('\n')
        .take(chunk.new.start)
        .map(str::len)
        .sum::<usize>();
    let inserted = chunk.added.trim_start();
    let value = inserted.trim_end().strip_suffix(',')?.trim_end();
    let start = first_line + chunk.added.len() - inserted.len();
    let end = start + value.len();
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&Language::Json.grammar()).ok()?;
    let tree = parser.parse(text, None)?;
    let root = tree.root_node();
    let node = root.named_descendant_for_byte_range(start, end)?;
    let parent = node.parent()?;
    let comma = node.next_sibling()?;
    (!root.has_error()
        && !node.is_extra()
        && node.byte_range() == (start..end)
        && parent.kind() == "array"
        && comma.kind() == ","
        && comma.end_byte() == start + inserted.trim_end().len())
    .then(|| parent.start_position())
}

/// Decides whether a footprint maps exactly onto another; a side absent on both revisions
/// (an added or deleted file) agrees trivially.
fn exact(
    map: Option<&LineMap>,
    older_has: bool,
    newer_has: bool,
    older: LineRange,
    newer: LineRange,
) -> bool {
    match (older_has, newer_has) {
        (false, false) => true,
        (true, true) => {
            let Some(map) = map else {
                return false;
            };
            let mapped: Option<Range<usize>> = if older.len == 0 {
                map.gap_exact(older.start).map(|gap| gap..gap)
            } else {
                map.range_exact(&older.range())
            };
            mapped == Some(newer.range())
        }
        _ => false,
    }
}

/// What of a file's head entry must be the same on both revisions for a unit to carry, when the
/// file has a base entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadSide {
    /// The mode, and the path unless the newer revision renames the file: a chunk carries
    /// into a rename, whose own unit reviews the new path, but never out of one, which would
    /// leave the path change unreviewed.
    Mode,
    /// The path and the mode, which a file unit asserts.
    PathAndMode,
    /// The whole entry, whose content a file unit without chunks asserts.
    Entry,
}

/// Decides whether the head entries agree on the parts that the unit reviews.
///
/// A file absent from both bases (added on both revisions) must keep its whole head entry,
/// path included, since its one chunk is the whole file: a head-side rename of it could pair
/// two files that were only ever added with the same content.
fn stable_head(older: &FileChange, newer: &FileChange, head: HeadSide) -> bool {
    if older.old.is_none() || head == HeadSide::Entry {
        return same_entry(older.new.as_ref(), newer.new.as_ref());
    }
    match (&older.new, &newer.new) {
        (None, None) => true,
        (Some(older_new), Some(newer_new)) => {
            let renamed = newer
                .old
                .as_ref()
                .is_some_and(|newer_old| newer_old.path != newer_new.path);
            older_new.mode == newer_new.mode
                && (older_new.path == newer_new.path || (head == HeadSide::Mode && renamed))
        }
        _ => false,
    }
}

/// Decides whether a file unit's file stayed put, so the unit asserts the same on both revisions.
///
/// A rename, a mode change or an empty file does not assert the head content, which the file's
/// chunks review; every other file unit has no chunks and asserts its whole head entry.
fn file_unit_stable(kind: FileUnit, older: &FileChange, newer: &FileChange) -> bool {
    let head = match kind {
        FileUnit::Rename | FileUnit::Mode | FileUnit::EmptyAdded | FileUnit::EmptyDeleted => {
            HeadSide::PathAndMode
        }
        FileUnit::Type
        | FileUnit::Submodule
        | FileUnit::Symlink
        | FileUnit::Binary
        | FileUnit::Oversized
        | FileUnit::NotUtf8
        | FileUnit::Other => HeadSide::Entry,
    };
    same_entry(older.old.as_ref(), newer.old.as_ref()) && stable_head(older, newer, head)
}
