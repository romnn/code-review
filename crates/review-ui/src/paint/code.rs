//! Lines of code: their styled runs (syntax colors, emphasized tokens, find matches, the
//! selection and the cursor), how the diff style inks them, their gutters, and the bar along a
//! hunk's rows.

use std::ops::Range;
use std::sync::Arc;

use super::palette::HunkTone;
use super::{Layer, Palette, Piece, Run, Style, merge};
use crate::color::Hsla;
use crate::config::Background;
use crate::find::Match;
use crate::model::buffer::Marker;
use crate::model::{Mode, Model};
use crate::rows::{Cell, FullText, RowKind};
use crate::syntax::{SideSyntax, Span, Tone};
use crate::text::{Column, Pane, Selection, TextPos};
use crate::theme::{self, Theme};

/// Where a diff row is relative to the hunks, for its band and the bar along its left edge,
/// alike in either view, so the code reads as one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frame {
    /// Outside every hunk's rows: no band and no bar.
    Outside,
    /// In a hunk's rows: every hunk has a bar in its tone's color, the selected one's wider,
    /// so whether code still needs the reviewer shows whatever its lines look like.
    Hunk {
        /// What the hunk asks of the reviewer.
        tone: HunkTone,
        /// Whether it is the selected hunk.
        selected: bool,
    },
}

impl Frame {
    /// The bar along the row's left edge, in the hunk's tone's color, one color for a tone
    /// whether the hunk is selected or not, its width saying which; none outside the hunks.
    #[must_use]
    pub fn bar(self, palette: &Palette) -> Option<Hsla> {
        match self {
            Self::Outside => None,
            Self::Hunk { tone, .. } => Some(palette.hunk_solid(tone)),
        }
    }

    /// The band behind a hunk's rows; a changed line's own background covers it.
    ///
    /// Only approved hunks have one, since their code has lost its diff colors: what the
    /// reviewer approved stands apart from the code around it, the selected one a step
    /// brighter, and everything else is as plain as the file's code, the bars marking the
    /// hunks.
    #[must_use]
    pub fn band(self, palette: &Palette) -> Option<Hsla> {
        match self {
            Self::Hunk {
                tone: HunkTone::Approved,
                selected,
            } => Some(if selected {
                palette.selected_band
            } else {
                palette.band
            }),
            _ => None,
        }
    }

    /// Whether the row is in the selected hunk.
    #[must_use]
    pub fn selected(self) -> bool {
        matches!(self, Self::Hunk { selected: true, .. })
    }

    /// How much of the frame's width the bar takes: all of it in the selected hunk, and a
    /// sliver in the others, so the selected hunk shows at a glance.
    #[must_use]
    pub fn bar_share(self) -> f32 {
        if self.selected() { 1.0 } else { THIN_BAR_SHARE }
    }
}

/// The share of the frame's width the bar of a hunk that is not selected takes.
const THIN_BAR_SHARE: f32 = 0.67;

/// Where diff row `index` is relative to the hunks: in the selected one only while the diff
/// has the keys.
#[must_use]
pub fn frame(model: &Model, index: usize) -> Frame {
    let selected = (model.mode == Mode::Diff).then_some(model.hunk);
    match hunk_at(model, index) {
        Some(hunk) => Frame::Hunk {
            tone: hunk_tone(model, hunk),
            selected: Some(hunk) == selected,
        },
        None => Frame::Outside,
    }
}

/// The tone of hunk `hunk`, from its units' review states and the marks still saving.
#[must_use]
pub fn hunk_tone(model: &Model, hunk: usize) -> HunkTone {
    HunkTone::of(model.hunk_badge(hunk).as_slice())
}

/// The hunk that diff row `index` belongs to for its band and bar: from the hunk's first row
/// through its last, its changed lines and, while it is folded, its header.
fn hunk_at(model: &Model, index: usize) -> Option<usize> {
    // Hunks are in row order, so the one that may hold the row is the last starting at or
    // before it.
    let hunk = model
        .hunk_rows
        .partition_point(|rows| rows.start <= index)
        .checked_sub(1)?;
    model.hunk_rows.get(hunk)?.contains(&index).then_some(hunk)
}

/// A hunk marked on the diff's scrollbar track, its rows as shares of the diff's from the top.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RulerMark {
    /// Where the hunk's first row is, from 0 at the top to 1 at the bottom.
    pub start: f32,
    /// Where its rows end.
    pub end: f32,
    /// Its tone's solid color.
    pub color: Hsla,
}

/// The hunks marked on the diff's scrollbar track: each one that still needs the reviewer, and
/// each flagged one, in its tone's color, so what is left of a long diff shows without
/// scrolling to it.
#[must_use]
pub fn ruler(model: &Model, palette: &Palette) -> Vec<RulerMark> {
    // The track spans the blank rows past the diff's end too, as the scrollbar's thumb does.
    let rows = crate::scroll::float(model.scroll_rows(crate::frame::List::Diff));
    if rows == 0.0 {
        return Vec::new();
    }
    model
        .hunk_rows
        .iter()
        .enumerate()
        .filter_map(|(hunk, range)| {
            let tone = hunk_tone(model, hunk);
            (tone != HunkTone::Approved).then(|| RulerMark {
                start: crate::scroll::float(range.start) / rows,
                end: crate::scroll::float(range.end) / rows,
                color: palette.hunk_solid(tone),
            })
        })
        .collect()
}

