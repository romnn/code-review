//! Move detection across all files of a revision.
//!
//! A move is code that left its place and arrived elsewhere, so it needs evidence of both, and a
//! move shows only where that evidence is its own:
//!
//! - Every move pairs at least one witness line: a line of code whose trimmed text occurs exactly
//!   once in the eligible blobs of each tree, as the caller's evidence counts.
//!   In those blobs a block that pairs one exists once in the base and once in the head, since a second
//!   occurrence would repeat the witness: it has no copy, surviving origin, second destination
//!   or second source, whichever other blocks were found. Its other lines carry no identity of
//!   their own and ride with it. A block without a witness, though unique as a whole, is no move.
//! - Code that may have stayed is never part of a move. Within one region of a file (see
//!   [`Revision::of`]), a line of code whose trimmed text is both removed and added may be the same
//!   line, re-indented or rewrapped where it stands, as fields are when a call is wrapped around
//!   them. Such lines are set aside first, so no move starts on one, runs through one or bridges
//!   across one, and no copy elsewhere can claim it.
//! - A candidate is a whole block: one span of removed lines and one of added lines, with ordered
//!   runs of trimmed-equal lines inside them, bridged across short gaps ([`candidates`]).
//! - The selection is the set of whole blocks with witnesses, disjoint on both sides, that leaves
//!   the fewest lines removed and added ([`solve`]).
//!
//! A block is a plain move when it is one run equal byte for byte, or when the caller proves
//! that the two spans differ only in formatting, as a re-indented block or one whose lines a
//! formatter wrapped anew does; anything else is at most a move with edits, whose differences
//! stay visible and which marks nothing reviewed.

mod candidates;
mod solve;

use std::collections::{HashMap, HashSet};

use super::{Move, MoveKind, MoveSide, Unit, UnitKind};
use crate::analysis::{Checkpoints, check_cancelled};
use crate::error::Error;
use crate::ids::UnitIndex;
use crate::text::{anchorable, split_lines};
use candidates::Span;

/// The minimum number of removed lines in a move.
const MIN_LINES: usize = 3;
/// The minimum number of tokens in a move's removed lines.
const MIN_TOKENS: usize = 20;

/// The removed and added lines of one chunk unit.
struct ChunkLines<'a> {
    unit: UnitIndex,
    /// The unit's file and the chunk's region in it.
    file: usize,
    region: usize,
    /// Whether the chunk is proven to change only formatting, so all of its code stayed.
    formatting_only: bool,
    removed: Vec<&'a str>,
    added: Vec<&'a str>,
    /// The removed lines that may have stayed, which no move takes.
    removed_stays: Vec<bool>,
    /// The added lines that may have stayed.
    added_stays: Vec<bool>,
}

/// A line position: a chunk (index into the chunk list) and a line offset within one side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Position {
    chunk: usize,
    line: usize,
}

/// The chunk units of a revision as move detection reads them, with the lines that may have
/// stayed set aside.
pub(super) struct Revision<'a> {
    /// The chunks, in unit order.
    chunks: Vec<ChunkLines<'a>>,
}

impl<'a> Revision<'a> {
    /// Reads the chunk units of `units`.
    ///
    /// `regions` holds each chunk unit's region in its file: chunks of one file share a region
    /// when no unchanged line of code that identifies its place separates them, so code going
    /// from one to the other went nowhere.
    pub(super) fn of(units: &'a [Unit], regions: &HashMap<UnitIndex, usize>) -> Self {
        let mut chunks: Vec<ChunkLines<'a>> = Vec::new();
        for (index, unit) in units.iter().enumerate() {
            let UnitKind::Chunk(chunk) = &unit.kind else {
                continue;
            };
            let unit_index = UnitIndex::new(index);
            let (removed, added) = (split_lines(&chunk.removed), split_lines(&chunk.added));
            chunks.push(ChunkLines {
                unit: unit_index,
                file: unit.file,
                region: regions.get(&unit_index).copied().unwrap_or_default(),
                formatting_only: unit.formatting_only(),
                removed_stays: vec![false; removed.len()],
                added_stays: vec![false; added.len()],
                removed,
                added,
            });
        }
        take_what_may_have_stayed(&mut chunks);
        Self { chunks }
    }

    /// Which added lines of chunk unit `unit` may have stayed, which no move or copy takes.
    pub(super) fn added_stays(&self, unit: UnitIndex) -> Vec<bool> {
        self.chunks
            .binary_search_by_key(&unit, |lines| lines.unit)
            .ok()
            .and_then(|at| self.chunks.get(at))
            .map(|lines| lines.added_stays.clone())
            .unwrap_or_default()
    }

