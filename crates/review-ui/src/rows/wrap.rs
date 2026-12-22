//! Projects the rows onto the screen: one screen row for each row, or, while long lines wrap,
//! as many as each line of code needs at the room the diff has.
//!
//! The rows keep everything that names text, so a selection, a find match or a copy means the
//! same text however wide the diff is; only the screen rows, which scrolling counts, follow the
//! width. Each screen row shows a piece of one row, and a row's pieces are consecutive.

use std::ops::Range;

use super::{Content, Layout, Row};
use crate::config::DiffLayout;
use crate::paint::display::{DisplayLine, display_width};

type Pieces = [Option<Range<usize>>; 2];

/// The code cells a line has room for, where long lines wrap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrapRoom {
    /// A line across the diff's width.
    pub whole: usize,
    /// A side of a pair.
    pub half: usize,
}

/// One screen row shows a piece of one logical row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenRow {
    /// The logical row this piece belongs to.
    pub row: usize,
    /// The bytes of the text of the row's cell across the width, or of a pair's left cell, that
    /// it shows, then of a pair's right cell; `None` for a side without a line, and for one
    /// whose line ended on an earlier screen row, which shows its background alone.
    pub shown: [Option<Range<usize>>; 2],
}

impl ScreenRow {
    /// The side and byte of its row's line where it starts: on the first side it shows text
    /// of, `None` for a note.
    #[must_use]
    pub fn start(&self) -> Option<(usize, usize)> {
        self.shown
            .iter()
            .enumerate()
            .find_map(|(side, shown)| shown.as_ref().map(|shown| (side, shown.start)))
    }
}

/// A line with continuations. Between such lines the two indices advance together.
#[derive(Debug, Clone)]
pub(super) struct Wrapped {
    row: usize,
    first: usize,
    pieces: Vec<Pieces>,
}

impl Wrapped {
    fn extra(&self) -> usize {
        self.first - self.row + self.pieces.len() - 1
    }
}

impl Layout {
    pub(crate) fn screen_len(&self) -> usize {
        self.row_count() + self.wraps.last().map_or(0, Wrapped::extra)
    }

    fn position(&self, screen: usize) -> Option<(usize, Option<&Pieces>)> {
        if screen >= self.screen_len() {
            return None;
        }
        let past = self.wraps.partition_point(|wrap| wrap.first <= screen);
        let Some(wrap) = self.wraps.get(..past)?.last() else {
            return Some((screen, None));
        };
        Some(if let Some(pieces) = wrap.pieces.get(screen - wrap.first) {
            (wrap.row, Some(pieces))
        } else {
            (screen - wrap.extra(), None)
        })
    }

    pub(crate) fn line_at(&self, screen: usize) -> Option<usize> {
        self.position(screen).map(|(row, _)| row)
    }

    /// The line and byte ranges to draw at this screen position.
    #[must_use]
    pub fn row_on_screen(&self, screen: usize) -> Option<Row<'_>> {
        let (index, pieces) = self.position(screen)?;
        let mut row = self.row(index)?;
        if let Some(pieces) = pieces {
            row.piece.shown = pieces.clone();
        }
        Some(row)
    }

    /// The screen rows row `row` shows on, or none past the last row.
    #[must_use]
    pub fn screen_rows(&self, row: usize) -> Range<usize> {
        self.first_on_screen(row)..self.first_on_screen(row.saturating_add(1))
    }

    /// The rows screen rows `screen` show pieces of.
    #[must_use]
    pub fn rows_on_screen(&self, screen: Range<usize>) -> Range<usize> {
        match (
            self.line_at(screen.start),
            screen
                .end
                .checked_sub(1)
                .and_then(|last| self.line_at(last)),
        ) {
            (Some(start), Some(last)) => start..last + 1,
            _ => 0..0,
        }
    }

    /// The first screen row of row `row`, the end of the screen past the last row.
    #[must_use]
    pub fn first_on_screen(&self, row: usize) -> usize {
        let past = self.wraps.partition_point(|wrap| wrap.row < row);
        row.min(self.row_count())
            + past
                .checked_sub(1)
                .and_then(|last| self.wraps.get(last))
                .map_or(0, Wrapped::extra)
    }

    /// Whether this piece carries the line number and sign.
    #[must_use]
    pub fn starts_row(&self, screen: usize) -> bool {
        self.line_at(screen)
            .is_some_and(|row| self.first_on_screen(row) == screen)
    }

    /// The last piece of `row` starting at or before `byte` on `side`.
    #[must_use]
    pub fn screen_row_of(&self, row: usize, side: usize, byte: usize) -> usize {
        let Some(wrap) = self
            .wraps
            .binary_search_by_key(&row, |wrap| wrap.row)
            .ok()
            .and_then(|index| self.wraps.get(index))
        else {
            return self.first_on_screen(row);
        };
        wrap.first
            + wrap
                .pieces
                .partition_point(|piece| {
                    piece
                        .get(side)
                        .and_then(Option::as_ref)
                        .is_some_and(|shown| shown.start <= byte)
                })
                .saturating_sub(1)
    }
}

