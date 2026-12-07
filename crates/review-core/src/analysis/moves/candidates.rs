//! The candidate blocks of a revision's moves: the runs of trimmed-equal lines between one
//! chunk's removed lines and another's added lines, and the blocks they make, alone or bridged
//! across short gaps.
//!
//! Runs of every length seed blocks, so two runs of two lines around one inserted line make a
//! block of four equal lines in five.
//! Bridges follow every run within reach, whatever share of equal lines a block has on the way,
//! and only a finished block must meet the thresholds: three removed lines, twenty tokens and
//! four in five lines equal.
//! No bridge crosses a line that may have stayed, on either side.
//!
//! Two runs a bridge joins may overlap where the code between them repeats their edges, as an
//! entry inserted into a moved list repeats the brackets of the entries around it: the later
//! run then gives up its first lines, so the two pair each line once.
//!
//! Chains are never walked one by one. For each start, a dynamic program over the runs it reaches
//! keeps, for each run, the lines given up entering it and the count of paired lines, capped at
//! what the density test needs, the chain that pairs the most lines of code. A block is one
//! candidate for each pair of spans it competes for, its core, which the last bridge fixes: the
//! qualifying chain that pairs the most code stands for it, and the same program, with one bit
//! more, scores the best qualifying chain with that core that pairs a line of code the first
//! does not. That score is the block's [`Block::alternative`]: when the selection could swap it
//! in and stay within one pair of the best, which lines the block pairs is a guess.
//! A chain that pairs fewer lines of code than the representative and none it does not is a weaker
//! account of the same block, and one that differs only in which punctuation it pairs is no rival.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use super::{ChunkLines, MIN_LINES, MIN_TOKENS, Position, equal_enough};
use crate::text::{anchorable, generic_tokens};

/// Lines occurring more often than this among the removed or the added lines are no anchors for
/// runs: each pairing of such a line has many rivals, so it is no evidence of where code went,
/// and its runs would only bind blocks that cannot be told apart into one large conflict.
/// A run still extends through such lines, and the runs beside a run are found whatever they
/// hold.
const MAX_ANCHOR_OCCURRENCES: usize = 8;
/// The longest gap, in lines on either side, a block bridges between two runs: an entry
/// inserted into a moved list, such as a changelog entry of twelve lines, fits.
const MAX_GAP: usize = 16;
/// How many runs a revision's blocks may start from.
const MAX_SEEDS: usize = 100_000;
/// How many steps finding the runs and bridging them may take across a revision.
const MAX_STEPS: usize = 8_000_000;
/// How many pairs of lines beside the runs found the search for more runs may compare across a
/// revision.
const MAX_EXPANSION: usize = 16_000_000;
/// How many candidate blocks a revision may have.
const MAX_BLOCKS: usize = 100_000;

/// A maximal run of trimmed-equal lines, none of which may have stayed: a removed line and an
/// added line, and as many after them.
#[derive(Debug)]
pub(super) struct Seed {
    pub source: Position,
    pub target: Position,
    pub len: usize,
}

/// One side of a block: lines of one chunk's removed or added lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Span {
    pub chunk: usize,
    pub lines: Range<usize>,
}

impl Span {
    /// Whether the two spans share a line.
    pub(super) fn overlaps(&self, other: &Self) -> bool {
        self.chunk == other.chunk
            && self.lines.start < other.lines.end
            && other.lines.start < self.lines.end
    }
}

/// The part of a run a block pairs lines with: the run from one of its lines to its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Segment {
    /// The run, by index into [`Candidates::seeds`].
    pub seed: usize,
    /// The run's first line the block pairs.
    pub from: usize,
}

/// A candidate block: a span of removed lines, a span of added lines, and the parts of runs
/// that pair lines of the two, in order.
#[derive(Debug)]
pub(super) struct Block {
    pub source: Span,
    pub target: Span,
    /// The spans without the lines that are no code at their two ends, such as the brace or
    /// the blank line two blocks beside each other can both pair: the lines a block competes
    /// for.
    pub core: (Span, Span),
    pub segments: Vec<Segment>,
    /// How many pairs of lines of code the segments hold.
    pub substantive: usize,
    /// How many pairs of lines the segments hold.
    pub equal: usize,
    /// How many pairs of lines of code the best other chain with the same core holds that pairs
    /// a line of code this one does not, if any: a rival account of the same block.
    pub alternative: Option<usize>,
}

