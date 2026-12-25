//! The selected file's diff: moving between hunks, folding them, following moves, and the
//! eased scrolling the diff and the buffer share.

use std::time::Instant;

use review_core::{Tagged, UnitId};

use super::cursor::{COLUMNS, On, cell_in};
use super::marks::{Save, UnitCopied, UnitCopy};
use super::presented::{DiffActivation, PresentedFrame};
use super::selected::Destination;
use super::{Effect, GAP_STEP, Mode, Model};
use crate::config::{DiffLayout, HunkPosition};
use crate::frame::List;
use crate::rows::{Fold, RowKind};
use crate::scroll;
use crate::state::{self, Progress};

impl Model {
    /// Selects hunk `hunk` of the shown file and scrolls it into view.
    pub(super) fn select_hunk(&mut self, hunk: usize) {
        let Some(hunk) = self
            .rows
            .hunks
            .get(hunk)
            .or_else(|| self.rows.hunks.last())
            .cloned()
        else {
            return;
        };
        self.go_to(On::Hunk(hunk));
        self.drop_list_selection();
        self.reveal_hunk();
    }

    /// Selects hunk `hunk` of a file that just came to show and puts it in view at once, where
    /// [`Self::reveal_hunk`] would ease it: nothing on screen leads from the file before to
    /// this one, so a glide from the file's remembered place to the hunk would only read as a
    /// second jump.
    pub(super) fn select_hunk_at_once(&mut self, hunk: usize) {
        let Some(hunk) = self
            .rows
            .hunks
            .get(hunk)
            .or_else(|| self.rows.hunks.last())
            .cloned()
        else {
            return;
        };
        self.go_to(On::Hunk(hunk));
        self.drop_list_selection();
        if let Some(target) = self.hunk_target(self.diff_scroll.offset()) {
            let viewport = self.grid().viewports.diff;
            self.diff_scroll.stop();
            self.diff_scroll.jump(crate::frame::clamp(
                target,
                self.scroll_rows(List::Diff),
                viewport,
            ));
        }
    }

    /// Scrolls the selected hunk into view where `[diff] hunk_position` puts it: its start a
    /// fifth down unless it already shows clear of the edges, so the code before it, the hunk
    /// and what follows show and a long hunk is read from its beginning; or in the middle,
    /// every time.
    pub(super) fn reveal_hunk(&mut self) {
        if let Some(target) = self.hunk_target(self.diff_scroll.target()) {
            self.ease_diff_to(target);
        }
    }

    /// Scrolls the selected hunk into view as the hunk keys do, and then its row of zero-based
    /// `line` of `side`, with as much of the hunk as fits, as a search match shows, where the
    /// hunk is too tall to show it from its start.
    pub(super) fn reveal_line(&mut self, side: review_core::Side, line: usize) {
        self.reveal_hunk();
        let hunk_rows = self.hunk().and_then(|hunk| self.hunk_rows.get(hunk));
        let screen = self
            .rows
            .row_of_line(side, line)
            .map(|(row, half)| self.rows.screen_row_of(row, half, 0))
            .filter(|screen| hunk_rows.is_some_and(|rows| rows.contains(screen)));
        if let Some(screen) = screen {
            self.reveal_match(screen..screen + 1);
        }
    }

    /// Where the diff first shows a file: its selected hunk at the reading line, or in the
    /// middle, wherever it starts; `None` before the diff is laid out.
    pub(super) fn hunk_landing(&self) -> Option<f64> {
        let rows = self.hunk_rows.get(self.hunk()?)?;
        let viewport = self.grid().viewports.diff.filter(|&rows| rows > 0.0)?;
        let (top, bottom) = (scroll::rows(rows.start), scroll::rows(rows.end));
        let target = match self.look().hunk_position {
            HunkPosition::Margin => scroll::reading(viewport, top, scroll::READING_LINE),
            HunkPosition::Center => scroll::centered(viewport, top, bottom, scroll::READING_LINE),
        };
        Some(crate::frame::clamp(
            target,
            self.scroll_rows(List::Diff),
            Some(viewport),
        ))
    }

    /// Where the diff goes to show the selected hunk from `offset`, or `None` where it stays.
    pub(super) fn hunk_target(&self, offset: f64) -> Option<f64> {
        self.stop_target(self.hunk_rows.get(self.hunk()?)?, offset)
    }

