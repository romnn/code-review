//! A line of the diff as it shows on screen. Text and marks borrow their storage even
//! when the line is one of many in a context entry.

use std::ops::Range;

use super::{
    Content, Entry, HeadLine, Layout, Note, ReviewedLine, RowKind, ScreenRow, SourceLine,
    StoredCell,
};
use crate::config::DiffLayout;
use crate::paint::display::display_width;
use review_core::UnitId;

/// A line of code: one row of the unified layout, or one side of a [`Pair`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cell<'a> {
    /// What the line is: removed, added, unchanged, or a line of a nested diff.
    pub kind: RowKind,
    /// The line, without a diff sign, with a line-ending marker after the code.
    pub text: &'a str,
    /// The length of the code in `text`, before any line-ending marker.
    pub content_len: usize,
    /// Byte ranges of `text` that a token diff marks as really changed; on an edited line, the
    /// tokens it inserted.
    pub highlights: &'a [Range<usize>],
    /// On an edited line, the byte ranges of `text` that hold deleted text, which is no line's
    /// code: copying leaves it out, and the line's own bytes follow it.
    pub deleted: &'a [Range<usize>],
    /// On a removed or an added line that keeps code, the byte ranges of `text` that changed
    /// where its marks may show nothing: a whitespace change, and a changed line ending, on its
    /// marker or, where it shows none, the code's last character.
    pub unmarked: &'a [Range<usize>],
    /// For a line of the head file, where it is.
    pub head: Option<HeadLine<&'a str>>,
    /// For a line of the base file, its zero-based line there: a removed line, or the base side
    /// of an unchanged line; for a line of a move's source, its line in the base `source`
    /// names.
    pub base: Option<usize>,
    /// For a line of a formatting-only change, whether to draw it without emphasis.
    pub quiet: bool,
    /// Whether the line is moved code: a moved line at either end of a move, or a line a move
    /// with edits keeps, which draw in the move's color rather than as removed or added.
    pub moved: bool,
    /// For a line of a change as it was reviewed, where it is in the head reviewed then, for
    /// its syntax: it has no line of the current files.
    pub reviewed: Option<ReviewedLine<&'a crate::state::SideKey>>,
    /// For a line of a move's source, where it is in the base file it leaves, which may be
    /// another file than the row's: its syntax when it has no head line, and the file its
    /// `base` counts in.
    pub source: Option<&'a SourceLine>,
}

impl<'a> Cell<'a> {
    /// The code without its line-ending marker, which copying takes.
    #[must_use]
    pub fn code(&self) -> &'a str {
        self.text.get(..self.content_len).unwrap_or(self.text)
    }

    /// How many cells of the monospace grid the line takes.
    #[must_use]
    pub fn width(&self) -> usize {
        display_width(self.text)
    }

    /// The line's own code, without the deleted text an edited line shows.
    #[must_use]
    pub fn own_code(&self) -> String {
        let code = self.code();
        let mut own = String::with_capacity(code.len());
        let mut at = 0;
        for range in self.deleted {
            own.push_str(code.get(at..range.start).unwrap_or_default());
            at = range.end;
        }
        own.push_str(code.get(at..).unwrap_or_default());
        own
    }

    /// Where byte `at` of the line's own code lies in `text`, past the deleted text spliced in
    /// before it: at a splice, a `start` lies after the deleted text and an end before it.
    #[must_use]
    pub fn shown_at(&self, at: usize, start: bool) -> usize {
        let mut moved = 0;
        for range in self.deleted {
            // Where the deleted text stands in the line's own code.
            let stands = range.start - moved;
            if stands < at || (start && stands == at) {
                moved += range.len();
            }
        }
        at + moved
    }
}

/// A base line beside a head line. A missing side is padding. An empty line has a cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair<'a> {
    /// The removed or unchanged line of the base.
    pub left: Option<Cell<'a>>,
    /// The added or unchanged line of the head.
    pub right: Option<Cell<'a>>,
}

