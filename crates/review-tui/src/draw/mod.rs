//! Drawing one frame into ratatui's buffer from review-ui's [`paint`] pieces, which decide
//! what shows and in which colors; here is only where each piece goes on the cell grid: the
//! files, the diff or the file buffer, the bars, and the overlays over them.
//!
//! Rows are written straight into the buffer, only those on screen, with no ratatui widget in
//! between: every cell gets the opaque colors review-gui would show, composited as gpui
//! blends them.
//!
//! [`paint`]: review_ui::paint

use std::ops::Range;
use std::time::Instant;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use review_ui::color::{Hsla, Rgba, rgb};
use review_ui::frame::List;
use review_ui::line_edit::LineEdit;
use review_ui::model::{Clickable, DrawnRow, DrawnText, Mode, Model, Overlay, SheetStep};
use review_ui::paint::Palette;
use review_ui::paint::display::DisplayLine;
use review_ui::text::{Column, Pane, Value};

use review_ui::paint::images::ComparisonPaint;

use crate::color::{Colors, over};
use crate::images::Drawn;
use crate::measure::Panes;

mod bars;
mod buffer;
mod compare;
pub mod diff;
mod files;
mod overview;
pub mod painter;
mod picker;
mod settings;
mod sheet;
mod trust;

pub(crate) use files::fit_cells;

pub use painter::{Brush, Painted, Painter};

/// `color` as the opaque color it shows over black, for the colors that are the bottom layer.
#[must_use]
pub fn opaque(color: Hsla) -> Rgba {
    over(rgb(0), color)
}

/// The first whole row `list` shows: rows are whole cells, so a list scrolled part of a row
/// shows from the row its top is in.
#[must_use]
pub fn first_row(model: &Model, list: List) -> usize {
    review_ui::scroll::whole_rows(
        model
            .list_scroll(list)
            .map_or(0.0, review_ui::frame::ListScroll::offset),
    )
}

/// `percent` of `cells`, rounded down.
#[must_use]
pub fn share(cells: u16, percent: u16) -> u16 {
    u16::try_from(u32::from(cells) * u32::from(percent) / 100).unwrap_or(cells)
}

/// Where the cheat sheet or the overview is scrolled, in rows, which the terminal keeps as
/// review-gui's window keeps its own scroll position of them; drawing them learns how far
/// they can scroll.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SheetScroll {
    /// The rows scrolled past.
    pub offset: u16,
    /// The most rows it can scroll, as last drawn.
    pub max: u16,
    /// The rows that show, as last drawn.
    pub viewport: u16,
}

impl SheetScroll {
    /// Scrolls by `rows`, down when positive, within what it can.
    pub fn scroll_by(&mut self, rows: i32) {
        let offset = i32::from(self.offset).saturating_add(rows);
        self.offset = u16::try_from(offset.clamp(0, i32::from(self.max))).unwrap_or(0);
    }

    /// Scrolls as the model's sheet keys ask.
    pub fn step(&mut self, step: SheetStep) {
        let rows = match step {
            SheetStep::Lines(lines) => lines,
            SheetStep::HalfPages(pages) => {
                pages.saturating_mul(i32::from((self.viewport / 2).max(1)))
            }
        };
        self.scroll_by(rows);
    }
}

/// The cells of screen row `y` that show `whole`, perhaps shortened: a tree row's name or a
/// file's path in the header.
pub struct ValueCells {
    /// The screen row.
    pub y: u16,
    /// The cells, from the first to past the last.
    pub cells: Range<u16>,
    /// The value.
    pub whole: String,
}

/// What a frame draws besides the model: the palette it draws in, the panes it is laid out in,
/// the text field's editor and where a sheet is scrolled.
pub struct Scene<'a> {
    /// The model's look in the terminal's colors.
    pub palette: Palette,
    /// The panes, which learn where the overlay's text is drawn.
    pub panes: &'a mut Panes,
    /// The editor of the field taking typing.
    pub editor: &'a LineEdit,
    /// Where the cheat sheet or the overview is scrolled.
    pub sheet: &'a mut SheetScroll,
    /// What the frame draws that a click acts on, and where, which it fills.
    pub clickables: &'a mut Vec<(Rect, Clickable)>,
    /// What the frame draws in each cell, where a press lands and a right click copies, which
    /// it sets.
    pub painted: &'a mut Painted,
    /// A changed image's comparison, which [`Panes::comparison`] places.
    pub comparison: Option<&'a ComparisonPaint>,
    /// Its images, once they are prepared.
    pub images: Option<Drawn<'a>>,
}

pub struct DrawnFrame {
    pub text: Vec<(Pane, DrawnText)>,
    pub diff: Range<usize>,
    /// How far the frame shows the messages on the status line.
    pub said: u64,
}

