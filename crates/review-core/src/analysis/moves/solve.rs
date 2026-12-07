//! Choosing a revision's moves among its candidate blocks, every one of which pairs a witness
//! line: the set of whole blocks, disjoint on both sides, that leaves the least removed and
//! added.
//!
//! A block saves one for each pair of lines of code its runs hold, while the lines between its
//! runs save nothing, so a weak bridge never beats a strong exact block.
//! Among selections that save as much, fewer blocks win, then more paired lines, then the first
//! found; how far code moved counts for nothing.
//!
//! Blocks compete only within a conflict component, the blocks linked by sharing a line on
//! either side, so each component is searched on its own, every block included and excluded in
//! turn, under one budget of search states for the revision.
//! A component too large to search, or one the budget runs out on, keeps its code removed and
//! added: nothing is chosen greedily instead.
//!
//! No fold rests on the search: a witness line occurs once in the base and once in the head,
//! so a block that pairs one has no other source or destination, whatever else was searched.

use std::cmp::Reverse;

use super::candidates::Block;

/// The most blocks a component's search may include and exclude.
const MAX_SEARCHED_BLOCKS: usize = 16;
/// How many states the searches of a revision's components may visit together.
const MAX_SEARCH_STATES: usize = 1_000_000;

/// Chooses the blocks to show as moves, by index into `blocks`, in order.
pub(super) fn select(blocks: &[Block]) -> Vec<usize> {
    select_within(blocks, MAX_SEARCH_STATES)
}

/// Chooses the blocks to show as moves, as [`select`] does, with `states` to search.
fn select_within(blocks: &[Block], mut states: usize) -> Vec<usize> {
    let mut selected = Vec::new();
    for component in components(blocks) {
        selected.extend(choose(blocks, &component, &mut states));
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
        self.block.substantive
    }

    fn conflicts(&self, other: &Self) -> bool {
        let ((source, target), (other_source, other_target)) =
            (&self.block.core, &other.block.core);
        source.overlaps(other_source) || target.overlaps(other_target)
    }
}

/// The blocks of `component` to show as moves, by index into `blocks`.
fn choose(blocks: &[Block], component: &[usize], states: &mut usize) -> Vec<usize> {
    if component.len() > MAX_SEARCHED_BLOCKS {
        return Vec::new();
    }
    let choices: Vec<Choice<'_>> = component
        .iter()
        .filter_map(|&index| {
            Some(Choice {
                index,
                block: blocks.get(index)?,
            })
        })
        .collect();
    let mut search = Search::new(&choices, states);
    let Some(best) = search.best() else {
        return Vec::new();
    };
    choices
        .iter()
        .enumerate()
        .filter(|&(bit, _)| best.chosen & (1 << bit) != 0)
        .map(|(_, choice)| choice.index)
        .collect()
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
}

#[cfg(test)]
mod tests {
    use super::{MAX_SEARCHED_BLOCKS, select, select_within};
    use crate::analysis::moves::candidates::{Block, Span};

    /// A block from lines `source` of removed chunk `from` to lines `target` of added chunk
    /// `to`, one run of lines of code.
    fn block(
        from: usize,
        source: std::ops::Range<usize>,
        to: usize,
        target: std::ops::Range<usize>,
    ) -> Block {
        let (source, target) = (
            Span {
                chunk: from,
                lines: source,
            },
            Span {
                chunk: to,
                lines: target,
            },
        );
        let len = source.lines.len();
        Block {
            core: (source.clone(), target.clone()),
            source,
            target,
            runs: 1,
            substantive: len,
            equal: len,
            witnesses: 1,
        }
    }

    /// One block of twenty lines moved whole, and `rivals` blocks that each take three of its
    /// lines to a chunk of their own: the long block saves more than any set of rivals.
    fn contest(rivals: usize) -> Vec<Block> {
        let mut blocks = vec![block(0, 0..20, 1, 0..20)];
        blocks.extend((0..rivals).map(|rival| block(0, rival..rival + 3, 2 + rival, 0..3)));
        blocks
    }

    /// A component the search can take whole shows its best block; one block more, and the
    /// whole component stays removed and added rather than chosen greedily.
    #[test]
    fn a_component_past_the_search_cap_stays_removed_and_added() {
        assert_eq!(select(&contest(MAX_SEARCHED_BLOCKS - 1)), [0]);
        assert_eq!(select(&contest(MAX_SEARCHED_BLOCKS)), [] as [usize; 0]);
    }

    /// A search that runs out of states before it settles shows nothing of its component.
    #[test]
    fn a_search_past_its_budget_shows_nothing() {
        let blocks = contest(1);
        assert_eq!(select_within(&blocks, 1_000), [0]);
        assert_eq!(select_within(&blocks, 3), [] as [usize; 0]);
    }
}
