//! The whole file as a read-only vim buffer: the head version with change markers in the
//! gutter, vim motions, find, and go-to-definition into other files with a jump back.

use std::path::Path;
use std::sync::Arc;

use review_core::{Changes, UnitId};

use super::effects::{Outcome, Subject};
use super::engine::{Guarded, Parts, Servers};
use super::pool::Lane;
use super::trust::trust_of;
use super::{DEFINITION_DEADLINE, Mode, Model, Trust};
use crate::frame::Request;
use crate::lsp::{self, LanguageServer, LspError};
use crate::paint::display::DisplayLine;
use crate::rows::FullText;
use crate::scroll;
use crate::syntax::SideSyntax;
use crate::text::{self, TextPos};

/// The cells kept beside the buffer's cursor when its code pans to follow it.
const COLUMN_AIR: f64 = 4.0;

/// What a line of a review buffer changed, for its gutter marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    /// The line was added or changed by this unit.
    Added(UnitId),
    /// Lines were removed just before this line by this unit.
    Removed(UnitId),
}

impl Marker {
    /// The unit that changed the line. Markers name units, not display hunks, since which
    /// hunk holds a unit depends on the view the diff shows.
    #[must_use]
    pub fn unit(self) -> UnitId {
        match self {
            Self::Added(unit) | Self::Removed(unit) => unit,
        }
    }
}

/// Where a buffer's text comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// The head version of a file under review, by display path.
    Review(String),
    /// A file a definition led to, by its path in the checkout, or its whole path outside it.
    Definition(String),
    /// A file the review did not change, by its path in the head snapshot, opened from a
    /// picker.
    Head(String),
}

/// One file shown in full.
#[derive(Clone)]
pub struct Buffer {
    /// Unique for the session, so an answer for one buffer is never applied to another.
    pub(crate) id: u64,
    /// Where the text comes from, which also names the buffer.
    pub origin: Origin,
    /// The text, one entry per line.
    pub lines: Arc<FullText>,
    /// The text's highlights, once they are computed; `None` until then, or for a language
    /// without a grammar.
    pub syntax: Option<Arc<SideSyntax>>,
    /// Each line's change marker, for a review buffer.
    pub markers: Arc<Vec<Option<Marker>>>,
    /// The cursor, which the buffer's motions and go-to-definition start from.
    pub cursor: TextPos,
    /// The buffer a definition jump left, for `Ctrl+O`.
    pub previous: Option<Box<Buffer>>,
    /// The hunk a review buffer was opened from, whose marker the line it opened on shows.
    pub(crate) opened_from: Option<OpenedFrom>,
}

/// The hunk a review buffer was opened from, by its unit, and the line the buffer opened on.
///
/// Two hunks can stand on one line, as a removal does on the line after it, where a re-indent
/// may start; the line shows one marker, the one of the hunk the buffer was opened from, and
/// the review keys act on the hunk the marker names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OpenedFrom {
    pub row: usize,
    pub unit: UnitId,
}

impl Buffer {
    /// The title the buffer's header shows.
    #[must_use]
    pub fn title(&self) -> &str {
        match &self.origin {
            Origin::Review(path) | Origin::Definition(path) | Origin::Head(path) => path,
        }
    }

    /// The breadcrumb of the scopes around the cursor, such as `impl Ledger › fn balance`,
    /// counting a scope that starts on the cursor's line.
    #[must_use]
    pub fn scope(&self) -> Option<String> {
        let row = self.cursor.row;
        let scope = self
            .syntax
            .as_ref()?
            .scopes
            .scopes()
            .iter()
            .filter(|scope| scope.start_line <= row && row <= scope.end_line)
            .map(|scope| scope.label.as_str())
            .collect::<Vec<_>>()
            .join(" › ");
        (!scope.is_empty()).then_some(scope)
    }

    /// The text of line `row`.
    pub fn line(&self, row: usize) -> &str {
        self.lines.lines.get(row).map_or("", String::as_str)
    }
}

impl Model {
    /// The display hunk of the line under the buffer cursor, only in a review buffer of the
    /// selected file: the hunk of the diff's rows now that holds the line's unit, or for a unit
    /// that shows its changes since it was reviewed as hunks of their own, the one the line is
    /// in, and none on a line the same as reviewed.
    #[must_use]
    pub fn buffer_hunk(&self) -> Option<usize> {
        let buffer = self.buffer.as_ref()?;
        if !matches!(&buffer.origin, Origin::Review(path) if Some(path.as_str()) == self.diff_file())
        {
            return None;
        }
        let row = buffer.cursor.row;
        let unit = buffer.markers.get(row).copied().flatten()?.unit();
        let last = buffer.markers.len().saturating_sub(1);
        self.rows.hunks.iter().position(|hunk| {
            hunk.unit == unit
                && hunk.lines().is_none_or(|lines| {
                    // A change that only removes lines stands at the line after them.
                    lines.contains(&row) || (lines.is_empty() && lines.start.min(last) == row)
                })
        })
    }