/// Where a line of code is drawn: its screen row, its file section and its column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct At {
    /// The screen row, by index into [`crate::rows::Layout::screen`].
    pub row: usize,
    /// The file section, by index into the layout's files.
    pub file: usize,
    /// The column: the whole width, or a half of a side-by-side row.
    pub column: Column,
}

/// A line of code as the diff draws it: its gutter, its sign and its text's runs on the line's
/// colors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeCell {
    /// The line's number in its file, `┆` for a nested line across the width, or empty.
    pub number: Piece,
    /// The change bar along the gutter's edge, in a style with one.
    pub bar: Option<Hsla>,
    /// `−`, `+` or a blank.
    pub sign: Piece,
    /// The runs over the text, bottom first: syntax colors, find matches, the selection and
    /// emphasized tokens; [`merge`](super::merge) flattens them.
    pub layers: Vec<Layer>,
    /// The line's background, for a changed line in a style with line backgrounds.
    pub background: Option<Hsla>,
    /// The text color, for a changed line in a style without syntax colors.
    pub text_color: Option<Hsla>,
    /// The quiet `⏎` that stands for a blank changed line, so it never reads as an empty bar.
    pub blank: Option<Piece>,
    /// The bytes of the line's text the screen row shows, which [`Self::layers`] cover from
    /// their start: all of it, a piece of a wrapped line, or nothing on a side whose line ended
    /// on an earlier screen row.
    pub shown: Range<usize>,
    /// The bytes painted as selected, as [`Self::layers`] count them, where a right click
    /// copies the selection.
    pub selected: Vec<Range<usize>>,
    /// The changes the screen row shows, which decide its clip markers.
    pub changes: Changes,
}

/// The changes a screen row shows of its line, by the diff rather than by how they are
/// painted, and the marks a clip marker that hides them stands on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changes {
    /// The changed words, or on an edited line the tokens it inserted, by bytes of the shown
    /// text.
    words: Vec<Range<usize>>,
    /// An edited line's deleted text, likewise.
    deleted: Vec<Range<usize>>,
    /// The mark of a changed word, while the row shows one.
    word_mark: Option<Hsla>,
    /// The mark of deleted text, while the row shows some.
    deleted_mark: Option<Hsla>,
    /// The color of `…` on a mark.
    ink: Hsla,
    /// The color of the quiet `…`.
    quiet: Hsla,
}

/// The clip markers over a line of code cut off at its room's edges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Clips {
    /// Over the first cell, while text cut off on the left holds a change.
    pub left: Option<ClipMark>,
    /// Over the last cell, while text is cut off on the right.
    pub right: Option<ClipMark>,
}

/// A clip marker, [`CLIP`] over a cell at the edge of a cut line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipMark {
    /// The color of the `…`.
    pub color: Hsla,
    /// The mark of the changed text it hides, which it stands on in place of the line's
    /// background; `None` when it hides only unchanged text.
    pub mark: Option<Hsla>,
}

impl ClipMark {
    /// The quiet marker of a cut that hides only unchanged text.
    #[must_use]
    pub fn quiet(palette: &Palette) -> Self {
        Self {
            color: palette.dim,
            mark: None,
        }
    }
}

impl Changes {
    /// The changes of `cell` within its bytes `shown`, the changed words on the mark
    /// `word_mark` gives and deleted text on `deleted_mark`'s, each asked only when the row
    /// shows such text, with markers in `palette`'s colors.
    #[must_use]
    pub fn new(
        cell: &Cell,
        shown: &Range<usize>,
        word_mark: impl FnOnce() -> Hsla,
        deleted_mark: impl FnOnce() -> Hsla,
        palette: &Palette,
    ) -> Self {
        let within = |ranges: &[Range<usize>]| -> Vec<Range<usize>> {
            overlapping(ranges, shown, Range::clone)
                .iter()
                .map(|range| {
                    range.start.max(shown.start) - shown.start
                        ..range.end.min(shown.end) - shown.start
                })
                .collect()
        };
        let (words, deleted) = (within(&cell.highlights), within(&cell.deleted));
        Self {
            word_mark: (!words.is_empty()).then(word_mark),
            deleted_mark: (!deleted.is_empty()).then(deleted_mark),
            words,
            deleted,
            ink: palette.text,
            quiet: palette.dim,
        }
    }

