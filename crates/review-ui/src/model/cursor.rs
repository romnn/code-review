//! The diff's place and what that place resolves to in the installed rows.

use std::ops::Range;

use review_core::Side;

use super::selected::Destination;
use super::{Find, Mode, Model};
use crate::find::{Match, Spot};
use crate::rows::{Cell, Hunk, Layout, Row, RowKind};
use crate::text::Column;

#[derive(Debug, Clone, Default)]
pub(super) enum On {
    Hunk(Hunk),
    Line(LineAt),
    File(String),
    /// The selected entry of a data view whose entries preface the file's text, as a
    /// lockfile's packages do in the file view; the entry itself is the data view's.
    Entry,
    #[default]
    Nothing,
}

/// A line of code the cursor is on: where it is, what it says, and which of its search matches
/// the cursor is on when a search put it there.
#[derive(Debug, Clone)]
pub(super) struct LineAt {
    pub(super) line: CodeLine,
    pub(super) text: String,
    pub(super) nth: Option<usize>,
}

#[derive(Debug, Clone)]
pub(super) struct CodeLine {
    pub(super) path: String,
    pub(super) side: Side,
    pub(super) line: usize,
}

/// The diff cursor projected into the currently installed layout.
#[derive(Debug, Default)]
pub(super) struct Target {
    /// The file section the cursor is in.
    pub(super) file: Option<usize>,
    /// The hunk review keys act on.
    hunk: Option<usize>,
    rows: Option<Range<usize>>,
}

impl Target {
    /// The screen rows of the cursor's place.
    pub(super) fn rows(&self) -> Option<&Range<usize>> {
        self.rows.as_ref()
    }
}

#[derive(Debug, Default)]
pub(super) struct DiffCursor {
    pub(super) on: On,
    target: Target,
}

impl DiffCursor {
    pub(super) fn resolve(
        &mut self,
        layout: &Layout,
        hunks: &[Range<usize>],
        find: Option<&mut Find>,
    ) {
        self.target = resolve(&self.on, layout, hunks, find);
    }

    pub(super) fn clear_target(&mut self) {
        self.target = Target::default();
    }
}

impl CodeLine {
    fn number(cell: &Cell, side: Side) -> Option<usize> {
        if matches!(
            cell.kind,
            RowKind::NestedOld | RowKind::NestedNew | RowKind::NestedSame
        ) {
            return None;
        }
        match side {
            Side::Head => cell.head.as_ref().map(|head| head.line),
            Side::Base => cell.base,
        }
    }

    fn of(path: String, cell: &Cell) -> Option<Self> {
        [Side::Head, Side::Base]
            .into_iter()
            .find_map(|side| {
                let line = Self::number(cell, side)?;
                Some((side, line))
            })
            .map(|(side, line)| Self { path, side, line })
    }
}

/// The displayed columns of a row.
pub(super) const COLUMNS: [Column; 3] = [Column::Whole, Column::Left, Column::Right];

pub(super) fn cell_in<'a, 'b>(row: &'a Row<'b>, column: Column) -> Option<&'a Cell<'b>> {
    use crate::rows::Body;
    match (&row.body, column) {
        (Body::Code(cell), Column::Whole) => Some(cell),
        (Body::Pair(pair), Column::Left) => pair.left.as_ref(),
        (Body::Pair(pair), Column::Right) => pair.right.as_ref(),
        _ => None,
    }
}

/// The displayed rows of the file, using the headers that delimit its section.
fn file_rows(layout: &Layout, file: usize) -> Option<Range<usize>> {
    let start = layout.files.get(file)?.header_row;
    let end = layout
        .files
        .get(file + 1)
        .map_or(layout.row_count(), |next| next.header_row);
    Some(start..end)
}

fn file_hunks(layout: &Layout, hunks: &[Range<usize>], file: usize) -> Option<Range<usize>> {
    let rows = file_rows(layout, file)?;
    let start = layout.first_on_screen(rows.start);
    let end = layout.first_on_screen(rows.end);
    Some(
        hunks.partition_point(|rows| rows.start < start)
            ..hunks.partition_point(|rows| rows.start < end),
    )
}