/// Every run and every candidate block of a revision.
#[derive(Debug, Default)]
pub(super) struct Candidates {
    pub seeds: Vec<Seed>,
    pub blocks: Vec<Block>,
    /// How many lines of code each chunk's removed lines hold before each line.
    code: Vec<Vec<usize>>,
}

impl Candidates {
    /// How many of the lines `offsets` of run `seed` are code, whose pairing counts.
    pub(super) fn code_lines(&self, seed: usize, offsets: Range<usize>) -> usize {
        let Some(seed) = self.seeds.get(seed) else {
            return 0;
        };
        let lines = seed.source.line + offsets.start..seed.source.line + offsets.end;
        Prefixes::sum(&self.code, seed.source.chunk, &lines).unwrap_or_default()
    }
}

/// Generation ran past one of its bounds, so the candidates are incomplete.
#[derive(Debug)]
pub(super) struct Overflow;

/// What is left of the bounds on a revision's generation.
struct Budget {
    seeds: usize,
    steps: usize,
    expansion: usize,
    blocks: usize,
}

impl Budget {
    /// Spends a step of finding or bridging runs.
    fn step(&mut self) -> Result<(), Overflow> {
        self.steps = self.steps.checked_sub(1).ok_or(Overflow)?;
        Ok(())
    }

    /// Spends a step of searching beside a run for more.
    fn expand(&mut self) -> Result<(), Overflow> {
        self.expansion = self.expansion.checked_sub(1).ok_or(Overflow)?;
        Ok(())
    }
}

/// Finds every run and every block of the chunks' lines that may move.
///
/// # Errors
///
/// Returns [`Overflow`] when the runs, the steps to find and bridge them, or the blocks exceed
/// the revision's bounds.
pub(super) fn generate(chunks: &[ChunkLines<'_>]) -> Result<Candidates, Overflow> {
    let mut budget = Budget {
        seeds: MAX_SEEDS,
        steps: MAX_STEPS,
        expansion: MAX_EXPANSION,
        blocks: MAX_BLOCKS,
    };
    let lines = Lines::of(chunks);
    let seeds = seeds(&lines, &mut budget)?;
    let prefixes = Prefixes::of(chunks, &seeds);
    let blocks = blocks(&seeds, &prefixes, &mut budget)?;
    Ok(Candidates {
        seeds,
        blocks,
        code: prefixes.removed_code,
    })
}

/// Each chunk's lines as the runs compare them: the trimmed text of each line interned, and
/// `None` for a line that may have stayed, which no run takes; and for each text, whether it is
/// code and how often it is removed and added.
struct Lines {
    removed: Vec<Vec<Option<u32>>>,
    added: Vec<Vec<Option<u32>>>,
    /// Whether each removed line is code: a line with a letter or digit.
    code: Vec<Vec<bool>>,
    /// Each text's occurrences among the removed and the added lines, whether they may move or
    /// not, counted for lines of code only.
    occurrences: Vec<(usize, usize)>,
}

impl Lines {
    fn of<'a>(chunks: &[ChunkLines<'a>]) -> Self {
        let mut interned: HashMap<&'a str, u32> = HashMap::new();
        let mut occurrences: Vec<(usize, usize)> = Vec::new();
        let mut side = |lines: &[&'a str], stays: &[bool], removed: bool| -> Vec<Option<u32>> {
            lines
                .iter()
                .zip(stays)
                .map(|(line, &stays)| {
                    let text = line.trim();
                    let next = u32::try_from(interned.len()).unwrap_or(u32::MAX);
                    let id = *interned.entry(text).or_insert_with(|| {
                        occurrences.push((0, 0));
                        next
                    });
                    if anchorable(text)
                        && let Some((removed_count, added_count)) = usize::try_from(id)
                            .ok()
                            .and_then(|id| occurrences.get_mut(id))
                    {
                        *if removed { removed_count } else { added_count } += 1;
                    }
                    (!stays).then_some(id)
                })
                .collect()
        };
        let mut removed = Vec::with_capacity(chunks.len());
        let mut added = Vec::with_capacity(chunks.len());
        let mut code = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            removed.push(side(&chunk.removed, &chunk.removed_stays, true));
            added.push(side(&chunk.added, &chunk.added_stays, false));
            code.push(chunk.removed.iter().map(|line| anchorable(line)).collect());
        }
        Self {
            removed,
            added,
            code,
            occurrences,
        }
    }

    /// Whether the text `id` anchors runs: a line of code occurring at most
    /// [`MAX_ANCHOR_OCCURRENCES`] times on each side.
    fn anchor(&self, id: u32) -> bool {
        usize::try_from(id)
            .ok()
            .and_then(|id| self.occurrences.get(id))
            .is_some_and(|&(removed, added)| {
                (1..=MAX_ANCHOR_OCCURRENCES).contains(&removed)
                    && (1..=MAX_ANCHOR_OCCURRENCES).contains(&added)
            })
    }

    /// Whether removed line `source` is code.
    fn code(&self, source: Position) -> bool {
        self.code
            .get(source.chunk)
            .and_then(|lines| lines.get(source.line))
            .copied()
            .unwrap_or(false)
    }

    /// The interned text of removed line `line` of chunk `chunk`, unless it may have stayed.
    fn removed(&self, chunk: usize, line: usize) -> Option<u32> {
        *self.removed.get(chunk)?.get(line)?
    }

    /// The interned text of added line `line` of chunk `chunk`, unless it may have stayed.
    fn added(&self, chunk: usize, line: usize) -> Option<u32> {
        *self.added.get(chunk)?.get(line)?
    }

    /// Whether removed line `source` and added line `target` may pair.
    fn pair(&self, source: Position, target: Position) -> bool {
        let removed = self.removed(source.chunk, source.line);
        removed.is_some() && removed == self.added(target.chunk, target.line)
    }
}

