//! Line and token diffs over text, and line maps between two versions of a file.

use std::collections::HashSet;
use std::hash::Hash;
use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput, Token, TokenSource};

/// Splits `text` into lines, each keeping its terminator, so that a missing final newline is a
/// visible difference.
pub(crate) fn split_lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

/// The number of line breaks in `text` before byte `byte`, all of them past its end.
pub(crate) fn line_breaks_before(text: &str, byte: usize) -> usize {
    let before = text.as_bytes().get(..byte).unwrap_or(text.as_bytes());
    before
        .split(|&letter| letter == b'\n')
        .count()
        .saturating_sub(1)
}

/// A changed region between two sequences, as half-open index ranges into each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hunk {
    pub before: Range<usize>,
    pub after: Range<usize>,
}

/// A borrowed token sequence that imara-diff can intern.
struct Tokens<'a, T>(&'a [T]);

impl<'a, T: Copy + Hash + Eq> TokenSource for Tokens<'a, T> {
    type Token = T;
    type Tokenizer = std::iter::Copied<std::slice::Iter<'a, T>>;

    fn tokenize(&self) -> Self::Tokenizer {
        self.0.iter().copied()
    }

    fn estimate_tokens(&self) -> u32 {
        u32::try_from(self.0.len()).unwrap_or(u32::MAX)
    }
}

impl Hunk {
    /// The hunk where the sequences it was found in start at these indices.
    fn at(self, before: usize, after: usize) -> Self {
        Self {
            before: before + self.before.start..before + self.before.end,
            after: after + self.after.start..after + self.after.end,
        }
    }
}

/// How a line diff finds what two versions share.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Matching {
    /// The histogram algorithm over the whole files, which takes a pass over what is left of
    /// them for every edit.
    /// Only for reviews whose stored marks name the hunks it cuts.
    Histogram,
    /// The same algorithm between the lines both versions have once ([`split_at_unique`]).
    Patience,
}

/// Diffs two line sequences byte for byte with git's indentation heuristic.
pub(crate) fn diff_lines(before: &[&str], after: &[&str], matching: Matching) -> Vec<Hunk> {
    line_hunks(before, after, before, after, matching)
}

/// Diffs the lines `before` and `after`, matching them by their keys.
///
/// Hunks slide only across lines equal byte for byte, to where git's indentation heuristic
/// places them.
fn line_hunks<K: Copy + Hash + Eq>(
    before: &[&str],
    after: &[&str],
    before_keys: &[K],
    after_keys: &[K],
    matching: Matching,
) -> Vec<Hunk> {
    if before.is_empty() && after.is_empty() {
        return Vec::new();
    }
    if before.is_empty() || after.is_empty() {
        return vec![Hunk {
            before: 0..before.len(),
            after: 0..after.len(),
        }];
    }
    let mut diff = match matching {
        Matching::Histogram => {
            let keyed = InternedInput::new(Tokens(before_keys), Tokens(after_keys));
            Diff::compute(Algorithm::Histogram, &keyed)
        }
        Matching::Patience => {
            let equal = |old, new| before.get(old) == after.get(new);
            split_at_unique(before_keys, after_keys, equal)
        }
    };
    // The lines themselves decide what may slide, and their indentation where to.
    diff.postprocess_lines(&InternedInput::new(Tokens(before), Tokens(after)));
    collect_hunks(&diff)
}

