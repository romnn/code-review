//! The evidence of moves and copies, read from the base tree in one pass.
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
use std::collections::HashMap;
use std::ops::Range;

use super::{Copied, FileChange, LineRange, Move, MoveSide, Origin, Unit, UnitKind};
use crate::error::Error;
use crate::git::{Blob, BlobReader, EntryType, MAX_TEXT_BLOB_BYTES, Repo};
use crate::ids::{ObjectId, UnitIndex};
use crate::text::{anchorable, generic_tokens, split_lines};

/// The minimum number of lines in a copy.
const MIN_LINES: usize = 3;
/// The minimum number of tokens in a copy.
const MIN_TOKENS: usize = 20;
/// Lines occurring more often than this in the base are no anchors for a copy; a copy still
/// extends through them.
const MAX_ANCHOR_OCCURRENCES: usize = 64;
/// How many places of a line the index keeps: one more than an anchor may have, so a line past
/// the limit is known to be one.
const MAX_POSITIONS: usize = MAX_ANCHOR_OCCURRENCES + 1;
/// Git's binary detection window: a NUL byte in the first 8000 bytes means binary.
const BINARY_PROBE_BYTES: usize = 8000;

/// Whether `bytes` is text by git's rule: no NUL byte in its first 8000 bytes.
fn text(bytes: &[u8]) -> bool {
    !bytes
        .get(..BINARY_PROBE_BYTES)
        .unwrap_or(bytes)
        .contains(&0)
}

/// The lines of `bytes`, each with its line ending, decoded on its own; `None` for a line that
/// is not UTF-8.
fn lines(bytes: &[u8]) -> impl Iterator<Item = Option<&str>> {
    bytes
        .split_inclusive(|&byte| byte == b'\n')
        .map(|line| std::str::from_utf8(line).ok())
}

/// Reads the text blobs of the base tree `base`, the domain of the evidence, in path order,
/// handing each to `visit` with its path when that is UTF-8: see the module's description.
///
/// # Errors
///
/// Returns an error when git cannot list the tree or read a blob of it.
fn scan_scope(
    repo: &Repo,
    base: &ObjectId,
    blobs: &mut BlobReader,
    mut visit: impl FnMut(Option<String>, &[u8]),
) -> Result<(), Error> {
    for entry in repo.tree_blobs(base)? {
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
struct BaseLine {
    file: usize,
    line: usize,
}

/// A file of the base tree that holds an added line.
struct BaseFile {
    path: String,
    /// Each line's interned text, `None` for a line no chunk adds.
    lines: Vec<Option<u32>>,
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
    /// Where the base holds each interned line, by its number, at most [`MAX_POSITIONS`] places.
    occurrences: Vec<Vec<BaseLine>>,
}

impl BaseLines {
    /// Reads the evidence for the chunks of `units`, the changes `files` make to `base`, or
    /// reads nothing when no chunk has a side as long as a move or a copy.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot list the tree or read a blob.
    pub(super) fn scan(
        repo: &Repo,
        base: &ObjectId,
        blobs: &mut BlobReader,
        files: &[FileChange],
        units: &[Unit],
    ) -> Result<Self, Error> {
        let mut sides: HashMap<&str, (usize, usize)> = HashMap::new();
        let mut interned: HashMap<String, u32> = HashMap::new();
        let mut wanted = false;
        for unit in units {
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
            if !unit.formatting_only {
                for line in added {
                    let next = u32::try_from(interned.len()).unwrap_or(u32::MAX);
                    interned.entry(line.to_owned()).or_insert(next);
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
            occurrences: vec![Vec::new(); interned.len()],
            interned,
            files: Vec::new(),
        };
        scan_scope(repo, base, blobs, |path, bytes| evidence.add(path, bytes))?;
        for file in files {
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

    /// Counts the lines of the base blob `bytes` that may be witnesses, and indexes its added
    /// lines when its `path` can name them.
    fn add(&mut self, path: Option<String>, bytes: &[u8]) {
        let file = self.files.len();
        let mut indexed = Vec::new();
        let mut any = false;
        for (line, text) in lines(bytes).enumerate() {
            let Some(text) = text else {
                indexed.push(None);
                continue;
            };
            if let Some((base, _)) = self.counts.get_mut(text.trim()) {
                bump(base);
            }
            let id = self.interned.get(text).copied();
            if let Some(id) = id
                && path.is_some()
                && let Some(occurrences) = usize::try_from(id)
                    .ok()
                    .and_then(|id| self.occurrences.get_mut(id))
            {
                if occurrences.len() < MAX_POSITIONS {
                    occurrences.push(BaseLine { file, line });
                }
                any = true;
            }
            indexed.push(id);
        }
        if let (true, Some(path)) = (any, path) {
            self.files.push(BaseFile {
                path,
                lines: indexed,
            });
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

    /// The lines where each occurrence of `ids` starts in the base, as far as the index keeps
    /// the places of its rarest line.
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
    /// The copies among the added lines of `units` that no move of `moves` brings in and that
    /// `stays` does not say may have stayed, in unit and line order.
    pub(super) fn copies(
        &self,
        units: &[Unit],
        moves: &[Move],
        stays: impl Fn(UnitIndex) -> Vec<bool>,
    ) -> Vec<Copied> {
        let mut copies = Vec::new();
        for (index, unit) in units.iter().enumerate() {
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

#[cfg(test)]
mod tests {
    use super::bump;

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