/// The runs found so far, each once, and those whose surroundings are still to search.
#[derive(Default)]
struct Found {
    seeds: Vec<Seed>,
    /// Every pair of lines of the runs found, so a run is walked once however many of its lines
    /// lead to it.
    paired: HashSet<(Position, Position)>,
    pending: Vec<usize>,
}

impl Found {
    /// Adds the maximal run through removed line `source` and added line `target`, which pair,
    /// unless it was found before.
    fn run_through(
        &mut self,
        lines: &Lines,
        mut source: Position,
        mut target: Position,
        budget: &mut Budget,
    ) -> Result<(), Overflow> {
        if self.paired.contains(&(source, target)) {
            return Ok(());
        }
        while source.line > 0 && target.line > 0 {
            let before = |at: Position| Position {
                line: at.line - 1,
                ..at
            };
            if !lines.pair(before(source), before(target)) {
                break;
            }
            budget.step()?;
            (source, target) = (before(source), before(target));
        }
        let mut len = 0;
        loop {
            let at = (
                Position {
                    line: source.line + len,
                    ..source
                },
                Position {
                    line: target.line + len,
                    ..target
                },
            );
            let (removed_at, added_at) = at;
            if !lines.pair(removed_at, added_at) {
                break;
            }
            budget.step()?;
            self.paired.insert(at);
            len += 1;
        }
        budget.seeds = budget.seeds.checked_sub(1).ok_or(Overflow)?;
        self.pending.push(self.seeds.len());
        self.seeds.push(Seed {
            source,
            target,
            len,
        });
        Ok(())
    }
}

