//! Copies: added code whose exact text the base tree holds once, and the evidence against a move
//! that a copy of its code surviving elsewhere gives.
//!
//! The base tree is read in path order, the files outside the changed entries too, under a
//! deterministic budget of bytes.
//! Only the lines that could matter are indexed: the added lines of the chunks, and the removed
//! lines of the moves.
//!
//! - A move whose removed or added lines the base also holds, byte for byte, where they survive
//!   unchanged, may as well be a copy of that code: the move is ambiguous, so it does not show.
//! - A run of added lines that no move brings in, at least as large as a move and with code in
//!   it, is copied from the base when the base holds its exact lines once.
//!   A copy is a note at its destination and nothing more: it carries no review state, and
//!   its lines stay code to review.
//!   When the budget runs out before the whole tree is read, no occurrence is known to be the
//!   only one, so no copy is noted.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Range;

use super::{Copied, FileChange, LineRange, Move, MoveSide, Origin, Unit, UnitKind};
use crate::error::Error;
use crate::git::{Blob, BlobReader, Repo};
use crate::ids::{ObjectId, UnitIndex};
use crate::text::{anchorable, generic_tokens, split_lines};

/// How many bytes of the base tree a revision's search for copies may read.
const SCAN_BUDGET: usize = 32 << 20;
/// The minimum number of lines in a copy.
const MIN_LINES: usize = 3;
/// The minimum number of tokens in a copy.
const MIN_TOKENS: usize = 20;
/// Lines occurring more often than this in the base are no anchors for a copy; a copy still
/// extends through them.
const MAX_ANCHOR_OCCURRENCES: usize = 64;
/// Git's binary detection window: a NUL byte in the first 8000 bytes means binary.
const BINARY_PROBE_BYTES: usize = 8000;

/// A line of a file of the base tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BaseLine {
    file: usize,
    line: usize,
}

/// A file of the base tree that holds a line of interest.
struct BaseFile {
    path: String,
    /// Each line's interned text, `None` for a line of no interest.
    lines: Vec<Option<u32>>,
    /// The ranges of lines the change removes from the file.
    removed: Vec<Range<usize>>,
}

impl BaseFile {
    /// Whether every one of `lines` survives into the head unchanged.
    fn survives(&self, lines: &Range<usize>) -> bool {
        self.removed
            .iter()
            .all(|removed| removed.end <= lines.start || lines.end <= removed.start)
    }
}

/// The lines of interest of the base tree, where each occurs.
#[derive(Default)]
pub(super) struct BaseLines {
    /// Each line of interest's text, by its interned number.
    interned: HashMap<String, u32>,
    files: Vec<BaseFile>,
    /// Where each interned line occurs in the base, by its number.
    occurrences: Vec<Vec<BaseLine>>,
    /// Whether the whole base tree was read.
    complete: bool,
}

/// A line's text without its line ending, as copies compare it.
fn content(line: &str) -> &str {
    line.strip_suffix('\n')
        .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line))
}

