//! The diff pane: the selected file's header, its rows, and the card of its loading, empty and
//! error states.
//!
//! A code row is review-gui's: the bar along a hunk's left edge (`█` in the selected hunk, `▌`
//! in the others, capped half a row short at the hunk's ends) and the `A` beside it on a row
//! approved automatically, the line number, the sign and the code, on the line's background.
//! Side by side, each half has its own gutter and sign, a `│` divides them, padding is hatched,
//! and the code of every row moves by the model's text offset while gutters and the tool's own
//! rows stay put.
//! The tool's own rows (hunk headers, gaps, notes and moves) sit on their bands without a
//! gutter.

use std::ops::Range;

use ratatui::layout::Rect;
use review_ui::color::{Hsla, Rgba};
use review_ui::frame::List;
use review_ui::model::DrawnRow;
use review_ui::model::DrawnText;
use review_ui::model::Model;
use review_ui::paint::annotation::{self, Annotation, HunkHeader, NotePan, Scope, TAG_GAP_CELLS};
use review_ui::paint::code::{self, At, Bar, Cap, ClipMark, CodeCell, Frame};
use review_ui::paint::display::{self, DisplayLine};
use review_ui::paint::header::{self, FileHeader, Meter, StateCard};
use review_ui::paint::{Ink, Palette, Piece, Room};
use review_ui::rows::{Body, Cell, Pair, Row};
use review_ui::text::{Column, Pane, Value};
use review_ui::theme;

use super::files::meter_bar;
use super::painter::{Brush, Painter, ellipsize_end, ellipsize_start, width, wrap};
use super::{ValueCells, first_row, opaque};
use crate::color::over;
use crate::measure::{DIVIDER, FRAME, GUTTER, Panes, SIGN, halves};

/// The gap between the parts of the file header, in cells.
const HEADER_GAP: u16 = 2;

/// The cells of the rule before a gap's label.
const GAP_LEAD: u16 = 3;

/// The diff's rows under [`file_header`], or the card of a state without rows.
///
/// Returns the text of the tool's own rows for selection and the painted screen rows.
pub fn draw(
    painter: &mut Painter<'_>,
    model: &Model,
    palette: &Palette,
    panes: &Panes,
) -> (DrawnText, Range<usize>) {
    let list = panes.list;
    let background = opaque(palette.background);
    painter.fill(list, background);
    let first = first_row(model, List::Diff).min(model.list_rows(List::Diff));
    let end = (first + usize::from(list.height)).min(model.list_rows(List::Diff));
    let visible = if list.width > 0 {
        first..end
    } else {
        first..first
    };
    let text_offset = text_offset(model);
    let mut drawn = DrawnText::default();
    for (index, y) in visible.clone().zip(list.top()..list.bottom()) {
        let Some(row) = model.rows.row_on_screen(index) else {
            break;
        };
        let at = RowAt {
            index,
            y,
            area: list,
            text_offset,
        };
        let text = draw_row(painter, model, palette, &row, at, background);
        // By row, from the first on screen: a wrapped line's screen rows are one row.
        let line = row.piece.row;
        if drawn.rows.is_empty() {
            drawn.first = line;
        }
        let slot = line.saturating_sub(drawn.first);
        if drawn.rows.len() <= slot {
            drawn.rows.resize(slot + 1, DrawnRow::default());
        }
        if let (Some(text), Some(shown)) = (text, drawn.rows.get_mut(slot)) {
            *shown = text;
        }
    }
    if let Some(card) = header::diff_state(model, palette) {
        state_card(painter, palette, list, &card);
    }
    (drawn, visible)
}

/// How far the diff's code has moved left, in whole cells.
fn text_offset(model: &Model) -> usize {
    review_ui::scroll::whole_rows(model.code_offset())
}

/// Where a diff row is drawn.
#[derive(Debug, Clone, Copy)]
struct RowAt {
    /// The screen row's index among the diff's screen rows.
    index: usize,
    /// The screen row.
    y: u16,
    /// The list's area.
    area: Rect,
    /// How far code moves left, in cells.
    text_offset: usize,
}

/// Diff row `row` at `at`, on the list's `background`; returns the text it draws when it is
/// one of the tool's own rows, with its selected part on the selection's color.
fn draw_row(
    painter: &mut Painter<'_>,
    model: &Model,
    palette: &Palette,
    row: &Row,
    at: RowAt,
    background: Rgba,
) -> Option<DrawnRow> {
    let frame = code::frame(model, at.index, row);
    match &row.body {
        Body::Code(cell) => code_row(painter, model, palette, row, cell, frame, at, background),
        Body::Pair(pair) => pair_row(painter, model, palette, row, pair, frame, at, background),
        Body::Note(note) => {
            let shown = annotation::annotation(model, palette, row, note);
            let pan =
                annotation::note_pan(model, model.geometry().diff_list, f32::from(reach(&shown)));
            annotation_row(painter, palette, &shown, frame, at, pan, background);
            let (x, cells) = text_span(&shown, at, pan)?;
            let text = painter.text_at(x, at.y, cells);
            // Only a selection of this row alone shows on it: one across rows copies the code
            // alone, leaving the tool's own rows out.
            let selected = model.selection().filter(|selection| {
                let (start, end) = selection.ordered();
                selection.pane == Pane::Diff && start.row == end.row
            });
            if let Some(selection) = selected
                && let Some(bytes) = selection.range_in_row(row.piece.row, text.len())
            {
                let cells = DisplayLine::new(&text).cells(bytes);
                let from = x.saturating_add(u16::try_from(cells.start).unwrap_or(u16::MAX));
                let width = u16::try_from(cells.len()).unwrap_or(u16::MAX);
                let cells = Rect::new(from, at.y, width, 1);
                painter.behind(cells, palette.selection_tint(model));
                painter.select(cells, Column::Whole);
            }
            // A file's path in a folder's diff shows nothing else.
            let value = match &shown {
                Annotation::File { path, .. } => Some(Value {
                    bytes: 0..text.len(),
                    whole: path.text.clone(),
                }),
                _ => None,
            };
            return Some(DrawnRow { text, value });
        }
    }
    None
}

