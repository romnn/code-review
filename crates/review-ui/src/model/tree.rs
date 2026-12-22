//! The file tree: moving through it shows each file's diff, folders fold, and files and folders
//! are approved as a whole.

use std::collections::HashSet;
use std::sync::Arc;

use review_core::UnitId;
use review_core::tree::{NodeKind, TreeNode};

use super::cursor::On;
use super::{Left, Mode, Model, Place};
use crate::frame::{List, Request};
use crate::scroll;
use crate::state::{self, Progress};

/// What a fold key says while a filter narrows the tree, whose folders all show open.
const FOLDS_WHILE_FILTERED: &str = "Folders stay open while a filter narrows the tree.";

impl Model {
    /// The indices into the tree of the nodes not hidden by a folded folder or a filter, kept
    /// until the tree, its folds or its filters change rather than recomputed for every frame.
    #[must_use]
    pub fn visible_tree(&self) -> Arc<Vec<usize>> {
        Arc::clone(&self.tree_visible)
    }

    /// Whether the tree shows only the files that still need review.
    #[must_use]
    pub fn needs_review(&self) -> bool {
        self.needs_review
    }

    /// How many of the files the `/` filter keeps the tree hides while it shows only the files
    /// that need review.
    #[must_use]
    pub fn review_hidden(&self) -> usize {
        self.tree_hidden
    }

    /// Whether a filter narrows the tree, which then shows every folder that holds a file it
    /// keeps open, whatever the folds.
    pub(super) fn tree_filtered(&self) -> bool {
        self.needs_review || self.filter_query().is_some()
    }

    /// The files the tree cursor keeps shown while the tree shows only the files that need
    /// review: the file under the cursor, or the files the tree shows of the folder under it,
    /// which stay though they are approved, until the cursor leaves them. They come from the
    /// cursor and the tree alone, so whatever the diff shows, leaving lets them go.
    fn held_files(&self) -> HashSet<String> {
        if !self.needs_review {
            return HashSet::new();
        }
        match self.tree_node() {
            Some(node) if node.kind == NodeKind::File => HashSet::from([node.path.clone()]),
            Some(node) => self
                .folder_members(&node.path)
                .unwrap_or_default()
                .into_iter()
                .collect(),
            None => HashSet::new(),
        }
    }

    /// Recomputes the visible tree nodes, `held` among them however it stands, and counts the
    /// files the review filter hides; see [`Self::reproject`].
    #[tracing::instrument(skip_all)]
    fn update_visible_tree(&mut self, held: &HashSet<String>) {
        let mut hidden = 0;
        let visible = if self.tree_filtered() {
            let needle = self.filter_query().map(str::to_ascii_lowercase);
            state::filtered(&self.tree, |node| {
                let matched = needle
                    .as_deref()
                    .is_none_or(|needle| state::matches_filter(&node.path, needle));
                // The badges' own classification: only a file whose every unit is approved
                // is done.
                let kept = matched
                    && (!self.needs_review
                        || Progress::of(&node.counts).needs_attention()
                        || held.contains(&node.path));
                hidden += usize::from(matched && !kept);
                kept
            })
        } else {
            self.compute_visible_tree()
        };
        self.tree_visible = Arc::new(visible);
        self.tree_hidden = hidden;
    }

    fn compute_visible_tree(&self) -> Vec<usize> {
        let mut visible = Vec::new();
        let mut hidden_below: Option<usize> = None;
        for (index, node) in self.tree.iter().enumerate() {
            if let Some(depth) = hidden_below {
                if node.depth > depth {
                    continue;
                }
                hidden_below = None;
            }
            visible.push(index);
            if self.folded(node) {
                hidden_below = Some(node.depth);
            }
        }
        visible
    }

