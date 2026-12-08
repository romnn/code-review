//! Changing how the diff is presented while keeping the reviewer's place.
//!
//! The layout (unified or side by side), the density, the font size, the narrow-window
//! fallback and whether approved hunks fold all change which rows show or how tall they are.
//! Each change, and each preview of a look and its rollback, goes through
//! `Model::transition`, which:
//!
//! - notes where every list is by row identity before anything changes: the diff by the unified
//!   row at its top, the tree and the buffer by their top row;
//! - stops scroll animations and track-click pages, which aim at offsets in the old rows;
//! - drops a drag, and a diff selection whose rows were projected anew;
//! - projects the rows again when the presentation changed, or lays them out again when
//!   approved hunks fold or show now, then puts every list back at its row, clamped to the
//!   extent the next frame lays out, which the model works out for the new code size from the
//!   last frame's geometry.
//!   Rows laid out with other folds than the place was taken on are other rows, so the diff
//!   finds its place again by what its top row showed: the same line, or else the header of
//!   the same unit.
//!
//! Places kept for files not shown are row identities too, so returning to a file after a
//! density change lands on the same line.

use std::sync::Arc;

use super::{Model, ZOOM_RANGE};
use crate::config::{Approved, DiffLayout, DiffView};
use crate::frame::{self, Geometry, Grid, Metrics, Scale, Viewports};
use crate::look;
use crate::rows::{Cell, Layout, Presentation, Row, RowKind};
use crate::scroll;
use crate::text::Pane;

/// The fewest cells of code each half must show for the side-by-side layout; narrower, the
/// diff shows unified until the window is wide enough again.
pub const MIN_HALF_CELLS: f32 = 40.0;

/// Where a list is, by row: the row at its top, and how far into that row.
///
/// The row and fraction are those of the offset narrowed to `f32` (see [`scroll::narrow`]), so a
/// place kept across a change of row height lands where it always did.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Anchor {
    /// For the diff, the unified row ([`crate::rows::Row::source`]), which no presentation
    /// changes; for the tree and the buffer, the row itself.
    pub(crate) row: usize,
    /// How far into the row the top is, from 0 to 1.
    pub(crate) fraction: f32,
}

impl Anchor {
    /// The anchor of a list scrolled `offset` rows down.
    #[must_use]
    pub(crate) fn at(offset: f64) -> Self {
        let rows = scroll::narrow(offset).max(0.0);
        let row = scroll::whole(rows);
        Self {
            row,
            fraction: rows - scroll::float(row),
        }
    }

    /// The offset in rows that puts the anchor's row, `row` rows down, back at the top.
    #[must_use]
    pub(crate) fn offset(self, row: usize) -> f64 {
        f64::from(scroll::float(row) + self.fraction)
    }
}

/// Where the diff is: its top as a unified row, and which screen row of that row's line, when
/// it wraps, by the side and byte of the line that screen row starts at.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct DiffAnchor {
    /// The unified row at the top, and how far into its screen row.
    pub(crate) top: Anchor,
    /// The side (0 across the width or on the left, 1 on the right) and byte of the line that
    /// the top screen row starts at.
    pub(crate) start: Option<(usize, usize)>,
}

impl DiffAnchor {
    /// The place `top`, showing its line from its first screen row.
    #[must_use]
    pub(crate) fn line(top: Anchor) -> Self {
        Self { top, start: None }
    }
}

/// A diff row by what it shows rather than where it is, to find it again in rows laid out
/// with other folds: its file and unit, and the head or base line of its code, or the reviewed
/// unit and the line of the head it was reviewed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RowKey {
    unit: review_core::UnitId,
    /// The display path of the row's file: a line number names a line only in its file.
    path: String,
    line: Line,
    /// Whether the row is a file's header in a diff of several files.
    file_header: bool,
}

/// The line of code a row shows, by its numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Line {
    head: Option<usize>,
    base: Option<usize>,
    reviewed: Option<(review_core::UnitId, usize)>,
    /// Whether the line belongs to a nested diff, whose lines may be another file's.
    nested: bool,
}