/// Where one of the tool's own rows draws its text on a screen row of the list `area`: its
/// first cell and how many cells it may take, without the rules, glyphs and clip marker around
/// it; none for air.
fn text_span(shown: &Annotation, at: RowAt, pan: NotePan) -> Option<(u16, u16)> {
    let area = at.area;
    let right = area.right();
    let code_at = area.x + FRAME + GUTTER + SIGN;
    let (x, end) = match shown {
        Annotation::Spacer => return None,
        Annotation::File { .. } => (area.x + 1, right),
        // Its label, moved left as far as it pans.
        Annotation::Gap { label, indent, .. } => {
            let shift = u16::try_from(review_ui::scroll::whole_rows(pan.shift)).unwrap_or(u16::MAX);
            let x = gap_at(label, *indent, at) + GAP_LEAD + 1;
            let end = x.saturating_add(width(&label.text)).saturating_sub(shift);
            (x.saturating_sub(shift).max(code_at), end.min(right))
        }
        // A header keeps its last cell free.
        Annotation::Header(_) => (code_at, right.saturating_sub(1)),
        Annotation::Note { .. } | Annotation::Line { .. } => (code_at, right),
    };
    let end = if pan.cut { end.saturating_sub(1) } else { end };
    Some((x, end.saturating_sub(x)))
}

/// The first cell of the text that one of the tool's own rows, screen row `screen` of the
/// diff, draws in the list `area`, where a press on it is resolved.
pub fn note_text_at(model: &Model, row: &Row, area: Rect) -> Option<u16> {
    let note = row.note()?;
    let shown = annotation::annotation(model, &Palette::of(model), row, note);
    let pan = annotation::note_pan(model, model.geometry().diff_list, f32::from(reach(&shown)));
    let at = RowAt {
        index: 0,
        y: area.y,
        area,
        text_offset: text_offset(model),
    };
    text_span(&shown, at, pan).map(|(x, _)| x)
}

/// The cell a gap's rule starts at in the row at `at`, `indent` code cells after where code
/// starts as [`annotation::gap_indent`] places it, its lead and `label` left room after it.
fn gap_at(label: &Piece, indent: usize, at: RowAt) -> u16 {
    let code_at = at.area.x + FRAME + GUTTER + SIGN;
    let needed = (GAP_LEAD + 2).saturating_add(width(&label.text));
    let room = at
        .area
        .right()
        .saturating_sub(code_at)
        .saturating_sub(needed);
    let shift = annotation::gap_indent(
        indent,
        review_ui::scroll::rows(at.text_offset),
        f32::from(room),
    );
    code_at.saturating_add(u16::try_from(review_ui::scroll::whole(shift)).unwrap_or(u16::MAX))
}

/// The bar along a hunk's rows at the row's left edge, in its state's color, and the mark
/// beside it, with no bar between hunks.
fn frame_bar(painter: &mut Painter<'_>, palette: &Palette, frame: Frame, x: u16, y: u16, bg: Rgba) {
    if let Some(bar) = frame.bar(palette) {
        painter.graphic(x, y, bar_glyph(bar), Brush::new(bar.color, bg));
    }
    if let Some(mark) = frame.mark(palette) {
        painter.piece(x + 1, y, 1, &mark, bg);
    }
}

/// The glyph of `bar` on one row: the whole cell when heavy and its left half otherwise, each
/// capped end half a row short, so a row's height parts two hunks, and a one-row hunk a short
/// bar of its own, as no block element is short at both ends.
fn bar_glyph(bar: Bar) -> &'static str {
    match (bar.cap, bar.heavy) {
        (Cap::First, true) => "▄",
        (Cap::Inner, true) => "█",
        (Cap::Last, true) => "▀",
        (Cap::Only, true) => "■",
        (Cap::First, false) => "▖",
        (Cap::Inner, false) => "▌",
        (Cap::Last, false) => "▘",
        (Cap::Only, false) => "▮",
    }
}

/// A line of code across the width: the frame bar, the gutter, the sign and the code, on the
/// line's background, or the hunk's band.
#[expect(
    clippy::too_many_arguments,
    reason = "a row's model, colors, data, frame and place, each needed and none a concept of its own"
)]
fn code_row(
    painter: &mut Painter<'_>,
    model: &Model,
    palette: &Palette,
    row: &Row,
    cell: &Cell,
    frame: Frame,
    at: RowAt,
    background: Rgba,
) {
    let parts = code::code_cell(
        model,
        palette,
        At {
            row: at.index,
            line: row,
            column: Column::Whole,
        },
        frame,
        cell,
    );
    // The line's own background replaces the band, as one element's background replaces another.
    let bg = parts
        .background
        .or_else(|| frame.band(palette))
        .map_or(background, |color| over(background, color));
    let area = at.area;
    painter.fill(Rect::new(area.x, at.y, area.width, 1), bg);
    frame_bar(painter, palette, frame, area.x, at.y, bg);
    let lead = area.x + FRAME;
    code_cell(
        painter,
        palette,
        cell,
        &parts,
        CellAt {
            x: lead,
            y: at.y,
            width: area.right().saturating_sub(lead),
            skip: at.text_offset,
            bg,
            column: Column::Whole,
        },
    );
}

