//! Blocks of lines moved or copied: runs of added lines matched line for line by runs of
//! removed lines, or by runs of any lines for a copy.

use std::collections::{HashMap, HashSet};

use crate::lines::{Line, Taken, Texts};
use crate::script::LinePair;
use crate::select::Candidate;
use crate::similarity::{MAX_COMPARED_CHARS, Pattern, bound};

/// The most lines a line of code may match and still seed a block: code repeated more often
/// marks no place, though it may still be part of a block another line seeds.
const MAX_SEED_MATCHES: usize = 64;

/// The most pairs of lines compared for similarity while seeding blocks, over the whole file;
/// past it, only lines whose code is the same seed blocks.
const MAX_SEED_COMPARISONS: usize = 1 << 22;

/// The most pairs of lines all blocks together grow over; past it, no further seed grows.
const MAX_GROWN_PAIRS: usize = 1 << 18;

/// A run of left lines matched line for line by a run of added right lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Run {
    pub left: usize,
    pub right: usize,
    pub len: usize,
}

impl Run {
    pub(crate) fn pairs(self) -> impl Iterator<Item = LinePair> {
        (0..self.len).map(move |offset| LinePair {
            left: self.left + offset,
            right: self.right + offset,
        })
    }

    /// How much deeper the block is indented in the new version: the shift of its first line
    /// of code, which every other line of code shares.
    pub(crate) fn shift(self, texts: &Texts<'_>) -> isize {
        self.pairs()
            .find(|pair| {
                texts
                    .left(pair.left)
                    .is_some_and(|line| !line.code.is_empty())
            })
            .map_or(0, |pair| texts.shift(pair.left, pair.right))
    }

    /// The pairs of the block whose code changed, beyond its indentation.
    pub(crate) fn updates<'a>(self, texts: &'a Texts<'_>) -> impl Iterator<Item = LinePair> + 'a {
        self.pairs().filter(|pair| {
            texts.left(pair.left).map(|line| line.code)
                != texts.right(pair.right).map(|line| line.code)
        })
    }

    /// How many lines of code the block holds, which its size counts.
    pub(crate) fn size(self, texts: &Texts<'_>) -> usize {
        self.pairs()
            .filter(|pair| texts.right(pair.right).is_some_and(|line| line.counts))
            .count()
    }
}

/// Finds every candidate move and copy.
///
/// Two lines match when their code is the same, or alike above the block threshold.
/// A block grows from a seed, a pair of matching lines of code, along both versions line for
/// line while the lines match and every line of code keeps the seed's indentation shift.
/// A copy takes any run of lines no split or merge took, and a move a stretch of it of removed
/// lines; either must change its indentation or leave the hunk that adds it, since a block
/// that stays in its hunk at its indentation is lines updated in place, and either holds at
/// least its configured number of lines of code.
pub(crate) fn find(texts: &Texts<'_>, taken: &Taken) -> Vec<Candidate> {
    let mut covered: HashSet<LinePair> = HashSet::new();
    let mut candidates = Vec::new();
    for seed in seeds(texts, taken) {
        // A seed on a block already found grows into the same block.
        if covered.contains(&seed) {
            continue;
        }
        if covered.len() >= MAX_GROWN_PAIRS {
            break;
        }
        let run = grow(texts, taken, seed);
        covered.extend(run.pairs());
        if relocated(texts, run) && run.size(texts) >= texts.config.min_copy_lines {
            candidates.push(Candidate::Copy(run));
        }
        let mut removed: Option<Run> = None;
        for pair in run.pairs() {
            if !texts.removed(pair.left) {
                candidates.extend(removed.take().and_then(|stretch| moved(texts, stretch)));
                continue;
            }
            match &mut removed {
                Some(stretch) => stretch.len += 1,
                None => {
                    removed = Some(Run {
                        left: pair.left,
                        right: pair.right,
                        len: 1,
                    });
                }
            }
        }
        candidates.extend(removed.and_then(|stretch| moved(texts, stretch)));
    }
    candidates
}

/// The move a stretch of removed lines makes, if it holds enough code and is relocated.
fn moved(texts: &Texts<'_>, stretch: Run) -> Option<Candidate> {
    (relocated(texts, stretch) && stretch.size(texts) >= texts.config.min_move_lines)
        .then_some(Candidate::Move(stretch))
}