impl Line {
    /// The line `row` shows.
    fn of(row: &Row) -> Self {
        Self {
            head: row
                .cells()
                .find_map(|cell| cell.head.as_ref().map(|head| head.line)),
            base: row.cells().find_map(|cell| cell.base),
            reviewed: row.cells().find_map(|cell| {
                cell.reviewed
                    .as_ref()
                    .map(|reviewed| (reviewed.unit, reviewed.line))
            }),
            nested: row.cells().any(|cell| {
                matches!(
                    cell.kind,
                    RowKind::NestedOld | RowKind::NestedNew | RowKind::NestedSame
                )
            }),
        }
    }

    fn of_cell(cell: &Cell) -> Self {
        Self {
            head: cell.head.as_ref().map(|head| head.line),
            base: cell.base,
            reviewed: cell
                .reviewed
                .as_ref()
                .map(|reviewed| (reviewed.unit, reviewed.line)),
            nested: matches!(
                cell.kind,
                RowKind::NestedOld | RowKind::NestedNew | RowKind::NestedSame
            ),
        }
    }

    fn same_source(self, other: Self) -> bool {
        other.nested == self.nested
            && ((self.head.is_some() && other.head == self.head)
                || (self.base.is_some() && other.base == self.base)
                || (self.reviewed.is_some() && other.reviewed == self.reviewed))
    }
}

impl RowKey {
    /// The key of `row` of `layout`.
    #[must_use]
    pub(crate) fn of(layout: &Layout, row: &Row) -> Self {
        Self {
            unit: row.unit,
            path: layout
                .files
                .get(row.file)
                .map(|section| section.path.clone())
                .unwrap_or_default(),
            line: Line::of(row),
            file_header: row.kind() == RowKind::FileHeader,
        }
    }

    /// Whether `row` shows the same line of code.
    fn same_line(&self, row: &Row) -> bool {
        self.line.same_source(Line::of(row))
    }

    /// The identity of one side of a row, as used for a search match.
    pub(super) fn of_match(layout: &Layout, row: &Row, cell: &Cell) -> Self {
        Self {
            line: Line::of_cell(cell),
            ..Self::of(layout, row)
        }
    }

    /// Whether a search match is on the original line of its file.
    pub(super) fn same_match_line(&self, layout: &Layout, row: &Row, cell: &Cell) -> bool {
        layout
            .files
            .get(row.file)
            .is_some_and(|file| file.path == self.path)
            && self.line.same_source(Line::of_cell(cell))
    }

    /// The unit the row belongs to.
    #[must_use]
    pub(crate) fn unit(&self) -> review_core::UnitId {
        self.unit
    }

    /// The head line `row` shows, if it shows one.
    #[must_use]
    pub(crate) fn head_of(row: &Row) -> Option<usize> {
        Line::of(row).head
    }

    /// The same line as another unit's, for the rows of another snapshot, where the row's unit
    /// went to `unit`.
    #[must_use]
    pub(crate) fn with_unit(self, unit: review_core::UnitId) -> Self {
        Self { unit, ..self }
    }

    /// Does what [`Self::find`] does in the rows of another snapshot, where the row's unit went
    /// to `unit`, or nowhere: then only the same line of the file at the key's path is looked
    /// for, as the old unit's id may name another file's unit there.
    #[must_use]
    pub(crate) fn find_moved(
        self,
        unit: Option<review_core::UnitId>,
        layout: &Layout,
    ) -> Option<usize> {
        match unit {
            Some(unit) => self.with_unit(unit).find(layout),
            None => self.line_in(layout, self.file_at_path(layout)),
        }
    }

    /// The unified row of `layout` that shows the same line of code, of the same unit when it
    /// can, else of the key's file; `None` when the layout shows no such line.
    #[must_use]
    pub(crate) fn find_line(&self, layout: &Layout) -> Option<usize> {
        layout
            .rows
            .iter()
            .find(|row| row.unit == self.unit && self.same_line(row))
            .map(|row| row.source)
            .or_else(|| self.line_in(layout, self.file_in(layout)))
    }

    /// The unified row of file section `file` of `layout` that shows the same line of code.
    fn line_in(&self, layout: &Layout, file: Option<usize>) -> Option<usize> {
        let file = file?;
        layout
            .rows
            .iter()
            .find(|row| row.file == file && self.same_line(row))
            .map(|row| row.source)
    }