/// Finds the runs of trimmed-equal lines between a removed and an added side, among the lines
/// that may move: every maximal run through an anchor, a line of code occurring at most
/// [`MAX_ANCHOR_OCCURRENCES`] times on each side, and every maximal run through a line of code
/// within [`MAX_GAP`] lines of a run found, on both sides, so a block bridges to the runs beside
/// it however common their lines are.
fn seeds(lines: &Lines, budget: &mut Budget) -> Result<Vec<Seed>, Overflow> {
    // Where each anchor is added, among the lines that may move.
    let mut index: HashMap<u32, Vec<Position>> = HashMap::new();
    for (chunk, side) in lines.added.iter().enumerate() {
        for (line, &id) in side.iter().enumerate() {
            if let Some(id) = id.filter(|&id| lines.anchor(id)) {
                index.entry(id).or_default().push(Position { chunk, line });
            }
        }
    }
    let mut found = Found::default();
    for (chunk, side) in lines.removed.iter().enumerate() {
        for (line, &id) in side.iter().enumerate() {
            let Some(targets) = id.and_then(|id| index.get(&id)) else {
                continue;
            };
            for &target in targets {
                budget.step()?;
                found.run_through(lines, Position { chunk, line }, target, budget)?;
            }
        }
    }
    // The runs beside each run found, before it and after it.
    while let Some(seed) = found.pending.pop() {
        let Some(seed) = found.seeds.get(seed) else {
            continue;
        };
        let (source, target, len) = (seed.source, seed.target, seed.len);
        let windows = [
            (
                source.line.saturating_sub(MAX_GAP)..source.line,
                target.line.saturating_sub(MAX_GAP)..target.line,
            ),
            (
                source.line + len..source.line + len + MAX_GAP + 1,
                target.line + len..target.line + len + MAX_GAP + 1,
            ),
        ];
        for (sources, targets) in windows {
            for source_line in sources {
                for target_line in targets.clone() {
                    budget.expand()?;
                    let (source, target) = (
                        Position {
                            line: source_line,
                            ..source
                        },
                        Position {
                            line: target_line,
                            ..target
                        },
                    );
                    if lines.pair(source, target) && lines.code(source) {
                        found.run_through(lines, source, target, budget)?;
                    }
                }
            }
        }
    }
    Ok(found.seeds)
}

/// Per chunk, how many of the lines before each line of one side count: lines that may have
/// stayed, on either side, and tokens and lines of code among the removed lines, so a span's are
/// a difference.
struct Prefixes {
    removed_stays: Vec<Vec<usize>>,
    added_stays: Vec<Vec<usize>>,
    removed_tokens: Vec<Vec<usize>>,
    removed_code: Vec<Vec<usize>>,
}

impl Prefixes {
    /// The sums of the chunks that `seeds` take lines of, on the side they take them of, and
    /// none of the others, which no block reads.
    fn of(chunks: &[ChunkLines<'_>], seeds: &[Seed]) -> Self {
        fn sums(values: impl Iterator<Item = usize>) -> Vec<usize> {
            let mut sums = vec![0];
            let mut total = 0;
            for value in values {
                total += value;
                sums.push(total);
            }
            sums
        }
        let (mut sources, mut targets) = (vec![false; chunks.len()], vec![false; chunks.len()]);
        for seed in seeds {
            if let Some(source) = sources.get_mut(seed.source.chunk) {
                *source = true;
            }
            if let Some(target) = targets.get_mut(seed.target.chunk) {
                *target = true;
            }
        }
        let each = |wanted: &[bool], side: &dyn Fn(&ChunkLines<'_>) -> Vec<usize>| {
            chunks
                .iter()
                .zip(wanted)
                .map(|(lines, &wanted)| if wanted { side(lines) } else { Vec::new() })
                .collect()
        };
        Self {
            removed_stays: each(&sources, &|lines| {
                sums(lines.removed_stays.iter().map(|&stays| usize::from(stays)))
            }),
            added_stays: each(&targets, &|lines| {
                sums(lines.added_stays.iter().map(|&stays| usize::from(stays)))
            }),
            removed_tokens: each(&sources, &|lines| {
                sums(lines.removed.iter().map(|line| generic_tokens(line).len()))
            }),
            removed_code: each(&sources, &|lines| {
                sums(
                    lines
                        .removed
                        .iter()
                        .map(|line| usize::from(anchorable(line))),
                )
            }),
        }
    }

    /// The sum over `lines` of one chunk's values whose prefix sums are `sums`.
    fn sum(sums: &[Vec<usize>], chunk: usize, lines: &Range<usize>) -> Option<usize> {
        let sums = sums.get(chunk)?;
        Some(sums.get(lines.end)? - sums.get(lines.start)?)
    }

    /// Whether no line of `span` may have stayed, on its removed side or its added side.
    fn free(&self, span: &Span, source: bool) -> bool {
        let sums = if source {
            &self.removed_stays
        } else {
            &self.added_stays
        };
        Self::sum(sums, span.chunk, &span.lines) == Some(0)
    }

    /// The tokens of the removed lines of `span`.
    fn tokens(&self, span: &Span) -> usize {
        Self::sum(&self.removed_tokens, span.chunk, &span.lines).unwrap_or_default()
    }

    /// How many lines of code the removed lines of `seed` from its line `from` on hold.
    fn code(&self, seed: &Seed, from: usize) -> usize {
        let lines = seed.source.line + from..seed.source.line + seed.len;
        Self::sum(&self.removed_code, seed.source.chunk, &lines).unwrap_or_default()
    }
}

/// A bridge to a run from one before it in its group.
#[derive(Debug, Clone, Copy)]
struct Bridge {
    /// The earlier run, by position in the group.
    from: usize,
    /// How many of its first lines the later run gives up, where the two overlap.
    trim: usize,
}

/// A state of the chains from one start: the run a chain ends at, how many of that run's first
/// lines it gave up entering it, how many lines it pairs, capped at what the density test of
/// any block from that start needs, and whether it pairs a line of code outside a given chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct State {
    run: usize,
    trim: usize,
    equal: usize,
    outside: bool,
}