    /// Projects the tree again around `change`, which changes what it shows: the tree, its
    /// folds or its filters, or with none, the node the cursor is on, which decides the file
    /// it keeps.
    ///
    /// The cursor's node is resolved in the rows before, and the cursor goes back to it; when
    /// a filter hides it, to the nearest file left, the following one on a tie; when a fold
    /// does, to the folder that holds it.
    /// It keeps its row on screen where the rows allow.
    ///
    /// With a filter before or after, the diff follows the cursor: in the files, the file it
    /// lands on shows, and no file once no row is left; rows that show again start at the
    /// first file.
    pub(super) fn reproject(&mut self, change: impl FnOnce(&mut Self)) {
        let filtered = self.tree_filtered();
        let was = self.cursor_identity();
        let before = self
            .tree_cursor
            .min(self.visible_tree().len().saturating_sub(1));
        let held = self.held_files();
        change(self);
        self.update_visible_tree(&held);
        self.restore_cursor(was.as_ref());
        if was.is_some() {
            let after = self
                .tree_cursor
                .min(self.visible_tree().len().saturating_sub(1));
            self.scroll_list_by(List::Tree, scroll::rows(after) - scroll::rows(before));
        }
        if !filtered && !self.tree_filtered() {
            return;
        }
        let Some(node) = self.tree_node() else {
            self.show_no_file();
            return;
        };
        let file = (node.kind == NodeKind::File).then(|| node.path.clone());
        if self.mode == Mode::Tree
            && let Some(path) = file
            && self.selected.as_deref() != Some(path.as_str())
        {
            self.show_file(&path);
        }
    }

    /// Puts the tree cursor on the visible node at `position`: when it leaves a file kept only
    /// for it, the tree is projected again without that file, the node it lands on kept at its
    /// row on screen.
    pub(super) fn put_cursor(&mut self, position: usize) {
        let held = self.held_files();
        let kept = !held.is_empty()
            && self.tree.iter().any(|node| {
                held.contains(&node.path) && !Progress::of(&node.counts).needs_attention()
            });
        let from = self.cursor_identity();
        self.tree_cursor = position;
        if kept && self.cursor_identity() != from {
            self.reproject(|_| {});
        }
    }

    /// Shows no file's diff, keeping where the reviewer was in the one that showed.
    fn show_no_file(&mut self) {
        if self.selected.is_none() {
            return;
        }
        self.remember_place();
        self.folder = None;
        self.wheel_momentum.stop();
        self.selected = None;
        self.drop_list_selection();
        self.pending_nav.reset();
        self.request_layout();
    }

    /// `O`: shows only the files that still need review, or every file again with its folds;
    /// turning it on keeps no file for the cursor, so only what needs review shows.
    pub(super) fn toggle_needs_review(&mut self) {
        self.reproject(|model| model.needs_review = !model.needs_review);
        self.reveal_tree_cursor();
    }

    /// The index into the tree of the node under the tree cursor.
    pub(super) fn tree_index(&self) -> Option<usize> {
        let visible = self.visible_tree();
        visible
            .get(self.tree_cursor.min(visible.len().saturating_sub(1)))
            .copied()
    }

    /// The node under the tree cursor.
    #[must_use]
    pub fn tree_node(&self) -> Option<&TreeNode> {
        let visible = self.visible_tree();
        visible
            .get(self.tree_cursor.min(visible.len().saturating_sub(1)))
            .and_then(|&index| self.tree.get(index))
    }

    /// Selects the first file that needs attention, or the first file, and puts the tree
    /// cursor on it.
    ///
    /// A file the folded folders show comes first, so a folder the reviewer folded stays
    /// folded; only when every file that needs attention is folded away does one unfold.
    pub(super) fn select_first_file(&mut self) {
        let needs_attention = |node: &&TreeNode| {
            node.kind == NodeKind::File && Progress::of(&node.counts).needs_attention()
        };
        let visible = self.visible_tree();
        // A tree that shows only the files that need review keeps to the files it shows.
        let anywhere = |want: fn(&&TreeNode) -> bool| {
            self.tree.iter().find(want).filter(|_| !self.needs_review)
        };
        let target = visible
            .iter()
            .filter_map(|&index| self.tree.get(index))
            .find(needs_attention)
            .or_else(|| anywhere(needs_attention))
            .or_else(|| {
                visible
                    .iter()
                    .filter_map(|&index| self.tree.get(index))
                    .find(|node| node.kind == NodeKind::File)
            })
            .or_else(|| anywhere(|node| node.kind == NodeKind::File))
            .map(|node| node.path.clone());
        if let Some(path) = target {
            self.show_file(&path);
        }
    }

