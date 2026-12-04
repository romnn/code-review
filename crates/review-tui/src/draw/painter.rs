//! Writing text into the terminal's cells: every text goes through review-ui's
//! [`DisplayLine`], so nothing from the review (paths, code, titles) ever reaches the terminal
//! as control characters, and every cell gets an opaque foreground and background.
//!
//! Cells are drawn in 24-bit colors, so a translucent layer drawn later, such as an overlay's
//! backdrop, composites over what is under it; [`Painter::finish`] then makes each glyph read
//! on the background it ended up on, as the terminal shows them both, and gives a terminal
//! without 24-bit color its 256.

use std::collections::HashMap;
use std::ops::Range;

use ratatui::buffer::{Buffer, CellWidth as _};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use review_ui::color::{Hsla, Rgba, rgb};
use review_ui::paint::display::DisplayLine;
use review_ui::paint::{Flat, Ink, Layer, Palette, Piece, Run, Styled, Weight, flatten};
use review_ui::text::{Column, SelectedText, Selection};

use crate::color::{Colors, over};

/// How a cell is drawn: opaque colors and the text's style.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Brush {
    /// The text color.
    pub fg: Rgba,
    /// The background.
    pub bg: Rgba,
    /// Whether the text is bold.
    pub bold: bool,
    /// Whether the text is italic.
    pub italic: bool,
    /// The underline's color, when the text is underlined.
    pub underline: Option<Rgba>,
    /// Whether the text is struck through.
    pub crossed: bool,
}

impl Brush {
    /// Text in `fg`, composited over the opaque `bg`.
    #[must_use]
    pub fn new(fg: Hsla, bg: Rgba) -> Self {
        Self {
            fg: over(bg, fg),
            bg,
            bold: false,
            italic: false,
            underline: None,
            crossed: false,
        }
    }

    /// `piece`'s color, weight and slant over the opaque `bg`.
    #[must_use]
    pub fn piece(piece: &Piece, bg: Rgba) -> Self {
        Self {
            bold: piece.weight != Weight::Regular,
            italic: piece.italic,
            ..Self::new(piece.color, bg)
        }
    }

    /// A stretch of a line flattened over its background.
    #[must_use]
    pub fn flat(flat: &Flat) -> Self {
        Self {
            fg: flat.foreground,
            bg: flat.background,
            bold: flat.bold,
            italic: flat.italic,
            underline: flat.underline,
            crossed: flat.strikethrough,
        }
    }
}

/// What the frame last wrote into a cell, where a press finds the text under it and a right
/// click the text the selection painted.
#[derive(Debug, Clone, Default, PartialEq)]
struct Mark {
    /// What it shows.
    holds: Holds,
    /// The column of the row it is on, once it is painted as selected: only text is, never a
    /// blank, padding or a gap between pieces.
    selected: Option<Column>,
}

/// What a cell shows.
#[derive(Debug, Clone, Default, PartialEq)]
enum Holds {
    /// A blank, as a fill or a glyph cut by an edge leaves.
    #[default]
    Blank,
    /// Text of no line a press lands in, such as a label, a number or a clip marker.
    Text,
    /// A glyph of a line of code, by the bytes of the line it shows, which every cell of the
    /// glyph holds once all of it is drawn.
    Glyph(Range<usize>),
}

/// A line of code a frame drew: the text whose bytes its cells hold, and where.
#[derive(Debug, Clone, PartialEq)]
struct CodeLine {
    /// The row.
    y: u16,
    /// The cells it may take.
    cells: Range<u16>,
    /// The text.
    text: String,
}

/// What a frame drew in each cell: the glyphs of code, where a press lands in its text as the
/// frame showed it, and the text it painted as selected, where a right click copies.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Painted {
    /// The cells drawn.
    area: Rect,
    /// What each of them holds, row by row.
    marks: Vec<Mark>,
    /// The lines of code drawn, whose bytes their glyphs hold.
    code: Vec<CodeLine>,
    /// The selection the frame painted.
    selection: Option<Selection>,
}

impl Painted {
    /// What the cell at `at` holds.
    fn mark(&self, at: Position) -> Option<&Mark> {
        self.marks.get(index(self.area, at)?)
    }

    /// Whether the frame drew `text` as the line of code on row `y` in some of the cells
    /// `cells`, so the bytes [`Self::glyph`] gives there are bytes of `text`.
    #[must_use]
    pub fn drew(&self, y: u16, cells: &Range<u16>, text: &str) -> bool {
        self.code.iter().any(|line| {
            line.y == y
                && line.cells.start < cells.end
                && cells.start < line.cells.end
                && line.text == text
        })
    }

    /// The bytes of the line of code whose glyph the cell at `at` shows; `None` on a cell that
    /// shows none whole, as a blank, a gutter, a clip marker or part of a tab.
    #[must_use]
    pub fn glyph(&self, at: Position) -> Option<&Range<usize>> {
        match &self.mark(at)?.holds {
            Holds::Glyph(bytes) => Some(bytes),
            Holds::Blank | Holds::Text => None,
        }
    }

    /// The selection painted at `at`, with the column of the cell's row, where a right click
    /// copies it.
    #[must_use]
    pub fn selected(&self, at: Position) -> Option<SelectedText> {
        Some(SelectedText {
            selection: self.selection?,
            column: self.mark(at)?.selected?,
        })
    }
}