/// The chain that pairs the most lines of code into a state, and the state before it.
#[derive(Debug, Clone, Copy)]
struct Best {
    substantive: usize,
    back: Option<State>,
}

/// The runs of one pair of chunks, with the bridges between them, from which blocks are made.
struct Group<'a, 'b> {
    runs: &'a [(usize, &'b Seed)],
    /// The bridges into each run, by position in the group.
    into: Vec<Vec<Bridge>>,
    prefixes: &'a Prefixes,
}

/// Bridges the runs of each pair of chunks into blocks: each run alone, and each chain of runs,
/// one after another on both sides, with at most [`MAX_GAP`] lines between two runs on either
/// side and no line that may have stayed in either span.
///
/// A block is one candidate for each pair of spans it competes for, its core: the chain that
/// pairs the most lines of code among those that meet the thresholds, with the score of the
/// best chain in the same core that pairs a line of code it does not, if any.
/// From each run, bridging follows only the bridges that reach on from it.
fn blocks(
    seeds: &[Seed],
    prefixes: &Prefixes,
    budget: &mut Budget,
) -> Result<Vec<Block>, Overflow> {
    let mut order: Vec<(usize, &Seed)> = seeds.iter().enumerate().collect();
    order.sort_by_key(|(_, seed)| {
        (
            seed.source.chunk,
            seed.target.chunk,
            seed.source.line,
            seed.target.line,
        )
    });
    let mut blocks = Vec::new();
    for runs in order.chunk_by(|(_, left), (_, right)| {
        (left.source.chunk, left.target.chunk) == (right.source.chunk, right.target.chunk)
    }) {
        let group = Group {
            runs,
            into: bridges(runs, prefixes, budget)?,
            prefixes,
        };
        let mut onward: Vec<Vec<usize>> = vec![Vec::new(); runs.len()];
        for (position, bridges) in group.into.iter().enumerate() {
            for bridge in bridges {
                if let Some(next) = onward.get_mut(bridge.from) {
                    next.push(position);
                }
            }
        }
        for start in 0..runs.len() {
            // The runs the start reaches, in group order, which bridges follow.
            let mut reached = vec![start];
            let mut stack = vec![start];
            let mut visited = HashSet::from([start]);
            while let Some(at) = stack.pop() {
                for &next in onward.get(at).map(Vec::as_slice).unwrap_or_default() {
                    budget.step()?;
                    if visited.insert(next) {
                        reached.push(next);
                        stack.push(next);
                    }
                }
            }
            reached.sort_unstable();
            group.blocks_from(start, &reached, budget, &mut blocks)?;
        }
    }
    Ok(blocks)
}

impl Group<'_, '_> {
    fn run(&self, position: usize) -> Option<&Seed> {
        self.runs.get(position).map(|&(_, seed)| seed)
    }

    /// The spans of the blocks from run `start` to run `end`.
    fn spans(&self, start: usize, end: usize) -> Option<(Span, Span)> {
        let (first, last) = (self.run(start)?, self.run(end)?);
        Some((
            Span {
                chunk: first.source.chunk,
                lines: first.source.line..last.source.line + last.len,
            },
            Span {
                chunk: first.target.chunk,
                lines: first.target.line..last.target.line + last.len,
            },
        ))
    }