    /// Shows `path`'s diff, keeping where the reviewer was in the file before, and moves the
    /// tree cursor to it. This is the one way the shown file changes, so the tree cursor always
    /// lands on the file whose diff shows: a filter that hides it is cleared and the folders
    /// that fold it open.
    ///
    /// A folder's diff showing in the selected file's place gives way to `path`'s.
    pub fn show_file(&mut self, path: &str) {
        // Revealing it can clear a filter, whose new tree may show the file already.
        self.reveal_in_tree(path);
        if self.folder.is_none() && self.selected.as_deref() == Some(path) {
            self.put_cursor_on_file(path);
        } else {
            self.open_file(path, super::selected::Destination::OpenFile);
        }
    }

    /// Shows `path`'s diff as [`Self::show_file`] does, laid out anew even when it shows
    /// already, landing where `destination` says, given where the reviewer left the file, once
    /// its rows are laid out.
    pub(super) fn open_file(
        &mut self,
        path: &str,
        destination: impl FnOnce(Option<Place>) -> super::selected::Destination,
    ) {
        self.reveal_in_tree(path);
        if self.folder.take().is_none() {
            self.remember_place();
        }
        self.wheel_momentum.stop();
        self.selected = Some(path.to_owned());
        self.drop_list_selection();
        self.show_selected(destination);
        // The selected file's highlights start at once, cancelling the previous file's.
        self.pump_highlights();
        self.put_cursor_on_file(path);
    }

    /// Moves the tree cursor onto the file node `path`, in view.
    fn put_cursor_on_file(&mut self, path: &str) {
        if let Some(position) = self.visible_tree().iter().position(|&index| {
            // The file node, never a folder that shares its path.
            self.tree
                .get(index)
                .is_some_and(|node| node.kind == NodeKind::File && node.path == path)
        }) {
            self.put_cursor(position);
            self.reveal_tree_cursor();
        }
    }

    /// Makes the file node `path` visible: clears a filter that hides it and unfolds the
    /// folders that hold it.
    fn reveal_in_tree(&mut self, path: &str) {
        let is_node = |node: &TreeNode| node.kind == NodeKind::File && node.path == path;
        let Some(done) = self
            .tree
            .iter()
            .find(|node| is_node(node))
            .map(|node| !Progress::of(&node.counts).needs_attention())
        else {
            return;
        };
        let hidden = !self
            .visible_tree()
            .iter()
            .any(|&index| self.tree.get(index).is_some_and(is_node));
        if !hidden {
            return;
        }
        let unmatched = self
            .filter_query()
            .is_some_and(|query| !state::matches_filter(path, &query.to_ascii_lowercase()));
        self.reproject(|model| {
            if unmatched {
                model.filter = None;
            }
            if done {
                model.needs_review = false;
            }
            // Folds apply only to a tree no filter narrows.
            if !model.tree_filtered() {
                model
                    .tree_collapsed
                    .retain(|folder| !review_core::tree::is_under(path, folder));
            }
        });
    }

    /// Builds the selected file's diff at the place the reviewer left it, as `destination` lands
    /// there.
    pub(super) fn show_selected(
        &mut self,
        destination: impl FnOnce(Option<Place>) -> super::selected::Destination,
    ) {
        let Some(path) = self.diff_file() else {
            return;
        };
        let place = self.places.get(path).cloned();
        self.pending_nav.reset();
        self.pending_nav
            .set_destination(Some(destination(place.clone())));
        self.pending_nav
            .set_landing(super::selected::ViewLanding::ShowFile { place });
        self.request_layout();
    }

