//! Choosing a revision's moves among its candidate blocks: the set of whole blocks, disjoint on
//! both sides, that leaves the least removed and added, kept only where it is unambiguous.
//!
//! Every removed and every added line costs one.
//! A block saves two for each pair of lines of code its runs hold, while the lines between its
//! runs keep their cost, so a weak bridge never beats a strong exact block.
//! Leaving everything removed and added saves nothing.
//! Among selections that save as much, fewer blocks win, then more paired lines; how far code
//! moved counts for nothing.
//!
//! Blocks compete only within a conflict component, the blocks linked by sharing a line on
//! either side, so each component is searched on its own, every block included and excluded in
//! turn, under one budget of search states for the revision.
//! A component too large to search, or one the budget runs out on, keeps its code removed and
//! added: nothing is chosen greedily instead.
//!
//! A block of the best selection shows only when every pair of lines of code behind it is in
//! every selection that saves within one pair of the best.
//! A competing source or destination, or a near-best selection without the pairing, leaves the
//! code removed and added; the same pairing split into two blocks is no competition.

use std::cmp::Reverse;

use super::candidates::{Block, Candidates};

/// The most blocks a component may hold before the blocks that never beat another are dropped.
const MAX_COMPONENT_BLOCKS: usize = 256;
/// The most blocks a component's search may include and exclude.
const MAX_SEARCHED_BLOCKS: usize = 16;
/// How many states the searches of a revision's components may visit together.
const MAX_SEARCH_STATES: usize = 1_000_000;
/// What one pair of matched lines saves: a selection saving this much less than the best is
/// near it.
const PAIR_SAVING: usize = 2;

/// Chooses the blocks to show as moves, by index into the candidates' blocks, in order.
pub(super) fn select(candidates: &Candidates) -> Vec<usize> {
    select_within(candidates, MAX_SEARCH_STATES)
}

/// Chooses the blocks to show as moves, as [`select`] does, with `states` to search.
fn select_within(candidates: &Candidates, mut states: usize) -> Vec<usize> {
    let mut selected = Vec::new();
    for component in components(&candidates.blocks) {
        selected.extend(choose(candidates, &component, &mut states));
    }
    selected.sort_unstable();
    selected
}

/// Groups the blocks, by index, into conflict components, each in index order and ordered by its
/// first block.
fn components(blocks: &[Block]) -> Vec<Vec<usize>> {
    let mut parents: Vec<usize> = (0..blocks.len()).collect();
    // Sweeps each side's spans in order, joining each span to the ones before it that it
    // overlaps.
    for source in [true, false] {
        let mut spans: Vec<(usize, usize, usize, usize)> = blocks
            .iter()
            .enumerate()
            .map(|(index, block)| {
                let (source_core, target_core) = &block.core;
                let span = if source { source_core } else { target_core };
                (span.chunk, span.lines.start, span.lines.end, index)
            })
            .collect();
        spans.sort_unstable();
        let mut open: Option<(usize, usize, usize)> = None;
        for (chunk, start, end, index) in spans {
            match open {
                Some((open_chunk, open_end, first)) if open_chunk == chunk && start < open_end => {
                    union(&mut parents, first, index);
                    open = Some((chunk, open_end.max(end), first));
                }
                _ => open = Some((chunk, end, index)),
            }
        }
    }
    let mut components: Vec<Vec<usize>> = Vec::new();
    let mut slots: Vec<Option<usize>> = vec![None; blocks.len()];
    for index in 0..blocks.len() {
        let root = find(&mut parents, index);
        if let Some(slot) = slots.get(root).copied().flatten() {
            if let Some(component) = components.get_mut(slot) {
                component.push(index);
            }
        } else {
            if let Some(entry) = slots.get_mut(root) {
                *entry = Some(components.len());
            }
            components.push(vec![index]);
        }
    }
    components
}

fn find(parents: &mut [usize], mut index: usize) -> usize {
    while let Some(&parent) = parents.get(index) {
        if parent == index {
            break;
        }
        // Halving the path keeps later lookups short.
        let grandparent = parents.get(parent).copied().unwrap_or(parent);
        if let Some(entry) = parents.get_mut(index) {
            *entry = grandparent;
        }
        index = grandparent;
    }
    index
}

fn union(parents: &mut [usize], left: usize, right: usize) {
    let (left, right) = (find(parents, left), find(parents, right));
    let (root, child) = (left.min(right), left.max(right));
    if let Some(entry) = parents.get_mut(child) {
        *entry = root;
    }
}