/// Writes into a frame's cells in the terminal's colors.
pub struct Painter<'a> {
    buffer: &'a mut Buffer,
    colors: Colors,
    /// The selection the frame paints, once [`Self::track`] says so.
    selection: Option<Selection>,
    /// What each cell of the buffer holds, row by row.
    marks: Vec<Mark>,
    /// The lines of code written.
    code: Vec<CodeLine>,
    /// The editor's background, against which [`Self::finish`] makes glyphs read, once
    /// [`Self::read_against`] names it.
    editor: Option<Rgba>,
    /// The cells whose colors [`Self::finish`] keeps as drawn, row by row: graphics, such as a
    /// hunk's bar or a swatch, and those a veil dimmed, whose text stays dim.
    kept: Vec<bool>,
}

impl<'a> Painter<'a> {
    /// A painter of `buffer` in `colors`.
    pub fn new(buffer: &'a mut Buffer, colors: Colors) -> Self {
        let cells = usize::from(buffer.area.width) * usize::from(buffer.area.height);
        Self {
            buffer,
            colors,
            selection: None,
            marks: vec![Mark::default(); cells],
            code: Vec::new(),
            editor: None,
            kept: vec![false; cells],
        }
    }

    /// Makes [`Self::finish`] give every glyph that would not read on its background, as the
    /// terminal shows them, a color that does, against the editor's background `editor`.
    pub fn read_against(&mut self, editor: Rgba) {
        self.editor = Some(editor);
    }

    /// Records whether [`Self::finish`] keeps the colors of the cell at `x`, `y` as drawn.
    fn set_kept(&mut self, x: u16, y: u16, kept: bool) {
        if let Some(slot) =
            index(self.buffer.area, Position::new(x, y)).and_then(|index| self.kept.get_mut(index))
        {
            *slot = kept;
        }
    }

    /// Keeps track from here on of the text `selection` paints, which [`Self::finish`] returns.
    pub fn track(&mut self, selection: Selection) {
        self.selection = Some(selection);
    }

    /// What the cell at `x`, `y` holds, within the buffer.
    fn mark_mut(&mut self, x: u16, y: u16) -> Option<&mut Mark> {
        let index = index(self.buffer.area, Position::new(x, y))?;
        self.marks.get_mut(index)
    }