    /// The clip markers of the row when a front end cut off the bytes `left` of its shown
    /// text past the left edge and `right` past the right one, having kept the last cell free
    /// for the right marker where it cut any; each a list of ranges, as shaping can show text
    /// in another order than its bytes'.
    ///
    /// Text cut off on the right is marked there, and text cut off on the left is marked there
    /// when it holds a change, since panning moves every line alike. A marker that hides a
    /// change stands on the mark of the change nearest to it, so a cut never hides a change
    /// without saying so; a right marker that hides only unchanged text stays quiet.
    #[must_use]
    pub fn clips(&self, left: &[Range<usize>], right: &[Range<usize>]) -> Clips {
        let changes = || {
            let words = self
                .word_mark
                .map(|mark| self.words.iter().map(move |range| (range, mark)));
            let deleted = self
                .deleted_mark
                .map(|mark| self.deleted.iter().map(move |range| (range, mark)));
            words
                .into_iter()
                .flatten()
                .chain(deleted.into_iter().flatten())
        };
        let hides = |cut: &[Range<usize>], change: &Range<usize>| {
            cut.iter()
                .any(|hidden| hidden.start < change.end && change.start < hidden.end)
        };
        let marker = |mark: Option<Hsla>| ClipMark {
            color: if mark.is_some() { self.ink } else { self.quiet },
            mark,
        };
        let right = right.iter().any(|hidden| !hidden.is_empty()).then(|| {
            let nearest = changes()
                .filter(|(change, _)| hides(right, change))
                .min_by_key(|(change, _)| change.start);
            marker(nearest.map(|(_, mark)| mark))
        });
        let left = changes()
            .filter(|(change, _)| hides(left, change))
            .max_by_key(|(change, _)| change.end)
            .map(|(_, mark)| marker(Some(mark)));
        Clips { left, right }
    }
}

/// How the diff style inks a line of code.
struct CellInk {
    /// `−`, `+` or blank.
    sign: &'static str,
    sign_color: Hsla,
    /// The line's background, when the style draws one.
    background: Option<Hsla>,
    /// The text color, for a changed line in a style without syntax colors.
    text_color: Option<Hsla>,
    /// The change bar's color, for a changed line in a style with one.
    bar: Option<Hsla>,
}

/// Line of code `cell` as the diff draws it at `at`: the piece of it the screen row shows,
/// with the line number and sign on its first piece only and a dim `↪` on each piece after.
#[must_use]
pub fn code_cell(model: &Model, palette: &Palette, at: At, cell: &Cell) -> CodeCell {
    let piece = model.rows.screen.get(at.row);
    // Selections and find matches name the row, whichever of its screen rows draws.
    let line = piece.map_or(at.row, |piece| piece.row);
    let side = usize::from(at.column == Column::Right);
    let shown = match piece {
        Some(piece) => piece.shown.get(side).cloned().flatten(),
        None => Some(0..cell.text.len()),
    };
    let first = piece.is_none() || model.rows.starts_row(at.row);
    let frame = frame(model, at.row);
    let approved =
        hunk_at(model, at.row).is_some_and(|hunk| hunk_tone(model, hunk) == HunkTone::Approved);
    let faded = approved && matches!(cell.kind, RowKind::Removed | RowKind::NestedOld);
    let mut ink = ink_at(model, palette, at.column, cell, frame, approved);
    // Only the runs within what the screen row shows are built, so a long line that wraps
    // onto many screen rows is not styled whole for each of them.
    let bounds = shown.clone().unwrap_or(cell.text.len()..cell.text.len());
    let mark = mark_style(model, cell, palette, approved, &ink);
    let syntax = if faded {
        Vec::new()
    } else {
        syntax_layer(model, palette, at.file, cell, mark, &bounds)
    };
    let mut layers = vec![syntax];
    if !approved {
        layers.push(moved_edit_layer(cell, palette, &ink, &bounds));
    }
    // Under the find matches and the selection, which tint behind the text and leave deleted
    // text its red and its line.
    layers.push(marks_layer(
        model.look().style.syntax,
        cell,
        palette,
        approved,
        &ink,
        mark,
        &bounds,
    ));
    if let Some(find) = model.search_of(Mode::Diff) {
        let current = find.current.and_then(|current| find.matches.get(current));
        layers.push(around_deleted(
            match_layer(&find.matches, current, line, at.column, &bounds, palette),
            &cell.deleted,
        ));
    }
    let selection = layers.len();
    layers.push(selected_layer(
        model, palette, cell, line, at.column, &layers,
    ));
    let blank = (first
        && cell.text.is_empty()
        && matches!(
            cell.kind,
            RowKind::Removed | RowKind::Added | RowKind::Edited
        ))
    .then(|| Piece::new("⏎", palette.faint));
    let (number, sign) = match &shown {
        _ if first => (
            gutter(cell, at.column, frame.selected(), palette),
            Piece::new(ink.sign, ink.sign_color),
        ),
        Some(_) => (
            Piece::new("", palette.faint),
            Piece::new("↪", palette.faint),
        ),
        None => {
            // A side whose line ended shows its background alone, without the change bar.
            ink.bar = None;
            (
                Piece::new("", palette.faint),
                Piece::new(" ", palette.faint),
            )
        }
    };
    let shown = shown.unwrap_or(cell.text.len()..cell.text.len());
    let layers: Vec<Layer> = layers
        .into_iter()
        .map(|layer| within(layer, &shown))
        .collect();
    let selected = layers
        .get(selection)
        .into_iter()
        .flatten()
        .map(|run| run.range.clone())
        .collect();
    let changes = Changes::new(
        cell,
        &shown,
        || word_mark(cell, palette, approved, &ink),
        || deleted_mark(palette, approved, &ink),
        palette,
    );
    CodeCell {
        number,
        bar: ink.bar,
        sign,
        layers,
        background: ink.background,
        text_color: ink.text_color,
        blank,
        selected,
        shown,
        changes,
    }
}

