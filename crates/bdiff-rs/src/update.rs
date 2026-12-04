//! Lines updated in place: a removed and an added line of one hunk that are alike, kept only
//! where no other such pair crosses them.

use crate::lines::{Line, MAX_HUNK_PAIRS, Taken, Texts, fraction};
use crate::similarity::{Pattern, bound};

/// The most candidate updates in one hunk; a hunk with more has none, since removing the ones
/// that cross takes time growing with their square.
const MAX_CANDIDATES: usize = 4096;

/// A removed line and the added line it may have become, with how alike they are.
#[derive(Debug, Clone)]
pub(crate) struct Update {
    pub left: usize,
    pub right: usize,
    /// The paper's combined score: the lines' own similarity and their context's, weighed.
    pub score: f64,
}

impl Update {
    /// Whether this pair and `other` cross: one is above the other on one side and below it on
    /// the other.
    fn crosses(&self, other: &Self) -> bool {
        (self.left < other.left && self.right > other.right)
            || (self.left > other.left && self.right < other.right)
    }
}

/// Finds the candidate updates of every hunk that pairs at most [`MAX_HUNK_PAIRS`] lines and
/// has at most [`MAX_CANDIDATES`] of them.
pub(crate) fn find(texts: &Texts<'_>, taken: &Taken) -> Vec<Update> {
    let config = texts.config;
    let mut updates = Vec::new();
    for hunk in &texts.hunks {
        let removed: Vec<usize> = hunk.left.clone().filter(|&l| !taken.left(l)).collect();
        let added: Vec<usize> = hunk.right.clone().filter(|&r| !taken.right(r)).collect();
        if removed.len().saturating_mul(added.len()) > MAX_HUNK_PAIRS {
            continue;
        }
        let mut candidates = Vec::new();
        'pairs: for &right in &added {
            let Some(line) = texts.right(right) else {
                continue;
            };
            let pattern = line.comparable().then(|| Pattern::new(&line.chars));
            for &left in &removed {
                let Some(old) = texts.left(left) else {
                    continue;
                };
                // Even a full context cannot lift a pair this unlike to the threshold.
                let highest = config.line_weight * bound(old.chars.len(), line.chars.len())
                    + (1.0 - config.line_weight);
                if highest < config.update_threshold {
                    continue;
                }
                let content = match &pattern {
                    _ if old.code == line.code => 1.0,
                    Some(pattern) if old.comparable() => pattern.ratio(&old.chars),
                    _ => 0.0,
                };
                let score = config.line_weight * content
                    + (1.0 - config.line_weight) * context(texts, left, right);
                if score >= config.update_threshold {
                    candidates.push(Update { left, right, score });
                    if candidates.len() > MAX_CANDIDATES {
                        break 'pairs;
                    }
                }
            }
        }
        if candidates.len() > MAX_CANDIDATES {
            continue;
        }
        updates.extend(uncrossed(candidates));
    }
    updates
}

/// The share of the lines around left line `left` and right line `right`, up to the context's
/// size above and below, that the other side's lines there also hold.
fn context(texts: &Texts<'_>, left: usize, right: usize) -> f64 {
    let size = texts.config.context_lines;
    let above = |lines: &[Line<'_>], line: usize| -> Vec<usize> {
        (line.saturating_sub(size)..line.min(lines.len())).collect()
    };
    let below = |lines: &[Line<'_>], line: usize| -> Vec<usize> {
        (line + 1..line.saturating_add(1).saturating_add(size).min(lines.len())).collect()
    };
    let mut matched = 0;
    let mut total = 0;
    for (old, new) in [
        (above(&texts.left, left), above(&texts.right, right)),
        (below(&texts.left, left), below(&texts.right, right)),
    ] {
        total += old.len().max(new.len());
        let mut unused: Vec<&str> = new
            .iter()
            .filter_map(|&line| texts.right(line).map(|line| line.code))
            .collect();
        for line in old.iter().filter_map(|&line| texts.left(line)) {
            if let Some(found) = unused.iter().position(|code| *code == line.code) {
                unused.swap_remove(found);
                matched += 1;
            }
        }
    }
    fraction(matched, total)
}

/// The candidates left once those crossing others are removed, the one crossing the most
/// first, and of those the weakest.
fn uncrossed(candidates: Vec<Update>) -> Vec<Update> {
    let mut crossings: Vec<usize> = candidates
        .iter()
        .map(|candidate| {
            candidates
                .iter()
                .filter(|other| candidate.crosses(other))
                .count()
        })
        .collect();
    let mut alive = vec![true; candidates.len()];
    loop {
        let worst = candidates
            .iter()
            .zip(&crossings)
            .enumerate()
            .filter(|&(index, (_, &count))| count > 0 && alive.get(index) == Some(&true))
            .max_by(|(_, (left, left_count)), (_, (right, right_count))| {
                left_count
                    .cmp(right_count)
                    .then_with(|| right.score.total_cmp(&left.score))
            })
            .map(|(index, _)| index);
        let Some(worst) = worst else {
            break;
        };
        if let Some(slot) = alive.get_mut(worst) {
            *slot = false;
        }
        if let Some(removed) = candidates.get(worst) {
            for ((other, count), &live) in candidates.iter().zip(&mut crossings).zip(&alive) {
                if live && removed.crosses(other) {
                    *count = count.saturating_sub(1);
                }
            }
        }
    }
    candidates
        .into_iter()
        .zip(alive)
        .filter_map(|(candidate, live)| live.then_some(candidate))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(left: usize, right: usize, score: f64) -> Update {
        Update { left, right, score }
    }

    /// A pair crossing two others goes, and the two it crossed stay.
    #[test]
    fn the_pair_crossing_the_most_goes_first() {
        let kept = uncrossed(vec![
            update(0, 0, 0.9),
            update(2, 1, 0.9),
            update(1, 2, 0.6),
            update(3, 3, 0.9),
        ]);
        let pairs: Vec<(usize, usize)> = kept.iter().map(|u| (u.left, u.right)).collect();
        // (2, 1) and (1, 2) cross each other once each; the weaker goes.
        assert_eq!(pairs, [(0, 0), (2, 1), (3, 3)]);
    }
}