    /// Remembers the selected hunk and the top row of a single file's text diff.
    pub(super) fn remember_place(&mut self) {
        if self.shows_data() || self.layout_pending_initial() {
            return;
        }
        if let Some(path) = self.diff_file().map(str::to_owned) {
            let offset = self.diff_scroll.offset();
            let top = super::present::diff_anchor(&self.rows, offset).top;
            let key = self
                .rows
                .row_on_screen(super::present::Anchor::at(offset).row)
                .map(|row| super::present::RowKey::of(&self.rows, &row));
            // The hunk the cursor is in, not merely near, while it needs the reviewer.
            let at = match self.cursor.on {
                On::Hunk(_) => self.hunk(),
                On::Line(_) => self
                    .target()
                    .rows()
                    .and_then(|rows| self.rows.row_on_screen(rows.start))
                    .and_then(|row| row.hunk),
                On::File(_) | On::Entry | On::Nothing => None,
            };
            let on = match at
                .filter(|&at| self.hunk_open(at))
                .and_then(|at| self.rows.hunks.get(at))
            {
                Some(hunk) => Left::Reviewing {
                    hunk: hunk.clone(),
                    line: match &self.cursor.on {
                        On::Line(line) => Some(line.clone()),
                        On::Hunk(_) | On::File(_) | On::Entry | On::Nothing => None,
                    },
                },
                None => Left::Elsewhere(self.cursor.on.clone()),
            };
            self.places.insert(
                path,
                Place {
                    on,
                    top,
                    key,
                    view: self.presented.view,
                    layout: self.presented.layout,
                },
            );
        }
    }

    /// Scrolls the tree so its cursor is visible, at the top when it was out of view, once the
    /// tree is laid out.
    pub(super) fn reveal_tree_cursor(&mut self) {
        self.tree_scroll.request(Request::Top(self.tree_cursor));
    }

    /// Moves the tree cursor by `offset`, showing the file it lands on.
    pub(super) fn tree_move(&mut self, offset: isize) {
        let count = self.visible_tree().len();
        let position = self
            .tree_cursor
            .saturating_add_signed(offset)
            .min(count.saturating_sub(1));
        self.tree_move_to(position);
    }

    /// Moves the tree cursor to `position` among the visible nodes, showing the file it lands
    /// on.
    pub(super) fn tree_move_to(&mut self, position: usize) {
        self.put_cursor(position);
        if let Some(node) = self.tree_node().filter(|node| node.kind == NodeKind::File) {
            let path = node.path.clone();
            self.show_file(&path);
        }
        self.reveal_tree_cursor();
    }

    /// The position among the visible nodes of the file after (`forward`) or before the one
    /// the keys act on: the tree cursor's node in the tree, a folder's diff and its files,
    /// whose diff the reviewer has just read, elsewhere the shown file, or the folded folder
    /// that holds it.
    ///
    /// Folders are no stops, and a folded folder's files are not visible, so they are skipped
    /// whole. `None` at either end, or when the tree has no other file.
    #[must_use]
    pub fn adjacent_file(&self, forward: bool) -> Option<usize> {
        let visible = self.visible_tree();
        let file = self.diff_file();
        let from = match self.mode {
            Mode::Diff | Mode::Buffer if file.is_some() || self.folder.is_none() => file
                .and_then(|path| state::cursor_position(&self.tree, &visible, path, NodeKind::File))
                .or_else(|| self.folder.as_ref().map(|_| self.tree_cursor)),
            Mode::Tree => Some(self.tree_cursor.min(visible.len().saturating_sub(1))),
            Mode::Diff | Mode::Buffer => {
                let cursor = self.tree_cursor.min(visible.len().saturating_sub(1));
                let depth = self.tree_node().map_or(0, |node| node.depth);
                let below = |position: &usize| {
                    visible
                        .get(*position)
                        .and_then(|&index| self.tree.get(index))
                        .is_some_and(|node| node.depth > depth)
                };
                let last = (cursor + 1..visible.len())
                    .take_while(below)
                    .last()
                    .unwrap_or(cursor);
                Some(if forward { last } else { cursor })
            }
        };
        let is_file = |position: &usize| {
            visible
                .get(*position)
                .and_then(|&index| self.tree.get(index))
                .is_some_and(|node| node.kind == NodeKind::File)
        };
        match (from, forward) {
            (Some(from), true) => (from + 1..visible.len()).find(is_file),
            (Some(from), false) => (0..from).rev().find(is_file),
            (None, _) => (0..visible.len()).find(is_file),
        }
    }