/// The selection's runs over line `line`, of `cell` in `column`, as they show over `layers`,
/// leaving its deleted text out; none where the selection takes nothing of it.
fn selected_layer(
    model: &Model,
    palette: &Palette,
    cell: &Cell,
    line: usize,
    column: Column,
    layers: &[Layer],
) -> Layer {
    model
        .selection()
        .filter(|selection| selection.pane == Pane::Diff && selection.covers(column))
        .and_then(|selection| selection.range_in_row(line, cell.content_len))
        .map(|range| {
            around_deleted(
                selection_layer(layers, range, model.flashes(), palette),
                &cell.deleted,
            )
        })
        .unwrap_or_default()
}

/// The runs of `layer` within the bytes `shown`, moved to start where `shown` starts.
fn within(layer: Layer, shown: &Range<usize>) -> Layer {
    layer
        .into_iter()
        .filter_map(|run| {
            let start = run.range.start.max(shown.start);
            let end = run.range.end.min(shown.end);
            (start < end).then(|| Run {
                range: start - shown.start..end - shown.start,
                style: run.style,
            })
        })
        .collect()
}

/// Whether `cell` is a line of a nested diff: a move's edits.
fn is_nested(cell: &Cell) -> bool {
    matches!(
        cell.kind,
        RowKind::NestedOld | RowKind::NestedNew | RowKind::NestedSame
    )
}

/// A line's number in its file, painted in `column`: in the text color in the selected hunk, so
/// the hunk the keys act on shows in the gutter too, and quiet elsewhere.
fn gutter(cell: &Cell, column: Column, selected: bool, palette: &Palette) -> Piece {
    let nested = is_nested(cell);
    // Each half of a pair numbers its own side: the left the base (or a nested diff's old
    // side), the right the head.
    // Across the width, a nested line has no single number, except a line of moved code where
    // it arrived, which is a line of this file: an old line of a move's edits has none.
    let line = match column {
        Column::Left => cell.base,
        Column::Right => cell.head.as_ref().map(|head| head.line),
        Column::Whole if nested && cell.moved && cell.kind != RowKind::NestedOld => {
            cell.head.as_ref().map(|head| head.line)
        }
        Column::Whole if nested => None,
        Column::Whole => cell.head.as_ref().map(|head| head.line).or(cell.base),
    };
    let number = match line {
        Some(line) => format!("{}", line + 1),
        None if nested => "┆".to_owned(),
        None => String::new(),
    };
    let color = if selected {
        palette.text
    } else {
        palette.faint
    };
    let color = if cell.kind == RowKind::Removed {
        color.alpha(0.6)
    } else {
        color
    };
    Piece::new(number, color)
}

/// How line `cell` in `column` is inked in `frame`: as the diff style inks it, its bold
/// background softened outside the selected hunk when asked, so that hunk stands out, and once
/// `approved` without its diff colors in every style, its signs aside, so the code still to
/// review is what stands out: added lines read as the file's code, and removed lines fade, as
/// code that is gone.
fn ink_at(
    model: &Model,
    palette: &Palette,
    column: Column,
    cell: &Cell,
    frame: Frame,
    approved: bool,
) -> CellInk {
    let mut ink = cell_ink(model, cell, column, palette);
    let look = model.look();
    if look.soft_unselected && look.style.background == Background::Bold && !frame.selected() {
        ink.background = ink.background.map(|line| palette.soften(line));
    }
    if approved {
        let faded = matches!(cell.kind, RowKind::Removed | RowKind::NestedOld);
        ink.background = None;
        ink.text_color = faded.then_some(palette.faint);
        ink.bar = None;
    }
    ink
}

/// How the diff style inks a line of code in `column`: its sign, background, text color and
/// change bar.
///
/// A formatting-only line is shown, but never as a removal or an addition.
fn cell_ink(model: &Model, cell: &Cell, column: Column, palette: &Palette) -> CellInk {
    let style = &model.look().style;
    let line = |color: Hsla| (style.background != Background::None).then_some(color);
    let text = |color: Hsla| (!style.syntax).then_some(color);
    let bar = |color: Hsla| style.change_bar.then_some(color);
    match cell.kind {
        RowKind::Removed | RowKind::NestedOld | RowKind::Added | RowKind::NestedNew
            if cell.quiet =>
        {
            CellInk {
                sign: if matches!(cell.kind, RowKind::Removed | RowKind::NestedOld) {
                    "−"
                } else {
                    "+"
                },
                sign_color: palette.faint,
                background: line(palette.quiet_line),
                text_color: None,
                bar: bar(palette.faint),
            }
        }
        // Moved code, and the lines a move with edits keeps, in the move's color, signed
        // removed where it left and added where it arrived; the edits themselves stay removed
        // and added. A kept line is drawn where the move arrived, and side by side again in the
        // left half, where it left.
        RowKind::Removed | RowKind::Added | RowKind::NestedSame if cell.moved => CellInk {
            sign: match (cell.kind, column) {
                (RowKind::Removed, _) | (RowKind::NestedSame, Column::Left) => "−",
                _ => "+",
            },
            sign_color: palette.moved_sign,
            background: line(palette.moved_line),
            text_color: text(palette.moved),
            bar: bar(palette.moved),
        },
        RowKind::Removed | RowKind::NestedOld => CellInk {
            sign: "−",
            sign_color: palette.removed_sign,
            background: line(palette.removed_line),
            text_color: text(palette.removed_text),
            bar: bar(palette.removed_sign),
        },
        RowKind::Added | RowKind::NestedNew => CellInk {
            sign: "+",
            sign_color: palette.added_sign,
            background: line(palette.added_line),
            text_color: text(palette.added_text),
            bar: bar(palette.added_sign),
        },
        // A line changed in place reads as the code it now is, what stayed the same as any
        // unchanged line, its marks saying what changed, on a soft background of its own while
        // it still needs the reviewer.
        RowKind::Edited => CellInk {
            sign: "~",
            sign_color: palette.added_sign,
            background: line(palette.edited_line),
            text_color: None,
            bar: bar(palette.added_sign),
        },
        _ => CellInk {
            sign: " ",
            sign_color: palette.faint,
            background: None,
            text_color: None,
            bar: None,
        },
    }
}