/// What a row shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body<'a> {
    /// A line of code across the whole width.
    Code(Cell<'a>),
    /// Two lines of code side by side.
    Pair(Pair<'a>),
    /// One of the tool's own lines, across the whole width.
    Note(&'a Note),
}

/// One display row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row<'a> {
    /// The logical row and the bytes this screen row shows.
    pub piece: ScreenRow,
    /// The file section the row belongs to, by index into [`Layout::files`].
    pub file: usize,
    /// The unit the row belongs to; for a file header, the file's first unit.
    pub unit: UnitId,
    /// The display hunk the row belongs to, by index into [`Layout::hunks`]: set only for a
    /// unit's header and body, never for file headers, gaps, notes or unchanged context, so a
    /// hunk command can never reach a hunk through a row that is not part of it.
    pub hunk: Option<usize>,
    /// The first row of the unified layout this row shows, which stays the same whatever the
    /// presentation.
    pub source: usize,
    /// What the row shows.
    pub body: Body<'a>,
}

impl<'a> Row<'a> {
    /// What the row shows, which decides its color: its cell's kind, [`RowKind::Pair`], or its
    /// note's kind.
    #[must_use]
    pub fn kind(&self) -> RowKind {
        match &self.body {
            Body::Code(cell) => cell.kind,
            Body::Pair(_) => RowKind::Pair,
            Body::Note(note) => note.kind,
        }
    }

    /// Whether the row shows code, which copying and selecting take.
    #[must_use]
    pub fn is_code(&self) -> bool {
        matches!(self.body, Body::Code(_) | Body::Pair(_))
    }

    /// The row's note, when it is one of the tool's own lines.
    #[must_use]
    pub fn note(&self) -> Option<&'a Note> {
        match &self.body {
            Body::Note(note) => Some(note),
            Body::Code(_) | Body::Pair(_) => None,
        }
    }

    /// The row's lines of code in reading order.
    pub fn cells(&self) -> impl Iterator<Item = &Cell<'a>> {
        self.sides().into_iter().flatten()
    }

    /// The row's lines of code by side, as [`ScreenRow::shown`] names them: the line across
    /// the width or a pair's left line, then a pair's right line.
    #[must_use]
    pub fn sides(&self) -> [Option<&Cell<'a>>; 2] {
        match &self.body {
            Body::Code(cell) => [Some(cell), None],
            Body::Pair(pair) => [pair.left.as_ref(), pair.right.as_ref()],
            Body::Note(_) => [None, None],
        }
    }

    /// The row as a unified code row's or a note's text; a pair has none of its own.
    #[must_use]
    pub fn text(&self) -> &'a str {
        match &self.body {
            Body::Code(cell) => cell.text,
            Body::Note(note) => &note.text,
            Body::Pair(_) => "",
        }
    }
}

impl StoredCell {
    pub(super) fn borrow(&self) -> Cell<'_> {
        Cell {
            kind: self.kind,
            text: &self.text,
            content_len: self.content_len,
            highlights: &self.highlights,
            deleted: &self.deleted,
            unmarked: &self.unmarked,
            head: self.head.as_ref().map(|head| HeadLine {
                path: head.path.as_str(),
                line: head.line,
            }),
            base: self.base,
            quiet: self.quiet,
            moved: self.moved,
            reviewed: self.reviewed.as_ref().map(|line| line.at(0)),
            source: self.source.as_ref(),
        }
    }
}

impl ReviewedLine {
    fn at(&self, offset: usize) -> ReviewedLine<&crate::state::SideKey> {
        ReviewedLine {
            unit: self.unit,
            side: &self.side,
            line: self.line + offset,
        }
    }
}

impl Entry {
    pub(crate) fn resolve<'a>(
        &'a self,
        layout: &'a Layout,
        index: usize,
        offset: usize,
    ) -> Option<Row<'a>> {
        let body = match &self.body {
            Content::Note(note) => Body::Note(note),
            Content::Code(cell) => Body::Code(cell.borrow()),
            Content::Pair(pair) => Body::Pair(Pair {
                left: pair.left.as_ref().map(StoredCell::borrow),
                right: pair.right.as_ref().map(StoredCell::borrow),
            }),
            Content::Context(run) => {
                let path = layout.files.get(self.file)?.path.as_str();
                let line = run.lines.start + offset;
                let text = run.text.lines.get(line)?.as_str();
                let cell = Cell {
                    kind: RowKind::Context,
                    text,
                    content_len: text.len(),
                    highlights: &[],
                    deleted: &[],
                    unmarked: &[],
                    head: Some(HeadLine { path, line }),
                    base: run.base.map(|base| base + offset),
                    reviewed: run.reviewed.as_ref().map(|line| line.at(offset)),
                    source: None,
                    quiet: false,
                    moved: false,
                };
                match layout.presentation.layout {
                    DiffLayout::Unified => Body::Code(cell),
                    DiffLayout::SideBySide => Body::Pair(Pair {
                        left: Some(Cell { head: None, ..cell }),
                        right: Some(Cell { base: None, ..cell }),
                    }),
                }
            }
        };
        let shown = match &body {
            Body::Code(cell) => [Some(0..cell.text.len()), None],
            Body::Pair(pair) => [pair.left.as_ref(), pair.right.as_ref()]
                .map(|cell| cell.map(|cell| 0..cell.text.len())),
            Body::Note(_) => [None, None],
        };
        Some(Row {
            piece: ScreenRow { row: index, shown },
            file: self.file,
            unit: self.unit,
            hunk: self.hunk,
            source: layout.unified.get(self.source)? + offset,
            body,
        })
    }
}
