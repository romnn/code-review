//! The candidate blocks of a revision's moves: the runs of trimmed-equal lines between one
//! chunk's removed lines and another's added lines, and the blocks they make, alone or bridged
//! across short gaps.
//!
//! Runs are seeded only through witness lines, code whose trimmed text occurs once in the base
//! tree and once in the head tree (see the caller's evidence), one maximal run through each, and
//! then every run beside a run found, within [`MAX_GAP`] lines on both sides, whatever its lines
//! hold. So two runs of two lines around one inserted line make a block of four equal lines in
//! five, and finding the runs is linear in the witnesses.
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
//! keeps the chain that pairs the most lines of code for each run, entry trim, count of paired
//! lines (capped at what the density test needs), and whether it pairs a witness. A block is one
//! candidate for each pair of spans it competes for, its core, which the last bridge fixes.
//! Its representative is the qualifying chain that pairs a witness and the most code.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use super::{ChunkLines, MIN_LINES, MIN_TOKENS, Position};
use crate::analysis::Checkpoints;
use crate::text::{anchorable, generic_tokens};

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

/// A candidate block: a span of removed lines, a span of added lines, and the chain of runs
/// that pairs lines of the two, in order.
#[derive(Debug)]
pub(super) struct Block {
    pub source: Span,
    pub target: Span,
    /// The spans without the lines that are no code at their two ends, such as the brace or
    /// the blank line two blocks beside each other can both pair: the lines a block competes
    /// for.
    pub core: (Span, Span),
    /// How many runs the chain joins.
    pub runs: usize,
    /// How many pairs of lines of code the chain holds.
    pub substantive: usize,
    /// How many pairs of lines the chain holds.
    pub equal: usize,
}

/// Why the generation returned without a complete set of candidates.
#[derive(Debug)]
pub(super) enum Stopped {
    Budget,
    Cancelled,
}

/// What is left of the bounds on a revision's generation.
struct Budget<'a> {
    checkpoints: &'a Checkpoints<'a>,
    seeds: usize,
    steps: usize,
    expansion: usize,
    blocks: usize,
}

impl Budget<'_> {
    fn poll(&self) -> Result<(), Stopped> {
        poll(self.checkpoints)
    }

    /// Spends a step of finding or bridging runs.
    fn step(&mut self) -> Result<(), Stopped> {
        self.poll()?;
        self.steps = self.steps.checked_sub(1).ok_or(Stopped::Budget)?;
        Ok(())
    }

    /// Spends a step of searching beside a run for more.
    fn expand(&mut self) -> Result<(), Stopped> {
        self.poll()?;
        self.expansion = self.expansion.checked_sub(1).ok_or(Stopped::Budget)?;
        Ok(())
    }
}

fn poll(checkpoints: &Checkpoints<'_>) -> Result<(), Stopped> {
    checkpoints.step().map_err(|_| Stopped::Cancelled)
}