    /// The first display hunk of the shown rows that holds `unit`.
    #[must_use]
    pub(crate) fn hunk_of(&self, unit: UnitId) -> Option<usize> {
        self.rows.hunk_of(unit, None)
    }

    /// Opens the selected file as a buffer, with the cursor on the selected hunk; from a
    /// folder's diff, the selected hunk's file.
    pub(super) fn enter_buffer(&mut self) {
        self.enter_buffer_at(self.hunk());
    }

    pub(super) fn enter_buffer_at(&mut self, hunk: Option<usize>) {
        let Some(path) = self.diff_file().map(str::to_owned) else {
            if self.folder.is_some() {
                self.open_from_folder(true);
            }
            return;
        };
        let selected = hunk.and_then(|hunk| self.rows.hunks.get(hunk)).cloned();
        self.open_review_buffer(&path, selected.as_ref(), self.entry_head_line());
    }

    pub(super) fn open_review_buffer(
        &mut self,
        path: &str,
        selected: Option<&crate::rows::Hunk>,
        entry_line: Option<usize>,
    ) {
        let Some(laid) = self.laid_out() else {
            return;
        };
        let Some(view) = laid.source() else {
            return;
        };
        let units = view.units_of_file(path);
        let Some(head) = units
            .first()
            .and_then(|&unit| view.file(unit).ok())
            .and_then(|file| file.new.clone())
        else {
            self.set_status("This file was deleted; only its diff shows it.");
            return;
        };
        let Some(lines) = self.blobs.texts.get(&head.oid).cloned() else {
            self.set_status("This file is binary or not read yet.");
            return;
        };
        // A data view's selected entry opens at its first line in the new version.
        let start_row = entry_line.or_else(|| {
            selected.and_then(|hunk| match hunk.at() {
                Some(start) => Some(start),
                None => Some(view.unit(hunk.unit).ok()?.chunk()?.new.start),
            })
        });
        let row = start_row
            .unwrap_or(0)
            .min(lines.lines.len().saturating_sub(1));
        let opened_from = selected.map(|hunk| OpenedFrom {
            row,
            unit: hunk.unit,
        });
        let markers = self.buffer_markers(&view, lines.lines.len(), opened_from);
        let buffer = Buffer {
            id: self.next_buffer_id(),
            origin: Origin::Review(path.to_owned()),
            syntax: self.blobs.side_syntax(&head),
            lines,
            markers: Arc::new(markers),
            cursor: TextPos { row, col: 0 },
            previous: None,
            opened_from,
        };
        self.set_buffer(Some(buffer));
        self.buffer_scroll.stop();
        // The list may not be laid out yet, so the cursor is centered once it is.
        self.buffer_scroll.request(Request::Center(row));
        self.enter_mode(Mode::Buffer);
    }

    /// The change markers of a review buffer of the shown file, `len` lines long: each display
    /// hunk's lines, so a unit that shows its changes since review apart marks only those, as
    /// the review keys act on them.
    ///
    /// A removal marks the line after it only where no other hunk does, except on the line the
    /// buffer was `opened` on from it.
    fn buffer_markers(
        &self,
        view: &Changes<'_>,
        len: usize,
        opened: Option<OpenedFrom>,
    ) -> Vec<Option<Marker>> {
        let mut markers = vec![None; len.max(1)];
        let last = markers.len().saturating_sub(1);
        let mut removals = Vec::new();
        for hunk in &self.rows.hunks {
            let unit = hunk.unit;
            let lines = match hunk.lines() {
                Some(lines) => lines,
                None => match view.unit(unit).ok().and_then(|record| record.chunk()) {
                    Some(chunk) => chunk.new.range(),
                    None => continue,
                },
            };
            if lines.is_empty() {
                removals.push((lines.start.min(last), unit));
            }
            for row in lines {
                if let Some(slot) = markers.get_mut(row) {
                    *slot = Some(Marker::Added(unit));
                }
            }
        }
        for (row, unit) in removals {
            if let Some(slot) = markers.get_mut(row)
                && (slot.is_none() || opened == Some(OpenedFrom { row, unit }))
            {
                *slot = Some(Marker::Removed(unit));
            }
        }
        markers
    }

    /// Marks again the lines of the review buffer of the shown file after its rows changed,
    /// such as when one change of a unit was approved.
    pub(super) fn remark_buffer(&mut self) {
        let markers = {
            let (Some(laid), Some(buffer), Some(path)) =
                (self.laid_out(), &self.buffer, self.diff_file())
            else {
                return;
            };
            let Some(view) = laid.source() else {
                return;
            };
            if !matches!(&buffer.origin, Origin::Review(own) if own == path) {
                return;
            }
            self.buffer_markers(&view, buffer.lines.lines.len(), buffer.opened_from)
        };
        if let Some(buffer) = &mut self.buffer {
            buffer.markers = Arc::new(markers);
        }
    }

    /// A fresh buffer identity.
    pub(super) fn next_buffer_id(&mut self) -> u64 {
        self.buffer_ids += 1;
        self.buffer_ids
    }

