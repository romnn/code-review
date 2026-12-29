//! Saving the view state of the review whenever it changes: which folders of the file tree
//! are folded, where the reviewer is, and the pull requests found; loading it and its stored
//! form are [`crate::folders`].

use crate::folders::{FRONT_END, Place, ViewState, restored};

use super::effects::{Because, Outcome, Subject};
use super::pool::Lane;
use super::selected::Destination;
use super::{Effect, Model};

/// The saving of the view state.
#[derive(Default)]
pub(super) struct Saver {
    /// Whether the view state of an opened review is saved; nothing is before the review opens.
    active: bool,
    /// The view state as last saved, or being saved, or as loaded.
    saved: ViewState,
    /// Whether a save is running; changes made meanwhile are saved once it finishes, so saves
    /// never overtake each other.
    pub(super) saving: bool,
    /// Whether a save has failed and said so on the status line; later failures go to the log
    /// alone.
    failed: bool,
}

impl Saver {
    /// Whether a save is running.
    pub(super) fn busy(&self) -> bool {
        self.saving
    }
}

impl Model {
    /// Folds the saved folders of the shown tree, opens at the saved place when the shown
    /// revision still has it, and saves every later change of either.
    pub(super) fn restore_view_state(&mut self, saved: ViewState) {
        self.reproject(|model| {
            model.tree_collapsed = restored(saved.collapsed.clone(), &model.tree);
        });
        if !saved
            .place
            .as_ref()
            .is_some_and(|place| self.restore_place(place))
        {
            self.select_first_file();
        }
        self.folders.saved = saved;
        self.folders.active = true;
    }

    /// Shows the file of `place` at its hunk, when the shown revision still has that file
    /// outside the folded folders, which stay folded; a unit it no longer has leaves the file at
    /// its first hunk that needs the reviewer.
    ///
    /// The unit lands once the file's rows are laid out, however long its analysis, its text or
    /// its layout takes. Returns whether the file shows.
    fn restore_place(&mut self, place: &Place) -> bool {
        let shown = self.visible_tree().iter().any(|&index| {
            self.tree.get(index).is_some_and(|node| {
                node.kind == review_core::tree::NodeKind::File && node.path == place.path
            })
        });
        if !shown {
            return false;
        }
        match place.unit.as_deref().and_then(|unit| unit.parse().ok()) {
            Some(unit) => self.open_file(&place.path, |_| {
                Destination::AtOnce(crate::rows::Hunk { unit, change: None })
            }),
            None => self.show_file(&place.path),
        }
        true
    }

    /// Where the reviewer is as they quit: the shown file and its selected hunk's first unit, or
    /// the place last saved while the shown file's rows are not laid out yet.
    fn current_place(&self) -> Option<Place> {
        let path = self.selected.clone()?;
        // While a folder's diff shows, the review opens again where the reviewer left the
        // selected file.
        if self.folder.is_some() {
            let unit = self
                .places
                .get(&path)
                .and_then(|place| match &place.on {
                    super::Left::Reviewing { hunk, .. }
                    | super::Left::Elsewhere(super::cursor::On::Hunk(hunk)) => Some(hunk.unit),
                    super::Left::Elsewhere(_) => None,
                })
                .map(|unit| unit.to_string());
            return Some(Place { path, unit });
        }
        let laid_out = self
            .rows
            .files
            .first()
            .is_some_and(|file| file.path == path);
        if !laid_out {
            return self.folders.saved.place.clone();
        }
        let unit = self.hunk_units().first().map(ToString::to_string);
        Some(Place { path, unit })
    }

    /// Saves the view state in the background when it differs from what was last saved: the
    /// folded folders whenever they change, the place and the pull requests found when the
    /// reviewer quits. Runs after every update, however it changed, while the engine runs.
    ///
    /// So moving around and looking up write nothing, and a review left without quitting, as
    /// when the app is killed, opens as it last quit.
    pub(super) fn save_view_state(&mut self) {
        if !self.folders.active || self.folders.saving {
            return;
        }
        let mut collapsed: Vec<String> = self.tree_collapsed.iter().cloned().collect();
        collapsed.sort_unstable();
        let saved = &self.folders.saved;
        let state = if self.quitting.waits() {
            ViewState {
                collapsed,
                place: self.current_place(),
                pull_requests: self.pulls.latest(),
            }
        } else if collapsed == saved.collapsed {
            return;
        } else {
            ViewState {
                collapsed,
                ..saved.clone()
            }
        };
        if state == self.folders.saved {
            return;
        }
        if self.engine.is_none() {
            return;
        }
        self.folders.saved = state.clone();
        self.folders.saving = true;
        self.spawn_with(Lane::Own, Subject::Always(Because::Save), move |parts| {
            Outcome::FoldersSaved(parts.review.save_view_state(FRONT_END, &state))
        });
    }

    /// Takes in a save of the view state: a failure goes to the log, and to the status line
    /// the first time, unless the reviewer is quitting, when the status line keeps what
    /// quitting says, such as a mark that failed.
    ///
    /// Changes made while the save ran are saved by the update this completion ends with.
    pub(super) fn folders_saved(&mut self, saved: Result<(), review_core::Error>) {
        if let Err(err) = saved {
            self.effect(Effect::Log(format!(
                "failed to save the view state: {err:#}"
            )));
            if !self.folders.failed && self.quitting == super::Quitting::No {
                self.folders.failed = true;
                self.fail(format!("Place not saved: {err}"));
            }
        }
    }
}
