//! Lines of code: their styled runs (syntax colors, emphasized tokens, find matches, the
//! selection and the cursor), how the diff style inks them, their gutters, and the bar along a
//! hunk's rows.

use std::cell::LazyCell;
use std::ops::Range;
use std::sync::Arc;

use super::palette::HunkTone;
use super::{Layer, Palette, Piece, Run, Style, merge};
use crate::color::Hsla;
use crate::config::Background;
use crate::find::Match;
use crate::look::Look;
use crate::model::buffer::Marker;
use crate::model::{Mode, Model};
use crate::rows::{Badge, Cell, FullText, Row, RowKind};
use crate::syntax::{SideSyntax, Span, Tone};
use crate::text::{Column, Pane, Selection, TextPos};
use crate::theme::Theme;

/// Where a diff row is relative to the hunks, for its band, the bar along its left edge and the
/// mark beside the bar, alike in either view, so the code reads as one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frame {
    /// Outside every hunk's rows: no band, no bar and no mark.
    Outside,
    /// In a hunk's rows: every hunk has a bar in its tone's color, capped at its first and last
    /// rows, the selected one's heavier, so whether code still needs the reviewer and what one
    /// press of Space marks show whatever its lines look like.
    Hunk {
        /// The hunk's review state, the marks still saving included.
        badge: Option<Badge>,
        /// Whether it is the selected hunk.
        selected: bool,
        /// Where the row is in the hunk's rows.
        cap: Cap,
    },
    /// In a data view's rows, which ask nothing of the reviewer and have no band: only the
    /// selected entry has a bar, a plain one in a neutral color, uncapped, since an entry is no
    /// extent of Space's, which approves every change the view shows.
    Entry {
        /// Whether the row is in the selected entry.
        selected: bool,
    },
}

/// Where a row is in the rows a hunk's bar runs along: the bar is capped at their first and
/// last rows, so where one hunk ends and the next starts shows when both bars have one color.
///
/// The rows are all of a hunk's screen rows, never only those a viewport shows, so a bar cut
/// by the viewport's edge runs on there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cap {
    /// The only row: the bar is capped at both ends, a shape of its own.
    Only,
    /// The first of several: the bar starts here.
    First,
    /// Between the first and the last, or along a data view's entry: the bar runs through.
    Inner,
    /// The last of several: the bar ends here.
    Last,
}

impl Cap {
    /// Where screen row `index` is in `rows`, which hold it.
    fn of(rows: &Range<usize>, index: usize) -> Self {
        match (index == rows.start, index + 1 == rows.end) {
            (true, true) => Self::Only,
            (true, false) => Self::First,
            (false, false) => Self::Inner,
            (false, true) => Self::Last,
        }
    }
}

/// The bar along a row's left edge, as a front end draws it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bar {
    /// Its hunk's tone's color, one color for a tone whether the hunk is selected or not, or
    /// the selected entry's neutral one.
    pub color: Hsla,
    /// Where the row is in the bar's rows.
    pub cap: Cap,
    /// Whether it is the selected hunk's or entry's: a heavier stroke than the others', so the
    /// selection stands out from a neighbour of the same color.
    pub heavy: bool,
}

impl Bar {
    /// How much of its room the bar takes across: all of it when heavy, and a sliver
    /// otherwise.
    #[must_use]
    pub fn share(self) -> f32 {
        if self.heavy { 1.0 } else { THIN_BAR_SHARE }
    }
}

/// The share of its room the bar of a hunk that is not selected takes.
const THIN_BAR_SHARE: f32 = 0.67;

impl Frame {
    /// The bar along the row's left edge; none outside the hunks and the selected entry.
    #[must_use]
    pub fn bar(self, palette: &Palette) -> Option<Bar> {
        match self {
            Self::Outside | Self::Entry { selected: false } => None,
            Self::Hunk {
                badge,
                selected,
                cap,
            } => Some(Bar {
                color: palette.hunk_solid(HunkTone::of(badge.as_slice())),
                cap,
                heavy: selected,
            }),
            Self::Entry { selected: true } => Some(Bar {
                color: palette.dim,
                cap: Cap::Inner,
                heavy: true,
            }),
        }
    }

    /// The mark beside the bar: `A` on each row of a hunk approved automatically, so what the
    /// reviewer did not approve themselves shows on its rows, apart from the `≈` of
    /// formatting-only lines, which the proof gives whether or not they are approved.
    #[must_use]
    pub fn mark(self, palette: &Palette) -> Option<Piece> {
        matches!(
            self,
            Self::Hunk {
                badge: Some(Badge::Auto),
                ..
            }
        )
        .then(|| Piece::new("A", palette.badge(Badge::Auto)))
    }

