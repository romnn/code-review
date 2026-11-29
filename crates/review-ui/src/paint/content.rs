//! Text a reviewer may select outside the diff and the buffer, and text cut to the room it has.
//!
//! A piece that shows a tree row's name or a value carries a [`Source`]: the row it is from and
//! the byte of that row's text each of its glyphs starts at.
//! The bytes stay through a folder chain's shortening and an ellipsis, so the pointer anywhere
//! on the piece maps to the whole text's bytes: a drag across an ellipsis takes the text it
//! hides, and an ellipsis alone takes nothing.

use std::ops::Range;

use super::Piece;
use super::display::DisplayLine;
use crate::color::Hsla;
use crate::text::{Pane, Selection};

/// Where an ellipsis cuts text too wide for its room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cut {
    /// At its start, so its end shows, as a path's.
    Start,
    /// In its middle, so both ends show, as a file name keeps its extension.
    Middle,
    /// At its end.
    End,
}

/// Where a glyph of a piece's text shows from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mapped {
    /// Its first byte in the piece's text.
    shown: usize,
    /// Its first cell.
    cell: usize,
    /// The byte of the row's text it starts at; an ellipsis's is the first byte it hides.
    byte: usize,
}

/// Where the text of a piece a reviewer may select comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// The tree or a value.
    pub pane: Pane,
    /// The visible tree row, or 0 for a value.
    pub row: usize,
    /// Every glyph of the piece's text in order, then its end: past its last byte and cell, at
    /// the end of the row's bytes it shows.
    glyphs: Vec<Mapped>,
}

impl Source {
    /// The byte of the row's text at cell `cell` of the piece, for a press: the start of the
    /// glyph drawn there, and past the last glyph, the end of the bytes the piece shows.
    #[must_use]
    pub fn byte_at_cell(&self, cell: usize) -> usize {
        let after = self.glyphs.partition_point(|glyph| glyph.cell <= cell);
        self.mapped(after.saturating_sub(1))
    }

    /// The byte of the row's text at byte `shown` of the piece's text, for a window that maps
    /// the pointer to the text it laid out.
    #[must_use]
    pub fn byte_at_shown(&self, shown: usize) -> usize {
        let after = self.glyphs.partition_point(|glyph| glyph.shown <= shown);
        self.mapped(after.saturating_sub(1))
    }

    /// The byte glyph `index` starts at, or the end of the bytes past the last.
    fn mapped(&self, index: usize) -> usize {
        self.glyphs
            .get(index)
            .or_else(|| self.glyphs.last())
            .map_or(0, |glyph| glyph.byte)
    }

    /// The end of the row's bytes the piece shows.
    fn end(&self) -> usize {
        self.glyphs.last().map_or(0, |glyph| glyph.byte)
    }

    /// The glyphs that show the row's bytes `bytes`: those that start in them, and the one a
    /// start inside what a glyph stands for falls in, such as text an ellipsis hides.
    fn showing(&self, bytes: Range<usize>) -> Range<usize> {
        let byte = |index: usize| {
            self.glyphs
                .get(index)
                .map_or(usize::MAX, |glyph| glyph.byte)
        };
        let glyphs = self.glyphs.get(..self.glyphs.len().saturating_sub(1));
        let glyphs = glyphs.unwrap_or_default();
        let mut first = self
            .glyphs
            .partition_point(|glyph| glyph.byte < bytes.start)
            .min(glyphs.len());
        if first > 0 && byte(first) > bytes.start {
            first -= 1;
        }
        let last = glyphs.partition_point(|glyph| glyph.byte < bytes.end);
        first..last.max(first)
    }

    /// The row's bytes of `selection` this piece shows, when the selection is in its row.
    fn selected(&self, selection: Option<Selection>) -> Option<Range<usize>> {
        let selection = selection.filter(|selection| selection.pane == self.pane)?;
        selection.range_in_row(self.row, self.end())
    }

