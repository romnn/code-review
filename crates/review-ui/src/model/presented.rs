//! The keyboard context and review subjects that a front end showed in one frame.

use std::ops::Range;
use std::sync::Arc;

use review_core::tree::NodeKind;
use review_core::{MarkVerdict, ShownRun, UnitId};

use super::guard::Aim;
use super::picker::Results;
use super::preview::Opening;
use super::{Field, Mode, Model, Overlay};
use crate::keymap::Area;
use crate::rows::{Fold, Hunk, Layout, Link};
use crate::state::{self, Mark, Snapshot};
use crate::text::{Selection, TextPos};

/// What a front end drew: the rows of the code panes and the picker, and the messages.
#[derive(Default)]
pub struct FrameCoverage {
    /// Screen rows of the diff, including wrapped pieces.
    pub diff: Range<usize>,
    /// Lines of the whole-file buffer.
    pub buffer: Range<usize>,
    /// Picker result rows.
    pub picker: Range<usize>,
    /// How far the status line showed the messages, as [`crate::paint::bars::Status::said`]
    /// says, or 0 when an overlay covered them.
    pub said: u64,
}

/// The focus shown by a frame. A reopened text field receives a new identity.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct KeyFocus {
    area: Area,
    field: Option<(Field, u64)>,
    pub(super) overlay: Option<Overlay>,
}

impl KeyFocus {
    /// The areas the key matcher sees, from the window down to the focused pane or field.
    #[must_use]
    pub const fn contexts(self) -> [Area; 2] {
        [Area::Window, self.area]
    }

    /// The kind and identity of the field taking typed keys in the frame.
    #[must_use]
    pub const fn field_identity(self) -> Option<(Field, u64)> {
        self.field
    }

    /// The field taking typed keys in the frame.
    #[must_use]
    pub fn field(self) -> Option<Field> {
        self.field.map(|(field, _)| field)
    }
}

/// Input subjects from one completed draw. The driver accepts it only at presentation.
pub struct PresentedFrame {
    pub(super) shown: u64,
    pub(super) mode: Mode,
    pub(super) snapshot: Option<Snapshot>,
    pub(super) review: Result<ReviewTarget, Refusal>,
    pub(super) committed: Result<Mark, String>,
    pub(super) focus: KeyFocus,
    /// How far the frame showed the messages, which the next input answers.
    pub(super) said: u64,
    pub(super) folder: Option<String>,
    pub(super) file: Option<String>,
    pub(super) scroll_mode: bool,
    pub(super) scroll_origin: Option<super::cursor::On>,
    pub(super) pages: bool,
    pub(super) pdf_page: Option<usize>,
    pub(super) following: bool,
    pub(super) layout_pending: bool,
    pub(super) diff_origin: crate::find::Spot,
    pub(super) activate_diff: DiffActivation,
    pub(super) unit: Option<UnitId>,
    pub(super) layout_generation: u64,
    pub(super) data_entry: Option<usize>,
    pub(super) setting: Option<(u64, super::settings::Choice)>,
    pub(super) node: Option<(String, NodeKind)>,
    pub(super) tree_folder_open: bool,
    pub(super) hunk: Option<Hunk>,
    pub(super) diff_search: bool,
    pub(super) buffer: Option<(u64, TextPos)>,
    pub(super) buffer_has_previous: bool,
    pub(super) selection: Option<Selection>,
    pub(super) copy: Option<String>,
    pub(super) find: Option<ShownFind>,
    pub(super) filter: Option<u64>,
    open_buffer: Result<BufferAction, String>,
    pub(super) picker: Option<PickerTarget>,
    #[cfg(test)]
    pub(super) coverage: Range<usize>,
}

#[derive(Clone, Debug, Default)]
pub(super) enum DiffActivation {
    #[default]
    Hunk,
    Follow(Arc<[Link]>),
    Expand,
    Open(Opening),
}

pub(super) struct PickerTarget {
    pub(super) id: u64,
    pub(super) generation: u64,
    pub(super) results: Option<Arc<Results>>,
    /// The selected row, if drawn after its query finished.
    pub(super) selected: Option<usize>,
}

pub(super) struct ShownFind {
    pub(super) id: u64,
    pub(super) matches: Arc<Vec<crate::find::Match>>,
}

#[derive(Clone)]
enum BufferAction {
    Close {
        id: u64,
        hunk: Option<Hunk>,
    },
    Folder(Opening),
    File {
        path: String,
        hunk: Option<Hunk>,
        entry_line: Option<usize>,
    },
}

