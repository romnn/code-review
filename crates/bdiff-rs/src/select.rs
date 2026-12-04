//! Choosing the candidates that explain the change best together, in rounds of an assignment
//! (the paper's Algorithm 2).
//!
//! Each round builds the paper's bipartite graph: candidates whose left sides share a line are
//! one left vertex, except a copy's, which takes nothing from the old version and is a vertex of
//! its own, and candidates whose right sides share a line are one right vertex.
//! A round chooses at most one candidate per vertex, the set that saves the most edit actions
//! per line it explains, by a minimum-cost assignment within each group of competing
//! candidates.
//! The lines a round takes go out of the other candidates, and what is left of them competes in
//! the next round, until a round takes nothing.
//! Copies compete only once the updates and moves are chosen, for the added lines those leave.

use std::collections::{BTreeMap, HashMap};

use crate::assignment;
use crate::block::Run;
use crate::lines::{Line, Texts, float, fraction};
use crate::similarity::ratio;
use crate::update::Update;

/// The most vertices on one side of a group of competing candidates that the assignment takes;
/// a larger group is chosen greedily, cheapest first.
const MAX_ASSIGNMENT: usize = 256;

/// The steps a candidate's savings per added line are counted in: candidates whose savings per
/// line differ by less than a step save as much.
const SAVING_STEPS: f64 = 65_536.0;

/// The steps the paper's weight, up to [`MAX_WEIGHT`], is counted in.
const WEIGHT_STEPS: f64 = 4_096.0;

/// What a step of savings costs: more than the weights of the most candidates one assignment
/// takes, [`MAX_ASSIGNMENT`] times [`WEIGHT_STEPS`], so the weights decide only between choices
/// that save as much.
/// Every cost is a whole number far below 2^53, so costs add up exactly.
const SAVING_STEP: f64 = 2_097_152.0;

/// The highest weight counted; any higher one counts as it.
const MAX_WEIGHT: f64 = 100.0;

/// A candidate mapping from lines of the old version to added lines of the new one.
#[derive(Debug, Clone)]
pub(crate) enum Candidate {
    Update(Update),
    Move(Run),
    Copy(Run),
}

impl Candidate {
    /// The lines it maps, line for line: one for an update.
    pub(crate) fn span(&self) -> Run {
        match self {
            Self::Update(update) => Run {
                left: update.left,
                right: update.right,
                len: 1,
            },
            Self::Move(run) | Self::Copy(run) => *run,
        }
    }

    /// Whether choosing it takes its left lines; a copy leaves them to be explained otherwise.
    pub(crate) fn takes_left(&self) -> bool {
        !matches!(self, Self::Copy(_))
    }

    /// What choosing it costs, if it is worth taking: its edit actions less the deletions and
    /// insertions they replace, per added line it explains, which a candidate worth taking makes
    /// negative, then the paper's weight to break ties.
    ///
    /// Per line, so that a long block goes before a short one and an update before a block
    /// that is mostly updates, as the paper's edits per line rank them: one round takes at most
    /// one candidate of lines that overlap, and the lines it leaves compete in the next.
    fn cost(&self, texts: &Texts<'_>) -> Option<f64> {
        let (saving, lines, weight) = match self {
            Self::Update(update) => (-1.0, 1, 1.0 + (1.0 - update.score) / 10.0),
            Self::Move(run) | Self::Copy(run) => {
                let copy = !self.takes_left();
                let updates = run.updates(texts).count();
                let replaced = if copy { run.len } else { 2 * run.len };
                // The paper's Equation 2: edits per line, then context, then distance.
                let edits = if copy { 3 } else { 2 }
                    + usize::from(run.shift(texts) != 0)
                    + usize::from(updates > 0);
                let weight = fraction(edits, run.len)
                    + (1.0 - context(texts, *run)) / 10.0
                    + float(texts.distance(run.left, run.right)) / 100.0;
                (float(1 + updates) - float(replaced), run.len, weight)
            }
        };
        let steps = (saving / float(lines) * SAVING_STEPS).trunc();
        let weight = (weight.min(MAX_WEIGHT) / MAX_WEIGHT * WEIGHT_STEPS).round();
        (steps < 0.0).then_some(steps * SAVING_STEP + weight)
    }