impl BaseLines {
    /// Reads the base tree of `base` for the added lines of `units` and the removed lines of
    /// `moves`, or reads nothing when no move and no run of added lines could need it.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot list the tree or read a blob of it.
    pub(super) fn scan(
        repo: &Repo,
        base: &ObjectId,
        blobs: &mut BlobReader,
        files: &[FileChange],
        units: &[Unit],
        moves: &[Move],
    ) -> Result<Self, Error> {
        let mut interned: HashMap<String, u32> = HashMap::new();
        let mut intern = |line: &str| {
            let next = u32::try_from(interned.len()).unwrap_or(u32::MAX);
            interned.entry(content(line).to_owned()).or_insert(next);
        };
        let mut wanted = !moves.is_empty();
        for unit in units.iter().filter(|unit| !unit.formatting_only) {
            if let UnitKind::Chunk(chunk) = &unit.kind {
                let lines = split_lines(&chunk.added);
                wanted |= lines.len() >= MIN_LINES;
                lines.into_iter().for_each(&mut intern);
            }
        }
        for found in moves {
            let removed = units
                .get(found.source.unit.get())
                .and_then(Unit::chunk)
                .map(|chunk| split_lines(&chunk.removed))
                .unwrap_or_default();
            let lines = found.source.offset..found.source.offset + found.source.len;
            removed
                .get(lines)
                .unwrap_or_default()
                .iter()
                .copied()
                .for_each(&mut intern);
        }
        if !wanted {
            return Ok(Self::default());
        }
        // The lines each changed file of the base loses, by its base path.
        let mut removed: HashMap<&str, Vec<Range<usize>>> = HashMap::new();
        for unit in units {
            let (Some(chunk), Some(file)) = (unit.chunk(), files.get(unit.file)) else {
                continue;
            };
            if let Some(old) = &file.old {
                removed
                    .entry(old.path.as_str())
                    .or_default()
                    .push(chunk.old.range());
            }
        }
        let mut lines = Self {
            occurrences: vec![Vec::new(); interned.len()],
            interned,
            files: Vec::new(),
            complete: true,
        };
        let mut budget = SCAN_BUDGET;
        for entry in repo.tree_files(base)? {
            let bytes = match blobs.read(&entry.oid)? {
                Blob::Content(bytes) => bytes,
                Blob::Oversized { .. } => continue,
            };
            let Some(left) = budget.checked_sub(bytes.len()) else {
                lines.complete = false;
                break;
            };
            budget = left;
            let probe = bytes.get(..BINARY_PROBE_BYTES).unwrap_or(&bytes);
            if probe.contains(&0) {
                continue;
            }
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            let removed = removed.remove(entry.path.as_str()).unwrap_or_default();
            lines.add(entry.path, &text, removed);
        }
        Ok(lines)
    }

    /// Indexes the lines of interest of the base file at `path`, which the change takes
    /// `removed` lines of.
    fn add(&mut self, path: String, text: &str, removed: Vec<Range<usize>>) {
        let file = self.files.len();
        let mut any = false;
        let lines: Vec<Option<u32>> = split_lines(text)
            .into_iter()
            .enumerate()
            .map(|(line, text)| {
                let id = self.interned.get(content(text)).copied()?;
                if let Some(occurrences) = usize::try_from(id)
                    .ok()
                    .and_then(|id| self.occurrences.get_mut(id))
                {
                    occurrences.push(BaseLine { file, line });
                    any = true;
                }
                Some(id)
            })
            .collect();
        if any {
            self.files.push(BaseFile {
                path,
                lines,
                removed,
            });
        }
    }

    /// The interned text of each of `lines`, or `None` when one is of no interest.
    fn ids(&self, lines: &[&str]) -> Option<Vec<u32>> {
        lines
            .iter()
            .map(|line| self.interned.get(content(line)).copied())
            .collect()
    }

    /// The lines where each occurrence of `ids` starts in the base.
    fn occurrences_of(&self, ids: &[u32]) -> Vec<BaseLine> {
        // Every occurrence holds the block's rarest line at the same offset.
        let Some((offset, rarest)) = ids
            .iter()
            .enumerate()
            .filter_map(|(offset, &id)| {
                let occurrences = self.occurrences.get(usize::try_from(id).ok()?)?;
                Some((offset, occurrences))
            })
            .min_by_key(|(_, occurrences)| occurrences.len())
        else {
            return Vec::new();
        };
        rarest
            .iter()
            .filter_map(|found| {
                let start = found.line.checked_sub(offset)?;
                let file = self.files.get(found.file)?;
                let lines = file.lines.get(start..start + ids.len())?;
                lines
                    .iter()
                    .zip(ids)
                    .all(|(line, id)| *line == Some(*id))
                    .then_some(BaseLine {
                        file: found.file,
                        line: start,
                    })
            })
            .collect()
    }

    /// Whether the base holds the removed or the added lines of `found` byte for byte where
    /// they survive unchanged, so the move may as well be a copy of that code.
    pub(super) fn survives_elsewhere(&self, found: &Move, units: &[Unit]) -> bool {
        let side = |side: MoveSide, source: bool| -> Option<Vec<u32>> {
            let chunk = units.get(side.unit.get())?.chunk()?;
            let text = if source { &chunk.removed } else { &chunk.added };
            let lines = split_lines(text);
            self.ids(lines.get(side.offset..side.offset + side.len)?)
        };
        [side(found.source, true), side(found.target, false)]
            .into_iter()
            .flatten()
            .any(|ids| {
                self.occurrences_of(&ids).into_iter().any(|start| {
                    self.files
                        .get(start.file)
                        .is_some_and(|file| file.survives(&(start.line..start.line + ids.len())))
                })
            })
    }

