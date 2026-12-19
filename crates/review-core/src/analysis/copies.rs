//! The evidence of moves and copies, from the base tree and the changed head blobs.
//!
//! - **Witnesses.** A witness is a line of code whose trimmed text occurs exactly once in the base
//!   tree and exactly once in the head tree; every move pairs one (see the moves module). The
//!   lines that may be witnesses are those removed once and added once across the revision's
//!   chunks. Each is counted, with saturating counters and no positions, in every blob of the
//!   domain below and in the head blob of every changed entry under the same rule. A base count of
//!   one then means no unchanged file holds the line, so the head counts of the changed entries
//!   are its head tree's.
//! - **Copies.** A run of added lines that no move brings in and that may not have stayed, at
//!   least as large as a move and with code in it, is copied from the base when the base holds
//!   its exact lines, line endings included, once. A copy is a note at its destination and
//!   nothing more: it carries no review state, and its lines stay code to review.
//!
//! The domain is every blob of the pinned base tree no larger than [`MAX_TEXT_BLOB_BYTES`], by
//! the size `git ls-tree -l` lists before any content is read, so a larger one is never streamed,
//! and of those every one without a NUL byte in its first 8000 bytes, as git tells binary
//! content. It depends on the tree alone, never on the order of reading or on the reviewed tree's
//! attributes. Each line is decoded on its own, so a line that is not UTF-8, which no chunk line
//! can equal, leaves the rest of its blob counted; a blob whose path is not UTF-8 is counted
//! too, though no copy can name it.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;

use super::base_index::{BaseIndex, SharedBaseIndex};
use super::build::LazyBlobs;
use super::{
    Checkpoints, Copied, FileChange, LineRange, Move, MoveSide, Origin, Unit, UnitKind,
    check_cancelled,
};
use crate::error::Error;
use crate::git::{Blob, EntryType, MAX_TEXT_BLOB_BYTES};
use crate::ids::{ObjectId, UnitIndex};
use crate::text::{anchorable, generic_tokens, split_lines};

/// The minimum number of lines in a copy.
const MIN_LINES: usize = 3;
/// The minimum number of tokens in a copy.
const MIN_TOKENS: usize = 20;
/// Lines occurring more often than this in the base are no anchors for a copy; a copy still
/// extends through them.
pub(super) const MAX_ANCHOR_OCCURRENCES: usize = 64;
/// Git's binary detection window: a NUL byte in the first 8000 bytes means binary.
const BINARY_PROBE_BYTES: usize = 8000;

/// Whether `bytes` is text by git's rule: no NUL byte in its first 8000 bytes.
pub(super) fn text(bytes: &[u8]) -> bool {
    !bytes
        .get(..BINARY_PROBE_BYTES)
        .unwrap_or(bytes)
        .contains(&0)
}

/// The lines of `bytes`, each with its line ending, decoded on its own; `None` for a line that
/// is not UTF-8.
pub(super) fn lines(bytes: &[u8]) -> impl Iterator<Item = Option<&str>> {
    bytes
        .split_inclusive(|&byte| byte == b'\n')
        .map(|line| std::str::from_utf8(line).ok())
}

/// The base against which move and copy detection runs.
pub(super) struct BaseScope<'a> {
    pub base: &'a ObjectId,
    pub index: Option<&'a SharedBaseIndex>,
    pub cancelled: &'a dyn Fn() -> bool,
    pub base_obsolete: &'a dyn Fn(&ObjectId) -> bool,
}

/// Reads the text blobs of the base tree `base`, the domain of the evidence, in path order,
/// handing each to `visit` with its path when that is UTF-8: see the module's description.
///
/// # Errors
///
/// Returns an error when git cannot list the tree or read a blob of it.
fn scan_scope(
    scope: &BaseScope<'_>,
    blobs: &mut LazyBlobs,
    mut visit: impl FnMut(Option<String>, &[u8]),
) -> Result<(), Error> {
    for entry in blobs.repo().tree_blobs(scope.base)? {
        check_cancelled(scope.cancelled)?;
        if entry.size > MAX_TEXT_BLOB_BYTES {
            continue;
        }
        if let Blob::Content(bytes) = blobs.read(&entry.oid)?
            && text(&bytes)
        {
            visit(entry.path, &bytes);
        }
    }
    Ok(())
}

/// Compact non-zero identifier for an interned exact line so `Option<LineId>` is four bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LineId(NonZeroU32);

impl LineId {
    pub(super) fn from_index(index: usize) -> Option<Self> {
        let value = u32::try_from(index).ok()?.checked_add(1)?;
        NonZeroU32::new(value).map(Self)
    }

    pub(super) fn index(self) -> usize {
        (self.0.get() - 1) as usize
    }
}

/// A line of a file of the base tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BaseLine {
    pub file: u32,
    pub line: u32,
}

/// One origin file's optional UTF-8 path and its exact line IDs in line order.
#[derive(Clone, Copy)]
pub(super) struct OriginFile<'a> {
    pub path: Option<&'a str>,
    pub lines: &'a [Option<LineId>],
}

/// A file of the base tree that holds an anchor for an added line.
struct BaseFile {
    path: Option<String>,
    /// Each line's interned text, `None` for a line no chunk adds or a non-UTF-8 line.
    /// Empty when all anchors became too common during the scan.
    lines: Vec<Option<LineId>>,
}

/// Revision-local copy origins collected by scanning the base tree directly.
#[derive(Default)]
struct ScannedOrigins {
    /// Each added line's text, line ending included, by its interned number.
    interned: HashMap<String, LineId>,
    files: Vec<BaseFile>,
    /// Where the base holds each interned line, or `None` if it cannot anchor a copy because
    /// it is no code or it occurs too often.
    occurrences: Vec<Option<Vec<BaseLine>>>,
}