    /// How many lines a block from `start` to `end` must pair to meet the thresholds, or `None`
    /// when no chain between them can.
    fn needs(&self, start: usize, end: usize) -> Option<usize> {
        let (source, target) = self.spans(start, end)?;
        let span = source.lines.len().max(target.lines.len());
        let enough = source.lines.len() >= MIN_LINES && self.prefixes.tokens(&source) >= MIN_TOKENS;
        enough.then(|| (0..=span).find(|&equal| equal_enough(equal, span)))?
    }

    /// The core of the blocks from run `start` whose chain enters run `end` giving up `trim`
    /// lines: their spans without the lines that are no code at their two ends, such as the
    /// brace or the blank line two blocks beside each other can both pair.
    fn core(&self, start: usize, end: usize, trim: usize) -> Option<(Span, Span)> {
        let (first, last) = (self.run(start)?, self.run(end)?);
        let (source, target) = self.spans(start, end)?;
        let is_code = |seed: &Seed, offset: usize| {
            self.prefixes.code(seed, offset) > self.prefixes.code(seed, offset + 1)
        };
        // The lines that are no code at each end of the first and the last run, unless that is
        // all the run holds.
        let lead = (0..first.len)
            .take_while(|&offset| !is_code(first, offset))
            .count();
        let lead = if lead == first.len { 0 } else { lead };
        let trail = (trim..last.len)
            .rev()
            .take_while(|&offset| !is_code(last, offset))
            .count();
        let trail = if trail == last.len - trim { 0 } else { trail };
        Some((
            Span {
                chunk: source.chunk,
                lines: source.lines.start + lead..source.lines.end - trail,
            },
            Span {
                chunk: target.chunk,
                lines: target.lines.start + lead..target.lines.end - trail,
            },
        ))
    }

    /// The best chain from `start` into every state over the runs `reached`, in group order,
    /// with each chain's count of paired lines capped at `cap`; `outside`, given a run and the
    /// first line of it a chain pairs, says whether that pairs a line of code outside a chain
    /// of interest.
    fn states(
        &self,
        start: usize,
        reached: &[usize],
        cap: usize,
        outside: &dyn Fn(usize, usize) -> bool,
        budget: &mut Budget,
    ) -> Result<BTreeMap<State, Best>, Overflow> {
        let mut states: BTreeMap<State, Best> = BTreeMap::new();
        let Some(first) = self.run(start) else {
            return Ok(states);
        };
        states.insert(
            State {
                run: start,
                trim: 0,
                equal: first.len.min(cap),
                outside: outside(start, 0),
            },
            Best {
                substantive: self.prefixes.code(first, 0),
                back: None,
            },
        );
        let in_reach: HashSet<usize> = reached.iter().copied().collect();
        for &end in reached.iter().skip(1) {
            let Some(seed) = self.run(end) else {
                continue;
            };
            for bridge in self.into.get(end).map(Vec::as_slice).unwrap_or_default() {
                if !in_reach.contains(&bridge.from) {
                    continue;
                }
                let from = State {
                    run: bridge.from,
                    trim: 0,
                    equal: 0,
                    outside: false,
                };
                let before: Vec<(State, Best)> = states
                    .range(from..)
                    .take_while(|(state, _)| state.run == bridge.from)
                    .map(|(&state, &best)| (state, best))
                    .collect();
                for (state, best) in before {
                    budget.step()?;
                    let next = State {
                        run: end,
                        trim: bridge.trim,
                        equal: (state.equal + seed.len - bridge.trim).min(cap),
                        outside: state.outside || outside(end, bridge.trim),
                    };
                    let substantive = best.substantive + self.prefixes.code(seed, bridge.trim);
                    let better = states
                        .get(&next)
                        .is_none_or(|known| substantive > known.substantive);
                    if better {
                        states.insert(
                            next,
                            Best {
                                substantive,
                                back: Some(state),
                            },
                        );
                    }
                }
            }
        }
        Ok(states)
    }