    /// Folds the folder under the tree cursor (`Some(true)`), unfolds it (`Some(false)`) or
    /// toggles it; returns whether the node was a folder. The cursor stays on the folder.
    pub(super) fn tree_fold(&mut self, path: &str, close: Option<bool>) -> bool {
        let Some(node) = self
            .tree
            .iter()
            .find(|node| node.path == path && node.kind == NodeKind::Directory)
        else {
            return false;
        };
        if self.tree_filtered() {
            self.set_status(FOLDS_WHILE_FILTERED);
            return true;
        }
        let folded = close.unwrap_or(!self.folded(node));
        let path = node.path.clone();
        let folders: Vec<String> = node.directories().map(str::to_owned).collect();
        self.reproject(|model| {
            if folded {
                model.tree_collapsed.insert(path);
            } else {
                // Every folder of a chain unfolds with it, so none folds again when the chain
                // parts.
                for folder in &folders {
                    model.tree_collapsed.remove(folder);
                }
            }
        });
        true
    }

    /// Whether `node` is a folded folder: one whose own fold, or a fold of any folder of its
    /// chain, hides what it holds; none is while a filter narrows the tree.
    #[must_use]
    pub fn folded(&self, node: &TreeNode) -> bool {
        !self.tree_filtered()
            && node
                .directories()
                .any(|folder| self.tree_collapsed.contains(folder))
    }

    /// Moves left in the files navigator, folding an open folder or stepping to the parent.
    pub(super) fn tree_left(&mut self) {
        let Some(node) = self.tree_node() else {
            return;
        };
        if node.kind == NodeKind::Directory && !self.folded(node) {
            let path = node.path.clone();
            self.tree_fold(&path, Some(true));
            return;
        }
        let depth = node.depth;
        if let Some(parent) =
            self.visible_tree()
                .iter()
                .take(self.tree_cursor)
                .rposition(|&index| {
                    self.tree
                        .get(index)
                        .is_some_and(|node| node.depth + 1 == depth)
                })
        {
            self.put_cursor(parent);
            self.reveal_tree_cursor();
        }
    }

    pub(super) fn tree_open(&mut self, node: &(String, NodeKind), close: bool) {
        let (path, kind) = node;
        if *kind == NodeKind::Directory {
            if self.visible_node_position(node).is_some() {
                self.tree_fold(path, Some(close));
            }
        } else {
            self.open_diff_at(node);
        }
    }

    fn visible_node_position(&self, (path, kind): &(String, NodeKind)) -> Option<usize> {
        self.visible_tree().iter().position(|&index| {
            self.tree
                .get(index)
                .is_some_and(|node| node.path == *path && node.kind == *kind)
        })
    }

    /// Focuses the diff of the presented node.
    pub(super) fn open_diff_at(&mut self, node: &(String, NodeKind)) {
        let Some(position) = self.visible_node_position(node) else {
            return;
        };
        self.tree_move_to(position);
        // The selected hunk stays where it shows, or the one nearest the reading line takes
        // its place.
        if self.folder.is_some() {
            self.enter_mode(Mode::Diff);
            if self.diff_file().is_none() {
                // The hunk the folder's diff opened at stays while it shows.
                if !self.cursor_shows() {
                    self.follow_view();
                }
            } else {
                self.focus_file_diff();
            }
            return;
        }
        if self.selected.is_some() {
            self.enter_mode(Mode::Diff);
            self.focus_file_diff();
        }
    }

