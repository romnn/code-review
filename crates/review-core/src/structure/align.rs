//! Aligns the elements of two arrays, and decides which values are equal, within a budget.
//!
//! A histogram diff aligns two runs of elements well, but on long runs of few distinct values
//! its cost grows with the product of their lengths.
//! The budget caps that product across a whole comparison.
//! A stretch over it is first cut at the elements that occur once on each side, which align
//! by themselves, and a piece still over it is removals and additions: honest, only coarser.

use std::cell::Cell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;

use super::Limits;
use super::json::{Document, Value};
use crate::text::{Hunk, diff_tokens};

/// What one comparison may spend, and what it spent.
#[derive(Debug)]
pub(super) struct Budget {
    limits: Limits,
    /// Tokens compared so far to confirm that two values with equal hashes are equal.
    work: Cell<usize>,
    /// The products of the lengths of the stretches diffed so far.
    cells: Cell<usize>,
    /// The bytes of the locations and keys made so far.
    output: Cell<usize>,
}

impl Budget {
    pub fn new(limits: &Limits) -> Self {
        Self {
            limits: limits.clone(),
            work: Cell::new(0),
            cells: Cell::new(0),
            output: Cell::new(0),
        }
    }

    /// Whether confirming equal values took more work than allowed, so some equal values may
    /// have compared unequal, or the edits would hold more bytes than allowed.
    pub fn exceeded(&self) -> bool {
        self.work.get() > self.limits.work || self.output.get() > self.limits.output
    }

    /// Spends `bytes` on the edits before they are made; returns whether they fit, so nothing
    /// past the budget is allocated.
    pub fn spend_output(&self, bytes: usize) -> bool {
        let spent = self.output.get().saturating_add(bytes);
        self.output.set(spent);
        spent <= self.limits.output
    }

    /// Spends `cells` on a diff, if they fit.
    fn spend_cells(&self, cells: usize) -> bool {
        let spent = self.cells.get().saturating_add(cells);
        if spent > self.limits.alignment {
            return false;
        }
        self.cells.set(spent);
        true
    }

    /// Spends `tokens` on confirming two values equal, if they fit.
    fn spend_work(&self, tokens: usize) -> bool {
        let spent = self.work.get().saturating_add(tokens);
        self.work.set(spent);
        spent <= self.limits.work
    }
}

/// A value of one document, compared by its tokens.
#[derive(Debug, Clone, Copy)]
pub(super) struct Element<'d> {
    pub document: &'d Document<'d>,
    pub value: &'d Value,
    pub budget: &'d Budget,
}

impl PartialEq for Element<'_> {
    /// Whether the two values have the same tokens, so they differ at most in whitespace.
    ///
    /// Values whose hashes differ are unequal without a look; equal hashes are confirmed token
    /// by token, so a hash collision never hides a change.
    /// Past the work budget, values compare unequal: that only shows more edits, and the
    /// comparison then falls back anyway.
    fn eq(&self, other: &Self) -> bool {
        let (left, right) = (self.value, other.value);
        if left.hash != right.hash || left.tokens.len() != right.tokens.len() {
            return false;
        }
        if !self.budget.spend_work(left.tokens.len()) {
            return false;
        }
        left.tokens
            .clone()
            .zip(right.tokens.clone())
            .all(|(left_token, right_token)| {
                self.document.token(left_token) == other.document.token(right_token)
            })
    }
}

impl Eq for Element<'_> {}

impl Hash for Element<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.value.hash);
    }
}

/// Aligns `old` with `new` into hunks of unequal elements, in order.
pub(super) fn align(old: &[Element<'_>], new: &[Element<'_>], budget: &Budget) -> Vec<Hunk> {
    let mut hunks = Vec::new();
    stretch(
        Stretch {
            old,
            new,
            old_at: 0,
            new_at: 0,
        },
        budget,
        true,
        &mut hunks,
    );
    hunks
}