    /// The segments of the chain into `state`, from its start, and how many lines they pair.
    fn chain(
        &self,
        states: &BTreeMap<State, Best>,
        mut state: State,
        budget: &mut Budget,
    ) -> Result<(Vec<Segment>, usize), Overflow> {
        let (mut segments, mut equal) = (Vec::new(), 0);
        loop {
            budget.step()?;
            let Some((&(seed, run), best)) = self.runs.get(state.run).zip(states.get(&state))
            else {
                break;
            };
            segments.push(Segment {
                seed,
                from: state.trim,
            });
            equal += run.len - state.trim;
            match best.back {
                Some(back) => state = back,
                None => break,
            }
        }
        segments.reverse();
        Ok((segments, equal))
    }

    /// Pushes onto `blocks` the blocks from run `start` to each of the runs `reached`.
    fn blocks_from(
        &self,
        start: usize,
        reached: &[usize],
        budget: &mut Budget,
        blocks: &mut Vec<Block>,
    ) -> Result<(), Overflow> {
        let needs: Vec<(usize, usize)> = reached
            .iter()
            .filter_map(|&end| Some((end, self.needs(start, end)?)))
            .collect();
        let Some(cap) = needs.iter().map(|&(_, need)| need).max() else {
            return Ok(());
        };
        let states = self.states(start, reached, cap, &|_, _| false, budget)?;
        for &(end, need) in &needs {
            // The representative of each core: the qualifying chain that pairs the most code.
            let mut cores: Vec<((Span, Span), State, usize)> = Vec::new();
            for (&state, best) in states
                .range(
                    State {
                        run: end,
                        trim: 0,
                        equal: 0,
                        outside: false,
                    }..,
                )
                .take_while(|(state, _)| state.run == end)
            {
                budget.step()?;
                if state.equal < need || best.substantive == 0 {
                    continue;
                }
                let Some(core) = self.core(start, end, state.trim) else {
                    continue;
                };
                match cores.iter_mut().find(|(known, _, _)| *known == core) {
                    Some((_, chosen, substantive)) => {
                        if best.substantive > *substantive {
                            (*chosen, *substantive) = (state, best.substantive);
                        }
                    }
                    None => cores.push((core, state, best.substantive)),
                }
            }
            for (core, state, substantive) in cores {
                budget.blocks = budget.blocks.checked_sub(1).ok_or(Overflow)?;
                let (segments, equal) = self.chain(&states, state, budget)?;
                let alternative =
                    self.alternative(start, end, reached, need, &core, &segments, budget)?;
                let Some((source, target)) = self.spans(start, end) else {
                    continue;
                };
                blocks.push(Block {
                    source,
                    target,
                    core,
                    segments,
                    substantive,
                    equal,
                    alternative,
                });
            }
        }
        Ok(())
    }

    /// The most lines of code a qualifying chain from `start` to `end` with core `core` pairs
    /// while pairing a line of code the chain of `segments` does not, if any chain does.
    #[expect(
        clippy::too_many_arguments,
        reason = "the chain's endpoints, reach, need and core are one question"
    )]
    fn alternative(
        &self,
        start: usize,
        end: usize,
        reached: &[usize],
        need: usize,
        core: &(Span, Span),
        segments: &[Segment],
        budget: &mut Budget,
    ) -> Result<Option<usize>, Overflow> {
        let outside = |run: usize, from: usize| {
            let Some(&(seed, found)) = self.runs.get(run) else {
                return false;
            };
            let held = segments
                .iter()
                .find(|segment| segment.seed == seed)
                .map_or(found.len, |segment| segment.from);
            from < held && self.prefixes.code(found, from) > self.prefixes.code(found, held)
        };
        let before: Vec<usize> = reached
            .iter()
            .copied()
            .take_while(|&run| run <= end)
            .collect();
        let states = self.states(start, &before, need, &outside, budget)?;
        let mut alternative: Option<usize> = None;
        for (&state, best) in &states {
            budget.step()?;
            let fits = state.run == end
                && state.outside
                && state.equal >= need
                && self.core(start, end, state.trim).as_ref() == Some(core);
            if fits && alternative.is_none_or(|known| best.substantive > known) {
                alternative = Some(best.substantive);
            }
        }
        Ok(alternative)
    }
}