/// What Space does, as the frame it was pressed on decides it.
pub(super) enum Accept {
    /// Approves the units, or takes their approval back.
    Units,
    /// Approves one change of a unit.
    Run(ShownRun),
    /// Approves nothing yet: the frame hides lines of the hunk, so it shows in the diff first.
    Show(Hunk),
}

pub(super) struct ReviewTarget {
    pub(super) units: Vec<UnitId>,
    pub(super) accept: Accept,
    pub(super) approve: MarkVerdict,
    pub(super) flag: MarkVerdict,
    pub(super) data: bool,
    pub(super) text_only: usize,
}

impl ReviewTarget {
    pub(super) fn aim(&self) -> Option<Aim> {
        if self.data {
            return None;
        }
        Some(match &self.accept {
            Accept::Run(change)
            | Accept::Show(Hunk {
                change: Some(change),
                ..
            }) => Aim::Change(change.clone()),
            Accept::Show(_) | Accept::Units => Aim::Units(self.units.clone()),
        })
    }
}

pub(super) struct Refusal {
    pub(super) message: String,
    pub(super) reveal: Option<Hunk>,
    /// Whether the refusal shows the text of the data view it refuses to mark from, where the
    /// review keys mark.
    pub(super) text: bool,
}

impl From<String> for Refusal {
    fn from(message: String) -> Self {
        Self {
            message,
            reveal: None,
            text: false,
        }
    }
}

impl PresentedFrame {
    /// Includes the text selected in the front end's native field, if it belongs to this frame.
    pub fn field_selection(&mut self, field: Field, id: u64, text: String) {
        if self.focus.field_identity() == Some((field, id)) {
            self.copy = Some(text);
        }
    }

    pub(super) fn aim(&self) -> Option<(u64, Aim)> {
        Some((self.shown, self.review.as_ref().ok()?.aim()?))
    }

    pub(super) fn buffer_return(&self) -> Option<&Hunk> {
        match &self.open_buffer {
            Ok(BufferAction::Close { hunk, .. }) => hunk.as_ref(),
            _ => None,
        }
    }

    pub(super) fn hunk(&self) -> Option<&Hunk> {
        self.hunk.as_ref()
    }

    pub(super) fn same_selection(&self, model: &Model) -> bool {
        self.selection.is_some_and(|selection| {
            Some(selection) == model.selection()
                && self.focus.overlay == model.overlay
                && match selection.pane {
                    crate::text::Pane::Diff => self.layout_generation == model.layout_generation,
                    crate::text::Pane::Source => self.accepts_buffer(model),
                    _ => true,
                }
        })
    }

    pub(super) fn accepts_buffer(&self, model: &Model) -> bool {
        self.shown == model.shown
            && self.mode == Mode::Buffer
            && model.mode == Mode::Buffer
            && self
                .buffer
                .zip(model.buffer.as_ref())
                .is_some_and(|((id, _), buffer)| id == buffer.id)
    }

    pub(super) fn accepts_diff(&self, model: &Model) -> bool {
        self.shown == model.shown
            && self.file.as_deref() == model.diff_file()
            && self.folder.as_deref() == model.folder()
    }
}

impl DiffActivation {
    /// Resolves Enter's move or expansion once for each hunk when its rows are built: the moves
    /// its rows name, else what its header's note expands, whether or not its header shows.
    pub(super) fn for_hunks(layout: &Layout, ranges: &[Range<usize>]) -> Arc<[Self]> {
        ranges
            .iter()
            .zip(&layout.hunk_notes)
            .map(|(range, header)| {
                let mut links: Vec<Link> = Vec::new();
                for note in layout.notes_in(layout.rows_on_screen(range.clone())) {
                    if let Some(link) = &note.link
                        && !links.iter().any(|known| known.id == link.id)
                    {
                        links.push(link.clone());
                    }
                }
                if !links.is_empty() {
                    return Self::Follow(links.into());
                }
                match header.fold {
                    Some(Fold::Expand) => Self::Expand,
                    Some(Fold::Gap { .. }) | None => Self::Hunk,
                }
            })
            .collect()
    }
}

impl Model {
    fn frame_focus(&self) -> KeyFocus {
        let field = self
            .typing_field()
            .and_then(|field| Some((field, self.field_id(field)?)));
        KeyFocus {
            area: self.area(),
            field,
            overlay: self.overlay,
        }
    }

