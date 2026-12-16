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
//! Otherwise a correspondence is **unchanged**, the only kind that carries a mark besides a
//! piece, when all of these hold:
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
//!   context lines tell it apart from every identical change;
//! - in a language with a syntax tree, its head lines, and its base lines where the base file
//!   changed, are placed alike: the syntax outside them, which does not travel with them, is the
//!   same where they stand (see [`Pair`]).
//!
//! A file unit is unchanged only when its file's base entry is the same on both revisions, and so
//! are its head path and mode, or its whole head entry for a unit that asserts content (binary,
//! symlink, submodule and the like) or for a file absent from both bases.
//!
//! Where the newer head is the older one with items inserted in one place, the code around them
//! where it was (see [`Insertion`]), and nothing else about the file changed, a chunk whose head
//! lines are the insertion's image of the older ones needs no context, line map or placement key
//! of its own: the inserted lines may fall in its context, and the proof places its lines.
//!
//! A split carries its older unit's mark to the successors that are **pieces** of it: one whose
//! lines from the first successor to the last are its own with nothing but formatting changed,
//! where it was reviewed, or whose file only had items inserted, its successors cutting its base
//! lines into ordered runs, gives the mark to each successor that is the same change of a run of
//! its base lines at the same place, its head lines placed alike, which the insertion proof
//! shows itself.
//!
//! A one-to-one link whose change differs is changed, or reformatted, only where its head lines
//! are placed alike too, and untrusted otherwise, so a change since review never shows as a
//! delta on top of code that moved.
//! Placement says nothing about owners inside a unit: a whole new file has no syntax outside it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::analysis::build::{CHUNK_PROOF_BUDGET, line_bytes, same_words};
use crate::analysis::{
    Analysis, CONTEXT_LINES, Chunk, Diff, EntrySide, FileChange, FileUnit, LineRange, Proof, Unit,
    UnitKind,
};
use crate::error::Error;
use crate::git::{Blob, ChangeStatus, GitSession, LazyBlobReader, Repo};
use crate::ids::{ObjectId, UnitIndex};
use crate::markdown;
use crate::syntax::{self, Insertion, Language, Pair, Spliced, takes_insertions};
use crate::text::{LineMap, split_lines};

/// The version of the correspondence format and algorithm.
///
/// Version 5 carries uniquely anchored text changes across edits to their base files, version
/// 6 no longer takes a chunk that only touches an insertion point for a candidate, and version
/// 7 carries Markdown list items appended where upstream appended items too. Version 12 links a
/// change that only rewraps comments since the older revision reformatted.
/// Version 13 links a chunk unchanged, a piece, reformatted or changed only where it is placed
/// alike, and untrusted where code moved into another construct with its context.
/// Version 14 carries the pieces of a split and the units beside it across items inserted in
/// one place, the code around them where it was.
pub const CORRESPONDENCE_FORMAT: u32 = 14;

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
    /// The change's position cannot be trusted, so it is reviewed again whole: an equal change
    /// whose surroundings differ, or any change not placed alike.
    Untrusted,
    /// A merge, split or ambiguous file mapping; review state and notes do not carry over.
    Ambiguous,
    /// A piece of a change that a later edit split, the same as its part of the older unit at a
    /// trusted position: review state carries over to it, but it is not the whole older unit,
    /// so nothing that follows a whole unit follows it.
    Piece,
    /// The older unit, or its part where a later edit split it, at a trusted position, its change
    /// differing from the older one only in formatting by the formatting proof: changed, as a
    /// [`Changed`](Self::Changed) link is, and counted as reviewed where formatting-only changes
    /// are approved automatically.
    Reformatted,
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

/// Caches decoded blob texts by object ID, reading uncached blobs on demand through a shared
/// [`LazyBlobReader`].
#[derive(Default)]
struct Texts {
    cache: HashMap<ObjectId, Option<String>>,
}

