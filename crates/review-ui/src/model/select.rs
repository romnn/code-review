//! Selecting and copying text in the diff, the buffer and the panes around them, and clicking
//! hunks, gaps and tree rows, once the front end has found which text the pointer is over.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::picker::{Picker, Results};
use super::settings::Choice;
use super::{Effect, Mode, Model, Overlay, plural};
use crate::frame::List;
use crate::rows::{Body, Cell, Row};
use crate::text::{self, Column, Line, Pane, SelectedText, Selection, TextPos, Value};

/// How long a copy flashes what it copied, about as long as Neovim's highlight on yank.
const FLASH: Duration = Duration::from_millis(180);

/// How soon a click must follow the one before to count with it, as a double click does.
const MULTI_CLICK: Duration = Duration::from_millis(400);

/// The selection and what selecting keeps besides it, private to this module, so that a
/// change drops a selection only through [`Model::drop_selection`], which ends the press
/// that put it there too.
#[derive(Debug, Default)]
pub(super) struct Selecting {
    /// The text selected, or the caret a press put.
    selection: Option<Selection>,
    /// The text the last frame drew in each pane around the lists, row by row, which a
    /// selection there selects from.
    drawn: HashMap<Pane, DrawnText>,
    /// What the main button is doing.
    gesture: Gesture,
    /// What the last copy copied, while it flashes.
    pub(super) copied: Option<Copied>,
}

/// What the main button is doing on text, from its press to the click it makes.
#[derive(Debug, Default)]
enum Gesture {
    /// Nothing that a next press counts with.
    #[default]
    Idle,
    /// The button is down, and the pointer has stayed where it went down.
    Pressed {
        /// The pane it went down in.
        pane: Pane,
        /// What it went down on that a click acts on.
        target: Option<Clickable>,
        /// Where and when it went down.
        at: Pointer,
        /// Which click of a quick series it makes once it comes up.
        clicks: usize,
        /// The screen row it went down on: in the tree, the row a double click acts on.
        screen: usize,
        /// In the tree, the node it went down on, which a double click acts on only while it
        /// is still under the pointer.
        tree: Option<TreeHit>,
        /// The column and place where it put a caret, where a double or triple click selects
        /// once it is a click.
        caret: Option<(Column, TextPos)>,
    },
    /// The pointer went away from where the button went down in `pane`: until the button
    /// comes up, the press selects and clicks nothing.
    Dragging { pane: Pane },
    /// The button came up where it went down: a click on `target` that went down `at`, the
    /// `clicks`th of a quick series.
    Clicked {
        target: Option<Clickable>,
        at: Pointer,
        clicks: usize,
    },
}

/// A tree node under the pointer, with the tree scrolled to `scroll`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct TreeHit {
    /// The node, by index into the model's tree.
    node: usize,
    /// How far the tree is scrolled.
    scroll: f64,
}

/// Where and when the pointer is, in the front end's units: cells on a terminal, logical
/// pixels in a window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pointer {
    /// Across.
    pub x: f32,
    /// Down.
    pub y: f32,
    /// When.
    pub time: Instant,
}

/// What a copy copied and when, which flashes for [`FLASH`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Copied {
    selection: Selection,
    at: Instant,
}

/// The text a frame drew in one of the panes around the lists: its rows from row `first` on,
/// those of the tree from the first on screen, the rest from the top.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrawnText {
    /// The row the first of `rows` is.
    pub first: usize,
    /// The rows as drawn, without the blank ones after them.
    pub rows: Vec<DrawnRow>,
}

/// A row of text a frame drew.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrawnRow {
    /// The text as drawn.
    pub text: String,
    /// The value a stretch of it shows: a tree row's name, or a file's path in the header or a
    /// folder's diff, whole however short it shows.
    pub value: Option<Value>,
}

impl DrawnText {
    /// Rows `start` to `end`, both included, while all of them were drawn.
    fn rows(&self, start: usize, end: usize) -> Option<&[DrawnRow]> {
        self.rows
            .get(start.checked_sub(self.first)?..=end.checked_sub(self.first)?)
    }
}

/// The scrolled list a pane's text is in; none for a pane around the lists, whose text is as
/// the front end drew it.
#[must_use]
pub fn list_of(pane: Pane) -> Option<List> {
    match pane {
        Pane::Diff => Some(List::Diff),
        Pane::Source => Some(List::Buffer),
        Pane::Tree | Pane::Files | Pane::Header | Pane::Bars | Pane::Title | Pane::Overlay => None,
    }
}