impl ScannedOrigins {
    fn from_units(units: &[Unit], cancelled: &dyn Fn() -> bool) -> Result<Self, Error> {
        let mut scanned = Self::default();
        for unit in units {
            check_cancelled(cancelled)?;
            let Some(chunk) = unit.chunk() else {
                continue;
            };
            if unit.formatting_only() {
                continue;
            }
            let added = split_lines(&chunk.added);
            if added.len() < MIN_LINES {
                continue;
            }
            for line in added {
                if !scanned.interned.contains_key(line)
                    && let Some(next) = LineId::from_index(scanned.occurrences.len())
                {
                    scanned.interned.insert(line.to_owned(), next);
                    scanned.occurrences.push(anchorable(line).then(Vec::new));
                }
            }
        }
        Ok(scanned)
    }

    fn add_origin(&mut self, path: Option<String>, bytes: &[u8]) {
        self.files.push(BaseFile {
            path,
            lines: lines(bytes)
                .map(|line| self.interned.get(line?).copied())
                .collect(),
        });
    }

    /// Counts witnesses and records copy anchors, including for blobs with non-UTF-8 paths.
    fn add(
        &mut self,
        path: Option<String>,
        bytes: &[u8],
        counts: &mut HashMap<String, WitnessCount>,
    ) {
        let file = u32::try_from(self.files.len()).ok();
        let mut has_anchor = false;
        for (line, text) in lines(bytes).enumerate() {
            let Some(text) = text else {
                continue;
            };
            if !counts.is_empty()
                && let Some(count) = counts.get_mut(text.trim())
            {
                bump(&mut count.base);
            }
            if let (Some(file), Ok(line)) = (file, u32::try_from(line))
                && let Some(anchor) = self
                    .interned
                    .get(text)
                    .and_then(|&id| self.occurrences.get_mut(id.index()))
                && let Some(positions) = anchor
            {
                if positions.len() == MAX_ANCHOR_OCCURRENCES {
                    *anchor = None;
                } else {
                    positions.push(BaseLine { file, line });
                    has_anchor = true;
                }
            }
        }
        if has_anchor {
            self.add_origin(path, bytes);
        }
    }

    /// Discards line arrays whose last anchor became too common during the scan.
    fn keep_origins(&mut self) {
        let mut anchored = vec![false; self.files.len()];
        for position in self.occurrences.iter().flatten().flatten() {
            if let Some(keep) = anchored.get_mut(position.file as usize) {
                *keep = true;
            }
        }
        for (file, keep) in self.files.iter_mut().zip(anchored) {
            if !keep {
                file.lines = Vec::new();
            }
        }
    }
}

/// Source of exact base line IDs and anchor positions for copy detection.
#[derive(Default)]
enum CopyOrigins {
    #[default]
    Empty,
    Indexed(Arc<BaseIndex>),
    Scanned(ScannedOrigins),
}

impl CopyOrigins {
    fn exact_id(&self, line: &str) -> Option<LineId> {
        match self {
            Self::Empty => None,
            Self::Indexed(index) => index.exact_id(line),
            Self::Scanned(scanned) => scanned.interned.get(line).copied(),
        }
    }

    fn anchors(&self, id: LineId) -> Option<&[BaseLine]> {
        match self {
            Self::Empty => None,
            Self::Indexed(index) => index.anchors(id),
            Self::Scanned(scanned) => scanned
                .occurrences
                .get(id.index())
                .and_then(Option::as_deref),
        }
    }

    fn origin(&self, file: u32) -> Option<OriginFile<'_>> {
        match self {
            Self::Empty => None,
            Self::Indexed(index) => index.origin(file),
            Self::Scanned(scanned) => scanned.files.get(file as usize).map(|entry| OriginFile {
                path: entry.path.as_deref(),
                lines: entry.lines.as_slice(),
            }),
        }
    }
}

pub(super) fn could_have_evidence(units: &[Unit]) -> bool {
    units.iter().filter_map(Unit::chunk).any(|chunk| {
        [&chunk.removed, &chunk.added]
            .into_iter()
            .any(|text| text.split_inclusive('\n').take(MIN_LINES).count() == MIN_LINES)
    })
}

/// One saturating count of a line's occurrences.
fn bump(count: &mut u8) {
    *count = count.saturating_add(1);
}

/// How one changed file's base and head blobs participate in head witness counting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileCoverage {
    /// Whether this file's removed chunks came from an eligible regular base text blob.
    pub base_from_chunks: bool,
    /// How this file's head blob contributes to head witness counts.
    pub head: HeadCoverage,
}

/// How a changed entry's head blob contributes to head witness counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HeadCoverage {
    /// Deleted, submodule, empty addition, or unchanged regular blob: contributes zero.
    Zero,
    /// Regular text diff whose chunks cover every changed line of the head blob.
    FromChunks,
    /// Unaccounted entry: read `file.new.oid` and scan its lines directly.
    Scan,
}

/// Per-line multiplicities and coverage flags collected while scanning a revision's chunks.
#[derive(Default)]
struct Candidate {
    removed: u8,
    added: u8,
    base_covered: bool,
    head_from_chunks: bool,
}

/// Witness counts and coverage flags for one candidate removed once and added once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WitnessCount {
    base: u8,
    head: u8,
    base_covered: bool,
    head_from_chunks: bool,
}

/// Counts head witness occurrences in one changed entry by reading its head blob from Git.
fn scan_head_file(
    file: &FileChange,
    counts: &mut HashMap<String, WitnessCount>,
    blobs: &mut LazyBlobs,
) -> Result<(), Error> {
    let Some(new) = &file.new else {
        return Ok(());
    };
    if matches!(new.mode.entry_type(), EntryType::Submodule) {
        return Ok(());
    }
    if let Blob::Content(bytes) = blobs.read(&new.oid)?
        && text(&bytes)
    {
        for line in lines(&bytes).flatten() {
            if let Some(count) = counts.get_mut(line.trim()) {
                bump(&mut count.head);
            }
        }
    }
    Ok(())
}

/// Counts head witness occurrences unconditionally across every changed entry in the domain.
fn scan_all_head_files(
    files: &[FileChange],
    counts: &mut HashMap<String, WitnessCount>,
    blobs: &mut LazyBlobs,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), Error> {
    for file in files {
        check_cancelled(cancelled)?;
        scan_head_file(file, counts, blobs)?;
    }
    Ok(())
}

