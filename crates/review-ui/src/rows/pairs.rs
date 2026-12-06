//! Pairs the old and the new lines of a stretch shown in two versions by how alike they are, so
//! an edited line faces its old version side by side, and marks only what changed against it,
//! however many lines were inserted or deleted around it.
//!
//! - Lines the edit script keeps whole, byte for byte, are anchors and always pair.
//! - Between two anchors, one monotone alignment chooses the pairs whose similarities add up to
//!   the most, every other line facing nothing: a pair scores against leaving both lines
//!   unpaired, which costs nothing.
//! - A line's similarity to another is a weighted Dice coefficient of their words, trimmed of
//!   whitespace, where words of letters and digits weigh more than punctuation.
//! - A pair the edit script links, kept code joining its two lines, may pair however little the
//!   two share, such as `Ok(Expectation {` and `Self {`, which keep only their brace; two lines
//!   it does not link pair only when they are mostly alike.
//! - Alignments that score alike are told apart by how many pairs sit beside an anchor or
//!   another pair, then by how close the pairs keep to the diagonals the anchors around them
//!   set, and then by a fixed order.
//!
//! The work is bounded: a stretch between two anchors whose table, or whose comparisons of
//! words, would take more than is left of the budget stays unpaired, its anchors kept, rather
//! than paired in order, which would set every line after an insertion against the wrong one.

use std::cmp::Reverse;
use std::collections::HashMap;

use super::words::words;

/// The most table cells the alignments of one edit script may take together.
const MAX_CELLS: usize = 1 << 20;

/// The most words the alignments of one edit script may compare together.
const MAX_WORK: usize = 1 << 23;

/// How much a word of letters, digits or `_` weighs against punctuation, which weighs one.
const WORD_WEIGHT: u32 = 4;

/// The similarity scale: two lines alike in every word score this much.
const ALIKE: u64 = 1000;

/// The similarity at or above which two lines the edit script does not link may pair.
const UNLINKED_PAIR: u64 = ALIKE / 2;

/// An old line and a new line that face each other, each by its index on its side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct Pair {
    pub old: usize,
    pub new: usize,
}

/// What is left of the work the alignments of one edit script may do.
#[derive(Debug, Clone, Copy)]
pub(super) struct Budget {
    cells: usize,
    work: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            cells: MAX_CELLS,
            work: MAX_WORK,
        }
    }
}

/// The lines of one stretch to pair: each side's lines, how the edit script ties them, and its
/// anchors.
pub(super) struct Stretch<'a> {
    /// The old lines, without their line endings.
    pub old: &'a [&'a str],
    /// The new lines, without their line endings.
    pub new: &'a [&'a str],
    /// Whether kept code joins old line `old` to new line `new`.
    pub linked: &'a dyn Fn(Pair) -> bool,
    /// The lines the edit script keeps whole, byte for byte, in order on both sides.
    pub anchors: &'a [Pair],
}

/// The pairs of `stretch`, in order on both sides, its anchors among them.
pub(super) fn pair(stretch: &Stretch<'_>, budget: &mut Budget) -> Vec<Pair> {
    let mut tokens = Tokens::default();
    let old: Vec<Line> = stretch.old.iter().map(|line| tokens.line(line)).collect();
    let new: Vec<Line> = stretch.new.iter().map(|line| tokens.line(line)).collect();
    let mut pairs = Vec::new();
    let mut from = Pair { old: 0, new: 0 };
    let mut after_anchor = false;
    let ends = stretch
        .anchors
        .iter()
        .copied()
        .map(Some)
        .chain(std::iter::once(None));
    for anchor in ends {
        let to = anchor.unwrap_or(Pair {
            old: old.len(),
            new: new.len(),
        });
        // Anchors out of order on either side, which an edit script never makes, are left out.
        if to.old < from.old || to.new < from.new {
            continue;
        }
        let between = Between {
            old: old.get(from.old..to.old).unwrap_or_default(),
            new: new.get(from.new..to.new).unwrap_or_default(),
            from,
            after_anchor,
            before_anchor: anchor.is_some(),
            linked: stretch.linked,
        };
        pairs.extend(between.align(budget));
        if let Some(anchor) = anchor {
            pairs.push(anchor);
            after_anchor = true;
            from = Pair {
                old: anchor.old + 1,
                new: anchor.new + 1,
            };
        }
    }
    pairs
}

/// A line's words, each by its number among every word of the stretch, sorted, and what they
/// weigh together.
struct Line {
    words: Vec<Word>,
    weight: u32,
}

/// A word of a line: its number, and what it weighs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Word {
    number: u32,
    weight: u32,
}

/// The words of a stretch, numbered as they are first seen.
#[derive(Default)]
struct Tokens<'a> {
    numbers: HashMap<&'a str, u32>,
}