    /// What is left of it once the lines `used` holds are taken: an update whose lines are
    /// free, or the stretches of a block whose lines are free that still hold enough code.
    fn pieces(self, texts: &Texts<'_>, used: &Used) -> Vec<Self> {
        let takes_left = self.takes_left();
        let free =
            |left: usize, right: usize| !used.right(right) && (!takes_left || !used.left(left));
        let (run, rebuild, min): (Run, fn(Run) -> Self, usize) = match self {
            Self::Update(ref update) => {
                return if free(update.left, update.right) {
                    vec![self]
                } else {
                    Vec::new()
                };
            }
            Self::Move(run) => (run, Self::Move, texts.config.min_move_lines),
            Self::Copy(run) => (run, Self::Copy, texts.config.min_copy_lines),
        };
        let mut stretches: Vec<Run> = Vec::new();
        for pair in run.pairs().filter(|pair| free(pair.left, pair.right)) {
            match stretches.last_mut() {
                Some(stretch) if stretch.right + stretch.len == pair.right => stretch.len += 1,
                _ => stretches.push(Run {
                    left: pair.left,
                    right: pair.right,
                    len: 1,
                }),
            }
        }
        stretches
            .into_iter()
            .filter(|stretch| stretch.size(texts) >= min)
            .map(rebuild)
            .collect()
    }
}

/// The lines the chosen candidates took: the left lines of updates and moves, and the right
/// lines of all.
pub(crate) struct Used {
    left: Vec<bool>,
    right: Vec<bool>,
}

impl Used {
    pub(crate) fn left(&self, line: usize) -> bool {
        self.left.get(line).copied().unwrap_or(true)
    }

    pub(crate) fn right(&self, line: usize) -> bool {
        self.right.get(line).copied().unwrap_or(true)
    }

    fn take(&mut self, candidate: &Candidate) {
        for pair in candidate.span().pairs() {
            if candidate.takes_left()
                && let Some(slot) = self.left.get_mut(pair.left)
            {
                *slot = true;
            }
            if let Some(slot) = self.right.get_mut(pair.right) {
                *slot = true;
            }
        }
    }
}

/// The candidates chosen, and the lines they took.
pub(crate) struct Chosen {
    pub candidates: Vec<Candidate>,
    pub used: Used,
}

/// Chooses among `candidates`: the updates and moves in rounds until a round takes nothing, then
/// the copies among the lines they leave.
///
/// A copy explains only its added lines and a move both sides, so a copy never takes added
/// lines a move explains; it may still copy a block whose source moved.
pub(crate) fn choose(texts: &Texts<'_>, candidates: Vec<Candidate>) -> Chosen {
    let mut chosen = Chosen {
        candidates: Vec::new(),
        used: Used {
            left: vec![false; texts.left.len()],
            right: vec![false; texts.right.len()],
        },
    };
    let (copies, others): (Vec<Candidate>, Vec<Candidate>) = candidates
        .into_iter()
        .partition(|candidate| !candidate.takes_left());
    rounds(texts, others, &mut chosen);
    let copies = copies
        .into_iter()
        .flat_map(|candidate| candidate.pieces(texts, &chosen.used))
        .collect();
    rounds(texts, copies, &mut chosen);
    chosen
}

/// Chooses among `candidates` in rounds until a round takes nothing, adding what each takes to
/// `chosen`.
fn rounds(texts: &Texts<'_>, mut candidates: Vec<Candidate>, chosen: &mut Chosen) {
    loop {
        let picked = round(texts, &candidates);
        if !picked.contains(&true) {
            break;
        }
        let mut rest = Vec::new();
        for (candidate, pick) in candidates.into_iter().zip(picked) {
            if pick {
                chosen.used.take(&candidate);
                chosen.candidates.push(candidate);
            } else {
                rest.push(candidate);
            }
        }
        candidates = rest
            .into_iter()
            .flat_map(|candidate| candidate.pieces(texts, &chosen.used))
            .collect();
    }
}

/// One round: for each candidate, whether the round takes it.
fn round(texts: &Texts<'_>, candidates: &[Candidate]) -> Vec<bool> {
    let mut picked = vec![false; candidates.len()];
    // The candidates worth taking, by the same rule for the assignment and the greedy choice.
    let worth: Vec<Worth> = candidates
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            Some(Worth {
                candidate: index,
                span: candidate.span(),
                takes_left: candidate.takes_left(),
                cost: candidate.cost(texts)?,
            })
        })
        .collect();
    // Sides that share a line are one vertex.
    let mut left_sets = Sets::new(texts.left.len());
    let mut right_sets = Sets::new(texts.right.len());
    for worth in &worth {
        let span = worth.span;
        for (first, second) in span.pairs().zip(span.pairs().skip(1)) {
            if worth.takes_left {
                left_sets.union(first.left, second.left);
            }
            right_sets.union(first.right, second.right);
        }
    }
    let mut left_ids: HashMap<usize, usize> = HashMap::new();
    let mut right_ids: HashMap<usize, usize> = HashMap::new();
    let mut edges: Vec<Edge> = Vec::new();
    for Worth {
        candidate,
        span,
        takes_left,
        cost,
    } in worth
    {
        // A copy's left side is its own vertex, past every line of the old version.
        let left_key = if takes_left {
            left_sets.find(span.left)
        } else {
            texts.left.len() + candidate
        };
        let next = left_ids.len();
        let left = *left_ids.entry(left_key).or_insert(next);
        let next = right_ids.len();
        let right = *right_ids.entry(right_sets.find(span.right)).or_insert(next);
        edges.push(Edge {
            candidate,
            left,
            right,
            cost,
        });
    }
    // Candidates compete only through shared vertices, so each connected group is solved alone.
    let mut groups = Sets::new(left_ids.len() + right_ids.len());
    for edge in &edges {
        groups.union(edge.left, left_ids.len() + edge.right);
    }
    let mut by_group: BTreeMap<usize, Vec<&Edge>> = BTreeMap::new();
    for edge in &edges {
        by_group
            .entry(groups.find(edge.left))
            .or_default()
            .push(edge);
    }
    for group in by_group.values() {
        for candidate in solve(group) {
            if let Some(slot) = picked.get_mut(candidate) {
                *slot = true;
            }
        }
    }
    picked
}