/// Witness candidates and copy-anchor presence extracted from a revision's chunks.
struct ChunkEvidence {
    counts: HashMap<String, WitnessCount>,
    has_copy_anchor: bool,
}

/// Collects witness candidates (trimmed anchorable lines removed once and added once) and whether
/// any non-formatting-only chunk can anchor a copy.
fn collect_chunk_evidence(
    units: &[Unit],
    coverage: &[FileCoverage],
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<ChunkEvidence>, Error> {
    let mut sides: HashMap<&str, Candidate> = HashMap::new();
    let mut wanted = false;
    let mut has_copy_anchor = false;
    for unit in units {
        check_cancelled(cancelled)?;
        let Some(chunk) = unit.chunk() else {
            continue;
        };
        let (removed, added) = (split_lines(&chunk.removed), split_lines(&chunk.added));
        wanted |= removed.len() >= MIN_LINES || added.len() >= MIN_LINES;
        let file = coverage.get(unit.file).copied();
        let base_covered = file.is_some_and(|file| file.base_from_chunks);
        let head_from_chunks = file.is_some_and(|file| file.head == HeadCoverage::FromChunks);
        for line in removed
            .iter()
            .map(|line| line.trim())
            .filter(|line| anchorable(line))
        {
            let entry = sides.entry(line).or_default();
            bump(&mut entry.removed);
            entry.base_covered = base_covered;
        }
        for line in added
            .iter()
            .map(|line| line.trim())
            .filter(|line| anchorable(line))
        {
            let entry = sides.entry(line).or_default();
            bump(&mut entry.added);
            entry.head_from_chunks = head_from_chunks;
        }
        if !unit.formatting_only() && added.len() >= MIN_LINES {
            has_copy_anchor |= added.iter().any(|line| anchorable(line));
        }
    }
    if !wanted {
        return Ok(None);
    }
    let counts: HashMap<String, WitnessCount> = sides
        .into_iter()
        .filter(|(_, side)| side.removed == 1 && side.added == 1)
        .map(|(line, side)| {
            (
                line.to_owned(),
                WitnessCount {
                    base: 0,
                    head: 0,
                    base_covered: side.base_covered,
                    head_from_chunks: side.head_from_chunks,
                },
            )
        })
        .collect();
    // Only an anchorable added line can find a copy; blank and bracket lines cannot.
    if counts.is_empty() && !has_copy_anchor {
        return Ok(None);
    }
    Ok(Some(ChunkEvidence {
        counts,
        has_copy_anchor,
    }))
}

/// The evidence the base tree and the head blobs of the changed entries give: the witnesses,
/// and where the base holds the added lines.
#[derive(Default)]
pub(super) struct BaseLines {
    /// Each line that may be a witness, trimmed, with how often the base tree holds it and how
    /// often the head blobs of the changed entries do.
    counts: HashMap<String, WitnessCount>,
    origins: CopyOrigins,
}

impl BaseLines {
    /// Reads the evidence for the chunks of `units`, the changes `files` make to `base`.
    ///
    /// Skips the base tree when no witness or copy is possible, and reads head blobs only
    /// when a witness candidate occurs exactly once in the base and an entry is unaccounted.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot list the tree or read a blob.
    pub(super) fn scan(
        scope: &BaseScope<'_>,
        blobs: &mut LazyBlobs,
        files: &[FileChange],
        coverage: &[FileCoverage],
        units: &[Unit],
    ) -> Result<Self, Error> {
        let Some(ChunkEvidence {
            mut counts,
            has_copy_anchor,
        }) = collect_chunk_evidence(units, coverage, scope.cancelled)?
        else {
            return Ok(Self::default());
        };
        let indexed = match scope.index {
            Some(index) => {
                check_cancelled(scope.cancelled)?;
                index.get_or_build(scope.base, blobs, scope.base_obsolete)?
            }
            None => None,
        };
        check_cancelled(scope.cancelled)?;
        let origins = if let Some(index) = indexed {
            for (text, count) in &mut counts {
                count.base = index.count(text);
            }
            if has_copy_anchor {
                CopyOrigins::Indexed(index)
            } else {
                CopyOrigins::Empty
            }
        } else {
            let mut scanned = if has_copy_anchor {
                ScannedOrigins::from_units(units, scope.cancelled)?
            } else {
                ScannedOrigins::default()
            };
            scan_scope(scope, blobs, |path, bytes| {
                scanned.add(path, bytes, &mut counts);
            })?;
            scanned.keep_origins();
            if has_copy_anchor {
                CopyOrigins::Scanned(scanned)
            } else {
                CopyOrigins::Empty
            }
        };
        let mut evidence = Self { counts, origins };
        evidence.counts.retain(|_, count| count.base == 1);
        if evidence.counts.is_empty() {
            return Ok(evidence);
        }
        let checkpoints = Checkpoints::new(scope.cancelled);
        let mut shortcut = coverage.len() == files.len();
        if shortcut {
            for count in evidence.counts.values() {
                checkpoints.step()?;
                if !count.base_covered {
                    shortcut = false;
                    break;
                }
            }
        }
        if shortcut {
            for count in evidence.counts.values_mut() {
                checkpoints.step()?;
                if count.head_from_chunks {
                    bump(&mut count.head);
                }
            }
            for (file, file_coverage) in files.iter().zip(coverage) {
                if file_coverage.head == HeadCoverage::Scan {
                    check_cancelled(scope.cancelled)?;
                    scan_head_file(file, &mut evidence.counts, blobs)?;
                }
            }
        } else {
            scan_all_head_files(files, &mut evidence.counts, blobs, scope.cancelled)?;
        }
        Ok(evidence)
    }

    /// Whether the trimmed line of code `text` is a witness: it occurs exactly once in the base
    /// tree and exactly once in the head tree.
    pub(super) fn witness(&self, text: &str) -> bool {
        self.counts
            .get(text)
            .is_some_and(|count| count.base == 1 && count.head == 1)
    }

    /// The interned exact-line ID of each of `lines`, or `None` for a line absent from the base.
    fn ids(&self, lines: &[&str]) -> Vec<Option<LineId>> {
        lines
            .iter()
            .map(|&line| self.origins.exact_id(line))
            .collect()
    }

    /// Whether the base holds this run exactly once, checked from its rarest anchor.
    fn unique_origin(
        &self,
        ids: &[Option<LineId>],
        checkpoints: &Checkpoints<'_>,
    ) -> Result<bool, Error> {
        let mut rarest: Option<(usize, &[BaseLine])> = None;
        for (offset, &id) in ids.iter().enumerate() {
            checkpoints.step()?;
            let Some(id) = id else {
                return Ok(false);
            };
            if let Some(positions) = self.origins.anchors(id)
                && rarest.is_none_or(|(_, previous)| positions.len() < previous.len())
            {
                rarest = Some((offset, positions));
            }
        }
        let Some((offset, positions)) = rarest else {
            return Ok(false);
        };
        let mut found = false;
        'origins: for position in positions {
            checkpoints.step()?;
            let Some(start) = (position.line as usize).checked_sub(offset) else {
                continue;
            };
            let Some(lines) = self
                .origins
                .origin(position.file)
                .and_then(|file| file.lines.get(start..start + ids.len()))
            else {
                continue;
            };
            for (line, id) in lines.iter().zip(ids) {
                checkpoints.step()?;
                if *line != *id {
                    continue 'origins;
                }
            }
            if found {
                return Ok(false);
            }
            found = true;
        }
        Ok(found)
    }

    /// The copies among the added lines of `units` that no move of `moves` brings in and that
    /// `stays` does not say may have stayed, in unit and line order.
    pub(super) fn copies(
        &self,
        units: &[Unit],
        moves: &[Move],
        stays: impl Fn(UnitIndex) -> Vec<bool>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<Copied>, Error> {
        if matches!(self.origins, CopyOrigins::Empty) {
            return Ok(Vec::new());
        }
        let mut copies = Vec::new();
        let checkpoints = Checkpoints::new(cancelled);
        for (index, unit) in units.iter().enumerate() {
            check_cancelled(cancelled)?;
            let (UnitKind::Chunk(chunk), false) = (&unit.kind, unit.formatting_only()) else {
                continue;
            };
            let lines = split_lines(&chunk.added);
            if lines.len() < MIN_LINES {
                continue;
            }
            let unit_index = UnitIndex::new(index);
            let mut free: Vec<bool> = stays(unit_index).iter().map(|stays| !stays).collect();
            free.resize(lines.len(), true);
            for found in moves.iter().filter(|found| found.target.unit == unit_index) {
                let taken = found.target.offset..found.target.offset + found.target.len;
                if let Some(taken) = free.get_mut(taken) {
                    taken.fill(false);
                }
            }
            let ids = self.ids(&lines);
            let mut runs = self.runs(&ids, &lines, &free, &checkpoints)?;
            // The longest runs first, so a copy found whole is not cut by a shorter one.
            runs.sort_by_key(|run| (Reverse(run.target.len()), run.target.start));
            let mut accepted: BTreeMap<usize, Run<'_>> = BTreeMap::new();
            for run in runs {
                checkpoints.step()?;
                // Accepted runs are disjoint, so only the last one starting before this run
                // ends can overlap it.
                let overlaps = accepted
                    .range(..run.target.end)
                    .next_back()
                    .is_some_and(|(_, other)| run.target.start < other.target.end);
                if !overlaps {
                    accepted.insert(run.target.start, run);
                }
            }
            for run in accepted.into_values() {
                copies.push(Copied {
                    target: MoveSide {
                        unit: unit_index,
                        offset: run.target.start,
                        len: run.target.len(),
                    },
                    origin: Origin {
                        path: run.path.to_owned(),
                        lines: LineRange {
                            start: run.origin_line,
                            len: run.target.len(),
                        },
                    },
                });
            }
        }
        Ok(copies)
    }

    /// The maximal runs of the `free` lines among `lines`, interned as `ids`, that the base holds
    /// byte for byte, at least [`MIN_LINES`] long with [`MIN_TOKENS`] and a line of code, whose
    /// exact text the base holds only once.
    fn runs(
        &self,
        ids: &[Option<LineId>],
        lines: &[&str],
        free: &[bool],
        checkpoints: &Checkpoints<'_>,
    ) -> Result<Vec<Run<'_>>, Error> {
        let anchor = |line: usize| {
            if free.get(line).copied() != Some(true) {
                return None;
            }
            let id = (*ids.get(line)?)?;
            self.origins.anchors(id)
        };
        let mut runs = Vec::new();
        for line in 0..ids.len() {
            checkpoints.step()?;
            let Some(found) = anchor(line) else {
                continue;
            };
            'occurrences: for &start in found {
                checkpoints.step()?;
                let Some(origin) = self.origins.origin(start.file) else {
                    continue;
                };
                let Some(path) = origin.path else {
                    continue;
                };
                // Whether added line `added_line` and origin line `base_line` both match.
                let same = |added_line: usize, base_line: usize| {
                    free.get(added_line).copied() == Some(true)
                        && ids.get(added_line).copied().flatten().is_some_and(|id| {
                            origin.lines.get(base_line).copied().flatten() == Some(id)
                        })
                };
                let start_line = start.line as usize;
                // Walk back to the first line of the run; one with an earlier anchor is found
                // from that.
                let mut back = 0;
                while line > back && start_line > back {
                    checkpoints.step()?;
                    if !same(line - back - 1, start_line - back - 1) {
                        break;
                    }
                    if anchor(line - back - 1).is_some() {
                        continue 'occurrences;
                    }
                    back += 1;
                }
                let (first, origin_line) = (line - back, start_line - back);
                let mut len = 0;
                while same(first + len, origin_line + len) {
                    checkpoints.step()?;
                    len += 1;
                }
                let target = first..first + len;
                let (Some(run_ids), Some(run_lines)) =
                    (ids.get(target.clone()), lines.get(target.clone()))
                else {
                    continue;
                };
                if len >= MIN_LINES
                    && has_code(run_lines, checkpoints)?
                    && self.unique_origin(run_ids, checkpoints)?
                {
                    runs.push(Run {
                        target,
                        path,
                        origin_line,
                    });
                }
            }
        }
        Ok(runs)
    }
}

