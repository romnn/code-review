//! Selecting and copying text in the diff, the buffer, the tree and the values headers and bars
//! show, and clicking hunks, gaps and tree rows, once the front end has found which text the
//! pointer is over.

use std::borrow::Cow;

use super::{Effect, Mode, Model, plural};
use crate::frame::List;
use crate::rows::{Body, Cell, Row};
use crate::text::{self, Column, Pane, Selection, TextPos, Value};

/// The scrolled list a pane's text is in; a value is in none.
#[must_use]
pub fn list_of(pane: Pane) -> Option<List> {
    match pane {
        Pane::Diff => Some(List::Diff),
        Pane::Source => Some(List::Buffer),
        Pane::Tree => Some(List::Tree),
        Pane::Value { .. } => None,
    }
}

/// The text of a diff row that copying takes in `column`: a line's code without its marker,
/// or the side of a pair the column names; nothing for a side without a line, nor for one of
/// our own rows, such as a gap's `12 unchanged lines`.
fn row_text(row: &Row, column: Column) -> Option<&str> {
    match &row.body {
        Body::Code(cell) => Some(cell.code()),
        Body::Pair(pair) => match column {
            Column::Left => pair.left.as_ref().map(Cell::code),
            Column::Right => pair.right.as_ref().map(Cell::code),
            Column::Whole => None,
        },
        Body::Note(_) => None,
    }
}

/// The deleted text an edited line of `row` shows in `column`, which copying leaves out.
fn deleted(row: &Row, column: Column) -> &[std::ops::Range<usize>] {
    let cell = match &row.body {
        Body::Code(cell) => Some(cell),
        Body::Pair(pair) => match column {
            Column::Left => pair.left.as_ref(),
            Column::Right => pair.right.as_ref(),
            Column::Whole => None,
        },
        Body::Note(_) => None,
    };
    cell.map_or(&[], |cell| &cell.deleted)
}

/// Where on a screen row of the diff the pointer is, for [`Model::diff_pos`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// At this byte of the text the row draws.
    Byte(usize),
    /// Above the list: at the start of what the row draws.
    Start,
    /// Below the list, or past the text the row draws: at its end.
    End,
}

/// A press of the main button on text of the diff, the buffer, a tree row's name or a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextPress {
    /// The pane pressed in.
    pub pane: Pane,
    /// The column of the pane the selection reads from.
    pub column: Column,
    /// Where in the pane's text the press is.
    pub pos: TextPos,
    /// The screen row pressed, which is `pos.row` but in the diff, whose rows can take
    /// several screen rows each, and past the last row in the blank space below it.
    pub screen: usize,
    /// Which click of a quick series it is: in code, 2 selects a word; 3 or more select a
    /// line, a name or a value whole.
    pub clicks: usize,
    /// Whether it extends the selection, as Shift does.
    pub extend: bool,
}

/// A press on a tree row, clicked once the button comes up without having selected anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TreeClick {
    /// The visible row.
    position: usize,
    /// The node it showed, by index into the tree.
    index: usize,
    /// Which click of a quick series it is.
    clicks: usize,
}

/// What an entry of a right-click menu copies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyItem {
    /// The selection.
    Selection,
    /// A tree node's whole name, or the file name of the path a header shows.
    Name,
    /// A tree node's repository-relative path, or the path a header shows.
    Path,
    /// A value's whole text.
    Value,
}

impl CopyItem {
    /// The menu entry's label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Selection => "Copy Selection",
            Self::Name => "Copy Name",
            Self::Path => "Copy Path",
            Self::Value => "Copy",
        }
    }
}

impl Model {
    /// The text of `row` in `pane` that copying takes: code without markers or gutters, from
    /// the side `column` names in a pair, or nothing for the padding of a side without a line;
    /// a tree row's node's whole name; nothing for a value, whose text is
    /// [`Self::value_text`].
    #[must_use]
    pub fn copyable(&self, pane: Pane, column: Column, row: usize) -> Option<&str> {
        match pane {
            Pane::Diff => row_text(self.rows.rows.get(row)?, column),
            Pane::Source => self
                .buffer
                .as_ref()
                .and_then(|buffer| buffer.lines.lines.get(row))
                .map(String::as_str),
            Pane::Tree => self.tree_row_node(row).map(|node| node.name.as_str()),
            Pane::Value { .. } => None,
        }
    }