    /// Whether the row's hunk is approved, the marks still saving included.
    #[must_use]
    pub fn approved(self) -> bool {
        matches!(
            self,
            Self::Hunk { badge, .. } if HunkTone::of(badge.as_slice()) == HunkTone::Approved
        )
    }

    /// The band behind a hunk's rows; a changed line's own background covers it.
    ///
    /// Only approved hunks have one, since their code has lost its diff colors: what the
    /// reviewer approved stands apart from the code around it, the selected one a step
    /// brighter, and everything else is as plain as the file's code, the bars marking the
    /// hunks.
    #[must_use]
    pub fn band(self, palette: &Palette) -> Option<Hsla> {
        self.approved().then(|| {
            if self.selected() {
                palette.selected_band
            } else {
                palette.band
            }
        })
    }

    /// Whether the row is in the selected hunk.
    #[must_use]
    pub fn selected(self) -> bool {
        matches!(
            self,
            Self::Hunk { selected: true, .. } | Self::Entry { selected: true }
        )
    }
}

/// Where diff row `row`, screen row `index`, is relative to the hunks: in the selected one
/// only while the diff has the keys.
///
/// A row is in the hunk it carries itself (`Row::hunk`), so unchanged context between a hunk's
/// header and its code, which carries the hunk's unit but is none of the hunk, has no bar. The
/// hunk's rows are its code's ([`Model::hunk_rows`]), so a header standing apart from them is
/// capped on its own.
#[must_use]
pub fn frame(model: &Model, index: usize, row: &Row) -> Frame {
    // A data view's rows belong to no hunk.
    if model.shows_data() {
        let selected = model.mode == Mode::Diff
            && model
                .entry_screen_rows()
                .is_some_and(|rows| rows.contains(&index));
        return Frame::Entry { selected };
    }
    let Some(hunk) = row.hunk else {
        return Frame::Outside;
    };
    let selected = (model.mode == Mode::Diff).then(|| model.hunk()).flatten();
    let cap = model
        .hunk_rows
        .get(hunk)
        .filter(|rows| rows.contains(&index))
        .map_or(Cap::Only, |rows| Cap::of(rows, index));
    Frame::Hunk {
        badge: model.hunk_badge(hunk),
        selected: Some(hunk) == selected,
        cap,
    }
}

/// The tone of hunk `hunk`, from its units' review states and the marks still saving.
#[must_use]
pub fn hunk_tone(model: &Model, hunk: usize) -> HunkTone {
    HunkTone::of(model.hunk_badge(hunk).as_slice())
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
pub struct At<'a> {
    /// The resolved line and its visible byte ranges.
    pub line: &'a Row<'a>,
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
    /// The changed words, or on an edited line the tokens it inserted, and the changes no mark
    /// shows, by bytes of the shown text.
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
    /// The changes of `cell` within its bytes `shown`, the changed words and the changes no
    /// mark shows on the mark `word_mark` gives and deleted text on `deleted_mark`'s, each
    /// asked only when the row shows such text, with markers in `palette`'s colors.
    #[must_use]
    pub fn new<'a>(
        cell: &Cell<'a>,
        shown: &Range<usize>,
        word_mark: impl FnOnce() -> Hsla,
        deleted_mark: impl FnOnce() -> Hsla,
        palette: &Palette,
    ) -> Self {
        let within = |ranges: &'a [Range<usize>]| {
            overlapping(ranges, shown, Range::clone)
                .iter()
                .map(|range| {
                    range.start.max(shown.start) - shown.start
                        ..range.end.min(shown.end) - shown.start
                })
        };
        let words: Vec<Range<usize>> = within(cell.highlights)
            .chain(within(cell.unmarked))
            .collect();
        let deleted: Vec<Range<usize>> = within(cell.deleted).collect();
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

/// The sign of a line proven formatting-only: neither removed, added nor edited.
const REFORMATTED_SIGN: &str = "≈";

/// How the diff style inks a line of code.
struct CellInk {
    /// `−`, `+`, `~`, [`REFORMATTED_SIGN`] or blank.
    sign: &'static str,
    sign_color: Hsla,
    /// The line's background, when the style draws one.
    background: Option<Hsla>,
    /// The text color, for a changed line in a style without syntax colors.
    text_color: Option<Hsla>,
    /// The change bar's color, for a changed line in a style with one.
    bar: Option<Hsla>,
}