/// Whether this run contains code and enough tokens to be a copy.
fn has_code(lines: &[&str], checkpoints: &Checkpoints<'_>) -> Result<bool, Error> {
    let (mut code, mut tokens) = (false, 0);
    for line in lines {
        checkpoints.step()?;
        code |= anchorable(line);
        // Line endings separate tokens, so each line can be counted on its own.
        if tokens < MIN_TOKENS {
            tokens += generic_tokens(line).len();
        }
        if code && tokens >= MIN_TOKENS {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A run of added lines the base holds once.
struct Run<'a> {
    /// The added lines, as offsets into their chunk's added lines.
    target: Range<usize>,
    /// The base path that holds the run.
    path: &'a str,
    /// The first line of the run in that base file.
    origin_line: usize,
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::Arc;

    use color_eyre::eyre;
    use indoc::{formatdoc, indoc};

    use super::{
        BaseLines, BaseScope, CopyOrigins, LazyBlobs, LineId, MAX_ANCHOR_OCCURRENCES,
        ScannedOrigins, WitnessCount, bump, collect_chunk_evidence, scan_all_head_files,
        scan_scope,
    };
    use crate::analysis::base_index::SharedBaseIndex;
    use crate::analysis::build::analyze_diff;
    use crate::analysis::{Alignment, Chunk, EntrySide, FileChange, Proof, Unit, UnitKind};
    use crate::git::{ChangeStatus, MAX_TEXT_BLOB_BYTES, Repo};
    use crate::ids::ObjectId;
    use crate::testing::{committed, git, stage_mode_bytes};

    const CODE: &str = indoc! {"
        let key = record(0);
        let value = lookup(key);
        store(key, value);
    "};

    fn units(old: &str, new: &str) -> Vec<Unit> {
        Chunk::between(old, new)
            .into_iter()
            .map(|chunk| Unit {
                file: 0,
                kind: UnitKind::Chunk(chunk),
                proof: Proof::Unproven,
                moved: false,
            })
            .collect()
    }

    #[test]
    fn a_deletion_without_evidence_skips_the_base_tree() -> eyre::Result<()> {
        let dir = committed(&[("original.txt", CODE)])?;
        let repo = Repo::discover(dir.path())?;
        let missing = ObjectId::parse(&"1".repeat(40))?;
        let mut blobs = LazyBlobs::new(&repo);

        let scope = BaseScope {
            base: &missing,
            index: None,
            cancelled: &|| false,
            base_obsolete: &|_| false,
        };
        BaseLines::scan(&scope, &mut blobs, &[], &[], &units(CODE, ""))?;
        Ok(())
    }

    /// Added lines that can anchor nothing, such as blank ones, leave the base tree unread.
    #[test]
    fn blank_additions_skip_the_base_tree() -> eyre::Result<()> {
        let dir = committed(&[("original.txt", CODE)])?;
        let repo = Repo::discover(dir.path())?;
        let missing = ObjectId::parse(&"1".repeat(40))?;
        let mut blobs = LazyBlobs::new(&repo);

        let scope = BaseScope {
            base: &missing,
            index: None,
            cancelled: &|| false,
            base_obsolete: &|_| false,
        };
        BaseLines::scan(&scope, &mut blobs, &[], &[], &units("", "\n\n\n"))?;
        Ok(())
    }

    #[test]
    fn a_copy_only_addition_skips_the_head_blobs() -> eyre::Result<()> {
        let dir = committed(&[("original.txt", CODE)])?;
        let repo = Repo::discover(dir.path())?;
        let base = ObjectId::parse(&git(dir.path(), &["rev-parse", "HEAD"])?)?;
        let files = [FileChange {
            old: None,
            new: Some(EntrySide {
                path: "added.txt".to_owned(),
                mode: serde_json::from_value(serde_json::json!(0o100_644))?,
                oid: ObjectId::parse(&"1".repeat(40))?,
                link_target: None,
            }),
            status: ChangeStatus::Added,
            language: None,
            noise: None,
            formatting_only: false,
            units: Vec::new(),
        }];
        let mut blobs = LazyBlobs::new(&repo);
        let units = units("", CODE);

        let scope = BaseScope {
            base: &base,
            index: None,
            cancelled: &|| false,
            base_obsolete: &|_| false,
        };
        let evidence = BaseLines::scan(&scope, &mut blobs, &files, &[], &units)?;

        assert_eq!(
            evidence
                .copies(&units, &[], |_| Vec::new(), &|| false)?
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn cancellation_interrupts_the_exact_scan_of_a_contended_index() -> eyre::Result<()> {
        let dir = committed(&[("original.txt", CODE)])?;
        let repo = Repo::discover(dir.path())?;
        let base = ObjectId::parse(&git(dir.path(), &["rev-parse", "HEAD"])?)?;
        let index = SharedBaseIndex::default();
        let scope = BaseScope {
            base: &base,
            index: Some(&index),
            cancelled: &|| index.contentions() > 0,
            base_obsolete: &|_| false,
        };

        // A copy-only addition has no witnesses, so there are no head reads to cancel later.
        let cancelled = index.while_locked(|| {
            BaseLines::scan(
                &scope,
                &mut LazyBlobs::new(&repo),
                &[],
                &[],
                &units("", CODE),
            )
        });
        assert_eq!(index.contentions(), 1);
        assert!(matches!(cancelled, Err(crate::Error::AnalysisCancelled)));
        Ok(())
    }

    #[test]
    fn a_borrowed_base_index_stays_in_the_slot_during_another_bases_scan() -> eyre::Result<()> {
        let first = committed(&[("first.txt", CODE)])?;
        let second = committed(&[("second.txt", CODE)])?;
        let first_repo = Repo::discover(first.path())?;
        let second_repo = Repo::discover(second.path())?;
        let first_base = ObjectId::parse(&git(first.path(), &["rev-parse", "HEAD"])?)?;
        let second_base = ObjectId::parse(&git(second.path(), &["rev-parse", "HEAD"])?)?;
        let index = SharedBaseIndex::default();
        let mut first_blobs = LazyBlobs::new(&first_repo);
        let scope = BaseScope {
            base: &second_base,
            index: Some(&index),
            cancelled: &|| false,
            base_obsolete: &|_| false,
        };
        let units = units("", CODE);
        let mut second_blobs = LazyBlobs::new(&second_repo);
        {
            let borrowed = index
                .get_or_build(&first_base, &mut first_blobs, &|_| false)?
                .ok_or_else(|| eyre::eyre!("missing first index"))?;
            let evidence = BaseLines::scan(&scope, &mut second_blobs, &[], &[], &units)?;
            assert!(matches!(evidence.origins, CopyOrigins::Scanned(_)));
            let copies = evidence.copies(&units, &[], |_| Vec::new(), &|| false)?;
            assert_eq!(copies.len(), 1);
            assert_eq!(copies[0].origin.path, "second.txt");
            let still_kept = index
                .get_or_build(&first_base, &mut first_blobs, &|_| false)?
                .ok_or_else(|| eyre::eyre!("missing borrowed index"))?;
            assert!(Arc::ptr_eq(&borrowed, &still_kept));
        }

        let evidence = BaseLines::scan(&scope, &mut second_blobs, &[], &[], &units)?;
        assert!(matches!(evidence.origins, CopyOrigins::Indexed(_)));
        assert_eq!(index.summary_reads(), Some(0));
        Ok(())
    }

    #[test]
    fn cancellation_interrupts_the_copy_walk_and_origin_verification() -> eyre::Result<()> {
        let added = [CODE, &"\n".repeat(4096)].concat();
        let units = units("", &added);
        let mut scanned = ScannedOrigins::from_units(&units, &|| false)?;
        for index in 0..MAX_ANCHOR_OCCURRENCES {
            scanned.add(
                Some(format!("origin-{index}.txt")),
                added.as_bytes(),
                &mut HashMap::new(),
            );
        }
        let evidence = BaseLines {
            origins: CopyOrigins::Scanned(scanned),
            ..BaseLines::default()
        };
        let checks = std::cell::Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() == 3
        };
        assert!(matches!(
            evidence.copies(&units, &[], |_| Vec::new(), &cancelled),
            Err(crate::Error::AnalysisCancelled)
        ));

        let ids = evidence.ids(&crate::text::split_lines(&added));
        let calls_before_comparison = (ids.len() + 1).div_ceil(super::Checkpoints::INTERVAL);
        checks.set(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() > calls_before_comparison
        };
        assert!(matches!(
            evidence.unique_origin(&ids, &super::Checkpoints::new(&cancelled)),
            Err(crate::Error::AnalysisCancelled)
        ));
        assert!(!evidence.unique_origin(&ids, &super::Checkpoints::new(&|| false))?);
        Ok(())
    }

    #[test]
    fn only_copy_anchors_keep_base_file_lines() -> eyre::Result<()> {
        let blank = LineId::from_index(0).ok_or_else(|| eyre::eyre!("blank line id"))?;
        let common = LineId::from_index(1).ok_or_else(|| eyre::eyre!("common line id"))?;
        let mut scanned = ScannedOrigins {
            interned: [("\n".to_owned(), blank), ("common();\n".to_owned(), common)].into(),
            occurrences: vec![None, Some(Vec::new())],
            files: Vec::new(),
        };
        scanned.add(
            Some("common.txt".to_owned()),
            "common();\n".repeat(MAX_ANCHOR_OCCURRENCES + 1).as_bytes(),
            &mut HashMap::new(),
        );
        let kept = scanned.files.len();

        scanned.add(Some("blank.txt".to_owned()), b"\n", &mut HashMap::new());
        scanned.add(
            Some("saturated.txt".to_owned()),
            b"common();\n",
            &mut HashMap::new(),
        );

        assert_eq!(scanned.files.len(), kept);
        scanned.keep_origins();
        assert!(scanned.files.iter().all(|file| file.lines.is_empty()));
        Ok(())
    }

    /// Indexed copy origins match the exact scan across non-anchorable lines, line endings,
    /// saturated anchors, mixed new/copied chunks, and repeated queries against the same base.
    #[test]
    fn indexed_copy_origins_match_exact_scan() -> eyre::Result<()> {
        let common = "common_helper_call(ctx, state, limit);";
        // Include blank lines, lone braces, a saturated anchor, and a CRLF line ending.
        let structured_origin = formatdoc! {"
            header_ignored();
            let alpha = compute_value(input, config, context);

            {{
            {common}
            }}
            let omega = finish_value(alpha, output);
        "}
        .replacen(
            "finish_value(alpha, output);\n",
            "finish_value(alpha, output);\r\n",
            1,
        );
        let saturated_blob = format!("{common}\n").repeat(MAX_ANCHOR_OCCURRENCES + 2);
        let braces_only = indoc! {"

            {
            }
        "};
        let dir = committed(&[
            ("structured.rs", &structured_origin),
            ("saturated.rs", &saturated_blob),
            ("braces_only.rs", braces_only),
        ])?;
        let repo = Repo::discover(dir.path())?;
        let base = ObjectId::parse(&git(dir.path(), &["rev-parse", "HEAD"])?)?;
        let index = SharedBaseIndex::default();

        // Mix lines absent from the base with a copy bridging blank lines, braces, and CRLF.
        let matching_chunk = formatdoc! {"
            brand_new_prefix(0);
            let alpha = compute_value(input, config, context);

            {{
            {common}
            }}
            let omega = finish_value(alpha, output);
            brand_new_suffix(1);
        "}
        .replacen(
            "finish_value(alpha, output);\n",
            "finish_value(alpha, output);\r\n",
            1,
        );
        let mismatched_ending = formatdoc! {"
            let alpha = compute_value(input, config, context);

            {{
            {common}
            }}
            let omega = finish_value(alpha, output);
        "};
        let mixed_units: Vec<Unit> = units("", &matching_chunk)
            .into_iter()
            .chain(units("", &mismatched_ending))
            .collect();

        let indexed_scope = BaseScope {
            base: &base,
            index: Some(&index),
            cancelled: &|| false,
            base_obsolete: &|_| false,
        };
        let scanned_scope = BaseScope {
            base: &base,
            index: None,
            cancelled: &|| false,
            base_obsolete: &|_| false,
        };

        let indexed = BaseLines::scan(
            &indexed_scope,
            &mut LazyBlobs::new(&repo),
            &[],
            &[],
            &mixed_units,
        )?;
        let scanned = BaseLines::scan(
            &scanned_scope,
            &mut LazyBlobs::new(&repo),
            &[],
            &[],
            &mixed_units,
        )?;

        let indexed_copies = indexed.copies(&mixed_units, &[], |_| Vec::new(), &|| false)?;
        let scanned_copies = scanned.copies(&mixed_units, &[], |_| Vec::new(), &|| false)?;
        assert_eq!(indexed_copies, scanned_copies);
        // The CRLF copy covers all 6 lines; the LF mismatch stops before the trailing line.
        assert_eq!(indexed_copies.len(), 2);
        assert_eq!(indexed_copies[0].origin.path, "structured.rs");
        assert_eq!(indexed_copies[0].origin.lines.start, 1);
        assert_eq!(indexed_copies[0].origin.lines.len, 6);
        assert_eq!(indexed_copies[1].origin.path, "structured.rs");
        assert_eq!(indexed_copies[1].origin.lines.start, 1);
        assert_eq!(indexed_copies[1].origin.lines.len, 5);

        let mut blobs = LazyBlobs::new(&repo);
        let warm = BaseLines::scan(&indexed_scope, &mut blobs, &[], &[], &mixed_units)?;
        assert_eq!(
            warm.copies(&mixed_units, &[], |_| Vec::new(), &|| false)?,
            scanned_copies
        );
        assert!(!blobs.reader_started());
        Ok(())
    }

    /// A count of a line's occurrences stops at its largest value rather than wrapping, so a
    /// line held more often than it can count is never taken for one held once.
    #[test]
    fn counts_saturate() {
        let mut count = 0;
        for _ in 0..300 {
            bump(&mut count);
        }
        assert_eq!(count, u8::MAX);
    }

    fn stage_commit(
        dir: &Path,
        message: &str,
        entries: &[(&str, &str, &[u8])],
    ) -> eyre::Result<ObjectId> {
        let entries: Vec<_> = entries
            .iter()
            .map(|&(mode, path, bytes)| (mode, Path::new(path), bytes))
            .collect();
        stage_mode_bytes(dir, &entries)?;
        git(dir, &["commit", "--quiet", "--no-verify", "-m", message])?;
        Ok(ObjectId::parse(&git(dir, &["rev-parse", "HEAD"])?)?)
    }

    fn count_pairs(counts: &HashMap<String, WitnessCount>) -> HashMap<String, (u8, u8)> {
        counts
            .iter()
            .map(|(line, count)| (line.clone(), (count.base, count.head)))
            .collect()
    }

    /// Independently scans the base tree and every changed head blob without using `FileCoverage`.
    fn full_head_scan(
        repo: &Repo,
        base: &ObjectId,
        files: &[FileChange],
        units: &[Unit],
    ) -> eyre::Result<HashMap<String, (u8, u8)>> {
        let mut counts = collect_chunk_evidence(units, &[], &|| false)?
            .map_or_else(HashMap::new, |evidence| evidence.counts);
        let scope = BaseScope {
            base,
            index: None,
            cancelled: &|| false,
            base_obsolete: &|_| false,
        };
        let mut blobs = LazyBlobs::new(repo);
        scan_scope(&scope, &mut blobs, |_, bytes| {
            for line in super::lines(bytes).flatten() {
                if let Some(count) = counts.get_mut(line.trim()) {
                    bump(&mut count.base);
                }
            }
        })?;
        counts.retain(|_, count| count.base == 1);
        scan_all_head_files(files, &mut counts, &mut blobs, &|| false)?;
        Ok(count_pairs(&counts))
    }

    /// Runs [`BaseLines::scan`] with builder coverage and verifies exact `(base, head)` counts
    /// against [`full_head_scan`].
    fn check_head_witnesses_against_full_scan(
        repo: &Repo,
        base: &ObjectId,
        head: &ObjectId,
        index: Option<&SharedBaseIndex>,
    ) -> eyre::Result<(BaseLines, bool)> {
        let draft = analyze_diff(repo, base, head, Alignment::Code, None)?;
        let scope = BaseScope {
            base,
            index,
            cancelled: &|| false,
            base_obsolete: &|_| false,
        };
        let mut blobs = LazyBlobs::new(repo);
        let shortcut = BaseLines::scan(
            &scope,
            &mut blobs,
            draft.files(),
            draft.coverage(),
            draft.units(),
        )?;
        assert_eq!(
            count_pairs(&shortcut.counts),
            full_head_scan(repo, base, draft.files(), draft.units())?
        );
        Ok((shortcut, blobs.reader_started()))
    }

    /// Accounted changes (moves, symlink-to-text replacement, formatting-only, noise/lockfile,
    /// pure rename, mode change, empty addition, CRLF, and missing final newline) derive exact
    /// `(1, 1)` counts without starting a head blob reader and match an independent full scan.
    #[test]
    fn head_witness_shortcut_matches_full_scan_on_accounted_changes() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        git(root, &["init", "--quiet", "--initial-branch=main"])?;

        let moved_body = indoc! {"
            let witness_alpha = compute_primary(seed);
            let witness_beta = combine_secondary(witness_alpha);
            emit_result(witness_beta);
        "};
        let link_moved = "let link_witness = from_symlink(7);";
        let source_base = formatdoc! {"
            fn keep_source() {{}}
            {moved_body}
            {link_moved}
        "};
        let formatted_base = indoc! {"
            fn reformat(a: u32, b: u32) {
            let formatted_witness = a + b;
            }
        "};
        let formatted_head = indoc! {"
            fn reformat(a: u32, b: u32) {
                let formatted_witness = a + b;
            }
        "};
        let base = stage_commit(
            root,
            "base",
            &[
                ("100644", "source.rs", source_base.as_bytes()),
                ("100644", "target.rs", b"fn keep_target() {}\n"),
                ("120000", "was_link.rs", b"old_target"),
                ("100644", "formatted.rs", formatted_base.as_bytes()),
                ("100644", "Cargo.lock", b"name = \"lock_witness_crate\"\n"),
                ("100644", "before_rename.txt", b"stay_same\n"),
                ("100644", "script.sh", b"echo unchanged\n"),
                ("100644", "crlf.txt", b"let crlf_witness = check(1);\r\n"),
                ("100644", "no_eof.txt", b"let eof_witness = check(2);"),
            ],
        )?;

        let target_head = formatdoc! {"
            fn keep_target() {{}}
            {moved_body}
        "};
        git(
            root,
            &["update-index", "--force-remove", "before_rename.txt"],
        )?;
        let head = stage_commit(
            root,
            "head",
            &[
                ("100644", "source.rs", b"fn keep_source() {}\n"),
                ("100644", "target.rs", target_head.as_bytes()),
                (
                    "100644",
                    "was_link.rs",
                    b"let link_witness = from_symlink(7);\n",
                ),
                ("100644", "formatted.rs", formatted_head.as_bytes()),
                ("100644", "Cargo.lock", b"  name = \"lock_witness_crate\"\n"),
                ("100644", "after_rename.txt", b"stay_same\n"),
                ("100755", "script.sh", b"echo unchanged\n"),
                ("100644", "empty.txt", b""),
                ("100644", "crlf.txt", b"let crlf_witness = check(1);\n"),
                ("100644", "no_eof.txt", b"let eof_witness = check(2);\n"),
            ],
        )?;

        let repo = Repo::discover(root)?;
        let index = SharedBaseIndex::default();
        // Warm the base index first so any reader startup during the check must come from head.
        assert!(
            index
                .get_or_build(&base, &mut LazyBlobs::new(&repo), &|_| false)?
                .is_some()
        );
        let (evidence, reader_started) =
            check_head_witnesses_against_full_scan(&repo, &base, &head, Some(&index))?;
        let counts = count_pairs(&evidence.counts);
        for line in [
            "let witness_alpha = compute_primary(seed);",
            link_moved,
            "let formatted_witness = a + b;",
            r#"name = "lock_witness_crate""#,
            "let crlf_witness = check(1);",
            "let eof_witness = check(2);",
        ] {
            assert_eq!(counts.get(line), Some(&(1, 1)), "candidate {line}");
            assert!(evidence.witness(line), "witness {line}");
        }
        assert!(!reader_started);
        Ok(())
    }

    /// A unique base line moved to a destination and independently duplicated in an opaque or
    /// symlink head blob is scanned directly and matches an independent full scan across all
    /// opaque and symlink cases, asserting `(1, 2)` when counted and `(1, 1)` when excluded.
    #[test]
    fn head_witness_shortcut_scans_opaque_and_symlink_head_blobs() -> eyre::Result<()> {
        let witness_line = "let unique_moved_witness = compute_unique_token(42);";
        let moved_block = formatdoc! {"
            {witness_line}
            let companion_a = step_one(unique_moved_witness);
            let companion_b = step_two(companion_a);
        "};
        let source_base = formatdoc! {"
            fn source_header() {{}}
            {moved_block}
        "};
        let target_head = formatdoc! {"
            fn target_header() {{}}
            {moved_block}
        "};

        let oversized_len = usize::try_from(MAX_TEXT_BLOB_BYTES)? + 64;
        let mut oversized_with_witness = format!("{witness_line}\n").into_bytes();
        oversized_with_witness.resize(oversized_len, b'a');
        let oversized_base_filler = vec![b'z'; oversized_len];
        let mixed_utf8 = [b"\xff\xfe\n", witness_line.as_bytes(), b"\n"].concat();
        let ascii_pdf = [b"%PDF-1.4\n", witness_line.as_bytes(), b"\n"].concat();
        let nul_binary = [b"\x00\x01\x02\n", witness_line.as_bytes(), b"\n"].concat();
        let shrunk_text = format!("{witness_line}\n");

        // Writing `("120000", "source.rs", ...)` last replaces the regular source file in place.
        let cases = [
            (
                "mixed_utf8",
                None,
                ("100644", "mixed.txt", &mixed_utf8[..]),
                2_u8,
            ),
            ("ascii_pdf", None, ("100644", "doc.pdf", &ascii_pdf[..]), 2),
            (
                "nul_binary",
                None,
                ("100644", "blob.bin", &nul_binary[..]),
                1,
            ),
            (
                "symlink",
                None,
                ("120000", "alias", witness_line.as_bytes()),
                2,
            ),
            (
                "file_replaced_by_symlink",
                None,
                ("120000", "source.rs", witness_line.as_bytes()),
                2,
            ),
            (
                "oversized_head",
                None,
                ("100644", "huge.txt", &oversized_with_witness[..]),
                1,
            ),
            (
                "oversized_base_shrunk_to_text",
                Some(("100644", "shrunk.txt", &oversized_base_filler[..])),
                ("100644", "shrunk.txt", shrunk_text.as_bytes()),
                2,
            ),
        ];

        for (name, base_extra, head_extra, expected_head) in cases {
            let dir = tempfile::tempdir()?;
            let root = dir.path();
            git(root, &["init", "--quiet", "--initial-branch=main"])?;
            let mut base_entries = vec![
                ("100644", "source.rs", source_base.as_bytes()),
                ("100644", "target.rs", b"fn target_header() {}\n"),
            ];
            if let Some(extra) = base_extra {
                base_entries.push(extra);
            }
            let base = stage_commit(root, "base", &base_entries)?;
            let head = stage_commit(
                root,
                "head",
                &[
                    ("100644", "source.rs", b"fn source_header() {}\n"),
                    ("100644", "target.rs", target_head.as_bytes()),
                    head_extra,
                ],
            )?;

            let repo = Repo::discover(root)?;
            let (evidence, _) = check_head_witnesses_against_full_scan(&repo, &base, &head, None)?;
            assert_eq!(
                count_pairs(&evidence.counts).get(witness_line),
                Some(&(1, expected_head)),
                "{name}"
            );
            assert_eq!(evidence.witness(witness_line), expected_head == 1, "{name}");
        }
        Ok(())
    }
}