/// Diffs two sequences in time that grows with their size, however many edits there are.
///
/// The histogram algorithm counts everything left on both sides anew for every stretch it
/// matches.
/// So the sequences are first split at the tokens each has once, as patience diff does, and each
/// gap between those again, in which more tokens are the only ones of their kind.
/// The histogram algorithm diffs a gap with none, but for long stretches of the same repeated
/// tokens at its ends, as in data whose unchanged lines all repeat.
///
/// `equal` says whether the tokens at two indices stand for the same text, where tokens that
/// match may not.
fn split_at_unique<T: Copy + Hash + Eq>(
    before: &[T],
    after: &[T],
    equal: impl Fn(usize, usize) -> bool,
) -> Diff {
    let mut hunks = Vec::new();
    let mut gaps = vec![Hunk {
        before: 0..before.len(),
        after: 0..after.len(),
    }];
    while let Some(mut gap) = gaps.pop() {
        // Equal lines at the end pair with each other, though one before them may match too, as
        // a closing brace indented deeper does.
        while !gap.before.is_empty()
            && !gap.after.is_empty()
            && equal(gap.before.end - 1, gap.after.end - 1)
        {
            gap.before.end -= 1;
            gap.after.end -= 1;
        }
        let old = before.get(gap.before.clone()).unwrap_or_default();
        let new = after.get(gap.after.clone()).unwrap_or_default();
        if old == new {
            continue;
        }
        if old.is_empty() || new.is_empty() {
            hunks.push(gap);
            continue;
        }
        let mut shared = unique_in_both(old, new);
        if shared.is_empty() {
            shared = shared_ends(old, new);
        }
        if shared.is_empty() {
            let input = InternedInput::new(Tokens(old), Tokens(new));
            let diff = Diff::compute(Algorithm::Histogram, &input);
            let found = collect_hunks(&diff).into_iter();
            hunks.extend(found.map(|hunk| hunk.at(gap.before.start, gap.after.start)));
            continue;
        }
        // The last gap goes on the stack first, so the hunks come in order.
        let mut end = (gap.before.end, gap.after.end);
        for (old, new) in shared.into_iter().rev() {
            let (old, new) = (gap.before.start + old, gap.after.start + new);
            gaps.push(Hunk {
                before: old + 1..end.0,
                after: new + 1..end.1,
            });
            end = (old, new);
        }
        gaps.push(Hunk {
            before: gap.before.start..end.0,
            after: gap.after.start..end.1,
        });
    }
    as_diff(before.len(), &hunks)
}

/// The library's diff of sequences, the first `before` long, that differ in `hunks`, for it to
/// place them where they read best.
fn as_diff(before: usize, hunks: &[Hunk]) -> Diff {
    // It takes a diff only from tokens: every pair here has one that nothing else has.
    let (mut old, mut new) = (Vec::with_capacity(before), Vec::new());
    let mut tokens = (0..).map(Token);
    let mut paired = 0;
    for hunk in hunks {
        let pairs: Vec<Token> = tokens.by_ref().take(hunk.before.start - paired).collect();
        old.extend(&pairs);
        new.extend(&pairs);
        old.extend(tokens.by_ref().take(hunk.before.len()));
        new.extend(tokens.by_ref().take(hunk.after.len()));
        paired = hunk.before.end;
    }
    let pairs: Vec<Token> = tokens.by_ref().take(before - paired).collect();
    old.extend(&pairs);
    new.extend(&pairs);
    let mut diff = Diff::default();
    let count = tokens.next().map_or(u32::MAX, |Token(next)| next);
    diff.compute_with(Algorithm::Myers, &old, &new, count);
    diff
}

/// The indices of the tokens that occur once in `before` and once in `after`, as many of them as
/// are in the same order in both.
fn unique_in_both<T: Copy + Hash + Eq>(before: &[T], after: &[T]) -> Vec<(usize, usize)> {
    let input = InternedInput::new(Tokens(before), Tokens(after));
    // How often each token occurs, and where it last does.
    let occurrences = |tokens: &[Token]| {
        let mut occurrences = vec![(0_usize, 0_usize); input.interner.num_tokens() as usize];
        for (index, &Token(token)) in tokens.iter().enumerate() {
            if let Some((count, last)) = occurrences.get_mut(token as usize) {
                *count += 1;
                *last = index;
            }
        }
        occurrences
    };
    // Tokens are numbered as they first occur, so the pairs are in the order of `before`.
    let pairs: Vec<(usize, usize)> = occurrences(&input.before)
        .into_iter()
        .zip(occurrences(&input.after))
        .filter(|&((old_count, _), (new_count, _))| old_count == 1 && new_count == 1)
        .map(|((_, old), (_, new))| (old, new))
        .collect();

    // The longest increasing sequence of the indices in `after`: for each length, the pair that
    // ends a sequence of it earliest, and for each pair, the one before it in its sequence.
    let mut ends: Vec<usize> = Vec::new();
    let mut previous: Vec<Option<usize>> = Vec::with_capacity(pairs.len());
    let new_of = |pair: usize| pairs.get(pair).map(|&(_, new)| new);
    for pair in 0..pairs.len() {
        let length = ends.partition_point(|&end| new_of(end) < new_of(pair));
        let before = length.checked_sub(1).and_then(|shorter| ends.get(shorter));
        previous.push(before.copied());
        match ends.get_mut(length) {
            Some(end) => *end = pair,
            None => ends.push(pair),
        }
    }
    let mut longest: Vec<(usize, usize)> = std::iter::successors(ends.last().copied(), |&pair| {
        previous.get(pair).copied().flatten()
    })
    .filter_map(|pair| pairs.get(pair).copied())
    .collect();
    longest.reverse();
    longest
}

