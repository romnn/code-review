//! `/` in every mode: in the tree it filters the files, in the diff it finds text in the diff's
//! code without leaving it, and in the buffer it finds text in the file. `n` and `N` step
//! through the matches.

use std::sync::Arc;

use super::present::RowKey;
use super::{Filter, Find, Mode, Model};
use crate::find::{self, Match, Spot};
use crate::rows::{Body, Cell, Row};
use crate::scroll;
use crate::text::Column;

/// How the active search match keeps ownership of the diff selection.
#[derive(Debug, Clone)]
pub(super) enum DiffSelection {
    /// The hunk selected by the current match in the installed layout.
    Hunk(usize),
    /// The match awaiting a replacement layout.
    Relayout(MatchAnchor),
}

/// One occurrence in a file line, independent of the layout's row and byte offsets.
#[derive(Debug, Clone)]
pub(super) struct MatchAnchor {
    row: RowKey,
    column: Column,
    code: String,
    start: usize,
}

/// Each line in `row`, with the column it shows in: one across the width, both halves of a
/// side-by-side row, or none for a note.
fn row_cells(row: &Row) -> impl Iterator<Item = (Column, &Cell)> {
    let halves = match &row.body {
        Body::Code(cell) => [(Column::Whole, Some(cell)), (Column::Whole, None)],
        Body::Pair(pair) => [
            (Column::Left, pair.left.as_ref()),
            (Column::Right, pair.right.as_ref()),
        ],
        Body::Note(_) => [(Column::Whole, None), (Column::Whole, None)],
    };
    halves
        .into_iter()
        .filter_map(|(column, cell)| Some((column, cell?)))
}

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
    /// `/`: filters the tree, or finds in the diff or the buffer, by the mode.
    pub(super) fn open_find(&mut self) {
        match self.mode {
            Mode::Tree => self.open_filter(),
            mode => self.open_search(mode),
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
    fn open_search(&mut self, target: Mode) {
        let origin = match target {
            Mode::Buffer => self.buffer.as_ref().map_or(Spot::whole(0, 0), |buffer| {
                Spot::whole(buffer.cursor.row, buffer.cursor.col)
            }),
            _ => Spot::whole(self.hunk_start().unwrap_or(0), 0),
        };
        self.find = Some(Find {
            target,
            id: self.next_field_id(),
            query: String::new(),
            matches: Arc::new(Vec::new()),
            current: None,
            origin,
            diff_selection: None,
            editing: true,
        });
    }

    /// Finds the search's matches again in `target`'s current text, when the search is there.
    pub(super) fn refresh_find(&mut self, target: Mode) {
        let Some(query) = self
            .find
            .as_ref()
            .filter(|find| find.target == target)
            .map(|find| find.query.clone())
        else {
            return;
        };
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
            // Only code is searched, each half of a side-by-side row apart; headers and notes
            // are not the file's text.
            Mode::Diff => self
                .rows
                .rows
                .iter()
                .enumerate()
                .flat_map(|(index, row)| {
                    row_cells(row)
                        .flat_map(|(column, cell)| cell_matches(index, column, cell, &query))
                        .collect::<Vec<_>>()
                })
                .collect(),
            Mode::Tree => Vec::new(),
        };
        if let Some(find) = &mut self.find {
            find.matches = Arc::new(matches);
            find.current = None;
            find.diff_selection = None;
        }
    }

    /// Keeps the active match's identity before its rows are dropped or replaced.
    pub(super) fn remember_diff_match(&mut self) {
        let Some(found) = self.selected_diff_match() else {
            return;
        };
        let anchor = self.rows.rows.get(found.row).and_then(|row| {
            let (_, cell) = row_cells(row).find(|(column, _)| *column == found.column)?;
            let deleted: usize = cell
                .deleted
                .iter()
                .take_while(|range| range.end <= found.range.start)
                .map(std::ops::Range::len)
                .sum();
            Some(MatchAnchor {
                row: RowKey::of_match(&self.rows, row, cell),
                column: found.column,
                code: cell.own_code(),
                start: found.range.start.saturating_sub(deleted),
            })
        });
        if let Some(find) = &mut self.find {
            find.current = None;
            find.diff_selection = anchor.map(DiffSelection::Relayout);
        }
    }

    /// Takes the anchor before recomputing matches in the new rows.
    pub(super) fn take_diff_match(&mut self) -> Option<MatchAnchor> {
        let find = self
            .find
            .as_mut()
            .filter(|find| find.target == Mode::Diff)?;
        match find.diff_selection.take()? {
            DiffSelection::Relayout(anchor) => Some(anchor),
            DiffSelection::Hunk(_) => None,
        }
    }

    /// Restores the same occurrence in an installed layout and selects a hunk in its file.
    pub(super) fn restore_diff_match(&mut self, anchor: &MatchAnchor) {
        let Some(find) = self.search_of(Mode::Diff) else {
            return;
        };
        let current = [anchor.column, Column::Right, Column::Whole, Column::Left]
            .into_iter()
            .find_map(|preferred| {
                let mut candidates = find.matches.iter().enumerate().filter(|(_, found)| {
                    if found.column != preferred {
                        return false;
                    }
                    self.rows.rows.get(found.row).is_some_and(|row| {
                        row_cells(row).any(|(column, cell)| {
                            column == preferred
                                && anchor.row.same_match_line(&self.rows, row, cell)
                                && cell.shown_at(anchor.start, true) == found.range.start
                                && cell.own_code() == anchor.code
                        })
                    })
                });
                let (index, found) = candidates.next()?;
                Some(
                    candidates
                        .next()
                        .is_none()
                        .then_some((index, found.clone())),
                )
            })
            .flatten();
        if let Some((index, found)) = current {
            self.select_diff_match(index, &found);
        }
    }

    /// The search of `mode`, when it has one.
    #[must_use]
    pub fn search_of(&self, mode: Mode) -> Option<&Find> {
        self.find.as_ref().filter(|find| find.target == mode)
    }

    /// Whether `n` steps through matches in the diff rather than going to the next file.
    #[must_use]
    pub fn diff_search_active(&self) -> bool {
        self.search_of(Mode::Diff)
            .is_some_and(|find| !find.query.is_empty())
    }

    /// The match that still owns the diff's hunk selection.
    fn selected_diff_match(&self) -> Option<&Match> {
        let find = self.search_of(Mode::Diff)?;
        if !matches!(find.diff_selection, Some(DiffSelection::Hunk(hunk)) if hunk == self.hunk) {
            return None;
        }
        find.matches.get(find.current?)
    }

    /// Whether the viewport is showing the match or scrolling to it.
    pub(super) fn diff_match_in_view(&self) -> bool {
        let Some(found) = self.selected_diff_match() else {
            return false;
        };
        let rows = self.match_screen_rows(found);
        let viewport = self.grid().viewports.diff;
        scroll::shows(&rows, self.diff_scroll.offset(), viewport)
            || scroll::shows(&rows, self.diff_scroll.target(), viewport)
    }

    /// A match without a hunk in its file cannot act on the previously selected hunk.
    pub(super) fn search_allows_hunk(&self) -> bool {
        self.selected_diff_match().is_none_or(|found| {
            let matched = self.rows.rows.get(found.row);
            self.hunk_rows
                .get(self.hunk)
                .and_then(|rows| self.rows.row_on_screen(rows.start))
                .zip(matched)
                .is_some_and(|(selected, matched)| selected.file == matched.file)
        })
    }

    fn match_screen_rows(&self, found: &Match) -> std::ops::Range<usize> {
        let side = usize::from(found.column == Column::Right);
        let last = found.range.end.saturating_sub(1).max(found.range.start);
        self.rows.screen_row_of(found.row, side, found.range.start)
            ..self.rows.screen_row_of(found.row, side, last) + 1
    }

    /// Moves to the next (or previous) match; `here` lets a match at the current place count,
    /// as when the query grows.
    pub(super) fn find_step(&mut self, forward: bool, here: bool) {
        let Some(find) = self.find.as_ref() else {
            return;
        };
        let target = find.target;
        let origin = find.editing.then_some(find.origin);
        let current = find
            .current
            .and_then(|index| find.matches.get(index))
            .map(find::Match::start);
        let place = match target {
            Mode::Buffer => self
                .buffer
                .as_ref()
                .map(|buffer| Spot::whole(buffer.cursor.row, buffer.cursor.col)),
            // From the current match while its hunk stays selected, else from the selected hunk.
            Mode::Diff => current
                .filter(|_| self.selected_diff_match().is_some())
                .or_else(|| self.hunk_start().map(|row| Spot::whole(row, 0)))
                .or(current),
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
        let Some(find) = self.find.as_mut() else {
            return;
        };
        let Some(index) = find::next_from(&find.matches, from, forward) else {
            if !find.query.is_empty() {
                self.set_status(if target == Mode::Diff {
                    "No matches in this diff."
                } else {
                    "No matches in this file."
                });
            }
            return;
        };
        find.current = Some(index);
        let total = find.matches.len();
        let Some(found) = find.matches.get(index).cloned() else {
            return;
        };
        self.set_status(format!("Match {} of {total}", index + 1));
        match target {
            Mode::Buffer => self.set_buffer_cursor(found.row, found.range.start),
            Mode::Diff => {
                self.select_diff_match(index, &found);
                let screen = self.match_screen_rows(&found);
                self.reveal_match(screen);
            }
            Mode::Tree => {}
        }
    }

    fn select_diff_match(&mut self, index: usize, found: &Match) {
        let screen = self.match_screen_rows(found);
        let file = self.rows.rows.get(found.row).map(|row| row.file);
        let own_hunks = self.hunk_rows.iter().enumerate().filter(|(_, rows)| {
            self.rows
                .row_on_screen(rows.start)
                .is_some_and(|row| Some(row.file) == file)
        });
        if let Some(hunk) = find::nearest_hunk(own_hunks, screen.start) {
            self.hunk = hunk;
            self.drop_list_selection();
        }
        if let Some(find) = &mut self.find {
            find.current = Some(index);
            find.diff_selection = Some(DiffSelection::Hunk(self.hunk));
        }
    }

    /// Scrolls the diff so a match on screen rows `screen` shows together with the selected
    /// hunk when both fit, else the match alone, or its start when it is taller than the diff;
    /// Space then shows the hunk before marking it.
    pub(super) fn reveal_match(&mut self, screen: std::ops::Range<usize>) {
        let viewport = self.grid().viewports.diff.unwrap_or(0.0);
        let fits = scroll::whole_rows(viewport).saturating_sub(8);
        let span = self
            .hunk_rows
            .get(self.hunk)
            .filter(|_| self.search_allows_hunk())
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

    /// Esc in a `/` bar: cancels the search, or the tree's filter.
    pub(super) fn close_find(&mut self) {
        if self.mode == Mode::Tree {
            self.reproject(|model| model.filter = None);
            self.reveal_tree_cursor();
        } else {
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
            text: "min(3220)".to_owned(),
            content_len: 9,
            highlights: vec![span(6, 8)],
            deleted: vec![span(4, 6)],
            head: None,
            base: None,
            quiet: false,
            moved: false,
            reviewed: None,
            slot: None,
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
