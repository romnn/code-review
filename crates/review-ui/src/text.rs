//! Text selection over the rows of a pane or a value, and the word rules that clicks and tokens
//! use.

use std::ops::Range;

/// A place in a pane's text: a row and a byte offset within it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TextPos {
    /// The row.
    pub row: usize,
    /// The byte offset within the row's text.
    pub col: usize,
}

/// Where a selection's text comes from: a pane, or one value a header or a bar shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pane {
    /// The hunk list.
    Diff,
    /// The read-only source view.
    Source,
    /// The visible rows of the file tree, each row's text its node's whole name.
    Tree,
    /// One value, its text a single row.
    Value {
        /// Which value.
        value: Value,
        /// A hash of the value's text, so a value whose text changed is another source.
        text: u64,
    },
}

impl Pane {
    /// The pane of `value` while its text is `text`.
    #[must_use]
    pub fn value(value: Value, text: &str) -> Self {
        let mut hasher = std::hash::DefaultHasher::new();
        std::hash::Hash::hash(text, &mut hasher);
        Self::Value {
            value,
            text: std::hash::Hasher::finish(&hasher),
        }
    }
}

/// A value of the review outside the diff that a reviewer may select and copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Value {
    /// The path of the file or folder the diff shows, or the buffer's file.
    Path,
    /// The pull request's number, as `#128`.
    Number,
    /// What the review is of, in the files pane's header: the pull request's branch, the range,
    /// or the checkout's branch and base.
    Heading,
    /// The heading's shorter form, for when it does not fit.
    ShortHeading,
    /// The window's title.
    Title,
    /// The pull request's title.
    PullRequestTitle,
    /// The pull request's base and head branches, as `main ← feature`.
    Refs,
    /// The revision on screen, as `rev 3`.
    Revision,
    /// The head commit of the revision on screen, its whole ID.
    Commit,
}

/// Which column of a pane a line is painted in, and a selection takes its text from.
///
/// Columns order as a row reads: the base half of a side-by-side row before its head half.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Column {
    /// The whole width: every line of the buffer and of the unified diff, and the rows of the
    /// side-by-side diff that span both halves.
    Whole,
    /// The base half of the side-by-side diff.
    Left,
    /// The head half of the side-by-side diff.
    Right,
}

/// A selection: fixed at `anchor`, extended to `head` by dragging or shift-clicking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    /// The pane the selection is in.
    pub pane: Pane,
    /// The column it started in, which it keeps: a selection in one half of the side-by-side
    /// diff takes that side's lines only.
    pub column: Column,
    /// Where the selection started.
    pub anchor: TextPos,
    /// Where it ends now.
    pub head: TextPos,
}

impl Selection {
    /// An empty selection at `pos`.
    #[must_use]
    pub fn caret(pane: Pane, column: Column, pos: TextPos) -> Self {
        Self {
            pane,
            column,
            anchor: pos,
            head: pos,
        }
    }

    /// Whether a line painted in `column` takes part in the selection: one in its column, or
    /// one across the whole width.
    #[must_use]
    pub fn covers(&self, column: Column) -> bool {
        column == self.column || column == Column::Whole
    }

    /// The start and end in text order.
    #[must_use]
    pub fn ordered(&self) -> (TextPos, TextPos) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// Whether nothing is selected.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }

    /// The selected byte range of `row`, whose text is `len` bytes long; rows inside a
    /// multi-line selection are selected whole.
    #[must_use]
    pub fn range_in_row(&self, row: usize, len: usize) -> Option<Range<usize>> {
        let (start, end) = self.ordered();
        if self.is_empty() || row < start.row || row > end.row {
            return None;
        }
        let from = if row == start.row {
            start.col.min(len)
        } else {
            0
        };
        let to = if row == end.row {
            end.col.min(len)
        } else {
            len
        };
        (from < to || (row != end.row && from == to)).then_some(from..to)
    }

