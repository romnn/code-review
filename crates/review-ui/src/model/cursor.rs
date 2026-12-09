//! The diff's place and what that place resolves to in the installed rows.

use std::ops::Range;

use review_core::Side;

use super::selected::Destination;
use super::{Find, Mode, Model};
use crate::find::{Match, Spot};
use crate::rows::{Cell, Hunk, Layout, RowKind};
use crate::text::Column;

#[derive(Debug, Clone, Default)]
pub(super) enum On {
    Hunk(Hunk),
    Line {
        line: CodeLine,
        text: String,
        nth: Option<usize>,
    },
    File(String),
    #[default]
    Nothing,
}

#[derive(Debug, Clone)]
pub(super) struct CodeLine {
    pub(super) path: String,
    pub(super) side: Side,
    pub(super) line: usize,
}

/// The diff cursor projected into the currently installed layout.
#[derive(Debug, Default)]
pub struct Target {
    /// The file section the cursor is in.
    pub file: Option<usize>,
    /// The hunk review keys act on.
    pub hunk: Option<usize>,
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

pub(super) fn cell_in(row: &crate::rows::Row, column: Column) -> Option<&Cell> {
    use crate::rows::Body;
    match (&row.body, column) {
        (Body::Code(cell), Column::Whole) => Some(cell),
        (Body::Pair(pair), Column::Left) => pair.left.as_ref(),
        (Body::Pair(pair), Column::Right) => pair.right.as_ref(),
        _ => None,
    }
}

fn resolve(on: &On, layout: &Layout, hunks: &[Range<usize>], find: Option<&mut Find>) -> Target {
    let mut find = find.filter(|find| find.target == Mode::Diff && layout.data.is_none());
    if let Some(find) = &mut find {
        find.current = None;
    }
    let file_at = |path| layout.files.iter().position(|file| file.path == path);
    let file_of = |rows: &Range<usize>| {
        (!rows.is_empty())
            .then(|| layout.row_on_screen(rows.start).map(|row| row.file))
            .flatten()
    };
    match on {
        On::Nothing => Target::default(),
        On::File(path) => Target {
            file: file_at(path.as_str()),
            ..Target::default()
        },
        On::Hunk(hunk) => {
            let hunk = layout.hunks.iter().position(|own| own == hunk);
            let rows = hunk.and_then(|hunk| hunks.get(hunk));
            let file = rows.and_then(file_of);
            Target {
                file,
                hunk: hunk.filter(|_| file.is_some()),
                rows: rows.filter(|_| file.is_some()).cloned(),
            }
        }
        On::Line { line, text, nth } => {
            let file = file_at(line.path.as_str());
            let mut target = Target {
                file,
                ..Target::default()
            };
            let Some((index, row, column)) =
                layout.rows.iter().enumerate().find_map(|(index, row)| {
                    if Some(row.file) != file {
                        return None;
                    }
                    let column = COLUMNS.into_iter().find(|&column| {
                        cell_in(row, column).is_some_and(|cell| {
                            CodeLine::number(cell, line.side) == Some(line.line)
                                && cell.own_code() == *text
                        })
                    })?;
                    Some((index, row, column))
                })
            else {
                return target;
            };
            let screen = layout.screen_rows(index);
            target.hunk = row.hunk.or_else(|| {
                hunks
                    .iter()
                    .enumerate()
                    .filter(|(_, rows)| file_of(rows) == file)
                    .min_by_key(|(_, rows)| {
                        let distance = if rows.start > screen.start {
                            rows.start - screen.start
                        } else {
                            screen.start.saturating_sub(rows.end.saturating_sub(1))
                        };
                        (distance, rows.start > screen.start)
                    })
                    .map(|(index, _)| index)
            });
            target.rows = Some(screen);
            if let Some((find, nth)) = find.zip(*nth)
                && let Some((current, found)) = find
                    .matches
                    .iter()
                    .enumerate()
                    .filter(|(_, found)| found.row == index && found.column == column)
                    .nth(nth)
            {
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
    pub fn target(&self) -> &Target {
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

    fn set_cursor(&mut self, on: On) {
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
        let Some(row) = self.rows.rows.get(index) else {
            return On::Nothing;
        };
        let Some(section) = self.rows.files.get(row.file) else {
            return On::Nothing;
        };
        let cell = cell_in(row, column);
        let line = || {
            let cell = cell?;
            let line = CodeLine::of(section.path.clone(), cell)?;
            Some(On::Line {
                line,
                text: cell.own_code(),
                nth,
            })
        };
        let hunk = || Some(On::Hunk(self.rows.hunks.get(row.hunk?)?.clone()));
        if nth.is_some() {
            line().or_else(hunk)
        } else {
            hunk().or_else(line)
        }
        .unwrap_or_else(|| On::File(section.path.clone()))
    }

    /// The current match in the diff's text.
    pub(super) fn current_match(&self) -> Option<&Match> {
        let find = self.search_of(Mode::Diff)?;
        find.matches.get(find.current?)
    }

    /// The point from which the diff's search continues.
    pub(super) fn search_spot(&self) -> Spot {
        self.current_match().map_or_else(
            || {
                Spot::whole(
                    self.rows
                        .screen
                        .get(self.cursor_start())
                        .map_or(0, |row| row.row),
                    0,
                )
            },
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
            .min(self.rows.screen.len().saturating_sub(1))
    }

    /// Hands the cursor to the file at the reading line during a manual scroll.
    pub(super) fn follow_view(&mut self) {
        if self.mode != Mode::Diff {
            return;
        }
        if self.shows_data() {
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
        let hunk = self
            .hunk_rows
            .iter()
            .enumerate()
            .filter(|(_, rows)| {
                shows(rows)
                    && self
                        .rows
                        .row_on_screen(rows.start)
                        .is_some_and(|row| row.file == file)
            })
            .min_by_key(|(_, rows)| {
                if reading < rows.start {
                    rows.start - reading
                } else {
                    reading.saturating_sub(rows.end)
                }
            })
            .and_then(|(hunk, _)| self.rows.hunks.get(hunk));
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
        let message = self.hunk_section().map_or_else(
            || "No hunk is selected.".to_owned(),
            |section| format!("No hunk is selected in {}.", section.path),
        );
        self.set_status(message);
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
            for (index, row) in layout.rows.iter().enumerate() {
                for column in COLUMNS {
                    let Some(cell) = cell_in(row, column) else {
                        continue;
                    };
                    let file = &layout.files[row.file];
                    let Some(line) = CodeLine::of(file.path.clone(), cell) else {
                        continue;
                    };
                    let on = On::Line {
                        line,
                        text: cell.own_code(),
                        nth: None,
                    };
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
