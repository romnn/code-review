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
use std::ops::Range;

use super::base_index::{BaseIndex, SharedBaseIndex};
use super::build::LazyBlobs;
use super::{
    Checkpoints, Copied, FileChange, LineRange, Move, MoveSide, Origin, Unit, UnitKind,
    check_cancelled,
};
use crate::error::Error;
use crate::git::{Blob, EntryType, MAX_TEXT_BLOB_BYTES, TreeBlob};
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

/// A line of a file of the base tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BaseLine {
    pub file: usize,
    pub line: usize,
}

/// Owned origin descriptors for the sparse anchors projected into one revision.
pub(super) struct IndexedOrigins(BTreeMap<usize, TreeBlob>);

/// A file of the base tree that holds an anchor for an added line.
struct BaseFile {
    path: Option<String>,
    /// Each line's interned text, `None` for a line no chunk adds. Empty when all anchors
    /// became too common during the scan.
    lines: Vec<Option<u32>>,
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

/// The evidence the base tree and the head blobs of the changed entries give: the witnesses,
/// and where the base holds the added lines.
#[derive(Default)]
pub(super) struct BaseLines {
    /// Each line that may be a witness, trimmed, with how often the base tree holds it and how
    /// often the head blobs of the changed entries do.
    counts: HashMap<String, (u8, u8)>,
    /// Each added line's text, line ending included, by its interned number.
    interned: HashMap<String, u32>,
    files: Vec<BaseFile>,
    /// Where the base holds each interned line, or `None` if it cannot anchor a copy because
    /// it is no code or it occurs too often.
    occurrences: Vec<Option<Vec<BaseLine>>>,
}

impl BaseLines {
    /// Reads the evidence for the chunks of `units`, the changes `files` make to `base`.
    /// Skips the base tree when no witness or copy is possible, and reads head blobs only
    /// when a witness candidate occurs exactly once in the base.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot list the tree or read a blob.
    pub(super) fn scan(
        scope: &BaseScope<'_>,
        blobs: &mut LazyBlobs,
        files: &[FileChange],
        units: &[Unit],
    ) -> Result<Self, Error> {
        let mut sides: HashMap<&str, (usize, usize)> = HashMap::new();
        let mut interned: HashMap<String, u32> = HashMap::new();
        let mut occurrences = Vec::new();
        let mut wanted = false;
        for unit in units {
            check_cancelled(scope.cancelled)?;
            let Some(chunk) = unit.chunk() else {
                continue;
            };
            let (removed, added) = (split_lines(&chunk.removed), split_lines(&chunk.added));
            wanted |= removed.len() >= MIN_LINES || added.len() >= MIN_LINES;
            for (lines, side) in [(&removed, 0), (&added, 1)] {
                for line in lines
                    .iter()
                    .map(|line| line.trim())
                    .filter(|line| anchorable(line))
                {
                    let (removed, added) = sides.entry(line).or_default();
                    *if side == 0 { removed } else { added } += 1;
                }
            }
            if !unit.formatting_only && added.len() >= MIN_LINES {
                for line in added {
                    interned.entry(line.to_owned()).or_insert_with(|| {
                        let next = u32::try_from(occurrences.len()).unwrap_or(u32::MAX);
                        occurrences.push(anchorable(line).then(Vec::new));
                        next
                    });
                }
            }
        }
        if !wanted {
            return Ok(Self::default());
        }
        let mut evidence = Self {
            counts: sides
                .into_iter()
                .filter(|&(_, sides)| sides == (1, 1))
                .map(|(line, _)| (line.to_owned(), (0, 0)))
                .collect(),
            occurrences,
            interned,
            files: Vec::new(),
        };
        // Only an anchorable added line can find a copy; blank and bracket lines cannot.
        if evidence.counts.is_empty() && evidence.occurrences.iter().all(Option::is_none) {
            return Ok(evidence);
        }
        let indexed = match scope.index {
            Some(index) => index.populate(scope, blobs, &mut evidence)?,
            None => false,
        };
        if !indexed {
            scan_scope(scope, blobs, |path, bytes| {
                evidence.add(path, bytes);
            })?;
            evidence.keep_origins();
        }
        evidence.counts.retain(|_, (base, _)| *base == 1);
        if evidence.counts.is_empty() {
            return Ok(evidence);
        }
        for file in files {
            check_cancelled(scope.cancelled)?;
            let Some(new) = &file.new else {
                continue;
            };
            if matches!(new.mode.entry_type(), EntryType::Submodule) {
                continue;
            }
            if let Blob::Content(bytes) = blobs.read(&new.oid)?
                && text(&bytes)
            {
                for line in lines(&bytes).flatten() {
                    if let Some((_, head)) = evidence.counts.get_mut(line.trim()) {
                        bump(head);
                    }
                }
            }
        }
        Ok(evidence)
    }