fn nearest_hunk(hunks: &[Range<usize>], candidates: Range<usize>, row: usize) -> Option<usize> {
    let start = candidates.start;
    let rows = hunks.get(candidates)?;
    let at = rows.partition_point(|rows| rows.start <= row);
    [at.checked_sub(1), Some(at)]
        .into_iter()
        .flatten()
        .filter_map(|index| {
            let span = rows.get(index).filter(|span| !span.is_empty())?;
            let distance = if row < span.start {
                span.start - row
            } else {
                row.saturating_sub(span.end - 1)
            };
            Some((distance, span.start > row, start + index))
        })
        .min()
        .map(|(_, _, index)| index)
}

fn exact_hunk(hunk: &Hunk, layout: &Layout, hunks: &[Range<usize>], row: &Row) -> Option<usize> {
    if let Some(first) = row.hunk.filter(|&index| {
        layout
            .hunks
            .get(index)
            .is_some_and(|own| own.unit == hunk.unit)
    }) {
        if layout.hunks.get(first) == Some(hunk) {
            return Some(first);
        }
        if let Some(line) = hunk.at() {
            let from = layout.hunks.get(first..)?;
            let runs = from.get(..from.partition_point(|own| own.unit == hunk.unit))?;
            let position = runs.partition_point(|own| own.at().is_none_or(|at| at < line));
            if runs.get(position) == Some(hunk) {
                return Some(first + position);
            }
        }
    }

    let file = file_hunks(layout, hunks, row.file)?;
    Some(file.start + layout.hunks.get(file)?.iter().position(|own| own == hunk)?)
}

fn resolve(on: &On, layout: &Layout, hunks: &[Range<usize>], find: Option<&mut Find>) -> Target {
    let mut find = find.filter(|find| {
        find.target == Mode::Diff && layout.data.as_ref().is_none_or(|data| !data.replace_text())
    });
    if let Some(find) = &mut find {
        find.current = None;
    }
    let file_at = |path| layout.files.iter().position(|file| file.path == path);
    match on {
        // An entry is a data view's, whose stops say where it is.
        On::Nothing | On::Entry => Target::default(),
        On::File(path) => Target {
            file: file_at(path.as_str()),
            ..Target::default()
        },
        On::Hunk(hunk) => {
            let Some(row) = layout
                .unit_rows
                .get(&hunk.unit)
                .and_then(|&row| layout.row(row))
            else {
                return Target::default();
            };
            let file = row.file;
            let index = exact_hunk(hunk, layout, hunks, &row);
            let Some((hunk, rows)) = index
                .and_then(|index| Some((index, hunks.get(index)?)))
                .filter(|(_, rows)| !rows.is_empty())
            else {
                return Target::default();
            };
            Target {
                file: Some(file),
                hunk: Some(hunk),
                rows: Some(rows.clone()),
            }
        }
        On::Line(LineAt { line, text, nth }) => {
            let file = file_at(line.path.as_str());
            let mut target = Target {
                file,
                ..Target::default()
            };
            let Some(file) = file else {
                return target;
            };
            let Some((index, row, column)) = layout.entries().find_map(|(range, row)| {
                if row.file != file {
                    return None;
                }
                COLUMNS.into_iter().find_map(|column| {
                    let cell = cell_in(&row, column)?;
                    let first = CodeLine::number(cell, line.side)?;
                    let offset = line.line.checked_sub(first)?;
                    if offset >= range.len() {
                        return None;
                    }
                    let index = range.start + offset;
                    let actual = layout.row(index)?;
                    let cell = cell_in(&actual, column)?;
                    let same = if cell.deleted.is_empty() {
                        cell.code() == text
                    } else {
                        cell.own_code() == *text
                    };
                    same.then_some((index, actual, column))
                })
            }) else {
                return target;
            };
            let screen = layout.screen_rows(index);
            target.hunk = row
                .hunk
                .or_else(|| nearest_hunk(hunks, file_hunks(layout, hunks, file)?, screen.start));
            target.rows = Some(screen);
            if let Some((find, nth)) = find.zip(*nth) {
                let first = crate::find::first_in_cell(&find.matches, index, column);
                let current = first.saturating_add(nth);
                let Some(found) = find
                    .matches
                    .get(current)
                    .filter(|found| found.row == index && found.column == column)
                else {
                    return target;
                };
                find.current = Some(current);
                let row = layout.screen_row_of(
                    index,
                    usize::from(column == Column::Right),
                    found.range.start,
                );
                target.rows = Some(row..row + 1);
            }
            target
        }
    }
}

