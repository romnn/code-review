//! The bars along the bottom: the `/` bar while it takes typing, the status line with the
//! selected hunk's place, and the review's freshness with the current mode's keys.

use std::time::{Instant, SystemTime};

use ratatui::layout::Rect;
use review_ui::color::Rgba;
use review_ui::line_edit::LineEdit;
use review_ui::model::{Field, Model};
use review_ui::paint::Palette;
use review_ui::paint::bars::{self, BarHint, BarRoom, StatusRoom};
use review_ui::paint::display::{self, DisplayLine};

use super::opaque;
use super::painter::{Brush, Painter, ellipsize_end, width};
use crate::color::over;

/// The cells the sync label keeps before hints make way, as review-gui keeps 30 cells: room for
/// the count of a review of up to 999 revisions as its state is checked, such as
/// `Checking review state  37/100`.
const LABEL_CELLS: u16 = 30;

/// The cells between two hints.
const HINT_GAP: u16 = 2;

/// The messages on the status line, as it was drawn.
pub struct Said {
    /// How far it shows them, as review-ui fits it.
    count: u64,
    /// The cells of the status with them.
    area: Rect,
    /// What those cells read.
    text: String,
}

impl Said {
    /// How far the frame shows them once everything is drawn: not at all when something was
    /// drawn over their cells.
    pub fn shown(&self, painter: &Painter<'_>) -> u64 {
        if painter.text_at(self.area.x, self.area.y, self.area.width) == self.text {
            self.count
        } else {
            0
        }
    }
}

/// The status line, a cell in from column `code`, the code view's left edge, to a cell short of
/// the row's end, as review-ui fits it: the selected hunk's place at the start, under the file's
/// name in the header, then the status, in the error color and on a fading tint after a failure,
/// and the newer revision on the accent.
pub fn status(
    painter: &mut Painter<'_>,
    model: &Model,
    palette: &Palette,
    area: Rect,
    code: u16,
    now: Instant,
) -> Said {
    if area.height == 0 {
        return Said {
            count: 0,
            area,
            text: String::new(),
        };
    }
    let left = code.saturating_add(1).clamp(area.x, area.right());
    let room = StatusRoom {
        budget: f32::from(area.right().saturating_sub(1).saturating_sub(left)),
        gap: f32::from(HINT_GAP),
        notice: 2.0,
    };
    let status = bars::status(model, palette, now, room, display::cells);
    let surface = opaque(palette.surface);
    let bg = over(surface, status.background);
    painter.fill(area, bg);
    let at = |offset: f32| left.saturating_add(cells(offset));
    let to_end = |x: u16| area.right().saturating_sub(x);
    if let Some(place) = &status.place {
        painter.piece(left, area.y, to_end(left), place, bg);
    }
    let start = at(status.text_at);
    let mut x = start;
    for piece in &status.text {
        x += painter.piece(x, area.y, to_end(x), piece, bg);
    }
    if let Some(newer) = &status.newer {
        let x = at(newer.at);
        let text = format!(" {} ", newer.text.text);
        let notice_bg = over(bg, newer.background);
        painter.text(
            x,
            area.y,
            to_end(x),
            &text,
            Brush::piece(&newer.text, notice_bg),
        );
    }
    let width = x - start;
    Said {
        count: status.said,
        area: Rect {
            x: start,
            width,
            ..area
        },
        text: painter.text_at(start, area.y, width),
    }
}

/// The whole cells in `offset`, a place review-ui fitted in cells.
fn cells(offset: f32) -> u16 {
    u16::try_from(review_ui::scroll::whole(offset)).unwrap_or(u16::MAX)
}