/// How many of the tokens two sides share stay with a difference beside them, for the histogram
/// algorithm to place it; no stretch of ordinary code repeats itself for so long.
const BESIDE: usize = 100;

/// The indices of the tokens that `before` and `after` have in common and in the same order from
/// the start and from the end, but for the last [`BESIDE`] ones before what differs.
fn shared_ends<T: Copy + Hash + Eq>(before: &[T], after: &[T]) -> Vec<(usize, usize)> {
    let shared = |tokens: &[T], other: &[T]| -> Vec<(usize, T)> {
        let other: HashSet<&T> = other.iter().collect();
        let tokens = tokens.iter().copied().enumerate();
        tokens.filter(|(_, token)| other.contains(token)).collect()
    };
    let (old, new) = (shared(before, after), shared(after, before));
    let same = |(old, new): &(&(usize, T), &(usize, T))| old.1 == new.1;
    let first = old.iter().zip(&new).take_while(same).count();
    let rest = old.len().min(new.len()) - first;
    let last = old.iter().rev().zip(new.iter().rev()).take(rest);
    let last = last.take_while(same).count();
    let start = old.iter().zip(&new).take(first.saturating_sub(BESIDE));
    let end = old.iter().rev().zip(new.iter().rev());
    let end = end.take(last.saturating_sub(BESIDE)).collect::<Vec<_>>();
    start
        .chain(end.into_iter().rev())
        .map(|(&(old, _), &(new, _))| (old, new))
        .collect()
}

/// Aligns the lines of two versions of a file to cut its changes into chunks: outside the hunks,
/// the lines of both are equal byte for byte.
///
/// Lines align by their code, without the whitespace around it, and by the kind of their line
/// ending, so code that is only re-indented keeps its place.
/// A byte-exact alignment cannot match a re-indented line to its old version, so an unchanged
/// line nearby, such as `"releases": [` above a block of JSON nested one level deeper, anchors
/// the alignment instead and splits the change into a removal and an addition.
/// Hunks slide only across lines equal byte for byte, so sliding never pairs two lines that
/// differ.
///
/// Each run of aligned lines of code that differ only in their whitespace is a hunk of its own,
/// apart from any hunk it touches, so the formatting proof judges it on its own.
/// A run of only blank lines and brackets joins the hunks it touches instead: such lines mark no
/// place, and pairing two blank lines must not split the code replaced around them.
///
/// Where hunks touch, the byte-exact diff of their lines replaces them when it changes no more
/// lines, a line that only changed its whitespace counting once and a line removed and another
/// added counting twice, so an exact match is never given up for one that only trims alike.
pub(crate) fn align_lines(before: &[&str], after: &[&str], matching: Matching) -> Vec<Hunk> {
    let before_keys: Vec<LineKey<'_>> = before.iter().map(|line| LineKey::of(line)).collect();
    let after_keys: Vec<LineKey<'_>> = after.iter().map(|line| LineKey::of(line)).collect();
    let mut pieces: Vec<Piece> = Vec::new();
    let (mut old, mut new) = (0, 0);
    for hunk in line_hunks(before, after, &before_keys, &after_keys, matching) {
        for run in whitespace_runs(before, after, old..hunk.before.start, new) {
            join(&mut pieces, run);
        }
        (old, new) = (hunk.before.end, hunk.after.end);
        join(
            &mut pieces,
            Piece {
                cost: hunk.before.len() + hunk.after.len(),
                hunk,
                alone: false,
            },
        );
    }
    for run in whitespace_runs(before, after, old..before.len(), new) {
        join(&mut pieces, run);
    }
    let mut hunks = Vec::with_capacity(pieces.len());
    for region in pieces.chunk_by(|left, right| touches(&left.hunk, &right.hunk)) {
        let (Some(first), Some(last)) = (region.first(), region.last()) else {
            continue;
        };
        let (old, new) = (
            first.hunk.before.start..last.hunk.before.end,
            first.hunk.after.start..last.hunk.after.end,
        );
        let exact = diff_lines(
            before.get(old.clone()).unwrap_or_default(),
            after.get(new.clone()).unwrap_or_default(),
            matching,
        );
        let cost = |hunk: &Hunk| hunk.before.len() + hunk.after.len();
        if exact.iter().map(cost).sum::<usize>() <= region.iter().map(|piece| piece.cost).sum() {
            hunks.extend(exact.into_iter().map(|hunk| hunk.at(old.start, new.start)));
        } else {
            hunks.extend(region.iter().map(|piece| piece.hunk.clone()));
        }
    }
    hunks
}