    fn focus_file_diff(&mut self) {
        // A data view's selected entry keeps the keys.
        if self.shows_data() {
            self.reveal_entry();
            return;
        }
        if self.target().rows().is_none()
            && let Some(hunk) = self.first_review_hunk()
        {
            self.select_hunk(hunk);
        } else if !self.cursor_shows() {
            // A selected hunk that shows keeps the view the file came back at.
            self.reveal_cursor();
        }
    }

    /// Esc or `h` in the diff: back to the files, with the shown file under the cursor; in
    /// scroll mode, first returns to the place where scrolling began.
    pub(super) fn focus_tree(&mut self) {
        // By the layout, which the files follow once the review shows.
        if self.screen != super::Screen::Split || !self.layout.sidebar_visible {
            self.screen = super::Screen::Split;
            self.layout.sidebar_visible = true;
        }
        self.enter_mode(Mode::Tree);
    }

    /// A click on the tree row at `position`, node `index` of the tree, the `clicks`th of a
    /// quick series: a folder's double click folds or unfolds it, a file shows and a double
    /// click opens its diff, and the files take the keys back from another mode.
    pub fn click_tree_row(&mut self, position: usize, index: usize, clicks: usize) {
        if !self.settings.mouse.navigate {
            return;
        }
        self.put_cursor(position);
        let directory = self
            .tree
            .get(index)
            .is_some_and(|node| node.kind == NodeKind::Directory);
        if directory {
            if clicks == 2
                && let Some(path) = self.tree.get(index).map(|node| node.path.clone())
            {
                self.tree_fold(&path, None);
            }
        } else if let Some(path) = self.tree.get(index).map(|node| node.path.clone()) {
            self.show_file(&path);
            if clicks > 1 {
                self.enter_mode(Mode::Diff);
            }
        }
        if self.mode != Mode::Tree && clicks == 1 {
            self.enter_mode(Mode::Tree);
        }
    }

    /// Folds or unfolds every folder, keeping the cursor on its node or the folder that now
    /// holds it.
    pub(super) fn tree_fold_all(&mut self, close: bool) {
        if self.tree_filtered() {
            self.set_status(FOLDS_WHILE_FILTERED);
            return;
        }
        self.reproject(|model| {
            if close {
                model.tree_collapsed = model
                    .tree
                    .iter()
                    .filter(|node| node.kind == NodeKind::Directory)
                    .map(|node| node.path.clone())
                    .collect();
            } else {
                model.tree_collapsed.clear();
            }
        });
        self.reveal_tree_cursor();
    }

    /// What the tree cursor is on: a path and whether it is a file or a folder, since a deleted
    /// file `foo` and a folder `foo/` can both be in the tree.
    pub(super) fn cursor_identity(&self) -> Option<(String, NodeKind)> {
        self.tree_node().map(|node| (node.path.clone(), node.kind))
    }

    /// Puts the tree cursor back on the node `identity` names, or, when a filter hides it, on
    /// the nearest file left, or, when a fold hides it, on the innermost visible folder that
    /// holds it; never on a file that only shares a folder's path.
    /// Without a node, as when the rows before were none, it goes to the first file.
    fn restore_cursor(&mut self, identity: Option<&(String, NodeKind)>) {
        let visible = self.visible_tree();
        let first = || {
            visible.iter().position(|&index| {
                self.tree
                    .get(index)
                    .is_some_and(|node| node.kind == NodeKind::File)
            })
        };
        let position = match identity {
            None => first(),
            Some((path, kind)) => {
                // A filter shows every folder open, so a folder holding a node it hides is no
                // place for the cursor.
                let holder = |&position: &usize| {
                    visible
                        .get(position)
                        .and_then(|&index| self.tree.get(index))
                        .is_some_and(|node| {
                            node.path != *path && review_core::tree::is_under(path, &node.path)
                        })
                };
                state::cursor_position(&self.tree, &visible, path, *kind)
                    .filter(|position| !self.tree_filtered() || !holder(position))
                    .or_else(|| state::nearest_file(&self.tree, &visible, path, *kind))
            }
        };
        if let Some(position) = position {
            self.tree_cursor = position;
        }
    }