    /// Projects counts, positions and descriptors without opening any origin blobs.
    pub(super) fn project_index(&mut self, index: &BaseIndex) -> Result<IndexedOrigins, Error> {
        for (text, (base, _)) in &mut self.counts {
            *base = index.count(text);
        }
        let mut origins = BTreeMap::new();
        for (text, &id) in &self.interned {
            let Some(anchor @ Some(_)) = self.occurrences.get_mut(id as usize) else {
                continue;
            };
            *anchor = index.anchors(text);
            for position in anchor.iter().flatten() {
                if let std::collections::btree_map::Entry::Vacant(slot) =
                    origins.entry(position.file)
                {
                    let origin =
                        index
                            .origin(position.file)
                            .ok_or_else(|| Error::UnexpectedOutput {
                                program: "git",
                                command: "ls-tree".to_owned(),
                                detail: format!(
                                    "base index has no origin for entry {}",
                                    position.file
                                ),
                            })?;
                    slot.insert(origin.clone());
                }
            }
        }
        Ok(IndexedOrigins(origins))
    }

    /// Reads the possible origins, including unnamed ones, and remaps the sparse file offsets.
    pub(super) fn read_origins(
        &mut self,
        origins: IndexedOrigins,
        blobs: &mut LazyBlobs,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), Error> {
        let mut remapped = HashMap::with_capacity(origins.0.len());
        for (file, origin) in origins.0 {
            check_cancelled(cancelled)?;
            let Blob::Content(bytes) = blobs.read(&origin.oid)? else {
                return Err(Error::UnexpectedOutput {
                    program: "git",
                    command: "cat-file --batch".to_owned(),
                    detail: format!("indexed origin {} exceeds the blob size limit", origin.oid),
                });
            };
            remapped.insert(file, self.files.len());
            self.add_origin(origin.path, &bytes);
        }
        for position in self.occurrences.iter_mut().flatten().flatten() {
            if let Some(&local) = remapped.get(&position.file) {
                position.file = local;
            }
        }
        Ok(())
    }

    fn add_origin(&mut self, path: Option<String>, bytes: &[u8]) {
        self.files.push(BaseFile {
            path,
            lines: lines(bytes)
                .map(|line| self.interned.get(line?).copied())
                .collect(),
        });
    }

    /// Counts the lines of the base blob `bytes` that may be witnesses and indexes its anchors,
    /// including when its path cannot be named in a copy note.
    fn add(&mut self, path: Option<String>, bytes: &[u8]) {
        let file = self.files.len();
        let mut has_anchor = false;
        for (line, text) in lines(bytes).enumerate() {
            let Some(text) = text else {
                continue;
            };
            if let Some((base, _)) = self.counts.get_mut(text.trim()) {
                bump(base);
            }
            if let Some(anchor) = self
                .interned
                .get(text)
                .and_then(|&id| usize::try_from(id).ok())
                .and_then(|id| self.occurrences.get_mut(id))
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
            if let Some(keep) = anchored.get_mut(position.file) {
                *keep = true;
            }
        }
        for (file, keep) in self.files.iter_mut().zip(anchored) {
            if !keep {
                file.lines = Vec::new();
            }
        }
    }

    /// Whether the trimmed line of code `text` is a witness: it occurs exactly once in the base
    /// tree and exactly once in the head tree.
    pub(super) fn witness(&self, text: &str) -> bool {
        self.counts.get(text) == Some(&(1, 1))
    }

    /// The interned text of each of `lines`, or `None` when one is of no interest.
    fn ids(&self, lines: &[&str]) -> Option<Vec<u32>> {
        lines
            .iter()
            .map(|&line| self.interned.get(line).copied())
            .collect()
    }