/// The version, which revision shows and how fresh it is at the left, then a divider and the
/// hints that fit, in rank order with `? keys` last at the right end.
pub fn hints(painter: &mut Painter<'_>, model: &Model, palette: &Palette, area: Rect) {
    if area.height == 0 {
        return;
    }
    let surface = opaque(palette.surface);
    painter.fill(area, surface);
    // A cell of padding at each end, and the divider with a space on either side.
    let bars::BottomBar { label, hints } = bars::bottom_bar(
        model,
        palette,
        SystemTime::now(),
        BarRoom {
            row: f32::from(area.width.saturating_sub(2)),
            hints: f32::from(area.width.saturating_sub(2 + LABEL_CELLS + 3)),
            divider: 3.0,
            inner_gap: 1.0,
            gap: f32::from(HINT_GAP),
        },
        |text| f32::from(width(text)),
    );
    let right = area.right().saturating_sub(1);
    let hint_width = |hint: &BarHint| width(&hint.keys.text) + 1 + width(&hint.label.text);
    let count = u16::try_from(hints.len()).unwrap_or(u16::MAX);
    let total = hints.iter().map(hint_width).sum::<u16>()
        + HINT_GAP.saturating_mul(count.saturating_sub(1));
    let mut at = right.saturating_sub(total);
    for hint in &hints {
        at += painter.piece(at, area.y, right.saturating_sub(at), &hint.keys, surface) + 1;
        at += painter.piece(at, area.y, right.saturating_sub(at), &hint.label, surface) + HINT_GAP;
    }
    let divider = right.saturating_sub(total + 2);
    let label_end = if hints.is_empty() {
        right
    } else {
        painter.graphic(divider, area.y, "│", Brush::new(palette.hairline, surface));
        divider.saturating_sub(1)
    };
    let mut at = area.x + 1;
    for piece in &label {
        let left = label_end.saturating_sub(at);
        let shown = ellipsize_end(&piece.text, left);
        at += painter.text(at, area.y, left, &shown, Brush::piece(piece, surface));
    }
}

/// The `/` bar: the slash, the field's text with its cursor or its placeholder, and how many
/// files or matches there are.
pub fn find_bar(
    painter: &mut Painter<'_>,
    model: &Model,
    palette: &Palette,
    area: Rect,
    editor: &LineEdit,
) {
    let Some(bar) = bars::find_bar(model, palette) else {
        return;
    };
    let surface = opaque(palette.surface);
    painter.fill(area, surface);
    let right = area.right().saturating_sub(1);
    let count_width = width(&bar.count.text);
    let count_at = right.saturating_sub(count_width);
    painter.piece(count_at, area.y, count_width, &bar.count, surface);
    let x = area.x + 1;
    painter.piece(x, area.y, 1, &bar.slash, surface);
    let field_at = x + 2;
    let room = count_at.saturating_sub(field_at + 2);
    field(
        painter,
        model,
        palette,
        FieldAt {
            field: bar.field,
            x: field_at,
            y: area.y,
            room,
            bg: surface,
        },
        editor,
    );
}

/// Where a text field is drawn.
#[derive(Debug, Clone, Copy)]
pub struct FieldAt {
    /// The field.
    pub field: Field,
    /// Its first cell.
    pub x: u16,
    /// Its row.
    pub y: u16,
    /// The cells it has.
    pub room: u16,
    /// The opaque background it is on.
    pub bg: Rgba,
}

/// The text field `at.field`: its text, or its placeholder while empty, and while it takes
/// typing, the editor's cursor as a block, the text keeping the cursor in its room as a text
/// input scrolls.
pub fn field(
    painter: &mut Painter<'_>,
    model: &Model,
    palette: &Palette,
    at: FieldAt,
    editor: &LineEdit,
) {
    let FieldAt {
        field,
        x,
        y,
        room,
        bg,
    } = at;
    let Some(state) = model
        .fields()
        .into_iter()
        .find(|state| state.field == field)
    else {
        return;
    };
    let (text, cursor) = if state.typing {
        (editor.text(), Some(editor.cursor()))
    } else {
        (state.text.as_str(), None)
    };
    if room == 0 {
        return;
    }
    if text.is_empty() {
        painter.text(x, y, room, state.placeholder, Brush::new(palette.faint, bg));
    }
    let line = DisplayLine::new(text);
    // The cursor: a block over the cells of what it is on, or one cell past the end.
    let cursor_cells = cursor.map(|cursor| {
        let cells = line.cells(cursor..cursor + 1);
        if cells.is_empty() {
            cells.start..cells.start + 1
        } else {
            cells
        }
    });
    // The cursor stays in view: the text moves left once it would pass the field's end.
    let skip = cursor_cells
        .as_ref()
        .map_or(0, |cells| cells.end.saturating_sub(usize::from(room)));
    let text_brush = Brush::new(palette.text, bg);
    let block = Brush::new(palette.background, opaque(palette.text));
    let on_cursor = |cell: usize| {
        cursor_cells
            .as_ref()
            .is_some_and(|cells| cells.contains(&cell))
    };
    if !text.is_empty() {
        painter.line(x, y, room, skip, &line, |cell| {
            if on_cursor(cell) { block } else { text_brush }
        });
    }
    // Past the end, the cursor is a block of its own.
    if let Some(cells) = cursor_cells
        && cells.start >= line.width()
        && let Some(column) = cells
            .start
            .checked_sub(skip)
            .and_then(|column| u16::try_from(column).ok())
            .filter(|&column| column < room)
    {
        painter.text(x + column, y, 1, " ", block);
    }
}