/// Line of code `cell` as the diff draws it at `at`, in its row's `frame`: the piece of it the
/// screen row shows, with the line number and sign on its first piece only and a dim `↪` on
/// each piece after.
#[must_use]
pub fn code_cell(model: &Model, palette: &Palette, at: At, frame: Frame, cell: &Cell) -> CodeCell {
    let piece = &at.line.piece;
    let line = piece.row;
    let side = usize::from(at.column == Column::Right);
    let shown = piece.shown.get(side).cloned().flatten();
    let first = shown.as_ref().is_some_and(|bytes| bytes.start == 0);
    let approved = frame.approved();
    let faded = approved && matches!(cell.kind, RowKind::Removed | RowKind::NestedOld);
    let mut ink = ink_at(model, palette, at.column, cell, frame, approved);
    let from = ink.background.unwrap_or(palette.background);
    let behind = ink
        .background
        .or_else(|| frame.band(palette))
        .unwrap_or(palette.background);
    let word = LazyCell::new(|| {
        palette.distinct_mark(word_mark(cell, palette, approved, from), behind, None)
    });
    let deleted = LazyCell::new(|| {
        let other = (palette.indexed && !cell.highlights.is_empty()).then(|| *word);
        palette.distinct_mark(deleted_mark(palette, approved, behind), behind, other)
    });
    // Only the runs within what the screen row shows are built, so a long line that wraps
    // onto many screen rows is not styled whole for each of them.
    let bounds = shown.clone().unwrap_or(cell.text.len()..cell.text.len());
    let mark = mark_words(model, cell, approved).then(|| Style::behind(*word));
    let syntax = if faded {
        Vec::new()
    } else {
        syntax_layer(model, at.line.file, cell, &bounds)
    };
    let mut layers = vec![syntax];
    // Under the find matches and the selection, which tint behind the text and leave deleted
    // text its red and its line.
    layers.push(marks_layer(
        model.look(),
        cell,
        palette,
        approved,
        || *deleted,
        mark,
        &bounds,
    ));
    if let Some(find) = model.search_of(Mode::Diff) {
        let current = model
            .current_match_of(Mode::Diff)
            .and_then(|current| find.matches.get(current));
        layers.push(around_deleted(
            match_layer(&find.matches, current, line, at.column, &bounds, palette),
            cell.deleted,
        ));
    }
    let selection = layers.len();
    layers.push(selected_layer(
        model, palette, cell, line, at.column, &layers,
    ));
    let blank = (first && blank(cell)).then(|| Piece::new("⏎", palette.faint));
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
    let changes = Changes::new(cell, &shown, || *word, || *deleted, palette);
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

/// Whether `cell` is a blank changed line, which shows a quiet `⏎` so it never reads as an empty
/// bar.
fn blank(cell: &Cell) -> bool {
    cell.text.is_empty()
        && matches!(
            cell.kind,
            RowKind::Removed | RowKind::Added | RowKind::Edited
        )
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
                cell.deleted,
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
    // Across the width the column numbers the head file alone, so it never repeats or runs
    // backwards: a removed line has no number there, and a nested line none either, except a line
    // of moved code where it arrived, which is a line of this file.
    let line = match column {
        Column::Left => cell.base,
        Column::Right => cell.head.as_ref().map(|head| head.line),
        Column::Whole if nested && cell.moved && cell.kind != RowKind::NestedOld => {
            cell.head.as_ref().map(|head| head.line)
        }
        Column::Whole if nested => None,
        Column::Whole => cell.head.as_ref().map(|head| head.line),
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
/// A formatting-only line is shown, but never as a removal or an addition: its sign is `≈`
/// whichever side it is on, so it reads apart from an edit without color too.
fn cell_ink(model: &Model, cell: &Cell, column: Column, palette: &Palette) -> CellInk {
    let style = &model.look().style;
    let line = |color: Hsla| (style.background != Background::None).then_some(color);
    let text = |color: Hsla| (!style.syntax).then_some(color);
    let bar = |color: Hsla| style.change_bar.then_some(color);
    match cell.kind {
        RowKind::Removed
        | RowKind::NestedOld
        | RowKind::Added
        | RowKind::NestedNew
        | RowKind::Edited
            if cell.quiet =>
        {
            CellInk {
                sign: REFORMATTED_SIGN,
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

/// The syntax colors of a line of code, in a style with syntax colors, as the theme gives them;
/// the front end makes one that would not read where it is drawn lighter or darker
/// ([`super::readable`]).
///
/// A style without them, as lazygit draws a diff, has none anywhere, only red and green
/// changed lines.
/// A line of the head takes the head's colors, any other line of the base the base's.
fn syntax_layer(model: &Model, file: usize, cell: &Cell, bounds: &Range<usize>) -> Layer {
    if !model.look().style.syntax {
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
    // whose colors it never takes but through the base it names, as a line of a move's source
    // does; a line as it was reviewed takes those of the head it was reviewed in.
    let spans = match (&cell.head, &cell.reviewed, cell.base) {
        (Some(head), ..) => syntax.head.as_ref().map(|side| side.line(head.line)),
        (None, Some(reviewed), _) => syntax
            .reviewed
            .get(reviewed.side)
            .map(|side| side.line(reviewed.line)),
        (None, None, _) if let Some(source) = &cell.source => syntax
            .sources
            .get(&source.side)
            .map(|side| side.line(source.line)),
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
    syntax_runs(model.theme(), &spans, cell.content_len)
}

/// The mark of a word `cell` changed, or of a token it inserted in place, whether or not it is
/// painted: a step from `from` in the color of the change, or gray once approved.
/// A line changed in place, of a hunk or of a move's edits, takes the added line's green mark,
/// as its deleted text takes the removed line's red one.
fn word_mark(cell: &Cell, palette: &Palette, approved: bool, from: Hsla) -> Hsla {
    match cell.kind {
        _ if approved => palette.mark(from, palette.faint),
        RowKind::Edited | RowKind::NestedSame => {
            palette.mark(palette.added_line, palette.kind_added)
        }
        RowKind::Removed | RowKind::NestedOld => palette.mark(from, palette.kind_deleted),
        _ => palette.mark(from, palette.kind_added),
    }
}

/// The mark of the deleted text a line changed in place shows: a removed line's, or once
/// approved, a gray step from `behind`, what the line stands on, the band of an approved hunk
/// among them, so a deleted space still shows where no line strikes it out.
fn deleted_mark(palette: &Palette, approved: bool, behind: Hsla) -> Hsla {
    if approved {
        palette.mark(behind, palette.faint)
    } else {
        palette.mark(palette.removed_line, palette.kind_deleted)
    }
}

/// Whether to mark the unapproved words a line changed.
/// An edited line and a move's edit show their marks in every look.
fn mark_words(model: &Model, cell: &Cell, approved: bool) -> bool {
    let marked = match cell.kind {
        RowKind::Edited => true,
        RowKind::Removed | RowKind::Added => {
            !cell.quiet && !cell.moved && model.look().token_emphasis
        }
        RowKind::NestedOld | RowKind::NestedNew | RowKind::NestedSame => cell.moved,
        _ => false,
    };
    marked && !approved
}

/// The words a line changed, in their `mark` style, and an edited line's deleted text, struck
/// out while `look` has strikethrough on, and never read as code: on a removed line's mark until approved, in the text color, or
/// in red in a style without syntax colors, and in gray on a gray step after.
fn marks_layer(
    look: &Look,
    cell: &Cell,
    palette: &Palette,
    approved: bool,
    deleted_mark: impl FnOnce() -> Hsla,
    mark: Option<Style>,
    bounds: &Range<usize>,
) -> Layer {
    let mut layer: Layer = Vec::new();
    // A line changed in place, of a hunk or of a move's edits, shows its deleted text.
    if !cell.deleted.is_empty() {
        // Deleted text keeps a mark when approved too: it is no code, and a deleted space, or
        // any deleted text in a terminal that draws no line through it, has no other cue.
        let color = if approved {
            palette.faint
        } else if look.style.syntax {
            palette.text
        } else {
            palette.removed_text
        };
        let deleted = Style {
            color: Some(color),
            background: Some(deleted_mark()),
            strikethrough: look.strikethrough,
            ..Style::default()
        };
        layer.extend(within_bounds(cell.deleted, bounds).map(|range| Run {
            range: range.clone(),
            style: deleted,
        }));
    }
    if let Some(style) = mark {
        layer.extend(within_bounds(cell.highlights, bounds).map(|range| Run {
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

/// The selection over the bytes `range` of a line, or the flash while `flashing`: one color in
/// place of the line's, whatever it is, and a step nearer the editor's background where
/// `layers` draw a mark or a find match, so a changed word still shows and all of it reads as
/// selected.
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
    let marked = palette.marked_selection(flashing);
    let over = |below: Option<Hsla>| if below.is_some() { marked } else { tint };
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
        layer.push(Run {
            range: start..run.range.end,
            style: Style::behind(over(run.style.background)),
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
        let current = model
            .current_match_of(Mode::Buffer)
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