    /// Whether the base holds this run exactly once, checked from its rarest anchor.
    fn unique_origin(&self, ids: &[u32], checkpoints: &Checkpoints<'_>) -> Result<bool, Error> {
        let mut rarest: Option<(usize, &[BaseLine])> = None;
        for (offset, &id) in ids.iter().enumerate() {
            checkpoints.step()?;
            if let Some(positions) = self.occurrences.get(id as usize).and_then(Option::as_deref)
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
            let Some(start) = position.line.checked_sub(offset) else {
                continue;
            };
            let Some(lines) = self
                .files
                .get(position.file)
                .and_then(|file| file.lines.get(start..start + ids.len()))
            else {
                continue;
            };
            for (line, id) in lines.iter().zip(ids) {
                checkpoints.step()?;
                if *line != Some(*id) {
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
        let mut copies = Vec::new();
        let checkpoints = Checkpoints::new(cancelled);
        for (index, unit) in units.iter().enumerate() {
            check_cancelled(cancelled)?;
            let (UnitKind::Chunk(chunk), false) = (&unit.kind, unit.formatting_only) else {
                continue;
            };
            let unit_index = UnitIndex::new(index);
            let lines = split_lines(&chunk.added);
            let mut free: Vec<bool> = stays(unit_index).iter().map(|stays| !stays).collect();
            free.resize(lines.len(), true);
            for found in moves.iter().filter(|found| found.target.unit == unit_index) {
                let taken = found.target.offset..found.target.offset + found.target.len;
                if let Some(taken) = free.get_mut(taken) {
                    taken.fill(false);
                }
            }
            let Some(ids) = self.ids(&lines) else {
                continue;
            };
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
        ids: &[u32],
        lines: &[&str],
        free: &[bool],
        checkpoints: &Checkpoints<'_>,
    ) -> Result<Vec<Run<'_>>, Error> {
        let anchor = |line: usize| {
            if free.get(line).copied() != Some(true) {
                return None;
            }
            let id = usize::try_from(*ids.get(line)?).ok()?;
            self.occurrences.get(id)?.as_deref()
        };
        // Whether added line `line` and base line `base` are both of the run.
        let same = |line: usize, base: BaseLine| {
            free.get(line).copied() == Some(true)
                && self
                    .files
                    .get(base.file)
                    .and_then(|file| file.lines.get(base.line).copied().flatten())
                    == ids.get(line).copied()
        };
        let mut runs = Vec::new();
        for line in 0..ids.len() {
            checkpoints.step()?;
            let Some(found) = anchor(line) else {
                continue;
            };
            'occurrences: for &start in found {
                checkpoints.step()?;
                let Some(path) = self
                    .files
                    .get(start.file)
                    .and_then(|file| file.path.as_deref())
                else {
                    continue;
                };
                // Walk back to the first line of the run; one with an earlier anchor is found
                // from that.
                let mut back = 0;
                while line > back && start.line > back {
                    checkpoints.step()?;
                    let before = BaseLine {
                        file: start.file,
                        line: start.line - back - 1,
                    };
                    if !same(line - back - 1, before) {
                        break;
                    }
                    if anchor(line - back - 1).is_some() {
                        continue 'occurrences;
                    }
                    back += 1;
                }
                let (first, origin) = (
                    line - back,
                    BaseLine {
                        file: start.file,
                        line: start.line - back,
                    },
                );
                let mut len = 0;
                while same(
                    first + len,
                    BaseLine {
                        file: origin.file,
                        line: origin.line + len,
                    },
                ) {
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
                        origin_line: origin.line,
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
    use color_eyre::eyre;
    use indoc::indoc;

    use super::{BaseLines, BaseScope, LazyBlobs, MAX_ANCHOR_OCCURRENCES, bump};
    use crate::analysis::base_index::SharedBaseIndex;
    use crate::analysis::{Chunk, EntrySide, FileChange, Unit, UnitKind};
    use crate::git::{ChangeStatus, Repo};
    use crate::ids::ObjectId;
    use crate::testing::{committed, git};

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
                formatting_only: false,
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
        BaseLines::scan(&scope, &mut blobs, &[], &units(CODE, ""))?;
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
        BaseLines::scan(&scope, &mut blobs, &[], &units("", "\n\n\n"))?;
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
        let evidence = BaseLines::scan(&scope, &mut blobs, &files, &units)?;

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
            BaseLines::scan(&scope, &mut LazyBlobs::new(&repo), &[], &units("", CODE))
        });
        assert_eq!(index.contentions(), 1);
        assert!(matches!(cancelled, Err(crate::Error::AnalysisCancelled)));
        Ok(())
    }

    #[test]
    fn cancellation_interrupts_the_copy_walk_and_origin_verification() -> eyre::Result<()> {
        let added = [CODE, &"\n".repeat(4096)].concat();
        let mut evidence = BaseLines {
            interned: CODE
                .split_inclusive('\n')
                .chain(["\n"])
                .map(str::to_owned)
                .zip(0..)
                .collect(),
            occurrences: vec![Some(Vec::new()), Some(Vec::new()), Some(Vec::new()), None],
            ..BaseLines::default()
        };
        for index in 0..MAX_ANCHOR_OCCURRENCES {
            evidence.add(Some(format!("origin-{index}.txt")), added.as_bytes());
        }
        let units = units("", &added);
        let checks = std::cell::Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() == 3
        };
        assert!(matches!(
            evidence.copies(&units, &[], |_| Vec::new(), &cancelled),
            Err(crate::Error::AnalysisCancelled)
        ));

        let ids = evidence.ids(&crate::text::split_lines(&added)).unwrap();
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
    fn only_copy_anchors_keep_base_file_lines() {
        let mut evidence = BaseLines {
            interned: [("\n".to_owned(), 0), ("common();\n".to_owned(), 1)].into(),
            occurrences: vec![None, Some(Vec::new())],
            ..BaseLines::default()
        };
        evidence.add(
            Some("common.txt".to_owned()),
            "common();\n".repeat(MAX_ANCHOR_OCCURRENCES + 1).as_bytes(),
        );
        let kept = evidence.files.len();

        evidence.add(Some("blank.txt".to_owned()), b"\n");
        evidence.add(Some("saturated.txt".to_owned()), b"common();\n");

        assert_eq!(evidence.files.len(), kept);
        evidence.keep_origins();
        assert!(evidence.files.iter().all(|file| file.lines.is_empty()));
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
}