    /// Shows `next` instead of the current buffer. The search belongs to the buffer's text, so
    /// its matches are found again in the new text, or dropped with the buffer.
    pub(super) fn set_buffer(&mut self, next: Option<Buffer>) {
        if next.is_some() {
            self.pending_nav.cancel_buffer_restore();
        }
        self.buffer = next;
        self.drop_list_selection();
        // Another text starts at its left edge.
        self.buffer_text.reset();
        self.buffer_column_waits = false;
        if self.buffer.is_none()
            && self
                .find
                .as_ref()
                .is_some_and(|find| find.target == Mode::Buffer)
        {
            self.find = None;
        }
        self.refresh_find(Mode::Buffer);
    }

    /// Back to the diff, at the hunk the cursor is in or the last one before it.
    pub(super) fn leave_buffer(&mut self) {
        let hunk = self.buffer_return_hunk();
        self.leave_buffer_at(hunk.as_ref());
    }

    pub(super) fn buffer_return_hunk(&self) -> Option<crate::rows::Hunk> {
        let row = self.buffer.as_ref().map(|buffer| buffer.cursor.row);
        let hunk = self.buffer_hunk().or_else(|| {
            let row = row?;
            let buffer = self.buffer.as_ref()?;
            buffer
                .markers
                .iter()
                .take(row + 1)
                .rev()
                .find_map(|marker| self.hunk_of(marker.as_ref()?.unit()))
        });
        hunk.and_then(|hunk| self.rows.hunks.get(hunk)).cloned()
    }

    pub(super) fn leave_buffer_at(&mut self, hunk: Option<&crate::rows::Hunk>) {
        self.pending_nav.cancel_buffer_restore();
        self.find = None;
        self.enter_mode(Mode::Diff);
        if let Some(hunk) = hunk.and_then(|hunk| self.rows.hunk_like(hunk)) {
            self.select_hunk(hunk);
        } else {
            self.reveal_hunk();
        }
    }

    /// Esc closes the presented find results, returns from a definition, or goes back to the diff.
    pub(super) fn dismiss_buffer_at(&mut self, frame: &super::PresentedFrame) {
        if let Some(find) = &frame.find {
            if self
                .find
                .as_ref()
                .is_some_and(|current| current.id == find.id)
            {
                self.find = None;
            }
        } else if frame.buffer_has_previous {
            self.jump_back();
        } else {
            self.leave_buffer_at(frame.buffer_return());
        }
    }

    /// Moves the cursor to `row`, keeping the column within the line, and scrolls to it.
    pub(super) fn set_buffer_cursor(&mut self, row: usize, col: usize) {
        let Some(buffer) = &mut self.buffer else {
            return;
        };
        let row = row.min(buffer.lines.lines.len().saturating_sub(1));
        let col = col.min(buffer.line(row).len());
        buffer.cursor = TextPos {
            row,
            col: text::floor_char_boundary(buffer.line(row), col),
        };
        self.reveal_buffer_cursor();
    }

    /// Moves the cursor by `rows` lines.
    pub(super) fn move_buffer_cursor_by(&mut self, rows: isize) {
        let Some(cursor) = self.buffer.as_ref().map(|buffer| buffer.cursor) else {
            return;
        };
        self.set_buffer_cursor(cursor.row.saturating_add_signed(rows), cursor.col);
    }

    /// Scrolls the buffer so its cursor has some lines of air, and pans its code so the
    /// cursor has some cells beside it.
    fn reveal_buffer_cursor(&mut self) {
        let Some(row) = self.buffer.as_ref().map(|buffer| buffer.cursor.row) else {
            return;
        };
        self.reveal_buffer_column();
        // A list not laid out yet has no height to reveal the cursor in, so it is centered
        // once it has one, as a newly opened buffer's is; and a buffer opened since the last
        // layout centers where its cursor is now, not where it opened.
        let viewport = self
            .grid()
            .viewports
            .buffer
            .filter(|_| !self.buffer_scroll.requested());
        let Some(viewport) = viewport else {
            self.buffer_scroll.stop();
            self.buffer_scroll.request(Request::Center(row));
            return;
        };
        let top = scroll::rows(row);
        if let Some(target) =
            scroll::reveal(self.buffer_scroll.target(), viewport, top, top + 1.0, 4.0)
        {
            self.ease_buffer_to(target);
        }
    }

    /// Pans the buffer's code so its cursor has some cells beside it, once the buffer list has
    /// a width: before its first layout the room is unknown, and revealing the cursor in no
    /// room would move it and the start of every line out of view, so the layout phase that
    /// first has the width reveals it instead.
    pub(super) fn reveal_buffer_column(&mut self) {
        self.measure_buffer_text();
        self.buffer_column_waits = !self.geometry.buffer_measured();
        if self.buffer_column_waits {
            return;
        }
        let Some(cell) = self.buffer_cursor_cell() else {
            return;
        };
        let room = self.buffer_room();
        self.buffer_text.reveal(cell, room, COLUMN_AIR);
    }

    /// The cell the buffer's cursor shows in on its line.
    fn buffer_cursor_cell(&self) -> Option<usize> {
        let buffer = self.buffer.as_ref()?;
        Some(DisplayLine::new(buffer.line(buffer.cursor.row)).cell_of(buffer.cursor.col))
    }