/// The text of a diff row that copying takes in `column`: a line's code without its marker,
/// the side of a pair the column names, or a note's text; nothing for a side without a line.
fn row_text(row: &Row, column: Column) -> Option<&str> {
    match &row.body {
        Body::Code(cell) => Some(cell.code()),
        Body::Pair(pair) => match column {
            Column::Left => pair.left.as_ref().map(Cell::code),
            Column::Right => pair.right.as_ref().map(Cell::code),
            Column::Whole => None,
        },
        Body::Note(note) => Some(&note.text),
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

/// What a click on an overlay's text acts on besides selecting it, as the frame drew it.
#[derive(Debug, Clone)]
pub enum Clickable {
    /// Entry `slot` of a picker's `results`, as long as they are the ones it shows: a click
    /// shows it, a double click opens it.
    PickerEntry {
        /// The results, which a newer search replaces with others.
        results: Arc<Results>,
        /// Which of their entries.
        slot: usize,
    },
    /// A setting of the open list: a click applies it.
    Setting(Choice),
}

impl Clickable {
    /// Entry `slot` of the results `picker` shows, if it shows any.
    #[must_use]
    pub fn picker_entry(picker: &Picker, slot: usize) -> Option<Self> {
        let results = Arc::clone(picker.results.as_ref()?);
        Some(Self::PickerEntry { results, slot })
    }
}

impl PartialEq for Clickable {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::PickerEntry { results, slot },
                Self::PickerEntry {
                    results: others,
                    slot: other,
                },
            ) => Arc::ptr_eq(results, others) && slot == other,
            (Self::Setting(choice), Self::Setting(other)) => choice == other,
            (Self::PickerEntry { .. } | Self::Setting(_), _) => false,
        }
    }
}

/// Where a drag reaches in the text of the pane pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reach {
    /// Where the selection ends now.
    pub head: TextPos,
    /// Where it starts now, where the drag moves that; `None` keeps where the press put it.
    ///
    /// A drag over a terminal's cells selects the character of the cell it began on whichever
    /// way it goes, so its start lies before that character or after it as the drag turns.
    pub anchor: Option<TextPos>,
}

impl Reach {
    /// A drag that reaches `head`, keeping the selection's start.
    #[must_use]
    pub fn to(head: TextPos) -> Self {
        Self { head, anchor: None }
    }
}

/// A press of the main button on text.
#[derive(Debug, Clone, PartialEq)]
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
    /// Whether it extends the selection, as Shift does.
    pub extend: bool,
    /// What it landed on that a click acts on, such as a picker's entry.
    pub target: Option<Clickable>,
    /// Where and when it is.
    pub pointer: Pointer,
}

impl Model {
    /// The text of `row` in `pane` that copying takes: code without markers or gutters, from
    /// the side `column` names in a pair, or nothing for the padding of a side without a line;
    /// on the diff's own rows and around the lists, the row as drawn.
    #[must_use]
    pub fn copyable(&self, pane: Pane, column: Column, row: usize) -> Option<&str> {
        let drawn = |pane: Pane| Some(self.drawn_row(pane, row)?.text.as_str());
        match pane {
            Pane::Diff => match self.rows.rows.get(row)? {
                // As the last frame drew it, which can differ from the note, as a hunk
                // header's scopes do; before any frame, the note itself.
                Row {
                    body: Body::Note(note),
                    ..
                } => Some(drawn(pane).unwrap_or(&note.text)),
                code => row_text(code, column),
            },
            Pane::Source => self
                .buffer
                .as_ref()
                .and_then(|buffer| buffer.lines.lines.get(row))
                .map(String::as_str),
            Pane::Tree | Pane::Files | Pane::Header | Pane::Bars | Pane::Title | Pane::Overlay => {
                drawn(pane)
            }
        }
    }

    /// Opens `overlay` over the panes, or closes the open one with `None`. The overlay it
    /// replaces takes its text along: its selection, the press on it and what it showed.
    /// Replacing the picker also closes it and cancels its search.
    pub(super) fn set_overlay(&mut self, overlay: Option<Overlay>) {
        if overlay != Some(Overlay::Picker) {
            self.discard_picker();
        }
        if self.overlay != overlay {
            self.selecting.drawn.remove(&Pane::Overlay);
            self.drop_selection(|selection| selection.pane == Pane::Overlay);
            self.selecting.gesture = Gesture::Idle;
        }
        self.overlay = overlay;
    }