    /// The node visible tree row `row` shows.
    fn tree_row_node(&self, row: usize) -> Option<&review_core::tree::TreeNode> {
        self.tree.get(*self.tree_visible.get(row)?)
    }

    /// The text of `row` of `pane`, a value's included.
    fn text_of(&self, pane: Pane, column: Column, row: usize) -> Option<Cow<'_, str>> {
        match pane {
            Pane::Value { value, .. } => self.value_text(value).map(Cow::Owned),
            _ => self.copyable(pane, column, row).map(Cow::Borrowed),
        }
    }

    /// The whole text of `value`, which copying it takes and its pieces show part of, or
    /// nothing while it has none.
    #[must_use]
    pub fn value_text(&self, value: Value) -> Option<String> {
        let pull_request = match &self.info {
            Some(review_core::ReviewInfo::PullRequest(pr)) => Some(pr),
            _ => None,
        };
        let revision = self.snapshot.as_ref();
        match value {
            Value::Path => self.shown_path(),
            Value::Number => crate::paint::files::heading(self)
                .number
                .map(|number| format!("#{number}")),
            Value::Heading => Some(crate::paint::files::heading(self).name),
            Value::ShortHeading => crate::paint::files::heading(self).short,
            Value::Title => Some(self.title()),
            Value::PullRequestTitle => pull_request.map(|pr| pr.title.clone()),
            Value::Refs => pull_request.map(|pr| format!("{} ← {}", pr.base_ref, pr.head_ref)),
            Value::Revision => revision.map(|snapshot| format!("rev {}", snapshot.revision)),
            Value::Commit => revision
                .and_then(crate::state::Snapshot::view)
                .and_then(|view| view.record().map(|record| record.head.as_str().to_owned())),
        }
    }

    /// The path the diff's or the buffer's header shows: the buffer's file, a folder's with a
    /// trailing `/` while its diff shows several files, or the shown file's.
    fn shown_path(&self) -> Option<String> {
        if self.mode == Mode::Buffer
            && let Some(buffer) = &self.buffer
        {
            return Some(buffer.title().to_owned());
        }
        if let Some(folder) = self.folder()
            && self.rows.files.len() != 1
        {
            return Some(format!("{}/", folder.trim_end_matches('/')));
        }
        self.rows.files.first().map(|section| section.path.clone())
    }

    /// The text of `column` that screen row `screen` of the diff draws: a line's piece, its
    /// line-ending marker included, a note's text, or nothing on a side without a line or past
    /// where it ended.
    #[must_use]
    pub fn diff_shown(&self, screen: usize, column: Column) -> Option<&str> {
        let range = self.diff_shown_range(screen, column)?;
        let row = self.rows.row_on_screen(screen)?;
        let text = match &row.body {
            Body::Note(note) => &note.text,
            Body::Code(_) | Body::Pair(_) => {
                let side = usize::from(column == Column::Right);
                &row.sides().get(side).copied().flatten()?.text
            }
        };
        text.get(range)
    }

    /// The bytes of its row's text in `column` that screen row `screen` of the diff draws.
    fn diff_shown_range(&self, screen: usize, column: Column) -> Option<std::ops::Range<usize>> {
        let piece = self.rows.screen.get(screen)?;
        match &self.rows.rows.get(piece.row)?.body {
            Body::Note(note) => Some(0..note.text.len()),
            Body::Code(_) | Body::Pair(_) => {
                let side = usize::from(column == Column::Right);
                piece.shown.get(side)?.clone()
            }
        }
    }

    /// Where `hit` on screen row `screen` of the diff is in its text in `column`: kept within
    /// what the row draws, so a press past a wrapped piece's end lands at its end rather than
    /// in the next one, and within the code copying takes.
    #[must_use]
    pub fn diff_pos(&self, screen: usize, column: Column, hit: Hit) -> Option<TextPos> {
        let row = self.rows.screen.get(screen)?.row;
        let len = self.copyable(Pane::Diff, column, row).map_or(0, str::len);
        // A side whose line ended on an earlier screen row draws nothing: past its line's end.
        let shown = self.diff_shown_range(screen, column).unwrap_or(len..len);
        let col = match hit {
            Hit::Byte(byte) => (shown.start + byte).min(shown.end),
            Hit::Start => shown.start,
            Hit::End => shown.end,
        };
        Some(TextPos {
            row,
            col: col.min(len),
        })
    }

    /// The selected text; a selection across rows of the diff leaves out our annotations, one
    /// in a half of the side-by-side diff takes only that side's lines, skipping padding but
    /// keeping blank lines, and one across tree rows takes a name per line.
    #[must_use]
    pub fn selected_text(&self) -> Option<String> {
        let selection = self.selection.filter(|selection| !selection.is_empty())?;
        if let Pane::Value { value, .. } = selection.pane {
            let text = self.value_text(value)?;
            return Some(selection.text(|_| Some((text.as_str(), &[][..]))));
        }
        let (start, end) = selection.ordered();
        let multi = start.row != end.row;
        Some(selection.text(|row| {
            if multi
                && selection.pane == Pane::Diff
                && self.rows.rows.get(row).is_some_and(|row| !row.is_code())
            {
                return None;
            }
            let text = self.copyable(selection.pane, selection.column, row)?;
            let skipped = match selection.pane {
                Pane::Diff => self
                    .rows
                    .rows
                    .get(row)
                    .map_or(&[][..], |row| deleted(row, selection.column)),
                Pane::Source | Pane::Tree | Pane::Value { .. } => &[],
            };
            Some((text, skipped))
        }))
    }

    /// What a copy takes now: the selected text, or with nothing selected, the path of the
    /// tree node under the cursor while the tree has the keys, or else the path the focused
    /// file view shows.
    #[must_use]
    pub fn copy_text(&self) -> Option<String> {
        if let Some(text) = self.selected_text() {
            return Some(text);
        }
        if self.overlay.is_some() {
            return None;
        }
        match self.mode {
            Mode::Tree => self.tree_node().map(|node| node.path.clone()),
            Mode::Diff | Mode::Buffer => self.shown_path(),
        }
    }

    /// Copies what [`Self::copy_text`] takes to the clipboard and the primary selection.
    pub(super) fn copy(&mut self) {
        let selected = self.selected_text().is_some();
        match self.copy_text() {
            Some(text) if selected => {
                let lines = text.lines().count().max(1);
                self.copy_out(text);
                self.set_status(format!("Copied {}.", plural(lines, "line")));
            }
            Some(path) => {
                self.set_status(format!("Copied {path}."));
                self.copy_out(path);
            }
            None => self.set_status("Nothing is selected; drag over text to select it."),
        }
    }

    /// Puts `text` in the clipboard and Linux's primary selection, pasted with the middle
    /// button.
    fn copy_out(&mut self, text: String) {
        self.effect(Effect::CopyPrimary(text.clone()));
        self.effect(Effect::Copy(text));
    }

    /// The entries of a right-click menu over `over`, a pane or nothing: the selection's
    /// while there is one, and over the tree or the header's path the name and the path, or
    /// over another value its text; none where the mouse may not select.
    #[must_use]
    pub fn copy_items(&self, over: Option<Pane>) -> Vec<CopyItem> {
        if !self.settings.mouse.select {
            return Vec::new();
        }
        let mut items = Vec::new();
        if self.selected_text().is_some() {
            items.push(CopyItem::Selection);
        }
        match over {
            Some(
                Pane::Tree
                | Pane::Value {
                    value: Value::Path, ..
                },
            ) => items.extend([CopyItem::Name, CopyItem::Path]),
            Some(Pane::Value { .. }) => items.push(CopyItem::Value),
            Some(Pane::Diff | Pane::Source) | None => {}
        }
        items
    }

    /// Copies what `item` of the menu over row `row` of `over` names; see
    /// [`Self::copy_items`].
    pub fn copy_item(&mut self, item: CopyItem, over: Option<Pane>, row: usize) {
        let text = match (item, over) {
            (CopyItem::Selection, _) => {
                self.copy();
                return;
            }
            (CopyItem::Name, Some(Pane::Tree)) => {
                self.tree_row_node(row).map(|node| node.name.clone())
            }
            (CopyItem::Path, Some(Pane::Tree)) => {
                self.tree_row_node(row).map(|node| node.path.clone())
            }
            (CopyItem::Name, Some(Pane::Value { value, .. })) => {
                self.value_text(value).map(|path| {
                    let (_, name) = crate::paint::split_path(path.trim_end_matches('/'));
                    name.to_owned()
                })
            }
            (CopyItem::Path | CopyItem::Value, Some(Pane::Value { value, .. })) => {
                self.value_text(value)
            }
            _ => None,
        };
        if let Some(text) = text {
            self.set_status(format!("Copied {text}."));
            self.copy_out(text);
        }
    }

    /// A press in the diff, the buffer, on a tree row's name or on a value: in the diff and
    /// the buffer it selects the clicked hunk or moves the cursor and expands a clicked gap,
    /// where the mouse may navigate, and on a tree row it clicks the row once the button comes
    /// up without having selected anything; and it starts a selection where the mouse may
    /// select.
    ///
    /// A double click selects a word of code, and a triple click a line, a name or a value.
    pub fn press_text(&mut self, press: TextPress) {
        let TextPress {
            pane,
            column,
            pos,
            screen,
            clicks,
            extend,
        } = press;
        // The blank space below the last row holds nothing to press.
        if list_of(pane).is_some_and(|list| screen >= self.list_rows(list)) {
            return;
        }
        if self.settings.mouse.navigate {
            match pane {
                Pane::Diff => {
                    // A press in a folder's diff opens the file pressed, at the line pressed;
                    // the rows it pressed are gone, so nothing else of the press applies.
                    if self.folder.is_some() {
                        if self.open_from_folder(Some(screen)) {
                            self.enter_mode(Mode::Diff);
                        }
                        return;
                    }
                    if self.mode != Mode::Diff {
                        self.enter_mode(Mode::Diff);
                    }
                    if self.is_gap(pos.row) {
                        self.expand_gap(pos.row);
                        return;
                    }
                    if let Some(hunk) = self.rows.rows.get(pos.row).and_then(|row| row.hunk) {
                        self.hunk = hunk;
                    }
                }
                Pane::Source => {
                    if let Some(buffer) = &mut self.buffer {
                        buffer.cursor = pos;
                    }
                }
                Pane::Tree | Pane::Value { .. } => {}
            }
        }
        if pane == Pane::Tree {
            self.note_tree_click(pos.row, clicks);
        }
        if !self.settings.mouse.select {
            return;
        }
        let line = self.text_of(pane, column, pos.row).unwrap_or_default();
        let code = matches!(pane, Pane::Diff | Pane::Source);
        self.selection = Some(match clicks {
            2 if code => {
                let word = text::word_at(&line, pos.col);
                Selection {
                    pane,
                    column,
                    anchor: TextPos {
                        row: pos.row,
                        col: word.start,
                    },
                    head: TextPos {
                        row: pos.row,
                        col: word.end,
                    },
                }
            }
            count if count >= 3 => Selection {
                pane,
                column,
                anchor: TextPos {
                    row: pos.row,
                    col: 0,
                },
                head: TextPos {
                    row: pos.row,
                    col: line.len(),
                },
            },
            _ => match self.selection {
                Some(selection) if extend && selection.pane == pane => Selection {
                    head: pos,
                    ..selection
                },
                _ => Selection::caret(pane, column, pos),
            },
        });
        self.dragging = Some(pane);
    }

    /// A press on visible tree row `position` off its name, the `clicks`th of a quick series:
    /// it drops the selection, and clicks the row once the button comes up.
    pub fn press_tree_row(&mut self, position: usize, clicks: usize) {
        self.note_tree_click(position, clicks);
        if self.settings.mouse.select {
            self.selection = None;
        }
    }

    /// Notes a press on visible tree row `position` to click once the button comes up.
    fn note_tree_click(&mut self, position: usize, clicks: usize) {
        let Some(&index) = self.tree_visible.get(position) else {
            return;
        };
        self.tree_click = Some(TreeClick {
            position,
            index,
            clicks,
        });
        self.dragging = Some(Pane::Tree);
    }

    /// The pointer moved to `pos` of `pane` while a selection is dragged there.
    pub fn drag_text(&mut self, pane: Pane, pos: TextPos) {
        if let Some(selection) = &mut self.selection
            && selection.pane == pane
            && selection.head != pos
        {
            selection.head = pos;
        }
    }

    /// The pointer moved with the button up while a selection was dragged: the drag ends,
    /// copying and clicking nothing.
    pub fn drop_drag(&mut self) {
        self.dragging = None;
        self.tree_click = None;
    }

    /// The button came up: a press that selected nothing clicks the tree row it was on, and a
    /// dragged selection ends, with copy-on-select copying what it selected as an explicit copy
    /// does; without it, selecting copies nothing.
    pub fn release_text(&mut self) {
        let click = self.tree_click.take();
        if self.dragging.take().is_none() {
            return;
        }
        if self.selected_text().is_some_and(|text| !text.is_empty()) {
            if self.settings.mouse.copy_on_select {
                self.copy();
            }
        } else if let Some(TreeClick {
            position,
            index,
            clicks,
        }) = click
        {
            self.click_tree_row(position, index, clicks);
        }
    }

    /// Drops a selection whose text changed under it: of a value whose text is another now.
    pub(super) fn drop_stale_selection(&mut self) {
        if let Some(Selection {
            pane: pane @ Pane::Value { value, .. },
            ..
        }) = self.selection
            && self
                .value_text(value)
                .is_none_or(|text| Pane::value(value, &text) != pane)
        {
            self.selection = None;
        }
    }

    /// The names of the tree rows a selection in the tree covers, so a change of the visible
    /// rows that puts other names under it can drop it.
    pub(super) fn selected_names(&self) -> Option<Vec<String>> {
        let selection = self
            .selection
            .filter(|selection| selection.pane == Pane::Tree)?;
        let (start, end) = selection.ordered();
        let name = |row| self.copyable(Pane::Tree, Column::Whole, row);
        Some(
            (start.row..=end.row)
                .map(|row| name(row).unwrap_or_default().to_owned())
                .collect(),
        )
    }

    /// A double click on the divider between the files and the diff: the files fit their tree
    /// again, which is remembered.
    pub fn reset_sidebar_width(&mut self) {
        if !self.settings.mouse.navigate {
            return;
        }
        self.layout.sidebar = crate::panes::SidebarWidth::Fit;
        self.remember_layout();
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use crate::rows::{Pair, RowKind};

    use super::*;

    fn cell(kind: RowKind, text: &str) -> Cell {
        Cell {
            kind,
            text: text.to_owned(),
            content_len: text.len(),
            highlights: Vec::new(),
            deleted: Vec::new(),
            head: None,
            base: None,
            quiet: false,
            moved: false,
            reviewed: None,
        }
    }

    fn pair(left: Option<Cell>, right: Option<Cell>) -> Row {
        Row {
            file: 0,
            unit: "u1-0".parse().unwrap(),
            hunk: Some(0),
            source: 0,
            body: Body::Pair(Pair { left, right }),
        }
    }

    /// Copying an edited line takes its code, never the deleted text struck out in it.
    #[test]
    fn copying_an_edited_line_leaves_out_its_deleted_text() {
        let row = Row {
            file: 0,
            unit: "u1-0".parse().unwrap(),
            hunk: Some(0),
            source: 0,
            body: Body::Code(Cell {
                deleted: std::iter::once(4..6).collect(),
                ..cell(RowKind::Edited, "min(3220)")
            }),
        };
        let selection = Selection {
            pane: Pane::Diff,
            column: Column::Whole,
            anchor: TextPos { row: 0, col: 2 },
            head: TextPos { row: 0, col: 9 },
        };
        let line = |_| Some((row_text(&row, Column::Whole)?, deleted(&row, Column::Whole)));
        assert_eq!(selection.text(line), "n(20)");
    }

    /// A selection down the left half of a replacement copies the base's lines: padding where
    /// the base has no line is skipped, and a real blank line stays a line.
    #[test]
    fn copying_a_half_skips_padding_and_keeps_blank_lines() {
        let rows = [
            pair(
                Some(cell(RowKind::Removed, "old")),
                Some(cell(RowKind::Added, "new")),
            ),
            pair(Some(cell(RowKind::Removed, "")), None),
            pair(None, Some(cell(RowKind::Added, "more"))),
            pair(
                Some(cell(RowKind::Context, "same")),
                Some(cell(RowKind::Context, "same")),
            ),
        ];
        let selection = Selection {
            pane: Pane::Diff,
            column: Column::Left,
            anchor: TextPos { row: 0, col: 0 },
            head: TextPos { row: 3, col: 4 },
        };
        let line = |index: usize| {
            let row = rows.get(index)?;
            Some((row_text(row, Column::Left)?, deleted(row, Column::Left)))
        };
        assert_eq!(
            selection.text(line),
            indoc! {"
                old

                same"}
        );
        let right = |index: usize| {
            let row = rows.get(index)?;
            Some((row_text(row, Column::Right)?, deleted(row, Column::Right)))
        };
        assert_eq!(
            selection.text(right),
            indoc! {"
                new
                more
                same"}
        );
    }
}