/// The clip marker: over the last cell of text that runs past the right edge of its room, so a
/// cut line never reads as complete, and over the first cell of code moved left past a change.
/// It covers the text under it, and [`ClipMark`] says its colors.
pub const CLIP: &str = "…";

/// Whether a line of code `cells` wide, its code moved `offset` cells left, runs past the right
/// edge of `room` cells, where [`CLIP`] shows.
#[must_use]
pub fn clipped(cells: usize, offset: f64, room: f64) -> bool {
    crate::scroll::rows(cells) - offset > room
}

/// Syntax colors for the runs of one line that lie within its first `len` bytes; headings and
/// strong markup are bold and emphasized markup italic, as well as colored.
#[must_use]
pub fn syntax_runs(theme: &Theme, spans: &[Span], len: usize) -> Layer {
    spans
        .iter()
        .filter(|(range, _)| range.end <= len)
        .filter_map(|(range, tone)| {
            Some(Run {
                range: range.clone(),
                style: Style {
                    bold: matches!(tone, Tone::Heading | Tone::Strong),
                    italic: *tone == Tone::Emphasis,
                    ..Style::text(theme.syntax(*tone)?)
                },
            })
        })
        .collect()
}

/// The syntax colors of a line of code, in a style with syntax colors, lifted to stay readable
/// on the line and on the `mark` its changed words show on, if they show one.
///
/// A style without them, as lazygit draws a diff, has none anywhere, only red and green
/// changed lines.
/// A line of the head takes the head's colors, any other line of the base the base's.
fn syntax_layer(
    model: &Model,
    palette: &Palette,
    file: usize,
    cell: &Cell,
    mark: Option<Style>,
    bounds: &Range<usize>,
) -> Layer {
    let style = &model.look().style;
    if !style.syntax {
        return Vec::new();
    }
    let Some(syntax) = model
        .rows
        .files
        .get(file)
        .and_then(|section| model.folds.syntax.get(&section.path))
    else {
        return Vec::new();
    };
    // A nested line's old side comes from another file or version than this file's base,
    // whose colors it never takes; a line as it was reviewed takes those of the head it was
    // reviewed in.
    let spans = match (&cell.head, &cell.reviewed, cell.base) {
        (Some(head), ..) => syntax.head.as_ref().map(|side| side.line(head.line)),
        (None, Some(reviewed), _) => syntax
            .reviewed
            .get(&reviewed.side)
            .map(|side| side.line(reviewed.line)),
        (None, None, Some(base)) if !is_nested(cell) => {
            syntax.base.as_ref().map(|side| side.line(base))
        }
        (None, None, _) => None,
    };
    // An edited line's own bytes follow the deleted text spliced into it; only the spans that
    // reach into what the screen row shows are moved there.
    let shift = |(range, tone): &Span| {
        let start = cell.shown_at(range.start, true);
        (start..cell.shown_at(range.end, false), *tone)
    };
    let spans: Vec<Span> = overlapping(spans.unwrap_or_default(), bounds, |span| shift(span).0)
        .iter()
        .map(shift)
        .collect();
    let mut layer = syntax_runs(model.theme(), &spans, cell.content_len);
    // On a tinted line or a mark, colors too close to what is behind them, the line's final
    // background or the mark behind a changed word, turn lighter or darker until they read.
    let tint = match cell.kind {
        _ if style.background == Background::None => None,
        _ if cell.quiet => Some(palette.quiet_line),
        RowKind::Removed | RowKind::Added | RowKind::NestedSame if cell.moved => {
            Some(palette.moved_line)
        }
        RowKind::Removed | RowKind::NestedOld => Some(palette.removed_line),
        RowKind::Added | RowKind::NestedNew => Some(palette.added_line),
        _ => None,
    };
    let lift = |run: &mut Run, behind: Option<Hsla>| {
        if let Some(behind) = behind {
            run.style.color = run
                .style
                .color
                .map(|color| theme::legible(color, behind, palette.text, theme::LEGIBLE));
        }
    };
    let mark = mark.and_then(|mark| mark.background);
    let marked = match mark {
        Some(_) => overlapping(&cell.highlights, bounds, Range::clone),
        None => &[],
    };
    if marked.is_empty() {
        for run in &mut layer {
            lift(run, tint);
        }
        return layer;
    }
    cut(layer, marked, |mut run, in_mark| {
        lift(&mut run, if in_mark { mark } else { tint });
        Some(run)
    })
}