    /// Whether the buffer's cursor shows in `room` cells at the code's offset now.
    pub(super) fn buffer_cursor_shown(&self, room: f64) -> bool {
        self.buffer_cursor_cell()
            .is_some_and(|cell| self.buffer_text.shows(cell, room))
    }

    /// `w` and `b`: the next or previous identifier, across lines.
    pub(super) fn move_word(&mut self, forward: bool) {
        let Some(buffer) = &self.buffer else {
            return;
        };
        let TextPos { row, col } = buffer.cursor;
        let count = buffer.lines.lines.len();
        let found = if forward {
            (row..count).find_map(|line| {
                text::identifiers(buffer.line(line))
                    .into_iter()
                    .find(|word| line > row || word.start > col)
                    .map(|word| (line, word.start))
            })
        } else {
            (0..=row).rev().find_map(|line| {
                text::identifiers(buffer.line(line))
                    .into_iter()
                    .rev()
                    .find(|word| line < row || word.start < col)
                    .map(|word| (line, word.start))
            })
        };
        if let Some((row, col)) = found {
            self.set_buffer_cursor(row, col);
        }
    }

    /// Updates the review buffer's highlights once they are computed.
    pub(super) fn refresh_buffer_syntax(&mut self) {
        let Some(Origin::Review(path)) = self.buffer.as_ref().map(|buffer| buffer.origin.clone())
        else {
            return;
        };
        let syntax = self
            .highlights
            .head_at(&path)
            .and_then(|side| self.blobs.syntax_of(side));
        if let Some(buffer) = &mut self.buffer {
            buffer.syntax = syntax;
        }
    }

    /// `g d`: asks a language server running in the checkout, in the background, where the
    /// identifier under the cursor is defined, and moves there, opening another file as a buffer
    /// when it is elsewhere.
    ///
    /// It runs only on the code on disk: a review of a range or a pull request, or an older
    /// revision, is refused, and on an untrusted checkout the trust question comes only once the
    /// disk is found to hold what shows; the lookup refuses what shows once the disk has moved
    /// past it.
    pub(super) fn definition_at(&mut self, cursor: TextPos) {
        if !self.settings.language_servers {
            self.set_status(
                "Go to definition is off: language servers never start while [lsp] enabled = \
                 false in config.toml.",
            );
            return;
        }
        if self.checking.is_some() {
            self.set_status(super::pending::WAITS);
            return;
        }
        if let Some(why) = self.not_on_disk() {
            self.set_status(why);
            return;
        }
        if self.trust.deciding() {
            self.set_status("Trust is being checked; press g d again in a moment.");
            return;
        }
        if self.looking_up.is_some() {
            self.set_status("A definition lookup is still running.");
            return;
        }
        let Some(buffer) = &self.buffer else {
            return;
        };
        let path = match &buffer.origin {
            Origin::Review(path) | Origin::Definition(path) | Origin::Head(path) => path.clone(),
        };
        let TextPos { row, col } = cursor;
        if text::identifiers(buffer.line(row))
            .iter()
            .all(|word| !(word.start <= col && col < word.end))
        {
            self.set_status("Put the cursor on a name to go to its definition.");
            return;
        }
        let Some(head) = self
            .view()
            .and_then(|view| view.record().map(|record| record.head.clone()))
            .filter(|_| self.engine.is_some())
        else {
            return;
        };
        // The answer lands only in the buffer, snapshot and trust generation it was asked in.
        let epoch = self.epoch();
        let lookup = Lookup {
            cursor,
            buffer: buffer.id,
            shown: self.shown,
            epoch,
        };
        let asking = Asking {
            head,
            path,
            lines: Arc::clone(&buffer.lines),
            cursor,
            epoch,
        };
        if self.trust == Trust::Denied {
            // Asked only once the disk holds what shows, the reviewer never trusts the checkout
            // for a lookup that could not run.
            self.trust_resumes = Some(lookup);
            self.looking_up = Some(Looking::OnDisk);
            self.spawn_with(Lane::Own, Subject::Lookup(lookup), move |parts| {
                let checked = tree_shown(parts, &asking.head)
                    .and_then(|shown| preflight(parts, &asking, &shown))
                    .map(drop);
                Outcome::OnDisk(checked)
            });
            return;
        }
        self.looking_up = Some(Looking::Definition);
        self.spawn_with(Lane::Own, Subject::Lookup(lookup), move |parts| {
            Outcome::Definition(look_up(parts, &asking))
        });
    }

    /// Takes in whether the disk holds what shows, as an untrusted lookup asks before the trust
    /// question: asks it, or looks the definition up if trust was granted meanwhile, unless
    /// another key came first, or says why the lookup cannot run.
    pub(super) fn checked_on_disk(&mut self, checked: Result<(), Unanswered>) {
        match checked {
            // Another key came first, which went on to something else.
            Ok(()) if self.trust_resumes.is_none() => {}
            Ok(()) if self.trust == Trust::Denied => {
                self.set_status("");
                self.set_overlay(Some(super::Overlay::Trust));
            }
            Ok(()) => {
                if let Some(resume) = self.trust_resumes {
                    self.definition_at(resume.cursor);
                }
            }
            Err(why) => self.definition_found(Err(why)),
        }
    }