    /// The keyboard focus of the last frame the front end showed.
    #[must_use]
    pub fn presented_focus(&self) -> KeyFocus {
        self.presented_frame.as_ref().map_or(
            KeyFocus {
                area: Area::Tree,
                field: None,
                overlay: None,
            },
            |frame| frame.focus,
        )
    }

    /// Resolves input against the same selection and rows that the front end drew.
    #[must_use]
    pub fn frame_targets(&self, coverage: &FrameCoverage) -> PresentedFrame {
        PresentedFrame {
            shown: self.shown,
            mode: self.mode,
            snapshot: self.snapshot.clone(),
            review: self.frame_review(coverage),
            committed: self.frame_committed(),
            focus: self.frame_focus(),
            said: coverage.said,
            folder: self.folder().map(str::to_owned),
            file: self.diff_file().map(str::to_owned),
            scroll_mode: self.scroll_mode,
            scroll_origin: self.scrolled_from.clone(),
            pages: self.viewing_pages(),
            pdf_page: self.shows_pdf().then_some(self.pdfs.page),
            following: self.following(),
            layout_pending: self.layout_pending_initial(),
            diff_origin: self.search_spot(),
            activate_diff: self.frame_diff_activation(),
            unit: self.frame_hunk().map(|hunk| hunk.unit),
            layout_generation: self.layout_generation,
            data_entry: self.shows_data().then_some(self.data.entry),
            setting: self
                .settings_panel
                .as_ref()
                .map(|panel| (panel.id, panel.cursor.clone())),
            node: self.cursor_identity(),
            tree_folder_open: self
                .tree_node()
                .is_some_and(|node| node.kind == NodeKind::Directory && !self.folded(node)),
            hunk: self
                .hunk()
                .and_then(|index| self.rows.hunks.get(index))
                .cloned(),
            diff_search: self.diff_search_active(),
            buffer: self
                .buffer
                .as_ref()
                .map(|buffer| (buffer.id, buffer.cursor)),
            buffer_has_previous: self
                .buffer
                .as_ref()
                .is_some_and(|buffer| buffer.previous.is_some()),
            selection: self.selection(),
            copy: self
                .selection()
                .filter(|selection| {
                    (selection.pane == crate::text::Pane::Overlay) == self.overlay.is_some()
                })
                .and_then(|_| self.selected_text()),
            filter: self.field_id(Field::Filter),
            find: self.find.as_ref().map(|find| ShownFind {
                id: find.id,
                matches: Arc::clone(&find.matches),
            }),
            open_buffer: self.frame_open_buffer(),
            picker: self.picker.as_ref().map(|picker| PickerTarget {
                id: picker.id,
                generation: picker.generation,
                results: picker.results.clone(),
                selected: (!picker.searching && coverage.picker.contains(&picker.selected))
                    .then_some(picker.selected),
            }),
            #[cfg(test)]
            coverage: coverage.diff.clone(),
        }
    }

    pub(super) fn present(&mut self, frame: PresentedFrame) {
        self.presented_frame = Some(Arc::new(frame));
    }

    fn frame_diff_activation(&self) -> DiffActivation {
        if self.mode != Mode::Diff || self.shows_data() {
            return DiffActivation::Hunk;
        }
        let Some((hunk, activation)) = self.hunk().and_then(|hunk| {
            Some((
                self.rows.hunks.get(hunk)?,
                self.installed_view()?.activation.get(hunk)?,
            ))
        }) else {
            return DiffActivation::Hunk;
        };
        // Enter on a fold row opens it in place, in a folder's diff too.
        if matches!(activation, DiffActivation::Hunk)
            && !self.rows.is_folded(hunk.unit)
            && self.diff_file().is_none()
            && self.folder.is_some()
            && let Some(opening) = self.folder_opening(false)
        {
            DiffActivation::Open(opening)
        } else {
            activation.clone()
        }
    }

