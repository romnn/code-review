//! Move detection across all files of a revision.
//!
//! A move is code that left its place and arrived elsewhere, so it needs evidence of both, and a
//! move shows only where that evidence is unambiguous:
//!
//! - Code that may have stayed is never part of a move. Within one region of a file (see
//!   [`Revision::of`]), a line of code whose trimmed text is both removed and added may be the same
//!   line, re-indented or rewrapped where it stands, as fields are when a call is wrapped around
//!   them. Such lines are set aside first, so no move starts on one, runs through one or bridges
//!   across one, and no copy elsewhere can claim it.
//! - A candidate is a whole block: one span of removed lines and one of added lines, with ordered
//!   runs of trimmed-equal lines inside them, bridged across short gaps ([`candidates`]).
//! - A candidate whose code survives unchanged elsewhere in the base tree is none: the caller's
//!   evidence drops it before the selection ([`Revision::detect`]).
//! - The selection is the set of whole candidates, disjoint on both sides, that leaves the fewest
//!   lines removed and added, and a block of it shows only when every pairing of lines behind it
//!   is in every competing selection: one within one matched line of the best that no other
//!   selection extends ([`solve`]).
//!
//! A block is a plain move when every line is byte-for-byte equal, or when the caller proves
//! that the two spans differ only in formatting, as a re-indented block or one whose lines a
//! formatter wrapped anew does; anything else is at most a move with edits, whose differences
//! stay visible.

mod candidates;
mod solve;

use std::collections::{HashMap, HashSet};

use super::{Move, MoveKind, MoveSide, Unit, UnitKind};
use crate::ids::UnitIndex;
use crate::text::{anchorable, split_lines};
use candidates::Span;

/// The minimum number of removed lines in a move.
const MIN_LINES: usize = 3;
/// The minimum number of tokens in a move's removed lines.
const MIN_TOKENS: usize = 20;
/// Whether `equal` lines are enough of a block whose longer side has `span` lines: at least
/// four in five.
fn equal_enough(equal: usize, span: usize) -> bool {
    equal.saturating_mul(5) >= span.saturating_mul(4)
}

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
                formatting_only: unit.formatting_only,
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

    /// Detects the moves, in file order of their removed lines, among the candidate blocks
    /// whose core's removed lines and added lines `eligible` takes.
    ///
    /// Each move is [`MoveKind::Moved`] when its two spans are equal byte for byte and
    /// [`MoveKind::MovedWithEdits`] otherwise; the caller may still prove one with edits only
    /// reformatted.
    pub(super) fn detect(&self, eligible: impl Fn(&[&str], &[&str]) -> bool) -> Vec<Move> {
        let chunks = &self.chunks;
        // Candidates that stop short of the whole revision cannot say what competes with what,
        // so no move shows.
        let Ok(mut found) = candidates::generate(chunks) else {
            return Vec::new();
        };
        found.blocks.retain(|block| {
            let lines = |span: &Span, source: bool| {
                chunks.get(span.chunk).and_then(|lines| {
                    let side = if source { &lines.removed } else { &lines.added };
                    side.get(span.lines.clone())
                })
            };
            // The core, every line between its first and last line of code, is what a block
            // stands for whichever blank or bracket at its edges it shows with.
            let (source, target) = &block.core;
            match (lines(source, true), lines(target, false)) {
                (Some(source), Some(target)) => eligible(source, target),
                _ => false,
            }
        });
        let selected: Vec<&candidates::Block> = solve::select(&found)
            .into_iter()
            .filter_map(|block| found.blocks.get(block))
            .collect();
        let mut moves: Vec<Move> = selected
            .iter()
            .zip(grown(&selected))
            .filter_map(|(block, spans)| finish(chunks, block, &spans))
            .collect();
        moves.sort_by_key(|found| {
            (
                found.source.unit,
                found.source.offset,
                found.target.unit,
                found.target.offset,
            )
        });
        moves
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
fn grown(selected: &[&candidates::Block]) -> Vec<(Span, Span)> {
    // The lines each side's chosen blocks take, by chunk and line.
    let mut sources: HashSet<(usize, usize)> = HashSet::new();
    let mut targets: HashSet<(usize, usize)> = HashSet::new();
    for block in selected {
        let (source, target) = &block.core;
        sources.extend(source.lines.clone().map(|line| (source.chunk, line)));
        targets.extend(target.lines.clone().map(|line| (target.chunk, line)));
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
            source.lines.start -= 1;
            target.lines.start -= 1;
        }
        while source.lines.end < block.source.lines.end
            && target.lines.end < block.target.lines.end
            && free(source.lines.end, target.lines.end)
        {
            source.lines.end += 1;
            target.lines.end += 1;
        }
    }
    spans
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
    let one_run = block.segments.len() == 1;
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