/// One block of a component, as its search sees it.
struct Choice<'a> {
    /// The block's index into the candidates' blocks.
    index: usize,
    block: &'a Block,
}

impl Choice<'_> {
    fn saving(&self) -> usize {
        self.block.substantive * PAIR_SAVING
    }

    fn conflicts(&self, other: &Self) -> bool {
        let ((source, target), (other_source, other_target)) =
            (&self.block.core, &other.block.core);
        source.overlaps(other_source) || target.overlaps(other_target)
    }

    /// The first line of run `seed` this block pairs, if it pairs any of it.
    fn from(&self, seed: usize) -> Option<usize> {
        self.block
            .segments
            .iter()
            .find(|segment| segment.seed == seed)
            .map(|segment| segment.from)
    }

    /// Whether this block pairs every pair of lines of code that `other` pairs.
    fn holds(&self, other: &Self, candidates: &Candidates) -> bool {
        other.block.segments.iter().all(|segment| {
            let Some(len) = candidates.seeds.get(segment.seed).map(|seed| seed.len) else {
                return false;
            };
            let missed = match self.from(segment.seed) {
                Some(from) if from <= segment.from => return true,
                Some(from) => segment.from..from.min(len),
                None => segment.from..len,
            };
            candidates.code_lines(segment.seed, missed) == 0
        })
    }
}

/// The blocks of `component` to show as moves, by index into the candidates' blocks.
fn choose(candidates: &Candidates, component: &[usize], states: &mut usize) -> Vec<usize> {
    if component.len() > MAX_COMPONENT_BLOCKS {
        return Vec::new();
    }
    let choices: Vec<Choice<'_>> = component
        .iter()
        .filter_map(|&index| {
            Some(Choice {
                index,
                block: candidates.blocks.get(index)?,
            })
        })
        .collect();
    let choices = undominated(choices, candidates);
    if choices.len() > MAX_SEARCHED_BLOCKS {
        return Vec::new();
    }
    let mut search = Search::new(&choices, states);
    let Some(best) = search.best() else {
        return Vec::new();
    };
    let Some(robust) = search.robust(&best, candidates) else {
        return Vec::new();
    };
    choices
        .iter()
        .zip(robust)
        .filter(|(_, robust)| *robust)
        .map(|(choice, _)| choice.index)
        .collect()
}

/// Drops every block another beats in every selection: one whose pairs it holds too, that
/// competes with nothing the other does not compete with, and that holds more pairs, more
/// lines, or comes first.
///
/// Swapping such a block for the one that beats it keeps any selection possible and saves no
/// less, so the best selections never need it, and it competes with nothing: it is a weaker
/// account of the same pairing, such as one run of a block bridged across an inserted line.
fn undominated<'a>(choices: Vec<Choice<'a>>, candidates: &Candidates) -> Vec<Choice<'a>> {
    let count = choices.len();
    let conflicts: Vec<Vec<bool>> = choices
        .iter()
        .enumerate()
        .map(|(left, choice)| {
            choices
                .iter()
                .enumerate()
                .map(|(right, other)| left != right && choice.conflicts(other))
                .collect()
        })
        .collect();
    let conflict = |left: usize, right: usize| {
        conflicts
            .get(left)
            .and_then(|row| row.get(right))
            .copied()
            .unwrap_or(false)
    };
    let rank = |index: usize, choice: &Choice<'_>| {
        (choice.block.substantive, choice.block.equal, Reverse(index))
    };
    let dominates = |winner: usize, loser: usize| {
        let (Some(strong), Some(weak)) = (choices.get(winner), choices.get(loser)) else {
            return false;
        };
        winner != loser
            && rank(winner, strong) > rank(loser, weak)
            && strong.holds(weak, candidates)
            && (0..count).all(|other| {
                other == winner
                    || other == loser
                    || !conflict(winner, other)
                    || conflict(loser, other)
            })
    };
    let beaten: Vec<bool> = (0..count)
        .map(|loser| (0..count).any(|winner| dominates(winner, loser)))
        .collect();
    choices
        .into_iter()
        .zip(beaten)
        .filter(|(_, beaten)| !beaten)
        .map(|(choice, _)| choice)
        .collect()
}

