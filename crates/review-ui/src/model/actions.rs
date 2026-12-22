//! The actions keys trigger, by the names the keymap table gives them, and what each does.
//!
//! The variant names are exactly the action names of [`crate::keymap`], so `[keys]` overrides,
//! QA mode's `action <name>` and the front ends' key bindings all name the same actions.

use review_core::MarkVerdict;

use super::picker::Kind;
use super::{Effect, Mode, Model, Overlay, QuitKind, Screen, SheetStep};

/// Declares [`Action`] with its variants' names.
macro_rules! actions {
    ($($(#[$doc:meta])* $name:ident,)*) => {
        /// An action a key triggers, named as the keymap names it.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Action {
            $($(#[$doc])* $name,)*
        }

        impl Action {
            /// Every action.
            pub const ALL: &[Self] = &[$(Self::$name,)*];

            /// The action's name, as the keymap and `[keys]` name it.
            #[must_use]
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$name => stringify!($name),)*
                }
            }
        }
    };
}

actions! {
    /// Moves the tree cursor down, previewing the file it lands on.
    TreeDown,
    /// Moves the tree cursor up, previewing the file it lands on.
    TreeUp,
    /// Folds the folder under the tree cursor, or moves to its parent.
    TreeCollapse,
    /// Unfolds the folder under the tree cursor, or opens the file's diff.
    TreeExpand,
    /// In the tree, folds or unfolds a folder or opens a file's diff; in the diff, follows the
    /// selected hunk's move or expands a collapsed unit.
    Activate,
    /// Opens the diff of the file under the tree cursor.
    FocusDiff,
    /// Switches between the files and the code: from the tree to the diff, and from the diff
    /// or the buffer back to the tree.
    SwitchPane,
    /// Folds every folder.
    CloseAllFolds,
    /// Unfolds every folder.
    OpenAllFolds,
    /// Shows only the files that still need review, or every file again.
    ToggleNeedsReview,
    /// Scrolls the diff a line down; the selected hunk follows the view.
    LineDown,
    /// Scrolls the diff a line up; the selected hunk follows the view.
    LineUp,
    /// Scrolls the diff so the selected hunk is in its middle, as vim's `zz` centers a line.
    CenterHunk,
    /// Selects the next hunk, reviewed or not, going on into the next file after the last when
    /// the hunk keys cross files; in scroll mode, scrolls the diff a line down instead.
    NextHunk,
    /// Selects the previous hunk, reviewed or not, going back into the previous file before
    /// the first when the hunk keys cross files; in scroll mode, scrolls the diff a line up
    /// instead.
    PreviousHunk,
    /// Turns scroll mode on or off: while it is on, the hunk keys scroll the diff a line.
    ToggleScrollMode,
    /// Selects the next hunk that needs the reviewer, in this file or the next one that has
    /// one.
    NextOpenHunk,
    /// Selects the previous hunk that needs the reviewer, in this file or the previous one that
    /// has one.
    PreviousOpenHunk,
    /// Selects the first hunk.
    FirstHunk,
    /// Selects the last hunk.
    LastHunk,
    /// Scrolls the diff, or moves the buffer cursor, half a page down.
    HalfPageDown,
    /// Scrolls the diff, or moves the buffer cursor, half a page up.
    HalfPageUp,
    /// Pans the code of the diff or the buffer half its width right, to see the end of long
    /// lines.
    PanRight,
    /// Pans the code of the diff or the buffer half its width back left.
    PanLeft,
    /// Folds or unfolds the selected hunk.
    ToggleFold,
    /// Moves to the next file in the visible tree, past folded folders, or steps to the next
    /// match of a diff search.
    NextFile,
    /// Moves to the previous file in the visible tree, past folded folders, or steps to the
    /// previous match of a diff search.
    PreviousFile,
    /// Goes back from the diff to the files.
    FocusTree,
    /// Opens the whole file at the selected hunk, or goes back to the diff.
    ToggleBuffer,
    /// Approves what the keys act on, or takes the approval back.
    ToggleApprove,
    /// Flags what the keys act on as needing review, or takes the flag back.
    ToggleFlag,
    /// Takes what the keys act on back to unreviewed.
    ResetReview,
    /// Approves every unit of the checkout's capture on screen that its commits hold and the
    /// working tree leaves as committed.
    ApproveCommitted,
    /// Switches to a newer revision, or fetches one.
    Refresh,
    /// Asks whether to trust the checkout, or revokes trust in it.
    ToggleTrust,
    /// In the trust question, trusts the checkout until revoked.
    TrustCheckout,
    /// Copies the selected hunk's first unit ID.
    YankUnitId,
    /// Moves the buffer cursor down a line.
    CursorDown,
    /// Moves the buffer cursor up a line.
    CursorUp,
    /// Moves the buffer cursor to the next identifier.
    NextWord,
    /// Moves the buffer cursor to the previous identifier.
    PreviousWord,
    /// Moves the buffer cursor to the first line.
    BufferTop,
    /// Moves the buffer cursor to the last line.
    BufferBottom,
    /// Filters the tree, or finds in the diff or the buffer.
    OpenFind,
    /// Steps to the next match.
    FindNext,
    /// Steps to the previous match.
    FindPrevious,
    /// Goes to the definition of the identifier under the buffer cursor.
    GoToDefinition,
    /// Goes back to the buffer a definition jump left.
    JumpBack,
    /// In the buffer, closes the find results, then returns from a definition, then goes back
    /// to the diff.
    Dismiss,
    /// Cancels the search or the tree's filter being typed.
    CloseFind,
    /// Opens the pull request overview.
    ToggleOverview,
    /// Applies the next diff style.
    ToggleDiffStyle,
    /// Widens the diff across the window.
    ScreenNext,
    /// Brings the files back beside the diff.
    ScreenPrevious,
    /// Shows or hides the files.
    ToggleSidebar,
    /// Opens the cheat sheet.
    ToggleHelp,
    /// Closes the open overlay.
    CloseOverlay,
    /// Scrolls the cheat sheet or the overview a line down.
    SheetDown,
    /// Scrolls the cheat sheet or the overview a line up.
    SheetUp,
    /// Scrolls the cheat sheet or the overview half its height down.
    SheetPageDown,
    /// Scrolls the cheat sheet or the overview half its height up.
    SheetPageUp,
    /// Copies the selected text.
    Copy,
    /// Clears the tree's filter.
    ClearFilter,
    /// Opens the file finder.
    FindFiles,
    /// Opens the content search.
    SearchContent,
    /// Selects the picker's next entry.
    PickerNext,
    /// Selects the picker's previous entry.
    PickerPrevious,
    /// Opens the picker's selected entry.
    PickerOpen,
    /// Switches the picker between the changed files and the whole tree.
    PickerScope,
    /// Gives the picker's list the keys.
    PickerBrowse,
    /// Gives the picker's query the keys.
    PickerEdit,
    /// Closes the picker.
    PickerClose,
    /// Makes the code larger.
    ZoomIn,
    /// Makes the code smaller.
    ZoomOut,
    /// Puts the code back at its configured size.
    ZoomReset,
    /// Toggles full screen.
    ToggleFullscreen,
    /// Closes the window, which quits.
    CloseWindow,
    /// Quits.
    Quit,
    /// Opens the settings list.
    OpenSettings,
    /// Shows the diff side by side or unified.
    ToggleLayout,
    /// Shows approved hunks or folds them.
    ToggleApproved,
    /// Shows the whole file around its changes, or each hunk apart.
    ToggleView,
    /// Shows a JSON, TOML or YAML file's changes by path in place of its text, or its text again.
    ToggleData,
    /// Hides a data view's key reorders, which then leave the hunks that make them to the
    /// text, or shows them again.
    ToggleKeyOrder,
    /// Wraps long lines of code onto more rows, or cuts them and pans sideways.
    ToggleWrap,
    /// Shows or hides the pixels that changed over a changed image's head.
    ToggleChangedPixels,
    /// Shows or hides a changed PDF's rendered page pair, in a terminal.
    TogglePages,
    /// Shows the next page pair of a changed PDF.
    NextPage,
    /// Shows the previous page pair of a changed PDF.
    PreviousPage,
    /// Opens a changed PDF's pages in the page viewer at the page pair the text diff shows, or
    /// goes back to the text from there, in a window.
    ViewPages,
    /// Zooms the page viewer's pages in.
    ZoomPagesIn,
    /// Zooms the page viewer's pages out.
    ZoomPagesOut,
    /// Fits the page viewer's pages to its width again.
    FitPages,
    /// Moves the settings cursor down, previewing the entry.
    SettingsNext,
    /// Moves the settings cursor up, previewing the entry.
    SettingsPrevious,
    /// Applies and remembers the settings entry under the cursor.
    SettingsApply,
    /// Gives the settings search field the keys.
    SettingsSearch,
    /// Gives the settings list the keys, keeping the search.
    SettingsBrowse,
    /// Closes the settings list, keeping what was applied.
    SettingsClose,
}