/// Where a line of code's gutter, sign and code go.
#[derive(Debug, Clone, Copy)]
struct CellAt {
    /// The gutter's first cell.
    x: u16,
    y: u16,
    /// The cells from the gutter to the end of the code's room.
    width: u16,
    /// How far the code has moved left.
    skip: usize,
    /// The line's opaque background.
    bg: Rgba,
    /// The column the line is in.
    column: Column,
}

/// A line of code's gutter, sign and code at `at`.
fn code_cell(
    painter: &mut Painter<'_>,
    palette: &Palette,
    cell: &Cell,
    parts: &CodeCell,
    at: CellAt,
) {
    let CellAt {
        x,
        y,
        width: room,
        skip,
        bg,
        column,
    } = at;
    let right = x.saturating_add(room);
    // The number ends a cell before the gutter's edge, where the change bar goes; a number too
    // long for that takes the bar's cell too.
    let number = &parts.number;
    let digits = width(&number.text);
    let number_end = if digits < GUTTER {
        x + GUTTER - 1
    } else {
        x + GUTTER
    };
    let number_at = number_end.saturating_sub(digits).max(x);
    painter.piece(
        number_at,
        y,
        number_end.min(right).saturating_sub(number_at),
        number,
        bg,
    );
    if let Some(bar) = parts.bar
        && digits < GUTTER
    {
        painter.graphic(x + GUTTER - 1, y, "▕", Brush::new(bar, bg));
    }
    let sign_at = x + GUTTER;
    if sign_at < right {
        painter.piece(sign_at, y, 1, &parts.sign, bg);
    }
    let text_at = x + GUTTER + SIGN;
    let text_room = right.saturating_sub(text_at);
    if text_room == 0 {
        return;
    }
    let ink = Ink {
        foreground: parts.text_color.unwrap_or(palette.text),
        background: bg,
    };
    let text = cell.text.get(parts.shown.clone()).unwrap_or_default();
    let line = DisplayLine::new(text);
    // The last cell stays free for the right marker where the text runs past its room, and
    // the first for the left one where the code moved past a change, so no glyph is drawn under
    // a marker and a marker never covers part of a wide glyph.
    let cut = line.width() > skip + usize::from(text_room);
    let room = text_room - u16::from(cut);
    let drawn = line.whole(skip..skip + usize::from(room));
    let (cut_left, cut_right) = (0..drawn.start, drawn.end..text.len());
    let clips = parts.changes.clips(
        std::slice::from_ref(&cut_left),
        std::slice::from_ref(&cut_right),
    );
    let lead = u16::from(clips.left.is_some()).min(room);
    let (code_at, room, skip) = (text_at + lead, room - lead, skip + usize::from(lead));
    let taken = painter.code(code_at, y, room, skip, text, &parts.layers, ink);
    for bytes in &parts.selected {
        painter.select_line(code_at, y, room, skip, &line, bytes.clone(), column);
    }
    if let Some(blank) = &parts.blank {
        let blank_at = code_at + taken;
        if blank_at < right && line.width() >= skip {
            painter.piece(blank_at, y, right - blank_at, blank, bg);
        }
    }
    for (marker, at) in [
        (clips.left, text_at),
        (clips.right, text_at + text_room - 1),
    ] {
        if let Some(ClipMark { color, mark }) = marker {
            let brush = Brush::new(color, mark.map_or(bg, |mark| over(bg, mark)));
            painter.symbol(at, y, code::CLIP, brush);
        }
    }
}

/// A side-by-side row: the frame bar, the base half, the divider and the head half.
#[expect(
    clippy::too_many_arguments,
    reason = "a row's model, colors, data, frame and place, each needed and none a concept of its own"
)]
fn pair_row(
    painter: &mut Painter<'_>,
    model: &Model,
    palette: &Palette,
    row: &Row,
    pair: &Pair,
    frame: Frame,
    at: RowAt,
    background: Rgba,
) {
    let area = at.area;
    let row_bg = frame
        .band(palette)
        .map_or(background, |band| over(background, band));
    painter.fill(Rect::new(area.x, at.y, area.width, 1), row_bg);
    frame_bar(painter, palette, frame, area.x, at.y, row_bg);
    let (left, right) = halves(area.width);
    let left_at = area.x + FRAME;
    let divider_at = left_at + left;
    let right_at = divider_at + DIVIDER;
    for (cell, column, x, cells) in [
        (pair.left.as_ref(), Column::Left, left_at, left),
        (pair.right.as_ref(), Column::Right, right_at, right),
    ] {
        let Some(cell) = cell else {
            // A side without a line is hatched, halfway between the hairline and the row, so
            // the hatching recedes behind the code.
            let hatch = "╱".repeat(usize::from(cells));
            let color = theme::mix(palette.hairline, row_bg.into(), 0.5);
            painter.text(x, at.y, cells, &hatch, Brush::new(color, row_bg));
            continue;
        };
        let parts = code::code_cell(
            model,
            palette,
            At {
                row: at.index,
                line: row,
                column,
            },
            frame,
            cell,
        );
        // A half's background lies over the row's band.
        let bg = parts.background.map_or(row_bg, |color| over(row_bg, color));
        painter.fill(Rect::new(x, at.y, cells, 1), bg);
        code_cell(
            painter,
            palette,
            cell,
            &parts,
            CellAt {
                x,
                y: at.y,
                width: cells,
                skip: at.text_offset,
                bg,
                column,
            },
        );
    }
    if divider_at < area.right() {
        painter.graphic(divider_at, at.y, "│", Brush::new(palette.hairline, row_bg));
    }
}

