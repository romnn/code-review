//! Copies: added code whose exact text the base tree holds once, and the evidence against a move
//! that a copy of its code surviving elsewhere gives.
//!
//! The evidence is every text blob of the pinned base tree, read in one pass ([`scan_scope`]):
//! every blob no larger than [`MAX_TEXT_BLOB_BYTES`], by the size `git ls-tree -l` lists before
//! any content is read, so a larger one is never streamed, and of those every one without a NUL
//! byte in its first 8000 bytes, as git tells binary content. The domain depends on the tree
//! alone, never on the order of reading or on the reviewed tree's attributes. Its lines are
//! indexed for the lines of the chunks, removed and added, byte for byte with their line
//! endings.
//!
//! - A candidate block whose removed or added lines the base also holds where they survive
//!   unchanged may as well be a copy of that code: it is no move, and the selection never sees
//!   it.
//! - A run of added lines that no move brings in and that may not have stayed, at least as large
//!   as a move and with code in it, is copied from the base when the base holds its exact lines
//!   once.
//!   A copy is a note at its destination and nothing more: it carries no review state, and
//!   its lines stay code to review.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Range;

use super::{Copied, FileChange, LineRange, Move, MoveSide, Origin, Unit, UnitKind};
use crate::error::Error;
use crate::git::{Blob, BlobReader, MAX_TEXT_BLOB_BYTES, Repo};
use crate::ids::{ObjectId, UnitIndex};
use crate::text::{anchorable, generic_tokens, split_lines};

/// The minimum number of lines in a copy.
const MIN_LINES: usize = 3;
/// The minimum number of tokens in a copy.
const MIN_TOKENS: usize = 20;
/// Lines occurring more often than this in the base are no anchors for a copy; a copy still
/// extends through them.
const MAX_ANCHOR_OCCURRENCES: usize = 64;
/// Git's binary detection window: a NUL byte in the first 8000 bytes means binary.
const BINARY_PROBE_BYTES: usize = 8000;

/// Reads the text blobs of the base tree `base` that are the evidence for copies and against
/// moves, in path order, handing each to `visit` with its path: see the module's description.
///
/// # Errors
///
/// Returns an error when git cannot list the tree or read a blob of it.
fn scan_scope(
    repo: &Repo,
    base: &ObjectId,
    blobs: &mut BlobReader,
    mut visit: impl FnMut(String, &str),
) -> Result<(), Error> {
    for entry in repo.tree_files_sized(base)? {
        if entry.size.is_none_or(|size| size > MAX_TEXT_BLOB_BYTES) {
            continue;
        }
        let Blob::Content(bytes) = blobs.read(&entry.oid)? else {
            continue;
        };
        let probe = bytes.get(..BINARY_PROBE_BYTES).unwrap_or(&bytes);
        if probe.contains(&0) {
            continue;
        }
        if let Ok(text) = String::from_utf8(bytes) {
            visit(entry.path, &text);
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

/// A file of the base tree that holds a line of interest.
struct BaseFile {
    path: String,
    /// Each line's interned text, `None` for a line of no interest.
    lines: Vec<Option<u32>>,
    /// The ranges of lines the change takes from the file.
    lost: Vec<Range<usize>>,
}

impl BaseFile {
    /// Whether every one of `lines` survives into the head unchanged.
    fn survives(&self, lines: &Range<usize>) -> bool {
        self.lost
            .iter()
            .all(|lost| lost.end <= lines.start || lines.end <= lost.start)
    }
}

/// The lines of interest of the base tree, where each occurs.
#[derive(Default)]
pub(super) struct BaseLines {
    /// Each line of interest's text, line ending included, by its interned number.
    interned: HashMap<String, u32>,
    files: Vec<BaseFile>,
    /// Where each interned line occurs in the base, by its number.
    occurrences: Vec<Vec<BaseLine>>,
}

/// The lines each changed file of the base loses, by its base path: those its chunks remove,
/// or all of them when its content changed without a chunk of text, as a file replaced by
/// binary content does.
fn lost_lines<'a>(files: &'a [FileChange], units: &[Unit]) -> HashMap<&'a str, Vec<Range<usize>>> {
    let mut lost: HashMap<&str, Vec<Range<usize>>> = HashMap::new();
    for file in files {
        let Some(old) = &file.old else {
            continue;
        };
        if file.new.as_ref().is_some_and(|new| new.oid == old.oid) {
            continue;
        }
        let chunks: Vec<Range<usize>> = file
            .units
            .iter()
            .filter_map(|unit| units.get(unit.get())?.chunk())
            .map(|chunk| chunk.old.range())
            .collect();
        let entry = lost.entry(old.path.as_str()).or_default();
        if chunks.is_empty() {
            entry.push(0..usize::MAX);
        } else {
            entry.extend(chunks);
        }
    }
    lost
}

impl BaseLines {
    /// Reads the base tree of `base` for the lines of the chunks of `units`, or reads nothing
    /// when no chunk has a side as long as a move or a copy.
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
    ) -> Result<Self, Error> {
        let mut interned: HashMap<String, u32> = HashMap::new();
        let mut wanted = false;
        for unit in units.iter().filter(|unit| !unit.formatting_only) {
            let Some(chunk) = unit.chunk() else {
                continue;
            };
            for text in [&chunk.removed, &chunk.added] {
                let lines = split_lines(text);
                wanted |= lines.len() >= MIN_LINES;
                for line in lines {
                    let next = u32::try_from(interned.len()).unwrap_or(u32::MAX);
                    interned.entry(line.to_owned()).or_insert(next);
                }
            }
        }
        if !wanted {
            return Ok(Self::default());
        }
        let mut lost = lost_lines(files, units);
        let mut lines = Self {
            occurrences: vec![Vec::new(); interned.len()],
            interned,
            files: Vec::new(),
        };
        scan_scope(repo, base, blobs, |path, text| {
            let lost = lost.remove(path.as_str()).unwrap_or_default();
            lines.add(path, text, lost);
        })?;
        Ok(lines)
    }

    /// Indexes the lines of interest of the base file at `path`, which the change takes `lost`
    /// lines of.
    fn add(&mut self, path: String, text: &str, lost: Vec<Range<usize>>) {
        let file = self.files.len();
        let mut any = false;
        let lines: Vec<Option<u32>> = split_lines(text)
            .into_iter()
            .enumerate()
            .map(|(line, text)| {
                let id = self.interned.get(text).copied()?;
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
            self.files.push(BaseFile { path, lines, lost });
        }
    }

    /// The interned text of each of `lines`, or `None` when one is of no interest.
    fn ids(&self, lines: &[&str]) -> Option<Vec<u32>> {
        lines
            .iter()
            .map(|&line| self.interned.get(line).copied())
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

    /// Whether the base holds `lines` byte for byte where they survive unchanged, so a block of
    /// them may as well be a copy of that code.
    pub(super) fn survive(&self, lines: &[&str]) -> bool {
        let Some(ids) = self.ids(lines) else {
            return false;
        };
        self.occurrences_of(&ids).into_iter().any(|start| {
            self.files
                .get(start.file)
                .is_some_and(|file| file.survives(&(start.line..start.line + ids.len())))
        })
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