    /// Detects the moves, in file order of their removed lines; `witness` says whether a
    /// trimmed line of code is a witness.
    ///
    /// Each move is [`MoveKind::Moved`] when its two spans are equal byte for byte and
    /// [`MoveKind::MovedWithEdits`] otherwise; the caller may still prove one with edits only
    /// reformatted.
    pub(super) fn detect(
        &self,
        witness: impl Fn(&str) -> bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<Move>, Error> {
        let chunks = &self.chunks;
        let checkpoints = Checkpoints::new(cancelled);
        // An incomplete set of candidates cannot say what competes with what.
        let found = match candidates::generate(chunks, witness, &checkpoints) {
            Ok(found) => found,
            Err(candidates::Stopped::Budget) => return Ok(Vec::new()),
            Err(candidates::Stopped::Cancelled) => return Err(Error::AnalysisCancelled),
        };
        check_cancelled(cancelled)?;
        let selected: Vec<&candidates::Block> = solve::select(&found, &checkpoints)?
            .into_iter()
            .filter_map(|block| found.get(block))
            .collect();
        let mut moves = Vec::new();
        for (block, spans) in selected.iter().zip(grown(&selected, &checkpoints)?) {
            checkpoints.step()?;
            if let Some(found) = finish(chunks, block, &spans) {
                moves.push(found);
            }
        }
        moves.sort_by_key(|found| {
            (
                found.source.unit,
                found.source.offset,
                found.target.unit,
                found.target.offset,
            )
        });
        check_cancelled(cancelled)?;
        Ok(moves)
    }
}

/// Sets [`Unit::moved`] on every unit that one plain move of `moves` covers completely.
pub(super) fn cover(units: &mut [Unit], moves: &[Move]) {
    // A move can cover only the units at its two ends.
    for found in moves.iter().filter(|found| found.kind == MoveKind::Moved) {
        for index in [found.source.unit, found.target.unit] {
            if let Some(unit) = units.get_mut(index.get())
                && unit.chunk().is_some_and(|chunk| found.covers(index, chunk))
            {
                unit.moved = true;
            }
        }
    }
}

/// Marks every line of code that may have stayed: in one region of one file, a line whose trimmed
/// text is both removed and added there, and every line of a chunk proven to change only
/// formatting.
fn take_what_may_have_stayed(chunks: &mut [ChunkLines<'_>]) {
    // Chunks come in file order, so each region's chunks are consecutive.
    for region in
        chunks.chunk_by_mut(|left, right| (left.file, left.region) == (right.file, right.region))
    {
        // Only lines of code go into the sets, so a chunk of one repeated blank or bracket costs
        // nothing, and a region that only adds or only removes builds none.
        let two_sided = region.iter().any(|lines| !lines.removed.is_empty())
            && region.iter().any(|lines| !lines.added.is_empty());
        let mut removed: HashSet<&str> = HashSet::new();
        let mut added: HashSet<&str> = HashSet::new();
        if two_sided {
            for lines in region.iter() {
                removed.extend(
                    lines
                        .removed
                        .iter()
                        .map(|line| line.trim())
                        .filter(|text| anchorable(text)),
                );
                added.extend(
                    lines
                        .added
                        .iter()
                        .map(|line| line.trim())
                        .filter(|text| anchorable(text)),
                );
            }
        }
        for lines in region.iter_mut() {
            let proven = lines.formatting_only;
            // Nothing may have stayed in a one-sided region that is not proven formatting-only,
            // and the marks start cleared.
            if !two_sided && !proven {
                continue;
            }
            let stays = |line: &&str| {
                let text = line.trim();
                anchorable(text) && (proven || (removed.contains(text) && added.contains(text)))
            };
            lines.removed_stays = lines.removed.iter().map(stays).collect();
            lines.added_stays = lines.added.iter().map(stays).collect();
        }
    }
}

/// The spans each of the `selected` blocks shows: its core, grown back over the lines at its
/// two ends that are no code wherever no other selected block takes them, block by block in
/// order of their removed lines.
fn grown(
    selected: &[&candidates::Block],
    checkpoints: &Checkpoints<'_>,
) -> Result<Vec<(Span, Span)>, Error> {
    // The lines each side's chosen blocks take, by chunk and line.
    let mut sources: HashSet<(usize, usize)> = HashSet::new();
    let mut targets: HashSet<(usize, usize)> = HashSet::new();
    for block in selected {
        let (source, target) = &block.core;
        for line in source.lines.clone() {
            checkpoints.step()?;
            sources.insert((source.chunk, line));
        }
        for line in target.lines.clone() {
            checkpoints.step()?;
            targets.insert((target.chunk, line));
        }
    }
    let mut order: Vec<usize> = (0..selected.len()).collect();
    order.sort_by_key(|&index| {
        selected.get(index).map(|block| {
            let (source, _) = &block.core;
            (source.chunk, source.lines.start)
        })
    });
    let mut spans: Vec<(Span, Span)> = selected.iter().map(|block| block.core.clone()).collect();
    for index in order {
        checkpoints.step()?;
        let (Some(block), Some((source, target))) = (selected.get(index), spans.get_mut(index))
        else {
            continue;
        };
        let mut free = |source_line: usize, target_line: usize| {
            let free = !sources.contains(&(source.chunk, source_line))
                && !targets.contains(&(target.chunk, target_line));
            if free {
                sources.insert((source.chunk, source_line));
                targets.insert((target.chunk, target_line));
            }
            free
        };
        while source.lines.start > block.source.lines.start
            && target.lines.start > block.target.lines.start
            && free(source.lines.start - 1, target.lines.start - 1)
        {
            checkpoints.step()?;
            source.lines.start -= 1;
            target.lines.start -= 1;
        }
        while source.lines.end < block.source.lines.end
            && target.lines.end < block.target.lines.end
            && free(source.lines.end, target.lines.end)
        {
            checkpoints.step()?;
            source.lines.end += 1;
            target.lines.end += 1;
        }
    }
    Ok(spans)
}

/// Turns a selected block, showing `spans`, into a move: a plain one when it is one run of
/// lines equal byte for byte, line endings included, and one with edits otherwise.
fn finish(
    chunks: &[ChunkLines<'_>],
    block: &candidates::Block,
    (source, target): &(Span, Span),
) -> Option<Move> {
    let source_chunk = chunks.get(source.chunk)?;
    let target_chunk = chunks.get(target.chunk)?;
    let source_lines = source_chunk.removed.get(source.lines.clone())?;
    let target_lines = target_chunk.added.get(target.lines.clone())?;
    let one_run = block.runs == 1;
    let exact = one_run && source_lines == target_lines;
    Some(Move {
        kind: if exact {
            MoveKind::Moved
        } else {
            MoveKind::MovedWithEdits
        },
        source: MoveSide {
            unit: source_chunk.unit,
            offset: source.lines.start,
            len: source.lines.len(),
        },
        target: MoveSide {
            unit: target_chunk.unit,
            offset: target.lines.start,
            len: target.lines.len(),
        },
        edits: Vec::new(),
        evidence: String::new(),
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::{ChunkLines, take_what_may_have_stayed};
    use crate::ids::UnitIndex;

    /// A distinct line of code of `index`, long enough that three make a move.
    pub(in crate::analysis::moves) fn line(index: usize) -> String {
        format!("let value_{index} = compute(value_{index}, &inputs);\n")
    }

    /// The lines of chunk unit `unit`, in a file of its own, removing `removed` and adding
    /// `added`.
    pub(in crate::analysis::moves) fn chunk<'a>(
        unit: usize,
        removed: &'a [String],
        added: &'a [String],
    ) -> ChunkLines<'a> {
        ChunkLines {
            unit: UnitIndex::new(unit),
            file: unit,
            region: 0,
            formatting_only: false,
            removed: removed.iter().map(String::as_str).collect(),
            added: added.iter().map(String::as_str).collect(),
            removed_stays: vec![false; removed.len()],
            added_stays: vec![false; added.len()],
        }
    }

    /// A line removed and added in one region of a file may be the same line, re-indented
    /// where it stands, while one added in another file may not.
    #[test]
    fn lines_removed_and_added_in_one_region_may_have_stayed() {
        let (removed, added) = (vec![line(0), line(1)], vec![format!("    {}", line(1))]);
        let elsewhere = vec![line(0)];
        let mut chunks = vec![chunk(0, &removed, &added), chunk(1, &[], &elsewhere)];
        take_what_may_have_stayed(&mut chunks);
        assert_eq!(chunks[0].removed_stays, [false, true]);
        assert_eq!(chunks[0].added_stays, [true]);
        assert_eq!(chunks[1].added_stays, [false]);
    }
}
