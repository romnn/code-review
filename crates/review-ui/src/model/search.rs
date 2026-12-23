//! `/` in every mode: in the tree it filters the files, in the diff it finds text in the diff's
//! code without leaving it, and in the buffer it finds text in the file. `n` and `N` step
//! through the matches.

use std::sync::Arc;

use super::cursor::{COLUMNS, On, cell_in};
use super::{Filter, Find, Mode, Model};
use crate::find::{self, Match, Spot};
use crate::rows::{Cell, Layout};
use crate::scroll;
use crate::text::Column;

/// The matches of `query` in the code of `cell`, row `row` in `column`. An edited line's deleted
/// text is no code to find: the line's own code is searched, and a match across deleted text
/// spans it as it shows, though only its code is painted.
fn cell_matches(row: usize, column: Column, cell: &Cell, query: &str) -> Vec<Match> {
    if cell.deleted.is_empty() {
        return find::matches([(row, column, cell.code())], query);
    }
    find::matches([(row, column, cell.own_code().as_str())], query)
        .into_iter()
        .map(|found| Match {
            range: cell.shown_at(found.range.start, true)..cell.shown_at(found.range.end, false),
            ..found
        })
        .collect()
}

impl Model {
    pub(super) fn open_find(&mut self, frame: &super::PresentedFrame) {
        match frame.mode {
            Mode::Tree if self.mode == Mode::Tree => self.open_filter(),
            Mode::Diff
                if self.mode == Mode::Diff
                    && frame.accepts_diff(self)
                    && frame.layout_generation == self.layout_generation =>
            {
                self.open_search(Mode::Diff, frame.diff_origin, frame.layout_generation);
            }
            Mode::Buffer if frame.accepts_buffer(self) => {
                if let Some((buffer, cursor)) = frame.buffer {
                    self.open_search(Mode::Buffer, Spot::whole(cursor.row, cursor.col), buffer);
                }
            }
            _ => {}
        }
    }

    /// Opens the tree's filter bar for typing, keeping the filter in effect.
    fn open_filter(&mut self) {
        let query = self
            .filter
            .as_ref()
            .map(|filter| filter.query.clone())
            .unwrap_or_default();
        self.filter = Some(Filter {
            id: self.next_field_id(),
            query,
            editing: true,
        });
    }

    /// The tree's filter query, when one narrows it.
    #[must_use]
    pub fn filter_query(&self) -> Option<&str> {
        self.filter
            .as_ref()
            .map(|filter| filter.query.as_str())
            .filter(|query| !query.is_empty())
    }

    /// Esc in the tree: clears the filter, keeping the cursor on its node.
    pub(super) fn clear_filter(&mut self) {
        if self.filter.is_none() {
            return;
        }
        self.reproject(|model| model.filter = None);
        self.reveal_tree_cursor();
    }

    /// Opens the find bar over the diff or the buffer, for typing.
    fn open_search(&mut self, target: Mode, origin: Spot, origin_projection: u64) {
        self.find = Some(Find {
            target,
            id: self.next_field_id(),
            query: String::new(),
            matches: Arc::new(Vec::new()),
            current: None,
            origin,
            origin_projection,
            editing: true,
        });
    }

    /// Finds the search's matches again in `target`'s current text, when the search is there.
    pub(super) fn refresh_find(&mut self, target: Mode) {
        self.refresh_find_at(target, None);
    }

    /// Finds matches again, with an optional match already mapped onto the new rows.
    pub(super) fn refresh_find_at(&mut self, target: Mode, current: Option<&Match>) {
        let Some(query) = self
            .find
            .as_ref()
            .filter(|find| find.target == target)
            .map(|find| find.query.clone())
        else {
            return;
        };
        let layout = &self.rows;
        let matches = match target {
            Mode::Buffer => self.buffer.as_ref().map_or_else(Vec::new, |buffer| {
                find::matches(
                    buffer
                        .lines
                        .lines
                        .iter()
                        .enumerate()
                        .map(|(row, line)| (row, Column::Whole, line.as_str())),
                    &query,
                )
            }),
            // Only code is searched, each half of a side-by-side row apart, and a lockfile's
            // packages, which stand for its text; headers and notes are not the file's text.
            Mode::Diff => {
                let mut matches = Vec::new();
                let columns = match layout.presentation.layout {
                    crate::config::DiffLayout::SideBySide => &[Column::Left, Column::Right][..],
                    crate::config::DiffLayout::Unified => &[Column::Whole][..],
                };
                for (range, entry) in layout.stored() {
                    if let Some(lines) = entry.context() {
                        for (row, text) in range.zip(lines) {
                            let hits = find::ranges(text, &query);
                            for &column in columns {
                                matches.extend(hits.iter().cloned().map(|range| Match {
                                    row,
                                    column,
                                    range,
                                }));
                            }
                        }
                    } else if let Some(note) = entry
                        .note()
                        .filter(|note| note.kind == crate::rows::RowKind::Package)
                    {
                        matches.extend(find::matches(
                            [(range.start, Column::Whole, note.text.as_str())],
                            &query,
                        ));
                    } else if let Some(row) = entry.resolve(layout, range.start, 0) {
                        for column in COLUMNS {
                            if let Some(cell) = cell_in(&row, column) {
                                matches.extend(cell_matches(range.start, column, cell, &query));
                            }
                        }
                    }
                }
                matches
            }
            Mode::Tree => Vec::new(),
        };
        if let Some(find) = &mut self.find {
            find.current = current.and_then(|found| {
                let index = matches.partition_point(|other| other.start() < found.start());
                (matches.get(index) == Some(found)).then_some(index)
            });
            find.matches = Arc::new(matches);
        }
    }