    /// The cells of the piece that `selection` covers, for drawing it.
    #[must_use]
    pub fn selected_cells(&self, selection: Option<Selection>) -> Option<Range<usize>> {
        let glyphs = self.showing(self.selected(selection)?);
        let cell = |index: usize| self.glyphs.get(index).map_or(0, |glyph| glyph.cell);
        Some(cell(glyphs.start)..cell(glyphs.end))
    }

    /// The bytes of the piece's text that `selection` covers, for styling them in a window.
    #[must_use]
    pub fn selected_shown(&self, selection: Option<Selection>) -> Option<Range<usize>> {
        let glyphs = self.showing(self.selected(selection)?);
        let shown = |index: usize| self.glyphs.get(index).map_or(0, |glyph| glyph.shown);
        Some(shown(glyphs.start)..shown(glyphs.end))
    }
}

/// Bytes `bytes` of a row's text, which a piece a reviewer may select shows.
#[derive(Debug, Clone)]
pub struct Selectable<'a> {
    /// The tree or a value.
    pub pane: Pane,
    /// The visible tree row, or 0 for a value.
    pub row: usize,
    /// The row's whole text: a tree node's name, or a value's text.
    pub text: &'a str,
    /// The bytes the piece shows.
    pub bytes: Range<usize>,
}

/// A glyph as it draws: its bytes of the shown text, its cells and the source byte it starts
/// at, or for an ellipsis the first byte it hides.
#[derive(Debug, Clone)]
struct Drawn {
    shown: Range<usize>,
    cells: usize,
    byte: usize,
}

/// What a fitted or shortened text keeps: a glyph, by index, or an ellipsis.
#[derive(Debug, Clone, Copy)]
enum Kept {
    Glyph(usize),
    Ellipsis(usize),
}

/// Text as it shows, glyph by glyph, with the source byte each starts at.
#[derive(Debug, Clone)]
struct Shown {
    /// The shown text.
    text: String,
    /// Its glyphs, in order.
    glyphs: Vec<Drawn>,
    /// The end of the source bytes the text shows.
    end: usize,
}

impl Shown {
    /// `text` as it shows, its bytes starting at source byte `offset`.
    fn line(text: &str, offset: usize) -> Self {
        let line = DisplayLine::new(text);
        let mut at = 0;
        let glyphs = line
            .glyphs()
            .map(|glyph| {
                let shown = at..at + glyph.text.len();
                at = shown.end;
                Drawn {
                    shown,
                    cells: glyph.cells,
                    byte: offset + glyph.byte,
                }
            })
            .collect();
        Self {
            text: line.text().to_owned(),
            glyphs,
            end: offset + text.len(),
        }
    }

    /// `piece`'s glyphs, with the bytes its source names, or else those of its own text.
    fn of(piece: &Piece) -> Self {
        let Some(source) = &piece.source else {
            return Self::line(&piece.text, 0);
        };
        let glyphs = source
            .glyphs
            .windows(2)
            .filter_map(|pair| {
                let [glyph, next] = pair else {
                    return None;
                };
                Some(Drawn {
                    shown: glyph.shown..next.shown,
                    cells: next.cell - glyph.cell,
                    byte: glyph.byte,
                })
            })
            .collect();
        Self {
            text: piece.text.clone(),
            glyphs,
            end: source.end(),
        }
    }

    /// The cells the text takes.
    fn width(&self) -> usize {
        self.glyphs.iter().map(|glyph| glyph.cells).sum()
    }

    /// The text of only what `kept` keeps, in order.
    fn keep(&self, kept: impl IntoIterator<Item = Kept>) -> Self {
        let mut text = String::new();
        let mut glyphs = Vec::new();
        for kept in kept {
            let (part, cells, byte) = match kept {
                Kept::Glyph(index) => {
                    let Some(glyph) = self.glyphs.get(index) else {
                        continue;
                    };
                    let part = self.text.get(glyph.shown.clone()).unwrap_or_default();
                    (part, glyph.cells, glyph.byte)
                }
                Kept::Ellipsis(byte) => ("…", 1, byte),
            };
            let start = text.len();
            text.push_str(part);
            glyphs.push(Drawn {
                shown: start..text.len(),
                cells,
                byte,
            });
        }
        Self {
            text,
            glyphs,
            end: self.end,
        }
    }