    /// Drops a selection in the diff or the buffer, whose text the change at hand replaces; one
    /// around the lists lasts until the text drawn there changes.
    pub(super) fn drop_list_selection(&mut self) {
        self.drop_selection(|selection| list_of(selection.pane).is_some());
    }

    /// The text selected, or the caret a press put, as the front ends paint it.
    #[must_use]
    pub fn selection(&self) -> Option<Selection> {
        self.selecting.selection
    }

    /// Esc's first step where text selects: drops the selection, and the press that put it.
    ///
    /// Returns whether it held text, which is all the Esc then does.
    pub(super) fn dismiss_selection(&mut self) -> bool {
        let selected = self
            .selecting
            .selection
            .is_some_and(|selection| !selection.is_empty());
        self.drop_selection(|_| true);
        selected
    }

    /// Drops the selection when `drops` says so, and with it the press still down that put it
    /// there, which then neither selects nor clicks: its place now names other text. Every
    /// change that drops a selection drops it here.
    ///
    /// Returns whether it dropped one.
    pub(super) fn drop_selection(&mut self, drops: impl FnOnce(&Selection) -> bool) -> bool {
        let Some(selection) = self
            .selecting
            .selection
            .filter(|selection| drops(selection))
        else {
            return false;
        };
        self.selecting.selection = None;
        if self.pressed_pane() == Some(selection.pane) {
            self.selecting.gesture = Gesture::Idle;
        }
        true
    }

    /// The text the last frame drew in `pane`, one of the panes around the lists or the diff,
    /// whose own rows it holds, which a press or a drag there resolves against.
    #[must_use]
    pub fn drawn(&self, pane: Pane) -> Option<&DrawnText> {
        self.selecting.drawn.get(&pane)
    }

    /// Row `row` of the text the last frame drew in `pane`.
    fn drawn_row(&self, pane: Pane, row: usize) -> Option<&DrawnRow> {
        let drawn = self.selecting.drawn.get(&pane)?;
        drawn.rows.get(row.checked_sub(drawn.first)?)
    }

    /// Takes in the text a frame drew in `pane`, one of the panes around the lists, or the
    /// text of the diff's own rows; a selection of that text is dropped once the rows it
    /// covers changed, values included, or are no longer drawn, as when the diff pans or
    /// scrolls.
    /// A selection of code is of the diff's rows instead, and is dropped when they change.
    /// Returns whether it dropped one, which the frame drawn showed.
    pub fn show_text(&mut self, pane: Pane, drawn: DrawnText) -> bool {
        let before = self.selecting.drawn.insert(pane, drawn);
        let Some(selection) = self
            .selecting
            .selection
            .filter(|selection| selection.pane == pane)
        else {
            return false;
        };
        let (start, end) = selection.ordered();
        let was = before
            .as_ref()
            .and_then(|drawn| drawn.rows(start.row, end.row));
        // The diff hands over only what its rows that are not code drew, so a selection of a
        // row that drew such text before is checked against it even when the row is code now,
        // as when unfolding a hunk puts its first line where its header was.
        let of_note = start.row == end.row
            && was.is_some_and(|rows| rows.iter().any(|row| !row.text.is_empty()));
        let of_code =
            start.row != end.row || self.rows.rows.get(start.row).is_none_or(Row::is_code);
        if pane == Pane::Diff && of_code && !of_note {
            return false;
        }
        let now = self
            .selecting
            .drawn
            .get(&pane)
            .and_then(|drawn| drawn.rows(start.row, end.row));
        if was == now {
            return false;
        }
        self.drop_selection(|_| true)
    }