    /// Projects a data match within the same entry of the same installed snapshot.
    pub(super) fn project_data_match(&self, next: &Layout) -> Option<Match> {
        let find = self.search_of(Mode::Diff)?;
        let found = find.matches.get(find.current?)?;
        let entry = self.rows.entry_at(found.row)?;
        let before = self.rows.entry_rows(entry)?;
        let after = next.entry_rows(entry)?;
        let same_rows = before.len() == after.len()
            && before.clone().zip(after.clone()).all(|(old, new)| {
                self.rows.row(old).map(|row| row.body) == next.row(new).map(|row| row.body)
            });
        if same_rows {
            return Some(Match {
                row: after.start + (found.row - before.start),
                ..found.clone()
            });
        }

        let previous = self.rows.row(found.row)?;
        let cell = cell_in(&previous, found.column)?;
        let code = cell.own_code();
        let occurrence = cell_matches(found.row, found.column, cell, &find.query)
            .iter()
            .position(|matched| matched == found)?;
        let unique_cell = |layout: &Layout, rows: std::ops::Range<usize>| {
            let mut matching = rows
                .flat_map(|row| COLUMNS.into_iter().map(move |col| (row, col)))
                .filter(|&(row, column)| {
                    layout
                        .row(row)
                        .as_ref()
                        .and_then(|row| cell_in(row, column))
                        .is_some_and(|cell| cell.own_code() == code)
                });
            let one = matching.next()?;
            matching.next().is_none().then_some(one)
        };
        unique_cell(&self.rows, before)?;
        let (row, column) = unique_cell(next, after)?;
        let shown = next.row(row)?;
        let cell = cell_in(&shown, column)?;
        cell_matches(row, column, cell, &find.query)
            .into_iter()
            .nth(occurrence)
    }

    /// The search of `mode`, when it has one.
    #[must_use]
    pub fn search_of(&self, mode: Mode) -> Option<&Find> {
        self.find.as_ref().filter(|find| find.target == mode)
    }

    /// The match the search of `mode` is on, by index into its matches: in the buffer, the one
    /// at its cursor.
    #[must_use]
    pub fn current_match_of(&self, mode: Mode) -> Option<usize> {
        let find = self.search_of(mode)?;
        match mode {
            Mode::Buffer => {
                let cursor = self.buffer.as_ref()?.cursor;
                let at = Spot::whole(cursor.row, cursor.col);
                find.matches.binary_search_by_key(&at, Match::start).ok()
            }
            Mode::Diff | Mode::Tree => find.current,
        }
    }

    /// Whether `n` steps through matches in the diff rather than going to the next file.
    #[must_use]
    pub fn diff_search_active(&self) -> bool {
        self.search_of(Mode::Diff)
            .is_some_and(|find| !find.query.is_empty())
    }

    pub(super) fn step_presented_find(&mut self, frame: &super::PresentedFrame, forward: bool) {
        if let Some(shown) = &frame.find
            && self.find.as_ref().is_some_and(|find| {
                find.id == shown.id && Arc::ptr_eq(&find.matches, &shown.matches)
            })
        {
            self.find_step(forward, false);
        }
    }