/// A stretch of a run that a block of the best selection pairs, within which the same choices
/// hold every pair.
struct Stretch {
    /// The choice of the best selection that holds it, by bit.
    owner: usize,
    /// The choices that hold it, as bits.
    holders: u64,
    /// Whether every selection near the best holds it.
    robust: bool,
}

/// The best selection of a component: its blocks as bits, by position among the choices.
#[derive(Debug, Clone, Copy)]
struct Best {
    chosen: u64,
    saving: usize,
    blocks: usize,
    lines: usize,
}

impl Best {
    /// How selections rank: by saving, then fewer blocks, then more paired lines.
    fn rank(&self) -> (usize, Reverse<usize>, usize) {
        (self.saving, Reverse(self.blocks), self.lines)
    }
}

/// The include-and-exclude search over one component's blocks, under the revision's budget of
/// states.
struct Search<'a, 'b> {
    choices: &'a [Choice<'b>],
    /// Each choice's conflicts, as bits.
    conflicts: Vec<u64>,
    states: &'a mut usize,
}

/// One state of a search: the choices decided so far and what they add up to.
#[derive(Clone, Copy)]
struct State {
    at: usize,
    chosen: u64,
    blocked: u64,
    saving: usize,
    blocks: usize,
    lines: usize,
}

impl<'a, 'b> Search<'a, 'b> {
    const START: State = State {
        at: 0,
        chosen: 0,
        blocked: 0,
        saving: 0,
        blocks: 0,
        lines: 0,
    };