impl<'a> Tokens<'a> {
    /// The words of `line`, whitespace left out.
    fn line(&mut self, line: &'a str) -> Line {
        let mut words: Vec<Word> = words(line)
            .into_iter()
            .filter_map(|range| line.get(range))
            .filter(|word| !word.trim().is_empty())
            .map(|word| {
                let next = u32::try_from(self.numbers.len()).unwrap_or(u32::MAX);
                let number = *self.numbers.entry(word).or_insert(next);
                let weight = if word
                    .chars()
                    .any(|letter| letter.is_alphanumeric() || letter == '_')
                {
                    WORD_WEIGHT
                } else {
                    1
                };
                Word { number, weight }
            })
            .collect();
        words.sort_unstable();
        let weight = words.iter().map(|word| word.weight).sum();
        Line { words, weight }
    }
}

/// How alike two lines are, from 0 to [`ALIKE`]: twice what their shared words weigh, over what
/// all their words weigh.
fn similarity(old: &Line, new: &Line) -> u64 {
    let total = u64::from(old.weight) + u64::from(new.weight);
    if total == 0 {
        return 0;
    }
    let (mut shared, mut i, mut j) = (0_u64, 0, 0);
    while let (Some(left), Some(right)) = (old.words.get(i), new.words.get(j)) {
        match left.number.cmp(&right.number) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                shared += u64::from(left.weight);
                (i, j) = (i + 1, j + 1);
            }
        }
    }
    2 * ALIKE * shared / total
}

/// The lines between two anchors, or between one and an edge of the stretch.
struct Between<'a> {
    old: &'a [Line],
    new: &'a [Line],
    /// Where the lines start in the stretch.
    from: Pair,
    /// Whether an anchor comes right before the lines, and whether one comes right after them.
    after_anchor: bool,
    before_anchor: bool,
    linked: &'a dyn Fn(Pair) -> bool,
}

/// How good an alignment is, compared field by field: what its pairs score, then how many of
/// them sit beside an anchor or another pair, then how far they stray from the anchors'
/// diagonals, in all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
struct Value {
    score: u64,
    beside: u64,
    stray: Reverse<u64>,
}

impl Value {
    /// One more pair beside an anchor or another pair.
    const BESIDE: Self = Self {
        score: 0,
        beside: 1,
        stray: Reverse(0),
    };

    fn plus(self, other: Self) -> Self {
        let (Reverse(stray), Reverse(other_stray)) = (self.stray, other.stray);
        Self {
            score: self.score + other.score,
            beside: self.beside + other.beside,
            stray: Reverse(stray + other_stray),
        }
    }
}

/// The best alignments of the lines before a cell of the table: the one whose last step pairs
/// the two lines before it, and the best other.
#[derive(Debug, Clone, Copy, Default)]
struct Cell {
    paired: Option<Value>,
    other: Option<Value>,
}

impl Cell {
    fn best(self) -> Option<Value> {
        self.paired.max(self.other)
    }
}

/// How the best alignments ending in a cell got there.
#[derive(Debug, Clone, Copy, Default)]
struct Steps {
    /// Whether the pairing step came from an alignment whose last step paired too.
    after_pair: bool,
    /// Whether the other step left an old line unpaired, rather than a new one.
    old_alone: bool,
    /// Whether the other step came from an alignment whose last step paired.
    other_after_pair: bool,
}