    /// Marks the text written in `area`, on a row in `column`, as painted selected, its blanks
    /// left out.
    pub fn select(&mut self, area: Rect, column: Column) {
        let area = area.intersection(self.buffer.area);
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                if let Some(mark) = self.mark_mut(x, y)
                    && mark.holds != Holds::Blank
                {
                    mark.selected = Some(column);
                }
            }
        }
    }

    /// The terminal's style of `brush`, in 24-bit colors until [`Self::finish`].
    fn style(brush: Brush) -> Style {
        let mut style = Style::default()
            .fg(true_color(brush.fg))
            .bg(true_color(brush.bg));
        let mut modifier = Modifier::empty();
        modifier.set(Modifier::BOLD, brush.bold);
        modifier.set(Modifier::ITALIC, brush.italic);
        modifier.set(Modifier::CROSSED_OUT, brush.crossed);
        if let Some(underline) = brush.underline {
            modifier |= Modifier::UNDERLINED;
            style = style.underline_color(true_color(underline));
        }
        style.add_modifier(modifier)
    }

    /// Lays the translucent `color` over every cell of `area`, its text and its background, as a
    /// window lays a backdrop over what is under it.
    pub fn veil(&mut self, area: Rect, color: Hsla) {
        let area = area.intersection(self.buffer.area);
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                let Some(cell) = self.buffer.cell_mut((x, y)) else {
                    continue;
                };
                cell.fg = composite(cell.fg, color);
                cell.bg = composite(cell.bg, color);
                cell.underline_color = composite(cell.underline_color, color);
                self.set_kept(x, y, true);
            }
        }
    }

    /// Makes the text in `area` read at 3:1 on its background as [`Palette::legible`] does,
    /// such as the files tree's inks on the selection's tint over a band, which they read on
    /// before it was laid.
    pub fn legible(&mut self, area: Rect, palette: &Palette) {
        let area = area.intersection(self.buffer.area);
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                if let Some(cell) = self.buffer.cell_mut((x, y)) {
                    let behind: Hsla = opaque(cell.bg).into();
                    let ink = palette.legible(opaque(cell.fg).into(), behind);
                    cell.fg = true_color(ink.to_rgb());
                }
            }
        }
    }

    /// Lays the translucent `color` over the background of every cell of `area`, behind its
    /// text, as a selection shows.
    pub fn behind(&mut self, area: Rect, color: Hsla) {
        let area = area.intersection(self.buffer.area);
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                if let Some(cell) = self.buffer.cell_mut((x, y)) {
                    cell.bg = composite(cell.bg, color);
                }
            }
        }
    }

    /// The text drawn in the `width` cells from `x` on row `y`, each wide glyph once and each
    /// [mark](Self::mark) as a blank, without the blanks after it.
    #[must_use]
    pub fn text_at(&self, x: u16, y: u16, width: u16) -> String {
        let mut text = String::new();
        let mut at = x;
        while at < x.saturating_add(width) {
            let Some(cell) = self.buffer.cell((at, y)) else {
                break;
            };
            // A cell holding a blank shows a space, but for a mark drawn among text.
            let blank = index(self.buffer.area, Position::new(at, y))
                .and_then(|index| self.marks.get(index))
                .is_some_and(|mark| mark.holds == Holds::Blank);
            text.push_str(if blank { " " } else { cell.symbol() });
            at = at.saturating_add(cell.symbol().cell_width().max(1));
        }
        text.truncate(text.trim_end().len());
        text
    }

    /// Marks the bytes `bytes` of `line`, on a row in `column`, as painted selected, where
    /// [`Self::line`] wrote the line's cells from `skip` on at `x` on row `y`, at most `width`
    /// of them.
    #[expect(
        clippy::too_many_arguments,
        reason = "where the line went, which part of it shows, and what of it is selected, none a concept of its own"
    )]
    pub fn select_line(
        &mut self,
        x: u16,
        y: u16,
        width: u16,
        skip: usize,
        line: &DisplayLine,
        bytes: Range<usize>,
        painted_in: Column,
    ) {
        let cells = line.cells(bytes);
        let start = cells.start.max(skip);
        let end = cells.end.min(skip + usize::from(width));
        if start < end
            && let (Some(from), Ok(cells)) = (column(x, start - skip), u16::try_from(end - start))
        {
            self.select(Rect::new(from, y, cells, 1), painted_in);
        }
    }

    /// Gives every cell the terminal's own colors for its 24-bit ones, once the frame is drawn,
    /// each glyph of text's made to read on the background it ended up on, as the terminal
    /// shows them both, but under a veil; and returns what each cell shows.
    pub fn finish(self) -> Painted {
        let painted = Painted {
            area: self.buffer.area,
            marks: self.marks,
            code: self.code,
            selection: self.selection,
        };
        let (colors, editor) = (self.colors, self.editor);
        let mut texts: HashMap<(Color, Color), (Color, Color)> = HashMap::new();
        let mut shown: HashMap<Color, Color> = HashMap::new();
        let mut terminal = |color: Color| match color {
            Color::Rgb(red, green, blue) => *shown
                .entry(color)
                .or_insert_with(|| colors.of(rgb(u32::from_be_bytes([0, red, green, blue])))),
            other => other,
        };
        for (cell, kept) in self.buffer.content.iter_mut().zip(&self.kept) {
            let text =
                match (cell.fg, cell.bg, editor) {
                    (Color::Rgb(..), Color::Rgb(..), Some(editor))
                        if !kept && !cell.symbol().trim().is_empty() =>
                    {
                        Some(*texts.entry((cell.fg, cell.bg)).or_insert_with(|| {
                            colors.text(opaque(cell.fg), opaque(cell.bg), editor)
                        }))
                    }
                    _ => None,
                };
            (cell.fg, cell.bg) = text.unwrap_or_else(|| (terminal(cell.fg), terminal(cell.bg)));
            cell.underline_color = terminal(cell.underline_color);
        }
        painted
    }

    /// Fills `area` with blanks on `bg`.
    pub fn fill(&mut self, area: Rect, bg: Rgba) {
        let area = area.intersection(self.buffer.area);
        let style = Self::style(Brush {
            fg: bg,
            bg,
            bold: false,
            italic: false,
            underline: None,
            crossed: false,
        });
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                if let Some(cell) = self.buffer.cell_mut((x, y)) {
                    cell.reset();
                    cell.set_symbol(" ").set_style(style);
                }
                self.set_kept(x, y, false);
                if let Some(mark) = self.mark_mut(x, y) {
                    *mark = Mark::default();
                }
            }
        }
    }

    /// Writes one symbol, a cell wide, at `x`, `y`.
    pub fn symbol(&mut self, x: u16, y: u16, symbol: &str, brush: Brush) {
        let style = Self::style(brush);
        if let Some(cell) = self.buffer.cell_mut((x, y)) {
            cell.reset();
            cell.set_symbol(symbol).set_style(style);
        }
        self.set_kept(x, y, false);
        if let Some(mark) = self.mark_mut(x, y) {
            *mark = Mark {
                holds: Holds::Text,
                selected: None,
            };
        }
    }

    /// Writes one graphic symbol, a cell wide, at `x`, `y`, such as a bar, a rule or a swatch,
    /// whose colors [`Self::finish`] keeps as `brush` gives them.
    pub fn graphic(&mut self, x: u16, y: u16, symbol: &str, brush: Brush) {
        self.symbol(x, y, symbol, brush);
        self.set_kept(x, y, true);
    }

    /// Writes a graphic as [`Self::graphic`] does that holds a blank: a mark among a pane's
    /// text, such as the bar at the files tree's row of the shown file, which
    /// [`Self::text_at`] reads as a blank and a selection leaves out.
    pub fn mark(&mut self, x: u16, y: u16, symbol: &str, brush: Brush) {
        self.graphic(x, y, symbol, brush);
        if let Some(mark) = self.mark_mut(x, y) {
            *mark = Mark::default();
        }
    }

    /// Writes `text` from `x` on row `y`, at most `width` cells of it, in `brush`; returns the
    /// cells it took.
    pub fn text(&mut self, x: u16, y: u16, width: u16, text: &str, brush: Brush) -> u16 {
        let line = DisplayLine::new(text);
        self.line(x, y, width, 0, &line, |_| brush)
    }

    /// Writes `piece` from `x` on row `y` over the opaque `bg`, at most `width` cells of it;
    /// returns the cells it took.
    pub fn piece(&mut self, x: u16, y: u16, width: u16, piece: &Piece, bg: Rgba) -> u16 {
        self.text(x, y, width, &piece.text, Brush::piece(piece, bg))
    }

    /// Writes the cells of `line` from its cell `skip` on, at `x` on row `y`, at most `width`
    /// of them, each glyph in the brush `brush` gives its first cell; returns the cells it took.
    ///
    /// A glyph cut by either edge shows as blanks, as a terminal cannot draw part of one.
    pub fn line(
        &mut self,
        x: u16,
        y: u16,
        width: u16,
        skip: usize,
        line: &DisplayLine,
        brush: impl Fn(usize) -> Brush,
    ) -> u16 {
        self.glyphs(x, y, width, skip, line, brush, false)
    }

    /// Writes `line` as [`Self::line`] does; where `lands`, each cell of a glyph drawn whole,
    /// with all of the tab or placeholder it is part of, holds the glyph's bytes of the line,
    /// for a press there to land on.
    #[expect(
        clippy::too_many_arguments,
        reason = "where the line goes, which part of it shows, and how it is drawn, none a concept of its own"
    )]
    fn glyphs(
        &mut self,
        x: u16,
        y: u16,
        width: u16,
        skip: usize,
        line: &DisplayLine,
        brush: impl Fn(usize) -> Brush,
        lands: bool,
    ) -> u16 {
        let end = skip + usize::from(width);
        for glyph in line.glyphs() {
            let start = glyph.cell;
            let stop = start + glyph.cells;
            if stop <= skip {
                continue;
            }
            if start >= end {
                break;
            }
            let style = Self::style(brush(start));
            let whole = start >= skip && stop <= end;
            for part in start.max(skip)..stop.min(end) {
                let Some(column) = column(x, part - skip) else {
                    continue;
                };
                let Some(target) = self.buffer.cell_mut((column, y)) else {
                    continue;
                };
                // A wide glyph's other cells are blanks it covers, as ratatui keeps them, and
                // ratatui's diff skips exactly the cells the glyph's text is wide.
                target.reset();
                if whole && part == start {
                    target.set_symbol(glyph.text);
                }
                target.set_style(style);
                let all = glyph.whole.start >= skip && glyph.whole.end <= end;
                let holds = match (whole, lands && all) {
                    (false, _) => Holds::Blank,
                    (true, false) => Holds::Text,
                    (true, true) => Holds::Glyph(glyph.bytes.clone()),
                };
                self.set_kept(column, y, false);
                if let Some(mark) = self.mark_mut(column, y) {
                    *mark = Mark {
                        holds,
                        selected: None,
                    };
                }
            }
        }
        // The cells taken, within the width.
        let taken = line.width().saturating_sub(skip).min(usize::from(width));
        u16::try_from(taken).unwrap_or(width)
    }

    /// Writes what `draw` draws, moved `skip` cells left: `draw` gets a scratch row `width +
    /// skip` cells wide, filled with `bg`, to draw in from its first cell as if that were its
    /// room, and the `width` cells from `skip` on land at `x` on row `y`.
    ///
    /// A wide glyph cut by either edge shows as blanks, as a terminal cannot draw part of one.
    pub fn shifted(
        &mut self,
        x: u16,
        y: u16,
        width: u16,
        skip: u16,
        bg: Rgba,
        draw: impl FnOnce(&mut Painter<'_>, u16),
    ) {
        let room = width.saturating_add(skip);
        let area = Rect::new(0, 0, room, 1);
        let mut scratch = Buffer::empty(area);
        let mut painter = Painter::new(&mut scratch, self.colors);
        if let Some(selection) = self.selection {
            painter.track(selection);
        }
        painter.fill(area, bg);
        draw(&mut painter, room);
        let marks = painter.marks;
        for offset in 0..width {
            let (Some(from), Some(column)) =
                (scratch.cell((skip + offset, 0)), x.checked_add(offset))
            else {
                continue;
            };
            let Some(target) = self.buffer.cell_mut((column, y)) else {
                continue;
            };
            *target = from.clone();
            let cut = from.cell_width() > width - offset;
            if cut {
                target.set_symbol(" ");
            }
            // The second cell of a wide glyph whose first moved out of view is a blank.
            let continued = offset == 0
                && skip > 0
                && scratch
                    .cell((skip - 1, 0))
                    .is_some_and(|cell| cell.cell_width() > 1);
            let mark = marks
                .get(usize::from(skip + offset))
                .filter(|_| !cut && !continued)
                .cloned()
                .unwrap_or_default();
            self.set_kept(column, y, false);
            if let Some(slot) = self.mark_mut(column, y) {
                *slot = mark;
            }
        }
    }

    /// Writes the cells of `text` from its cell `skip` on, at `x` on row `y`, at most `width` of
    /// them, in `ink` with `layers` of runs over it, flattened as review-ui flattens them;
    /// returns the cells it took.
    #[expect(
        clippy::too_many_arguments,
        reason = "where the text goes, which part of it shows, and how it is inked, none a concept of its own"
    )]
    pub fn layered(
        &mut self,
        x: u16,
        y: u16,
        width: u16,
        skip: usize,
        text: &str,
        layers: &[Layer],
        ink: Ink,
    ) -> u16 {
        self.inked(x, y, width, skip, text, layers, ink, false)
    }

    /// Writes a line of code as [`Self::layered`] does, its cells holding the bytes of `text`
    /// their glyphs show, for a press there to land on.
    #[expect(
        clippy::too_many_arguments,
        reason = "where the code goes, which part of it shows, and how it is inked, none a concept of its own"
    )]
    pub fn code(
        &mut self,
        x: u16,
        y: u16,
        width: u16,
        skip: usize,
        text: &str,
        layers: &[Layer],
        ink: Ink,
    ) -> u16 {
        self.code.push(CodeLine {
            y,
            cells: x..x.saturating_add(width),
            text: text.to_owned(),
        });
        self.inked(x, y, width, skip, text, layers, ink, true)
    }

    /// Writes `text` as [`Self::layered`] does, its glyphs holding their bytes where `lands`.
    #[expect(
        clippy::too_many_arguments,
        reason = "where the text goes, which part of it shows, and how it is inked, none a concept of its own"
    )]
    fn inked(
        &mut self,
        x: u16,
        y: u16,
        width: u16,
        skip: usize,
        text: &str,
        layers: &[Layer],
        ink: Ink,
        lands: bool,
    ) -> u16 {
        let line = DisplayLine::new(text);
        let plain = Brush {
            fg: over(ink.background, ink.foreground),
            bg: ink.background,
            bold: false,
            italic: false,
            underline: None,
            crossed: false,
        };
        // Each cell's brush, from the stretch of the line it shows.
        let mut brushes = vec![plain; line.width()];
        for flat in flatten(text.len(), layers, ink) {
            let brush = Brush::flat(&flat);
            for cell in line.cells(flat.range.clone()) {
                if let Some(slot) = brushes.get_mut(cell) {
                    *slot = brush;
                }
            }
        }
        let brush = |cell: usize| brushes.get(cell).copied().unwrap_or(plain);
        self.glyphs(x, y, width, skip, &line, brush, lands)
    }

    /// Writes `styled` from `x` on row `y`, at most `width` cells of it, in `color` with its runs
    /// over it, on the opaque `bg`, ending in `…` where it is cut; returns the cells it took.
    pub fn styled(
        &mut self,
        x: u16,
        y: u16,
        width: u16,
        styled: &Styled,
        color: Hsla,
        bg: Rgba,
    ) -> u16 {
        let cut = DisplayLine::new(&styled.text).width() > usize::from(width);
        let room = if cut { width.saturating_sub(1) } else { width };
        let ink = Ink {
            foreground: color,
            background: bg,
        };
        let taken = self.layered(
            x,
            y,
            room,
            0,
            &styled.text,
            std::slice::from_ref(&styled.runs),
            ink,
        );
        if cut && width > 0 {
            self.symbol(x + room, y, "…", Brush::new(color, bg));
            return taken + 1;
        }
        taken
    }
}