    /// Moves to the next (or previous) match; `here` lets a match at the current place count,
    /// as when the query grows.
    pub(super) fn find_step(&mut self, forward: bool, here: bool) {
        let Some(find) = self.find.as_ref() else {
            return;
        };
        let target = find.target;
        let projection = match target {
            Mode::Diff => Some(self.layout_generation),
            Mode::Buffer => self.buffer.as_ref().map(|buffer| buffer.id),
            Mode::Tree => None,
        };
        let origin =
            (find.editing && projection == Some(find.origin_projection)).then_some(find.origin);
        let place = match target {
            Mode::Buffer => self
                .buffer
                .as_ref()
                .map(|buffer| Spot::whole(buffer.cursor.row, buffer.cursor.col)),
            Mode::Diff => Some(self.search_spot()),
            Mode::Tree => None,
        };
        // While the query is typed, every match is found from where the search started.
        let Some(place) = origin.filter(|_| here).or(place) else {
            return;
        };
        let from = if here || !forward {
            place
        } else {
            Spot {
                byte: place.byte + 1,
                ..place
            }
        };
        let Some(index) = find::next_from(&find.matches, from, forward) else {
            if !find.query.is_empty() {
                self.stands("No matches");
            }
            return;
        };
        let Some(found) = find.matches.get(index).cloned() else {
            return;
        };
        match target {
            Mode::Diff if !self.shows_data() => {
                let nth = index - find::first_in_cell(&find.matches, found.row, found.column);
                let on = self.place_of(found.row, found.column, Some(nth));
                let unnumbered = matches!(on, On::Hunk(_));
                self.go_to(on);
                self.drop_list_selection();
                if unnumbered && let Some(find) = &mut self.find {
                    find.current = Some(index);
                }
                self.reveal_match(self.match_screen(&found));
            }
            // A match selects its entry, as a click on it does.
            Mode::Diff => {
                if let Some(entry) = self.rows.entry_at(found.row) {
                    self.select_entry_at(entry);
                }
                if let Some(find) = &mut self.find {
                    find.current = Some(index);
                }
                self.reveal_match(self.match_screen(&found));
            }
            Mode::Buffer => self.set_buffer_cursor(found.row, found.range.start),
            Mode::Tree => {}
        }
    }

    fn match_screen(&self, found: &Match) -> std::ops::Range<usize> {
        let side = usize::from(found.column == Column::Right);
        let last = found.range.end.saturating_sub(1).max(found.range.start);
        self.rows.screen_row_of(found.row, side, found.range.start)
            ..self.rows.screen_row_of(found.row, side, last) + 1
    }

    /// Reveals the cursor's place after a navigation or viewport reprojection.
    pub(super) fn reveal_cursor(&mut self) {
        if let Some(found) = self.current_match() {
            self.reveal_match(self.match_screen(found));
        } else if matches!(self.cursor.on, On::Line(_)) {
            if let Some(rows) = self.target().rows().cloned() {
                self.reveal_diff_rows(rows);
            }
        } else {
            self.reveal_hunk();
        }
    }

    /// Scrolls the diff so a match on screen rows `screen` shows together with the selected
    /// hunk when both fit, else the match alone, or its start when it is taller than the diff;
    /// Space then shows the hunk before marking it.
    pub(super) fn reveal_match(&mut self, screen: std::ops::Range<usize>) {
        let viewport = self.grid().viewports.diff.unwrap_or(0.0);
        let fits = scroll::whole_rows(viewport).saturating_sub(8);
        let span = self
            .hunk()
            .and_then(|hunk| self.hunk_rows.get(hunk))
            .map(|rows| rows.start.min(screen.start)..rows.end.max(screen.end))
            .filter(|span| span.len() <= fits);
        let alone = if screen.len() <= scroll::whole_rows(viewport) {
            screen.clone()
        } else {
            screen.start..screen.start + 1
        };
        self.reveal_diff_rows(span.unwrap_or(alone));
    }

    /// Scrolls the diff so `rows` have some rows of air.
    fn reveal_diff_rows(&mut self, rows: std::ops::Range<usize>) {
        let viewport = self.grid().viewports.diff.unwrap_or(0.0);
        let top = scroll::rows(rows.start);
        let bottom = scroll::rows(rows.end);
        if let Some(target) = scroll::reveal(self.diff_scroll.target(), viewport, top, bottom, 4.0)
        {
            self.ease_diff_to(target);
        }
    }

    /// Esc in a `/` bar cancels the presented search or filter.
    pub(super) fn close_find(&mut self, frame: &super::PresentedFrame) {
        if frame.mode == Mode::Tree {
            if frame.filter == self.field_id(super::Field::Filter) {
                self.clear_filter();
            }
        } else if let Some(shown) = &frame.find
            && self.find.as_ref().is_some_and(|find| find.id == shown.id)
        {
            self.find = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use super::*;
    use crate::rows::RowKind;

    /// The bytes `start..end`, as a match or a mark covers them.
    fn span(start: usize, end: usize) -> Range<usize> {
        start..end
    }

    /// Find searches an edited line's own code: deleted text neither matches nor breaks a match,
    /// which covers it as it shows.
    #[test]
    fn find_skips_deleted_text() {
        let cell = Cell {
            kind: RowKind::Edited,
            text: "min(3220)",
            content_len: 9,
            highlights: &[span(6, 8)],
            deleted: &[span(4, 6)],
            unmarked: &[],
            head: None,
            base: None,
            quiet: false,
            moved: false,
            reviewed: None,
            source: None,
        };
        let ranges = |query: &str| -> Vec<Range<usize>> {
            cell_matches(0, Column::Whole, &cell, query)
                .into_iter()
                .map(|found| found.range)
                .collect()
        };
        assert_eq!(ranges("min(20)"), [span(0, 9)]);
        assert_eq!(ranges("32"), Vec::<Range<usize>>::new());
        assert_eq!(ranges("20"), [span(6, 8)]);
    }
}