/// For each run of a group, the bridges into it from the runs before it, by position in the
/// group.
///
/// An earlier run whose lines reach into the run's first lines, on either side, bridges to the
/// rest of it, which must keep a line.
fn bridges(
    group: &[(usize, &Seed)],
    prefixes: &Prefixes,
    budget: &mut Budget,
) -> Result<Vec<Vec<Bridge>>, Overflow> {
    // The runs by where their removed lines end, so those within reach of a run are a range.
    let mut by_end: Vec<(usize, usize)> = group
        .iter()
        .enumerate()
        .map(|(position, (_, seed))| (seed.source.line + seed.len, position))
        .collect();
    by_end.sort_unstable();
    let mut bridges = Vec::with_capacity(group.len());
    for (position, (_, seed)) in group.iter().enumerate() {
        let reach = seed.source.line.saturating_sub(MAX_GAP);
        let first = by_end.partition_point(|&(end, _)| end < reach);
        let mut into = Vec::new();
        for &(source_end, from) in by_end.get(first..).unwrap_or_default() {
            if source_end >= seed.source.line + seed.len {
                break;
            }
            budget.step()?;
            let Some((_, earlier)) = group.get(from).filter(|_| from < position) else {
                continue;
            };
            let target_end = earlier.target.line + earlier.len;
            let trim = source_end
                .saturating_sub(seed.source.line)
                .max(target_end.saturating_sub(seed.target.line));
            if trim >= seed.len {
                continue;
            }
            let (source_start, target_start) = (seed.source.line + trim, seed.target.line + trim);
            if source_start - source_end > MAX_GAP || target_start - target_end > MAX_GAP {
                continue;
            }
            let source_gap = Span {
                chunk: seed.source.chunk,
                lines: source_end..source_start,
            };
            let target_gap = Span {
                chunk: seed.target.chunk,
                lines: target_end..target_start,
            };
            if prefixes.free(&source_gap, true) && prefixes.free(&target_gap, false) {
                into.push(Bridge { from, trim });
            }
        }
        bridges.push(into);
    }
    Ok(bridges)
}

#[cfg(test)]
mod tests {
    use super::generate;
    use crate::analysis::moves::tests::{chunk, line};

    /// Two chains that pair as many lines through different runs make one candidate, which
    /// carries the rival's score: whether the entry `X` that left survived as the first or the
    /// second of its two copies is a question the selection must see, not one generation
    /// settles.
    #[test]
    fn a_rival_chain_through_other_runs_is_the_candidates_alternative() {
        let block =
            |indices: &[usize]| -> Vec<String> { indices.iter().map(|&i| line(i)).collect() };
        let (a, x, z) = (
            block(&[0, 1]),
            block(&[50, 51]),
            block(&(2..14).collect::<Vec<_>>()),
        );
        let removed = [a.clone(), block(&[100, 101]), x.clone(), z.clone()].concat();
        let added = [a, x.clone(), block(&[200]), x, block(&[201]), z].concat();
        let chunks = vec![chunk(0, &removed, &[]), chunk(1, &[], &added)];
        let Ok(found) = generate(&chunks) else {
            panic!("generation stays within its bounds");
        };
        let whole: Vec<(usize, Option<usize>)> = found
            .blocks
            .iter()
            .filter(|block| block.source.lines == (0..18) && block.target.lines == (0..20))
            .map(|block| (block.substantive, block.alternative))
            .collect();
        assert_eq!(whole, [(16, Some(16))]);
    }

    /// A line that may have stayed, among the removed lines or among the added ones, splits the
    /// block around it in two: no bridge crosses it, though the block across it would have six
    /// equal lines in seven.
    #[test]
    fn no_bridge_crosses_a_line_that_may_have_stayed() {
        let lines: Vec<String> = (0..7).map(line).collect();
        for removed in [true, false] {
            let mut chunks = vec![chunk(0, &lines, &[]), chunk(1, &[], &lines)];
            let stays = if removed {
                &mut chunks[0].removed_stays
            } else {
                &mut chunks[1].added_stays
            };
            stays[3] = true;
            let Ok(found) = generate(&chunks) else {
                panic!("generation stays within its bounds");
            };
            let spans: Vec<_> = found
                .blocks
                .iter()
                .map(|block| (block.source.lines.clone(), block.target.lines.clone()))
                .collect();
            assert_eq!(spans, [(0..3, 0..3), (4..7, 4..7)], "removed: {removed}");
        }
    }
}