/// Where the cell at `at` is among the cells of `area`, row by row, when it lies in it.
fn index(area: Rect, at: Position) -> Option<usize> {
    area.contains(at)
        .then(|| usize::from(at.y - area.y) * usize::from(area.width) + usize::from(at.x - area.x))
}

/// The 24-bit `below` with the translucent `color` laid over it; any other color as it is.
fn composite(below: Color, color: Hsla) -> Color {
    match below {
        Color::Rgb(red, green, blue) => {
            let below = rgb(u32::from_be_bytes([0, red, green, blue]));
            true_color(over(below, color))
        }
        other => other,
    }
}

/// The opaque color of a 24-bit terminal color; black for any other.
fn opaque(color: Color) -> Rgba {
    match color {
        Color::Rgb(red, green, blue) => rgb(u32::from_be_bytes([0, red, green, blue])),
        _ => rgb(0),
    }
}

/// The 24-bit color of the opaque `color`.
fn true_color(color: Rgba) -> Color {
    let [red, green, blue] = color.to_bytes();
    Color::Rgb(red, green, blue)
}

/// The part `range` of `styled`, its runs cut to it; `range` lies on character boundaries.
#[must_use]
pub fn slice(styled: &Styled, range: Range<usize>) -> Styled {
    let runs = styled
        .runs
        .iter()
        .filter_map(|run| {
            let start = run.range.start.max(range.start);
            let end = run.range.end.min(range.end);
            (start < end).then(|| Run {
                range: start - range.start..end - range.start,
                style: run.style,
            })
        })
        .collect();
    Styled {
        text: styled.text.get(range).unwrap_or_default().to_owned(),
        runs,
    }
}