    /// The unified row of `layout` that shows the same line, as [`Self::find_line`] finds it;
    /// or else the header of the same unit.
    #[must_use]
    pub(crate) fn find(&self, layout: &Layout) -> Option<usize> {
        let rows = &layout.rows;
        // A file's header names its file; a single file's diff has none, so there the unit's
        // place stands for it, as below.
        if self.file_header
            && let Some(file) = self.file_in(layout)
            && let Some(header) = rows
                .iter()
                .find(|row| row.kind() == RowKind::FileHeader && row.file == file)
        {
            return Some(header.source);
        }
        self.find_line(layout).or_else(|| {
            rows.get(*layout.unit_rows.get(&self.unit)?)
                .map(|row| row.source)
        })
    }

    /// The key's file section of `layout`, whose units are the key's snapshot's: the one that
    /// has the key's unit, which follows a rename, or else the one at the key's path.
    fn file_in(&self, layout: &Layout) -> Option<usize> {
        layout
            .unit_rows
            .get(&self.unit)
            .and_then(|&row| layout.rows.get(row))
            .map(|row| row.file)
            .or_else(|| self.file_at_path(layout))
    }

    /// The file section of `layout` at the key's path.
    fn file_at_path(&self, layout: &Layout) -> Option<usize> {
        layout
            .files
            .iter()
            .position(|section| section.path == self.path)
    }
}

/// Where every list is, by row: the diff by its screen row in the rows the place was taken on,
/// the tree and the buffer by their own rows.
#[derive(Debug, Clone)]
pub(crate) struct Places {
    /// The diff, by its screen row in [`Self::rows`].
    pub(crate) diff: Anchor,
    /// The diff's rows the place was taken on, to find its line again in the rows after a
    /// change, and the piece of it when the line wraps.
    pub(crate) rows: Arc<Layout>,
    /// Whether approved hunks folded in the rows the diff's place was taken on.
    pub(crate) approved: Approved,
    /// Which units counted as approved in those rows, which decides which of them folded.
    pub(crate) policy: review_core::ReviewPolicy,
    /// How much of the file those rows showed.
    pub(crate) view: DiffView,
    /// The layout those rows were built for, which decides whether a changed line showed once.
    pub(crate) layout: DiffLayout,
    /// The file tree.
    pub(crate) tree: Anchor,
    /// The file buffer.
    pub(crate) buffer: Anchor,
}

/// The layout that shows for `requested` when each half of a side-by-side diff has room for
/// `half_cells` cells of code: side by side only while that is [`MIN_HALF_CELLS`] or more.
#[must_use]
pub(crate) fn effective_layout(requested: DiffLayout, half_cells: f32) -> DiffLayout {
    match requested {
        DiffLayout::Unified => DiffLayout::Unified,
        DiffLayout::SideBySide => {
            if half_cells >= MIN_HALF_CELLS {
                DiffLayout::SideBySide
            } else {
                DiffLayout::Unified
            }
        }
    }
}

/// The presentation the window opens with in `geometry`, drawn in the sizes `scale` gives.
#[must_use]
pub(crate) fn opening(
    settings: &super::Settings,
    scale: &Scale,
    geometry: &Geometry,
) -> Presentation {
    let look = settings.appearance.shown();
    let grid = geometry.grid(
        scale,
        &Metrics {
            code_size: settings.code_size,
            density: look.density,
            panel: None,
        },
    );
    Presentation {
        layout: effective_layout(look.layout, grid.half_cells),
        density: look.density,
        view: look.view,
    }
}

/// The diff's place in `layout`, from an offset in screen rows.
#[must_use]
pub(crate) fn diff_anchor(layout: &Layout, offset: f64) -> DiffAnchor {
    let top = Anchor::at(offset);
    let Some(piece) = layout.screen.get(top.row) else {
        return DiffAnchor::default();
    };
    DiffAnchor {
        top: Anchor {
            row: layout.rows.get(piece.row).map_or(0, |row| row.source),
            ..top
        },
        start: piece.start(),
    }
}