/// One of the tool's own rows: a hunk header, a gap, a note, a move or a description.
///
/// Its text moves with the code as `pan` says, only as far as it runs past its room, so a row
/// that fits never moves and where a hunk is and where a move goes stay in view; the clip
/// marker covers the last cell while some of the text is still cut.
fn annotation_row(
    painter: &mut Painter<'_>,
    palette: &Palette,
    shown: &Annotation,
    frame: Frame,
    at: RowAt,
    pan: NotePan,
    background: Rgba,
) {
    let area = at.area;
    let y = at.y;
    let row = Rect::new(area.x, y, area.width, 1);
    let right = area.right();
    let code_at = area.x + FRAME + GUTTER + SIGN;
    match shown {
        // Air between hunks: nothing, not even the frame bar.
        Annotation::Spacer => {}
        // A file's path, flush with the file header's path above the diff.
        Annotation::File {
            path,
            background: band,
        } => {
            let bg = over(background, *band);
            painter.fill(row, bg);
            painter.piece(area.x + 1, y, right.saturating_sub(area.x + 1), path, bg);
        }
        Annotation::Gap {
            label,
            rule,
            indent,
        } => {
            frame_bar(painter, palette, frame, area.x, y, background);
            let brush = Brush::new(*rule, background);
            let x = gap_at(label, *indent, at);
            let rule_at = NoteAt {
                x,
                y,
                room: right.saturating_sub(x),
                pan,
                bg: background,
            };
            note_text(painter, palette, rule_at, |painter, right| {
                let lead = "─".repeat(usize::from(GAP_LEAD));
                let mut x = painter.text(0, 0, right, &lead, brush);
                x += 1;
                x += painter.piece(x, 0, right.saturating_sub(x), label, background);
                x += 1;
                if x < right {
                    let rest = "─".repeat(usize::from(right - x));
                    painter.text(x, 0, right - x, &rest, brush);
                }
            });
        }
        Annotation::Header(header) => {
            hunk_header(painter, palette, header, frame, row, pan, background);
        }
        Annotation::Note {
            text,
            tag,
            accent,
            background: band,
        } => {
            let bg = over(background, *band);
            painter.fill(row, bg);
            frame_bar(painter, palette, frame, area.x, y, bg);
            painter.graphic(area.x + FRAME + GUTTER, y, "▎", Brush::new(*accent, bg));
            let text_at = NoteAt {
                x: code_at,
                y,
                room: right.saturating_sub(code_at),
                pan,
                bg,
            };
            note_text(painter, palette, text_at, |painter, right| {
                let x = painter.piece(0, 0, right, text, bg);
                if let Some(tag) = tag {
                    painter.piece(x + 1, 0, right.saturating_sub(x + 1), tag, bg);
                }
            });
        }
        Annotation::Line {
            text,
            hint,
            background: band,
        } => {
            let bg = over(background, *band);
            painter.fill(row, bg);
            frame_bar(painter, palette, frame, area.x, y, bg);
            let text_at = NoteAt {
                x: code_at,
                y,
                room: right.saturating_sub(code_at),
                pan,
                bg,
            };
            note_text(painter, palette, text_at, |painter, right| {
                let x = painter.piece(0, 0, right, text, bg);
                if let Some(hint) = hint {
                    painter.piece(x + 2, 0, right.saturating_sub(x + 2), hint, bg);
                }
            });
        }
    }
}

/// The cells one of the tool's own rows draws from where code starts, unmoved, which is what
/// moves it with the code; a hunk header's outer scopes make way first, so they count for
/// nothing, and the cell it keeps free at the right edge counts too.
fn reach(shown: &Annotation) -> u16 {
    match shown {
        Annotation::Spacer | Annotation::File { .. } => 0,
        // Its lead and its label, with a cell either side; its indentation gives way first.
        Annotation::Gap { label, .. } => GAP_LEAD
            .saturating_add(2)
            .saturating_add(width(&label.text)),
        Annotation::Header(header) => header_reach(header),
        Annotation::Note { text, tag, .. } => width(&text.text).saturating_add(
            tag.as_ref()
                .map_or(0, |tag| width(&tag.text).saturating_add(1)),
        ),
        Annotation::Line { text, hint, .. } => width(&text.text).saturating_add(
            hint.as_ref()
                .map_or(0, |hint| width(&hint.text).saturating_add(2)),
        ),
    }
}

/// The cells [`hunk_header`] draws of `header` from where code starts, unmoved, as [`reach`]
/// counts them.
fn header_reach(header: &HunkHeader) -> u16 {
    let inner = header
        .scope
        .as_ref()
        .map_or(0, |scope| width(&scope.inner.text));
    let location = header.location.as_ref().map_or(0, |piece| {
        let before = if header.scope.is_some() {
            TAG_GAP_CELLS
        } else {
            0
        };
        width(&piece.text).saturating_add(before)
    });
    let tag = header.tag.as_ref().map_or(0, |tag| {
        let first = header.scope.is_none() && header.location.is_none();
        let before = if first { 0 } else { TAG_GAP_CELLS };
        width(&tag.text).saturating_add(before)
    });
    inner
        .saturating_add(location)
        .saturating_add(tag)
        .saturating_add(1)
}