    fn frame_review(&self, coverage: &FrameCoverage) -> Result<ReviewTarget, Refusal> {
        if self.overlay.is_some() {
            return Err("Nothing here to review".to_owned().into());
        }
        if let Some(why) = self.data_refusal() {
            return Err(why.into());
        }
        if let Some(refusal) = self.packages_refusal() {
            return Err(refusal);
        }
        if self.snapshot.is_some()
            && self.mode == Mode::Diff
            && !self.shows_data()
            && self.installed_view().is_some()
            && self.hunk().is_none()
        {
            return Err("Not marked: no hunk selected".to_owned().into());
        }
        let units = self.review_target()?;
        let hunk = self.frame_hunk();
        if self.mode == Mode::Diff
            && !self.shows_data()
            && let Some(hunk) = hunk
            && !self
                .hunk()
                .is_some_and(|index| self.hunk_intersects(index, &coverage.diff))
        {
            return Err(Refusal {
                message: "Not marked: it was off screen".to_owned(),
                reveal: Some(hunk.clone()),
                text: false,
            });
        }
        if self.mode == Mode::Buffer
            && !self
                .buffer
                .as_ref()
                .is_some_and(|buffer| coverage.buffer.contains(&buffer.cursor.row))
        {
            return Err("Not marked: the cursor is off screen".to_owned().into());
        }
        let Some(view) = self.view() else {
            return Err("Nothing here to review".to_owned().into());
        };
        let badges = state::badges(&view, &units, &self.pending);
        let approve = state::toggled(&badges, MarkVerdict::Accepted);
        let accept = hunk.map_or(Accept::Units, |hunk| {
            // The buffer shows the new version only.
            let removal_hidden = self.mode == Mode::Buffer && hunk.removes_lines(&view);
            match &hunk.change {
                Some(_) if removal_hidden => Accept::Show(hunk.clone()),
                Some(change) => Accept::Run(change.clone()),
                // Folded, the unit hides its changes since it was reviewed.
                None if crate::rows::shows_changes_apart(&view, hunk.unit) => {
                    Accept::Show(hunk.clone())
                }
                None if removal_hidden && approve == MarkVerdict::Accepted => {
                    Accept::Show(hunk.clone())
                }
                None => Accept::Units,
            }
        });
        Ok(ReviewTarget {
            units,
            accept,
            approve,
            flag: state::toggled(&badges, MarkVerdict::Flagged),
            data: self.shows_data(),
            text_only: self.rows.data.as_ref().map_or(0, |data| {
                let open = data
                    .text_only
                    .iter()
                    .filter(|&&unit| self.unit_open(Some(&view), unit));
                open.count()
            }),
        })
    }

    pub(super) fn hunk_intersects(&self, hunk: usize, coverage: &Range<usize>) -> bool {
        self.hunk_rows.get(hunk).is_some_and(|rows| {
            !rows.is_empty()
                && !coverage.is_empty()
                && rows.start < coverage.end
                && rows.end > coverage.start
        })
    }

    fn frame_open_buffer(&self) -> Result<BufferAction, String> {
        if self.overlay.is_some() {
            return Err(String::new());
        }
        if self.mode == Mode::Buffer {
            return self
                .buffer
                .as_ref()
                .map(|buffer| BufferAction::Close {
                    id: buffer.id,
                    hunk: self.buffer_return_hunk(),
                })
                .ok_or_else(String::new);
        }
        let hunk = self
            .hunk()
            .and_then(|index| self.rows.hunks.get(index))
            .cloned();
        let data = self.shows_data();
        if let Some(path) = self.diff_file()
            && (self.mode == Mode::Tree || data || hunk.is_some() || self.layout_pending_initial())
        {
            return Ok(BufferAction::File {
                path: path.to_owned(),
                hunk,
                entry_line: self.entry_head_line(),
            });
        }
        if self.diff_file().is_none()
            && self.folder.is_some()
            && let Some(opening) = self.folder_opening(true)
        {
            return Ok(BufferAction::Folder(opening));
        }
        Err("No hunk selected".to_owned())
    }

    pub(super) fn toggle_buffer(&mut self) {
        let Some(frame) = self
            .presented_frame
            .clone()
            .filter(|frame| frame.shown == self.shown)
        else {
            return;
        };
        match frame.open_buffer.clone() {
            Ok(BufferAction::Close { id, hunk }) => {
                if self.buffer.as_ref().is_some_and(|buffer| buffer.id == id) {
                    self.leave_buffer_at(hunk.as_ref());
                }
            }
            Ok(BufferAction::Folder(opening)) => {
                self.enter_mode(Mode::Diff);
                self.open_file_from_preview(opening);
            }
            Ok(BufferAction::File {
                path,
                hunk,
                entry_line,
            }) => {
                if self.diff_file() != Some(&path) {
                    self.show_file(&path);
                }
                self.open_review_buffer(&path, hunk.as_ref(), entry_line);
            }
            Err(why) if !why.is_empty() => self.notice(why),
            Err(_) => {}
        }
    }
}