    /// The selected text, one line per row, where `line` gives a row's text and the stretches of
    /// it that are no code to copy, such as an edited line's deleted text.
    pub fn text<'a>(
        &self,
        line: impl Fn(usize) -> Option<(&'a str, &'a [Range<usize>])>,
    ) -> String {
        let (start, end) = self.ordered();
        let mut lines = Vec::new();
        for row in start.row..=end.row {
            let Some((text, skipped)) = line(row) else {
                continue;
            };
            let from = if row == start.row {
                start.col.min(text.len())
            } else {
                0
            };
            let to = if row == end.row {
                end.col.min(text.len())
            } else {
                text.len()
            };
            let mut copied = String::new();
            let mut at = from;
            for skip in skipped
                .iter()
                .filter(|skip| skip.end > from && skip.start < to)
            {
                copied.push_str(text.get(at..skip.start.max(at)).unwrap_or_default());
                at = skip.end.max(at);
            }
            copied.push_str(text.get(at.min(to)..to.max(from)).unwrap_or_default());
            lines.push(copied);
        }
        lines.join("\n")
    }
}

/// Whether `ch` belongs to a word.
fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// The word (or run of other non-space characters) around byte `col` of `text`, for
/// double-click selection.
#[must_use]
pub fn word_at(text: &str, col: usize) -> Range<usize> {
    let col = floor_char_boundary(text, col.min(text.len()));
    let class = |ch: char| {
        if is_word(ch) {
            0
        } else if ch.is_whitespace() {
            1
        } else {
            2
        }
    };
    let Some(here) = text[col..]
        .chars()
        .next()
        .or_else(|| text[..col].chars().next_back())
    else {
        return col..col;
    };
    let kind = class(here);
    let start = text[..col]
        .char_indices()
        .rev()
        .take_while(|&(_, ch)| class(ch) == kind)
        .last()
        .map_or(col, |(index, _)| index);
    let end = text[col..]
        .char_indices()
        .find(|&(_, ch)| class(ch) != kind)
        .map_or(text.len(), |(index, _)| col + index);
    start..end
}

/// Byte ranges of the identifiers in `text`, skipping numbers.
#[must_use]
pub fn identifiers(text: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut start = None;
    for (index, ch) in text.char_indices() {
        match (is_word(ch), start) {
            (true, None) => start = Some(index),
            (false, Some(begin)) => {
                found.push(begin..index);
                start = None;
            }
            _ => {}
        }
    }
    if let Some(begin) = start {
        found.push(begin..text.len());
    }
    found.retain(|range| {
        !text
            .get(range.clone())
            .is_some_and(|word| word.starts_with(|ch: char| ch.is_ascii_digit()))
    });
    found
}

/// The largest char boundary at or below `index`.
#[must_use]
pub fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    fn pos(row: usize, col: usize) -> TextPos {
        TextPos { row, col }
    }

    /// A backwards drag over three rows selects the tail of the first row, the whole middle
    /// row and the head of the last one, and copies them as lines.
    #[test]
    fn multi_line_selection_covers_whole_middle_rows() {
        let rows = ["alpha beta", "gamma", "delta epsilon"];
        let selection = Selection {
            pane: Pane::Diff,
            column: Column::Whole,
            anchor: pos(2, 5),
            head: pos(0, 6),
        };
        assert_eq!(selection.range_in_row(0, 10), Some(6..10));
        assert_eq!(selection.range_in_row(1, 5), Some(0..5));
        assert_eq!(selection.range_in_row(2, 13), Some(0..5));
        assert_eq!(selection.range_in_row(3, 4), None);
        assert_eq!(
            selection.text(|row| rows.get(row).map(|text| (*text, &[][..]))),
            indoc! {"
                beta
                gamma
                delta"}
        );
        assert_eq!(
            Selection::caret(Pane::Diff, Column::Whole, pos(1, 2))
                .text(|row| rows.get(row).map(|text| (*text, &[][..]))),
            ""
        );
    }

    #[test]
    fn words_group_identifiers_spaces_and_punctuation() {
        let text = "let total = sum(a_b);";
        assert_eq!(&text[word_at(text, 5)], "total");
        assert_eq!(&text[word_at(text, 9)], " ");
        assert_eq!(&text[word_at(text, 15)], "(");
        assert_eq!(&text[word_at(text, text.len())], ");");
        assert_eq!(word_at("", 3), 0..0);
        assert_eq!(&"aé b"[word_at("aé b", 2)], "aé");
    }

    #[test]
    fn identifiers_skip_numbers_and_punctuation() {
        let text = "let total = sum(a_b, 42) + café;";
        let found: Vec<&str> = identifiers(text)
            .into_iter()
            .map(|range| &text[range])
            .collect();
        assert_eq!(found, ["let", "total", "sum", "a_b", "café"]);
    }
}