/// What [`align_lines`] compares a line by: its code without the whitespace around it, and its
/// line ending, which a whitespace change must never turn into another kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct LineKey<'a> {
    code: &'a str,
    ending: &'a str,
}

impl<'a> LineKey<'a> {
    fn of(line: &'a str) -> Self {
        let content = line.strip_suffix('\n').map_or(line, |content| {
            content.strip_suffix('\r').unwrap_or(content)
        });
        let ending = line.get(content.len()..).unwrap_or_default();
        Self {
            code: content.trim(),
            ending,
        }
    }
}

/// A hunk of [`align_lines`] as it is built.
struct Piece {
    hunk: Hunk,
    /// Whether it is a run of re-indented code, which is a hunk of its own.
    alone: bool,
    /// How many lines it changes: a line that only changed its whitespace once, a line removed
    /// or added once each.
    cost: usize,
}

/// Whether hunk `right` starts where hunk `left` ends, on both sides.
fn touches(left: &Hunk, right: &Hunk) -> bool {
    left.before.end == right.before.start && left.after.end == right.after.start
}

/// Appends `piece` to `pieces`, joining it to the last one when they touch and neither stays
/// apart: the hunks of the alignment never touch each other, nor do two whitespace runs, so this
/// joins a run of blank lines and brackets to the hunks beside it.
fn join(pieces: &mut Vec<Piece>, piece: Piece) {
    match pieces.last_mut() {
        Some(last) if !last.alone && !piece.alone && touches(&last.hunk, &piece.hunk) => {
            last.hunk.before.end = piece.hunk.before.end;
            last.hunk.after.end = piece.hunk.after.end;
            last.cost += piece.cost;
        }
        _ => pieces.push(piece),
    }
}

/// The runs of lines among the aligned lines `aligned` of `before`, the first of which pairs with
/// line `after_start` of `after`, that differ from the lines they pair with; a run that holds a
/// line of code stays apart.
fn whitespace_runs(
    before: &[&str],
    after: &[&str],
    aligned: Range<usize>,
    after_start: usize,
) -> Vec<Piece> {
    let mut runs: Vec<Piece> = Vec::new();
    for (offset, line) in aligned.enumerate() {
        let new = after_start + offset;
        let old_text = before.get(line);
        if old_text == after.get(new) {
            continue;
        }
        let code = old_text.is_some_and(|text| anchorable(text));
        match runs.last_mut() {
            Some(run) if run.hunk.before.end == line => {
                run.hunk.before.end = line + 1;
                run.hunk.after.end = new + 1;
                run.alone |= code;
                run.cost += 1;
            }
            _ => runs.push(Piece {
                hunk: Hunk {
                    before: line..line + 1,
                    after: new..new + 1,
                },
                alone: code,
                cost: 1,
            }),
        }
    }
    runs
}

/// Whether `line` is code rather than a blank line or a lone bracket: it holds a letter or a
/// digit.
pub(crate) fn anchorable(line: &str) -> bool {
    line.chars().any(char::is_alphanumeric)
}

/// Diffs two token sequences.
pub(crate) fn diff_tokens<T: Copy + Hash + Eq>(before: &[T], after: &[T]) -> Vec<Hunk> {
    let equal = |old, new| before.get(old) == after.get(new);
    let mut diff = split_at_unique(before, after, equal);
    diff.postprocess_no_heuristic(&InternedInput::new(Tokens(before), Tokens(after)));
    collect_hunks(&diff)
}

fn collect_hunks(diff: &Diff) -> Vec<Hunk> {
    diff.hunks()
        .map(|hunk| Hunk {
            before: hunk.before.start as usize..hunk.before.end as usize,
            after: hunk.after.start as usize..hunk.after.end as usize,
        })
        .collect()
}

/// Maps the lines of one version of a file to the lines of another along a line diff.
///
/// Only lines outside every changed region map; a line the diff removed or replaced has no
/// image.
#[derive(Debug, Clone)]
pub(crate) struct LineMap {
    forward: Vec<Option<usize>>,
    unique: Vec<bool>,
    after_len: usize,
    /// The diff's changed regions, in order.
    hunks: Vec<Hunk>,
}

/// Where a line of either version of a file stands along a [`LineMap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    /// The line is unchanged, at this line of the newer version.
    Kept(usize),
    /// The line is in the diff's changed region with this index, which pairs the region's lines
    /// of the older version with its lines of the newer one.
    Rewritten(usize),
}