    fn new(choices: &'a [Choice<'b>], states: &'a mut usize) -> Self {
        let conflicts = choices
            .iter()
            .enumerate()
            .map(|(own, choice)| {
                choices
                    .iter()
                    .enumerate()
                    .filter(|&(bit, other)| bit != own && choice.conflicts(other))
                    .fold(0, |bits, (bit, _)| bits | (1 << bit))
            })
            .collect();
        Self {
            choices,
            conflicts,
            states,
        }
    }

    /// Spends one state of the budget, or says it has run out.
    fn visit(&mut self) -> Option<()> {
        *self.states = self.states.checked_sub(1)?;
        Some(())
    }

    /// The most the choices from `state.at` on that it has not blocked could save.
    fn bound(&self, state: &State) -> usize {
        self.choices
            .iter()
            .enumerate()
            .skip(state.at)
            .filter(|&(bit, _)| state.blocked & (1 << bit) == 0)
            .map(|(_, choice)| choice.saving())
            .sum()
    }

    /// The state after deciding the choice at `state.at`, taken or left.
    fn next(&self, state: &State, take: bool) -> Option<State> {
        let bit = 1 << state.at;
        let choice = self.choices.get(state.at)?;
        if !take {
            return Some(State {
                at: state.at + 1,
                ..*state
            });
        }
        (state.blocked & bit == 0).then(|| State {
            at: state.at + 1,
            chosen: state.chosen | bit,
            blocked: state.blocked | self.conflicts.get(state.at).copied().unwrap_or_default(),
            saving: state.saving + choice.saving(),
            blocks: state.blocks + 1,
            lines: state.lines + choice.block.equal,
        })
    }

    /// The best selection, or `None` when the budget runs out first.
    fn best(&mut self) -> Option<Best> {
        let mut best = Best {
            chosen: 0,
            saving: 0,
            blocks: 0,
            lines: 0,
        };
        self.best_from(Self::START, &mut best)?;
        Some(best)
    }

    fn best_from(&mut self, state: State, best: &mut Best) -> Option<()> {
        self.visit()?;
        if state.saving + self.bound(&state) < best.saving {
            return Some(());
        }
        if state.at == self.choices.len() {
            let found = Best {
                chosen: state.chosen,
                saving: state.saving,
                blocks: state.blocks,
                lines: state.lines,
            };
            if found.rank() > best.rank() {
                *best = found;
            }
            return Some(());
        }
        for take in [true, false] {
            if let Some(next) = self.next(&state, take) {
                self.best_from(next, best)?;
            }
        }
        Some(())
    }

    /// Whether each choice is a block of `best` whose every pair of lines of code every
    /// selection within one pair of it holds too, or `None` when the budget runs out first.
    fn robust(&mut self, best: &Best, candidates: &Candidates) -> Option<Vec<bool>> {
        let mut stretches: Vec<Stretch> = Vec::new();
        for (bit, choice) in self.choices.iter().enumerate() {
            if best.chosen & (1 << bit) == 0 {
                continue;
            }
            for segment in &choice.block.segments {
                let Some(len) = candidates.seeds.get(segment.seed).map(|seed| seed.len) else {
                    continue;
                };
                // Where other choices start pairing the run, the choices that hold a pair
                // change.
                let mut bounds: Vec<usize> = self
                    .choices
                    .iter()
                    .filter_map(|other| other.from(segment.seed))
                    .filter(|&from| segment.from < from && from < len)
                    .chain([segment.from, len])
                    .collect();
                bounds.sort_unstable();
                bounds.dedup();
                for pair in bounds.windows(2) {
                    let &[low, high] = pair else {
                        continue;
                    };
                    if candidates.code_lines(segment.seed, low..high) == 0 {
                        continue;
                    }
                    let holders = self
                        .choices
                        .iter()
                        .enumerate()
                        .filter(|(_, other)| {
                            other.from(segment.seed).is_some_and(|from| from <= low)
                        })
                        .fold(0, |bits, (holder, _)| bits | (1 << holder));
                    stretches.push(Stretch {
                        owner: bit,
                        holders,
                        robust: true,
                    });
                }
            }
        }
        let floor = best.saving.saturating_sub(PAIR_SAVING);
        self.near_from(Self::START, floor, &mut stretches)?;
        Some(
            (0..self.choices.len())
                .map(|bit| {
                    best.chosen & (1 << bit) != 0
                        && stretches
                            .iter()
                            .filter(|stretch| stretch.owner == bit)
                            .all(|stretch| stretch.robust)
                })
                .collect(),
        )
    }

    /// Visits every selection from `state` on that saves at least `floor`, marking the
    /// stretches it holds none of as not robust.
    fn near_from(&mut self, state: State, floor: usize, stretches: &mut [Stretch]) -> Option<()> {
        self.visit()?;
        let settled = stretches.iter().all(|stretch| !stretch.robust);
        if state.saving + self.bound(&state) < floor || settled {
            return Some(());
        }
        if state.at == self.choices.len() {
            for stretch in stretches.iter_mut() {
                if state.chosen & stretch.holders == 0 {
                    stretch.robust = false;
                }
            }
            return Some(());
        }
        for take in [true, false] {
            if let Some(next) = self.next(&state, take) {
                self.near_from(next, floor, stretches)?;
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_SEARCHED_BLOCKS, select, select_within};
    use crate::analysis::moves::tests::{chunk, line};
    use crate::analysis::moves::{candidates, take_what_may_have_stayed};

    /// One block of twenty lines moved whole, and `rivals` short blocks that each take three of
    /// its lines to a file of their own: the long block saves far more than any set of rivals.
    fn contest(rivals: usize) -> Vec<usize> {
        let lines: Vec<String> = (0..20).map(line).collect();
        let mut chunks = vec![chunk(0, &lines, &[]), chunk(1, &[], &lines)];
        for rival in 0..rivals {
            chunks.push(chunk(2 + rival, &[], &lines[rival..rival + 3]));
        }
        take_what_may_have_stayed(&mut chunks);
        let Ok(found) = candidates::generate(&chunks) else {
            panic!("generation stays within its bounds");
        };
        select(&found)
            .into_iter()
            .filter_map(|block| found.blocks.get(block))
            .map(|block| block.target.chunk)
            .collect()
    }

    /// A component the search can take whole shows its best block; one block more, and the
    /// whole component stays removed and added rather than chosen greedily.
    #[test]
    fn a_component_past_the_search_cap_stays_removed_and_added() {
        assert_eq!(contest(MAX_SEARCHED_BLOCKS - 1), [1]);
        assert_eq!(contest(MAX_SEARCHED_BLOCKS), [] as [usize; 0]);
    }

    /// A search that runs out of states before it settles shows nothing of its component.
    #[test]
    fn a_search_past_its_budget_shows_nothing() {
        let lines: Vec<String> = (0..20).map(line).collect();
        let mut chunks = vec![
            chunk(0, &lines, &[]),
            chunk(1, &[], &lines),
            chunk(2, &[], &lines[3..6]),
        ];
        take_what_may_have_stayed(&mut chunks);
        let Ok(found) = candidates::generate(&chunks) else {
            panic!("generation stays within its bounds");
        };
        assert_ne!(select_within(&found, 1_000), [] as [usize; 0]);
        assert_eq!(select_within(&found, 3), [] as [usize; 0]);
    }
}