/// A candidate worth taking, by its index, with what it maps and costs.
struct Worth {
    candidate: usize,
    span: Run,
    takes_left: bool,
    cost: f64,
}

/// A candidate worth taking between its two vertices.
struct Edge {
    candidate: usize,
    left: usize,
    right: usize,
    cost: f64,
}

/// The candidates of one group the round takes: at most one per vertex, of the least total cost.
fn solve(group: &[&Edge]) -> Vec<usize> {
    let mut rows: HashMap<usize, usize> = HashMap::new();
    let mut columns: HashMap<usize, usize> = HashMap::new();
    for edge in group {
        let next = rows.len();
        rows.entry(edge.left).or_insert(next);
        let next = columns.len();
        columns.entry(edge.right).or_insert(next);
    }
    let size = rows.len().max(columns.len());
    if size > MAX_ASSIGNMENT {
        return greedy(group);
    }
    // Each cell holds the cheapest candidate between its vertices; an empty cell costs nothing,
    // as leaving both vertices unexplained does.
    let mut matrix = vec![0.0; size * size];
    let mut best: Vec<Option<usize>> = vec![None; size * size];
    for edge in group {
        let (Some(&row), Some(&column)) = (rows.get(&edge.left), columns.get(&edge.right)) else {
            continue;
        };
        let cell = row * size + column;
        if let (Some(cost), Some(slot)) = (matrix.get_mut(cell), best.get_mut(cell))
            && edge.cost < *cost
        {
            *cost = edge.cost;
            *slot = Some(edge.candidate);
        }
    }
    assignment::solve(&matrix, size)
        .into_iter()
        .enumerate()
        .filter_map(|(row, column)| best.get(row * size + column).copied().flatten())
        .collect()
}

/// The candidates of a group too large to assign, the cheapest first while their vertices are
/// free.
fn greedy(group: &[&Edge]) -> Vec<usize> {
    let mut order: Vec<&&Edge> = group.iter().collect();
    order.sort_by(|left, right| {
        left.cost
            .total_cmp(&right.cost)
            .then(left.candidate.cmp(&right.candidate))
    });
    let mut rows = std::collections::HashSet::new();
    let mut columns = std::collections::HashSet::new();
    let mut taken = Vec::new();
    for edge in order {
        if !rows.contains(&edge.left) && !columns.contains(&edge.right) {
            rows.insert(edge.left);
            columns.insert(edge.right);
            taken.push(edge.candidate);
        }
    }
    taken
}

/// How alike the lines around a block are on its two sides: the ratio of the lines above and
/// below it, up to the context's size, joined.
fn context(texts: &Texts<'_>, run: Run) -> f64 {
    let size = texts.config.context_lines;
    let around = |lines: &[Line<'_>], start: usize| -> Vec<char> {
        let end = start + run.len;
        let above = start.saturating_sub(size)..start;
        let below = end..end.saturating_add(size).min(lines.len());
        let codes: Vec<&str> = above
            .chain(below)
            .filter_map(|line| lines.get(line))
            .filter(|line| line.comparable())
            .map(|line| line.code)
            .collect();
        codes.join("\n").chars().collect()
    };
    ratio(
        &around(&texts.left, run.left),
        &around(&texts.right, run.right),
    )
}

/// Disjoint sets of indices.
struct Sets {
    parent: Vec<usize>,
}

impl Sets {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
        }
    }

    fn find(&mut self, mut index: usize) -> usize {
        while let Some(&parent) = self.parent.get(index)
            && parent != index
        {
            let grandparent = self.parent.get(parent).copied().unwrap_or(parent);
            if let Some(slot) = self.parent.get_mut(index) {
                *slot = grandparent;
            }
            index = grandparent;
        }
        index
    }

    fn union(&mut self, first: usize, second: usize) {
        let (first, second) = (self.find(first), self.find(second));
        if let Some(slot) = self.parent.get_mut(first.max(second)) {
            *slot = first.min(second);
        }
    }
}