    /// Takes in the answer of a definition lookup for the buffer, revision and trust generation
    /// that show; trust found denied meanwhile shows as denied while that holds.
    pub(super) fn definition_found(&mut self, found: Result<Definition, Unanswered>) {
        match found {
            Ok(found) => self.show_definition(found),
            Err(Unanswered::Denied(generation)) => {
                let reading = super::engine::Reading {
                    trust: Trust::Denied,
                    generation,
                };
                if self.take_reading(reading) {
                    self.fail(
                        "Go to definition: trust in this checkout no longer applies, as when \
                         another window revoked it, so its language servers stopped.",
                    );
                }
            }
            // Only a lookup that the end of the review refused lands so, and the end says why.
            Err(Unanswered::Stale) => {}
            Err(Unanswered::Replaced(replaced)) => self.stop(replaced, false),
            Err(Unanswered::Moved) => self.fail(
                "Go to definition needs the code on disk, which no longer matches what shows; \
                 press r, then g d again.",
            ),
            Err(Unanswered::Failed(err)) => self.fail(format!("Go to definition: {err}")),
        }
    }

    /// Moves to a definition: in this buffer when it is in the same file, otherwise in a buffer
    /// of the other file that `Ctrl+O` leaves.
    ///
    /// The definition's line and column count in its file's text as read from disk, which the
    /// buffer of the same file must show as it is.
    fn show_definition(&mut self, found: Definition) {
        let Some(current) = self.buffer.take() else {
            return;
        };
        let same = current.title() == found.path;
        if same && current.lines.lines != found.lines.lines {
            self.buffer = Some(current);
            self.fail(format!(
                "Go to definition: {} on disk is not what shows, so the definition is not shown \
                 there.",
                found.path
            ));
            return;
        }
        let mut next = if same {
            current
        } else {
            Buffer {
                id: self.next_buffer_id(),
                origin: Origin::Definition(found.path.clone()),
                syntax: Some(Arc::new(found.syntax)),
                lines: Arc::new(found.lines),
                markers: Arc::new(Vec::new()),
                cursor: TextPos { row: 0, col: 0 },
                previous: Some(Box::new(current)),
                opened_from: None,
            }
        };
        next.cursor = TextPos {
            row: found.line,
            col: found.column,
        };
        if same {
            self.buffer = Some(next);
            self.drop_list_selection();
        } else {
            self.set_buffer(Some(next));
        }
        self.reveal_buffer_cursor();
        self.set_status(format!("{}:{}", found.path, found.line + 1));
    }

    /// `Ctrl+O`: back to the buffer a definition jump left.
    pub(super) fn jump_back(&mut self) {
        let previous = self
            .buffer
            .as_mut()
            .and_then(|buffer| buffer.previous.take());
        if let Some(previous) = previous {
            self.set_buffer(Some(*previous));
            self.reveal_buffer_cursor();
        }
    }
}

/// What the job of a definition lookup does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Looking {
    /// It checks that the disk holds what shows, before an untrusted lookup asks for trust.
    OnDisk,
    /// It looks the definition up.
    Definition,
}

/// What a definition lookup was asked for, so its answer lands only there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Lookup {
    pub(super) cursor: TextPos,
    /// The buffer the cursor was in.
    pub(super) buffer: u64,
    /// The generation of the snapshot shown; see [`Model::shown`].
    pub(super) shown: u64,
    /// The trust generation it was asked in, which a decision, even a revocation granted again
    /// since, has moved on from; see the `trust` module.
    pub(super) epoch: u64,
}

/// Where a definition is, with its file's text.
pub(super) struct Definition {
    /// The file, relative to the checkout, or its whole path outside it.
    pub(super) path: String,
    /// The definition's zero-based line.
    pub(super) line: usize,
    /// Its byte column in the line.
    pub(super) column: usize,
    /// The file's text.
    pub(super) lines: FullText,
    /// The file's highlights.
    pub(super) syntax: SideSyntax,
}

/// Why a definition lookup came back without a definition.
#[derive(Debug)]
pub(super) enum Unanswered {
    /// It no longer counts: its trust generation moved on, as trust was decided or another
    /// snapshot shows, or the review ended.
    Stale,
    /// Trust was found denied, and every language server stopped, in the trust generation this
    /// holds, which the owner moved on to.
    Denied(u64),
    /// The code on disk is not what shows, before the question or once it was answered.
    Moved,
    /// What the review was read from was replaced, which ends the review.
    Replaced(super::Replaced),
    /// Anything else, as the status line says it.
    Failed(String),
}

/// What a definition lookup asks about, taken from the window as the key was pressed.
struct Asking {
    /// The head of the snapshot on screen, whose tree the code on disk must be.
    head: review_core::ObjectId,
    /// The buffer's file, relative to the checkout or a whole path outside it.
    path: String,
    /// The buffer's text, which the file on disk must hold.
    lines: Arc<FullText>,
    /// The buffer's cursor.
    cursor: TextPos,
    /// The trust generation the lookup was asked in.
    epoch: u64,
}

