//! Line and token diffs over text, and line maps between two versions of a file.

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

/// Diffs two line sequences byte for byte with the histogram algorithm and git's indentation
/// heuristic.
pub(crate) fn diff_lines(before: &[&str], after: &[&str]) -> Vec<Hunk> {
    if before.is_empty() && after.is_empty() {
        return Vec::new();
    }
    if before.is_empty() || after.is_empty() {
        return vec![Hunk {
            before: 0..before.len(),
            after: 0..after.len(),
        }];
    }
    let input = InternedInput::new(Tokens(before), Tokens(after));
    line_hunks(&input)
}

fn line_hunks(input: &InternedInput<&str>) -> Vec<Hunk> {
    let mut diff = Diff::compute(Algorithm::Histogram, input);
    diff.postprocess_lines(input);
    collect_hunks(&diff)
}

/// Aligns the lines of two versions of a file to cut its changes into chunks: outside the hunks,
/// the lines of both are equal byte for byte.
///
/// Lines align by their code, without the whitespace around it, and by the kind of their line
/// ending, so code that is only re-indented keeps its place.
/// A byte-exact alignment cannot match a re-indented line to its old version, so an unchanged
/// line nearby, such as `"releases": [` above a block of JSON nested one level deeper, anchors
/// the alignment instead and splits the change into a removal and an addition.
/// Hunks slide only across lines equal byte for byte, where git's indentation heuristic places
/// them, so sliding never pairs two lines that differ.
///
/// Each run of aligned lines of code that differ only in their whitespace is a hunk of its own,
/// apart from any hunk it touches, so the formatting proof judges it on its own.
/// A run of only blank lines and brackets joins the hunks it touches instead: such lines mark no
/// place, and pairing two blank lines must not split the code replaced around them.
///
/// Where hunks touch, the byte-exact diff of their lines replaces them when it changes no more
/// lines, a line that only changed its whitespace counting once and a line removed and another
/// added counting twice, so an exact match is never given up for one that only trims alike.
pub(crate) fn align_lines(before: &[&str], after: &[&str]) -> Vec<Hunk> {
    // Lines only added or only removed align one way.
    if before.is_empty() || after.is_empty() {
        return diff_lines(before, after);
    }
    let exact = InternedInput::new(Tokens(before), Tokens(after));
    let before_keys: Vec<LineKey<'_>> = before.iter().map(|line| LineKey::of(line)).collect();
    let after_keys: Vec<LineKey<'_>> = after.iter().map(|line| LineKey::of(line)).collect();
    let keyed = InternedInput::new(Tokens(&before_keys), Tokens(&after_keys));
    let mut diff = Diff::compute(Algorithm::Histogram, &keyed);
    // The exact input's tokens decide what may slide, and its lines their indentation.
    diff.postprocess_lines(&exact);
    let mut pieces: Vec<Piece> = Vec::new();
    let (mut old, mut new) = (0, 0);
    for hunk in collect_hunks(&diff) {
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
        );
        let cost = |hunk: &Hunk| hunk.before.len() + hunk.after.len();
        if exact.iter().map(cost).sum::<usize>() <= region.iter().map(|piece| piece.cost).sum() {
            hunks.extend(exact.into_iter().map(|hunk| Hunk {
                before: old.start + hunk.before.start..old.start + hunk.before.end,
                after: new.start + hunk.after.start..new.start + hunk.after.end,
            }));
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

/// Diffs two token sequences with the histogram algorithm.
pub(crate) fn diff_tokens<T: Copy + Hash + Eq>(before: &[T], after: &[T]) -> Vec<Hunk> {
    let input = InternedInput::new(Tokens(before), Tokens(after));
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_no_heuristic(&input);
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
        let hunks = line_hunks(&input);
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
    use indoc::{formatdoc, indoc};

    use super::*;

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
        align_lines(&split_lines(before), &split_lines(after))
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