    /// The copies among the added lines of `units` that no move of `moves` brings in, in unit
    /// and line order.
    pub(super) fn copies(&self, units: &[Unit], moves: &[Move]) -> Vec<Copied> {
        if !self.complete {
            return Vec::new();
        }
        let mut copies = Vec::new();
        for (index, unit) in units.iter().enumerate() {
            let (UnitKind::Chunk(chunk), false) = (&unit.kind, unit.formatting_only) else {
                continue;
            };
            let unit_index = UnitIndex::new(index);
            let lines = split_lines(&chunk.added);
            let mut free = vec![true; lines.len()];
            for found in moves.iter().filter(|found| found.target.unit == unit_index) {
                let taken = found.target.offset..found.target.offset + found.target.len;
                if let Some(taken) = free.get_mut(taken) {
                    taken.fill(false);
                }
            }
            let Some(ids) = lines
                .iter()
                .map(|line| self.interned.get(content(line)).copied())
                .collect::<Option<Vec<u32>>>()
            else {
                continue;
            };
            let mut runs = self.runs(&ids, &lines, &free);
            // The longest runs first, so a copy found whole is not cut by a shorter one.
            runs.sort_by_key(|run| (Reverse(run.target.len()), run.target.start));
            let mut accepted: Vec<Run> = Vec::new();
            for run in runs {
                let overlaps = accepted.iter().any(|other| {
                    other.target.start < run.target.end && run.target.start < other.target.end
                });
                if !overlaps {
                    accepted.push(run);
                }
            }
            accepted.sort_by_key(|run| run.target.start);
            for run in accepted {
                let Some(file) = self.files.get(run.origin.file) else {
                    continue;
                };
                copies.push(Copied {
                    target: MoveSide {
                        unit: unit_index,
                        offset: run.target.start,
                        len: run.target.len(),
                    },
                    origin: Origin {
                        path: file.path.clone(),
                        lines: LineRange {
                            start: run.origin.line,
                            len: run.target.len(),
                        },
                    },
                });
            }
        }
        copies
    }

    /// The maximal runs of the `free` lines among `lines`, interned as `ids`, that the base holds
    /// byte for byte, at least [`MIN_LINES`] long with [`MIN_TOKENS`] and a line of code, whose
    /// exact text the base holds only once.
    fn runs(&self, ids: &[u32], lines: &[&str], free: &[bool]) -> Vec<Run> {
        let occurrences = |id: u32| {
            usize::try_from(id)
                .ok()
                .and_then(|id| self.occurrences.get(id))
                .map(Vec::as_slice)
                .unwrap_or_default()
        };
        let anchor = |line: usize| {
            let (Some(&id), Some(text), Some(true)) =
                (ids.get(line), lines.get(line), free.get(line).copied())
            else {
                return None;
            };
            let found = occurrences(id);
            (anchorable(text) && found.len() <= MAX_ANCHOR_OCCURRENCES).then_some(found)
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
            let Some(found) = anchor(line) else {
                continue;
            };
            'occurrences: for &start in found {
                // Walk back to the first line of the run; one with an earlier anchor is found
                // from that.
                let mut back = 0;
                while line > back && start.line > back {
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
                    len += 1;
                }
                let target = first..first + len;
                let (Some(run_ids), Some(run_lines)) =
                    (ids.get(target.clone()), lines.get(target.clone()))
                else {
                    continue;
                };
                let text = run_lines.concat();
                let meets = len >= MIN_LINES
                    && run_lines.iter().any(|line| anchorable(line))
                    && generic_tokens(&text).len() >= MIN_TOKENS
                    && self.occurrences_of(run_ids).len() == 1;
                if meets {
                    runs.push(Run { target, origin });
                }
            }
        }
        runs
    }
}

/// A run of added lines the base holds once.
struct Run {
    /// The added lines, as offsets into their chunk's added lines.
    target: Range<usize>,
    /// Where the base holds them.
    origin: BaseLine,
}