    /// The text cut to `cells` with `…` where `cut` says, keeping whole glyphs, so a wide
    /// glyph that does not fit leaves its cells empty; the middle cut's end takes half the
    /// cells beside the `…`, rounded down, and its start the rest.
    fn fit(&self, cells: usize, cut: Cut) -> Self {
        let width = self.width();
        if width <= cells {
            return self.clone();
        }
        let Some(room) = cells.checked_sub(1) else {
            return self.keep([]);
        };
        let (head, tail) = match cut {
            Cut::Start => (0, room),
            Cut::Middle => (room - room / 2, room / 2),
            Cut::End => (room, 0),
        };
        let mut kept = Vec::new();
        let mut cell = 0;
        // The first byte the ellipsis hides, until the ellipsis is placed before the tail.
        let mut hidden = None;
        for (index, glyph) in self.glyphs.iter().enumerate() {
            if cell + glyph.cells <= head {
                kept.push(Kept::Glyph(index));
            } else if cell >= width - tail {
                if let Some(byte) = hidden.take() {
                    kept.push(Kept::Ellipsis(byte));
                }
                kept.push(Kept::Glyph(index));
            } else {
                hidden.get_or_insert(glyph.byte);
            }
            cell += glyph.cells;
        }
        if let Some(byte) = hidden {
            kept.push(Kept::Ellipsis(byte));
        }
        self.keep(kept)
    }

    /// The text, a path, with its middle folders shortened; see [`super::shorten_middle`].
    fn shortened(&self) -> Self {
        let text = |glyph: &Drawn| self.text.get(glyph.shown.clone()).unwrap_or_default();
        let body = match self.glyphs.split_last() {
            Some((last, rest)) if text(last) == "/" => rest,
            _ => &self.glyphs,
        };
        let last = body.iter().filter(|glyph| text(glyph) == "/").count();
        let mut part = 0;
        let mut position = 0;
        let mut initial = 1;
        let mut kept = Vec::new();
        for (index, glyph) in self.glyphs.iter().enumerate() {
            if text(glyph) == "/" {
                part += 1;
                position = 0;
                kept.push(Kept::Glyph(index));
                continue;
            }
            if position == 0 {
                initial = if text(glyph) == "." { 2 } else { 1 };
            }
            position += 1;
            if part == 0 || part >= last || position <= initial {
                kept.push(Kept::Glyph(index));
            }
        }
        self.keep(kept)
    }

    /// The source of row `row` of `pane` that the text shows.
    fn source(&self, pane: Pane, row: usize) -> Source {
        let mut glyphs = Vec::with_capacity(self.glyphs.len() + 1);
        let mut cell = 0;
        for glyph in &self.glyphs {
            glyphs.push(Mapped {
                shown: glyph.shown.start,
                cell,
                byte: glyph.byte,
            });
            cell += glyph.cells;
        }
        glyphs.push(Mapped {
            shown: self.text.len(),
            cell,
            byte: self.end,
        });
        Source { pane, row, glyphs }
    }

    /// The text as a piece styled as `like`, from `like`'s row when it has a source.
    fn piece(self, like: &Piece) -> Piece {
        let source = like
            .source
            .as_ref()
            .map(|source| Box::new(self.source(source.pane, source.row)));
        Piece {
            text: self.text,
            source,
            color: like.color,
            weight: like.weight,
            italic: like.italic,
        }
    }
}

impl Piece {
    /// The bytes `origin` names, in `color`, as a piece a reviewer may select.
    #[must_use]
    pub fn selectable(origin: Selectable<'_>, color: Hsla) -> Self {
        let Selectable {
            pane,
            row,
            text,
            bytes,
        } = origin;
        let glyphs = Shown::line(text.get(bytes.clone()).unwrap_or_default(), bytes.start);
        Self {
            source: Some(Box::new(glyphs.source(pane, row))),
            ..Self::new(glyphs.text, color)
        }
    }

    /// The piece cut to `cells` with `…` where `cut` says, when it is wider.
    #[must_use]
    pub fn fit(&self, cells: usize, cut: Cut) -> Self {
        Shown::of(self).fit(cells, cut).piece(self)
    }