/// `text` wrapped at spaces into lines of at most `cells` cells, as the byte ranges of each
/// line; the spaces a line breaks at belong to no line, and a word wider than a line is cut
/// into pieces.
#[must_use]
pub fn wrap(text: &str, cells: u16) -> Vec<Range<usize>> {
    let cells = usize::from(cells.max(1));
    let mut lines = Vec::new();
    // The line being filled: where it starts, where its last word ends, and its width.
    let mut line: Option<(usize, usize, usize)> = None;
    let mut at = 0;
    for word in text.split(' ') {
        let mut start = at;
        let end = at + word.len();
        at = end + 1;
        let mut wide = DisplayLine::new(word).width();
        if let Some((line_start, line_end, filled)) = line {
            if filled + 1 + wide <= cells {
                line = Some((line_start, end, filled + 1 + wide));
                continue;
            }
            lines.push(line_start..line_end);
        }
        // A word wider than a line: whole lines of it, then the rest starts a line.
        while wide > cells {
            let cut = start + fitting(text.get(start..end).unwrap_or_default(), cells);
            lines.push(start..cut);
            start = cut;
            wide = DisplayLine::new(text.get(start..end).unwrap_or_default()).width();
        }
        line = Some((start, end, wide));
    }
    if let Some((start, end, _)) = line {
        lines.push(start..end);
    }
    if lines.is_empty() {
        lines.push(0..0);
    }
    lines
}

