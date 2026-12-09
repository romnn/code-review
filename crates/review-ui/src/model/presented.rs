//! The keyboard context and review subjects that a front end showed in one frame.

use std::ops::Range;
use std::sync::Arc;

use review_core::{MarkVerdict, ShownRun, UnitId};

use super::guard::Aim;
use super::picker::{Entry, Results};
use super::preview::Opening;
use super::{Field, Mode, Model, Overlay};
use crate::keymap::Area;
use crate::rows::Hunk;
use crate::state::{self, Mark, Snapshot};
use crate::text::{Selection, TextPos};

/// The rows a front end actually drew in each code pane.
#[derive(Default)]
pub struct FrameCoverage {
    /// Screen rows of the diff, including wrapped pieces.
    pub diff: Range<usize>,
    /// Lines of the whole-file buffer.
    pub buffer: Range<usize>,
}

/// The focus shown by a frame. A reopened text field receives a new identity.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct KeyFocus {
    area: Area,
    field: Option<(Field, u64)>,
    overlay: Option<Overlay>,
}

impl KeyFocus {
    /// The areas the key matcher sees, from the window down to the focused pane or field.
    #[must_use]
    pub const fn contexts(self) -> [Area; 2] {
        [Area::Window, self.area]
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
    focus: KeyFocus,
    layout_generation: u64,
    data_entry: Option<usize>,
    setting: Option<super::settings::Choice>,
    node: Option<String>,
    hunk: Option<usize>,
    buffer: Option<(u64, TextPos)>,
    selection: Option<Selection>,
    find: Option<ShownFind>,
    open_buffer: Result<BufferAction, String>,
    pub(super) picker: Option<PickerTarget>,
    #[cfg(test)]
    pub(super) coverage: Range<usize>,
}

pub(super) struct PickerTarget {
    pub(super) id: u64,
    pub(super) entry: Option<Entry>,
    pub(super) results: Option<Arc<Results>>,
    pub(super) selected: usize,
}

struct ShownFind {
    id: u64,
    current: Option<usize>,
    matches: Arc<Vec<crate::find::Match>>,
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

pub(super) enum Accept {
    Units,
    Run(ShownRun),
    Unfold(UnitId),
}

pub(super) struct ReviewTarget {
    pub(super) units: Vec<UnitId>,
    pub(super) what: String,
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
            Accept::Run(change) => Aim::Change(change.clone()),
            Accept::Unfold(_) | Accept::Units => Aim::Units(self.units.clone()),
        })
    }
}

pub(super) struct Refusal {
    pub(super) message: String,
    pub(super) reveal: Option<Hunk>,
}

impl From<String> for Refusal {
    fn from(message: String) -> Self {
        Self {
            message,
            reveal: None,
        }
    }
}

impl PresentedFrame {
    pub(super) fn same_selection(&self, model: &Model) -> bool {
        self.shown == model.shown
            && self.focus.overlay == model.overlay
            && self.layout_generation == model.layout_generation
            && self.selection == model.selection()
    }

    /// Whether an operation on the presented place can also update navigation in the next frame.
    pub(super) fn same_place(&self, model: &Model) -> bool {
        self.shown == model.shown
            && self.focus == model.frame_focus()
            && self.node.as_deref() == model.tree_node().map(|node| node.path.as_str())
            && self.buffer
                == model
                    .buffer
                    .as_ref()
                    .map(|buffer| (buffer.id, buffer.cursor))
            && match (&self.find, &model.find) {
                (Some(shown), Some(find)) => {
                    shown.id == find.id
                        && shown.current == find.current
                        && Arc::ptr_eq(&shown.matches, &find.matches)
                }
                (None, None) => true,
                _ => false,
            }
            && self.layout_generation == model.layout_generation
            && self.data_entry == model.shows_data().then_some(model.data.entry)
            && self.setting.as_ref() == model.settings_panel.as_ref().map(|panel| &panel.cursor)
            && self.hunk == model.hunk()
    }
}

impl Model {
    fn frame_focus(&self) -> KeyFocus {
        let field = self.typing_field().and_then(|typing| {
            self.fields()
                .into_iter()
                .find(|state| state.field == typing)
                .map(|state| (typing, state.id))
        });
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
                area: Area::Window,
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
            layout_generation: self.layout_generation,
            data_entry: self.shows_data().then_some(self.data.entry),
            setting: self
                .settings_panel
                .as_ref()
                .map(|panel| panel.cursor.clone()),
            node: self.tree_node().map(|node| node.path.clone()),
            hunk: self.hunk(),
            buffer: self
                .buffer
                .as_ref()
                .map(|buffer| (buffer.id, buffer.cursor)),
            selection: self.selection(),
            find: self.find.as_ref().map(|find| ShownFind {
                id: find.id,
                current: find.current,
                matches: Arc::clone(&find.matches),
            }),
            open_buffer: self.frame_open_buffer(),
            picker: self.picker.as_ref().map(|picker| PickerTarget {
                id: picker.id,
                entry: picker.entry().cloned(),
                results: picker.results.clone(),
                selected: picker.selected,
            }),
            #[cfg(test)]
            coverage: coverage.diff.clone(),
        }
    }

    pub(super) fn present(&mut self, frame: PresentedFrame) {
        self.presented_frame = Some(Arc::new(frame));
    }

    fn frame_review(&self, coverage: &FrameCoverage) -> Result<ReviewTarget, Refusal> {
        if self.overlay.is_some() {
            return Err("Nothing here to review.".to_owned().into());
        }
        if let Some(why) = self.data_refusal() {
            return Err(why.into());
        }
        if self.snapshot.is_some()
            && self.mode == Mode::Diff
            && !self.shows_data()
            && self.installed_view().is_some()
            && self.hunk().is_none()
        {
            return Err(self.no_hunk_message().into());
        }
        let (units, what) = self.review_target()?;
        let hunk = self.frame_hunk();
        if self.mode == Mode::Diff
            && !self.shows_data()
            && let Some(hunk) = hunk
            && !self
                .hunk()
                .is_some_and(|index| self.hunk_intersects(index, &coverage.diff))
        {
            return Err(Refusal {
                message: format!(
                    "Hunk {} of {} was off screen; press again once it shows.",
                    self.hunk().map_or(0, |index| index + 1),
                    self.rows.hunks.len(),
                ),
                reveal: Some(hunk.clone()),
            });
        }
        if self.mode == Mode::Buffer
            && !self
                .buffer
                .as_ref()
                .is_some_and(|buffer| coverage.buffer.contains(&buffer.cursor.row))
        {
            return Err("The buffer cursor is off screen.".to_owned().into());
        }
        let Some(view) = self.view() else {
            return Err("Nothing here to review.".to_owned().into());
        };
        let accept = hunk.map_or(Accept::Units, |hunk| {
            if let Some(change) = &hunk.change {
                Accept::Run(change.clone())
            } else if crate::rows::shows_changes_apart(&view, hunk.unit) {
                Accept::Unfold(hunk.unit)
            } else {
                Accept::Units
            }
        });
        let badges = state::badges(&view, &units, &self.pending);
        Ok(ReviewTarget {
            units,
            what,
            accept,
            approve: state::toggled(&badges, MarkVerdict::Accepted),
            flag: state::toggled(&badges, MarkVerdict::Flagged),
            data: self.shows_data(),
            text_only: self
                .rows
                .data
                .as_ref()
                .map_or(0, |data| data.text_only.len()),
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
        Err(self.no_hunk_message())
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
            Err(why) if !why.is_empty() => self.set_status(why),
            Err(_) => {}
        }
    }
}