    /// Where the diff goes to show the stop on screen rows `rows`, a hunk or a data view's
    /// entry, from `offset`, as `[diff] hunk_position` puts a hunk; `None` where it stays.
    pub(super) fn stop_target(&self, rows: &std::ops::Range<usize>, offset: f64) -> Option<f64> {
        // A list not laid out yet has no height, and reveals as well as it can.
        let viewport = self.grid().viewports.diff.unwrap_or(0.0);
        let (top, bottom) = (scroll::rows(rows.start), scroll::rows(rows.end));
        match self.look().hunk_position {
            HunkPosition::Margin => {
                scroll::within_margins(offset, viewport, top, bottom, scroll::READING_LINE)
            }
            HunkPosition::Center => Some(scroll::centered(
                viewport,
                top,
                bottom,
                scroll::READING_LINE,
            )),
        }
    }

    pub(super) fn center_presented_hunk(&mut self, frame: &super::PresentedFrame) {
        let rows = if let Some(entry) = frame.data_entry {
            (frame.layout_generation == self.layout_generation)
                .then(|| self.rows.entry_screen_rows(entry))
                .flatten()
        } else {
            frame
                .hunk()
                .and_then(|hunk| self.rows.hunks.iter().position(|row| row == hunk))
                .and_then(|index| self.hunk_rows.get(index).cloned())
        };
        if let Some(rows) = rows {
            self.center_rows(&rows);
        }
    }

    /// The stop on screen rows `rows` in the middle of the diff once.
    pub(super) fn center_rows(&mut self, rows: &std::ops::Range<usize>) {
        let viewport = self.grid().viewports.diff.unwrap_or(0.0);
        let target = scroll::centered(
            viewport,
            scroll::rows(rows.start),
            scroll::rows(rows.end),
            scroll::READING_LINE,
        );
        self.ease_diff_to(target);
    }

    /// `j` and `k` in the diff: scrolls `lines` rows, down when positive, and the selected hunk
    /// follows the view.
    pub(super) fn scroll_diff_lines(&mut self, lines: f64) {
        self.manual_diff_to(self.diff_scroll.target() + lines);
    }

    /// Among `stops`, the screen rows of each hunk or entry, the one on screen nearest the
    /// reading line, when stop `selected` is neither on screen nor where an eased scroll is
    /// taking the diff; `None` where the selection stays.
    pub(super) fn nearest_stop(
        &self,
        stops: &[std::ops::Range<usize>],
        selected: usize,
    ) -> Option<usize> {
        let viewport = self.grid().viewports.diff.filter(|&rows| rows > 0.0)?;
        let top = self.diff_scroll.offset();
        let shown = |rows: &std::ops::Range<usize>, offset: f64| {
            scroll::shows(rows, offset, Some(viewport))
        };
        if stops
            .get(selected)
            .is_none_or(|rows| shown(rows, top) || shown(rows, self.diff_scroll.target()))
        {
            return None;
        }
        let reading = top + viewport * scroll::READING_LINE;
        let distance = |rows: &std::ops::Range<usize>| {
            let (start, end) = (scroll::rows(rows.start), scroll::rows(rows.end));
            if reading < start {
                start - reading
            } else if reading >= end {
                reading - end
            } else {
                0.0
            }
        };
        stops
            .iter()
            .enumerate()
            .filter(|(_, rows)| shown(rows, top))
            .min_by(|(_, first), (_, second)| distance(first).total_cmp(&distance(second)))
            .map(|(stop, _)| stop)
    }

    /// Steps to the next text hunk, continuing across files when configured.
    pub(super) fn step_hunk(&mut self, forward: bool) {
        if self.layout_pending_initial() {
            self.stands("Still loading");
            return;
        }
        let next = self.hunks_toward(forward).next();
        if let Some(hunk) = next {
            self.select_hunk(hunk);
            return;
        }
        // A folder's diff keeps to the folder, which the tree cursor stays on.
        if !self.look().cross_files || self.diff_file().is_none() {
            return;
        }
        let Some(path) = self
            .adjacent_file(forward)
            .and_then(|position| self.visible_tree().get(position).copied())
            .and_then(|index| self.tree.get(index))
            .map(|node| node.path.clone())
        else {
            return;
        };
        self.show_file(&path);
        let target_hunk = if forward { 0 } else { usize::MAX };
        if self.layout_pending_initial() {
            self.pending_nav
                .set_destination(Some(Destination::SelectHunkAtOnce(target_hunk)));
        } else {
            self.select_hunk_at_once(target_hunk);
        }
    }