    /// A file with remaining review whose hunks all folded to its path in the folder's diff.
    pub(super) fn folded_open_file(&self) -> Option<String> {
        let folder = self
            .folder
            .as_ref()
            .filter(|folder| folder.only_file().is_none())?;
        let files: HashSet<&str> = folder.files.iter().map(String::as_str).collect();
        let reviewable: HashSet<&str> = (0..self.rows.hunks.len())
            .filter(|&hunk| self.hunk_open(hunk))
            .filter_map(|hunk| {
                let row = self.rows.row_on_screen(self.hunk_rows.get(hunk)?.start)?;
                Some(self.rows.files.get(row.file)?.path.as_str())
            })
            .collect();
        self.tree
            .iter()
            .filter(|node| node.kind == NodeKind::File && files.contains(node.path.as_str()))
            .filter(|node| !reviewable.contains(node.path.as_str()))
            .filter(|node| Progress::of(&node.counts).needs_attention())
            .find(|node| self.file_has_open_stop(&node.path))
            .map(|node| node.path.clone())
    }

    /// The next file after the shown one, or after a folder's diff its files, wrapping around,
    /// that still needs the reviewer.
    #[must_use]
    pub fn next_open_file(&self) -> Option<String> {
        self.open_file_toward(true)
    }

    /// The file after (`forward`) or before the shown one in tree order, wrapping around, that
    /// still needs the reviewer; folded folders' files count too, and a file whose open units
    /// only wait for the approvals of their changes on the way does not.
    #[must_use]
    pub fn open_file_toward(&self, forward: bool) -> Option<String> {
        // A tree that shows only the files that need review keeps to the files it shows.
        let visible = self.visible_tree();
        let files: Vec<&TreeNode> = if self.needs_review {
            visible
                .iter()
                .filter_map(|&index| self.tree.get(index))
                .filter(|node| node.kind == NodeKind::File)
                .collect()
        } else {
            self.tree
                .iter()
                .filter(|node| node.kind == NodeKind::File)
                .collect()
        };
        let count = files.len();
        // After a folder's diff, the files after the folder's.
        let selected = self
            .diff_file()
            .or_else(|| self.folder.as_ref()?.files.last().map(String::as_str));
        let here = files
            .iter()
            .position(|node| Some(node.path.as_str()) == selected);
        let start = match (here, forward) {
            (Some(here), true) => here + 1,
            (Some(here), false) => here + count.saturating_sub(1),
            (None, true) => 0,
            (None, false) => count.saturating_sub(1),
        };
        (0..count)
            .map(|step| {
                if forward {
                    (start + step) % count.max(1)
                } else {
                    (start + count - step) % count.max(1)
                }
            })
            .filter_map(|index| files.get(index))
            .find(|node| {
                Some(node.path.as_str()) != selected
                    && Progress::of(&node.counts).needs_attention()
                    && self.file_has_open_stop(&node.path)
            })
            .map(|node| node.path.clone())
    }

    /// Whether `path` has a unit the reviewer can still act on: one not approved, counting
    /// the marks still saving, and not only waiting for the approvals of all its changes.
    fn file_has_open_stop(&self, path: &str) -> bool {
        let runs: HashSet<UnitId> = self.approving_runs().map(|run| run.unit).collect();
        if runs.is_empty() {
            return true;
        }
        let Some(view) = self.view() else {
            return true;
        };
        view.units_of_file(path).into_iter().any(|unit| {
            if state::is_approved(state::badge(&view, unit, &self.pending)) {
                return false;
            }
            // Only a unit with a change on its way needs its comparison.
            if !runs.contains(&unit) || self.pending.contains_key(&unit) {
                return true;
            }
            !matches!(
                view.since_reviewed(unit),
                Ok(Some(review_core::SinceReviewed::Delta(delta)))
                    if delta.runs().iter().all(|run| self.approving_change(&run.shown()))
            )
        })
    }
}
