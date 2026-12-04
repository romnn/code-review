//! Blocks of lines moved or copied: runs of added lines matched line for line by runs of
//! removed lines, or by runs of any lines for a copy.

use std::collections::HashMap;

use crate::lines::{Taken, Texts};
use crate::script::LinePair;
use crate::select::Candidate;
use crate::similarity::{Pattern, bound};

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
/// Two lines match when their code is the same or alike above the block threshold.
/// A run of matched pairs goes on while both of its sides go on line for line and every line of
/// code in it keeps one indentation shift.
/// A copy takes any run of lines no split or merge took, a move only a run of removed lines,
/// and either holds at least its configured number of lines of code.
pub(crate) fn find(texts: &Texts<'_>, taken: &Taken) -> Vec<Candidate> {
    let mut pairs = matches(texts, taken);
    // Along each diagonal of the two versions, in order.
    let diagonal = |pair: &LinePair| pair.left + texts.right.len() - pair.right;
    pairs.sort_by_key(|pair| (diagonal(pair), pair.left));
    let mut runs: Vec<Run> = Vec::new();
    let mut shift: Option<isize> = None;
    for pair in pairs {
        let line_shift = texts
            .left(pair.left)
            .filter(|line| !line.code.is_empty())
            .map(|_| texts.shift(pair.left, pair.right));
        match runs.last_mut() {
            Some(run)
                if run.left + run.len == pair.left
                    && run.right + run.len == pair.right
                    && (line_shift.is_none() || shift.is_none() || line_shift == shift) =>
            {
                run.len += 1;
                shift = shift.or(line_shift);
            }
            _ => {
                runs.push(Run {
                    left: pair.left,
                    right: pair.right,
                    len: 1,
                });
                shift = line_shift;
            }
        }
    }
    let config = texts.config;
    let mut candidates = Vec::new();
    for run in runs {
        if run.size(texts) >= config.min_copy_lines {
            candidates.push(Candidate::Copy(run));
        }
        let mut removed: Option<Run> = None;
        for pair in run.pairs().chain([LinePair {
            left: usize::MAX,
            right: usize::MAX,
        }]) {
            if texts.removed.get(pair.left).copied().unwrap_or(false) {
                match &mut removed {
                    Some(moved) => moved.len += 1,
                    None => {
                        removed = Some(Run {
                            left: pair.left,
                            right: pair.right,
                            len: 1,
                        });
                    }
                }
            } else if let Some(moved) = removed.take()
                && moved.size(texts) >= config.min_move_lines
            {
                candidates.push(Candidate::Move(moved));
            }
        }
    }
    candidates
}

/// Every pair of a line no split or merge took and an added line no split or merge took whose
/// code is the same, or alike above the block threshold.
fn matches(texts: &Texts<'_>, taken: &Taken) -> Vec<LinePair> {
    let threshold = texts.config.block_threshold;
    let sources: Vec<usize> = (0..texts.left.len())
        .filter(|&line| !taken.left(line))
        .collect();
    let mut by_code: HashMap<&str, Vec<usize>> = HashMap::new();
    for &line in &sources {
        if let Some(text) = texts.left(line) {
            by_code.entry(text.code).or_default().push(line);
        }
    }
    let length = |line: usize| texts.left(line).map_or(0, |text| text.chars.len());
    let mut by_length = sources;
    by_length.sort_by_key(|&line| length(line));
    let mut pairs = Vec::new();
    for right in 0..texts.right.len() {
        let added = texts.added.get(right).copied().unwrap_or(false);
        let Some(line) = texts.right(right).filter(|_| added && !taken.right(right)) else {
            continue;
        };
        if let Some(same) = by_code.get(line.code) {
            pairs.extend(same.iter().map(|&left| LinePair { left, right }));
        }
        if line.code.is_empty() {
            continue;
        }
        // Only lines of a length whose ratio with this one can pass the threshold.
        let own = line.chars.len();
        let low = by_length
            .partition_point(|&left| length(left) < own && bound(length(left), own) <= threshold);
        let high = by_length
            .partition_point(|&left| length(left) <= own || bound(length(left), own) > threshold);
        let pattern = Pattern::new(&line.chars);
        for &left in by_length.get(low..high).unwrap_or_default() {
            let Some(old) = texts.left(left) else {
                continue;
            };
            if old.code != line.code && pattern.ratio(&old.chars) > threshold {
                pairs.push(LinePair { left, right });
            }
        }
    }
    pairs
}