impl Texts {
    fn get(&mut self, blobs: &mut LazyBlobReader, oid: &ObjectId) -> Result<Option<&str>, Error> {
        if !self.cache.contains_key(oid) {
            let text = match blobs.read(oid)? {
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
    let mut git = GitSession::new(repo);
    correspond_in(&mut git, older, newer)
}

/// Computes the links from `older` to `newer` using `git`'s shared lazy blob reader and any
/// prefetched diff window.
///
/// # Errors
///
/// Returns the errors of [`correspond`].
pub(crate) fn correspond_in(
    git: &mut GitSession,
    older: &Analysis,
    newer: &Analysis,
) -> Result<Correspondence, Error> {
    correspond_with(git, older, newer, Rules::Current, true)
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
    let mut git = GitSession::new(repo);
    correspond_with(&mut git, older, newer, Rules::BeforeArchive(renames), true)
}

fn correspond_with(
    git: &mut GitSession,
    older: &Analysis,
    newer: &Analysis,
    rules: Rules,
    allow_fast_path: bool,
) -> Result<Correspondence, Error> {
    let links = links_with(git, older.diff(), newer.diff(), rules, allow_fast_path)?;
    Ok(Correspondence {
        format: CORRESPONDENCE_FORMAT,
        older: older.digest.clone(),
        newer: newer.digest.clone(),
        links,
    })
}

pub(crate) fn correspond_diffs(
    git: &mut GitSession,
    older: Diff<'_>,
    newer: Diff<'_>,
) -> Result<Vec<Link>, Error> {
    links_with(git, older, newer, Rules::Current, true)
}

/// A unit of one revision to prove against a unit of an earlier one, which the reviewer marked
/// whole.
pub(crate) struct Reformatting<'a> {
    /// The earlier revision.
    pub marked: Diff<'a>,
    /// The unit the reviewer marked there.
    pub marked_unit: UnitIndex,
    /// The unit of the later revision.
    pub unit: UnitIndex,
}

/// What a proof of a unit against the one its reviewer marked compares: the marked head lines
/// the unit's head lines take the place of, in the two files.
struct Endpoints<'o, 'n> {
    marked_file: &'o FileChange,
    marked: Range<usize>,
    file: &'n FileChange,
    lines: Range<usize>,
}

/// Whether each of `units` of `current` differs from the unit its reviewer marked only in
/// formatting, by evidence between the two revisions alone: the same base file and head path
/// and mode, the base lines the marked change replaced or a run of them where it pairs base and
/// head lines one for one, and the two-way splice proof between the two heads. The proofs share
/// the heads they parse and one budget, in order, and read a file's heads as they come to it.
///
/// A [`Reformatted`](LinkKind::Reformatted) link proves only what its two revisions show; what
/// lies around the change since can make the formatting matter, so the reviewed revision must
/// take part in the proof.
///
/// # Errors
///
/// Returns an error when a head's text cannot be read.
pub(crate) fn reformatted_since(
    git: &mut GitSession,
    current: Diff<'_>,
    units: &[Reformatting<'_>],
) -> Result<Vec<Proof>, Error> {
    // The texts of the current file the units come to in order: its head and the marked heads
    // its units are proven against. Reading pays from an allowance as large as the budget, so
    // the batch reads and keeps no more than that and one blob, whatever order the marks come
    // in. Its head is read first: no proof against it costs less than its length, so nothing more
    // is read when the budget cannot pay that.
    let mut texts = Texts::default();
    let mut file = None;
    let mut allowance = CHUNK_PROOF_BUDGET;
    let mut proofs = Proofs::new();
    let mut proven = Vec::with_capacity(units.len());
    for unit in units {
        let found = endpoints(unit.marked, unit.marked_unit, current, unit.unit);
        let Some((found, head, marked)) = found.and_then(|found| {
            let (head, marked) = (found.file.new.as_ref()?, found.marked_file.new.as_ref()?);
            Some((found, head, marked))
        }) else {
            proven.push(Proof::Unproven);
            continue;
        };
        if file.as_ref() != Some(&head.oid) {
            texts = Texts::default();
            file = Some(head.oid.clone());
        }
        let mut read = |texts: &mut Texts, oid: &ObjectId| -> Result<Option<usize>, Error> {
            if !texts.cache.contains_key(oid) && (allowance == 0 || proofs.formatting.budget == 0) {
                return Ok(None);
            }
            let fresh = !texts.cache.contains_key(oid);
            let len = texts.get(git.blobs(), oid)?.map(str::len);
            if fresh {
                allowance = allowance.saturating_sub(len.unwrap_or(0));
            }
            Ok(len)
        };
        let affordable = read(&mut texts, &head.oid)?
            .is_some_and(|len| len <= proofs.formatting.budget)
            && read(&mut texts, &marked.oid)?.is_some();
        proven.push(if affordable {
            proofs.reformatted(
                &texts,
                found.marked_file,
                found.marked,
                found.file,
                found.lines,
            )
        } else {
            Proof::Unproven
        });
    }
    Ok(proven)
}

/// What a proof of unit `unit` of `current` against unit `marked_unit` of `marked` compares, when
/// their files have the same base and head path and mode, and the unit's base lines are the
/// marked change's or, where it pairs base and head lines one for one, a run of them.
fn endpoints<'o, 'n>(
    marked: Diff<'o>,
    marked_unit: UnitIndex,
    current: Diff<'n>,
    unit: UnitIndex,
) -> Option<Endpoints<'o, 'n>> {
    let (reviewed_unit, current_unit) = (marked.unit(marked_unit)?, current.unit(unit)?);
    let (marked_file, file) = (
        marked.file_of(reviewed_unit)?,
        current.file_of(current_unit)?,
    );
    let (reviewed, changed) = (reviewed_unit.chunk()?, current_unit.chunk()?);
    let same_head = marked_file
        .new
        .as_ref()
        .zip(file.new.as_ref())
        .is_some_and(|(older, newer)| older.path == newer.path && older.mode == newer.mode);
    if !same_head || !same_entry(marked_file.old.as_ref(), file.old.as_ref()) {
        return None;
    }
    let marked_lines = if changed.old == reviewed.old {
        reviewed.new.range()
    } else {
        let start = changed.old.start.checked_sub(reviewed.old.start)?;
        let one_for_one =
            split_lines(&reviewed.removed).len() == split_lines(&reviewed.added).len();
        if !one_for_one || changed.old.len == 0 || start + changed.old.len > reviewed.old.len {
            return None;
        }
        let start = reviewed.new.start + start;
        start..start + changed.old.len
    };
    Some(Endpoints {
        marked_file,
        marked: marked_lines,
        file,
        lines: changed.new.range(),
    })
}

fn links_with(
    git: &mut GitSession,
    older: Diff<'_>,
    newer: Diff<'_>,
    rules: Rules,
    allow_fast_path: bool,
) -> Result<Vec<Link>, Error> {
    let renames = rules.renames();
    let mut texts = Texts::default();
    let head_map = path_map(git, older.head, newer.head, &mut texts, renames)?;
    let base_map = path_map(git, older.base, newer.base, &mut texts, renames)?;
    let pairs = file_pairs(older, newer, &head_map, &base_map);

    let mut edges = CandidateEdges::new(rules, allow_fast_path);
    let mut pair_maps = Vec::with_capacity(pairs.len());
    for (pair_index, pair) in pairs.iter().enumerate() {
        let maps = edges.collect_pair(older, newer, pair, pair_index, git.blobs(), &mut texts)?;
        pair_maps.push(maps);
    }
    let CandidateEdges {
        mut edges,
        identical,
        ..
    } = edges;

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
    let mut older_duplicates = Duplicates::new(older);
    let mut newer_duplicates = Duplicates::new(newer);
    let mut proofs = Proofs::new();
    let mut placements = Placements::new(&texts);
    let splits = if rules == Rules::Current {
        splits(
            older,
            newer,
            &edges,
            &successors,
            &pair_maps,
            &mut proofs,
            &mut placements,
        )
    } else {
        HashMap::new()
    };
    let mut links: Vec<Link> = edges
        .iter()
        .map(|(edge, &pair_index)| {
            let alone = predecessors.get(&edge.newer) == Some(&1);
            let one_to_one = alone && successors.get(&edge.older) == Some(&1);
            let split = alone && successors.get(&edge.older).is_some_and(|&count| count > 1);
            let ambiguous_files = pairs.get(pair_index).is_none_or(|pair| pair.ambiguous);
            let mut older_side = Side {
                analysis: older,
                unit: edge.older,
                duplicates: &mut older_duplicates,
            };
            let mut newer_side = Side {
                analysis: newer,
                unit: edge.newer,
                duplicates: &mut newer_duplicates,
            };
            let kind = match pair_maps.get(pair_index) {
                _ if identical.contains(edge) => LinkKind::Unchanged,
                Some(maps) if one_to_one && !ambiguous_files => classify(
                    &mut older_side,
                    &mut newer_side,
                    maps,
                    rules,
                    &mut proofs,
                    &texts,
                    &mut placements,
                ),
                Some(maps) if split && !ambiguous_files => match splits.get(&edge.older) {
                    Some(whole) => split_link(
                        whole,
                        &mut older_side,
                        &mut newer_side,
                        maps,
                        &mut proofs,
                        &texts,
                        &mut placements,
                    ),
                    None => LinkKind::Ambiguous,
                },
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
    Ok(links)
}

/// Candidate edges collected across file pairs before filtering.
struct CandidateEdges {
    /// Candidate edges, each with the index of the file pair whose line maps produced it.
    edges: BTreeMap<Edge, usize>,
    /// Edges between units of files that are the same on both revisions, with equal evidence.
    identical: BTreeSet<Edge>,
    rules: Rules,
    allow_fast_path: bool,
}

impl CandidateEdges {
    fn new(rules: Rules, allow_fast_path: bool) -> Self {
        Self {
            edges: BTreeMap::new(),
            identical: BTreeSet::new(),
            rules,
            allow_fast_path,
        }
    }

    /// Collects candidate edges for one paired file, skipping blob reads and line maps when
    /// `allow_fast_path` holds and an unambiguous same-entry file pairs every unit on both sides
    /// by unique evidence.
    fn collect_pair(
        &mut self,
        older: Diff<'_>,
        newer: Diff<'_>,
        pair: &FilePair,
        pair_index: usize,
        blobs: &mut LazyBlobReader,
        texts: &mut Texts,
    ) -> Result<SideMaps, Error> {
        let (Some(older_file), Some(newer_file)) =
            (older.files.get(pair.older), newer.files.get(pair.newer))
        else {
            return Ok(SideMaps::default());
        };
        let same_unambiguous = !pair.ambiguous && same_file(older_file, newer_file);
        let ident = if same_unambiguous {
            identical_edges(older, older_file, newer, newer_file)
        } else {
            Vec::new()
        };
        // When every unit on both sides is covered by unique identical evidence, `edges.retain`
        // discards any other edge touching those units anyway, so line maps and blob reads for
        // this file are unneeded.
        if self.allow_fast_path
            && same_unambiguous
            && ident.len() == older_file.units.len()
            && ident.len() == newer_file.units.len()
        {
            for edge in ident {
                self.edges.insert(edge, pair_index);
                self.identical.insert(edge);
            }
            return Ok(SideMaps::default());
        }
        let maps = SideMaps {
            head: side_map(
                blobs,
                texts,
                pair.head,
                older_file.new.as_ref(),
                newer_file.new.as_ref(),
            )?,
            base: side_map(
                blobs,
                texts,
                pair.base,
                older_file.old.as_ref(),
                newer_file.old.as_ref(),
            )?,
        };
        let found = chunk_edges(older, older_file, newer, newer_file, &maps, self.rules)
            .into_iter()
            .chain(file_unit_edges(older, older_file, newer, newer_file));
        for edge in found {
            self.edges.insert(edge, pair_index);
        }
        for edge in ident {
            self.edges.insert(edge, pair_index);
            self.identical.insert(edge);
        }
        Ok(maps)
    }
}

/// Maps the paths of one snapshot to the next, releasing the raw cross-revision diff before
/// returning so head and base diffs are never held simultaneously.
fn path_map(
    git: &mut GitSession,
    from: &ObjectId,
    to: &ObjectId,
    texts: &mut Texts,
    renames: Renames,
) -> Result<PathMap, Error> {
    if from == to {
        return Ok(PathMap::identity());
    }
    let changes = match renames {
        Renames::Fixed => git.diff_tree_fixed(from, to)?,
        Renames::Configured => git.diff_tree(from, to)?,
    };
    let mut map = PathMap::identity();
    if changes.is_empty() {
        return Ok(map);
    }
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
                    inexact_rename_is_ambiguous(
                        git.blobs(),
                        texts,
                        old,
                        new,
                        &sources,
                        &destinations,
                    )?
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
    blobs: &mut LazyBlobReader,
    texts: &mut Texts,
    old: &crate::git::RawSide,
    new: &crate::git::RawSide,
    sources: &[crate::git::RawSide],
    destinations: &[crate::git::RawSide],
) -> Result<bool, Error> {
    if sources.len() + destinations.len() > MAX_RENAME_CANDIDATES {
        return Ok(true);
    }
    let Some(old_text) = texts.get(blobs, &old.oid)?.map(str::to_owned) else {
        return Ok(true);
    };
    let Some(new_text) = texts.get(blobs, &new.oid)?.map(str::to_owned) else {
        return Ok(true);
    };
    let chosen = similarity(&old_text, &new_text);
    for other in destinations.iter().filter(|other| other.path != new.path) {
        let Some(other_text) = texts.get(blobs, &other.oid)? else {
            continue;
        };
        if similarity(&old_text, other_text) >= chosen {
            return Ok(true);
        }
    }
    for other in sources.iter().filter(|other| other.path != old.path) {
        let Some(other_text) = texts.get(blobs, &other.oid)? else {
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
    older: Diff<'_>,
    newer: Diff<'_>,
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
    blobs: &mut LazyBlobReader,
    texts: &mut Texts,
    linked: bool,
    older: Option<&crate::analysis::EntrySide>,
    newer: Option<&crate::analysis::EntrySide>,
) -> Result<Option<LineMap>, Error> {
    let (true, Some(older), Some(newer)) = (linked, older, newer) else {
        return Ok(None);
    };
    let Some(older_text) = texts.get(blobs, &older.oid)?.map(str::to_owned) else {
        return Ok(None);
    };
    if older.oid == newer.oid {
        return Ok(Some(LineMap::identity(split_lines(&older_text).len())));
    }
    let Some(newer_text) = texts.get(blobs, &newer.oid)? else {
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

/// Whether a probe lands in a chunk's footprint.
///
/// A gap lands in a chunk only strictly inside its lines: a neighbor of the same hunk ends or
/// starts at the gap of an insertion or deletion beside it, and touching it proves no overlap.
/// The versions before the archive took a touching chunk for a candidate too.
fn hits(probe: &Probe, range: LineRange, rules: Rules) -> bool {
    match *probe {
        Probe::Line(line) => range.range().contains(&line),
        Probe::Gap(gap) if range.len == 0 => gap == range.start,
        Probe::Gap(gap) if rules == Rules::Current => range.start < gap && gap < range.end(),
        Probe::Gap(gap) => range.start <= gap && gap <= range.end(),
    }
}

/// A chunk unit of a file.
struct ChunkRef<'a> {
    unit: UnitIndex,
    chunk: &'a Chunk,
}

fn chunk_units<'a>(analysis: Diff<'a>, file: &'a FileChange) -> impl Iterator<Item = ChunkRef<'a>> {
    file.units.iter().filter_map(move |&unit| {
        Some(ChunkRef {
            unit,
            chunk: analysis.unit(unit)?.chunk()?,
        })
    })
}

/// Finds candidate links between the chunks of two paired files.
fn chunk_edges(
    older: Diff<'_>,
    older_file: &FileChange,
    newer: Diff<'_>,
    newer_file: &FileChange,
    maps: &SideMaps,
    rules: Rules,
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
                    if hits(&probe, position(newer_ref.chunk), rules) {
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
    older: Diff<'_>,
    older_file: &FileChange,
    newer: Diff<'_>,
    newer_file: &FileChange,
) -> Vec<Edge> {
    let file_units = |analysis: Diff<'_>, file: &FileChange| -> Vec<FileUnitRef> {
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

/// Borrowed change-part evidence of one unit, equal iff the serialized evidence matches when
/// both files already have identical `old` and `new` [`EntrySide`]s.
#[derive(PartialEq, Eq, Hash)]
enum UnitEvidence<'a> {
    Chunk {
        old: LineRange,
        new: LineRange,
        removed: &'a str,
        added: &'a str,
    },
    File(FileUnit),
}

fn unit_evidence(unit: &Unit) -> UnitEvidence<'_> {
    match &unit.kind {
        UnitKind::Chunk(chunk) => UnitEvidence::Chunk {
            old: chunk.old,
            new: chunk.new,
            removed: &chunk.removed,
            added: &chunk.added,
        },
        UnitKind::File(kind) => UnitEvidence::File(*kind),
    }
}

/// Maps each unique unit evidence in `file` to its unit index, marking duplicates as `None`.
fn evidence_table<'a>(
    analysis: Diff<'a>,
    file: &'a FileChange,
) -> HashMap<UnitEvidence<'a>, Option<UnitIndex>> {
    let mut map: HashMap<UnitEvidence<'a>, Option<UnitIndex>> =
        HashMap::with_capacity(file.units.len());
    for &unit in &file.units {
        if let Some(value) = analysis.unit(unit) {
            map.entry(unit_evidence(value))
                .and_modify(|found| *found = None)
                .or_insert(Some(unit));
        }
    }
    map
}

/// Pairs each unit of a file that is the same on both revisions with the unit of equal evidence.
///
/// Evidence includes the unit's line ranges, so even identical repeated edits pair with
/// themselves rather than with each other.
/// A digest that is not unique within its file pairs nothing and leaves the unit to the
/// positional rules.
fn identical_edges(
    older: Diff<'_>,
    older_file: &FileChange,
    newer: Diff<'_>,
    newer_file: &FileChange,
) -> Vec<Edge> {
    // When both `EntrySide`s are completely equal (including symlink targets), comparing the
    // borrowed unit evidence directly avoids JSON serialization and SHA-256 hashing.
    if older_file.old == newer_file.old && older_file.new == newer_file.new {
        if let ([older_unit], [newer_unit]) =
            (older_file.units.as_slice(), newer_file.units.as_slice())
        {
            if let (Some(older_value), Some(newer_value)) =
                (older.unit(*older_unit), newer.unit(*newer_unit))
                && unit_evidence(older_value) == unit_evidence(newer_value)
            {
                return vec![Edge {
                    older: *older_unit,
                    newer: *newer_unit,
                }];
            }
            return Vec::new();
        }
        let newer_table = evidence_table(newer, newer_file);
        return evidence_table(older, older_file)
            .into_iter()
            .filter_map(|(evidence, older_unit)| {
                Some(Edge {
                    older: older_unit?,
                    newer: (*newer_table.get(&evidence)?)?,
                })
            })
            .collect();
    }
    let digests = |analysis: Diff<'_>, file: &FileChange| -> HashMap<String, Option<UnitIndex>> {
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

/// Counts of identical changes per file, populated lazily only for files whose units enter
/// positional classification.
struct Duplicates<'a> {
    analysis: Diff<'a>,
    indexed: Vec<bool>,
    counts: HashMap<ChangeKey<'a>, usize>,
}

impl<'a> Duplicates<'a> {
    fn new(analysis: Diff<'a>) -> Self {
        Self {
            analysis,
            indexed: vec![false; analysis.files.len()],
            counts: HashMap::new(),
        }
    }

    fn ensure_file(&mut self, file_index: usize) {
        let Some(done) = self.indexed.get_mut(file_index) else {
            return;
        };
        if *done {
            return;
        }
        *done = true;
        let Some(file) = self.analysis.files.get(file_index) else {
            return;
        };
        for &unit_index in &file.units {
            if let Some(unit) = self.analysis.unit(unit_index)
                && let Some(chunk) = unit.chunk()
            {
                for with_context in [false, true] {
                    *self
                        .counts
                        .entry(ChangeKey::new(unit, chunk, with_context))
                        .or_default() += 1;
                }
            }
        }
    }

    /// Returns whether no other chunk in the file has the same change.
    fn unique(&mut self, unit: &Unit, chunk: &Chunk) -> bool {
        self.ensure_file(unit.file);
        self.counts.get(&ChangeKey::new(unit, chunk, false)) == Some(&1)
    }

    /// Returns whether no other chunk in the file has the same change and context.
    fn unique_in_context(&mut self, unit: &Unit, chunk: &Chunk) -> bool {
        self.ensure_file(unit.file);
        self.counts.get(&ChangeKey::new(unit, chunk, true)) == Some(&1)
    }
}

/// One end of a link, with what is needed to judge it.
struct Side<'a, 'd> {
    analysis: Diff<'a>,
    unit: UnitIndex,
    duplicates: &'d mut Duplicates<'a>,
}

/// How `newer`'s unit corresponds to `older`'s, a one-to-one link in a file pair with line maps
/// `maps`: as the text says, but untrusted where the current rules find a chunk that would carry
/// or show a delta not placed alike, on the head side, and for an unchanged link on the base side
/// too, whose replayed base lines may stand elsewhere now.
/// Under the current rules it is unchanged beside lines inserted in its file, whose proof
/// places its head lines instead of their keys.
///
/// Placement is checked last, as the costliest check.
fn classify(
    older: &mut Side<'_, '_>,
    newer: &mut Side<'_, '_>,
    maps: &SideMaps,
    rules: Rules,
    proofs: &mut Proofs,
    texts: &Texts,
    placements: &mut Placements<'_>,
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
            let ends = |unit, chunk, file| ChunkEnd { unit, chunk, file };
            let (older_end, newer_end) = (
                ends(older_unit, older_chunk, older_file),
                ends(newer_unit, newer_chunk, newer_file),
            );
            let kind = chunks_by_text(
                (older, older_end),
                (newer, newer_end),
                maps,
                rules,
                proofs,
                texts,
            );
            // The insertion proof places the head lines itself, and the base is the same.
            if kind == LinkKind::Untrusted
                && rules == Rules::Current
                && beside_insertion((older, older_end), (newer, newer_end), maps, placements)
            {
                return LinkKind::Unchanged;
            }
            let gated = matches!(
                kind,
                LinkKind::Unchanged | LinkKind::Reformatted | LinkKind::Changed
            );
            if rules != Rules::Current || !gated {
                return kind;
            }
            let mut placed = |side, older: LineRange, newer: LineRange| {
                placements.placed(side, maps, (older_file, older), (newer_file, newer))
            };
            let alike = placed(FileSide::Head, older_chunk.new, newer_chunk.new)
                && (kind != LinkKind::Unchanged
                    || placed(FileSide::Base, older_chunk.old, newer_chunk.old));
            if alike { kind } else { LinkKind::Untrusted }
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

/// A chunk at one end of a one-to-one link, with its unit and its file.
#[derive(Clone, Copy)]
struct ChunkEnd<'a> {
    unit: &'a Unit,
    chunk: &'a Chunk,
    file: &'a FileChange,
}

/// How the chunk at `newer`'s end of a one-to-one link in a file pair with line maps `maps`
/// corresponds to the chunk at `older`'s, by the text checks alone.
fn chunks_by_text(
    (older, older_end): (&mut Side<'_, '_>, ChunkEnd<'_>),
    (newer, newer_end): (&mut Side<'_, '_>, ChunkEnd<'_>),
    maps: &SideMaps,
    rules: Rules,
    proofs: &mut Proofs,
    texts: &Texts,
) -> LinkKind {
    let ChunkEnd {
        unit: older_unit,
        chunk: older_chunk,
        file: older_file,
    } = older_end;
    let ChunkEnd {
        unit: newer_unit,
        chunk: newer_chunk,
        file: newer_file,
    } = newer_end;
    if older_chunk.removed != newer_chunk.removed || older_chunk.added != newer_chunk.added {
        return if rules == Rules::Current
            && reformatted((older, older_end), (newer, newer_end), maps, proofs, texts)
        {
            LinkKind::Reformatted
        } else {
            LinkKind::Changed
        };
    }
    let base_unchanged = same_entry(older_file.old.as_ref(), newer_file.old.as_ref());
    let head_side = if base_unchanged {
        HeadSide::Mode
    } else {
        HeadSide::PathAndMode
    };
    if !stable_head(older_file, newer_file, head_side) {
        return LinkKind::Untrusted;
    }
    // The context must stay the same, but for list items inserted where upstream inserted
    // too: their proof checks the side away from upstream's lines instead.
    let same_context = older_chunk.context == newer_chunk.context;
    let head_exact = exact(
        maps.head.as_ref(),
        older_file.new.is_some(),
        newer_file.new.is_some(),
        older_chunk.new,
        newer_chunk.new,
    );
    if !head_exact
        || !distinguishable(
            older,
            (older_unit, older_chunk),
            newer,
            (newer_unit, newer_chunk),
        )
    {
        return LinkKind::Untrusted;
    }
    let base_exact = if base_unchanged {
        same_context
            && exact(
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
                same_context,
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

/// Whether the chunks of `older` and `newer`, a one-to-one link in a file pair with line maps
/// `maps`, are the same change at the same place, with items inserted beside it in its file.
///
/// The change and its base lines are as an unchanged link asks for in a file with the same
/// base, and the newer head lines are the insertion's image of the older ones: their context
/// differs by nothing but the inserted lines, and the insertion proof shows that the code
/// around them stayed where it was.
/// An insertion point at the cut could stand on either side of the inserted lines, so it has
/// no image.
fn beside_insertion(
    (older, older_end): (&mut Side<'_, '_>, ChunkEnd<'_>),
    (newer, newer_end): (&mut Side<'_, '_>, ChunkEnd<'_>),
    maps: &SideMaps,
    placements: &mut Placements<'_>,
) -> bool {
    let ChunkEnd {
        unit: older_unit,
        chunk: older_chunk,
        file: older_file,
    } = older_end;
    let ChunkEnd {
        unit: newer_unit,
        chunk: newer_chunk,
        file: newer_file,
    } = newer_end;
    older_chunk.removed == newer_chunk.removed
        && older_chunk.added == newer_chunk.added
        && same_entry(older_file.old.as_ref(), newer_file.old.as_ref())
        && exact(
            maps.base.as_ref(),
            older_file.old.is_some(),
            newer_file.old.is_some(),
            older_chunk.old,
            newer_chunk.old,
        )
        && distinguishable(
            older,
            (older_unit, older_chunk),
            newer,
            (newer_unit, newer_chunk),
        )
        && placements
            .insertion(older_file, newer_file)
            .is_some_and(|insertion| {
                insertion.project(older_chunk.new.range()) == Some(newer_chunk.new.range())
            })
}

/// Whether the chunks of `older` and `newer`, a one-to-one link in file pair `pair`, differ only
/// in formatting where the older one was: what an unchanged link asks for, but for the head
/// lines, which the formatting proof shows the same but for formatting. With the same base, the
/// head lines around them carried over make the context the same.
fn reformatted(
    (older, older_end): (&mut Side<'_, '_>, ChunkEnd<'_>),
    (newer, newer_end): (&mut Side<'_, '_>, ChunkEnd<'_>),
    maps: &SideMaps,
    proofs: &mut Proofs,
    texts: &Texts,
) -> bool {
    let ChunkEnd {
        unit: older_unit,
        chunk: older_chunk,
        file: older_file,
    } = older_end;
    let ChunkEnd {
        unit: newer_unit,
        chunk: newer_chunk,
        file: newer_file,
    } = newer_end;
    // The same head path and mode, even of a file added on both revisions, whose head entry
    // the reformatting changes.
    let same_head = older_file
        .new
        .as_ref()
        .zip(newer_file.new.as_ref())
        .is_some_and(|(older, newer)| older.path == newer.path && older.mode == newer.mode);
    older_chunk.removed == newer_chunk.removed
        && same_entry(older_file.old.as_ref(), newer_file.old.as_ref())
        && same_head
        && exact(
            maps.base.as_ref(),
            older_file.old.is_some(),
            newer_file.old.is_some(),
            older_chunk.old,
            newer_chunk.old,
        )
        && maps
            .head
            .as_ref()
            .is_some_and(|map| adjoins(map, older_chunk.new.range(), newer_chunk.new.range()))
        && distinguishable(
            older,
            (older_unit, older_chunk),
            newer,
            (newer_unit, newer_chunk),
        )
        && proofs.reformatted(
            texts,
            older_file,
            older_chunk.new.range(),
            newer_file,
            newer_chunk.new.range(),
        ) != Proof::Unproven
}

/// An older unit that a later edit split where it was reviewed, by its removed and added lines,
/// and what shows that none of its lines moved or means anything else than it did.
struct Split<'a> {
    removed: Vec<&'a str>,
    added: Vec<&'a str>,
    proof: SplitProof,
}

/// What shows that a split unit's lines stayed where they were reviewed.
enum SplitProof {
    /// The head's context around it, which the head's line map carries over, adjoins its first
    /// and last successor, and the head lines from the first to the last are its own with
    /// nothing but formatting changed, by the formatting proof for a change since review.
    Reformatted,
    /// The newer head is the older one with items inserted in one place, the code around them
    /// where it was, and the successors cut the unit's base lines into ordered runs: each older
    /// head line has an exact image in the newer head.
    Inserted(Insertion),
}

/// Where the successors of a split unit are: the file pair and newer file they share, the
/// head lines from the first to the last, once one has any, and the base lines of each.
struct Site {
    pair: usize,
    file: usize,
    place: Option<Range<usize>>,
    bases: Vec<LineRange>,
}

/// The canonical forms of a file pair's two heads, for the formatting proof.
struct Heads {
    older: Vec<u8>,
    newer: Vec<u8>,
}

/// The formatting proofs of one correspondence, or of one revision's changes against the
/// revisions their reviewer marked: the strict proof, and failing it the proof of a rewrap of
/// comments, each with a budget of its own, so rewraps never starve the strict proofs.
struct Proofs {
    formatting: Splices,
    rewrap: Splices,
}

/// The two-way splice proofs under one canonical form: each pair of heads' canonical forms in a
/// language, parsed once, and the budget that pays for every parse a proof runs, as the
/// per-chunk proofs have one. A proof the budget cannot pay for whole fails.
struct Splices {
    canonical: fn(Language, &str) -> Option<Vec<u8>>,
    budget: usize,
    heads: HashMap<(ObjectId, ObjectId, Language), Option<Heads>>,
}

impl Proofs {
    fn new() -> Self {
        let splices = |canonical| Splices {
            canonical,
            budget: CHUNK_PROOF_BUDGET,
            heads: HashMap::new(),
        };
        Self {
            formatting: splices(syntax::since_review_canonical),
            rewrap: splices(syntax::prose_canonical),
        }
    }

    /// What the head lines `older` of `older_file` and `newer` of `newer_file`, whose texts
    /// `texts` holds, are proven to differ in: each head with the other's lines put in keeps its
    /// canonical form for a change since review, or failing that the one that takes a rewrap of
    /// comments for formatting.
    fn reformatted(
        &mut self,
        texts: &Texts,
        older_file: &FileChange,
        older: Range<usize>,
        newer_file: &FileChange,
        newer: Range<usize>,
    ) -> Proof {
        let ends = (older_file, older);
        let other = (newer_file, newer);
        if self.formatting.proves(texts, ends.clone(), other.clone()) {
            return Proof::Formatting;
        }
        let lines = |(file, lines): &(&FileChange, Range<usize>)| {
            let text = texts.cache.get(&file.new.as_ref()?.oid)?.as_deref()?;
            text.get(line_bytes(text, lines.clone())?)
        };
        let same_words = lines(&ends)
            .zip(lines(&other))
            .is_some_and(|(older, newer)| same_words(older, newer));
        if same_words && self.rewrap.proves(texts, ends, other) {
            Proof::Rewrap
        } else {
            Proof::Unproven
        }
    }
}

impl Splices {
    /// Whether the head lines `older` and `newer` of their files, whose texts `texts` holds,
    /// differ in nothing this form keeps: each head with the other's lines put in keeps its
    /// canonical form.
    fn proves(
        &mut self,
        texts: &Texts,
        (older_file, older): (&FileChange, Range<usize>),
        (newer_file, newer): (&FileChange, Range<usize>),
    ) -> bool {
        let text = |file: &FileChange| texts.cache.get(&file.new.as_ref()?.oid)?.as_deref();
        let proof = || {
            let language = newer_file
                .language
                .filter(|&language| older_file.language == Some(language))?;
            let (older_text, newer_text) = (text(older_file)?, text(newer_file)?);
            let pair = (
                older_file.new.as_ref()?.oid.clone(),
                newer_file.new.as_ref()?.oid.clone(),
                language,
            );
            // The budget pays for each parse that runs: the two heads, unless an earlier proof
            // parsed them, and the two hybrids, once the heads parse.
            let cost = older_text.len() + newer_text.len();
            let heads_cost = match self.heads.get(&pair) {
                Some(None) => return None,
                Some(Some(_)) => 0,
                None => cost,
            };
            if self.budget < heads_cost + cost {
                return None;
            }
            let (older, newer) = (
                line_bytes(older_text, older)?,
                line_bytes(newer_text, newer)?,
            );
            self.budget -= heads_cost;
            let canonical = |text: &str| (self.canonical)(language, text);
            let heads = self
                .heads
                .entry(pair)
                .or_insert_with(|| {
                    let (older, newer) = (canonical(older_text)?, canonical(newer_text)?);
                    Some(Heads { older, newer })
                })
                .as_ref()?;
            self.budget -= cost;
            syntax::splice_is_formatting_only(
                canonical,
                &Spliced {
                    text: older_text,
                    canonical: &heads.older,
                    range: older,
                },
                &Spliced {
                    text: newer_text,
                    canonical: &heads.newer,
                    range: newer,
                },
            )
            .then_some(())
        };
        proof().is_some()
    }
}

/// Which version of a file pair's files a placement compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FileSide {
    Base,
    Head,
}

/// The placement keys of one correspondence's links: whether a unit's lines stand where the
/// unit it links to stood, by the syntax outside them (see [`Pair`]).
///
/// Keys cost one parse of each version they compare, paid from a budget of their own, as large
/// as the formatting proofs', with every step and byte of a key's walk; a placement the budget
/// cannot pay for fails.
/// A tree also takes from the budget for the nodes it holds, before it is built, and gives it
/// back when it is dropped, so the budget bounds the trees held as well as the work done.
/// The trees are kept for one pair of versions per side, the one asked for last: links come in
/// unit order, so a file pair's links come together.
///
/// The same budget pays for the insertion proofs, which walk the heads' trees together, and
/// each head pair keeps only the insertion it was proven to differ by.
struct Placements<'a> {
    texts: &'a Texts,
    budget: usize,
    pairs: HashMap<FileSide, Cached<'a>>,
    /// The insertion each pair of heads, by their objects and the language they are parsed in,
    /// differs by, or `None` where there is no proof of one.
    insertions: HashMap<Versions, Option<Insertion>>,
}

/// The versions of a file a side asked for last, and their trees, `None` where they could not
/// be built.
struct Cached<'a> {
    versions: Versions,
    pair: Option<Pair<'a>>,
}

/// The objects of the older and newer version of a file, and the language they are parsed in.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Versions {
    older: ObjectId,
    newer: ObjectId,
    language: Language,
}

impl<'a> Placements<'a> {
    fn new(texts: &'a Texts) -> Self {
        Self {
            texts,
            budget: CHUNK_PROOF_BUDGET,
            pairs: HashMap::new(),
            insertions: HashMap::new(),
        }
    }

    /// Whether lines `older` of `older_file` and `newer` of `newer_file`, on side `side` of a file
    /// pair with line maps `maps`, are placed alike: they have equal placement keys.
    ///
    /// They are where both files lack that side, where neither file has a language, which keeps
    /// today's rule, and where its two versions are the same object in the same language, which
    /// nothing moved in.
    /// They are not where only one has that side, the languages differ, or either version has no
    /// key.
    fn placed(
        &mut self,
        side: FileSide,
        maps: &SideMaps,
        (older_file, older): (&FileChange, LineRange),
        (newer_file, newer): (&FileChange, LineRange),
    ) -> bool {
        let (entries, map) = match side {
            FileSide::Base => (
                (older_file.old.as_ref(), newer_file.old.as_ref()),
                &maps.base,
            ),
            FileSide::Head => (
                (older_file.new.as_ref(), newer_file.new.as_ref()),
                &maps.head,
            ),
        };
        let (older_entry, newer_entry) = match entries {
            (None, None) => return true,
            (Some(older), Some(newer)) => (older, newer),
            _ => return false,
        };
        let language = match (older_file.language, newer_file.language) {
            (None, None) => return true,
            (Some(older), Some(newer)) if older == newer => older,
            _ => return false,
        };
        if older_entry.oid == newer_entry.oid {
            return true;
        }
        let Some(map) = map else {
            return false;
        };
        let versions = Versions {
            older: older_entry.oid.clone(),
            newer: newer_entry.oid.clone(),
            language,
        };
        self.hold(side, versions);
        let Some(Cached {
            pair: Some(pair), ..
        }) = self.pairs.get_mut(&side)
        else {
            return false;
        };
        pair.alike(older.range(), newer.range(), map, &mut self.budget)
    }

    /// Holds the trees of `versions` for side `side`, built unless they were asked for last.
    fn hold(&mut self, side: FileSide, versions: Versions) {
        let texts = self.texts;
        if self
            .pairs
            .get(&side)
            .is_none_or(|cached| cached.versions != versions)
        {
            // The pair asked for before goes first, so that two pairs are never held at once.
            if let Some(Cached {
                pair: Some(stale), ..
            }) = self.pairs.remove(&side)
            {
                self.budget += stale.held();
            }
            let text = |oid: &ObjectId| texts.cache.get(oid)?.as_deref();
            let language = versions.language;
            let pair = text(&versions.older)
                .zip(text(&versions.newer))
                .and_then(|(older, newer)| Pair::new(language, older, newer, &mut self.budget));
            self.pairs.insert(side, Cached { versions, pair });
        }
    }

    /// The insertion that turns `older_file`'s head into `newer_file`'s, where their lines and
    /// trees prove one (see [`Insertion`]), or `None`.
    ///
    /// Only a file pair with the same base entry and the same head path, mode and language is
    /// proven, as a unit carries across an insertion only where nothing else about its file
    /// changed.
    /// The proof pays the budget for the texts its line scan reads, the trees it builds and the
    /// walk, and runs once for each pair of heads in each language.
    fn insertion(&mut self, older_file: &FileChange, newer_file: &FileChange) -> Option<Insertion> {
        let (older, newer) = (older_file.new.as_ref()?, newer_file.new.as_ref()?);
        let language = newer_file
            .language
            .filter(|&language| older_file.language == Some(language))?;
        if !same_entry(older_file.old.as_ref(), newer_file.old.as_ref())
            || older.path != newer.path
            || older.mode != newer.mode
        {
            return None;
        }
        self.proven(Versions {
            older: older.oid.clone(),
            newer: newer.oid.clone(),
            language,
        })
    }

    /// The insertion that turns the older of `versions` into the newer, proven once for each
    /// pair of objects in each language, which tells what their trees are.
    fn proven(&mut self, versions: Versions) -> Option<Insertion> {
        if let Some(&found) = self.insertions.get(&versions) {
            return found;
        }
        let found = self.prove(versions.clone());
        self.insertions.insert(versions, found);
        found
    }

    /// The insertion that turns the older of `versions` into the newer, proven by their lines
    /// and then their trees, or `None`, at once and for nothing in a language whose insertion
    /// table names no list.
    fn prove(&mut self, versions: Versions) -> Option<Insertion> {
        if !takes_insertions(versions.language) {
            return None;
        }
        let texts = self.texts;
        let text = |oid: &ObjectId| texts.cache.get(oid)?.as_deref();
        let (older, newer) = (text(&versions.older)?, text(&versions.newer)?);
        self.budget = self.budget.checked_sub(older.len() + newer.len())?;
        let insertion = Insertion::between(older, newer)?;
        self.hold(FileSide::Head, versions);
        let pair = self.pairs.get(&FileSide::Head)?.pair.as_ref()?;
        pair.inserts(&insertion, &mut self.budget)
            .then_some(insertion)
    }
}

/// Whether the head's line map carries the head lines next to `older`, up to [`CONTEXT_LINES`] on
/// either side, exactly onto those next to `newer`: the lines in between took their place.
fn adjoins(head: &LineMap, older: Range<usize>, newer: Range<usize>) -> bool {
    let before = |start: usize| start.saturating_sub(CONTEXT_LINES)..start;
    let after = |end: usize| end..end.saturating_add(CONTEXT_LINES);
    head.maps_exactly(before(older.start), before(newer.start))
        && head.maps_exactly(after(older.end), after(newer.end))
}

/// Whether neither side's change can be taken for another in its file: it occurs once there, or
/// its context tells it apart from every identical change.
fn distinguishable(
    older: &mut Side<'_, '_>,
    older_unit: (&Unit, &Chunk),
    newer: &mut Side<'_, '_>,
    newer_unit: (&Unit, &Chunk),
) -> bool {
    let ((older_unit, older_chunk), (newer_unit, newer_chunk)) = (older_unit, newer_unit);
    (older.duplicates.unique(older_unit, older_chunk)
        && newer.duplicates.unique(newer_unit, newer_chunk))
        || (older.duplicates.unique_in_context(older_unit, older_chunk)
            && newer.duplicates.unique_in_context(newer_unit, newer_chunk))
}

/// The older units of `edges` with several successors that are a [`Split`], by unit.
///
/// The formatting proof is tried first, and failing it the insertion proof, whose budget the
/// placements share.
fn splits<'a>(
    older: Diff<'a>,
    newer: Diff<'_>,
    edges: &BTreeMap<Edge, usize>,
    successors: &HashMap<UnitIndex, usize>,
    pair_maps: &[SideMaps],
    proofs: &mut Proofs,
    placements: &mut Placements<'_>,
) -> HashMap<UnitIndex, Split<'a>> {
    // Each split unit's site, or none when its successors are not all chunks of one file.
    let mut sites: BTreeMap<UnitIndex, Option<Site>> = BTreeMap::new();
    for (edge, &pair) in edges {
        if successors.get(&edge.older).is_none_or(|&count| count < 2) {
            continue;
        }
        let Some(unit) = newer.unit(edge.newer) else {
            continue;
        };
        let site = sites.entry(edge.older).or_insert(Some(Site {
            pair,
            file: unit.file,
            place: None,
            bases: Vec::new(),
        }));
        match (site.as_mut(), unit.chunk()) {
            (Some(shared), Some(chunk)) if (shared.pair, shared.file) == (pair, unit.file) => {
                shared.bases.push(chunk.old);
                let head = chunk.new.range();
                if !head.is_empty() {
                    shared.place = Some(shared.place.take().map_or(head.clone(), |place| {
                        place.start.min(head.start)..place.end.max(head.end)
                    }));
                }
            }
            _ => *site = None,
        }
    }
    sites
        .into_iter()
        .filter_map(|(unit, site)| {
            let Site {
                pair,
                file,
                place,
                mut bases,
            } = site?;
            let older_unit = older.unit(unit)?;
            let whole = older_unit.chunk()?;
            let (older_file, newer_file) = (older.file_of(older_unit)?, newer.files.get(file)?);
            // The same base file, so the same base lines, and a head of the same mode.
            let stable = same_entry(older_file.old.as_ref(), newer_file.old.as_ref())
                && stable_head(older_file, newer_file, HeadSide::Mode);
            let reformatted = stable
                && place.is_some_and(|place| {
                    pair_maps
                        .get(pair)
                        .and_then(|maps| maps.head.as_ref())
                        .is_some_and(|map| adjoins(map, whole.new.range(), place.clone()))
                        // Pieces carry marks as they are, so only strict formatting makes them.
                        && proofs.formatting.proves(
                            placements.texts,
                            (older_file, whole.new.range()),
                            (newer_file, place),
                        )
                });
            let proof = if reformatted {
                SplitProof::Reformatted
            } else if stable && partitions(whole.old, &mut bases) {
                SplitProof::Inserted(placements.insertion(older_file, newer_file)?)
            } else {
                return None;
            };
            let removed = split_lines(&whole.removed);
            let added = split_lines(&whole.added);
            Some((
                unit,
                Split {
                    removed,
                    added,
                    proof,
                },
            ))
        })
        .collect()
}

/// Whether `parts`, the base lines of a unit's successors, sorted here, cut `whole`, the unit's
/// base lines, into runs that follow one another, none empty.
fn partitions(whole: LineRange, parts: &mut [LineRange]) -> bool {
    parts.sort_by_key(|part| part.start);
    let mut next = whole.start;
    for part in parts.iter() {
        if part.len == 0 || part.start != next {
            return false;
        }
        next = part.end();
    }
    next == whole.end()
}

/// How `newer`'s unit corresponds to `whole`, `older`'s unit, a [`Split`] whose successor it is,
/// when it changes a run of the same base lines as the older unit at the same place in the
/// change, and as for a whole unit, no other change in either file may be taken for it.
///
/// It is a [`Piece`](LinkKind::Piece) when it is the same change of those lines, its head lines
/// the older head's there, which the head's line map carries over, or across an insertion that
/// split the unit, the insertion's image of them.
/// It is [`Reformatted`](LinkKind::Reformatted), only in a reformatted split, when the older
/// unit pairs base and head lines one for one, and its head lines take the place of the older
/// head's there, the lines around them carried over, differing only in formatting: the split's
/// proof of all its successors together shows nothing about one of them.
/// A successor that holds inserted lines is neither.
/// Either needs its head lines and the older head's there placed alike, checked last, but for
/// a piece across an insertion, whose proof shows the code around it in place.
fn split_link(
    whole: &Split<'_>,
    older: &mut Side<'_, '_>,
    newer: &mut Side<'_, '_>,
    maps: &SideMaps,
    proofs: &mut Proofs,
    texts: &Texts,
    placements: &mut Placements<'_>,
) -> LinkKind {
    let (Some(older_unit), Some(newer_unit)) = (
        older.analysis.unit(older.unit),
        newer.analysis.unit(newer.unit),
    ) else {
        return LinkKind::Ambiguous;
    };
    let (UnitKind::Chunk(reviewed), UnitKind::Chunk(part)) = (&older_unit.kind, &newer_unit.kind)
    else {
        return LinkKind::Ambiguous;
    };
    let Some(start) = part.old.start.checked_sub(reviewed.old.start) else {
        return LinkKind::Ambiguous;
    };
    let run = start..start + part.old.len;
    let lines = |of: &[&str], text: &str| {
        of.get(run.clone())
            .is_some_and(|lines| split_lines(text) == lines)
    };
    let head = LineRange {
        start: reviewed.new.start + start,
        len: run.len(),
    };
    if run.is_empty()
        || !lines(&whole.removed, &part.removed)
        || !distinguishable(older, (older_unit, reviewed), newer, (newer_unit, part))
    {
        return LinkKind::Ambiguous;
    }
    let (Some(older_file), Some(newer_file)) = (
        older.analysis.file_of(older_unit),
        newer.analysis.file_of(newer_unit),
    ) else {
        return LinkKind::Ambiguous;
    };
    let mut placed = || {
        placements.placed(
            FileSide::Head,
            maps,
            (older_file, head),
            (newer_file, part.new),
        )
    };
    let head_exact = match &whole.proof {
        SplitProof::Reformatted => exact(maps.head.as_ref(), true, true, head, part.new),
        SplitProof::Inserted(insertion) => {
            insertion.project(head.range()) == Some(part.new.range())
        }
    };
    if part.new.len == run.len() && lines(&whole.added, &part.added) && head_exact {
        // The insertion proof places the head lines itself.
        let alike = matches!(whole.proof, SplitProof::Inserted(_)) || placed();
        return if alike {
            LinkKind::Piece
        } else {
            LinkKind::Ambiguous
        };
    }
    let reformatted = matches!(whole.proof, SplitProof::Reformatted)
        && whole.removed.len() == whole.added.len()
        && maps
            .head
            .as_ref()
            .is_some_and(|map| adjoins(map, head.range(), part.new.range()))
        && proofs.formatting.proves(
            texts,
            (older_file, head.range()),
            (newer_file, part.new.range()),
        )
        && placed();
    if reformatted {
        LinkKind::Reformatted
    } else {
        LinkKind::Ambiguous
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
    same_context: bool,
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
        return same_context
            && base.anchored(context(older.old), context(newer.old))
            && (older.old.len != 0 || base.anchored_gap(older.old.start));
    }

    // At a shared gap, only complete elements of a JSON array or items of a Markdown list
    // carry, at the edge of upstream's lines whose other side stays: anchored, or the file's
    // edge. An attribute may instead attach to an upstream item that starts with the same
    // lines.
    let (Some(span), Some(head)) = (base.gap_span(older.old.start), &maps.head) else {
        return false;
    };
    let (gap, new_gap) = (older.old.start, newer.old.start);
    let (head_start, new_head_start) = (older.new.start, newer.new.start);
    let (head_end, new_head_end) = (older.new.end(), newer.new.end());
    let left = span.start == new_gap
        && base.anchored(before(gap), before(new_gap))
        && head.maps_exactly(before(head_start), before(new_head_start));
    // At the end of the file, the lines before the old end must lead into upstream's lines.
    let right = span.end == new_gap
        && (base.anchored(after(gap), after(new_gap))
            || base.both_end(gap, new_gap) && base.anchored(before(gap), before(span.start)))
        && head.maps_exactly(after(head_end), after(new_head_end));
    older.old.len == 0
        && newer.old.len == 0
        && head.has_unique_line(&older.new.range())
        && (left || right)
        && same_container(
            older,
            newer,
            same_context,
            older_file,
            newer_file,
            head,
            texts,
        )
}

/// Whether both insertions are complete elements of one container that starts on a line the
/// head map carries from one to the other: a JSON array, whose context must stay the same, or a
/// Markdown list under headings the head map carries too.
fn same_container(
    older: &Chunk,
    newer: &Chunk,
    same_context: bool,
    older_file: &FileChange,
    newer_file: &FileChange,
    head: &LineMap,
    texts: &Texts,
) -> bool {
    let text = |file: &FileChange| texts.cache.get(&file.new.as_ref()?.oid)?.as_deref();
    let (Some(older_text), Some(newer_text)) = (text(older_file), text(newer_file)) else {
        return false;
    };
    let carried = |older: tree_sitter::Point, newer: tree_sitter::Point| {
        head.has_unique_line(&(older.row..older.row + 1))
            && head.line(older.row) == Some(newer.row)
            && older.column == newer.column
    };
    match (older_file.language, newer_file.language) {
        (Some(Language::Json), Some(Language::Json)) => {
            match (
                json_array_of_insertion(older_text, older),
                json_array_of_insertion(newer_text, newer),
            ) {
                (Some(older), Some(newer)) => same_context && carried(older, newer),
                _ => false,
            }
        }
        (Some(Language::Markdown), Some(Language::Markdown)) => {
            let list = |text: &str, chunk: &Chunk| {
                let start = line_start(text, chunk.new.start);
                markdown::appended_items(text, start..start + chunk.added.len())
            };
            match (list(older_text, older), list(newer_text, newer)) {
                (Some(older), Some(newer)) => {
                    carried(older.list, newer.list)
                        && older.headings.len() == newer.headings.len()
                        && older
                            .headings
                            .iter()
                            .zip(&newer.headings)
                            .all(|(older, newer)| head.line(*older) == Some(*newer))
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// The byte where line `line` of `text` starts.
fn line_start(text: &str, line: usize) -> usize {
    text.split_inclusive('\n').take(line).map(str::len).sum()
}

/// Finds the array of an insertion that consists of one full value followed by its comma.
fn json_array_of_insertion(text: &str, chunk: &Chunk) -> Option<tree_sitter::Point> {
    let first_line = line_start(text, chunk.new.start);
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

#[cfg(test)]
mod tests {
    use color_eyre::eyre;
    use indoc::indoc;

    use super::*;
    use crate::analysis::analyze;
    use crate::testing;

    /// Commits all changes in `dir` and returns the resulting commit ID.
    fn commit_all(dir: &std::path::Path, message: &str) -> eyre::Result<ObjectId> {
        testing::git(dir, &["add", "-A"])?;
        testing::git(dir, &["commit", "--quiet", "--no-verify", "-m", message])?;
        Ok(ObjectId::parse(&testing::git(
            dir,
            &["rev-parse", "HEAD"],
        )?)?)
    }

    /// Texts holding `older` and `newer` under made-up object IDs, and the IDs.
    fn two_texts(older: &str, newer: &str) -> eyre::Result<(Texts, ObjectId, ObjectId)> {
        let (older_id, newer_id) = (
            ObjectId::parse(&"1".repeat(40))?,
            ObjectId::parse(&"2".repeat(40))?,
        );
        let mut texts = Texts::default();
        texts.cache.insert(older_id.clone(), Some(older.to_owned()));
        texts.cache.insert(newer_id.clone(), Some(newer.to_owned()));
        Ok((texts, older_id, newer_id))
    }

    /// The same two blobs prove an insertion in one language and not in another, as TSX reads a
    /// TypeScript cast as an element: the proof of one is never the other's.
    #[test]
    fn an_insertion_is_proven_for_each_language() -> eyre::Result<()> {
        let older = indoc! {"
            function main(value: unknown) {
              const count = <number>value;
              done();
            }
        "};
        let newer = indoc! {"
            function main(value: unknown) {
              const count = <number>value;
              audit();
              done();
            }
        "};
        let (texts, older_id, newer_id) = two_texts(older, newer)?;
        let versions = |language| Versions {
            older: older_id.clone(),
            newer: newer_id.clone(),
            language,
        };
        for order in [
            [Language::TypeScript, Language::Tsx],
            [Language::Tsx, Language::TypeScript],
        ] {
            let mut placements = Placements::new(&texts);
            for language in order {
                assert_eq!(
                    placements.proven(versions(language)).is_some(),
                    language == Language::TypeScript,
                    "{language:?} after {order:?}"
                );
            }
        }
        Ok(())
    }

    /// A language whose insertion table names no list proves no insertion and spends none of
    /// the budget the placement keys share.
    #[test]
    fn a_language_without_insertable_lists_spends_nothing_on_insertions() -> eyre::Result<()> {
        let older = indoc! {"
            package main

            func main() {
            \tstart()
            \tdone()
            }
        "};
        let newer = indoc! {"
            package main

            func main() {
            \tstart()
            \taudit()
            \tdone()
            }
        "};
        let (texts, older, newer) = two_texts(older, newer)?;
        let mut placements = Placements::new(&texts);
        let versions = Versions {
            older,
            newer,
            language: Language::Go,
        };
        assert_eq!(placements.proven(versions), None);
        assert_eq!(placements.budget, CHUNK_PROOF_BUDGET);
        Ok(())
    }

    /// The same-entry unique-evidence fast path links untouched files without spawning a blob
    /// reader while still marking an ambiguous 100% rename ambiguous under global rename rules.
    #[test]
    fn fast_path_preserves_unchanged_links_and_global_rename_ambiguity() -> eyre::Result<()> {
        let shared = indoc! {"
            fn shared_body(value: u32) -> u32 {
                let doubled = value * 2;
                doubled + 1
            }
        "};
        let dir = testing::committed(&[
            ("stay.rs", "fn stay() -> u32 { 0 }\n"),
            ("dup_a.rs", shared),
            ("dup_b.rs", shared),
        ])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        // Revision 1 edits `stay.rs` and edits both duplicate files identically.
        std::fs::write(dir.path().join("stay.rs"), "fn stay() -> u32 { 1 }\n")?;
        let edited = shared.replace("doubled + 1", "doubled + 2");
        std::fs::write(dir.path().join("dup_a.rs"), &edited)?;
        std::fs::write(dir.path().join("dup_b.rs"), &edited)?;
        let rev1 = commit_all(dir.path(), "rev1")?;

        // Revision 2 leaves `stay.rs` completely unchanged and ambiguously renames both identical
        // files (`dup_a.rs`, `dup_b.rs`) into (`dst_a.rs`, `dst_b.rs`).
        std::fs::rename(dir.path().join("dup_a.rs"), dir.path().join("dst_a.rs"))?;
        std::fs::rename(dir.path().join("dup_b.rs"), dir.path().join("dst_b.rs"))?;
        let rev2 = commit_all(dir.path(), "rev2")?;

        let repo = Repo::discover(dir.path())?;
        let older = analyze(&repo, &base, &rev1)?;
        let newer = analyze(&repo, &base, &rev2)?;
        let linked = correspond(&repo, &older, &newer)?;

        let stay_older = older
            .files
            .iter()
            .find(|file| file.display_path() == "stay.rs")
            .and_then(|file| file.units.first().copied())
            .ok_or_else(|| eyre::eyre!("missing older stay.rs unit"))?;
        let stay_newer = newer
            .files
            .iter()
            .find(|file| file.display_path() == "stay.rs")
            .and_then(|file| file.units.first().copied())
            .ok_or_else(|| eyre::eyre!("missing newer stay.rs unit"))?;
        assert!(
            linked.links.iter().any(|link| {
                link.older == stay_older
                    && link.newer == stay_newer
                    && link.kind == LinkKind::Unchanged
            }),
            "untouched file stays linked unchanged: {:?}",
            linked.links
        );
        // Any link involving the ambiguously renamed duplicates must stay Ambiguous.
        let rename_links: Vec<&Link> = linked
            .links
            .iter()
            .filter(|link| link.older != stay_older && link.newer != stay_newer)
            .collect();
        assert_ne!(rename_links, [] as [&Link; 0]);
        assert!(
            rename_links
                .iter()
                .all(|link| link.kind == LinkKind::Ambiguous),
            "global rename ambiguity must hold: {rename_links:?}"
        );
        Ok(())
    }

    /// A change only reformatted since the older revision links reformatted under the current
    /// rules, and changed under those the reviewer saw before archives, which a review moving
    /// into its archive compares with.
    #[test]
    fn only_current_rules_link_a_reformatting() -> eyre::Result<()> {
        let before = indoc! {"
            fn main() {
                let other = 0;
            }
        "};
        let dir = testing::committed(&[("main.rs", before)])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        let with_call = |call: &str| before.replace("}\n", &format!("{call}}}\n"));
        let wrapped = indoc! {"
                let total = compute(alpha,
                    beta);
        "};
        std::fs::write(dir.path().join("main.rs"), with_call(wrapped))?;
        let wrapped = commit_all(dir.path(), "wrapped")?;
        std::fs::write(
            dir.path().join("main.rs"),
            with_call("    let total = compute(alpha, beta);\n"),
        )?;
        let joined = commit_all(dir.path(), "joined")?;

        let repo = Repo::discover(dir.path())?;
        let older = analyze(&repo, &base, &wrapped)?;
        let newer = analyze(&repo, &base, &joined)?;
        let kinds = |linked: Correspondence| -> Vec<LinkKind> {
            linked.links.iter().map(|link| link.kind).collect()
        };
        assert_eq!(
            kinds(correspond(&repo, &older, &newer)?),
            [LinkKind::Reformatted]
        );
        assert_eq!(
            kinds(correspond_before_archive(
                &repo,
                &older,
                &newer,
                Renames::Fixed
            )?),
            [LinkKind::Changed]
        );
        Ok(())
    }

    /// Two identical analyses with only unchanged entries never spawn a blob reader at all.
    #[test]
    fn identical_analyses_skip_blob_reads() -> eyre::Result<()> {
        let dir = testing::committed(&[("a.rs", "fn a() -> u32 { 1 }\n")])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;
        std::fs::write(dir.path().join("a.rs"), "fn a() -> u32 { 2 }\n")?;
        std::fs::write(dir.path().join("b.rs"), "fn b() -> u32 { 3 }\n")?;
        let head = commit_all(dir.path(), "edit")?;

        let repo = Repo::discover(dir.path())?;
        let analysis = analyze(&repo, &base, &head)?;
        let mut blobs = LazyBlobReader::new(&repo);
        let mut texts = Texts::default();
        let pairs = file_pairs(
            analysis.diff(),
            analysis.diff(),
            &PathMap::identity(),
            &PathMap::identity(),
        );
        let mut edges = CandidateEdges::new(Rules::Current, true);
        for (index, pair) in pairs.iter().enumerate() {
            edges.collect_pair(
                analysis.diff(),
                analysis.diff(),
                pair,
                index,
                &mut blobs,
                &mut texts,
            )?;
        }
        assert!(
            !blobs.reader_started(),
            "same-entry unique-evidence fast path must not spawn git cat-file"
        );
        assert_eq!(edges.identical.len(), analysis.units.len());
        Ok(())
    }

    /// The same-entry unique-evidence fast path produces the exact same links as running line
    /// maps on every file, across untouched files, repeated edits, edited files, clean renames
    /// and ambiguous duplicate renames.
    #[test]
    fn fast_path_matches_full_correspondence() -> eyre::Result<()> {
        let shared = indoc! {"
            fn dup(value: u32) -> u32 {
                let step = value + 1;
                step * 3
            }
        "};
        let repeated = indoc! {"
            fn one() -> u32 { 1 }
            fn a() {}
            fn b() {}
            fn c() {}
            fn d() {}
            fn e() {}
            fn two() -> u32 { 1 }
        "};
        let moved_base = indoc! {"
            fn moved_file() -> u32 {
                let a = 1;
                let b = 2;
                a + b
            }
        "};
        let moved_edited = indoc! {"
            fn moved_file() -> u32 {
                let a = 1;
                let b = 9;
                a + b
            }
        "};
        let dir = testing::committed(&[
            ("stay.rs", "fn stay() -> u32 { 0 }\n"),
            ("repeated.rs", repeated),
            ("edited.rs", "fn edited() -> u32 { 0 }\n"),
            ("rename_src.rs", moved_base),
            ("dup_a.rs", shared),
            ("dup_b.rs", shared),
        ])?;
        let base = ObjectId::parse(&testing::git(dir.path(), &["rev-parse", "HEAD"])?)?;

        std::fs::write(dir.path().join("stay.rs"), "fn stay() -> u32 { 1 }\n")?;
        std::fs::write(
            dir.path().join("repeated.rs"),
            repeated.replace("-> u32 { 1 }", "-> u32 { 2 }"),
        )?;
        std::fs::write(dir.path().join("edited.rs"), "fn edited() -> u32 { 1 }\n")?;
        std::fs::write(dir.path().join("rename_src.rs"), moved_edited)?;
        let edited_shared = shared.replace("step * 3", "step * 4");
        std::fs::write(dir.path().join("dup_a.rs"), &edited_shared)?;
        std::fs::write(dir.path().join("dup_b.rs"), &edited_shared)?;
        let rev1 = commit_all(dir.path(), "rev1")?;

        std::fs::write(dir.path().join("edited.rs"), "fn edited() -> u32 { 2 }\n")?;
        std::fs::rename(
            dir.path().join("rename_src.rs"),
            dir.path().join("rename_dst.rs"),
        )?;
        std::fs::rename(dir.path().join("dup_a.rs"), dir.path().join("dst_a.rs"))?;
        std::fs::rename(dir.path().join("dup_b.rs"), dir.path().join("dst_b.rs"))?;
        std::fs::write(dir.path().join("added.rs"), "fn added() {}\n")?;
        let rev2 = commit_all(dir.path(), "rev2")?;

        let repo = Repo::discover(dir.path())?;
        let older = analyze(&repo, &base, &rev1)?;
        let newer = analyze(&repo, &base, &rev2)?;
        let fast = correspond(&repo, &older, &newer)?;
        let mut git = GitSession::new(&repo);
        let full = correspond_with(&mut git, &older, &newer, Rules::Current, false)?;
        assert_eq!(fast, full);
        assert_ne!(fast.links, []);
        Ok(())
    }
}