/// Where in its line screen row `screen` of `old` starts, to show the same line on unified row
/// `source` of `new` at the same piece: only when that row shows the very same line, the same
/// text of the same numbered line of the same file on the same side; else `None`, which shows
/// the line from its first screen row. The very same rows show the very same cell; in other
/// rows, a line without a number, such as one of a nested diff, cannot be told from another of
/// the same text, so it never carries its piece over.
#[must_use]
pub(crate) fn same_start(
    old: &Layout,
    screen: usize,
    new: &Layout,
    source: usize,
) -> Option<(usize, usize)> {
    let piece = old.screen.get(screen)?;
    let (side, byte) = piece.start()?;
    let row = *new.projected.get(source)?;
    if std::ptr::eq(old, new) {
        return (row == piece.row).then_some((side, byte));
    }
    let before = old.rows.get(piece.row)?;
    let after = new.rows.get(row)?;
    let text = before
        .sides()
        .get(side)
        .copied()
        .flatten()
        .filter(|cell| cell.head.is_some() || cell.base.is_some() || cell.reviewed.is_some())?;
    let same_text = after
        .sides()
        .get(side)
        .copied()
        .flatten()
        .is_some_and(|cell| {
            cell.text == text.text
                && cell.head == text.head
                && cell.base == text.base
                && cell.reviewed == text.reviewed
        });
    let path = old.files.get(before.file).map(|file| &file.path);
    let same_file = path.is_some() && path == new.files.get(after.file).map(|file| &file.path);
    (same_text && same_file).then_some((side, byte))
}

/// The offset in screen rows that shows `anchor` at the top of `layout`: the screen row of its
/// row that shows its byte, or else the row's first, as when the line no longer has that side.
#[must_use]
pub(crate) fn diff_offset(layout: &Layout, anchor: DiffAnchor) -> f64 {
    let row = layout.projected.get(anchor.top.row).copied().unwrap_or(0);
    let screen = match anchor.start {
        Some((side, byte)) => layout.screen_row_of(row, side, byte),
        None => layout.first_on_screen(row),
    };
    anchor.top.offset(screen)
}

impl Model {
    /// The presentation the diff should have in `grid`: the shown look's density, and its
    /// layout unless the diff is too narrow for side by side.
    #[must_use]
    pub(crate) fn presentation_in(&self, grid: &Grid) -> Presentation {
        let look = self.look();
        Presentation {
            layout: effective_layout(look.layout, grid.half_cells),
            density: look.density,
            view: look.view,
        }
    }

    /// Where every list is now, by row, or where a scroll animation takes it.
    pub(super) fn places(&self) -> Places {
        let offset = self.diff_scroll.target();
        Places {
            diff: Anchor::at(offset),
            rows: Arc::clone(&self.rows),
            approved: self.folds.approved,
            policy: self.policy(),
            view: self.presented.view,
            layout: self.presented.layout,
            tree: Anchor::at(self.tree_scroll.offset()),
            buffer: Anchor::at(self.buffer_scroll.target()),
        }
    }

    /// Changes the presentation with `change` and keeps every list at its row; see the module
    /// documentation.
    ///
    /// Changes of colors alone pass through without touching the rows.
    pub(super) fn transition(&mut self, change: impl FnOnce(&mut Self)) {
        let places = self.places();
        self.transition_from(places, change);
    }