/// The words a move's edit changed, behind a mark of a removed or an added line's hue, as delta marks
/// them, so what the move edited stands out within the code it carried; and the indentation a
/// re-indented line gained, a little less far toward the move's color, since it is no code.
fn moved_edit_layer(cell: &Cell, palette: &Palette, ink: &CellInk, bounds: &Range<usize>) -> Layer {
    if !cell.moved
        || !matches!(
            cell.kind,
            RowKind::NestedOld | RowKind::NestedNew | RowKind::NestedSame
        )
    {
        return Vec::new();
    }
    let mark = word_mark(cell, palette, false, ink);
    within_bounds(&cell.highlights, bounds)
        .map(|range| Run {
            range: range.clone(),
            style: Style::behind(mark),
        })
        .collect()
}

/// The mark of a word `cell` changed, or of a token it inserted in place, whether or not it is
/// painted: [`Palette::mark`]'s step from what the line's code stands on, as `ink` draws it,
/// toward its removed or added line's red or green, or for a line a move kept, the move's color
/// faded; a line changed in place marks on an added line's green, and approved code on gray.
fn word_mark(cell: &Cell, palette: &Palette, approved: bool, ink: &CellInk) -> Hsla {
    let behind = ink.background.unwrap_or(palette.background);
    match cell.kind {
        _ if approved => palette.mark(behind, palette.faint),
        RowKind::Edited => palette.mark(palette.added_line, palette.added_line),
        RowKind::NestedSame => theme::fade(palette.mark(behind, palette.moved), behind, 0.3),
        RowKind::Removed | RowKind::NestedOld => palette.mark(behind, palette.removed_line),
        _ => palette.mark(behind, palette.added_line),
    }
}

/// The mark of the deleted text a line changed in place shows: a removed line's red, or once
/// approved, gray.
fn deleted_mark(palette: &Palette, approved: bool, ink: &CellInk) -> Hsla {
    if approved {
        palette.mark(ink.background.unwrap_or(palette.background), palette.faint)
    } else {
        palette.mark(palette.removed_line, palette.removed_line)
    }
}

/// How the words a line changed show, as delta marks them, or `None` when they show no marks.
/// Their mark is [`Palette::mark`]'s step from what the line's code stands on, as `ink` draws
/// it, toward its removed or added line's red or green, and the words a line changed in place
/// inserted take an added line's mark; in a style without syntax colors, the line's text color
/// turns lighter or darker to read on it.
/// An edited line always marks the tokens it inserted until it is approved; a removed or an
/// added line marks its changed words when the look emphasizes them.
fn mark_style(
    model: &Model,
    cell: &Cell,
    palette: &Palette,
    approved: bool,
    ink: &CellInk,
) -> Option<Style> {
    let marked = match cell.kind {
        RowKind::Edited => true,
        RowKind::Removed | RowKind::Added => {
            !cell.quiet && !cell.moved && model.look().token_emphasis
        }
        _ => false,
    };
    if approved || !marked {
        return None;
    }
    let mark = word_mark(cell, palette, false, ink);
    Some(Style {
        color: ink
            .text_color
            .map(|color| theme::legible(color, mark, palette.text, theme::CODE)),
        ..Style::behind(mark)
    })
}

/// The words a line changed, in their `mark` style, and an edited line's deleted text, struck
/// out and never read as code: on a removed line's mark until approved, in the text color, or
/// in red in a style without syntax colors, and in gray on a gray step after.
fn marks_layer(
    syntax: bool,
    cell: &Cell,
    palette: &Palette,
    approved: bool,
    ink: &CellInk,
    mark: Option<Style>,
    bounds: &Range<usize>,
) -> Layer {
    let mut layer: Layer = Vec::new();
    if cell.kind == RowKind::Edited {
        // Deleted text keeps a mark when approved too: it is no code, and a deleted space, or
        // any deleted text in a terminal that draws no line through it, has no other cue.
        let color = if approved {
            palette.faint
        } else if syntax {
            palette.text
        } else {
            palette.removed_text
        };
        let behind = deleted_mark(palette, approved, ink);
        let deleted = Style {
            color: Some(theme::legible(color, behind, palette.text, theme::CODE)),
            background: Some(behind),
            strikethrough: true,
            ..Style::default()
        };
        layer.extend(within_bounds(&cell.deleted, bounds).map(|range| Run {
            range: range.clone(),
            style: deleted,
        }));
    }
    if let Some(style) = mark {
        layer.extend(within_bounds(&cell.highlights, bounds).map(|range| Run {
            range: range.clone(),
            style,
        }));
    }
    layer.sort_by_key(|run| run.range.start);
    layer
}