impl Between<'_> {
    /// The pairs of these lines, or none when aligning them would overrun `budget`.
    fn align(&self, budget: &mut Budget) -> Vec<Pair> {
        let (rows, columns) = (self.old.len(), self.new.len());
        if rows == 0 || columns == 0 {
            return Vec::new();
        }
        let cells = (rows + 1).saturating_mul(columns + 1);
        let words = |lines: &[Line]| lines.iter().map(|line| line.words.len()).sum::<usize>();
        let work = columns
            .saturating_mul(words(self.old))
            .saturating_add(rows.saturating_mul(words(self.new)));
        if cells > budget.cells || work > budget.work {
            return Vec::new();
        }
        budget.cells -= cells;
        budget.work -= work;
        let mut steps = vec![Steps::default(); cells];
        // The row of the table above the one being filled, and that one.
        let mut above = vec![Cell::default(); columns + 1];
        let mut here = vec![Cell::default(); columns + 1];
        // An anchor right before the lines pairs too, so a first pair beside it follows a pair.
        if let Some(start) = above.first_mut() {
            if self.after_anchor {
                start.paired = Some(Value::default());
            } else {
                start.other = Some(Value::default());
            }
        }
        for column in 1..=columns {
            let left = above.get(column - 1).copied().unwrap_or_default();
            if let Some(cell) = above.get_mut(column) {
                cell.other = left.best();
            }
            if let Some(step) = steps.get_mut(column) {
                step.other_after_pair = left.paired >= left.other;
            }
        }
        for row in 1..=rows {
            for column in 0..=columns {
                let up = above.get(column).copied().unwrap_or_default();
                let left = (column > 0)
                    .then(|| here.get(column - 1).copied())
                    .flatten()
                    .unwrap_or_default();
                let diagonal = (column > 0)
                    .then(|| above.get(column - 1).copied())
                    .flatten()
                    .unwrap_or_default();
                let mut step = Steps::default();
                let paired = (column > 0)
                    .then(|| self.score(row - 1, column - 1))
                    .flatten()
                    .and_then(|pair| {
                        let after_pair = diagonal
                            .paired
                            .map(|value| value.plus(pair).plus(Value::BESIDE));
                        let after_other = diagonal.other.map(|value| value.plus(pair));
                        if after_pair >= after_other {
                            step.after_pair = true;
                            after_pair
                        } else {
                            after_other
                        }
                    });
                // Leaving the old line unpaired comes first in the fixed order, so a new line
                // left unpaired follows the old ones before it.
                let (old_alone, new_alone) = (up.best(), left.best());
                let other = if old_alone >= new_alone {
                    step.old_alone = true;
                    step.other_after_pair = up.paired >= up.other;
                    old_alone
                } else {
                    step.other_after_pair = left.paired >= left.other;
                    new_alone
                };
                if let Some(cell) = here.get_mut(column) {
                    *cell = Cell { paired, other };
                }
                if let Some(entry) = steps.get_mut(row * (columns + 1) + column) {
                    *entry = step;
                }
            }
            std::mem::swap(&mut above, &mut here);
        }
        // The last row is in `above` now.
        // A last pair beside an anchor right after the lines sits beside a pair too.
        let end = above.get(columns).copied().unwrap_or_default();
        let beside = if self.before_anchor {
            Value::BESIDE
        } else {
            Value::default()
        };
        let paired =
            end.paired.is_some() && end.paired.map(|value| value.plus(beside)) >= end.other;
        self.trace(&steps, paired)
    }

    /// What pairing old line `old` with new line `new` adds to an alignment: its score and how
    /// far it strays from the anchors' diagonals; `None` when they may not pair.
    fn score(&self, old: usize, new: usize) -> Option<Value> {
        let (left, right) = (self.old.get(old)?, self.new.get(new)?);
        let alike = similarity(left, right);
        let linked = (self.linked)(Pair {
            old: self.from.old + old,
            new: self.from.new + new,
        });
        let score = if linked {
            alike.max(1)
        } else if alike >= UNLINKED_PAIR {
            alike
        } else {
            return None;
        };
        // The diagonal of the anchor before the lines runs through their first two, and the
        // diagonal of the one after through their last two.
        let (rows, columns) = (self.old.len(), self.new.len());
        let stray = old.abs_diff(new).min((rows - old).abs_diff(columns - new));
        Some(Value {
            score,
            beside: 0,
            stray: Reverse(u64::try_from(stray).unwrap_or(u64::MAX)),
        })
    }

    /// The pairs of the best alignment, read back from its `steps` from the table's last cell,
    /// `paired` saying whether the alignment ending there ends with a pair.
    fn trace(&self, steps: &[Steps], mut paired: bool) -> Vec<Pair> {
        let columns = self.new.len();
        let (mut row, mut column) = (self.old.len(), columns);
        let mut pairs = Vec::new();
        while row > 0 || column > 0 {
            let step = steps
                .get(row * (columns + 1) + column)
                .copied()
                .unwrap_or_default();
            if paired && row > 0 && column > 0 {
                pairs.push(Pair {
                    old: self.from.old + row - 1,
                    new: self.from.new + column - 1,
                });
                paired = step.after_pair;
                (row, column) = (row - 1, column - 1);
            } else {
                paired = step.other_after_pair;
                if row > 0 && (step.old_alone || column == 0) {
                    row -= 1;
                } else {
                    column -= 1;
                }
            }
        }
        pairs.reverse();
        pairs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pairs of `old` and `new`, with `links` the pairs the edit script links and `anchors`
    /// its anchors, under the default budget.
    fn pairs(old: &[&str], new: &[&str], links: &[(usize, usize)], anchors: &[Pair]) -> Vec<Pair> {
        let linked = |pair: Pair| links.contains(&(pair.old, pair.new));
        pair(
            &Stretch {
                old,
                new,
                linked: &linked,
                anchors,
            },
            &mut Budget::default(),
        )
    }

    /// The pairs of `old` and `new` around `anchors` under what is left of `budget`, no pair
    /// linked.
    fn within(old: &[&str], new: &[&str], anchors: &[Pair], budget: &mut Budget) -> Vec<Pair> {
        pair(
            &Stretch {
                old,
                new,
                linked: &|_| false,
                anchors,
            },
            budget,
        )
    }

    /// Three edited lines and a line inserted above them, which pair without it, as
    /// [`an_inserted_line_shifts_no_pair`] shows: aligning them takes a table of 4 by 5 cells,
    /// and compares each old line's words, seven in all, with each of the 4 new lines, and each
    /// new line's, fifteen, with each of the 3 old ones, 73 comparisons.
    const OLD: [&str; 3] = [
        "    + second_value",
        "    + third_value",
        "    + fourth_value;",
    ];
    const NEW: [&str; 4] = [
        "    + inserted_value",
        "    + second_value * 2",
        "    + third_value * 3",
        "    + fourth_value * 4;",
    ];
    const PAIRED: [Pair; 3] = [
        Pair { old: 0, new: 1 },
        Pair { old: 1, new: 2 },
        Pair { old: 2, new: 3 },
    ];

    fn at(old: usize, new: usize) -> Pair {
        Pair { old, new }
    }

    /// A line inserted among edited lines faces nothing, and each edited line faces its old
    /// version, rather than every line after the insertion facing the one before its own.
    #[test]
    fn an_inserted_line_shifts_no_pair() {
        assert_eq!(pairs(&OLD, &NEW, &[], &[]), PAIRED);
    }

    /// A line the edit script links pairs however little it shares, as ADR 6's
    /// `Ok(Expectation {` and `Self {` share only their brace; unlinked, they would not.
    #[test]
    fn a_linked_pair_may_share_only_a_brace() {
        let old = ["        Ok(Expectation {"];
        let new = ["        Self {"];
        assert_eq!(pairs(&old, &new, &[(0, 0)], &[]), [at(0, 0)]);
        assert_eq!(pairs(&old, &new, &[], &[]), []);
    }

    /// Of two lines equally like an old one, the one beside an anchor pairs.
    #[test]
    fn ties_pair_beside_an_anchor() {
        let old = ["{", "value = 1;"];
        let new = ["{", "value = 2;", "value = 2;"];
        assert_eq!(pairs(&old, &new, &[], &[at(0, 0)]), [at(0, 0), at(1, 1)]);
        let old = ["value = 1;", "}"];
        let new = ["value = 2;", "value = 2;", "}"];
        assert_eq!(pairs(&old, &new, &[], &[at(1, 2)]), [at(0, 1), at(1, 2)]);
    }

    /// A stretch whose table takes more cells than are left pairs nothing, rather than its
    /// lines in order, and takes nothing of the budget.
    #[test]
    fn past_the_cell_budget_nothing_pairs() {
        let mut short = Budget {
            cells: 19,
            work: MAX_WORK,
        };
        assert_eq!(within(&OLD, &NEW, &[], &mut short), []);
        assert_eq!(short.cells, 19);
        let mut enough = Budget {
            cells: 20,
            work: MAX_WORK,
        };
        assert_eq!(within(&OLD, &NEW, &[], &mut enough), PAIRED);
        assert_eq!(enough.cells, 0);
    }

    /// A stretch whose words take more comparisons than are left pairs nothing either.
    #[test]
    fn past_the_word_budget_nothing_pairs() {
        let mut short = Budget {
            cells: MAX_CELLS,
            work: 72,
        };
        assert_eq!(within(&OLD, &NEW, &[], &mut short), []);
        let mut enough = Budget {
            cells: MAX_CELLS,
            work: 73,
        };
        assert_eq!(within(&OLD, &NEW, &[], &mut enough), PAIRED);
    }

    /// The stretches of one script share its budget: once the first has taken its part, a
    /// second that needs more than is left keeps only its anchor, while the first keeps its
    /// pairs.
    #[test]
    fn stretches_share_one_budget() {
        let twice = |first: &[&'static str], last: &'static str| -> Vec<&'static str> {
            [first, &[last], first].concat()
        };
        let (old, new) = (twice(&OLD, "}"), twice(&NEW, "}"));
        let anchor = at(3, 4);
        let mut budget = Budget {
            cells: 20 + 19,
            work: MAX_WORK,
        };
        let mut first = PAIRED.to_vec();
        first.push(anchor);
        assert_eq!(within(&old, &new, &[anchor], &mut budget), first);
        let mut budget = Budget {
            cells: 20 + 20,
            work: MAX_WORK,
        };
        let both: Vec<Pair> = first
            .iter()
            .copied()
            .chain(PAIRED.iter().map(|pair| at(pair.old + 4, pair.new + 5)))
            .collect();
        assert_eq!(within(&old, &new, &[anchor], &mut budget), both);
    }
}