/// Wraps only lines that run past their room. Every other line takes one screen row.
pub fn project(layout: &mut Layout, room: Option<WrapRoom>) {
    layout.wrapped = room;
    let Some(room) = room else {
        layout.wraps = Vec::new();
        return;
    };
    let mut wraps = Vec::new();
    for (range, row) in layout.stored() {
        let width = match &row.body {
            Content::Pair(_) => room.half,
            Content::Code(_) => room.whole,
            Content::Note(_) => continue,
            Content::Context(run) => {
                let paired = layout.presentation.layout == DiffLayout::SideBySide;
                let width = if paired { room.half } else { room.whole };
                for (line, cells) in run.text.widths(run.lines.clone(), width) {
                    if cells > width
                        && let Some(text) = run.text.lines.get(line)
                    {
                        let index = range.start + (line - run.lines.start);
                        let shown = DisplayLine::new(text)
                            .wrap(width)
                            .into_iter()
                            .map(|piece| [Some(piece.clone()), paired.then_some(piece)])
                            .collect();
                        push(&mut wraps, index, shown);
                    }
                }
                continue;
            }
        };
        let sides = row.sides();
        if !sides
            .iter()
            .flatten()
            .any(|cell| display_width(&cell.text) > width)
        {
            continue;
        }
        let wrapped = sides.map(|cell| cell.map(|cell| DisplayLine::new(&cell.text).wrap(width)));
        let count = wrapped.iter().flatten().map(Vec::len).max().unwrap_or(1);
        let pieces = (0..count)
            .map(|piece| {
                wrapped
                    .each_ref()
                    .map(|side| side.as_ref()?.get(piece).cloned())
            })
            .collect();
        push(&mut wraps, range.start, pieces);
    }
    layout.wraps = wraps;
}

fn push(wraps: &mut Vec<Wrapped>, row: usize, pieces: Vec<Pieces>) {
    if pieces.len() > 1 {
        let first = row + wraps.last().map_or(0, Wrapped::extra);
        wraps.push(Wrapped { row, first, pieces });
    }
}

#[cfg(test)]
mod tests {
    use review_core::UnitId;

    use super::super::{Entry, Note, RowKind, StoredCell, StoredPair};
    use super::*;

    fn cell(text: &str) -> StoredCell {
        StoredCell {
            kind: RowKind::Context,
            text: text.to_owned(),
            content_len: text.len(),
            highlights: Vec::new(),
            deleted: Vec::new(),
            unmarked: Vec::new(),
            head: None,
            base: None,
            quiet: false,
            moved: false,
            reviewed: None,
            slot: None,
            source: None,
        }
    }

    fn row(body: Content) -> Entry {
        Entry {
            file: 0,
            unit: "u1-0".parse::<UnitId>().unwrap(),
            hunk: None,
            source: 0,
            body,
        }
    }

    /// The shown text of each screen row, a side at a time.
    fn shown(layout: &Layout) -> Vec<[Option<&str>; 2]> {
        (0..layout.screen_len())
            .map(|index| {
                let row = layout.row_on_screen(index).unwrap();
                [0, 1].map(|side| {
                    let range = row.piece.shown[side].clone()?;
                    row.sides()[side].map(|cell| &cell.text[range])
                })
            })
            .collect()
    }

    /// A long line takes as many screen rows as it needs and a note one; the rows each start
    /// at their first screen row, and without a room every row takes one.
    #[test]
    fn long_lines_take_the_screen_rows_they_need() {
        let mut layout = Layout {
            rows: vec![
                row(Content::Code(cell("one two three"))),
                row(Content::Note(Note::plain(
                    RowKind::Info,
                    "a note".to_owned(),
                ))),
                row(Content::Code(cell(""))),
            ],
            ..Layout::default()
        };
        layout = crate::rows::present(layout, crate::rows::Presentation::default());
        project(&mut layout, Some(WrapRoom { whole: 8, half: 4 }));
        assert_eq!(
            shown(&layout),
            [
                [Some("one two "), None],
                [Some("three"), None],
                [None, None],
                [Some(""), None],
            ]
        );
        assert_eq!(
            (0..=layout.row_count())
                .map(|index| layout.first_on_screen(index))
                .collect::<Vec<_>>(),
            [0, 2, 3, 4]
        );
        project(&mut layout, None);
        assert_eq!(
            (0..=layout.row_count())
                .map(|index| layout.first_on_screen(index))
                .collect::<Vec<_>>(),
            [0, 1, 2, 3]
        );
        assert_eq!(layout.wrapped, None);
    }

    /// A pair takes the screen rows its longer side needs: the shorter side's line shows once,
    /// then its background alone, and a side without a line has none on any of them.
    #[test]
    fn a_pair_wraps_each_side_apart() {
        let mut layout = Layout {
            rows: vec![
                row(Content::Pair(Box::new(StoredPair {
                    left: Some(cell("aaaa bbbb cccc")),
                    right: Some(cell("")),
                }))),
                row(Content::Pair(Box::new(StoredPair {
                    left: None,
                    right: Some(cell("dddd eeee")),
                }))),
            ],
            ..Layout::default()
        };
        layout = crate::rows::present(layout, crate::rows::Presentation::default());
        project(&mut layout, Some(WrapRoom { whole: 20, half: 5 }));
        assert_eq!(
            shown(&layout),
            [
                [Some("aaaa "), Some("")],
                [Some("bbbb "), None],
                [Some("cccc"), None],
                [None, Some("dddd ")],
                [None, Some("eeee")],
            ]
        );
    }
}