impl Model {
    /// What the diff cursor resolves to in the installed rows.
    #[must_use]
    pub(super) fn target(&self) -> &Target {
        &self.cursor.target
    }

    /// The hunk the diff keys act on.
    #[must_use]
    pub fn hunk(&self) -> Option<usize> {
        self.target().hunk
    }

    pub(super) fn go_to(&mut self, on: On) {
        self.diff_scroll.end_manual();
        self.pending_nav.set_destination(
            self.selected_layout
                .has_active()
                .then_some(Destination::Reveal),
        );
        self.set_cursor(on);
    }

    pub(super) fn set_cursor(&mut self, on: On) {
        let had_match = self.current_match().is_some();
        self.cursor.on = on;
        self.cursor
            .resolve(&self.rows, &self.hunk_rows, self.find.as_mut());
        if had_match && self.current_match().is_none() && self.status.starts_with("Match ") {
            self.set_status("");
        }
    }

    /// The place a click, a search or QA names in a displayed row.
    pub(super) fn place_of(&self, index: usize, column: Column, nth: Option<usize>) -> On {
        let Some(row) = self.rows.row(index) else {
            return On::Nothing;
        };
        let Some(section) = self.rows.files.get(row.file) else {
            return On::Nothing;
        };
        let cell = cell_in(&row, column);
        let line = || {
            let cell = cell?;
            let line = CodeLine::of(section.path.clone(), cell)?;
            Some(On::Line(LineAt {
                line,
                text: cell.own_code(),
                nth,
            }))
        };
        let hunk = || Some(On::Hunk(self.rows.hunks.get(row.hunk?)?.clone()));
        if nth.is_some() {
            line().or_else(hunk)
        } else {
            hunk().or_else(line)
        }
        .unwrap_or_else(|| On::File(section.path.clone()))
    }

    /// Whether `line` shows within hunk `at` of the installed rows.
    pub(super) fn shows_in_hunk(&self, line: &LineAt, at: usize) -> bool {
        let target = resolve(&On::Line(line.clone()), &self.rows, &self.hunk_rows, None);
        target
            .rows
            .zip(self.hunk_rows.get(at))
            .is_some_and(|(rows, hunk)| hunk.start <= rows.start && rows.end <= hunk.end)
    }

    /// The current match in the diff's text.
    pub(super) fn current_match(&self) -> Option<&Match> {
        let find = self.search_of(Mode::Diff)?;
        find.matches.get(find.current?)
    }

    /// The point from which the diff's search continues.
    pub(super) fn search_spot(&self) -> Spot {
        self.current_match().map_or_else(
            || Spot::whole(self.rows.line_at(self.cursor_start()).unwrap_or(0), 0),
            Match::start,
        )
    }

    /// The cursor's first screen row, or the reading line when it has none.
    pub(super) fn cursor_start(&self) -> usize {
        self.target()
            .rows()
            .map_or_else(|| self.reading_row(), |rows| rows.start)
    }

    fn reading_row(&self) -> usize {
        let height = self.grid().viewports.diff.unwrap_or(0.0);
        crate::scroll::whole_rows(self.diff_scroll.offset() + height * crate::scroll::READING_LINE)
            .min(self.rows.screen_len().saturating_sub(1))
    }