impl LineMap {
    /// Builds the map from the diff of `before` against `after`.
    pub(crate) fn new(before: &[&str], after: &[&str]) -> Self {
        let input = InternedInput::new(Tokens(before), Tokens(after));
        let hunks = diff_lines(before, after, Matching::Patience);
        let mut counts = vec![0_u8; input.interner.num_tokens() as usize];
        for &Token(token) in input.before.iter().chain(&input.after) {
            if let Some(count) = counts.get_mut(token as usize) {
                *count = count.saturating_add(1);
            }
        }
        let mut forward = vec![None; before.len()];
        let mut before_line = 0;
        let mut after_line = 0;
        let mut unchanged_until = |end: usize, before_line: &mut usize, after_line: &mut usize| {
            while *before_line < end {
                if let Some(slot) = forward.get_mut(*before_line) {
                    *slot = Some(*after_line);
                }
                *before_line += 1;
                *after_line += 1;
            }
        };
        for hunk in &hunks {
            unchanged_until(hunk.before.start, &mut before_line, &mut after_line);
            before_line = hunk.before.end;
            after_line = hunk.after.end;
        }
        unchanged_until(before.len(), &mut before_line, &mut after_line);
        let unique = input
            .before
            .iter()
            .zip(&forward)
            .map(|(&Token(token), mapped)| {
                mapped.is_some() && counts.get(token as usize) == Some(&2)
            })
            .collect();
        Self {
            forward,
            unique,
            after_len: after.len(),
            hunks,
        }
    }

    /// Builds the identity map for two equal versions with `len` lines.
    pub(crate) fn identity(len: usize) -> Self {
        Self {
            forward: (0..len).map(Some).collect(),
            unique: Vec::new(),
            after_len: len,
            hunks: Vec::new(),
        }
    }

    /// Returns the image of line `line`, if it is unchanged.
    pub(crate) fn line(&self, line: usize) -> Option<usize> {
        self.forward.get(line).copied().flatten()
    }

    /// Where line `line` of the older version stands.
    pub(crate) fn older_place(&self, line: usize) -> Place {
        self.line(line).map_or_else(
            || Place::Rewritten(self.hunks.partition_point(|hunk| hunk.before.end <= line)),
            Place::Kept,
        )
    }

    /// Where line `line` of the newer version stands.
    pub(crate) fn newer_place(&self, line: usize) -> Place {
        let region = self.hunks.partition_point(|hunk| hunk.after.end <= line);
        match self.hunks.get(region) {
            Some(hunk) if hunk.after.contains(&line) => Place::Rewritten(region),
            _ => Place::Kept(line),
        }
    }

    /// Maps the gap before line `gap` (an insertion point) leniently: through whichever
    /// neighboring line maps.
    pub(crate) fn gap_lenient(&self, gap: usize) -> Option<usize> {
        let below = self.line(gap);
        let above = gap
            .checked_sub(1)
            .and_then(|line| self.line(line))
            .map(|line| line + 1);
        below
            .or(above)
            .or_else(|| self.forward.is_empty().then_some(0))
    }

    /// Maps the gap before line `gap` exactly: every existing neighbor must map, and both must
    /// agree that nothing was inserted between them.
    pub(crate) fn gap_exact(&self, gap: usize) -> Option<usize> {
        let span = self.gap_span(gap)?;
        span.is_empty().then_some(span.start)
    }

    /// Bounds the lines inserted at a gap whose original neighbors both map.
    pub(crate) fn gap_span(&self, gap: usize) -> Option<Range<usize>> {
        let start = gap
            .checked_sub(1)
            .map_or(Some(0), |line| self.line(line).map(|line| line + 1))?;
        let end = if gap == self.forward.len() {
            self.after_len
        } else {
            self.line(gap)?
        };
        Some(start..end)
    }

    /// Whether `older` is the end of the first version and `newer` the end of the second.
    pub(crate) fn both_end(&self, older: usize, newer: usize) -> bool {
        older == self.forward.len() && newer == self.after_len
    }

    /// Whether a line in this range maps and occurs exactly once in each file.
    pub(crate) fn has_unique_line(&self, range: &Range<usize>) -> bool {
        self.unique
            .get(range.clone())
            .is_some_and(|lines| lines.contains(&true))
    }

    /// Whether these ranges map exactly with a unique line to anchor the match.
    pub(crate) fn anchored(&self, before: Range<usize>, after: Range<usize>) -> bool {
        let cut = before.start..before.end.min(self.forward.len());
        self.has_unique_line(&cut) && self.maps_exactly(before, after)
    }