/// The ranges of `ranges` that reach into `bounds`.
fn within_bounds<'a>(
    ranges: &'a [Range<usize>],
    bounds: &Range<usize>,
) -> impl Iterator<Item = &'a Range<usize>> {
    let bounds = bounds.clone();
    ranges
        .iter()
        .filter(move |range| range.start < bounds.end && bounds.start < range.end)
}

/// The items of `items` that reach into `bounds`, found by binary search: `range` gives each
/// item's bytes, which are sorted and do not overlap.
fn overlapping<'a, T>(
    items: &'a [T],
    bounds: &Range<usize>,
    range: impl Fn(&T) -> Range<usize>,
) -> &'a [T] {
    let start = items.partition_point(|item| range(item).end <= bounds.start);
    let rest = items.get(start..).unwrap_or_default();
    let end = rest.partition_point(|item| range(item).start < bounds.end);
    rest.get(..end).unwrap_or_default()
}

/// The selection over the bytes `range` of a line on `behind`, or the flash while `flashing`:
/// one color in place of the line's, whatever it is, with the marks that `layers` draw there
/// a mark's step beyond it, so a changed word still shows, and the colors they give the text
/// lifted to read on it, so a comment's gray stays legible under the selection and the flash.
fn selection_layer(
    layers: &[Layer],
    range: Range<usize>,
    flashing: bool,
    palette: &Palette,
) -> Layer {
    let tint = if flashing {
        palette.copied
    } else {
        palette.selection
    };
    let over = |below: Option<Hsla>| below.map_or(tint, |below| palette.mark(tint, below));
    let plain = |range: Range<usize>| Run {
        range,
        style: Style::behind(over(None)),
    };
    let mut layer = Vec::new();
    let mut at = range.start;
    for run in merge(range.end, layers) {
        let start = run.range.start.max(at);
        if run.range.end <= start {
            continue;
        }
        if start > at {
            layer.push(plain(at..start));
        }
        let background = over(run.style.background);
        layer.push(Run {
            range: start..run.range.end,
            style: Style {
                color: run
                    .style
                    .color
                    .map(|color| theme::legible(color, background, palette.text, theme::LEGIBLE)),
                ..Style::behind(background)
            },
        });
        at = run.range.end;
    }
    if at < range.end {
        layer.push(plain(at..range.end));
    }
    layer
}

/// `layer` apart from an edited line's `deleted` text, which is no code to find or select, so
/// inside a match or a selection it keeps its own red and line.
fn around_deleted(layer: Layer, deleted: &[Range<usize>]) -> Layer {
    if deleted.is_empty() {
        return layer;
    }
    cut(layer, deleted, |run, inside| (!inside).then_some(run))
}

/// `layer` cut where the sorted, disjoint `ranges` start and end, each piece passed through
/// `piece` with whether it lies inside one of them, which restyles it or leaves it out.
fn cut(
    layer: Layer,
    ranges: &[Range<usize>],
    mut piece: impl FnMut(Run, bool) -> Option<Run>,
) -> Layer {
    let mut pieces = Vec::with_capacity(layer.len());
    // The runs are sorted too, so a range that ends before one run starts ends before the
    // next ones do.
    let mut first = 0;
    for Run { range: run, style } in layer {
        while ranges
            .get(first)
            .is_some_and(|range| range.end <= run.start)
        {
            first += 1;
        }
        let mut start = run.start;
        for range in ranges
            .get(first..)
            .unwrap_or_default()
            .iter()
            .take_while(|range| range.start < run.end)
        {
            if start < range.start {
                pieces.extend(piece(
                    Run {
                        range: start..range.start,
                        style,
                    },
                    false,
                ));
            }
            let end = range.end.min(run.end);
            if start.max(range.start) < end {
                pieces.extend(piece(
                    Run {
                        range: start.max(range.start)..end,
                        style,
                    },
                    true,
                ));
            }
            start = start.max(end);
        }
        if start < run.end {
            pieces.extend(piece(
                Run {
                    range: start..run.end,
                    style,
                },
                false,
            ));
        }
    }
    pieces
}

/// The find matches on row `row` in `column` that reach into `bounds`: the current one as a
/// solid block, the others tinted.
///
/// Matches are sorted by row, then column, then bytes, so those are found by binary search.
fn match_layer(
    matches: &[Match],
    current: Option<&Match>,
    row: usize,
    column: Column,
    bounds: &Range<usize>,
    palette: &Palette,
) -> Layer {
    let start = matches.partition_point(|found| (found.row, found.column) < (row, column));
    let ours = matches.get(start..).unwrap_or_default();
    let ours = ours
        .get(..ours.partition_point(|found| (found.row, found.column) == (row, column)))
        .unwrap_or_default();
    overlapping(ours, bounds, |found| found.range.clone())
        .iter()
        .map(|found| Run {
            range: found.range.clone(),
            style: if current == Some(found) {
                Style::block(palette.accent, palette.background)
            } else {
                Style::behind(palette.find)
            },
        })
        .collect()
}