    /// `]` and `[`: the next or previous hunk that needs the reviewer; past the file's last or
    /// first one, with `[diff] cross_files`, the next or previous file that needs the reviewer,
    /// at its first or last such hunk, around the end of the tree.
    pub(super) fn step_open_hunk(&mut self, forward: bool) {
        if self.layout_pending_initial() {
            self.stands("Still loading");
            return;
        }
        let here = self
            .hunks_toward(forward)
            .find(|&hunk| self.hunk_open(hunk));
        if let Some(hunk) = here {
            self.select_hunk(hunk);
            return;
        }
        if !self.look().cross_files || self.diff_file().is_none() {
            self.say_nothing_toward(forward);
            return;
        }
        let Some(path) = self.open_file_toward(forward) else {
            self.say_nothing_toward(forward);
            return;
        };
        self.show_file(&path);
        if self.layout_pending_initial() {
            self.pending_nav
                .set_destination(Some(Destination::SelectOpenHunk { forward }));
        } else {
            let hunk = if forward {
                self.open_hunk_after(None)
            } else {
                self.open_hunk_before(usize::MAX)
            };
            self.select_hunk_at_once(hunk.unwrap_or(0));
        }
    }

    /// Answers `]`, or `[`, which found no hunk that needs the reviewer: whether one is left the
    /// other way in the diff, or folded, or nowhere in the review.
    fn say_nothing_toward(&mut self, forward: bool) {
        let others = (0..self.rows.hunks.len())
            .any(|hunk| Some(hunk) != self.hunk() && self.hunk_open(hunk));
        let how = if others && forward {
            "More to review above"
        } else if others {
            "More to review below"
        } else if self.folded_open_file().is_some() {
            super::marks::FOLDED_LEFT
        } else if self.next_open_file().is_none()
            && !self.hunk().is_some_and(|hunk| self.hunk_open(hunk))
        {
            "All reviewed"
        } else {
            return;
        };
        self.stands(how);
    }

    /// `s`, or `a` as lazygit switches between hunks and lines: scroll mode on or off, where `j`
    /// and `k` scroll the diff a line instead of moving between hunks.
    pub(super) fn toggle_scroll_mode(&mut self) {
        self.scroll_mode = !self.scroll_mode;
        self.scrolled_from = self.scroll_mode.then(|| self.cursor.on.clone());
    }

    /// Esc in scroll mode: returns to the place where scrolling began.
    pub(super) fn leave_scroll_mode(&mut self, from: Option<&On>) {
        self.scroll_mode = false;
        self.scrolled_from = None;
        if let Some(from) = from {
            self.go_to(from.clone());
        }
        self.reveal_cursor();
    }

    /// Ctrl+D and Ctrl+U: scroll half a page in the diff or the buffer.
    pub(super) fn half_page(&mut self, forward: bool) {
        let viewports = self.grid().viewports;
        let half = viewports.diff.unwrap_or(0.0) / 2.0;
        self.manual_diff_to(self.diff_scroll.target() + if forward { half } else { -half });
    }

    pub(super) fn half_page_buffer(&mut self, forward: bool) {
        let viewport = self.grid().viewports.buffer.unwrap_or(0.0);
        let rows = scroll::whole(scroll::narrow(viewport) / 2.0)
            .max(1)
            .cast_signed();
        self.move_buffer_cursor_by(if forward { rows } else { -rows });
    }

    /// `za`: folds or unfolds the selected hunk. An approved hunk is folded by default, so
    /// unfolding it records that the reviewer opened it.
    pub(super) fn toggle_fold(&mut self, hunk: &crate::rows::Hunk) {
        let destination = Destination::Unit {
            unit: hunk.unit,
            line: hunk.at(),
        };
        let unit = hunk.unit;
        if self.rows.is_folded(unit) {
            self.open_unit(unit);
        } else {
            self.folds.opened.remove(&unit);
            self.folds.units.insert(unit);
        }
        self.pending_nav.set_destination(Some(destination));
        self.request_layout();
    }