/// Whether a block changed its indentation, or left the hunk that adds it: none of its old
/// lines are removed by that hunk.
fn relocated(texts: &Texts<'_>, run: Run) -> bool {
    run.shift(texts) != 0
        || !run
            .pairs()
            .any(|pair| texts.same_hunk(pair.left, pair.right))
}

/// The block `seed` grows into: along both versions, before and after it, while the lines
/// match, no split or merge took them, the right ones are added, and every line of code keeps
/// the seed's indentation shift.
fn grow(texts: &Texts<'_>, taken: &Taken, seed: LinePair) -> Run {
    let shift = texts.shift(seed.left, seed.right);
    let joins = |left: usize, right: usize| {
        let (Some(old), Some(new)) = (texts.left(left), texts.right(right)) else {
            return false;
        };
        !taken.left(left)
            && !taken.right(right)
            && texts.added(right)
            && alike(texts, old, new)
            && (old.code.is_empty() || texts.shift(left, right) == shift)
    };
    let mut start = seed;
    while start.left > 0 && start.right > 0 && joins(start.left - 1, start.right - 1) {
        start = LinePair {
            left: start.left - 1,
            right: start.right - 1,
        };
    }
    let mut len = seed.left - start.left + 1;
    while joins(start.left + len, start.right + len) {
        len += 1;
    }
    Run {
        left: start.left,
        right: start.right,
        len,
    }
}

/// Whether two lines match in a block: the same code, or alike above the block threshold.
fn alike(texts: &Texts<'_>, old: &Line<'_>, new: &Line<'_>) -> bool {
    old.code == new.code
        || (!old.code.is_empty()
            && !new.code.is_empty()
            && bound(old.chars.len(), new.chars.len()) > texts.config.block_threshold
            && old.similarity(new) > texts.config.block_threshold)
}

/// The pairs of lines of code that seed blocks: an added line no split or merge took with each
/// line of code no split or merge took that has its code, or without one, each that is alike
/// above the block threshold, unless there are more than [`MAX_SEED_MATCHES`], in the order of
/// the added lines.
fn seeds(texts: &Texts<'_>, taken: &Taken) -> Vec<LinePair> {
    let threshold = texts.config.block_threshold;
    let sources: Vec<usize> = (0..texts.left.len())
        .filter(|&line| !taken.left(line) && texts.left(line).is_some_and(|line| line.counts))
        .collect();
    let mut by_code: HashMap<&str, Vec<usize>> = HashMap::new();
    for &line in &sources {
        if let Some(text) = texts.left(line) {
            by_code.entry(text.code).or_default().push(line);
        }
    }
    let length = |line: usize| texts.left(line).map_or(0, |text| text.chars.len());
    let mut by_length: Vec<usize> = sources
        .into_iter()
        .filter(|&line| length(line) <= MAX_COMPARED_CHARS)
        .collect();
    by_length.sort_by_key(|&line| length(line));
    let mut budget = MAX_SEED_COMPARISONS;
    let mut seeds = Vec::new();
    for right in 0..texts.right.len() {
        let Some(line) = texts
            .right(right)
            .filter(|line| line.counts && texts.added(right) && !taken.right(right))
        else {
            continue;
        };
        // A line with the same code elsewhere seeds there alone; the block grows through alike
        // lines either way.
        let exact = by_code.get(line.code).map_or(&[][..], Vec::as_slice);
        if exact.len() > MAX_SEED_MATCHES {
            continue;
        }
        let mut found = exact.to_vec();
        if found.is_empty() && line.chars.len() <= MAX_COMPARED_CHARS {
            // Only lines of a length whose ratio with this one can pass the threshold.
            let own = line.chars.len();
            let low = by_length.partition_point(|&left| {
                length(left) < own && bound(length(left), own) <= threshold
            });
            let high = by_length.partition_point(|&left| {
                length(left) <= own || bound(length(left), own) > threshold
            });
            let pattern = Pattern::new(&line.chars);
            for &left in by_length.get(low..high).unwrap_or_default() {
                if budget == 0 || found.len() > MAX_SEED_MATCHES {
                    break;
                }
                budget -= 1;
                if texts
                    .left(left)
                    .is_some_and(|old| pattern.ratio(&old.chars) > threshold)
                {
                    found.push(left);
                }
            }
        }
        if found.len() <= MAX_SEED_MATCHES {
            found.sort_unstable();
            seeds.extend(found.into_iter().map(|left| LinePair { left, right }));
        }
    }
    seeds
}