    /// The text of `column` that screen row `screen` of the diff draws: a line's piece, its
    /// line-ending marker included, a note's text, or nothing on a side without a line or past
    /// where it ended.
    #[must_use]
    pub fn diff_shown(&self, screen: usize, column: Column) -> Option<&str> {
        let range = self.diff_shown_range(screen, column)?;
        let piece = self.rows.screen.get(screen)?;
        let row = self.rows.rows.get(piece.row)?;
        let text = match &row.body {
            Body::Note(_) => self.copyable(Pane::Diff, column, piece.row)?,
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
            Body::Note(_) => Some(0..self.copyable(Pane::Diff, column, piece.row)?.len()),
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

    /// The selected text; a selection across rows of the diff leaves out our annotations, and
    /// one in a half of the side-by-side diff takes only that side's lines, skipping padding
    /// but keeping blank lines.
    #[must_use]
    pub fn selected_text(&self) -> Option<String> {
        let selection = self
            .selecting
            .selection
            .filter(|selection| !selection.is_empty())?;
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
            let value = self
                .drawn_row(selection.pane, row)
                .and_then(|drawn| drawn.value.as_ref());
            let skipped = match selection.pane {
                Pane::Diff => self
                    .rows
                    .rows
                    .get(row)
                    .map_or(&[][..], |row| deleted(row, selection.column)),
                Pane::Source
                | Pane::Tree
                | Pane::Files
                | Pane::Header
                | Pane::Bars
                | Pane::Title
                | Pane::Overlay => &[],
            };
            Some(Line {
                text,
                skipped,
                value,
            })
        }))
    }

    pub(super) fn copy_presented(&mut self) {
        let text = self
            .presented_frame
            .as_ref()
            .and_then(|frame| frame.copy.clone());
        match text {
            Some(text) if text.is_empty() => {
                self.set_status("Nothing to copy: deleted text is never copied.");
            }
            Some(text) => {
                self.copy_text(text);
                if self
                    .presented_frame
                    .as_ref()
                    .is_some_and(|frame| frame.same_selection(self))
                {
                    self.selecting.copied = self.selecting.selection.map(|selection| Copied {
                        selection,
                        at: Instant::now(),
                    });
                }
            }
            None => self.set_status("Nothing is selected; drag over text to select it."),
        }
    }

    /// Copies the selected text to the clipboard and the primary selection, while it shows:
    /// while an overlay is open, only a selection in it, and otherwise only one in the panes.
    pub(super) fn copy(&mut self) {
        let visible = self
            .selecting
            .selection
            .is_some_and(|selection| (selection.pane == Pane::Overlay) == self.overlay.is_some());
        match self.selected_text().filter(|_| visible) {
            // So the clipboard keeps what it held.
            Some(text) if text.is_empty() => {
                self.set_status("Nothing to copy: deleted text is never copied.");
            }
            Some(text) => {
                self.copy_text(text);
                self.selecting.copied = self.selecting.selection.map(|selection| Copied {
                    selection,
                    at: Instant::now(),
                });
            }
            None => self.set_status("Nothing is selected; drag over text to select it."),
        }
    }

    /// A right click, on text the last frame painted as selected or on nothing of it: on that
    /// text, while its selection is still the one that shows and the mouse may select, it
    /// copies as `y` does; otherwise it does nothing.
    pub fn right_click(&mut self, on: Option<SelectedText>) {
        let Some(SelectedText { selection, column }) = on else {
            return;
        };
        let current = self.selecting.selection == Some(selection)
            && !selection.is_empty()
            && selection.covers(column)
            && (selection.pane == Pane::Overlay) == self.overlay.is_some();
        if self.settings.mouse.select && current {
            self.copy();
        }
    }

    /// Copies `text`, as a copy of a selection does, such as what is selected in a front end's
    /// text field.
    pub fn copy_text(&mut self, text: String) {
        let lines = text.lines().count().max(1);
        // Linux's primary selection too, pasted with the middle button.
        self.effect(Effect::CopyPrimary(text.clone()));
        self.effect(Effect::Copy(text));
        self.set_status(format!("Copied {}.", plural(lines, "line")));
    }

    /// Whether the selection is what a copy just copied, which flashes in a stronger tint.
    #[must_use]
    pub(crate) fn flashes(&self) -> bool {
        self.selecting
            .copied
            .is_some_and(|copied| Some(copied.selection) == self.selecting.selection)
    }

    /// When the flash of what a copy copied ends, for a front end that wakes to draw the frame
    /// that ends it.
    #[must_use]
    pub fn flash_ends(&self) -> Option<Instant> {
        self.selecting.copied.map(|copied| copied.at + FLASH)
    }

    /// Ends a copy's flash in the frame at `now` once it has shown long enough.
    ///
    /// Returns whether it still shows, so the next frame follows.
    pub(super) fn step_flash(&mut self, now: Instant) -> bool {
        self.selecting.copied = self
            .selecting
            .copied
            .filter(|copied| now < copied.at + FLASH);
        self.selecting.copied.is_some()
    }

    /// A press on text: ends a copy's flash; where the mouse may navigate, acts on what it
    /// lands on, as [`Self::navigate_press`] says; where it may select, puts a caret there,
    /// which a drag extends and which a double or triple click selects from once it is a click,
    /// as [`Self::release_text`] says. Only clicks count towards a double click: presses that
    /// end where they began, on the same target, soon after one another. A press that extends
    /// a selection, as Shift does, only selects, as a drag does, and never clicks.
    pub fn press_text(&mut self, press: TextPress) {
        let TextPress {
            pane,
            column,
            pos,
            screen,
            extend,
            target,
            pointer,
        } = press;
        // As a key does; a double click's copy flashes anew.
        self.selecting.copied = None;
        let clicks = match std::mem::take(&mut self.selecting.gesture) {
            Gesture::Clicked {
                target: clicked,
                at,
                clicks,
            } if clicked == target
                && self.stays(at, pointer)
                && pointer.time.saturating_duration_since(at.time) <= MULTI_CLICK =>
            {
                clicks + 1
            }
            _ => 1,
        };
        let rows = match list_of(pane) {
            Some(list) => self.list_rows(list),
            None => self
                .drawn(pane)
                .map_or(0, |drawn| drawn.first + drawn.rows.len()),
        };
        // The blank space below the last row holds nothing to press.
        if screen >= rows {
            return;
        }
        let extends = extend
            && self.settings.mouse.select
            && self
                .selecting
                .selection
                .is_some_and(|selection| selection.pane == pane);
        let clicks = if extends { 1 } else { clicks };
        let opens = matches!(target, Some(Clickable::PickerEntry { .. }));
        let tree = self.tree_hit(screen).filter(|_| pane == Pane::Tree);
        self.selecting.gesture = if extends {
            Gesture::Dragging { pane }
        } else {
            Gesture::Pressed {
                pane,
                target,
                at: pointer,
                clicks,
                screen,
                tree,
                caret: None,
            }
        };
        if self.settings.mouse.navigate
            && self.navigate_press(pane, column, pos, screen, clicks, opens)
        {
            return;
        }
        if !self.settings.mouse.select {
            return;
        }
        self.selecting.selection = Some(match self.selecting.selection {
            Some(selection) if extends => Selection {
                head: pos,
                ..selection
            },
            _ => Selection::caret(pane, column, pos),
        });
        if let Gesture::Pressed { caret, .. } = &mut self.selecting.gesture {
            *caret = Some((column, pos));
        }
    }

    /// Selects what the `clicks`th click of a series, a double or triple click, takes at `pos`,
    /// and copies what a double click takes.
    fn select_clicked(&mut self, pane: Pane, column: Column, pos: TextPos, clicks: usize) {
        let line = self.copyable(pane, column, pos.row).unwrap_or_default();
        // A double click takes the word of the code it is on, a value drawn shortened whole,
        // such as the header's path, and anywhere else the run of non-space text, a path or a
        // branch not split at `/`, and nothing past the end or on spaces; a triple click takes
        // the line.
        let code = match pane {
            Pane::Diff => self.rows.rows.get(pos.row).is_some_and(Row::is_code),
            Pane::Source => true,
            Pane::Tree | Pane::Files | Pane::Header | Pane::Bars | Pane::Title | Pane::Overlay => {
                false
            }
        };
        let value = self
            .drawn_row(pane, pos.row)
            .and_then(|drawn| drawn.value.as_ref())
            .filter(|value| value.bytes.contains(&pos.col))
            .map(|value| value.bytes.clone());
        let range = match (clicks, value) {
            (2, _) if code => text::word_at(line, pos.col),
            (2, Some(bytes)) => bytes,
            (2, None) => text::value_at(line, pos.col),
            _ => 0..line.len(),
        };
        self.selecting.selection = Some(Selection {
            pane,
            column,
            anchor: TextPos {
                row: pos.row,
                col: range.start,
            },
            head: TextPos {
                row: pos.row,
                col: range.end,
            },
        });
        if clicks == 2
            && self
                .selecting
                .selection
                .is_some_and(|selection| !selection.is_empty())
        {
            self.copy();
        }
    }

    /// What a press where the mouse may navigate does besides selecting: on the diff it selects
    /// the hunk or a data view's entry, or expands the gap it is on, on the buffer it moves the
    /// cursor there, and on the tree its first click acts on the row.
    /// A double click on what a double click `opens`, a picker's entry, opens it once the
    /// button comes up, and selects nothing.
    /// Returns whether that is all the press does, selecting nothing.
    fn navigate_press(
        &mut self,
        pane: Pane,
        column: Column,
        pos: TextPos,
        screen: usize,
        clicks: usize,
        opens: bool,
    ) -> bool {
        if clicks >= 2 && opens {
            return true;
        }
        match pane {
            Pane::Diff => {
                if self.mode != Mode::Diff {
                    self.enter_mode(Mode::Diff);
                }
                if self.is_gap(pos.row) {
                    self.expand_gap(pos.row);
                    return true;
                }
                if !self.shows_data() {
                    self.go_to(self.place_of(pos.row, column, None));
                }
                if let Some(entry) = self.rows.entry_at(pos.row) {
                    self.select_entry_at(entry);
                }
            }
            Pane::Source => {
                if let Some(buffer) = &mut self.buffer {
                    buffer.cursor = pos;
                }
            }
            Pane::Tree => {
                let Some(&index) = self.visible_tree().get(screen) else {
                    return true;
                };
                // A double click acts once it is one, as the button comes up.
                if clicks == 1 {
                    self.click_tree_row(screen, index, clicks);
                }
            }
            Pane::Files | Pane::Header | Pane::Bars | Pane::Title | Pane::Overlay => {}
        }
        false
    }

    /// The pane a press the button is still down for is in, where the pointer's motion
    /// selects.
    #[must_use]
    pub fn pressed_pane(&self) -> Option<Pane> {
        match self.selecting.gesture {
            Gesture::Pressed { pane, .. } | Gesture::Dragging { pane } => Some(pane),
            Gesture::Idle | Gesture::Clicked { .. } => None,
        }
    }

    /// The pointer moved to `pointer` with the button down, reaching as `reach` says in the
    /// text of the pane pressed, if over its text at all. Once it goes away from where the
    /// button went down, the press is a drag to its end, which extends the selection and never
    /// clicks, even back where it began.
    pub fn drag_text(&mut self, pointer: Pointer, reach: Option<Reach>) {
        if let Gesture::Pressed { pane, at, .. } = self.selecting.gesture
            && !self.stays(at, pointer)
        {
            self.selecting.gesture = Gesture::Dragging { pane };
        }
        let Gesture::Dragging { pane } = self.selecting.gesture else {
            return;
        };
        if let (Some(selection), Some(Reach { head, anchor })) =
            (&mut self.selecting.selection, reach)
            && selection.pane == pane
        {
            selection.head = head;
            selection.anchor = anchor.unwrap_or(selection.anchor);
        }
    }

    /// The button came up where the front end did not see it: the press ends, clicking and
    /// copying nothing.
    pub fn cancel_press(&mut self) {
        if self.pressed_pane().is_some() {
            self.selecting.gesture = Gesture::Idle;
        }
    }

    /// The button came up at `pointer`, over `target`, what the frame drew there that a click
    /// acts on. A drag ends, and with copy-on-select its text is copied as an explicit copy
    /// does; without it, selecting copies nothing. A press that ends where it began, over the
    /// target it went down on while that target still shows, is a click: where the mouse may
    /// navigate, it acts on its target as [`Self::click`] says, and otherwise a double click
    /// selects and copies a word of code or, on any other row, the value at its caret, and a
    /// triple click selects the line.
    /// A double click on a tree row acts as [`Self::double_click_tree`] says.
    pub fn release_text(&mut self, pointer: Pointer, target: Option<&Clickable>) {
        match std::mem::take(&mut self.selecting.gesture) {
            Gesture::Dragging { pane }
                if self.settings.mouse.copy_on_select
                    && self.selecting.selection.is_some_and(|selection| {
                        selection.pane == pane && !selection.is_empty()
                    }) =>
            {
                self.copy();
            }
            Gesture::Pressed {
                pane,
                target: pressed,
                at,
                clicks,
                screen,
                tree,
                caret,
            } if self.stays(at, pointer)
                && pressed.as_ref() == target
                && pressed.as_ref().is_none_or(|pressed| self.shows(pressed)) =>
            {
                // Recorded first, so a click that closes the overlay, as opening an entry does,
                // ends it with the overlay.
                self.selecting.gesture = Gesture::Clicked {
                    target: pressed.clone(),
                    at,
                    clicks,
                };
                let acted = pressed.as_ref().is_some_and(|pressed| {
                    self.settings.mouse.navigate && self.click(pressed, clicks)
                });
                if pane == Pane::Tree && clicks == 2 {
                    // Only on the node it went down on, which a scroll since moves away.
                    if tree.is_some() && tree == self.tree_hit(screen) {
                        self.double_click_tree(screen);
                    }
                } else if let Some((column, pos)) = caret.filter(|_| !acted && clicks >= 2) {
                    self.select_clicked(pane, column, pos, clicks);
                }
            }
            _ => {}
        }
    }

    /// A double click on tree row `screen`: where the mouse may navigate, it acts on the row,
    /// folding a folder or opening a file's diff, and where it may select, it copies the row's
    /// name whole, however short the row shows it.
    fn double_click_tree(&mut self, screen: usize) {
        let Some(&index) = self.visible_tree().get(screen) else {
            return;
        };
        // Copied first, so a notice the row's action gives, as a fold while a filter narrows
        // the tree does, stays.
        if let Some(node) = self.tree.get(index).filter(|_| self.settings.mouse.select) {
            self.copy_text(node.name.clone());
        }
        self.click_tree_row(screen, index, 2);
    }

    /// The tree node at screen row `screen` of the tree, as it is scrolled now.
    fn tree_hit(&self, screen: usize) -> Option<TreeHit> {
        Some(TreeHit {
            node: *self.visible_tree().get(screen)?,
            scroll: self
                .list_scroll(List::Tree)
                .map_or(0.0, crate::frame::ListScroll::offset),
        })
    }

    /// Whether the pointer at `now` is still where it was `at`: within half a cell of text.
    fn stays(&self, at: Pointer, now: Pointer) -> bool {
        let reach = self.sizes().text_cell / 2.0;
        (now.x - at.x).abs() <= reach && (now.y - at.y).abs() <= reach
    }

    /// Whether `target` still shows: a picker's entry among the results the picker shows, or a
    /// setting of the open list.
    fn shows(&self, target: &Clickable) -> bool {
        match target {
            Clickable::PickerEntry { results, slot } => self
                .picker
                .as_ref()
                .and_then(|picker| picker.results.as_ref())
                .is_some_and(|shown| Arc::ptr_eq(results, shown) && *slot < results.entries.len()),
            Clickable::Setting(_) => self.settings_panel.is_some(),
        }
    }

    /// Acts on `target` as the `clicks`th click of a series does, and returns whether it did:
    /// the first click on a picker's entry shows it and the second opens it, and the first on
    /// a setting applies it.
    fn click(&mut self, target: &Clickable, clicks: usize) -> bool {
        match (target, clicks) {
            (Clickable::PickerEntry { slot, .. }, 1) => {
                if let Some(picker) = &mut self.picker {
                    picker.selected = *slot;
                }
                self.read_preview();
            }
            (Clickable::PickerEntry { results, slot }, 2) => {
                if let Some(entry) = results.entries.get(*slot) {
                    self.open_entry(entry.clone());
                }
            }
            (Clickable::Setting(choice), 1) => self.click_setting(choice.clone()),
            (Clickable::PickerEntry { .. } | Clickable::Setting(_), _) => return false,
        }
        true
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
            slot: None,
            source: None,
        }
    }

    fn pair(left: Option<Cell>, right: Option<Cell>) -> Row {
        Row {
            file: 0,
            unit: "u1-0".parse().unwrap(),
            hunk: Some(0),
            source: 0,
            body: Body::Pair(Box::new(Pair { left, right })),
        }
    }

    /// The line of `row` in `column` as copying reads it.
    fn line_of(row: &Row, column: Column) -> Option<Line<'_>> {
        Some(Line {
            text: row_text(row, column)?,
            skipped: deleted(row, column),
            value: None,
        })
    }

    /// Copying an edited line takes its code, never the deleted text shown in it.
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
        let line = |_| line_of(&row, Column::Whole);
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
        let line = |index: usize| line_of(rows.get(index)?, Column::Left);
        assert_eq!(
            selection.text(line),
            indoc! {"
                old

                same"}
        );
        let right = |index: usize| line_of(rows.get(index)?, Column::Right);
        assert_eq!(
            selection.text(right),
            indoc! {"
                new
                more
                same"}
        );
    }
}