    /// Shows `unit`'s code where the reviewer folded it or it folds as approved, until it is
    /// folded again.
    pub(super) fn open_unit(&mut self, unit: review_core::UnitId) {
        self.folds.units.remove(&unit);
        self.folds.opened.insert(unit);
    }

    /// Lays the diff out to land at `destination`, a hunk of `unit`, which shows its code:
    /// unfolded where the reviewer folded it or it folds as approved, and a noise file's change
    /// expanded from its rule.
    pub(super) fn show_code(&mut self, unit: review_core::UnitId, destination: Destination) {
        self.open_unit(unit);
        let noise = self.view().is_some_and(|changes| {
            matches!(
                changes.collapse(unit),
                Ok(Some(review_core::Collapse::Noise(_)))
            )
        });
        if noise {
            self.folds.expanded.insert(unit);
        }
        self.pending_nav.set_destination(Some(destination));
        self.request_layout();
    }

    /// Enter on a noise file's change, or a click on its rule: shows the code the rule hides,
    /// or hides it again, the hunk staying selected wherever its rows move.
    ///
    /// Only what shows changes; the hunk's review state stays as it was.
    pub(super) fn toggle_expanded(&mut self, hunk: &crate::rows::Hunk) {
        let unit = hunk.unit;
        if !self.folds.expanded.remove(&unit) {
            self.folds.expanded.insert(unit);
        }
        self.pending_nav.set_destination(Some(Destination::Unit {
            unit,
            line: hunk.at(),
        }));
        self.request_layout();
    }

    /// Enter in the diff: follows the selected hunk's move to its other end, shows or hides a
    /// noise file's change, or else folds or unfolds the hunk, so an approved hunk's code shows
    /// without `z a`, where a folder's diff opens the selected hunk's file unless the hunk is
    /// folded.
    ///
    /// A hunk with several moves follows them in the order its rows show them: the first, and
    /// on each Enter on that hunk again, the next.
    pub(super) fn diff_activate(&mut self, frame: &super::PresentedFrame) {
        if frame.layout_pending {
            self.stands("Still loading");
            return;
        }
        if let Some(entry) = frame.data_entry {
            if frame.layout_generation == self.layout_generation {
                self.activate_entry(entry);
            }
            return;
        }
        let Some(hunk) = frame.hunk() else {
            self.say_no_hunk();
            return;
        };
        match &frame.activate_diff {
            DiffActivation::Follow(links) => {
                let next = match self.followed {
                    Some((followed, at)) if followed == hunk.unit => (at + 1) % links.len(),
                    _ => 0,
                };
                self.followed = Some((hunk.unit, next));
                if let Some(link) = links.get(next) {
                    self.follow(link);
                    if links.len() > 1 {
                        self.stands(format!("Move {}/{}", next + 1, links.len()));
                    }
                }
            }
            DiffActivation::Expand => self.toggle_expanded(hunk),
            DiffActivation::Open(opening) => self.open_file_from_preview(opening.clone()),
            DiffActivation::Hunk => self.toggle_fold(hunk),
        }
    }

    /// Shows the file and hunk holding the other end of a move, as `link` names it, with the
    /// move's note there in view.
    pub(super) fn follow(&mut self, link: &crate::rows::Link) {
        let Some(path) = self.view().and_then(|view| {
            view.file(link.unit)
                .ok()
                .map(|file| file.display_path().to_owned())
        }) else {
            return;
        };
        if self.diff_file() != Some(path.as_str()) {
            self.show_file(&path);
        }
        if self.layout_pending_initial() {
            self.pending_nav
                .set_destination(Some(Destination::Follow(link.clone())));
        } else {
            self.land_on_link(link);
        }
    }

    /// Selects the hunk holding the end of a move that `link` names, with the move's note there
    /// in view, which may stand far into a tall hunk.
    pub(super) fn land_on_link(&mut self, link: &crate::rows::Link) {
        if let Some(hunk) = self.rows.hunk_of(link.unit, None) {
            self.select_hunk(hunk);
        }
        let note = self.rows.entries().find(|(_, row)| {
            row.unit == link.unit
                && row
                    .note()
                    .and_then(|note| note.link.as_ref())
                    .is_some_and(|other| other.id == link.id)
        });
        if let Some((range, _)) = note
            && let Some(target) = self.stop_target(
                &self.rows.screen_rows(range.start),
                self.diff_scroll.target(),
            )
        {
            self.ease_diff_to(target);
        }
    }