    /// The piece, a path, with its middle folders shortened to their first letters; see
    /// [`super::shorten_middle`].
    #[must_use]
    pub fn shortened(&self) -> Self {
        Shown::of(self).shortened().piece(self)
    }
}

/// `text` as it shows, cut to `cells` with `…` where `cut` says when it is wider.
#[must_use]
pub fn ellipsize(text: &str, cells: usize, cut: Cut) -> String {
    Shown::line(text, 0).fit(cells, cut).text
}

/// `path` as it shows, with its middle folders shortened; see [`super::shorten_middle`].
pub(super) fn shorten(path: &str) -> String {
    Shown::line(path, 0).shortened().text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::rgb;
    use crate::text::{Column, TextPos};

    fn name(text: &str) -> Piece {
        Piece::selectable(
            Selectable {
                pane: Pane::Tree,
                row: 0,
                text,
                bytes: 0..text.len(),
            },
            rgb(0).into(),
        )
    }

    /// A name too wide for its room keeps its start and its end around a `…`, the end taking
    /// the smaller half; one that fits shows whole, and no room shows nothing.
    #[test]
    fn long_names_are_cut_in_the_middle() {
        let middle = |text, cells| ellipsize(text, cells, Cut::Middle);
        assert_eq!(
            middle("InvoiceRepositoryImplementation.java", 22),
            "InvoiceRepo…ation.java"
        );
        assert_eq!(middle("lib.rs", 6), "lib.rs");
        assert_eq!(middle("lib.rs", 5), "li…rs");
        assert_eq!(middle("lib.rs", 1), "…");
        assert_eq!(middle("lib.rs", 0), "");
        // A wide glyph that would straddle the cut leaves its cells empty: `漢` takes the
        // third and fourth cells, past the head's two.
        assert_eq!(middle("ab漢字cd.rs", 6), "ab…rs");
        // Control characters count as the caret notation they show as.
        assert_eq!(middle("a\u{1b}bcdefgh", 6), "a^[…gh");
        assert_eq!(ellipsize("lib.rs", 4, Cut::Start), "….rs");
        assert_eq!(ellipsize("lib.rs", 4, Cut::End), "lib…");
    }

    /// A cut name maps every cell back to the whole name's bytes: the ellipsis to the first
    /// byte it hides, so a drag from before it to after it spans the hidden text, and a cell
    /// past the end to the name's end.
    #[test]
    fn a_cut_name_maps_cells_to_the_whole_names_bytes() {
        let text = "naïve-résumé.rs";
        let piece = name(text).fit(8, Cut::Middle);
        assert_eq!(piece.text, "naïv….rs");
        let source = piece.source.as_ref().unwrap();
        assert_eq!(source.byte_at_cell(3), 4);
        // The ellipsis hides `e-résumé`, from byte 5 on.
        assert_eq!(source.byte_at_cell(4), 5);
        assert_eq!(&text[source.byte_at_cell(5)..], ".rs");
        assert_eq!(source.byte_at_cell(8), text.len());
        assert_eq!(source.byte_at_shown(piece.text.len()), text.len());
        // A selection of the hidden text lights the ellipsis alone.
        let selection = Selection {
            pane: Pane::Tree,
            column: Column::Whole,
            anchor: TextPos { row: 0, col: 6 },
            head: TextPos { row: 0, col: 8 },
        };
        assert_eq!(source.selected_cells(Some(selection)), Some(4..5));
    }

    /// A shortened chain keeps each middle folder's initial at its own byte, so a press on
    /// `p` lands at `providers`.
    #[test]
    fn a_shortened_chain_maps_initials_to_their_folders() {
        let text = "airtype-oauth/src/providers/europace";
        let piece = name(text).shortened();
        assert_eq!(piece.text, "airtype-oauth/s/p/europace");
        let source = piece.source.as_ref().unwrap();
        assert_eq!(&text[source.byte_at_cell(16)..], "providers/europace");
        assert_eq!(&text[source.byte_at_cell(18)..], "europace");
    }
}