/// Finds every run through a witness and beside one, and every block of them, among the chunks'
/// lines that may move; `witness` says whether a trimmed line of code is a witness.
///
/// # Errors
///
/// Returns [`Stopped::Budget`] when the revision exceeds a bound and [`Stopped::Cancelled`]
/// when a newer capture supersedes this one.
pub(super) fn generate(
    chunks: &[ChunkLines<'_>],
    witness: impl Fn(&str) -> bool,
    checkpoints: &Checkpoints<'_>,
) -> Result<Vec<Block>, Stopped> {
    let mut budget = Budget {
        checkpoints,
        seeds: MAX_SEEDS,
        steps: MAX_STEPS,
        expansion: MAX_EXPANSION,
        blocks: MAX_BLOCKS,
    };
    let lines = Lines::of(chunks, witness, checkpoints)?;
    let seeds = seeds(&lines, &mut budget)?;
    let prefixes = Prefixes::of(chunks, &seeds, &lines, checkpoints)?;
    blocks(&seeds, &prefixes, &mut budget)
}

/// Each chunk's lines as the runs compare them: the trimmed text of each line interned, and
/// `None` for a line that may have stayed, which no run takes; and for each text, whether it is
/// a witness.
struct Lines {
    removed: Vec<Vec<Option<u32>>>,
    added: Vec<Vec<Option<u32>>>,
    /// Whether each removed line is code: a line with a letter or digit.
    code: Vec<Vec<bool>>,
    /// Whether each text is a witness.
    witnesses: Vec<bool>,
}

impl Lines {
    fn of<'a>(
        chunks: &[ChunkLines<'a>],
        witness: impl Fn(&str) -> bool,
        checkpoints: &Checkpoints<'_>,
    ) -> Result<Self, Stopped> {
        let mut interned: HashMap<&'a str, u32> = HashMap::new();
        let mut side = |lines: &[&'a str], stays: &[bool]| -> Result<Vec<Option<u32>>, Stopped> {
            lines
                .iter()
                .zip(stays)
                .map(|(line, &stays)| {
                    poll(checkpoints)?;
                    let next = u32::try_from(interned.len()).unwrap_or(u32::MAX);
                    let id = *interned.entry(line.trim()).or_insert(next);
                    Ok((!stays).then_some(id))
                })
                .collect()
        };
        let mut removed = Vec::with_capacity(chunks.len());
        let mut added = Vec::with_capacity(chunks.len());
        let mut code = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            removed.push(side(&chunk.removed, &chunk.removed_stays)?);
            added.push(side(&chunk.added, &chunk.added_stays)?);
            code.push(
                chunk
                    .removed
                    .iter()
                    .map(|line| {
                        poll(checkpoints)?;
                        Ok(anchorable(line))
                    })
                    .collect::<Result<_, Stopped>>()?,
            );
        }
        let mut witnesses = vec![false; interned.len()];
        for (text, id) in interned {
            poll(checkpoints)?;
            if let Some(slot) = usize::try_from(id)
                .ok()
                .and_then(|id| witnesses.get_mut(id))
            {
                *slot = anchorable(text) && witness(text);
            }
        }
        Ok(Self {
            removed,
            added,
            code,
            witnesses,
        })
    }

    /// Whether the text `id` is a witness.
    fn witness(&self, id: u32) -> bool {
        usize::try_from(id)
            .ok()
            .and_then(|id| self.witnesses.get(id))
            .copied()
            .unwrap_or(false)
    }

    /// Whether removed line `line` of chunk `chunk` is a witness that may move.
    fn removed_witness(&self, chunk: usize, line: usize) -> bool {
        self.removed(chunk, line).is_some_and(|id| self.witness(id))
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
        budget: &mut Budget<'_>,
    ) -> Result<(), Stopped> {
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
        budget.seeds = budget.seeds.checked_sub(1).ok_or(Stopped::Budget)?;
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
/// that may move: the maximal run through each witness, which is removed once and added once,
/// and every maximal run through a line of code within [`MAX_GAP`] lines of a run found, on both
/// sides, so a block bridges to the runs beside it however common their lines are.
fn seeds(lines: &Lines, budget: &mut Budget<'_>) -> Result<Vec<Seed>, Stopped> {
    // Where each witness is added, among the lines that may move.
    let mut index: HashMap<u32, Position> = HashMap::new();
    for (chunk, side) in lines.added.iter().enumerate() {
        for (line, &id) in side.iter().enumerate() {
            budget.poll()?;
            if let Some(id) = id.filter(|&id| lines.witness(id)) {
                index.insert(id, Position { chunk, line });
            }
        }
    }
    let mut found = Found::default();
    for (chunk, side) in lines.removed.iter().enumerate() {
        for (line, &id) in side.iter().enumerate() {
            budget.poll()?;
            let Some(&target) = id.and_then(|id| index.get(&id)) else {
                continue;
            };
            budget.step()?;
            found.run_through(lines, Position { chunk, line }, target, budget)?;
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
    removed_witnesses: Vec<Vec<usize>>,
}

impl Prefixes {
    /// The sums of the chunks that `seeds` take lines of, on the side they take them of, and
    /// none of the others, which no block reads.
    fn of(
        chunks: &[ChunkLines<'_>],
        seeds: &[Seed],
        lines: &Lines,
        checkpoints: &Checkpoints<'_>,
    ) -> Result<Self, Stopped> {
        fn sums(
            values: impl Iterator<Item = usize>,
            checkpoints: &Checkpoints<'_>,
        ) -> Result<Vec<usize>, Stopped> {
            let mut sums = vec![0];
            let mut total = 0;
            for value in values {
                poll(checkpoints)?;
                total += value;
                sums.push(total);
            }
            Ok(sums)
        }
        let (mut sources, mut targets) = (vec![false; chunks.len()], vec![false; chunks.len()]);
        for seed in seeds {
            poll(checkpoints)?;
            if let Some(source) = sources.get_mut(seed.source.chunk) {
                *source = true;
            }
            if let Some(target) = targets.get_mut(seed.target.chunk) {
                *target = true;
            }
        }
        let each =
            |wanted: &[bool], side: &dyn Fn(&ChunkLines<'_>) -> Result<Vec<usize>, Stopped>| {
                chunks
                    .iter()
                    .zip(wanted)
                    .map(|(lines, &wanted)| {
                        poll(checkpoints)?;
                        if wanted { side(lines) } else { Ok(Vec::new()) }
                    })
                    .collect::<Result<Vec<_>, _>>()
            };
        Ok(Self {
            removed_stays: each(&sources, &|lines| {
                sums(
                    lines.removed_stays.iter().map(|&stays| usize::from(stays)),
                    checkpoints,
                )
            })?,
            added_stays: each(&targets, &|lines| {
                sums(
                    lines.added_stays.iter().map(|&stays| usize::from(stays)),
                    checkpoints,
                )
            })?,
            removed_tokens: each(&sources, &|lines| {
                sums(
                    lines.removed.iter().map(|line| generic_tokens(line).len()),
                    checkpoints,
                )
            })?,
            removed_code: each(&sources, &|lines| {
                sums(
                    lines
                        .removed
                        .iter()
                        .map(|line| usize::from(anchorable(line))),
                    checkpoints,
                )
            })?,
            removed_witnesses: chunks
                .iter()
                .zip(&sources)
                .enumerate()
                .map(|(chunk, (side, &wanted))| {
                    poll(checkpoints)?;
                    if wanted {
                        sums(
                            (0..side.removed.len())
                                .map(|line| usize::from(lines.removed_witness(chunk, line))),
                            checkpoints,
                        )
                    } else {
                        Ok(Vec::new())
                    }
                })
                .collect::<Result<_, _>>()?,
        })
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

    /// Whether the pairs of `seed` from its line `from` on include a witness.
    fn witnessed(&self, seed: &Seed, from: usize) -> bool {
        let lines = seed.source.line + from..seed.source.line + seed.len;
        Self::sum(&self.removed_witnesses, seed.source.chunk, &lines).unwrap_or_default() > 0
    }

    /// The offsets of the first and the last line of code of `seed`, if it holds any.
    fn code_ends(&self, seed: &Seed) -> Option<(usize, usize)> {
        let sums = self.removed_code.get(seed.source.chunk)?;
        let (start, end) = (seed.source.line, seed.source.line + seed.len);
        let (before, through) = (*sums.get(start)?, *sums.get(end)?);
        if through == before {
            return None;
        }
        let lines = sums.get(start..=end)?;
        // The first line after which the count rises, and the last before it reaches its end.
        let first = lines.partition_point(|&sum| sum == before).checked_sub(1)?;
        let last = lines.partition_point(|&sum| sum < through).checked_sub(1)?;
        Some((first, last))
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
/// lines it gave up entering it, and how many lines it pairs, capped at what the density test of
/// any block from that start needs, and whether it pairs a witness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct State {
    run: usize,
    trim: usize,
    equal: usize,
    witnessed: bool,
}

/// The chain that pairs the most lines of code into a state, and the state before it.
#[derive(Debug, Clone, Copy)]
struct Best {
    substantive: usize,
    back: Option<State>,
}

/// The runs of one pair of chunks, with the bridges between them, from which blocks are made.
struct Group<'a, 'b> {
    runs: &'a [&'b Seed],
    /// The bridges into each run, by position in the group.
    into: Vec<Vec<Bridge>>,
    /// The offsets of the first and the last line of code of each run, if it holds any.
    code_ends: Vec<Option<(usize, usize)>>,
    prefixes: &'a Prefixes,
}

/// Bridges the runs of each pair of chunks into blocks: each run alone, and each chain of runs,
/// one after another on both sides, with at most [`MAX_GAP`] lines between two runs on either
/// side and no line that may have stayed in either span.
///
/// A block is one candidate for each pair of spans it competes for, its core: the chain that
/// pairs the most lines of code among those that meet the thresholds and pair a witness.
/// From each run, bridging follows only the bridges that reach on from it.
fn blocks(
    seeds: &[Seed],
    prefixes: &Prefixes,
    budget: &mut Budget<'_>,
) -> Result<Vec<Block>, Stopped> {
    let mut order: Vec<&Seed> = seeds.iter().collect();
    order.sort_by_key(|seed| {
        (
            seed.source.chunk,
            seed.target.chunk,
            seed.source.line,
            seed.target.line,
        )
    });
    let mut blocks = Vec::new();
    for runs in order.chunk_by(|left, right| {
        (left.source.chunk, left.target.chunk) == (right.source.chunk, right.target.chunk)
    }) {
        let group = Group {
            runs,
            into: bridges(runs, prefixes, budget)?,
            code_ends: runs.iter().map(|seed| prefixes.code_ends(seed)).collect(),
            prefixes,
        };
        let mut onward: Vec<Vec<usize>> = vec![Vec::new(); runs.len()];
        for (position, bridges) in group.into.iter().enumerate() {
            budget.poll()?;
            for bridge in bridges {
                budget.poll()?;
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
        self.runs.get(position).copied()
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
        // Four in five lines of the longer side, rounded up: the fewest `equal` with
        // `5 * equal >= 4 * span`, without a product that could overflow.
        enough.then_some(span - span / 5)
    }

    /// The core of the blocks from run `start` whose chain enters run `end` giving up `trim`
    /// lines: their spans without the lines that are no code at their two ends, such as the
    /// brace or the blank line two blocks beside each other can both pair.
    fn core(&self, start: usize, end: usize, trim: usize) -> Option<(Span, Span)> {
        let last = self.run(end)?;
        let (source, target) = self.spans(start, end)?;
        // The lines that are no code at each end of the first and the last run, unless that is
        // all the run holds.
        let lead = self
            .code_ends
            .get(start)?
            .map_or(0, |(first_code, _)| first_code);
        let trail = match *self.code_ends.get(end)? {
            Some((_, last_code)) if last_code >= trim => last.len - 1 - last_code,
            _ => 0,
        };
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
    /// with each chain's count of paired lines capped at `cap`.
    fn states(
        &self,
        start: usize,
        reached: &[usize],
        cap: usize,
        budget: &mut Budget<'_>,
    ) -> Result<BTreeMap<State, Best>, Stopped> {
        let mut states: BTreeMap<State, Best> = BTreeMap::new();
        let Some(first) = self.run(start) else {
            return Ok(states);
        };
        states.insert(
            State {
                run: start,
                trim: 0,
                equal: first.len.min(cap),
                witnessed: self.prefixes.witnessed(first, 0),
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
                budget.poll()?;
                if !in_reach.contains(&bridge.from) {
                    continue;
                }
                let from = State {
                    run: bridge.from,
                    trim: 0,
                    equal: 0,
                    witnessed: false,
                };
                let before: Vec<(State, Best)> = states
                    .range(from..)
                    .take_while(|(state, _)| state.run == bridge.from)
                    .map(|(&state, &best)| (state, best))
                    .collect();
                let witnessed = self.prefixes.witnessed(seed, bridge.trim);
                let code = self.prefixes.code(seed, bridge.trim);
                for (state, best) in before {
                    budget.step()?;
                    let next = State {
                        run: end,
                        trim: bridge.trim,
                        equal: (state.equal + seed.len - bridge.trim).min(cap),
                        witnessed: state.witnessed || witnessed,
                    };
                    let substantive = best.substantive + code;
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

    /// How many runs the chain into `state` joins, and how many lines it pairs.
    fn chain(
        &self,
        states: &BTreeMap<State, Best>,
        mut state: State,
        budget: &mut Budget<'_>,
    ) -> Result<(usize, usize), Stopped> {
        let (mut runs, mut equal) = (0, 0);
        loop {
            budget.step()?;
            let (Some(run), Some(best)) = (self.run(state.run), states.get(&state)) else {
                break;
            };
            runs += 1;
            equal += run.len - state.trim;
            match best.back {
                Some(back) => state = back,
                None => break,
            }
        }
        Ok((runs, equal))
    }

    /// Pushes onto `blocks` the blocks from run `start` to each of the runs `reached`.
    fn blocks_from(
        &self,
        start: usize,
        reached: &[usize],
        budget: &mut Budget<'_>,
        blocks: &mut Vec<Block>,
    ) -> Result<(), Stopped> {
        let mut needs: Vec<(usize, usize)> = Vec::new();
        for &end in reached {
            budget.step()?;
            if let Some(need) = self.needs(start, end) {
                needs.push((end, need));
            }
        }
        let Some(cap) = needs.iter().map(|&(_, need)| need).max() else {
            return Ok(());
        };
        let states = self.states(start, reached, cap, budget)?;
        for &(end, need) in &needs {
            // The representative of each core: the qualifying chain that pairs the most code.
            let mut cores: Vec<((Span, Span), State, usize)> = Vec::new();
            let first = State {
                run: end,
                trim: 0,
                equal: 0,
                witnessed: false,
            };
            for (&state, best) in states
                .range(first..)
                .take_while(|(state, _)| state.run == end)
            {
                budget.step()?;
                if state.equal < need || !state.witnessed {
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
                budget.blocks = budget.blocks.checked_sub(1).ok_or(Stopped::Budget)?;
                let (runs, equal) = self.chain(&states, state, budget)?;
                let Some((source, target)) = self.spans(start, end) else {
                    continue;
                };
                blocks.push(Block {
                    source,
                    target,
                    core,
                    runs,
                    substantive,
                    equal,
                });
            }
        }
        Ok(())
    }
}

/// For each run of a group, the bridges into it from the runs before it, by position in the
/// group.
///
/// An earlier run whose lines reach into the run's first lines, on either side, bridges to the
/// rest of it, which must keep a line.
fn bridges(
    group: &[&Seed],
    prefixes: &Prefixes,
    budget: &mut Budget<'_>,
) -> Result<Vec<Vec<Bridge>>, Stopped> {
    // The runs by where their removed lines end, so those within reach of a run are a range.
    let mut by_end: Vec<(usize, usize)> = group
        .iter()
        .enumerate()
        .map(|(position, seed)| (seed.source.line + seed.len, position))
        .collect();
    by_end.sort_unstable();
    let mut bridges = Vec::with_capacity(group.len());
    for (position, seed) in group.iter().enumerate() {
        budget.poll()?;
        let reach = seed.source.line.saturating_sub(MAX_GAP);
        let first = by_end.partition_point(|&(end, _)| end < reach);
        let mut into = Vec::new();
        for &(source_end, from) in by_end.get(first..).unwrap_or_default() {
            if source_end >= seed.source.line + seed.len {
                break;
            }
            budget.step()?;
            let Some(earlier) = group.get(from).filter(|_| from < position) else {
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
    use super::{Budget, Checkpoints, Lines, Prefixes, Seed, blocks, generate};
    use crate::analysis::moves::tests::{chunk, line};
    use crate::analysis::moves::{MoveKind, Position, Revision};

    #[test]
    fn a_tied_chain_keeps_the_witness() {
        let [p1, p2, x, witness, suffix] = [0, 1, 2, 3, 4].map(line);
        let added = [
            p1.clone(),
            p2.clone(),
            witness.clone(),
            x.clone(),
            suffix.clone(),
        ];
        let removed = [p1, p2, x, witness.clone(), suffix];
        let revision = Revision {
            chunks: vec![chunk(0, &removed, &[]), chunk(1, &[], &added)],
        };
        let found = revision
            .detect(|text| text == witness.trim(), &|| false)
            .unwrap();

        let [found] = found.as_slice() else {
            panic!("expected one full-span move: {found:?}");
        };
        assert_eq!(found.kind, MoveKind::MovedWithEdits);
        assert_eq!((found.source.offset, found.source.len), (0, 5));
        assert_eq!((found.target.offset, found.target.len), (0, 5));
    }

    #[test]
    fn a_seed_without_a_witness_generates_no_block() {
        let lines: Vec<String> = (0..5).map(line).collect();
        let chunks = [chunk(0, &lines, &[]), chunk(1, &[], &lines)];
        let seeds = [Seed {
            source: Position { chunk: 0, line: 0 },
            target: Position { chunk: 1, line: 0 },
            len: lines.len(),
        }];
        let checkpoints = Checkpoints::new(&|| false);
        let mut budget = Budget {
            checkpoints: &checkpoints,
            seeds: 1,
            steps: 100,
            expansion: 100,
            blocks: 1,
        };
        let lines = Lines::of(&chunks, |_| false, &checkpoints).unwrap();
        let prefixes = Prefixes::of(&chunks, &seeds, &lines, &checkpoints).unwrap();

        let found = blocks(&seeds, &prefixes, &mut budget).unwrap();

        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn cancellation_interrupts_a_maximal_move_run() {
        let text: Vec<String> = (0..4096).map(line).collect();
        let chunks = [chunk(0, &text, &[]), chunk(1, &[], &text)];
        let lines = Lines::of(&chunks, |_| true, &Checkpoints::new(&|| false)).unwrap();
        let checked = std::cell::Cell::new(0);
        let cancel = || {
            checked.set(checked.get() + 1);
            checked.get() == 2
        };
        let checkpoints = Checkpoints::new(&cancel);
        let mut budget = Budget {
            checkpoints: &checkpoints,
            seeds: 1,
            steps: 8192,
            expansion: 1,
            blocks: 1,
        };
        let result = super::Found::default().run_through(
            &lines,
            Position { chunk: 0, line: 0 },
            Position { chunk: 1, line: 0 },
            &mut budget,
        );
        assert!(matches!(result, Err(super::Stopped::Cancelled)));
        assert_eq!(8192 - budget.steps, Checkpoints::INTERVAL);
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
            let Ok(found) = generate(&chunks, |_| true, &Checkpoints::new(&|| false)) else {
                panic!("generation stays within its bounds");
            };
            let spans: Vec<_> = found
                .iter()
                .map(|block| (block.source.lines.clone(), block.target.lines.clone()))
                .collect();
            assert_eq!(spans, [(0..3, 0..3), (4..7, 4..7)], "removed: {removed}");
        }
    }
}