    /// Opens the gap at `row`, as a click on it does: unchanged lines by a step, or the code of
    /// a hunk's rule, as Enter on it shows it.
    pub fn open_gap(&mut self, row: usize) {
        if !self.settings.mouse.navigate {
            return;
        }
        let Some(shown) = self.rows.row(row) else {
            return;
        };
        let hunk = shown
            .hunk
            .and_then(|hunk| self.rows.hunks.get(hunk))
            .cloned();
        let (file, at) = match (shown.note().and_then(|note| note.fold), hunk) {
            (Some(Fold::Gap { file, at }), _) => (file, at),
            (Some(Fold::Expand), Some(hunk)) => {
                self.toggle_expanded(&hunk);
                return;
            }
            (None, Some(hunk)) if shown.kind() == RowKind::Fold => {
                self.toggle_fold(&hunk);
                return;
            }
            _ => return,
        };
        let Some(path) = self.rows.files.get(file).map(|file| file.path.clone()) else {
            return;
        };
        self.go_to(On::File(path.clone()));
        *self.folds.gaps.entry((path, at)).or_default() += GAP_STEP;
        self.rebuild();
    }

    /// `n` and `N`: the next (or previous) file in the visible tree, or the next (or previous)
    /// match while a `/` search is in the diff.
    ///
    /// In the tree the cursor moves there and previews it, as `j` and `k` do; in the diff the
    /// file shows at its first hunk that needs the reviewer. At either end of the tree it
    /// stays, as the tree's cursor does.
    pub(super) fn step_file(&mut self, forward: bool) {
        let Some(position) = self.adjacent_file(forward) else {
            return;
        };
        if self.mode == Mode::Tree {
            self.tree_move_to(position);
            return;
        }
        let Some(path) = self
            .visible_tree()
            .get(position)
            .and_then(|&index| self.tree.get(index))
            .map(|node| node.path.clone())
        else {
            return;
        };
        self.show_file(&path);
        if self.layout_pending_initial() {
            self.pending_nav
                .set_destination(Some(Destination::SelectOpenHunk { forward: true }));
        } else if let Some(hunk) = self.open_hunk_after(None).or(self.hunk()) {
            self.select_hunk_at_once(hunk);
        }
    }

    /// The hunks strictly beyond the cursor's place, in the direction of travel.
    fn hunks_toward(&self, forward: bool) -> impl Iterator<Item = usize> {
        let count = self.hunk_rows.len();
        let boundary = if matches!(self.cursor.on, On::Hunk(_))
            && let Some(hunk) = self.hunk()
        {
            if forward { hunk + 1 } else { hunk }
        } else {
            let start = self.cursor_start();
            let end = self.target().rows().map_or(start, |rows| rows.end);
            self.hunk_rows.partition_point(|rows| {
                if forward {
                    rows.start < end
                } else {
                    rows.end <= start
                }
            })
        };
        let mut hunks = if forward {
            boundary..count
        } else {
            0..boundary
        };
        std::iter::from_fn(move || {
            if forward {
                hunks.next()
            } else {
                hunks.next_back()
            }
        })
    }

    /// The first open hunk, or the first hunk when every hunk has a verdict.
    pub(super) fn first_review_hunk(&self) -> Option<usize> {
        self.open_hunk_after(None)
            .or_else(|| (!self.rows.hunks.is_empty()).then_some(0))
    }

    /// The first hunk after `after` (or from the start) that is not approved.
    pub(super) fn open_hunk_after(&self, after: Option<usize>) -> Option<usize> {
        let start = after.map_or(0, |hunk| hunk + 1);
        (start..self.rows.hunks.len()).find(|&hunk| self.hunk_open(hunk))
    }

    /// The last hunk before `before` that is not approved.
    pub(super) fn open_hunk_before(&self, before: usize) -> Option<usize> {
        (0..before.min(self.rows.hunks.len()))
            .rev()
            .find(|&hunk| self.hunk_open(hunk))
    }

