//! Line and token diffs over text, and line maps between two versions of a file.

use std::hash::Hash;
use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput, Token, TokenSource};

/// Splits `text` into lines, each keeping its terminator, so that a missing final newline is a
/// visible difference.
pub(crate) fn split_lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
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

/// Diffs two line sequences with the histogram algorithm and git's indentation heuristic.
pub(crate) fn diff_lines(before: &[&str], after: &[&str]) -> Vec<Hunk> {
    let input = InternedInput::new(Tokens(before), Tokens(after));
    line_hunks(&input)
}

fn line_hunks(input: &InternedInput<&str>) -> Vec<Hunk> {
    let mut diff = Diff::compute(Algorithm::Histogram, input);
    diff.postprocess_lines(input);
    collect_hunks(&diff)
}

/// Diffs two token sequences with the histogram algorithm.
pub(crate) fn diff_tokens(before: &[&str], after: &[&str]) -> Vec<Hunk> {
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
        }
    }

    /// Builds the identity map for two equal versions with `len` lines.
    pub(crate) fn identity(len: usize) -> Self {
        Self {
            forward: (0..len).map(Some).collect(),
            unique: Vec::new(),
            after_len: len,
        }
    }

    /// Returns the image of line `line`, if it is unchanged.
    pub(crate) fn line(&self, line: usize) -> Option<usize> {
        self.forward.get(line).copied().flatten()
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

    /// Whether a line in this range maps and occurs exactly once in each file.
    pub(crate) fn has_unique_line(&self, range: &Range<usize>) -> bool {
        self.unique
            .get(range.clone())
            .is_some_and(|lines| lines.contains(&true))
    }

    /// Whether these ranges map exactly with a unique line to anchor the match.
    pub(crate) fn anchored(&self, before: Range<usize>, after: Range<usize>) -> bool {
        let before = before.start..before.end.min(self.forward.len());
        let after = after.start..after.end.min(self.after_len);
        self.has_unique_line(&before) && self.range_exact(&before) == Some(after)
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

#[cfg(test)]
mod tests {
    use indoc::indoc;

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

    #[test]
    fn generic_tokens_split_words_and_punctuation() {
        let text = "foo(bar_1, 2)";
        let tokens: Vec<&str> = generic_tokens(text)
            .iter()
            .map(|r| &text[r.clone()])
            .collect();
        assert_eq!(tokens, ["foo", "(", "bar_1", ",", "2", ")"]);
    }
}