    /// Whether the lines of `before` map exactly onto those of `after`, each range cut at its
    /// file's end, so two ranges past both ends agree.
    pub(crate) fn maps_exactly(&self, before: Range<usize>, after: Range<usize>) -> bool {
        let before = before.start..before.end.min(self.forward.len());
        let after = after.start..after.end.min(self.after_len);
        if before.is_empty() {
            return after.is_empty();
        }
        self.range_exact(&before) == Some(after)
    }

    /// Whether the lines between the nearest unique neighbors of a gap all map consecutively.
    /// With no unique neighbor on a side, the map must reach the file edge on that side.
    pub(crate) fn anchored_gap(&self, gap: usize) -> bool {
        let Some((above, below)) = self.unique.split_at_checked(gap) else {
            return false;
        };
        let left = above.iter().rposition(|&unique| unique);
        let right = below.iter().position(|&unique| unique);
        let start = left.unwrap_or(0);
        let end = right.map_or(self.forward.len(), |line| gap + line + 1);
        self.range_exact(&(start..end)).is_some_and(|mapped| {
            (left.is_some() || mapped.start == 0)
                && (right.is_some() || mapped.end == self.after_len)
        })
    }

    /// Maps a non-empty line range exactly: every line must map, consecutively.
    pub(crate) fn range_exact(&self, range: &Range<usize>) -> Option<Range<usize>> {
        let start = self.line(range.start)?;
        for (offset, line) in range.clone().enumerate() {
            if self.line(line)? != start + offset {
                return None;
            }
        }
        Some(start..start + range.len())
    }
}

/// Splits text into coarse tokens for highlighting and size checks: identifier and number runs,
/// and single punctuation characters; whitespace separates tokens and is never one.
pub(crate) fn generic_tokens(text: &str) -> Vec<Range<usize>> {
    let mut tokens = Vec::new();
    let mut word_start: Option<usize> = None;
    for (offset, character) in text.char_indices() {
        let is_word = character.is_alphanumeric() || character == '_';
        if is_word {
            word_start.get_or_insert(offset);
            continue;
        }
        if let Some(start) = word_start.take() {
            tokens.push(start..offset);
        }
        if !character.is_whitespace() {
            tokens.push(offset..offset + character.len_utf8());
        }
    }
    if let Some(start) = word_start {
        tokens.push(start..text.len());
    }
    tokens
}