    /// Changes the presentation with `change` and puts every list at its row in `places`,
    /// rather than where it is now: the settings list's previews all start from where the
    /// lists were when it opened, so a preview clamped at the end of a list never moves the
    /// place for good.
    pub(super) fn transition_from(&mut self, places: Places, change: impl FnOnce(&mut Self)) {
        let Places {
            diff,
            rows: before,
            approved,
            policy,
            view,
            layout,
            tree,
            buffer,
        } = places;
        let approved_before = self.folds.approved;
        let policy_before = self.policy();

        // Motion aimed at offsets in the old rows stops.
        self.diff_scroll.stop();
        self.buffer_scroll.stop();
        self.cancel_press();

        change(self);
        // The bars around the lists follow the code size, so the next frame lays them out in
        // other viewports than the last; the grid works those out, for the new code size and
        // density.
        let grid = self.grid();
        let presentation = self.presentation_in(&grid);
        let rebuilt = presentation != self.presented
            || self.folds.approved != approved_before
            || self.policy() != policy_before;
        if rebuilt {
            self.presented = presentation;
            // The diff's rows are new, so row and column of a selection in it mean other text.
            self.drop_selection(|selection| selection.pane == Pane::Diff);
            let remapped = self.folds.approved != approved
                || self.policy() != policy
                || self.presented.view != view
                || self.presented.layout != layout;
            self.pending_nav
                .set_landing(super::selected::ViewLanding::Transition {
                    before,
                    diff,
                    remapped,
                });
            self.request_layout();
        } else {
            // Every list back at its row, within the new extent. Rows laid out with other folds
            // are other rows, so the diff's line is found again by what it showed.
            let top = before.row_on_screen(diff.row);
            let source = match top.map(|row| RowKey::of(&before, row)) {
                Some(key)
                    if self.folds.approved != approved
                        || self.policy() != policy
                        || self.presented.view != view
                        || self.presented.layout != layout =>
                {
                    key.find(&self.rows).or(top.map(|row| row.source))
                }
                _ => top.map(|row| row.source),
            };
            let diff = source.map_or_else(DiffAnchor::default, |source| DiffAnchor {
                top: Anchor {
                    row: source,
                    ..diff
                },
                start: same_start(&before, diff.row, &self.rows, source),
            });
            // Done with the rows the place was taken on, so rewrapping below changes the rows in
            // place rather than copying them.
            drop(before);
            let rows = self.scroll_rows(frame::List::Diff);
            self.diff_scroll.jump(frame::clamp(
                diff_offset(&self.rows, diff),
                rows,
                grid.viewports.diff,
            ));
        }
        let Viewports {
            buffer: buffer_viewport,
            tree: tree_viewport,
            ..
        } = grid.viewports;
        let rows = self.visible_tree().len();
        self.tree_scroll
            .jump(frame::clamp(tree.offset(tree.row), rows, tree_viewport));
        let rows = self.list_rows(frame::List::Buffer);
        self.buffer_scroll.jump(frame::clamp(
            buffer.offset(buffer.row),
            rows,
            buffer_viewport,
        ));
        self.text.clamp_to_extent();
        self.unified_text.clamp_to_extent();
        // A wrap turned on or off, or a code size that changes the room, lays the rows out on
        // screen again.
        self.follow_wrap();
    }