/// The bytes of the longest start of `text` that fits `cells`, at least its first glyph.
fn fitting(text: &str, cells: usize) -> usize {
    DisplayLine::new(text).fitting(cells)
}

/// The column `offset` cells right of `x`, when the terminal has one.
fn column(x: u16, offset: usize) -> Option<u16> {
    u16::try_from(offset)
        .ok()
        .and_then(|offset| x.checked_add(offset))
}

/// The cells `text` takes as the terminal shows it.
#[must_use]
pub fn width(text: &str) -> u16 {
    u16::try_from(DisplayLine::new(text).width()).unwrap_or(u16::MAX)
}

/// `text` cut to `cells` with `…` at its end when it is wider.
#[must_use]
pub fn ellipsize_end(text: &str, cells: u16) -> String {
    let shown = DisplayLine::new(text);
    if shown.width() <= usize::from(cells) {
        return shown.text().to_owned();
    }
    let room = usize::from(cells.saturating_sub(1));
    let mut kept: String = shown
        .glyphs()
        .take_while(|glyph| glyph.cell + glyph.cells <= room)
        .map(|glyph| glyph.text)
        .collect();
    if cells > 0 {
        kept.push('…');
    }
    kept
}

/// `text` cut to `cells` with `…` at its start when it is wider, as a path keeps its end.
#[must_use]
pub fn ellipsize_start(text: &str, cells: u16) -> String {
    let shown = DisplayLine::new(text);
    let width = shown.width();
    if width <= usize::from(cells) {
        return shown.text().to_owned();
    }
    let room = usize::from(cells.saturating_sub(1));
    let first = width - room;
    let mut kept = String::new();
    if cells > 0 {
        kept.push('…');
    }
    kept.extend(
        shown
            .glyphs()
            .skip_while(|glyph| glyph.cell < first)
            .map(|glyph| glyph.text),
    );
    kept
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use review_ui::text::{Pane, TextPos};

    use super::*;

    fn white() -> Rgba {
        review_ui::color::rgb(0x00ff_ffff)
    }

    fn black() -> Rgba {
        review_ui::color::rgb(0)
    }

    /// The symbols of row `y` of `buffer`.
    fn row(buffer: &Buffer, y: u16) -> String {
        (0..buffer.area.width)
            .map(|x| buffer.cell((x, y)).map_or("", |cell| cell.symbol()))
            .collect()
    }

    /// Control characters from the review show as visible placeholders and never reach the
    /// terminal as themselves.
    #[test]
    fn text_is_sanitized() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 1));
        let mut painter = Painter::new(&mut buffer, Colors::TrueColor);
        let brush = Brush::new(white().into(), black());
        painter.text(0, 0, 12, "a\u{1b}[31mb\tc", brush);
        assert_eq!(row(&buffer, 0), "a^[[31mb    ");
        assert!((0..12).all(|x| {
            buffer
                .cell((x, 0))
                .is_some_and(|cell| !cell.symbol().contains(char::is_control))
        }));
    }

    /// Wide characters take two cells; one cut by an edge shows blanks, and skipped cells
    /// pan the line.
    #[test]
    fn wide_characters_and_panning() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        let mut painter = Painter::new(&mut buffer, Colors::TrueColor);
        let brush = Brush::new(white().into(), black());
        let line = DisplayLine::new("漢字ab");
        // The first cell of `漢` is skipped, so its second shows blank.
        assert_eq!(painter.line(0, 0, 4, 1, &line, |_| brush), 4);
        assert_eq!(row(&buffer, 0), " 字 a");
        // `字` would end past the third cell, so it shows blank.
        let mut painter = Painter::new(&mut buffer, Colors::TrueColor);
        assert_eq!(painter.line(0, 0, 3, 0, &line, |_| brush), 3);
        assert_eq!(row(&buffer, 0), "漢  a");
    }

    /// Only text a frame writes counts as painted selected: never a fill, nor the second cell
    /// of a wide glyph whose first moved past the left edge, and a later write over a cell, as
    /// a clip marker's, takes its mark away.
    #[test]
    fn only_written_text_paints_selected() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 1));
        let mut painter = Painter::new(&mut buffer, Colors::TrueColor);
        let at = TextPos { row: 0, col: 0 };
        painter.track(Selection::caret(Pane::Diff, Column::Whole, at));
        let brush = Brush::new(white().into(), black());
        painter.shifted(0, 0, 5, 1, black(), |painter, room| {
            painter.text(0, 0, room, "漢ab", brush);
        });
        painter.select(Rect::new(0, 0, 6, 1), Column::Whole);
        painter.symbol(2, 0, "…", brush);
        let frame = painter.finish();
        let cells: Vec<(u16, Column)> = (0..6)
            .filter_map(|x| Some((x, frame.selected(Position::new(x, 0))?.column)))
            .collect();
        assert_eq!(cells, [(1, Column::Whole)]);
    }

    /// A cluster wider than its characters, such as a sign with an emoji presentation
    /// selector, takes the cells ratatui's diff skips for it, so the cell after it is drawn
    /// and a press on it lands on the next character.
    #[test]
    fn clusters_take_the_cells_ratatui_skips() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        let mut painter = Painter::new(&mut buffer, Colors::TrueColor);
        let brush = Brush::new(white().into(), black());
        let line = DisplayLine::new("⚠\u{fe0f}x");
        assert_eq!(painter.line(0, 0, 4, 0, &line, |_| brush), 3);
        assert_eq!(row(&buffer, 0), "⚠\u{fe0f} x ");
        // A terminal that shows the previous frame gets the `x` in the third cell.
        let blank = Buffer::empty(Rect::new(0, 0, 4, 1));
        let updates: Vec<(u16, &str)> = blank
            .diff(&buffer)
            .into_iter()
            .map(|(x, _, cell)| (x, cell.symbol()))
            .collect();
        assert!(updates.contains(&(2, "x")), "{updates:?}");
        assert_eq!(line.byte_at(2), "⚠\u{fe0f}".len());
    }

    /// Every glyph is exactly as wide as ratatui counts its symbol, so ratatui's diff never
    /// skips a cell we drew or leaves one stale.
    #[test]
    fn glyph_widths_match_ratatui() {
        use ratatui::buffer::CellWidth as _;

        for text in [
            "plain\tcode",
            "漢字 😀 é ⚠\u{fe0f} ❤\u{fe0f}\u{200d}🔥 👩\u{200d}💻 🇺🇸 1\u{fe0f}\u{20e3}",
            "isAdmin\u{fe0f} 😀\u{fe0e} ⚠\u{fe0e} 1\u{fe0f} 漢\u{fe0f}",
            "\u{1b}[31m\u{9b}\u{7f}\u{202e}\u{200b}\u{3164}\u{e0041}",
            "\u{301}x\u{301}\u{302} ｶﾞ ﾊﾟ \u{1100}\u{1161}\u{11a8} \u{915}\u{94d}\u{937}",
        ] {
            for glyph in DisplayLine::new(text).glyphs() {
                assert_eq!(
                    usize::from(glyph.text.cell_width()),
                    glyph.cells,
                    "{:?} in {text:?}",
                    glyph.text
                );
            }
        }
    }

    /// A presentation selector outside an emoji, or one that would make an emoji narrower
    /// than terminals draw it, reaches the terminal as its code, never as itself.
    #[test]
    fn stray_selectors_reach_the_terminal_as_codes() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 19, 1));
        let mut painter = Painter::new(&mut buffer, Colors::TrueColor);
        let brush = Brush::new(white().into(), black());
        painter.text(0, 0, 19, "x\u{fe0f}😀\u{fe0e}", brush);
        assert_eq!(row(&buffer, 0), "x<U+FE0F>😀 <U+FE0E>");
        assert!((0..19).all(|x| {
            buffer
                .cell((x, 0))
                .is_some_and(|cell| !cell.symbol().contains(['\u{fe0e}', '\u{fe0f}']))
        }));
    }

    /// A wide character cut by the right edge shows blank, and the combining mark after it
    /// stays with it rather than joining the character before.
    #[test]
    fn a_cut_cluster_keeps_its_marks() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 3, 1));
        let mut painter = Painter::new(&mut buffer, Colors::TrueColor);
        let brush = Brush::new(white().into(), black());
        let line = DisplayLine::new("a漢\u{301}b");
        assert_eq!(painter.line(0, 0, 2, 0, &line, |_| brush), 2);
        assert_eq!(row(&buffer, 0), "a  ");
    }

    /// Text that does not fit is cut with an ellipsis, at the end or, for paths, at the start.
    #[test]
    fn ellipses() {
        assert_eq!(ellipsize_end("src/engine.rs", 8), "src/eng…");
        assert_eq!(ellipsize_end("short", 8), "short");
        assert_eq!(ellipsize_start("src/engine.rs", 8), "…gine.rs");
        assert_eq!(ellipsize_end("wide", 0), "");
    }

    /// The texts of `text`'s wrapped lines.
    fn wrapped(text: &str, cells: u16) -> Vec<&str> {
        wrap(text, cells)
            .into_iter()
            .map(|range| text.get(range).unwrap())
            .collect()
    }

    /// Text wraps at spaces, which belong to no line; a word wider than a line is cut into
    /// pieces, and an empty text is one empty line.
    #[test]
    fn text_wraps_at_spaces() {
        assert_eq!(
            wrapped("the quick brown fox", 9),
            ["the quick", "brown fox"]
        );
        assert_eq!(
            wrapped("a reconciliation", 6),
            ["a", "reconc", "iliati", "on"]
        );
        // A wide character never splits, so a line of its width takes it whole.
        assert_eq!(wrapped("漢字漢", 4), ["漢字", "漢"]);
        assert_eq!(wrapped("", 5), [""]);
    }

    /// A slice of styled text keeps the runs over it, shifted to its start.
    #[test]
    fn slices_keep_their_runs() {
        let bold = review_ui::paint::Style {
            bold: true,
            ..review_ui::paint::Style::default()
        };
        let styled = Styled {
            text: "let value = 1;".to_owned(),
            runs: vec![
                Run {
                    range: 0..3,
                    style: bold,
                },
                Run {
                    range: 4..9,
                    style: bold,
                },
            ],
        };
        let sliced = slice(&styled, 2..6);
        assert_eq!(sliced.text, "t va");
        assert_eq!(
            sliced.runs,
            [
                Run {
                    range: 0..1,
                    style: bold,
                },
                Run {
                    range: 2..4,
                    style: bold,
                },
            ]
        );
    }

    /// Styled text cut by its room ends in an ellipsis within the room, and fitting text does
    /// not.
    #[test]
    fn styled_text_ends_in_an_ellipsis_where_cut() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 1));
        let mut painter = Painter::new(&mut buffer, Colors::TrueColor);
        let styled = |text: &str| Styled {
            text: text.to_owned(),
            runs: Vec::new(),
        };
        assert_eq!(
            painter.styled(0, 0, 6, &styled("src/engine.rs"), white().into(), black()),
            6
        );
        assert_eq!(row(&buffer, 0), "src/e…  ");
        let mut painter = Painter::new(&mut buffer, Colors::TrueColor);
        assert_eq!(
            painter.styled(0, 0, 6, &styled("lib.rs"), white().into(), black()),
            6
        );
        assert_eq!(row(&buffer, 0), "lib.rs  ");
    }

    /// [`Painter::finish`] makes a glyph that would not read on the background it ended up on
    /// read there, as the terminal shows them both, as well as its color does on the editor's
    /// background, counted up to 3:1; away from whatever that background is, a white one under
    /// a dark theme's text too. A glyph that reads, as every one does on the editor's own
    /// background, one under a veil and a graphic keep their colors.
    #[test]
    fn finish_makes_text_read_where_it_ended_up() {
        use review_ui::color::xterm_rgb;
        use review_ui::theme::contrast;
        let editor = rgb(0x0016_1616);
        // Carbonfox's comment, at 3.6:1 on the editor's background.
        let comment: Hsla = rgb(0x006e_6f70).into();
        let changed = rgb(0x0014_471f);
        let fills = [changed, white(), editor];
        for colors in [Colors::TrueColor, Colors::Indexed] {
            let mut buffer = Buffer::empty(Rect::new(0, 0, 5, 1));
            let mut painter = Painter::new(&mut buffer, colors);
            painter.read_against(editor);
            for (x, fill) in (0..).zip(fills) {
                painter.text(x, 0, 1, "a", Brush::new(comment, fill));
            }
            painter.text(3, 0, 1, "v", Brush::new(comment, changed));
            painter.veil(Rect::new(3, 0, 1, 1), Hsla::from(black()).alpha(0.5));
            painter.graphic(4, 0, "▌", Brush::new(comment, changed));
            painter.finish();
            let shown = |color: Color| -> Hsla {
                match color {
                    Color::Rgb(red, green, blue) => rgb(u32::from_be_bytes([0, red, green, blue])),
                    Color::Indexed(index) => xterm_rgb(index),
                    other => panic!("an opaque color, not {other:?}"),
                }
                .into()
            };
            let floor =
                contrast(shown(colors.of(comment.to_rgb())), shown(colors.of(editor))).min(3.0);
            for x in 0..3 {
                let cell = buffer.cell((x, 0)).unwrap();
                let ratio = contrast(shown(cell.fg), shown(cell.bg));
                assert!(
                    ratio >= floor - 0.01,
                    "{colors:?} on {x}: {ratio:.2} < {floor:.2}"
                );
            }
            let on_editor = buffer.cell((2, 0)).unwrap();
            assert_eq!(on_editor.fg, colors.of(comment.to_rgb()), "{colors:?}");
            let veiled = buffer.cell((3, 0)).unwrap();
            assert!(
                contrast(shown(veiled.fg), shown(veiled.bg)) < floor,
                "{colors:?}"
            );
            let graphic = buffer.cell((4, 0)).unwrap();
            assert_eq!(graphic.fg, colors.of(comment.to_rgb()), "{colors:?}");
        }
    }

    /// A veil composites over the text and the background under it, as a backdrop dims a
    /// window, and a terminal without 24-bit color gets the nearest of its 256 once the frame
    /// is done.
    #[test]
    fn veils_composite_and_finish_maps_colors() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        let mut painter = Painter::new(&mut buffer, Colors::Indexed);
        painter.text(0, 0, 2, "ab", Brush::new(white().into(), white()));
        painter.veil(Rect::new(1, 0, 1, 1), Hsla::from(black()).alpha(0.5));
        let cell = |buffer: &Buffer, x: u16| buffer.cell((x, 0)).unwrap().clone();
        assert_eq!(cell(&buffer, 0).bg, Color::Rgb(255, 255, 255));
        let veiled = cell(&buffer, 1);
        assert!(
            matches!(veiled.bg, Color::Rgb(red, green, blue) if red == green && green == blue && (126..=129).contains(&red)),
            "{:?}",
            veiled.bg
        );
        assert_eq!(veiled.fg, veiled.bg);

        Painter::new(&mut buffer, Colors::Indexed).finish();
        assert_eq!(cell(&buffer, 0).bg, Color::Indexed(231));
        assert!(matches!(cell(&buffer, 1).bg, Color::Indexed(232..=255)));
    }
}