/// The file a lookup asks about, as the checkout holds it on disk.
struct Source {
    /// The checkout's root, canonical, since language servers answer with canonical paths.
    root: std::path::PathBuf,
    /// The file.
    file: std::path::PathBuf,
    /// The language server for it.
    command: lsp::ServerCommand,
    /// Its text on disk, which is the text on screen.
    text: String,
}

/// The review of the checkout lookups run in.
fn checkout_of(parts: &Parts) -> Result<&review_core::Review, Unanswered> {
    parts
        .checkout
        .as_ref()
        .ok_or_else(|| Unanswered::Failed("this review has no code on disk".to_owned()))
}

/// The tree of the snapshot whose head is `head`, which the checkout must hold on disk.
fn tree_shown(
    parts: &Parts,
    head: &review_core::ObjectId,
) -> Result<review_core::ObjectId, Unanswered> {
    parts
        .review
        .snapshots()
        .tree_of(head)
        .map_err(|err| Unanswered::Failed(err.to_string()))
}

/// Checks that the checkout holds on disk what a lookup asks about, as it does before the trust
/// question and again as the lookup starts, since the disk may change while the question is
/// open: the tree `shown` of the snapshot on screen (see [`on_disk`]), and the file asked about
/// (see [`source`]), which it returns; runs in the background.
fn preflight(
    parts: &Parts,
    asking: &Asking,
    shown: &review_core::ObjectId,
) -> Result<Source, Unanswered> {
    let root = checkout_of(parts)?
        .repo()
        .work_tree()
        .ok_or_else(|| Unanswered::Failed("the repository has no working tree".to_owned()))?;
    on_disk(parts, shown)?;
    source(root, &asking.path, &asking.lines)
}

/// The file `path` of the checkout at `root` as it is on disk, which must hold the text
/// `lines` and have a language server configured.
///
/// The question counts only in the text on screen, as the cursor's line and column name its
/// bytes, which a file git keeps at its staged version under a filter driver, or one a sparse
/// checkout leaves off disk, need not hold even when the rest of the checkout does.
fn source(root: &Path, path: &str, lines: &FullText) -> Result<Source, Unanswered> {
    let failed = Unanswered::Failed;
    let root = root
        .canonicalize()
        .map_err(|err| failed(format!("cannot open {}: {err}", root.display())))?;
    let file = root.join(path);
    let command = lsp::server_for(&file)
        .ok_or_else(|| failed(format!("no language server is configured for {path}")))?;
    let text = std::fs::read_to_string(&file)
        .map_err(|err| failed(format!("cannot read {path}: {err}")))?;
    if !text.lines().eq(lines.lines.iter().map(String::as_str)) {
        return Err(failed(format!("{path} on disk is not what shows")));
    }
    Ok(Source {
        root,
        file,
        command,
        text,
    })
}

/// Whether the checkout holds on disk the tree `shown` of the snapshot on screen, recording
/// nothing; runs in the background.
fn on_disk(parts: &Parts, shown: &review_core::ObjectId) -> Result<(), Unanswered> {
    match checkout_of(parts)?.tree_on_disk() {
        Ok(tree) if tree == *shown => Ok(()),
        Ok(_) => Err(Unanswered::Moved),
        Err(review_core::Error::GitBusy(busy)) => Err(Unanswered::Failed(format!(
            "git is busy ({busy}); press g d again once it finishes"
        ))),
        Err(err) => Err(super::live::replaced(&err)
            .map_or_else(|| Unanswered::Failed(err.to_string()), Unanswered::Replaced)),
    }
}

/// Looks the definition up in the checkout, when it holds what a lookup asks about (see
/// [`preflight`] and [`find_definition`]), and reads that file, which must be what the snapshot
/// holds there (see [`as_in_snapshot`]), while the checkout still holds the snapshot once it is
/// answered; runs in the background.
fn look_up(parts: &Parts, asking: &Asking) -> Result<Definition, Unanswered> {
    let failed = Unanswered::Failed;
    let shown = tree_shown(parts, &asking.head)?;
    let source = preflight(parts, asking, &shown)?;
    let checkout = checkout_of(parts)?;
    let asked = Asked {
        servers: &parts.servers,
        epoch: asking.epoch,
        trusted: &|| trust_of(Some(checkout)),
    };
    let definition = find_definition(&asked, &source, asking.cursor)?;
    let target = std::fs::read_to_string(&definition.path)
        .map_err(|err| failed(format!("cannot read {}: {err}", definition.path.display())))?;
    // In the root's canonical spelling, which the server's answer need not share: Windows
    // canonical paths carry a `\\?\` prefix that no URI does.
    let target_path = definition
        .path
        .canonicalize()
        .unwrap_or_else(|_| definition.path.clone());
    // Inside the checkout, the path as the review names files, with `/` on every platform.
    let inside = target_path.strip_prefix(&source.root).ok().map(|relative| {
        relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/")
    });
    let path = inside
        .clone()
        .unwrap_or_else(|| target_path.display().to_string());
    // The answer counts only where the file read now has the line it names.
    let line = definition.position.line;
    let target_line = target.lines().nth(line).ok_or_else(|| {
        failed(format!(
            "{path} has no line {}, which the language server named",
            line + 1
        ))
    })?;
    let column = lsp::byte_column(target_line, definition.position.character);
    // A file outside the checkout, as in the standard library, opens as read from disk.
    if let Some(inside) = &inside {
        as_in_snapshot(&parts.review, &asking.head, inside, &target)?;
    }
    on_disk(parts, &shown)?;
    Ok(Definition {
        syntax: crate::syntax::analyze(&path, &target),
        lines: FullText::new(&target),
        path,
        line,
        column,
    })
}