/// Escapes bytes into a lossless, printable form: valid UTF-8 stays as is, except that `\\`
/// and `"` get a backslash, and invalid or control bytes become `\xNN`.
///
/// Distinct byte strings always escape differently, so two paths or symlink targets that differ
/// only in undecodable bytes never look alike.
pub(crate) fn escape_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut escaped = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for character in chunk.valid().chars() {
            match character {
                '\\' => escaped.push_str(r"\\"),
                '"' => escaped.push_str(r#"\""#),
                // Writing to a `String` cannot fail.
                control if control.is_ascii_control() => {
                    write!(escaped, r"\x{:02x}", u32::from(control)).ok();
                }
                other => escaped.push(other),
            }
        }
        for byte in chunk.invalid() {
            write!(escaped, r"\x{byte:02x}").ok();
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;
    use indoc::{formatdoc, indoc};

    use super::*;
    use crate::testing;

    #[test]
    fn a_gap_before_upstream_copies_of_its_context_is_not_anchored() {
        let before = [
            "anchor 1", "anchor 2", "anchor 3", "a", "b", "c", "old body", "tail",
        ];
        let after = [
            "anchor 1",
            "anchor 2",
            "anchor 3",
            "a",
            "b",
            "c",
            "reviewed line",
            "upstream body",
            "a",
            "b",
            "c",
            "old body",
            "tail",
        ];
        let map = LineMap::new(&before, &after);
        assert_eq!(map.gap_exact(3), Some(3));
        assert!(!map.anchored_gap(3));
    }

    #[test]
    fn line_map_maps_only_unchanged_lines() {
        let before = split_lines(indoc! {"
            a
            b
            c
            d
        "});
        let after = split_lines(indoc! {"
            x
            a
            b
            d
        "});
        let map = LineMap::new(&before, &after);
        assert_eq!(map.line(0), Some(1));
        assert_eq!(map.line(1), Some(2));
        assert_eq!(map.line(2), None);
        assert_eq!(map.line(3), Some(3));
        assert_eq!(map.range_exact(&(0..2)), Some(1..3));
        assert_eq!(map.gap_exact(3), None);
        assert_eq!(map.gap_exact(4), Some(4));
        assert_eq!(map.gap_lenient(3), Some(3));
    }

    fn hunks(before: &str, after: &str) -> Vec<(Range<usize>, Range<usize>)> {
        let (before, after) = (split_lines(before), split_lines(after));
        let hunks = align_lines(&before, &after, Matching::Patience);
        assert_eq!(hunks, align_lines(&before, &after, Matching::Histogram));
        hunks
            .into_iter()
            .map(|Hunk { before, after }| (before, after))
            .collect()
    }

    /// Entries nested one level deeper stay where they are, re-indented, rather than leaving
    /// past the `"r": [` line both versions share and arriving again below it.
    #[test]
    fn a_reindented_block_keeps_its_place() {
        let before = indoc! {r#"
            {
              "u": [
                "x1",
                "x2",
                "x3"
              ],
              "r": [
                "y"
              ]
            }
        "#};
        let after = indoc! {r#"
            {
              "u": [],
              "r": [
                {
                  "e": [
                    "x1",
                    "x2",
                    "x3"
                  ]
                },
                "y"
              ]
            }
        "#};
        // The new structure around the entries, the re-indented entries as a hunk of their
        // own, and the old structure after them.
        assert_eq!(
            hunks(before, after),
            [(1..2, 1..5), (2..5, 5..8), (5..7, 8..10)]
        );
    }

    /// The closing brace of a new block pairs with nothing, rather than sliding down to pair with
    /// the function's own brace and reading as that brace re-indented.
    #[test]
    fn hunks_slide_only_across_equal_lines() {
        let before = indoc! {"
            fn f() {
                a();
                b();
            }
        "};
        let after = indoc! {"
            fn f() {
                a();
                if c {
                    b();
                }
            }
        "};
        assert_eq!(
            hunks(before, after),
            [(2..2, 2..3), (2..3, 3..4), (3..3, 4..5)]
        );
    }

    /// A line that moved leaves the lines it passed in place.
    #[test]
    fn a_moved_line_moves_alone() {
        let before = indoc! {"
            a
            b
            c
            d
            e
        "};
        let after = indoc! {"
            e
            a
            b
            c
            d
        "};
        assert_eq!(hunks(before, after), [(0..0, 0..1), (4..5, 5..5)]);
    }

    /// A function deleted between two others goes with its own documentation and the blank line
    /// below it.
    #[test]
    fn a_deleted_function_goes_as_a_whole() {
        let before = indoc! {"
            fn first() {
                1
            }

            /// Goes.
            fn gone() {
                2
            }

            fn second() {
                3
            }
        "};
        let after = indoc! {"
            fn first() {
                1
            }

            fn second() {
                3
            }
        "};
        assert_eq!(hunks(before, after), [(4..9, 4..4)]);
    }

    /// The time a diff takes grows with the file, not with the file times its edits, where
    /// every unchanged line is the only one of its kind and where every one repeats, with a
    /// record more at the end.
    #[test]
    fn many_edits_diff_in_linear_time() -> eyre::Result<()> {
        let rows: [fn(usize, &str) -> String; 2] = [
            |at, version| {
                formatdoc! {"
                    row {at}
                    value {at} {version}
                "}
            },
            |at, version| {
                formatdoc! {"
                    {{
                    kind
                    value {at} {version}
                    }}
                "}
            },
        ];
        for row in rows {
            testing::grows_linearly(1_000, |edits| {
                let before: String = (0..edits).map(|at| row(at, "old")).collect();
                let after: String = (0..=edits).map(|at| row(at, "new")).collect();
                let (before, after) = (split_lines(&before), split_lines(&after));
                testing::cpu_time(|| {
                    let hunks = align_lines(&before, &after, Matching::Patience);
                    assert!(hunks.len() >= edits);
                    assert!(diff_tokens(&before, &after).len() >= edits);
                    Ok(())
                })
            })?;
        }
        Ok(())
    }

    /// A new block's closing brace pairs with nothing, also where the line below the function's
    /// own brace is re-indented.
    #[test]
    fn a_reindented_line_below_leaves_a_brace_its_own() {
        let before = indoc! {"
            fn f() {
                a();
                b();
            }
            tail();
        "};
        let after = indoc! {"
            fn f() {
                a();
                if c {
                    b();
                }
            }
                tail();
        "};
        assert_eq!(
            hunks(before, after),
            [(2..2, 2..3), (2..3, 3..4), (3..3, 4..5), (4..5, 6..7)]
        );
    }

    /// Hunks never touch, also in a long stretch of the same line, where one could slide up to
    /// the next.
    #[test]
    fn hunks_in_repeated_lines_never_touch() {
        let file = |start: &str, braces: usize, end: &str| {
            [start, &"}\n".repeat(braces), end, &"}\n".repeat(5)].concat()
        };
        let before = file("a\n", 101, "old\n");
        let after = file("b\n", 102, "new\n");
        let (before, after) = (split_lines(&before), split_lines(&after));
        for hunks in [
            diff_lines(&before, &after, Matching::Patience),
            diff_tokens(&before, &after),
        ] {
            let apart = hunks.iter().zip(hunks.iter().skip(1));
            assert!(
                apart.into_iter().all(|(left, right)| !touches(left, right)),
                "{hunks:?}"
            );
        }
    }

    /// Lines that differ only in their whitespace are changes too, even with no other change
    /// beside them.
    #[test]
    fn whitespace_alone_is_a_hunk() {
        let before = indoc! {"
            a
              b
            c
        "};
        let after = indoc! {"
            a
                b
            c
        "};
        assert_eq!(hunks(before, after), [(1..2, 1..2)]);
    }

    /// Deleting an indented call above an identical one at the top level deletes the indented
    /// one, rather than dedenting it and deleting the other.
    #[test]
    fn an_exact_match_wins_over_a_trimmed_one() {
        let before = indoc! {"
            def f():
                hook()
            hook()
        "};
        let after = indoc! {"
            def f():
            hook()
        "};
        assert_eq!(hunks(before, after), [(1..2, 1..1)]);
    }

    /// A line whose ending changes kind, or loses it, is a change of its own and never aligns as
    /// a re-indent.
    #[test]
    fn line_endings_never_align_as_whitespace() {
        let text = indoc! {"
            a
            b
            c
        "};
        // Only the second line ends in CRLF.
        let crlf = text.replacen("b\n", "b\r\n", 1);
        assert_eq!(hunks(text, &crlf), [(1..2, 1..2)]);
        // The re-indent stays a run of its own, and the brace that lost its line ending is a
        // change beside it.
        let before = indoc! {r#"
            {
              "a": 1
            }
        "#};
        let after = indoc! {r#"
            {
                "a": 1
            }"#};
        assert_eq!(hunks(before, after), [(1..2, 1..2), (2..3, 2..3)]);
    }

    /// Lines removed around re-indented code stay hunks of their own, so the proof judges the
    /// re-indent alone, though the first removal stands at the re-indent's first line.
    #[test]
    fn removals_beside_a_reindent_stay_apart() {
        let before = indoc! {"
            fn f() {
                if ready {
                    send();
                    log();
                }
            }
        "};
        let after = indoc! {"
            fn f() {
                send();
                log();
            }
        "};
        assert_eq!(
            hunks(before, after),
            [(1..2, 1..1), (2..4, 1..3), (4..5, 3..3)]
        );
    }

    /// A blank line of spaces that pairs with an empty one inside replaced code keeps the
    /// replacement one hunk: blank lines and brackets mark no place.
    #[test]
    fn blank_lines_never_split_a_hunk() {
        let before = formatdoc! {"
            a
            old 1
            {spaces}
            old 2
            b
        ", spaces = "  "};
        let after = indoc! {"
            a
            new 1

            new 2
            b
        "};
        assert_eq!(hunks(&before, after), [(1..4, 1..4)]);
        // A blank line that only lost its spaces, with nothing changed beside it, is a hunk too.
        let spaced = formatdoc! {"
            a
            {spaces}
            b
        ", spaces = "  "};
        let empty = indoc! {"
            a

            b
        "};
        assert_eq!(hunks(&spaced, empty), [(1..2, 1..2)]);
    }

    #[test]
    fn generic_tokens_split_words_and_punctuation() {
        let text = "foo(bar_1, 2)";
        let tokens: Vec<&str> = generic_tokens(text)
            .iter()
            .map(|r| &text[r.clone()])
            .collect();
        assert_eq!(tokens, ["foo", "(", "bar_1", ",", "2", ")"]);
    }

    #[test]
    fn escaping_is_lossless_and_printable() {
        assert_eq!(escape_bytes(b"dir/\x80"), r"dir/\x80");
        assert_eq!(escape_bytes(b"dir/\x81"), r"dir/\x81");
        // A literal backslash cannot be confused with an escaped byte.
        assert_eq!(escape_bytes(b"dir/\\x80"), r"dir/\\x80");
        assert_eq!(escape_bytes("q\"\t\u{e9}".as_bytes()), "q\\\"\\x09\u{e9}");
    }
}