/// Draws `model` as `scene` lays it out into `buffer` at `now`, in `colors`, and returns the
/// text drawn in each pane around the lists, row by row, and on the diff's own rows, for the
/// model's selection.
#[tracing::instrument(skip_all)]
pub fn frame(
    buffer: &mut Buffer,
    colors: Colors,
    model: &Model,
    scene: Scene<'_>,
    now: Instant,
) -> DrawnFrame {
    let Scene {
        palette,
        panes,
        editor,
        sheet,
        clickables,
        painted,
        comparison,
        images,
    } = scene;
    let mut painter = Painter::new(buffer, colors);
    painter.read_against(palette.background.to_rgb());
    if let Some(selection) = model.selection() {
        painter.track(selection);
    }
    let background = opaque(palette.background);
    painter.fill(panes.area, background);
    let tree = panes
        .sidebar
        .as_ref()
        .map(|sidebar| files::draw(&mut painter, model, &palette, sidebar))
        .unwrap_or_default();
    if let Some(divider) = panes.divider {
        divider_line(&mut painter, &palette, divider);
    }
    let compared = comparison.zip(panes.comparison);
    let (header, notes, diff) = if model.mode == Mode::Buffer && model.buffer.is_some() {
        let header = buffer::header_row(&mut painter, model, &palette, panes.header);
        buffer::draw(&mut painter, model, &palette, panes);
        (header, DrawnText::default(), 0..0)
    } else {
        let header = diff::file_header(&mut painter, model, &palette, panes.header);
        let (notes, diff) = diff::draw(&mut painter, model, &palette, panes);
        if let Some((shown, placed)) = compared {
            compare::draw(&mut painter, &palette, shown, &placed);
        }
        (header, notes, diff)
    };
    if let Some(find) = panes.find {
        bars::find_bar(&mut painter, model, &palette, find, editor);
    }
    let said = bars::status(
        &mut painter,
        model,
        &palette,
        panes.status,
        panes.main.x,
        now,
    );
    bars::hints(&mut painter, model, &palette, panes.hints);
    let framed = [Pane::Tree, Pane::Files, Pane::Header, Pane::Bars];
    let mut text: Vec<(Pane, DrawnText)> = framed
        .into_iter()
        .map(|pane| {
            let area = panes.around(pane);
            let values = match pane {
                Pane::Tree => tree.as_slice(),
                Pane::Header => header.as_slice(),
                _ => &[],
            };
            around(&mut painter, model, &palette, pane, area, values)
        })
        .chain([(Pane::Diff, notes)])
        .collect();
    clickables.clear();
    panes.overlay = overlay(
        &mut painter,
        model,
        &palette,
        panes,
        editor,
        sheet,
        clickables,
    );
    let area = panes.around(Pane::Overlay);
    text.push(around(
        &mut painter,
        model,
        &palette,
        Pane::Overlay,
        area,
        &[],
    ));
    let said = said.shown(&painter);
    *painted = painter.finish();
    // Over the finished frame, whose colors no longer change, since an image's cells name it
    // by their color; and only while nothing lies over the pane.
    if let (Some((shown, placed)), Some(mut images), None) = (compared, images, model.overlay) {
        compare::images(buffer, shown, &placed, &mut images);
    }
    DrawnFrame { text, diff, said }
}

/// Draws the overlay that is open over the panes, and returns where its text is.
fn overlay(
    painter: &mut Painter<'_>,
    model: &Model,
    palette: &Palette,
    panes: &Panes,
    editor: &LineEdit,
    sheet: &mut SheetScroll,
    clickables: &mut Vec<(Rect, Clickable)>,
) -> Option<Rect> {
    match model.overlay {
        Some(Overlay::Help) => Some(sheet::draw(painter, model, palette, panes.area, sheet)),
        Some(Overlay::Overview) => {
            overview::draw(painter, model, palette, panes.area, sheet);
            Some(panes.area)
        }
        Some(Overlay::Picker) => picker::draw(painter, model, palette, panes, editor, clickables),
        Some(Overlay::Settings) => {
            settings::draw(painter, model, palette, panes, editor, clickables)
        }
        Some(Overlay::Trust) => trust::draw(painter, model, palette, panes.area),
        None => None,
    }
}

/// The text drawn in `pane` in `area`, one of the panes around the lists or the overlay, row
/// by row as read back from the cells and without the blank rows after it, each with the value
/// `values` says its cells show, with its selected text on the selection's color.
fn around(
    painter: &mut Painter<'_>,
    model: &Model,
    palette: &Palette,
    pane: Pane,
    area: Option<Rect>,
    values: &[ValueCells],
) -> (Pane, DrawnText) {
    let Some(area) = area else {
        return (pane, DrawnText::default());
    };
    // The tree's rows count from its first on screen, the other panes' from their top.
    let first = if pane == Pane::Tree {
        first_row(model, List::Tree)
    } else {
        0
    };
    let mut rows: Vec<DrawnRow> = (area.top()..area.bottom())
        .map(|y| {
            let text = painter.text_at(area.x, y, area.width);
            let value = values.iter().find(|value| value.y == y).map(|value| {
                let line = DisplayLine::new(&text);
                let byte = |x: u16| line.byte_at(usize::from(x.saturating_sub(area.x)));
                Value {
                    bytes: byte(value.cells.start)..byte(value.cells.end),
                    whole: value.whole.clone(),
                }
            });
            DrawnRow { text, value }
        })
        .collect();
    while rows.last().is_some_and(|row| row.text.is_empty()) {
        rows.pop();
    }
    if let Some(selection) = model.selection().filter(|selection| selection.pane == pane) {
        for ((row, DrawnRow { text, .. }), y) in (first..).zip(&rows).zip(area.top()..) {
            let Some(bytes) = selection.range_in_row(row, text.len()) else {
                continue;
            };
            let cells = DisplayLine::new(text).cells(bytes);
            let x = area
                .x
                .saturating_add(u16::try_from(cells.start).unwrap_or(u16::MAX));
            let width = u16::try_from(cells.len()).unwrap_or(u16::MAX);
            let cells = Rect::new(x, y, width, 1);
            painter.behind(cells, palette.selection_tint(model));
            painter.select(cells, Column::Whole);
        }
    }
    (pane, DrawnText { first, rows })
}

/// The hairline between the files and the diff.
fn divider_line(painter: &mut Painter<'_>, palette: &Palette, area: Rect) {
    let surface = opaque(palette.surface);
    for y in area.top()..area.bottom() {
        painter.graphic(area.x, y, "│", Brush::new(palette.hairline, surface));
    }
}