/// What the buffer's lines need to draw, apart from the model, so a front end can build lines
/// lazily as its list asks for them.
#[derive(Clone)]
pub struct BufferLines {
    palette: Palette,
    theme: Arc<Theme>,
    lines: Arc<FullText>,
    syntax: Option<Arc<SideSyntax>>,
    markers: Arc<Vec<Option<Marker>>>,
    matches: Arc<Vec<Match>>,
    current: Option<Match>,
    selection: Option<Selection>,
    /// Whether the selection is what a copy just copied, which flashes.
    flashes: bool,
    cursor: TextPos,
}

/// A line of the buffer: its gutter, its runs and its background.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferLine {
    /// The line's number, brighter on the cursor's line.
    pub number: Piece,
    /// What the line changed, for the marker in its gutter: an added line's bar in
    /// [`Palette::added_sign`], a rule above the line where lines were removed in
    /// [`Palette::removed_sign`].
    pub marker: Option<Marker>,
    /// The runs over the text, bottom first: syntax colors, find matches, the selection and
    /// the cursor.
    pub layers: Vec<Layer>,
    /// The cursor line's background.
    pub background: Option<Hsla>,
    /// The bytes painted as selected, where a right click copies the selection: the
    /// selection's, but for the cursor's block over it.
    pub selected: Vec<Range<usize>>,
}

impl BufferLines {
    /// The open buffer's lines in `palette`, with the buffer's find and selection.
    #[must_use]
    pub fn of(model: &Model, palette: Palette) -> Option<Self> {
        let buffer = model.buffer.as_ref()?;
        let find = model.search_of(Mode::Buffer);
        let matches: Arc<Vec<Match>> = find
            .map(|find| Arc::clone(&find.matches))
            .unwrap_or_default();
        let current = find
            .and_then(|find| find.current)
            .and_then(|index| matches.get(index).cloned());
        Some(Self {
            palette,
            theme: Arc::clone(&model.look().theme),
            lines: Arc::clone(&buffer.lines),
            syntax: buffer.syntax.clone(),
            markers: Arc::clone(&buffer.markers),
            matches,
            current,
            selection: model
                .selection()
                .filter(|selection| selection.pane == Pane::Source),
            flashes: model.flashes(),
            cursor: buffer.cursor,
        })
    }

    /// The buffer's text.
    #[must_use]
    pub fn text(&self) -> &Arc<FullText> {
        &self.lines
    }

    /// Line `index`, when the buffer has one.
    #[must_use]
    pub fn line(&self, index: usize) -> Option<BufferLine> {
        let line = self.lines.lines.get(index)?;
        let palette = &self.palette;
        let mut layers = Vec::new();
        if let Some(syntax) = &self.syntax {
            layers.push(syntax_runs(&self.theme, syntax.line(index), line.len()));
        }
        layers.push(match_layer(
            &self.matches,
            self.current.as_ref(),
            index,
            Column::Whole,
            &(0..line.len()),
            palette,
        ));
        let selected = self
            .selection
            .and_then(|selection| selection.range_in_row(index, line.len()));
        let mut painted: Vec<Range<usize>> = selected.clone().into_iter().collect();
        if let Some(range) = selected.clone() {
            layers.push(selection_layer(&layers, range, self.flashes, palette));
        }
        let on_cursor = index == self.cursor.row;
        if on_cursor {
            let col = self.cursor.col;
            let end = line
                .get(col..)
                .and_then(|rest| rest.chars().next())
                .map_or(col, |next| col + next.len_utf8());
            // A flash shows all it copied, the cursor's character too, as a one-character copy
            // would otherwise show nothing.
            let flashed = self.flashes
                && selected
                    .as_ref()
                    .is_some_and(|range| range.start <= col && end <= range.end);
            if end > col && !flashed {
                layers.push(vec![Run {
                    range: col..end,
                    style: Style::block(palette.text, palette.background),
                }]);
                // The cursor's block hides the selection under it.
                painted = painted
                    .into_iter()
                    .flat_map(|range| {
                        [
                            range.start..range.end.min(col),
                            range.start.max(end)..range.end,
                        ]
                    })
                    .filter(|range| range.start < range.end)
                    .collect();
            }
        }
        Some(BufferLine {
            number: Piece::new(
                format!("{}", index + 1),
                if on_cursor {
                    palette.text
                } else {
                    palette.faint
                },
            ),
            marker: self.markers.get(index).copied().flatten(),
            layers,
            background: on_cursor.then_some(palette.raised),
            selected: painted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A find match or a selection across an edited line's deleted text paints only the code
    /// around it, which leaves the deleted text its own red and line.
    #[test]
    fn find_and_selection_skip_deleted_text() {
        let style = Style::default();
        let runs = |ranges: &[(usize, usize)]| -> Layer {
            ranges
                .iter()
                .map(|&(start, end)| Run {
                    range: start..end,
                    style,
                })
                .collect()
        };
        // `min(3220)`: `32` deleted, `20` inserted.
        let deleted: Vec<std::ops::Range<usize>> = std::iter::once(4..6).collect();
        assert_eq!(
            around_deleted(runs(&[(0, 9)]), &deleted),
            runs(&[(0, 4), (6, 9)])
        );
        assert_eq!(around_deleted(runs(&[(4, 6)]), &deleted), runs(&[]));
        assert_eq!(around_deleted(runs(&[(0, 9)]), &[]), runs(&[(0, 9)]));
    }
}