impl Action {
    /// The action named `name`, as the keymap names it.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|action| action.name() == name)
    }
}

impl Model {
    /// Does what `action` does where the keyboard is now, as a press of a key bound to it; an
    /// action the front end cannot honor (see [`crate::front_end::Capabilities::allows`]) does
    /// nothing. Keys the front end delivers go to [`Self::key`] instead, which says whether
    /// they repeat.
    pub fn dispatch(&mut self, action: Action) {
        self.act(super::guard::KeyInput::pressed(action));
    }

    /// Does what `action` does where the keyboard is now.
    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive dispatch over every action, an arm each, read top to bottom"
    )]
    #[tracing::instrument(skip_all, fields(?action))]
    pub(super) fn perform(&mut self, action: Action) {
        if !self.settings.front_end.capabilities().allows(action) {
            return;
        }
        let presented = self.presented_frame.clone();
        let frame = presented.as_deref();
        let capture = frame.filter(|frame| frame.shown == self.shown);
        let pane = capture.filter(|_| self.overlay.is_none());
        let diff = capture.filter(|frame| frame.accepts_diff(self));
        let diff_projection =
            diff.filter(|frame| frame.layout_generation == self.layout_generation);
        let buffer = capture.filter(|frame| frame.accepts_buffer(self));
        let tree = capture.filter(|frame| frame.mode == Mode::Tree && self.mode == Mode::Tree);
        let picker = frame
            .and_then(|frame| frame.picker.as_ref())
            .is_some_and(|shown| {
                self.picker
                    .as_ref()
                    .is_some_and(|picker| picker.id == shown.id)
            });
        let setting = frame
            .and_then(|frame| frame.setting.as_ref())
            .filter(|(id, _)| {
                self.settings_panel
                    .as_ref()
                    .is_some_and(|panel| panel.id == *id)
            });
        self.end_pages_glide();
        // Esc in the files, the diff or the buffer drops a selection before it steps back, the
        // buffer's only once its find results are closed.
        // An overlay, the find bar, the picker and the page viewer, whose Esc is also its
        // button's, keep their own Esc.
        let drops_selection_first = match action {
            Action::ClearFilter | Action::FocusTree => true,
            Action::Dismiss => frame.is_some_and(|frame| frame.find.is_none()),
            _ => false,
        };
        if drops_selection_first
            && frame.is_some_and(|frame| frame.same_selection(self))
            && self.dismiss_selection()
        {
            return;
        }
        match action {
            Action::TreeDown if tree.is_some() => self.tree_move(1),
            Action::TreeUp if tree.is_some() => self.tree_move(-1),
            Action::TreeCollapse if tree.is_some() => self.tree_left(),
            Action::TreeExpand | Action::Activate
                if let Some(frame) = pane.filter(|frame| frame.mode == Mode::Tree)
                    && let Some(node) = frame.node.as_ref() =>
            {
                self.tree_open(node, action == Action::Activate && frame.tree_folder_open);
            }
            Action::Activate if let Some(frame) = pane.filter(|frame| frame.mode == Mode::Diff) => {
                self.diff_activate(frame);
            }
            Action::FocusDiff | Action::SwitchPane
                if let Some(node) = capture
                    .filter(|frame| frame.mode == Mode::Tree)
                    .and_then(|frame| frame.node.as_ref()) =>
            {
                self.open_diff_at(node);
            }
            Action::SwitchPane | Action::FocusTree if let Some(frame) = frame => {
                if frame.mode == Mode::Diff && frame.scroll_mode && diff.is_some() {
                    self.leave_scroll_mode(frame.scroll_origin.as_ref());
                } else {
                    self.focus_tree();
                }
            }
            Action::CloseAllFolds => self.tree_fold_all(true),
            Action::OpenAllFolds => self.tree_fold_all(false),
            Action::ToggleNeedsReview => self.toggle_needs_review(),
            Action::LineDown if diff_projection.is_some() => self.scroll_diff_lines(1.0),
            Action::LineUp if diff_projection.is_some() => self.scroll_diff_lines(-1.0),
            Action::CenterHunk if let Some(frame) = diff => self.center_presented_hunk(frame),
            Action::NextHunk | Action::PreviousHunk
                if let Some(frame) = capture.filter(|frame| frame.mode == Mode::Diff) =>
            {
                let forward = action == Action::NextHunk;
                if frame.scroll_mode {
                    if diff_projection.is_some() {
                        self.scroll_diff_lines(if forward { 1.0 } else { -1.0 });
                    }
                } else if frame.data_entry.is_some() {
                    if diff.is_some() && self.shows_data() {
                        self.step_entry(forward);
                    }
                } else if self.mode == Mode::Diff && !self.shows_data() {
                    self.step_hunk(forward);
                }
            }
            Action::NextOpenHunk | Action::PreviousOpenHunk if let Some(frame) = diff => {
                if frame.data_entry.is_some() && self.data_replaces_text() {
                    self.set_status("The data view has no hunks to step through: Space approves what it shows whole, and Enter shows an entry's hunk in the text.");
                } else if frame.data_entry.is_some() == self.shows_data() {
                    self.step_open_hunk(action == Action::NextOpenHunk);
                }
            }
            Action::FirstHunk | Action::LastHunk if let Some(frame) = diff => {
                let index = if action == Action::FirstHunk {
                    0
                } else {
                    usize::MAX
                };
                // Entries that preface the text come first, and its hunks last.
                let entry = action == Action::FirstHunk || self.data_replaces_text();
                if frame.data_entry.is_some() == self.shows_data() {
                    if self.rows.data.is_some() && entry {
                        self.select_entry(index);
                    } else {
                        self.select_hunk(index);
                    }
                }
            }
            Action::HalfPageDown | Action::HalfPageUp if let Some(frame) = capture => {
                let forward = action == Action::HalfPageDown;
                if frame.pages {
                    if self.viewing_pages() && diff.is_some() {
                        self.scroll_viewer_half(forward);
                    }
                } else if frame.mode == Mode::Buffer {
                    if buffer.is_some() {
                        self.half_page_buffer(forward);
                    }
                } else if diff_projection.is_some() {
                    self.half_page(forward);
                }
            }
            Action::PanRight | Action::PanLeft
                if let Some(frame) = buffer
                    .or_else(|| diff_projection.filter(|frame| frame.mode != Mode::Buffer)) =>
            {
                self.pan(frame.mode, action == Action::PanRight);
            }
            Action::ToggleFold if let Some(frame) = capture => {
                if let Some(hunk) = frame.hunk() {
                    self.toggle_fold(hunk);
                } else if diff.is_some() {
                    self.say_no_hunk();
                }
            }
            Action::NextFile | Action::PreviousFile if let Some(frame) = capture => {
                let forward = action == Action::NextFile;
                if frame.mode == Mode::Diff && frame.diff_search {
                    self.step_presented_find(frame, forward);
                } else if frame.mode == self.mode {
                    self.step_file(forward);
                }
            }
            Action::ToggleBuffer => self.toggle_buffer(),
            Action::ToggleApprove => self.review(MarkVerdict::Accepted),
            Action::ToggleFlag => self.review(MarkVerdict::Flagged),
            Action::ResetReview => self.review(MarkVerdict::Unseen),
            Action::ApproveCommitted => self.approve_committed(),
            Action::Refresh if let Some(frame) = frame => self.refresh(frame),
            Action::ToggleTrust if capture.is_some() => self.toggle_trust(),
            Action::TrustCheckout
                if capture.is_some_and(|frame| frame.focus.overlay == Some(Overlay::Trust)) =>
            {
                self.grant_trust();
            }
            Action::YankUnitId if let Some(frame) = frame => self.yank_unit_id(frame.unit),
            Action::CursorDown if buffer.is_some() => self.move_buffer_cursor_by(1),
            Action::CursorUp if buffer.is_some() => self.move_buffer_cursor_by(-1),
            Action::NextWord if buffer.is_some() => self.move_word(true),
            Action::PreviousWord if buffer.is_some() => self.move_word(false),
            Action::BufferTop if buffer.is_some() => self.set_buffer_cursor(0, 0),
            Action::BufferBottom if buffer.is_some() => self.set_buffer_cursor(usize::MAX, 0),
            Action::OpenFind if let Some(frame) = capture => self.open_find(frame),
            Action::FindNext | Action::FindPrevious if let Some(frame) = capture => {
                self.step_presented_find(frame, action == Action::FindNext);
            }
            Action::GoToDefinition
                if let Some((_, cursor)) = buffer.and_then(|frame| frame.buffer) =>
            {
                self.definition_at(cursor);
            }
            Action::JumpBack if buffer.is_some() => self.jump_back(),
            Action::Dismiss
                if let Some(frame) = capture.filter(|frame| {
                    frame.accepts_buffer(self)
                        || (frame.mode == Mode::Buffer
                            && frame.buffer.is_none()
                            && self.mode == Mode::Buffer
                            && self.buffer.is_none())
                }) =>
            {
                self.dismiss_buffer_at(frame);
            }
            Action::CloseFind if let Some(frame) = frame => self.close_find(frame),
            Action::ToggleOverview => self.open_overview(),
            Action::ToggleDiffStyle => self.next_diff_style(),
            Action::ScreenNext => self.screen = Screen::Full,
            Action::ScreenPrevious => self.screen_previous(),
            Action::ToggleSidebar => self.toggle_sidebar(),
            Action::ToggleHelp => self.open_overlay(Overlay::Help),
            Action::CloseOverlay
                if frame.is_some_and(|frame| frame.focus.overlay == self.overlay) =>
            {
                self.close_overlay();
            }
            Action::SheetDown | Action::SheetUp | Action::SheetPageDown | Action::SheetPageUp
                if frame.is_some_and(|frame| {
                    frame.focus.overlay.is_some() && frame.focus.overlay == self.overlay
                }) =>
            {
                let step = match action {
                    Action::SheetDown => SheetStep::Lines(1),
                    Action::SheetUp => SheetStep::Lines(-1),
                    Action::SheetPageDown => SheetStep::HalfPages(1),
                    _ => SheetStep::HalfPages(-1),
                };
                self.effect(Effect::ScrollSheet(step));
            }
            Action::Copy => self.copy_presented(),
            Action::ClearFilter
                if let Some(frame) = frame
                    && frame.filter == self.field_id(super::Field::Filter) =>
            {
                self.clear_filter();
            }
            Action::FindFiles if capture.is_some() => self.open_picker(Kind::Files),
            Action::SearchContent if capture.is_some() => self.open_picker(Kind::Content),
            Action::PickerNext => self.picker_step(true),
            Action::PickerPrevious => self.picker_step(false),
            Action::PickerOpen => self.picker_open(),
            Action::PickerScope if picker => self.picker_scope(),
            Action::PickerBrowse if picker => self.picker_typing(false),
            Action::PickerEdit if picker => self.picker_typing(true),
            Action::PickerClose if picker => self.close_picker(),
            Action::ZoomIn => self.set_code_size(self.code_size + 1.0),
            Action::ZoomOut => self.set_code_size(self.code_size - 1.0),
            Action::ZoomReset => self.set_code_size(self.default_code_size),
            Action::ToggleFullscreen => self.effect(Effect::Fullscreen),
            Action::CloseWindow | Action::Quit => self.quit(QuitKind::Interactive),
            Action::OpenSettings => self.open_settings(),
            Action::ToggleLayout => self.toggle_layout(),
            Action::ToggleApproved => self.apply_approved(self.folds.approved.toggled()),
            Action::ToggleView => self.toggle_view(),
            Action::ToggleData if diff.is_some() => self.toggle_data(),
            Action::ToggleKeyOrder if diff.is_some() => self.toggle_key_order(),
            Action::ToggleWrap => self.apply_wrap(!self.settings.appearance.applied.wrap),
            Action::ToggleChangedPixels if diff.is_some() => self.toggle_changed_pixels(),
            Action::TogglePages | Action::NextPage | Action::PreviousPage
                if let Some(frame) = diff =>
            {
                self.page_key(action, frame.pages);
            }
            Action::ViewPages if let Some(frame) = diff => {
                if frame.pages {
                    self.close_viewer();
                } else if !self.viewing_pages() {
                    self.open_pages(frame.pdf_page);
                }
            }
            Action::ZoomPagesIn if diff.is_some_and(|frame| frame.pages) => self.step_zoom(true),
            Action::ZoomPagesOut if diff.is_some_and(|frame| frame.pages) => self.step_zoom(false),
            Action::FitPages if diff.is_some_and(|frame| frame.pages) => self.fit_pages(),
            Action::ToggleScrollMode if diff.is_some() => self.toggle_scroll_mode(),
            Action::SettingsNext if setting.is_some() => self.settings_step(true),
            Action::SettingsPrevious if setting.is_some() => self.settings_step(false),
            Action::SettingsApply if let Some((_, choice)) = setting => {
                self.apply_shown_choice(choice);
            }
            Action::SettingsSearch if setting.is_some() => self.settings_typing(true),
            Action::SettingsBrowse if setting.is_some() => self.settings_typing(false),
            Action::SettingsClose if setting.is_some() => self.close_settings(),
            _ => {}
        }
    }
}