/// A run of elements on each side, at offsets into the whole arrays.
#[derive(Clone, Copy)]
struct Stretch<'s, 'd> {
    old: &'s [Element<'d>],
    new: &'s [Element<'d>],
    old_at: usize,
    new_at: usize,
}

/// Aligns one stretch into `hunks`, cutting it at its unique elements when `may_anchor` and
/// it is over budget.
fn stretch(stretch: Stretch<'_, '_>, budget: &Budget, may_anchor: bool, hunks: &mut Vec<Hunk>) {
    let Stretch {
        old,
        new,
        old_at,
        new_at,
    } = stretch;
    let prefix = old
        .iter()
        .zip(new)
        .take_while(|(left, right)| left == right)
        .count();
    let (old, new) = (
        old.get(prefix..).unwrap_or_default(),
        new.get(prefix..).unwrap_or_default(),
    );
    let suffix = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let (old, new) = (
        old.get(..old.len() - suffix).unwrap_or_default(),
        new.get(..new.len() - suffix).unwrap_or_default(),
    );
    let (old_at, new_at) = (old_at + prefix, new_at + prefix);
    let whole = Hunk {
        before: old_at..old_at + old.len(),
        after: new_at..new_at + new.len(),
    };
    if old.is_empty() && new.is_empty() {
        return;
    }
    if old.is_empty() || new.is_empty() {
        hunks.push(whole);
        return;
    }
    if budget.spend_cells(old.len().saturating_mul(new.len())) {
        let offset = |range: Range<usize>, at: usize| at + range.start..at + range.end;
        hunks.extend(diff_tokens(old, new).into_iter().map(|hunk| Hunk {
            before: offset(hunk.before, old_at),
            after: offset(hunk.after, new_at),
        }));
        return;
    }
    if !may_anchor {
        hunks.push(whole);
        return;
    }
    let (mut old_from, mut new_from) = (0, 0);
    let end = Anchor {
        old: old.len(),
        new: new.len(),
    };
    for anchor in unique_anchors(old, new).into_iter().chain([end]) {
        let piece = Stretch {
            old: old.get(old_from..anchor.old).unwrap_or_default(),
            new: new.get(new_from..anchor.new).unwrap_or_default(),
            old_at: old_at + old_from,
            new_at: new_at + new_from,
        };
        self::stretch(piece, budget, false, hunks);
        (old_from, new_from) = (anchor.old + 1, anchor.new + 1);
    }
}

/// An element that occurs once on each side, by its positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Anchor {
    pub old: usize,
    pub new: usize,
}

/// How often the elements with one hash occur on each side, and where one last occurs on the
/// old one.
#[derive(Default)]
struct Occurrences {
    old: usize,
    new: usize,
    old_at: usize,
}

/// The elements that occur exactly once on each side, the longest run of them in the same order
/// on both, as patience diff anchors a diff.
///
/// Elements are counted by hash, which equal elements share, and only an element whose hash
/// occurs once on each side is compared with its counterpart: a collision can cost an anchor,
/// never make one.
fn unique_anchors(old: &[Element<'_>], new: &[Element<'_>]) -> Vec<Anchor> {
    let mut by_hash: HashMap<u64, Occurrences> = HashMap::new();
    for (index, element) in old.iter().enumerate() {
        let occurrences = by_hash.entry(element.value.hash).or_default();
        occurrences.old += 1;
        occurrences.old_at = index;
    }
    for element in new {
        by_hash.entry(element.value.hash).or_default().new += 1;
    }
    let unique: Vec<Anchor> = new
        .iter()
        .enumerate()
        .filter_map(|(new_at, element)| {
            let occurrences = by_hash.get(&element.value.hash)?;
            let once = occurrences.old == 1 && occurrences.new == 1;
            (once && old.get(occurrences.old_at)? == element).then_some(Anchor {
                old: occurrences.old_at,
                new: new_at,
            })
        })
        .collect();
    longest_increasing(&unique)
}