    /// `Ctrl+=`, `Ctrl+-` and `Ctrl+0`: the code size, kept to a sane range.
    pub(super) fn set_code_size(&mut self, size: f32) {
        self.transition(|this| {
            this.code_size = size.clamp(ZOOM_RANGE.start, ZOOM_RANGE.end);
        });
        self.set_status(format!(
            "Code size {:.0} pt.",
            look::points_of(self.code_size)
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Side by side shows only while each half has room for its fewest cells; unified always
    /// shows as asked.
    #[test]
    fn side_by_side_falls_back_when_narrow() {
        assert_eq!(
            effective_layout(DiffLayout::SideBySide, MIN_HALF_CELLS),
            DiffLayout::SideBySide
        );
        assert_eq!(
            effective_layout(DiffLayout::SideBySide, MIN_HALF_CELLS - 0.01),
            DiffLayout::Unified
        );
        assert_eq!(
            effective_layout(DiffLayout::Unified, 200.0),
            DiffLayout::Unified
        );
    }

    /// A place found again by what its row shows, in rows laid out with approved hunks shown
    /// and then folded: a header stays its header, and a line that folds away gives way to
    /// its unit's header.
    #[test]
    fn row_keys_find_their_line_in_rows_laid_out_anew() {
        use crate::rows::{Folds, FullText, build, present};
        use std::collections::HashMap;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let review = review_core::demo::prepare(
            &review_core::demo::DemoPaths::under(dir.path()),
            &review_core::demo::fixture_dir(),
            review_core::demo::DemoRequest::Fresh,
        )
        .unwrap();
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let units = view.units_of_file("src/engine.rs");
        review
            .mark(&view, &units, review_core::MarkVerdict::Accepted)
            .unwrap();
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let engine = std::fs::read_to_string(
            review_core::demo::fixture_dir().join("trees/head-1/src/engine.rs"),
        )
        .unwrap();
        let lay_out = |approved| {
            let folds = Folds {
                texts: HashMap::from([(
                    "src/engine.rs".to_owned(),
                    Arc::new(FullText::new(&engine)),
                )]),
                single_file: true,
                approved,
                ..Folds::default()
            };
            present(
                build(&crate::rows::Source::Verified(view), &units, &folds),
                Presentation::default(),
            )
        };
        let shown = lay_out(Approved::Shown);
        let folded = lay_out(Approved::Folded);

        let unit = folded.hunks[1].unit;
        let header = RowKey::of(&folded, &folded.rows[folded.unit_rows[&unit]]);
        assert_eq!(header.find(&shown), Some(shown.unit_rows[&unit]));

        // The unit is the engine's reflow, whose lines show once in their new layout.
        let added = shown
            .rows
            .iter()
            .find(|row| row.unit == unit && row.kind() == RowKind::Edited)
            .unwrap();
        assert_eq!(
            RowKey::of(&shown, added).find(&shown),
            Some(added.source),
            "a line finds itself"
        );
        assert_eq!(
            RowKey::of(&shown, added).find(&folded),
            Some(folded.unit_rows[&unit]),
            "a folded line gives way to its unit's header"
        );
    }

    /// An anchor keeps the row and how far into it, and puts the same row back at the top.
    #[test]
    fn anchors_keep_the_row_and_the_fraction() {
        let anchor = Anchor::at(500.5);
        assert_eq!(anchor.row, 500);
        assert!((anchor.fraction - 0.5).abs() < 1e-4);
        assert!((anchor.offset(anchor.row) - 500.5).abs() < 1e-4);
        assert_eq!(Anchor::at(-3.0), Anchor::default(), "never above the top");
    }

    /// A place kept through a change of code size comes back at the same row and fraction,
    /// within the extent worked out for the new size from the last frame: a larger font keeps
    /// it, and a smaller one, which fits more of the list, clamps it to the list's new end.
    #[test]
    fn places_survive_a_code_size_change() {
        use crate::config::Density;
        use crate::frame::{Chrome, Heights, Sizes};

        // A window whose rows are 1.6 times the code size, in whole pixels, and whose diff has
        // bars three rows tall around it.
        let scale = Scale::new(|metrics: &Metrics| {
            let row_height = (metrics.code_size * 1.6).round();
            Sizes {
                row_height,
                code_cell: metrics.code_size * 0.6,
                text_cell: metrics.code_size * 0.6,
                frame: 0.0,
                divider: 0.0,
                gutter: 0.0,
                sign: 0.0,
                marker: 0.0,
                number_room: 0.0,
                half_slack: 0.0,
                note_spacing: 0.0,
                page_context: 0.0,
                chrome: Chrome {
                    code: 3.0 * row_height,
                    ..Chrome::default()
                },
                panel_row_height: row_height,
            }
        });
        // Laid out at 17.333 pixels, rows 28 pixels tall: an 840-pixel window less 84 of bars.
        let geometry = Geometry {
            laid_out: 17.333_334,
            heights: Heights {
                diff: Some(756.0),
                ..Heights::default()
            },
            ..Geometry::default()
        };
        let viewport = |code_size| {
            let metrics = Metrics {
                code_size,
                density: Density::Normal,
                panel: None,
            };
            geometry.grid(&scale, &metrics).viewports.diff
        };
        let place = Anchor::at(60.5);
        let restore = |code_size| frame::clamp(place.offset(place.row), 100, viewport(code_size));
        assert_eq!(restore(26.666_666), 60.5, "a larger font keeps the place");
        // Rows 16 pixels tall: 792 pixels hold 49.5 of them, so the list ends at 50.5.
        assert_eq!(restore(10.0), 50.5, "a smaller font ends the list sooner");
    }

    /// An anchor taken from pixels rounds as the pixel quotient always did, so a place kept
    /// through a change of row height lands on the same pixel: 468 pixels down rows 28 tall,
    /// back in rows 28 tall, is 467.99997 pixels, not 468.
    #[test]
    fn anchors_round_as_pixel_quotients() {
        let anchor = Anchor::at(f64::from(468.0_f32) / 28.0);
        let pixels = anchor.offset(anchor.row) * 28.0;
        assert_eq!(scroll::narrow(pixels), 467.999_97);
    }
}
