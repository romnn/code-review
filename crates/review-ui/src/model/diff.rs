//! The selected file's diff: moving between hunks, folding them, following moves, and the
//! eased scrolling the diff and the buffer share.

use std::time::Instant;

use super::cursor::{COLUMNS, On, cell_in};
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

    /// Whether the front end painted a row of this hunk in the last frame.
    pub(super) fn hunk_was_drawn(&self, hunk: usize) -> bool {
        self.hunk_rows.get(hunk).is_some_and(|rows| {
            !rows.is_empty()
                && !self.drawn_diff.is_empty()
                && rows.start < self.drawn_diff.end
                && rows.end > self.drawn_diff.start
        })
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

    /// `z z`: the selected hunk in the middle of the diff once, as vim's `zz` centers a line.
    pub(super) fn center_hunk(&mut self) {
        if self.entry_keys() {
            self.center_entry();
            return;
        }
        if let Some(rows) = self.target().rows().cloned() {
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

    /// `j` and `k`: the next or previous hunk, reviewed or not, across the files of a folder's
    /// diff; past the file's last or first hunk, with `[diff] cross_files`, the next or
    /// previous file in the tree's visible order, at its first or last hunk. In scroll mode
    /// they scroll the diff a line instead.
    pub(super) fn step_hunk(&mut self, forward: bool) {
        if self.layout_pending_initial() {
            self.set_view_status("The diff is still loading.");
            return;
        }
        if self.scroll_mode {
            self.scroll_diff_lines(if forward { 1.0 } else { -1.0 });
            return;
        }
        if self.entry_keys() {
            self.step_entry(forward);
            return;
        }
        let next = self.hunks_toward(forward).next();
        if let Some(hunk) = next {
            self.select_hunk(hunk);
            return;
        }
        // A folder's diff keeps to the folder, which the tree cursor stays on.
        if !self.look().cross_files || self.diff_file().is_none() {
            let end = if forward { "last" } else { "first" };
            self.set_view_status(format!("This is the {}'s {end} hunk.", self.whole()));
            return;
        }
        let Some(path) = self
            .adjacent_file(forward)
            .and_then(|position| self.visible_tree().get(position).copied())
            .and_then(|index| self.tree.get(index))
            .map(|node| node.path.clone())
        else {
            self.set_view_status(if forward {
                "This is the last hunk of the last file."
            } else {
                "This is the first hunk of the first file."
            });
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
        self.set_status(format!("On to {path}."));
    }

    /// `]` and `[`: the next or previous hunk that needs the reviewer; past the file's last or
    /// first one, with `[diff] cross_files`, the next or previous file that needs the reviewer,
    /// at its first or last such hunk, around the end of the tree.
    pub(super) fn step_open_hunk(&mut self, forward: bool) {
        if self.layout_pending_initial() {
            self.set_view_status("The diff is still loading.");
            return;
        }
        // A data view has no hunks to step through.
        if self.entry_keys() {
            self.set_status(
                "The data view has no hunks to step through: Space approves what it shows \
                 whole, and Enter shows an entry's hunk in the text.",
            );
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
            let others = (0..self.rows.hunks.len())
                .any(|hunk| Some(hunk) != self.hunk() && self.hunk_open(hunk));
            let whole = self.whole();
            let next = self.next_open_file();
            let folded = (!others).then(|| self.folded_open_file()).flatten();
            let status = match (
                others,
                self.hunk().is_some_and(|hunk| self.hunk_open(hunk)),
                next,
            ) {
                _ if let Some(path) = folded => {
                    format!("{path} still needs review; its hunks are folded.")
                }
                (true, _, _) if forward => {
                    "No hunk further down needs review; some further up still do.".to_owned()
                }
                (true, _, _) => {
                    "No hunk further up needs review; some further down still do.".to_owned()
                }
                (false, true, Some(path)) => {
                    format!("This is the {whole}'s last hunk to review; {path} is next.")
                }
                (false, true, None) => "This is the last hunk left to review.".to_owned(),
                (false, false, Some(path)) => {
                    format!("This {whole} is done; {path} is next to review.")
                }
                (false, false, None) => "Nothing left to review.".to_owned(),
            };
            self.set_view_status(status);
            return;
        }
        let Some(path) = self.open_file_toward(forward) else {
            self.set_view_status(if self.open_hunk_after(None).is_some() {
                if forward {
                    "No other file needs review; this one still has hunks to review further up."
                } else {
                    "No other file needs review; this one still has hunks to review further down."
                }
            } else {
                "Nothing left to review."
            });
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
        self.set_status(format!("On to {path}, which needs review."));
    }

    /// What the diff shows, as its messages name it: a folder's diff or a file's.
    pub(super) fn whole(&self) -> &'static str {
        if self.folder.is_some() && self.diff_file().is_none() {
            "folder"
        } else {
            "file"
        }
    }

    /// `s`, or `a` as lazygit switches between hunks and lines: scroll mode on or off, where `j`
    /// and `k` scroll the diff a line instead of moving between hunks.
    pub(super) fn toggle_scroll_mode(&mut self) {
        self.scroll_mode = !self.scroll_mode;
        self.scrolled_from = self.scroll_mode.then(|| self.cursor.on.clone());
        self.set_status(if self.scroll_mode {
            "Scroll mode: j and k scroll a line; s stays here, Esc goes back to where you started."
        } else {
            "j and k move between hunks again."
        });
    }

    /// Esc in scroll mode: returns to the place where scrolling began.
    pub(super) fn leave_scroll_mode(&mut self) {
        self.scroll_mode = false;
        if let Some(from) = self.scrolled_from.take() {
            self.go_to(from);
        }
        self.reveal_cursor();
        self.set_status("Back where scrolling began; j and k move between hunks again.");
    }

    /// Ctrl+D and Ctrl+U: scroll half a page in the diff or the buffer.
    pub(super) fn half_page(&mut self, forward: bool) {
        let viewports = self.grid().viewports;
        if self.mode == Mode::Buffer {
            let rows = scroll::whole(scroll::narrow(viewports.buffer.unwrap_or(0.0)) / 2.0).max(1);
            self.move_buffer_cursor_by(if forward {
                rows.cast_signed()
            } else {
                -rows.cast_signed()
            });
            return;
        }
        let half = viewports.diff.unwrap_or(0.0) / 2.0;
        self.manual_diff_to(self.diff_scroll.target() + if forward { half } else { -half });
    }

    /// `za`: folds or unfolds the selected hunk. An approved hunk is folded by default, so
    /// unfolding it records that the reviewer opened it.
    pub(super) fn toggle_fold(&mut self) {
        if self.installed_view().is_none() {
            return;
        }
        let Some(hunk) = self.hunk().and_then(|hunk| self.rows.hunks.get(hunk)) else {
            self.say_no_hunk();
            return;
        };
        let destination = Destination::Unit {
            unit: hunk.unit,
            line: hunk.at(),
        };
        let units = self.hunk_units();
        let Some(laid) = self.laid_out() else {
            return;
        };
        let Some(view) = laid.source() else {
            return;
        };
        let folded = units.iter().all(|&unit| self.folds.is_folded(&view, unit));
        for unit in units {
            if folded {
                self.folds.units.remove(&unit);
                self.folds.opened.insert(unit);
            } else {
                self.folds.opened.remove(&unit);
                self.folds.units.insert(unit);
            }
        }
        self.pending_nav.set_destination(Some(destination));
        self.request_layout();
    }

    /// Enter in the diff: follows the selected hunk's move to its other end, expands a
    /// collapsed unit to show its code, or else folds or unfolds the hunk, so an approved
    /// hunk's code shows without `z a`, where a folder's diff opens the selected hunk's file.
    ///
    /// A hunk with several moves follows them in the order its rows show them: the first, and
    /// on each Enter on that hunk again, the next.
    pub(super) fn diff_activate(&mut self) {
        if self.layout_pending_initial() {
            self.set_view_status("The diff is still loading.");
            return;
        }
        if self.shows_data() {
            self.activate_entry();
            return;
        }
        let Some(rows) = self
            .hunk()
            .and_then(|hunk| self.hunk_rows.get(hunk))
            .map(|screen| self.rows.rows_on_screen(screen.clone()))
        else {
            self.say_no_hunk();
            return;
        };
        let mut links: Vec<crate::rows::Link> = Vec::new();
        for row in self.rows.rows.get(rows.clone()).unwrap_or_default() {
            if let Some(link) = row.note().and_then(|note| note.link.as_ref())
                && !links.iter().any(|known| known.id == link.id)
            {
                links.push(link.clone());
            }
        }
        if !links.is_empty() {
            let hunk = self
                .hunk()
                .and_then(|hunk| self.rows.hunks.get(hunk))
                .map(|hunk| hunk.unit);
            let next = match self.followed {
                Some((followed, at)) if Some(followed) == hunk => (at + 1) % links.len(),
                _ => 0,
            };
            self.followed = hunk.map(|hunk| (hunk, next));
            if let Some(link) = links.get(next) {
                self.follow(link);
                if links.len() > 1 {
                    let status = format!(
                        "{} It is move {} of {}; Enter on that hunk again follows the next.",
                        self.status,
                        next + 1,
                        links.len()
                    );
                    self.set_status(status);
                }
            }
            return;
        }
        let expand = self
            .rows
            .rows
            .get(rows)
            .unwrap_or_default()
            .iter()
            .find_map(|row| match row.note()?.fold {
                Some(Fold::Expand(unit)) => Some(unit),
                _ => None,
            });
        if let Some(unit) = expand {
            if !self.folds.expanded.remove(&unit) {
                self.folds.expanded.insert(unit);
            }
            self.rebuild();
        } else if self.diff_file().is_none() && self.folder.is_some() {
            self.open_from_folder(false);
        } else {
            self.toggle_fold();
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
        let place = &link.place;
        self.set_status(format!(
            "Followed the move to {}:{}–{}.",
            place.path, place.line, place.end_line
        ));
    }

    /// Selects the hunk holding the end of a move that `link` names, with the move's note there
    /// in view, which may stand far into a tall hunk.
    pub(super) fn land_on_link(&mut self, link: &crate::rows::Link) {
        if let Some(hunk) = self.rows.hunk_of(link.unit, None) {
            self.select_hunk(hunk);
        }
        let note = self.rows.rows.iter().position(|row| {
            row.unit == link.unit
                && row
                    .note()
                    .and_then(|note| note.link.as_ref())
                    .is_some_and(|other| other.id == link.id)
        });
        if let Some(row) = note
            && let Some(target) =
                self.stop_target(&self.rows.screen_rows(row), self.diff_scroll.target())
        {
            self.ease_diff_to(target);
        }
    }

    /// Expands the gap at `row` by a step of unchanged lines, as a click on it does.
    pub fn expand_gap(&mut self, row: usize) {
        if !self.settings.mouse.navigate {
            return;
        }
        let Some(Fold::Gap { file, at }) = self.rows.rows.get(row).and_then(|row| row.note()?.fold)
        else {
            return;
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
    /// stays, as the tree's cursor does, and says so.
    pub(super) fn step_file(&mut self, forward: bool) {
        if self.mode == Mode::Diff && self.diff_search_active() {
            self.find_step(forward, false);
            return;
        }
        let Some(position) = self.adjacent_file(forward) else {
            self.set_status(if forward {
                "This is the last file."
            } else {
                "This is the first file."
            });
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
                .map(|row| super::present::RowKey::of(&self.rows, row));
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

    /// `Y`: copies the selected hunk's first unit ID, which the CLI and notes use.
    pub(super) fn yank_unit_id(&mut self) {
        if let Some(unit) = self.hunk_units().first().copied() {
            self.effect(Effect::Copy(unit.to_string()));
            self.set_status(format!("Copied {unit}."));
        } else {
            self.say_no_hunk();
        }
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

    /// The row kinds a click can expand: gaps between hunks.
    #[must_use]
    pub(crate) fn is_gap(&self, row: usize) -> bool {
        self.rows
            .rows
            .get(row)
            .is_some_and(|row| row.kind() == RowKind::Gap)
    }

    /// Goes to the next row containing `text`, wrapping around, for QA mode's `find`.
    ///
    /// # Errors
    ///
    /// Says so when no row contains `text`.
    pub fn select_hunk_containing(&mut self, text: &str) -> Result<(), String> {
        let count = self.rows.rows.len();
        let from = self
            .rows
            .screen
            .get(self.cursor_start())
            .map_or(0, |row| row.row);
        let (row, column) = (1..=count)
            .map(|step| (from + step) % count.max(1))
            .find_map(|index| {
                let row = self.rows.rows.get(index)?;
                let column = COLUMNS
                    .into_iter()
                    .find(|&column| {
                        cell_in(row, column).is_some_and(|cell| cell.text.contains(text))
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
