//! Text selection over the rows of a pane, and the word rules that clicks and tokens use.

use std::ops::Range;

/// A place in a pane's text: a row and a byte offset within it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TextPos {
    /// The row.
    pub row: usize,
    /// The byte offset within the row's text.
    pub col: usize,
}

/// Which pane a selection belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pane {
    /// The hunk list.
    Diff,
    /// The read-only source view.
    Source,
    /// The file tree's rows on screen, by their place in the tree, as the front end drew them.
    Tree,
    /// The files pane's lines above the tree, as drawn: what the review is of, its progress
    /// and the tree's filter.
    Files,
    /// The file header over the diff or the buffer, as drawn.
    Header,
    /// The status line and the bar under it, as drawn.
    Bars,
    /// review-gui's title bar, as drawn.
    Title,
    /// The overlay open over the panes, as drawn: the keys sheet, the overview, a picker, the
    /// settings list or the trust question.
    Overlay,
}

impl Pane {
    /// The panes around the lists and over them, whose text is as the front end drew it.
    pub const AROUND: [Self; 6] = [
        Self::Tree,
        Self::Files,
        Self::Header,
        Self::Bars,
        Self::Title,
        Self::Overlay,
    ];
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

/// Text a frame painted as selected, where a right click copies the selection: the selection
/// that painted it, and the column of the row it is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectedText {
    /// The selection the frame painted.
    pub selection: Selection,
    /// The column of the row the text is on: a half for a pair's line, and the whole width for
    /// a row across it.
    pub column: Column,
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

    /// The selected text, one line per row, where `line` gives a row's [`Line`].
    pub fn text<'a>(&self, line: impl Fn(usize) -> Option<Line<'a>>) -> String {
        let (start, end) = self.ordered();
        let mut lines = Vec::new();
        for row in start.row..=end.row {
            let Some(Line {
                text,
                skipped,
                value,
            }) = line(row)
            else {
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
            if let Some(Value { bytes, whole }) = value
                && from <= bytes.start
                && bytes.end <= to
                && !bytes.is_empty()
            {
                let before = text.get(from..bytes.start).unwrap_or_default();
                let after = text.get(bytes.end..to).unwrap_or_default();
                lines.push(format!("{before}{whole}{after}"));
                continue;
            }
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

/// A row's text as a selection copies it.
#[derive(Debug, Clone, Copy)]
pub struct Line<'a> {
    /// The text.
    pub text: &'a str,
    /// The stretches of it that are no code to copy, such as an edited line's deleted text.
    pub skipped: &'a [Range<usize>],
    /// The value it shows, which copies whole once its stretch is selected whole.
    pub value: Option<&'a Value>,
}

/// A value a stretch of a drawn row shows, perhaps shortened or cut: a tree row's name, or a
/// file's path in the header or a folder's diff.
///
/// A double click on it, or anywhere on a tree row, selects the stretch, and a selection over
/// all of the stretch copies the value whole; a selection over part of it copies the part
/// shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Value {
    /// The stretch's bytes in the row's text.
    pub bytes: Range<usize>,
    /// The value.
    pub whole: String,
}

/// Whether `ch` belongs to a word.
fn is_word(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// The word (or run of other non-space characters) at byte `col` of `text`, for a double click
/// in the code; empty on a space or past the end.
#[must_use]
pub fn word_at(text: &str, col: usize) -> Range<usize> {
    run_at(text, col, |ch| {
        if is_word(ch) {
            0
        } else if ch.is_whitespace() {
            1
        } else {
            2
        }
    })
}

/// The run of non-space text at byte `col` of `text`, such as a path, a branch or `#128`, for a
/// double click outside the code; empty on a space or past the end.
#[must_use]
pub fn value_at(text: &str, col: usize) -> Range<usize> {
    run_at(text, col, |ch| u8::from(ch.is_whitespace()))
}

/// The run of characters of one `class` around the character at byte `col` of `text`; empty
/// when that is a space or `col` is past the end, so a double click takes only text it is on.
fn run_at(text: &str, col: usize, class: impl Fn(char) -> u8) -> Range<usize> {
    let col = floor_char_boundary(text, col.min(text.len()));
    let Some(here) = text[col..].chars().next().filter(|ch| !ch.is_whitespace()) else {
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
        let line = |row: usize| {
            rows.get(row).map(|text| Line {
                text,
                skipped: &[],
                value: None,
            })
        };
        assert_eq!(
            selection.text(line),
            indoc! {"
                beta
                gamma
                delta"}
        );
        assert_eq!(
            Selection::caret(Pane::Diff, Column::Whole, pos(1, 2)).text(line),
            ""
        );
    }

    /// A stretch that shows a value copies as the value once selected whole, on any row of the
    /// selection, with the text around it as shown, and as shown when selected in part.
    #[test]
    fn a_value_selected_whole_copies_whole() {
        let rows = [
            (
                "M  c/r/main.rs  +1",
                Value {
                    bytes: 3..14,
                    whole: "crates/review/main.rs".to_owned(),
                },
            ),
            (
                "  relea…es.md ✓",
                Value {
                    bytes: 2..15,
                    whole: "release notes.md".to_owned(),
                },
            ),
        ];
        let line = |row: usize| {
            rows.get(row).map(|(text, value)| Line {
                text,
                skipped: &[],
                value: Some(value),
            })
        };
        let select = |anchor, head| Selection {
            pane: Pane::Header,
            column: Column::Whole,
            anchor,
            head,
        };
        assert_eq!(
            select(pos(0, 0), pos(0, 18)).text(line),
            "M  crates/review/main.rs  +1"
        );
        assert_eq!(
            select(pos(0, 12), pos(1, 19)).text(line),
            indoc! {"
                rs  +1
                  release notes.md ✓"}
        );
    }

    #[test]
    fn words_group_identifiers_and_punctuation_never_spaces() {
        let text = "let total = sum(a_b);";
        assert_eq!(&text[word_at(text, 5)], "total");
        assert_eq!(word_at(text, 9), 9..9);
        assert_eq!(&text[word_at(text, 15)], "(");
        assert_eq!(&text[word_at(text, 19)], ");");
        assert_eq!(word_at(text, text.len()), text.len()..text.len());
        assert_eq!(word_at("", 3), 0..0);
        assert_eq!(&"aé b"[word_at("aé b", 2)], "aé");
    }

    #[test]
    fn values_run_to_the_spaces_around_them() {
        let text = "M  feat/select-copy  #128 ci.yaml";
        assert_eq!(&text[value_at(text, 8)], "feat/select-copy");
        assert_eq!(&text[value_at(text, 21)], "#128");
        assert_eq!(&text[value_at(text, text.len() - 1)], "ci.yaml");
        assert_eq!(value_at(text, text.len()), text.len()..text.len());
        assert_eq!(value_at(text, 1), 1..1);
        assert_eq!(value_at("", 3), 0..0);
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