/// Refuses a definition in the file `path` of the snapshot whose head is `head` when it holds
/// `text` on disk, other than the snapshot does, as a file git keeps at its staged version
/// under a filter can, though the tree on disk is the snapshot's: its line and column count in
/// the text on disk.
///
/// It looks the one path, relative to the checkout, up in the snapshot's tree, and compares
/// lines before anything is built from them; a file the snapshot does not hold stands.
fn as_in_snapshot(
    review: &review_core::Review,
    head: &review_core::ObjectId,
    path: &str,
    text: &str,
) -> Result<(), Unanswered> {
    let failed = |err: review_core::Error| Unanswered::Failed(err.to_string());
    let snapshots = review.snapshots();
    let Some(blob) = snapshots.tree_file(head, path).map_err(failed)? else {
        return Ok(());
    };
    match snapshots
        .blob_reader()
        .and_then(|mut reader| reader.read(&blob))
    {
        Ok(review_core::git::Blob::Content(bytes))
            if String::from_utf8_lossy(&bytes).lines().eq(text.lines()) =>
        {
            Ok(())
        }
        Ok(review_core::git::Blob::Content(_)) => Err(Unanswered::Failed(format!(
            "{path} on disk is not what shows"
        ))),
        Ok(review_core::git::Blob::Oversized { .. }) => {
            Err(Unanswered::Failed(format!("{path} is too large to show")))
        }
        Err(err) => Err(failed(err)),
    }
}

/// What a definition lookup asks the language servers with.
struct Asked<'a> {
    servers: &'a Servers,
    /// The trust generation the lookup was asked in.
    epoch: u64,
    /// The trust the stored grant gives.
    trusted: &'a dyn Fn() -> Trust,
}