    /// The file section of the diff's topmost row in view, the file the code at the top of the
    /// diff comes from.
    #[must_use]
    pub(crate) fn top_file(&self) -> Option<usize> {
        let top = crate::scroll::whole_rows(self.diff_scroll.offset())
            .min(self.rows.screen_len().checked_sub(1)?);
        self.rows.row_on_screen(top).map(|row| row.file)
    }

    /// Whether the cursor's rows show in the diff.
    pub(super) fn cursor_shows(&self) -> bool {
        self.target().rows().is_some_and(|rows| {
            crate::scroll::shows(rows, self.diff_scroll.offset(), self.grid().viewports.diff)
        })
    }

    /// Hands the cursor to the file at the reading line during a manual scroll.
    pub(super) fn follow_view(&mut self) {
        if self.mode != Mode::Diff {
            return;
        }
        // Entries that preface the text hand the keys to its hunks once none of them shows.
        if self.shows_data() && (self.data_replaces_text() || self.preface_shows()) {
            self.follow_entries();
            return;
        }
        let Some(height) = self.grid().viewports.diff.filter(|&height| height > 0.0) else {
            return;
        };
        let reading = self.reading_row();
        let Some(row) = self.rows.row_on_screen(reading) else {
            return;
        };
        let file = row.file;
        let shows = |rows: &Range<usize>| {
            crate::scroll::shows(rows, self.diff_scroll.offset(), Some(height))
        };
        if self.target().file == Some(file) && self.target().rows().is_some_and(shows) {
            return;
        }
        let top = self.diff_scroll.offset();
        let bottom = top + height;
        let hunk = file_hunks(&self.rows, &self.hunk_rows, file).and_then(|file| {
            let ranges = self.hunk_rows.get(file.clone())?;
            let start =
                file.start + ranges.partition_point(|rows| crate::scroll::rows(rows.end) <= top);
            let end = file.start
                + ranges.partition_point(|rows| crate::scroll::rows(rows.start) < bottom);
            self.rows
                .hunks
                .get(nearest_hunk(&self.hunk_rows, start..end, reading)?)
        });
        let on = hunk
            .cloned()
            .map(On::Hunk)
            .or_else(|| {
                self.rows
                    .files
                    .get(file)
                    .map(|section| On::File(section.path.clone()))
            })
            .unwrap_or_default();
        self.set_cursor(on);
    }

    pub(super) fn say_no_hunk(&mut self) {
        self.set_status(self.no_hunk_message());
    }

    pub(super) fn no_hunk_message(&self) -> String {
        self.hunk_section().map_or_else(
            || "No hunk is selected.".to_owned(),
            |section| format!("No hunk is selected in {}.", section.path),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DiffLayout;

    #[test]
    fn numbered_cells_resolve_to_themselves_and_their_file() {
        let dir = tempfile::tempdir().unwrap();
        for presentation in [DiffLayout::Unified, DiffLayout::SideBySide] {
            let layout = super::super::tests::folder_match_layout(dir.path(), presentation);
            let ranges = super::super::hunk_rows(&layout);
            assert!(layout.files.len() > 1);
            for (index, row) in layout.all_rows().iter().enumerate() {
                for column in COLUMNS {
                    let Some(cell) = cell_in(row, column) else {
                        continue;
                    };
                    let file = &layout.files[row.file];
                    let Some(line) = CodeLine::of(file.path.clone(), cell) else {
                        continue;
                    };
                    let on = On::Line(LineAt {
                        line,
                        text: cell.own_code(),
                        nth: None,
                    });
                    let target = resolve(&on, &layout, &ranges, None);
                    assert_eq!(target.file, Some(row.file));
                    assert_eq!(target.rows(), Some(&layout.screen_rows(index)));
                    if let Some(hunk) = row.hunk {
                        assert_eq!(target.hunk, Some(hunk));
                    }
                    if let Some(hunk) = target.hunk {
                        assert_eq!(
                            layout.row_on_screen(ranges[hunk].start).unwrap().file,
                            row.file
                        );
                    }
                }
            }
        }
    }
}