    /// Whether hunk `hunk` of the shown file still needs the reviewer: some unit of it is not
    /// approved, counting the marks still saving.
    pub(super) fn hunk_open(&self, hunk: usize) -> bool {
        self.hunk_badge(hunk)
            .is_some_and(|badge| !state::is_approved(badge))
    }

    /// The badge of hunk `hunk`: its unit's verdict still saving, else approved for a change
    /// whose approval is on its way, else where its unit stands.
    #[must_use]
    pub fn hunk_badge(&self, hunk: usize) -> Option<crate::rows::Badge> {
        let hunk = self.rows.hunks.get(hunk)?;
        let view = self.view()?;
        let pending = self.pending.contains_key(&hunk.unit);
        if !pending
            && hunk
                .change
                .as_ref()
                .is_some_and(|change| self.approving_change(change))
        {
            return Some(crate::rows::Badge::of(state::pending_standing(
                review_core::MarkVerdict::Accepted,
            )));
        }
        Some(state::badge(&view, hunk.unit, &self.pending))
    }

    /// Lays out the diff again after what it shows changed under the reviewer, as when a save
    /// lands, keeping on screen what they look at: the selected hunk where it is when it shows
    /// and is still there, or else the row at the top, wherever either went in the new rows;
    /// with neither, the offset stays.
    pub(super) fn rebuild_in_place(&mut self) {
        if self.installed_view().is_some() {
            let target = self.diff_scroll.target();
            let viewport = self.grid().viewports.diff;
            let selected = self.hunk().and_then(|hunk| {
                let rows = self
                    .hunk_rows
                    .get(hunk)
                    .filter(|rows| scroll::shows(rows, target, viewport))?;
                Some((rows.start, self.rows.hunks.get(hunk)?.clone()))
            });
            let top = super::present::diff_anchor(&self.rows, target).top;
            let top_at =
                super::present::diff_offset(&self.rows, super::present::DiffAnchor::line(top));
            let key = self
                .rows
                .row_on_screen(super::present::Anchor::at(target).row)
                .map(|row| super::present::RowKey::of(&self.rows, &row));
            self.pending_nav
                .set_landing(super::selected::ViewLanding::KeepInPlace(Box::new(
                    super::selected::InPlaceLanding {
                        target,
                        selected,
                        top,
                        top_at,
                        key,
                        select_first_entry: false,
                    },
                )));
        }
        self.request_layout();
    }

    /// Whether the shown file still needs the reviewer.
    #[must_use]
    pub fn file_open(&self) -> bool {
        self.selected.as_ref().is_some_and(|path| {
            self.tree
                .iter()
                .find(|node| &node.path == path)
                .is_some_and(|node| Progress::of(&node.counts).needs_attention())
        })
    }

    /// `Y`: copies the ID of the unit of the selected hunk, for `cr`'s commands and notes.
    ///
    /// An ID names a unit of a recorded revision, so a capture nothing recorded yet is recorded
    /// first, and the ID copied then ([`Self::unit_copied`]): the next capture recorded would
    /// take the same number, and the ID would come to name another hunk.
    pub(super) fn yank_unit_id(&mut self, frame: &PresentedFrame) {
        let Some(unit) = frame.unit else {
            self.say_no_hunk();
            return;
        };
        let Some(snapshot) = frame.snapshot.clone() else {
            self.refuse("Not copied: review not checked");
            return;
        };
        if self.replaced.is_some() {
            self.refuse("Not copied: reopen cr");
            return;
        }
        let recorded = !snapshot.history.is_provisional(snapshot.revision);
        if !recorded && self.quitting.waits() {
            self.refuse("Not copied: quitting");
            return;
        }
        self.copies += 1;
        if recorded {
            self.copy_unit_id(unit);
            return;
        }
        self.saves.push_back(Save::Copy(UnitCopy {
            unit,
            snapshot,
            copy: self.copies,
        }));
        self.next_save();
    }