/// Asks a language server for its root where the identifier at `cursor` in `source` is defined,
/// starting one on first use while the servers admit the lookup (see [`Servers::admit`]).
///
/// The server is told the file's text before every question, so an edit since the last one
/// never leaves it answering about the old text.
/// The handshake and the request run outside the servers' lock, with the server in the set,
/// so whatever stops the servers meanwhile stops it there and the wait fails.
/// A server whose handshake failed, or whose input or output broke, leaves the set, so the next
/// lookup launches another; one that found nothing or failed a request stays.
/// Once the server answered, the servers read the stored grant again whatever generation the
/// lookup was asked in, as the watch on the grant does (see [`Servers::guard`]), and a denial
/// drops the answer.
fn find_definition(
    asked: &Asked<'_>,
    source: &Source,
    cursor: TextPos,
) -> Result<lsp::Definition, Unanswered> {
    let failed = Unanswered::Failed;
    let Source {
        root,
        file,
        command,
        text,
    } = source;
    let line = text
        .lines()
        .nth(cursor.row)
        .ok_or_else(|| failed(format!("{} has no line {}", file.display(), cursor.row + 1)))?;
    let position = lsp::Position {
        line: cursor.row,
        character: lsp::utf16_column(line, cursor.col.min(line.len())),
    };
    let answered = {
        let client = asked
            .servers
            .admit(asked.epoch, command.program, asked.trusted, || {
                LanguageServer::launch(command, root).map_err(|err| err.to_string())
            })?;
        let initialized = client.lock().initialize(root);
        let shaken = initialized.is_ok();
        let answered = initialized.and_then(|()| {
            client
                .lock()
                .definition(file, text, position, DEFINITION_DEADLINE)
        });
        let ended = matches!(answered, Err(LspError::Io(_) | LspError::Protocol(_)));
        if !shaken || ended {
            asked.servers.retire(command.program, &client);
        }
        answered
    };
    match asked.servers.guard(asked.trusted) {
        Guarded::Read(reading) if !reading.trust.granted() => {
            return Err(Unanswered::Denied(reading.generation));
        }
        Guarded::Closed => return Err(Unanswered::Stale),
        Guarded::Read(_) | Guarded::Idle => {}
    }
    answered.map_err(|err| failed(err.to_string()))
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    /// The text `lib.rs` holds in these tests, on disk and on screen alike.
    const LIB: &str = "fn a() {}\n";

    /// The cursor on `a` in [`LIB`].
    const ON_A: TextPos = TextPos { row: 0, col: 3 };

    /// [`lsp::FAKE_SERVER`] as the language server, keeping its records and cues where it runs.
    #[cfg(target_os = "linux")]
    const FAKE: lsp::ServerCommand = lsp::ServerCommand {
        program: "sh",
        args: &["-c", lsp::FAKE_SERVER],
        language_id: "rust",
    };

    /// `lib.rs` in `dir`, holding [`LIB`] on disk and on screen, asked about with `command`.
    fn source_in(dir: &Path, command: lsp::ServerCommand) -> Source {
        std::fs::write(dir.join("lib.rs"), LIB).unwrap();
        let root = dir.canonicalize().unwrap();
        Source {
            file: root.join("lib.rs"),
            root,
            command,
            text: LIB.to_owned(),
        }
    }

    /// What a lookup of trust generation 0 asks with, the stored grant giving the trust
    /// `trusted` reads.
    fn asked<'a>(servers: &'a Servers, trusted: &'a dyn Fn() -> Trust) -> Asked<'a> {
        Asked {
            servers,
            epoch: 0,
            trusted,
        }
    }

    /// The processes the fake server noted as it started in `dir`.
    #[cfg(target_os = "linux")]
    fn started(dir: &Path) -> Vec<String> {
        let started = std::fs::read_to_string(dir.join("started")).unwrap();
        started.lines().map(str::to_owned).collect()
    }

    /// A stored grant gone once the language server answered, as when another window revoked
    /// it while the lookup waited, drops the answer, stops the server and moves the trust
    /// generation on, though a capture moved it on meanwhile, so the lookup no longer counts.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_denial_found_once_the_server_answered_stops_it_whatever_the_generation() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let source = source_in(dir.path(), FAKE);
        let answer = format!("{} 0", source.file.display());
        std::fs::write(dir.path().join("answer"), answer).unwrap();
        std::fs::write(dir.path().join("go"), "").unwrap();
        let generation = Arc::new(AtomicU64::new(0));
        let servers = Servers::new(Arc::clone(&generation));
        // The grant applies as the lookup is admitted; once the server answered, a capture has
        // shown and the grant is gone.
        let reads = std::cell::Cell::new(0);
        let trusted = || {
            reads.set(reads.get() + 1);
            if reads.get() == 1 {
                Trust::Granted
            } else {
                generation.fetch_add(1, Ordering::SeqCst);
                Trust::Denied
            }
        };

        let found = find_definition(&asked(&servers, &trusted), &source, ON_A);
        assert!(
            matches!(found, Err(Unanswered::Denied(2))),
            "{:?}",
            found.err()
        );
        assert_eq!(generation.load(Ordering::SeqCst), 2);
        assert_eq!(servers.len(), 0);
        let received = std::fs::read_to_string(dir.path().join("received")).unwrap();
        assert!(received.contains("textDocument/definition"), "{received}");
        let [process] = started(dir.path()).try_into().unwrap();
        assert!(
            !Path::new(&format!("/proc/{process}")).exists(),
            "the server still runs"
        );
    }

    /// A server that can answer nothing more, as its process died after the handshake, leaves
    /// the set, and the next lookup launches another.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_server_that_dies_is_retired() {
        let dir = tempfile::tempdir().unwrap();
        let source = source_in(dir.path(), FAKE);
        std::fs::write(dir.path().join("dies"), "").unwrap();
        let servers = Servers::new(Arc::default());
        let look_up = || find_definition(&asked(&servers, &|| Trust::Granted), &source, ON_A);

        assert!(matches!(look_up(), Err(Unanswered::Failed(_))));
        assert_eq!(servers.len(), 0, "the dead server stays");
        assert!(matches!(look_up(), Err(Unanswered::Failed(_))));
        assert_eq!(
            started(dir.path()).len(),
            2,
            "the next lookup reused the dead server"
        );
    }

    /// No language server starts once the stored grant no longer applies, as when trust was
    /// revoked in another window: the lookup finds trust denied before starting one.
    #[test]
    fn no_server_starts_once_trust_is_revoked() {
        let dir = tempfile::tempdir().unwrap();
        let rust = lsp::server_for(Path::new("lib.rs")).unwrap();
        let servers = Servers::new(Arc::default());
        let found = find_definition(
            &asked(&servers, &|| Trust::Denied),
            &source_in(dir.path(), rust),
            ON_A,
        );
        assert!(matches!(found, Err(Unanswered::Denied(1))));
        assert_eq!(servers.len(), 0);
    }

    /// A file whose text on disk is not what shows, as one git keeps at its staged version
    /// under a filter driver, is refused before any server is asked, since the cursor's line
    /// and column count in the text on screen.
    #[test]
    fn a_file_unlike_on_disk_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), LIB).unwrap();
        let staged = FullText::new(indoc! {"
            // staged
            fn a() {}
        "});
        let refused = source(dir.path(), "lib.rs", &staged).err();
        assert!(
            matches!(&refused, Some(Unanswered::Failed(why)) if why == "lib.rs on disk is not what shows"),
            "{refused:?}"
        );
    }
}