/// Where the text of one of the tool's own rows goes, and how it moves with the code.
#[derive(Debug, Clone, Copy)]
struct NoteAt {
    /// Its first cell.
    x: u16,
    y: u16,
    /// The cells it has.
    room: u16,
    /// How far it has moved left, and whether some of it is still cut.
    pan: NotePan,
    /// The row's opaque background.
    bg: Rgba,
}

/// Draws the text `draw` draws (from the first cell of the room it is given) at `at`, moved
/// left with the code as its pan says, with the clip marker over the last cell while some of
/// it is still cut.
fn note_text(
    painter: &mut Painter<'_>,
    palette: &Palette,
    at: NoteAt,
    draw: impl FnOnce(&mut Painter<'_>, u16),
) {
    let NoteAt {
        x,
        y,
        room,
        pan: NotePan { shift, cut },
        bg,
    } = at;
    let shift = u16::try_from(review_ui::scroll::whole_rows(shift)).unwrap_or(u16::MAX);
    // The marker's cell stays free, so it never covers part of a wide glyph.
    let cut = cut && room > 0;
    painter.shifted(x, y, room - u16::from(cut), shift, bg, draw);
    if cut {
        painter.symbol(x + room - 1, y, code::CLIP, Brush::new(palette.dim, bg));
    }
}

/// A hunk's header: its state glyph in the sign column, then its
/// scopes (the outer ones cut first when room runs out) and its lines, as text on the band or
/// as a chip, and its tag last, an italic aside on the band; it moves with the code as `pan`
/// says, as every one of the tool's own rows does.
fn hunk_header(
    painter: &mut Painter<'_>,
    palette: &Palette,
    header: &HunkHeader,
    frame: Frame,
    row: Rect,
    pan: NotePan,
    background: Rgba,
) {
    let HunkHeader {
        background: band,
        glyph,
        scope,
        tag,
        location,
    } = header;
    let bg = over(background, *band);
    let y = row.y;
    painter.fill(row, bg);
    frame_bar(painter, palette, frame, row.x, y, bg);
    painter.piece(row.x + FRAME + GUTTER, y, 1, glyph, bg);
    let x = row.x + FRAME + GUTTER + SIGN;
    let right = row.right().saturating_sub(1);
    // The parts after the scopes, each an aside with its gap before it.
    let location_width = location
        .as_ref()
        .map_or(0, |piece| width(&piece.text) + TAG_GAP_CELLS);
    let tag_width = tag
        .as_ref()
        .map_or(0, |tag| width(&tag.text) + TAG_GAP_CELLS);
    let after = location_width + tag_width;
    // The outer scopes make way first, so what the header needs is the rest.
    let inner_width = scope.as_ref().map_or(0, |scope| width(&scope.inner.text));
    let at = NoteAt {
        x,
        y,
        room: right.saturating_sub(x),
        pan,
        bg,
    };
    note_text(painter, palette, at, |painter, right| {
        let mut x = 0;
        if let Some(Scope { outer, inner }) = scope {
            let room = right.saturating_sub(x);
            if let Some(outer) = outer {
                let outer_room = room.saturating_sub(inner_width + after);
                if outer_room > 0 {
                    let shown = ellipsize_end(&outer.text, outer_room);
                    x += painter.text(x, 0, outer_room, &shown, Brush::piece(outer, bg));
                }
            }
            x += painter.piece(x, 0, right.saturating_sub(x), inner, bg);
        }
        // The location and the tag are asides on the band itself, so the band stays whole.
        if let Some(piece) = location {
            if x > 0 {
                x += TAG_GAP_CELLS;
            }
            if x >= right {
                return;
            }
            x += painter.piece(x, 0, right - x, piece, bg);
        }
        if let Some(tag) = tag {
            if x > 0 {
                x += TAG_GAP_CELLS;
            }
            if x >= right {
                return;
            }
            painter.piece(x, 0, right - x, tag, bg);
        }
    });
}

/// The selected file's header: its change kind, its path with the directory cut first, then
/// its line counts and its progress meter at the right edge when they fit, and on the second
/// row the selected hunk's scopes under the path and its status at the right edge. Returns
/// where the path shows.
pub fn file_header(
    painter: &mut Painter<'_>,
    model: &Model,
    palette: &Palette,
    area: Rect,
) -> Option<ValueCells> {
    if area.height == 0 {
        return None;
    }
    let budget = area.width.saturating_sub(2);
    let file = header::file_header(
        model,
        palette,
        Room {
            budget: f32::from(budget),
            cell: 1.0,
            gap: f32::from(HEADER_GAP),
        },
        1.0,
        0.0,
        display::cells,
    );
    let surface = opaque(palette.surface);
    let x = area.x + 1;
    let y = area.y;
    let Some(file) = file else {
        painter.fill(area, surface);
        let no_file = header::no_file(model);
        painter.text(x, y, budget, no_file, Brush::new(palette.faint, surface));
        return None;
    };
    painter.fill(area, surface);
    let FileHeader {
        kind,
        dir,
        name,
        path: whole,
        context,
        status,
        lines,
        counts,
        meter,
    } = file;
    let right = x + budget;
    // The right edge: the file's length, the counts, then the meter.
    let meter_width = meter
        .as_ref()
        .map_or(0, |meter| 5 + 1 + width(&meter.counts.text));
    let counts_width = counts.as_ref().map_or(0, |[added, removed]| {
        width(&added.text) + HEADER_GAP + width(&removed.text)
    });
    let lines_width = lines.as_ref().map_or(0, |lines| width(&lines.text));
    let parts = [lines_width, counts_width, meter_width];
    let shown = u16::try_from(parts.iter().filter(|&&part| part > 0).count()).unwrap_or(0);
    let tail = parts.iter().sum::<u16>() + shown.saturating_sub(1) * HEADER_GAP;
    let tail_at = right.saturating_sub(tail);
    let mut at = tail_at;
    if let Some(lines) = &lines {
        at += painter.piece(at, y, right - at, lines, surface) + HEADER_GAP;
    }
    if let Some([added, removed]) = &counts {
        at += painter.piece(at, y, right - at, added, surface) + HEADER_GAP;
        at += painter.piece(at, y, right.saturating_sub(at), removed, surface) + HEADER_GAP;
    }
    if let Some(meter) = &meter {
        draw_meter(painter, meter, at, y, right, surface);
    }
    // The left: the kind, the path and the details in what is left.
    let left_end = if tail > 0 {
        tail_at.saturating_sub(HEADER_GAP)
    } else {
        right
    };
    let mut at = x;
    if let Some(kind) = &kind {
        at += painter.piece(at, y, left_end.saturating_sub(at), kind, surface) + HEADER_GAP;
    }
    let room = left_end.saturating_sub(at);
    let name_width = width(&name.text).min(room);
    let dir_room = room - name_width;
    let path_at = at;
    if dir_room > 0 && !dir.text.is_empty() {
        let shown = ellipsize_start(&dir.text, dir_room);
        at += painter.text(at, y, dir_room, &shown, Brush::piece(&dir, surface));
    }
    let shown = ellipsize_end(&name.text, name_width);
    at += painter.text(at, y, name_width, &shown, Brush::piece(&name, surface));
    let cells = path_at..at;
    if area.height > 1 {
        let row = Rect::new(path_at, y + 1, right.saturating_sub(path_at), 1);
        second_row(painter, row, &context, &status, surface);
    }
    Some(ValueCells {
        y: area.y,
        cells,
        whole,
    })
}

/// The file header's second row in `row`, as the model fitted it: the scopes from its start
/// and the status ending at its end.
fn second_row(painter: &mut Painter<'_>, row: Rect, context: &[Piece], status: &[Piece], bg: Rgba) {
    let status_width = status.iter().map(|piece| width(&piece.text)).sum::<u16>();
    let mut draw = |start: u16, pieces: &[Piece]| {
        let mut at = start;
        for piece in pieces {
            at += painter.piece(at, row.y, row.right().saturating_sub(at), piece, bg);
        }
    };
    draw(row.x, context);
    draw(row.right().saturating_sub(status_width).max(row.x), status);
}

/// A reviewed/total meter from `x`: its five-cell bar, then its counts.
fn draw_meter(painter: &mut Painter<'_>, meter: &Meter, x: u16, y: u16, right: u16, bg: Rgba) {
    let Meter { bar, counts } = meter;
    let cells = 5.min(right.saturating_sub(x));
    meter_bar(painter, x, y, cells, bar, bg);
    let at = x + cells + 1;
    painter.piece(at, y, right.saturating_sub(at), counts, bg);
}

/// A card in the middle of `area`: what is going on and more about it, wrapped to the card.
pub fn state_card(painter: &mut Painter<'_>, palette: &Palette, area: Rect, card: &StateCard) {
    let surface = opaque(palette.surface);
    let inner = 64.min(area.width.saturating_sub(8)).max(1);
    let detail = &card.detail.text;
    let lines: Vec<&str> = wrap(detail, inner)
        .into_iter()
        .map(|range| detail.get(range).unwrap_or_default())
        .collect();
    let widest = lines
        .iter()
        .map(|line| width(line))
        .chain([width(&card.title.text)])
        .max()
        .unwrap_or(0)
        .min(inner);
    let card_width = widest + 6;
    let rows = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let card_height = rows.saturating_add(5);
    let x = area.x + area.width.saturating_sub(card_width) / 2;
    let y = area.y + area.height.saturating_sub(card_height) / 2;
    let card_area = Rect::new(x, y, card_width, card_height).intersection(area);
    painter.fill(card_area, surface);
    border(painter, palette.hairline, card_area, surface);
    painter.piece(x + 3, y + 2, widest, &card.title, surface);
    for (line, row) in lines.iter().zip(y + 3..) {
        if row + 1 >= card_area.bottom() {
            break;
        }
        painter.text(
            x + 3,
            row,
            widest,
            line,
            Brush::piece(&card.detail, surface),
        );
    }
}

/// A box around `area` in `color`.
pub fn border(painter: &mut Painter<'_>, color: Hsla, area: Rect, bg: Rgba) {
    if area.width < 2 || area.height < 2 {
        return;
    }
    let brush = Brush::new(color, bg);
    let (left, right) = (area.left(), area.right() - 1);
    let (top, bottom) = (area.top(), area.bottom() - 1);
    for x in left + 1..right {
        painter.graphic(x, top, "─", brush);
        painter.graphic(x, bottom, "─", brush);
    }
    for y in top + 1..bottom {
        painter.graphic(left, y, "│", brush);
        painter.graphic(right, y, "│", brush);
    }
    painter.graphic(left, top, "┌", brush);
    painter.graphic(right, top, "┐", brush);
    painter.graphic(left, bottom, "└", brush);
    painter.graphic(right, bottom, "┘", brush);
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use review_ui::config::Background;
    use review_ui::paint::Piece;
    use review_ui::rows::Badge;

    use super::*;
    use crate::color::Colors;

    /// The symbols of the first row of `buffer`.
    fn row(buffer: &Buffer) -> String {
        (0..buffer.area.width)
            .map(|x| buffer.cell((x, 0)).map_or("", |cell| cell.symbol()))
            .collect()
    }

    /// A hunk's bar shows where the hunk starts and ends, half a row short at a capped end and
    /// a short bar of its own for a one-row hunk, across the whole cell in the selected hunk and
    /// half of it in the others, and `A` stands beside it on a row approved automatically.
    #[test]
    fn the_bar_shows_its_caps_and_the_mark_beside_it() {
        let (themes, _) = review_ui::theme::all(None);
        let Some(theme) = themes.first() else {
            panic!("built-in themes");
        };
        let palette = Palette::new(theme, None, None, Background::Bold);
        let bg = opaque(palette.background);
        let draw = |frame: Frame| {
            let mut buffer = Buffer::empty(Rect::new(0, 0, FRAME, 1));
            let mut painter = Painter::new(&mut buffer, Colors::TrueColor);
            frame_bar(&mut painter, &palette, frame, 0, 0, bg);
            row(&buffer)
        };
        let hunk = |badge, selected, cap| Frame::Hunk {
            badge: Some(badge),
            selected,
            cap,
        };
        let caps = [Cap::First, Cap::Inner, Cap::Last, Cap::Only];
        let open = caps.map(|cap| draw(hunk(Badge::Unreviewed, false, cap)));
        assert_eq!(open, ["▖ ", "▌ ", "▘ ", "▮ "]);
        let selected = caps.map(|cap| draw(hunk(Badge::Unreviewed, true, cap)));
        assert_eq!(selected, ["▄ ", "█ ", "▀ ", "■ "]);
        let auto = caps.map(|cap| draw(hunk(Badge::Auto, false, cap)));
        assert_eq!(auto, ["▖A", "▌A", "▘A", "▮A"]);
        assert_eq!(draw(hunk(Badge::Accepted, false, Cap::Inner)), "▌ ");
        assert_eq!(draw(Frame::Outside), "  ");
    }

    /// A wide glyph that would end in the last cell of a line's room is never drawn under the
    /// clip marker: the marker keeps its cell, the glyph shows as a blank, and the marker stands
    /// on the mark of the change past it.
    #[test]
    fn the_clip_marker_keeps_its_cell_beside_a_wide_glyph() {
        let (themes, _) = review_ui::theme::all(None);
        let Some(theme) = themes.first() else {
            panic!("built-in themes");
        };
        let palette = Palette::new(theme, None, None, Background::Bold);
        let bg = opaque(palette.background);
        // `漢` takes cells 3 and 4, and the change `XY` lies past it.
        let text = "abc漢XY";
        let cell = Cell {
            kind: review_ui::rows::RowKind::Added,
            text,
            content_len: text.len(),
            highlights: std::slice::from_ref(&(6..8)),
            deleted: &[],
            head: None,
            base: None,
            quiet: false,
            moved: false,
            reviewed: None,
            source: None,
        };
        let shown = 0..text.len();
        let mark = palette.mark(palette.background, palette.kind_added);
        let parts = CodeCell {
            number: Piece::new("", palette.faint),
            bar: None,
            sign: Piece::new(" ", palette.faint),
            layers: Vec::new(),
            background: None,
            text_color: None,
            blank: None,
            selected: Vec::new(),
            changes: code::Changes::new(&cell, &shown, || mark, || mark, &palette),
            shown,
        };
        let room = 5;
        let area = Rect::new(0, 0, GUTTER + SIGN + room, 1);
        let mut buffer = Buffer::empty(area);
        let mut painter = Painter::new(&mut buffer, Colors::TrueColor);
        let at = CellAt {
            x: 0,
            y: 0,
            width: area.width,
            skip: 0,
            bg,
            column: Column::Whole,
        };
        code_cell(&mut painter, &palette, &cell, &parts, at);
        let code: String = row(&buffer)
            .chars()
            .skip(usize::from(GUTTER + SIGN))
            .collect();
        assert_eq!(code, "abc …");
        let [red, green, blue] = over(bg, mark).to_bytes();
        let marker = buffer.cell((GUTTER + SIGN + room - 1, 0)).unwrap();
        assert_eq!(marker.bg, ratatui::style::Color::Rgb(red, green, blue));
    }

    /// One of the tool's own rows moves and shows its clip marker exactly as the shared pan
    /// says for the cells it draws: one that just fits never moves or shows the marker however
    /// far the code pans, and one that is cut moves exactly as far as it runs past.
    #[test]
    fn notes_move_and_mark_as_the_shared_pan_says() {
        let (themes, _) = review_ui::theme::all(None);
        let Some(theme) = themes.first() else {
            panic!("built-in themes");
        };
        let palette = Palette::new(theme, None, None, Background::Bold);
        let bg = opaque(palette.band);
        let room = 10;
        let code_at = usize::from(FRAME + GUTTER + SIGN);
        // The row's cells from where code starts, the code having moved `offset` cells left.
        let draw = |shown: &Annotation, offset: f64| {
            let area = Rect::new(0, 0, FRAME + GUTTER + SIGN + room, 1);
            // How far it runs past its room, as the shared geometry gives it for a terminal.
            let overflow = (f64::from(reach(shown)) - f64::from(room)).max(0.0);
            let mut buffer = Buffer::empty(area);
            let mut painter = Painter::new(&mut buffer, Colors::TrueColor);
            let at = RowAt {
                index: 0,
                y: 0,
                area,
                text_offset: 0,
            };
            let pan = NotePan::new(offset, overflow);
            annotation_row(&mut painter, &palette, shown, Frame::Outside, at, pan, bg);
            row(&buffer).chars().skip(code_at).collect::<String>()
        };
        let note = |text: &str, tag: &str| Annotation::Note {
            text: Piece::new(text, palette.text),
            tag: Some(Piece::new(tag, palette.faint)),
            accent: palette.accent,
            background: palette.band,
        };

        // A note that just fits, which its upper bound would count three cells wider.
        let fits = note("abcdef", "xyz");
        assert_eq!(reach(&fits), room);
        assert_eq!(draw(&fits, 0.0), "abcdef xyz");
        assert_eq!(draw(&fits, 3.0), "abcdef xyz");

        // A note two cells too wide: cut and marked, moved part of the way, and moved exactly
        // as far as it runs past however far the code goes.
        let cut = note("abcdefgh", "xyz");
        assert_eq!(draw(&cut, 0.0), "abcdefgh …");
        assert_eq!(draw(&cut, 1.0), "bcdefgh x…");
        assert_eq!(draw(&cut, 5.0), "cdefgh xyz");

        // A hunk header that just fits, the last cell kept free.
        let header = Annotation::Header(HunkHeader {
            background: palette.band,
            glyph: Piece::new("○", palette.faint),
            scope: Some(Scope {
                outer: None,
                inner: Piece::new("fn", palette.text),
            }),
            location: None,
            tag: Some(Piece::new("tag", palette.faint)),
        });
        assert_eq!(reach(&header), room);
        assert_eq!(draw(&header, 3.0), "fn    tag ", "the tag stands apart");
    }

    /// A folded hunk's row is a rule like a gap's that starts at the indentation of the lines
    /// it hides, moves left with the code as it pans, and makes way where its label would not
    /// fit.
    #[test]
    fn a_fold_row_starts_at_its_lines_indentation() {
        let (themes, _) = review_ui::theme::all(None);
        let Some(theme) = themes.first() else {
            panic!("built-in themes");
        };
        let palette = Palette::new(theme, None, None, Background::Bold);
        let bg = opaque(palette.background);
        let code_at = usize::from(FRAME + GUTTER + SIGN);
        // The row's cells from where code starts, with `room` cells for it, the code having
        // moved `offset` cells left.
        let draw = |indent: usize, room: u16, offset: usize| {
            let area = Rect::new(0, 0, FRAME + GUTTER + SIGN + room, 1);
            let mut buffer = Buffer::empty(area);
            let mut painter = Painter::new(&mut buffer, Colors::TrueColor);
            let at = RowAt {
                index: 0,
                y: 0,
                area,
                text_offset: offset,
            };
            let fold = Annotation::Gap {
                label: Piece::new("2 lines", palette.faint),
                rule: palette.hairline,
                indent,
            };
            annotation_row(
                &mut painter,
                &palette,
                &fold,
                Frame::Outside,
                at,
                NotePan::new(0.0, 0.0),
                bg,
            );
            row(&buffer).chars().skip(code_at).collect::<String>()
        };
        assert_eq!(draw(4, 20, 0), "    ─── 2 lines ────");
        assert_eq!(
            draw(4, 20, 3),
            " ─── 2 lines ───────",
            "it moves with the code"
        );
        assert_eq!(
            draw(8, 14, 0),
            "  ─── 2 lines ",
            "it makes way for its label"
        );
    }

    /// A fold row's label too long for its room pans with the code as a note does, cut with the
    /// clip marker until its end shows.
    #[test]
    fn a_fold_rows_long_label_pans_to_its_end() {
        let (themes, _) = review_ui::theme::all(None);
        let Some(theme) = themes.first() else {
            panic!("built-in themes");
        };
        let palette = Palette::new(theme, None, None, Background::Bold);
        let bg = opaque(palette.background);
        let code_at = usize::from(FRAME + GUTTER + SIGN);
        let room = 20;
        let fold = Annotation::Gap {
            label: Piece::new("40 lines → 1 line to review", palette.faint),
            rule: palette.hairline,
            indent: 4,
        };
        let overflow = f64::from(reach(&fold) - room);
        let draw = |offset: usize| {
            let area = Rect::new(0, 0, FRAME + GUTTER + SIGN + room, 1);
            let mut buffer = Buffer::empty(area);
            let mut painter = Painter::new(&mut buffer, Colors::TrueColor);
            let at = RowAt {
                index: 0,
                y: 0,
                area,
                text_offset: offset,
            };
            let pan = NotePan::new(review_ui::scroll::rows(offset), overflow);
            annotation_row(&mut painter, &palette, &fold, Frame::Outside, at, pan, bg);
            let span = text_span(&fold, at, pan).map(|(x, cells)| {
                let x = usize::from(x) - code_at;
                x..x + usize::from(cells)
            });
            (row(&buffer).chars().skip(code_at).collect::<String>(), span)
        };
        assert_eq!(
            draw(0),
            ("─── 40 lines → 1 li…".to_owned(), Some(4..19)),
            "cut at first"
        );
        assert_eq!(
            draw(12),
            (" → 1 line to review ".to_owned(), Some(0..19)),
            "panned to its end"
        );
    }
}