/// The longest run of `anchors`, given in their new order, whose old positions increase too.
pub(super) fn longest_increasing(anchors: &[Anchor]) -> Vec<Anchor> {
    // `tails[length]` is the anchor ending the best run of `length + 1` anchors found so far.
    let mut tails: Vec<usize> = Vec::new();
    let mut previous: Vec<Option<usize>> = Vec::with_capacity(anchors.len());
    for (index, anchor) in anchors.iter().enumerate() {
        let length = tails.partition_point(|&tail| {
            anchors
                .get(tail)
                .is_some_and(|tail_anchor| tail_anchor.old < anchor.old)
        });
        previous.push(
            length
                .checked_sub(1)
                .and_then(|before| tails.get(before).copied()),
        );
        if let Some(tail) = tails.get_mut(length) {
            *tail = index;
        } else {
            tails.push(index);
        }
    }
    let mut run = Vec::with_capacity(tails.len());
    let mut at = tails.last().copied();
    while let Some(index) = at {
        if let Some(&anchor) = anchors.get(index) {
            run.push(anchor);
        }
        at = previous.get(index).copied().flatten();
    }
    run.reverse();
    run
}

#[cfg(test)]
mod tests {
    use super::super::Limits;
    use super::super::json::{self, Document, Shape, Value};
    use super::{Anchor, Budget, Element, longest_increasing, unique_anchors};
    use crate::view::Side;

    /// The elements of the array `document` holds.
    fn elements<'d>(document: &'d Document<'d>, budget: &'d Budget) -> Vec<Element<'d>> {
        let Shape::Array(values) = &document.root.shape else {
            return Vec::new();
        };
        values
            .iter()
            .map(|value| Element {
                document,
                value,
                budget,
            })
            .collect()
    }

    /// An element unique on each side anchors only when its tokens are equal too: two values
    /// whose hashes collide never align.
    #[test]
    fn a_hash_collision_never_anchors() -> Result<(), super::super::Fallback> {
        let limits = Limits::default();
        let budget = Budget::new(&limits);
        let old = json::read("[1, 2, 3]", Side::Base, &limits)?;
        let mut new = json::read("[4, 2, 5]", Side::Head, &limits)?;
        let anchors = unique_anchors(&elements(&old, &budget), &elements(&new, &budget));
        assert_eq!(anchors, [Anchor { old: 1, new: 1 }]);

        // The new `4` and `5` take the hashes of the old `1` and `3`.
        let Shape::Array(values) = &mut new.root.shape else {
            panic!("an array");
        };
        let hash = |document: &Document<'_>, index: usize| match &document.root.shape {
            Shape::Array(values) => values.get(index).map(|value: &Value| value.hash),
            _ => None,
        };
        for (index, collides) in [(0, hash(&old, 0)), (2, hash(&old, 2))] {
            if let (Some(value), Some(collides)) = (values.get_mut(index), collides) {
                value.hash = collides;
            }
        }
        let anchors = unique_anchors(&elements(&old, &budget), &elements(&new, &budget));
        assert_eq!(anchors, [Anchor { old: 1, new: 1 }]);
        Ok(())
    }

    /// The anchors keep the longest run of unique elements in the same order on both sides.
    #[test]
    fn anchors_keep_the_longest_ordered_run() {
        let anchors = |olds: &[usize]| -> Vec<Anchor> {
            olds.iter()
                .enumerate()
                .map(|(new, &old)| Anchor { old, new })
                .collect()
        };
        let kept: Vec<usize> = longest_increasing(&anchors(&[3, 0, 1, 4, 2, 5]))
            .iter()
            .map(|anchor| anchor.old)
            .collect();
        assert_eq!(kept, [0, 1, 2, 5]);
        assert_eq!(longest_increasing(&[]), []);
    }
}