    /// Takes in the capture of a unit ID recorded, or one that could not be, copies the ID
    /// unless something was copied since, and starts the next save.
    pub(super) fn unit_copied(&mut self, copied: UnitCopied) {
        let UnitCopied { copy, recorded } = copied;
        let newest = copy.copy == self.copies;
        match recorded {
            Ok(()) if newest => self.copy_unit_id(copy.unit),
            Ok(()) => {}
            Err(err) => {
                if let Some(replaced) = super::live::replaced(&err) {
                    self.stop(replaced, false);
                } else if newest {
                    self.fail(format!("Not copied: {err}"));
                }
                // The review moved on from the capture on screen, so a newer one shows.
                if matches!(err, review_core::Error::NotCurrentRevision { .. }) && self.following()
                {
                    self.capture(false);
                }
            }
        }
        self.next_save();
    }

    /// Copies the ID of `unit`, of a recorded revision, with the review's tag, as `cr show`
    /// prints it.
    fn copy_unit_id(&mut self, unit: UnitId) {
        let Some(meta) = &self.meta else {
            return;
        };
        let id = Tagged {
            id: unit,
            tag: meta.key.tag(),
        };
        self.effect(Effect::Copy(id.to_string()));
        self.notice(format!("Copied {id}"));
    }

    fn manual_diff_to(&mut self, target: f64) {
        self.pending_nav.manual_scroll();
        let count = self.scroll_rows(List::Diff);
        let viewport = self.grid().viewports.diff;
        if self.settings.front_end.capabilities().smooth_scroll {
            self.diff_scroll
                .ease_manual(target, count, viewport, Instant::now());
        } else {
            let before = self.diff_scroll.offset();
            self.diff_scroll.stop();
            self.diff_scroll.scroll_to(target, count, viewport);
            if (self.diff_scroll.offset() - before).abs() > f64::EPSILON {
                self.follow_view();
            }
        }
    }

    /// Starts or retargets the diff's eased scroll to `target` rows down, or jumps there in a
    /// front end that does not ease its scrolls.
    pub fn ease_diff_to(&mut self, target: f64) {
        let rows = self.scroll_rows(List::Diff);
        let viewport = self.grid().viewports.diff;
        if self.settings.front_end.capabilities().smooth_scroll {
            self.diff_scroll
                .ease_to(target, rows, viewport, Instant::now());
        } else {
            self.diff_scroll.scroll_to(target, rows, viewport);
        }
    }

    /// Starts or retargets the buffer's eased scroll to `target` rows down, or jumps there in a
    /// front end that does not ease its scrolls.
    pub(super) fn ease_buffer_to(&mut self, target: f64) {
        let rows = self.list_rows(List::Buffer);
        let viewport = self.grid().viewports.buffer;
        if self.settings.front_end.capabilities().smooth_scroll {
            self.buffer_scroll
                .ease_to(target, rows, viewport, Instant::now());
        } else {
            self.buffer_scroll.scroll_to(target, rows, viewport);
        }
    }

    /// Whether a click on `row` opens it: a gap of unchanged lines, or a folded hunk's.
    #[must_use]
    pub(crate) fn is_gap(&self, row: usize) -> bool {
        self.rows
            .row(row)
            .is_some_and(|row| matches!(row.kind(), RowKind::Gap | RowKind::Fold))
    }

    /// Goes to the next row containing `text`, wrapping around, for QA mode's `find`.
    ///
    /// # Errors
    ///
    /// Says so when no row contains `text`.
    pub fn select_hunk_containing(&mut self, text: &str) -> Result<(), String> {
        let count = self.rows.row_count();
        let from = self.rows.line_at(self.cursor_start()).unwrap_or(0);
        let (row, column) = (1..=count)
            .map(|step| (from + step) % count.max(1))
            .find_map(|index| {
                let row = self.rows.row(index)?;
                let column = COLUMNS
                    .into_iter()
                    .find(|&column| {
                        cell_in(&row, column).is_some_and(|cell| cell.text.contains(text))
                    })
                    .or_else(|| {
                        row.note()
                            .filter(|note| {
                                note.text.contains(text)
                                    || note.tag.as_deref().is_some_and(|tag| tag.contains(text))
                            })
                            .map(|_| crate::text::Column::Whole)
                    })?;
                Some((index, column))
            })
            .ok_or_else(|| format!("no row contains {text:?}"))?;
        self.go_to(self.place_of(row, column, None));
        self.reveal_cursor();
        Ok(())
    }

    /// Whether the diff shows side by side now, rather than only being asked to.
    #[must_use]
    pub fn side_by_side(&self) -> bool {
        self.rows.presentation.layout == DiffLayout::SideBySide
    }
}
