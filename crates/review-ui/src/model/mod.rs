//! The review window's model, in lazygit's shape: the changed files on the left, the selected
//! file's diff on the right, and the whole file as a read-only buffer on request.
//!
//! The model knows no UI toolkit.
//! A front end draws it, turns its input into [`Model::dispatch`] and typed calls through
//! [`Driver::update`], shows the opened review or the capture that waits for a frame
//! ([`Model::publish`]) in the turn that draws one, hands each frame's [`Geometry`] to the
//! layout phase ([`Model::layout`]), and runs the [`Effect`]s the model queues: background
//! jobs, timers, the clipboard, the window title.
//!
//! The model keeps three kinds of state apart:
//!
//! - the [`state::Snapshot`] on screen, one revision of one history, or before the review is
//!   verified, the pending view of its last recorded revision (see the `pending` module), and
//!   the file text and highlights it shows, cached by blob identity;
//! - the workspace: the selected file, the mode that owns the keyboard, the selected hunk, folds
//!   and scroll positions;
//! - the marks waiting for the engine, each with the exact units and the revision they were
//!   shown in.
//!
//! Everything slow (git, analysis, the event log, highlighting, language servers) runs as a
//! background [`Job`].
//! The review, the watch on the working tree and the language servers sit behind the engine
//! handle, which only such a job reaches, so nothing on the UI thread blocks on them.
//! Its [`Completion`] names what it was computed for, and [`Driver::complete`] checks that
//! against what shows before it lands, so no outcome can land on the wrong view.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use review_core::tree::{NodeKind, TreeNode};
use review_core::{History, MarkVerdict, ObjectId, Review, ReviewMeta, ReviewTarget, UnitId};

use crate::frame::{Geometry, List, ListScroll, Scale, TextPan};
use crate::front_end::FrontEnd;
use crate::keymap::Area;
use crate::rows::{self, Folds, Layout};
use crate::state::{self, Snapshot};
use crate::syntax::SideSyntax;
use crate::{find, keymap};

mod actions;
pub mod buffer;
pub mod compare;
mod cursor;
mod data;
mod diff;
mod effects;
mod engine;
mod fields;
mod folders;
mod guard;
mod highlights;
mod layout;
mod live;
pub(crate) mod loading;
mod marks;
pub mod overview;
mod pages;
mod pending;
pub mod picker;
mod pool;
pub mod present;
mod presented;
mod preview;
mod pulls;
mod quit;
mod remember;
#[cfg(test)]
mod scenarios;
mod search;
mod select;
mod selected;
pub mod settings;
pub mod sync;
#[cfg(test)]
mod tests;
mod tree;
mod trust;
pub(crate) mod viewer;

pub use actions::Action;
pub use data::{DataRead, DataState};
use effects::{Because, Highlighted, Outcome, Subject, TextsRead};
pub use effects::{Completion, Driver, Effect, Job, SheetStep, Updated};
pub use fields::{Field, FieldState};
pub use live::{Replaced, abbreviated, base_note, branch_and_base};
pub use pending::{Checking, Step};
use pool::Lane;
pub use presented::{FrameCoverage, KeyFocus, PresentedFrame};
pub use pulls::Found;
pub use quit::{QuitKind, Quitting};
pub use select::{Clickable, DrawnRow, DrawnText, Hit, Pointer, Reach, TextPress, list_of};
pub use sync::{Sync, SyncStep};
pub use trust::Trust;
pub use viewer::Viewport;

/// How many unchanged lines each expansion of a gap reveals.
const GAP_STEP: usize = 20;

/// How long go-to-definition waits for a language server that is still indexing.
const DEFINITION_DEADLINE: Duration = Duration::from_secs(120);

/// How many files' texts one read of the files other than the selected one takes at most, so
/// it holds a worker briefly.
const TEXT_BATCH: usize = 16;

/// The smallest and largest code size zoom and the configuration allow, in the front end's
/// units: logical pixels in a window.
pub const ZOOM_RANGE: Range<f32> = 9.0..40.0;

/// View settings from the configuration file, and the look as the reviewer changes it.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Where the configuration file is, for remembering choices made in the app.
    pub config_path: Option<PathBuf>,
    /// The code size the window opens with, in logical pixels, within [`ZOOM_RANGE`].
    pub code_size: f32,
    /// Unchanged lines shown around each hunk.
    pub context: usize,
    /// Whether the files pane and the file header shorten a folder chain's middle folders.
    pub shorten_chains: bool,
    /// What the mouse may do.
    pub mouse: crate::config::Mouse,
    /// Whether approved hunks fold, as the configuration sets it.
    pub approved: crate::config::Approved,
    /// Which units still need the reviewer, as the configuration sets it: whether proven
    /// formatting-only units count as approved without a mark.
    pub policy: review_core::ReviewPolicy,
    /// Whether a language server may start for go to definition, as `[lsp] enabled` sets it.
    pub language_servers: bool,
    /// Whether a review of the working tree follows it as it changes, as `[review] live` sets
    /// it.
    pub live: bool,
    /// The removed-line background, as `0xRRGGBB`, when the configuration overrides the
    /// theme's.
    pub removed: Option<u32>,
    /// The added-line background, likewise.
    pub added: Option<u32>,
    /// The look applied, and the one previewed over it while the settings list is open.
    pub appearance: crate::look::Appearance,
    /// Every theme the settings list offers.
    pub themes: Vec<crate::theme::Theme>,
    /// Every diff style, in the order `S` cycles them.
    pub styles: Vec<crate::look::DiffStyle>,
    /// The pane widths remembered from the last session.
    pub layout: PaneLayout,
    /// The keymap, after the configuration's overrides, without the actions the front end
    /// cannot honor.
    pub keymap: Vec<keymap::Binding>,
    /// The front end that draws the window, which decides what it can do and which of the
    /// configuration's settings are its own.
    pub front_end: FrontEnd,
    /// What the configuration got wrong, which the status line names once the review opens.
    pub problems: Vec<String>,
}

/// The files pane's width and whether it shows, and the comparison's height.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaneLayout {
    /// The width, the front end's own: fitted to the tree, or set in its units, logical pixels
    /// in review-gui and cells in review-tui; see [`FrontEnd::sidebar_key`].
    pub sidebar: crate::panes::SidebarWidth,
    /// The height of review-gui's image and PDF comparison in logical pixels, once its edge was
    /// dragged; review-tui keeps its fixed share. See [`crate::panes::comparison_height`].
    pub comparison: Option<f32>,
    /// Whether the files show, which every front end shares.
    pub sidebar_visible: bool,
}

/// An opened review and what the window shows first.
pub struct Loaded {
    /// The review.
    pub review: Review,
    /// What the window shows first.
    pub initial: InitialReview,
    /// How the review was found, such as following the checkout's working tree, which the
    /// status line says when the review opens.
    pub found: Option<String>,
}

/// How the opened review starts.
pub enum InitialReview {
    /// Read the checkout's history behind its last recorded revision.
    Checkout,
    /// Show the verified history.
    Verified(History),
    /// Show the saved PR history and check for updates in the background.
    SavedPullRequest(History),
}

/// Opens the review and loads its history, off the UI thread.
pub type Opener = Box<dyn FnOnce() -> Result<Loaded, String> + Send>;

/// Which part of the window owns the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The file tree; the diff previews the selected file.
    Tree,
    /// The selected file's diff, moving between hunks.
    Diff,
    /// The whole file as a read-only buffer.
    Buffer,
}

/// How the window divides its width, cycled with `+` and `_` as in lazygit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// Files and diff side by side.
    Split,
    /// The diff or buffer across the whole width.
    Full,
}

/// A layer over the window that takes the keyboard while it shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    /// The cheat sheet.
    Help,
    /// The pull request overview.
    Overview,
    /// The question whether to trust the checkout's code, before a tool runs it.
    Trust,
    /// The file finder or the content search; see [`Model::picker`].
    Picker,
    /// The settings list; see the `settings` module.
    Settings,
}

/// Whether the review is ready to show.
#[derive(Debug, Clone)]
pub enum Phase {
    /// The review is opening.
    Loading,
    /// The review is open.
    Ready,
    /// The review could not be opened.
    Failed(String),
}

/// Where the reviewer was in a file, kept while other files show: the cursor, and the unified
/// row at the top, which survives any change of layout, density or font.
#[derive(Debug, Clone)]
struct Place {
    on: Left,
    top: present::Anchor,
    /// What the top row showed, to find it again in rows laid out in another view or layout.
    key: Option<present::RowKey>,
    /// The view the rows were laid out in when the place was taken.
    view: crate::config::DiffView,
    /// The layout the rows were laid out in when the place was taken: unified and side by side
    /// build different rows.
    layout: crate::config::DiffLayout,
}

/// Where a file's cursor was left.
#[derive(Debug, Clone)]
enum Left {
    /// In `hunk`, a hunk that needed the reviewer, at `line` in it when the cursor was on a line
    /// or a search match rather than on the hunk. A capture carries the hunk only along an
    /// unchanged link, so it is always the hunk the reviewer left, and the line only while its
    /// side of the file stays the same.
    Reviewing {
        hunk: crate::rows::Hunk,
        line: Option<cursor::LineAt>,
    },
    /// Anywhere else.
    Elsewhere(cursor::On),
}

/// A `/` search in the diff or the buffer.
#[derive(Debug, Clone)]
pub struct Find {
    /// The mode it searches, [`Mode::Diff`] or [`Mode::Buffer`]; leaving that mode ends it.
    pub target: Mode,
    /// The search field's identity; see [`FieldState::id`].
    id: u64,
    /// What the field holds.
    pub query: String,
    /// Shared with each frame's rows rather than copied.
    pub matches: Arc<Vec<find::Match>>,
    /// The match the search is on, by index into [`Self::matches`].
    pub current: Option<usize>,
    /// Where the search started, so the matches of a query being typed are found from there,
    /// as vim's incremental search does.
    origin: find::Spot,
    /// The diff projection or buffer identity that gives the origin its coordinates.
    origin_projection: u64,
    /// Whether the bar takes typing; after Enter, the matches stay for `n` and `N`.
    pub editing: bool,
}

/// The `/` filter of the file tree, which narrows the tree to the files whose path contains its
/// query and stays until cleared.
#[derive(Debug, Clone)]
pub struct Filter {
    /// The filter field's identity; see [`FieldState::id`].
    id: u64,
    /// What the field holds.
    pub query: String,
    /// Whether the bar takes typing; after Enter, the filter stays and the tree takes the keys.
    pub editing: bool,
}

/// The selected file's text, read ahead of every other file's, as a preview is: one read is
/// outstanding at a time, and it reads the blob the selected file wants as it starts, so a
/// reviewer who moves on while it waits for a worker retargets it rather than queuing another;
/// it looks the blob's size up first, so an oversized one holds it only for that lookup.
#[derive(Default)]
struct UrgentText {
    /// The blob the selected file wants read, which the outstanding read takes as it starts.
    target: Arc<parking_lot::Mutex<Option<ObjectId>>>,
    /// Whether a read is outstanding.
    reading: bool,
}

impl UrgentText {
    /// Whether the selected file wants `oid`'s text read.
    fn wants(&self, oid: &ObjectId) -> bool {
        self.target.lock().as_ref() == Some(oid)
    }
}

/// File text and highlights by blob, filled in the background; content never changes under an
/// object ID, so these never go stale.
#[derive(Default)]
pub(crate) struct Blobs {
    texts: HashMap<ObjectId, Arc<rows::FullText>>,
    /// The blobs read that hold no text, such as a binary or oversized file's, or whose read
    /// failed, so none is read again while it shows.
    textless: HashSet<ObjectId>,
    /// The syntax each file version resolved to, from its path and text.
    resolved: HashMap<state::SideKey, crate::syntax::Resolved>,
    /// Highlights by blob, then by syntax, as the same blob may be highlighted as two syntaxes.
    syntax: HashMap<ObjectId, HashMap<crate::syntax::Resolved, Arc<SideSyntax>>>,
}

impl Blobs {
    /// Whether `oid` was read: its text is in memory, or it has none.
    fn holds(&self, oid: &ObjectId) -> bool {
        self.texts.contains_key(oid) || self.textless.contains(oid)
    }

    /// Keeps only the blobs `view` shows, so a long review's earlier revisions do not stay in
    /// memory for the session.
    fn retain_for(&mut self, view: &rows::Source<'_>) {
        let sides: HashSet<state::SideKey> = shown_sides(view).collect();
        let shown: HashSet<&ObjectId> = sides.iter().map(|side| &side.oid).collect();
        self.texts.retain(|oid, _| shown.contains(oid));
        self.textless.retain(|oid| shown.contains(oid));
        self.syntax.retain(|oid, _| shown.contains(oid));
        self.resolved.retain(|side, _| sides.contains(side));
    }

    /// The highlights of `file`'s versions, its [`LayoutSides`], that are made by now.
    fn file_syntax(
        &self,
        view: &rows::Source<'_>,
        file: &review_core::analysis::FileChange,
    ) -> crate::syntax::FileSyntax {
        let LayoutSides {
            base,
            head,
            reviewed,
            sources,
        } = LayoutSides::of(view, file);
        let made = |sides: Vec<state::SideKey>| {
            sides
                .into_iter()
                .filter_map(|side| Some((side.clone(), self.syntax_of(&side)?)))
                .collect()
        };
        crate::syntax::FileSyntax {
            head: head.and_then(|head| self.syntax_of(&head)),
            base: base.and_then(|base| self.syntax_of(&base)),
            reviewed: made(reviewed),
            sources: made(sources),
        }
    }

    /// The highlights of the file version `side`, once its syntax is resolved and highlighted.
    fn side_syntax(&self, side: &review_core::analysis::EntrySide) -> Option<Arc<SideSyntax>> {
        self.syntax_of(&state::SideKey {
            oid: side.oid.clone(),
            path: side.path.clone(),
        })
    }

    /// [`Self::side_syntax`] by the version's key.
    fn syntax_of(&self, side: &state::SideKey) -> Option<Arc<SideSyntax>> {
        let resolved = self.resolved.get(side)?;
        self.syntax.get(&side.oid)?.get(resolved).cloned()
    }

    /// The highlights already made for the blobs of `sides`, which a version that resolves to
    /// the same syntax reuses.
    fn known(&self, sides: &[state::SideKey]) -> HashSet<state::SyntaxKey> {
        sides
            .iter()
            .filter_map(|side| Some((&side.oid, self.syntax.get(&side.oid)?)))
            .flat_map(|(oid, made)| {
                made.keys().map(|resolved| state::SyntaxKey {
                    oid: oid.clone(),
                    resolved: resolved.clone(),
                })
            })
            .collect()
    }

    /// Whether the file version `side` still needs highlighting: its syntax is not resolved
    /// yet, or resolved to highlights not made yet.
    fn needs_highlighting(&self, side: &state::SideKey) -> bool {
        match self.resolved.get(side) {
            None => true,
            Some(resolved) if resolved.syntax == crate::syntax::Syntax::Plain => false,
            Some(resolved) => !self
                .syntax
                .get(&side.oid)
                .is_some_and(|made| made.contains_key(resolved)),
        }
    }
}

/// Every file version `view` shows, by blob and path, reviewed heads included.
fn shown_sides<'a>(view: &'a rows::Source<'_>) -> impl Iterator<Item = state::SideKey> + 'a {
    view.diff().files.iter().flat_map(|file| {
        [file.old.as_ref(), file.new.as_ref()]
            .into_iter()
            .flatten()
            .map(side_key)
            .chain(reviewed_heads(view, file))
    })
}

/// The file versions whose highlights one file's rows show, so its layout is built again
/// whenever one of them is highlighted.
struct LayoutSides {
    /// The base version, under its own path.
    base: Option<state::SideKey>,
    /// The head version.
    head: Option<state::SideKey>,
    /// The heads its chunks that changed since they were reviewed show their reviewed lines
    /// from.
    reviewed: Vec<state::SideKey>,
    /// The base versions the moves with edits into it leave.
    sources: Vec<state::SideKey>,
}

impl LayoutSides {
    fn of(view: &rows::Source<'_>, file: &review_core::analysis::FileChange) -> Self {
        Self {
            base: file.old.as_ref().map(side_key),
            head: file.new.as_ref().map(side_key),
            reviewed: reviewed_heads(view, file),
            sources: move_sources(view, file),
        }
    }

    fn all(self) -> impl Iterator<Item = state::SideKey> {
        self.base
            .into_iter()
            .chain(self.head)
            .chain(self.reviewed)
            .chain(self.sources)
    }
}

fn side_key(side: &review_core::analysis::EntrySide) -> state::SideKey {
    state::SideKey {
        oid: side.oid.clone(),
        path: side.path.clone(),
    }
}

/// The base versions the moves with edits into `file` leave, whose lines the moves' edits
/// show: every file's base version is highlighted, so these are too.
/// A plain move shows no edits, so it needs no colors of its source.
fn move_sources(
    view: &rows::Source<'_>,
    file: &review_core::analysis::FileChange,
) -> Vec<state::SideKey> {
    let analysis = view.diff();
    let mut sources: Vec<state::SideKey> = Vec::new();
    for found in analysis.moves {
        if found.kind != review_core::analysis::MoveKind::MovedWithEdits
            || !file.units.contains(&found.target.unit)
        {
            continue;
        }
        let source = analysis
            .unit(found.source.unit)
            .and_then(|unit| analysis.file_of(unit))
            .and_then(|source| source.old.as_ref())
            .map(side_key);
        if let Some(source) = source
            && !sources.contains(&source)
        {
            sources.push(source);
        }
    }
    sources
}

/// The heads that `file`'s chunks that changed since they were reviewed show their reviewed
/// lines from; none before the review is verified.
fn reviewed_heads(
    view: &rows::Source<'_>,
    file: &review_core::analysis::FileChange,
) -> Vec<state::SideKey> {
    let mut heads: Vec<state::SideKey> = Vec::new();
    let Some(view) = view.review() else {
        return heads;
    };
    for &index in &file.units {
        if let Ok(Some(review_core::SinceReviewed::Delta(delta))) =
            view.since_reviewed(view.id(index))
            && let review_core::ReviewedBaseline::Head(reviewed) = delta.baseline
        {
            let head = side_key(reviewed.entry);
            if !heads.contains(&head) {
                heads.push(head);
            }
        }
    }
    heads
}

/// The review window's state and behavior; see the module documentation.
pub struct Model {
    /// Whether the review is open.
    pub phase: Phase,
    /// The open review, which only background work reaches; see the `engine` module.
    engine: Option<engine::Engine>,
    /// The opened review, or why it could not be opened, which shows with the next frame, as a
    /// capture does; see [`Self::publish`].
    opened: Option<Result<Box<Opened>, String>>,
    /// What the open review is of: its key, repository and target.
    pub meta: Option<ReviewMeta>,
    /// The revision on screen, once the review is verified.
    pub snapshot: Option<Snapshot>,
    /// What shows of the checkout's review while its review state is checked, in place of a
    /// snapshot; see the `pending` module.
    checking: Option<pending::Pending>,
    blobs: Blobs,
    /// Blobs a read of other files' texts is reading, so no two such reads take one; an entry
    /// goes when its read completes, so a blob shown again after pruning is read again.
    requested: state::Outstanding,
    /// What the review is about.
    pub info: Option<review_core::ReviewInfo>,
    /// Every revision, for the overview.
    pub revisions: Vec<overview::RevisionSummary>,
    /// The file tree with pending marks applied.
    pub tree: Vec<TreeNode>,
    /// The cells the tree's widest row takes, from [`crate::paint::files::tree_cells`].
    tree_cells: usize,
    /// The folded folders, saved with the review by the folders' saver.
    pub tree_collapsed: HashSet<String>,
    folders: folders::Saver,
    /// The visible tree nodes, from [`Self::reproject`].
    tree_visible: Arc<Vec<usize>>,
    /// Whether the tree shows only the files that still need review, a toggle of this window
    /// alone, off whenever a window opens as the `/` filter is.
    needs_review: bool,
    /// The files the `/` filter keeps that [`Self::needs_review`] hides, counted with the
    /// visible tree nodes.
    tree_hidden: usize,
    /// The tree cursor, by position among the visible nodes.
    pub tree_cursor: usize,
    /// Where the tree is scrolled.
    pub(crate) tree_scroll: ListScroll,
    /// The file whose diff shows, by display path, or, while a folder previews, the file
    /// whose diff showed last, which the diff opens again when the preview ends.
    pub selected: Option<String>,
    /// The folder whose diff shows in place of the selected file's while the tree cursor is
    /// on it; only while the files have the keys.
    folder: Option<preview::FolderPreview>,
    /// A file opened from a folder's diff that waits for its rows to land at its hunk.
    /// The mode that owns the keyboard when no overlay does.
    pub mode: Mode,
    /// How the window divides its width.
    pub screen: Screen,
    /// The layer over the window, when one shows.
    pub overlay: Option<Overlay>,
    /// The selected file's diff.
    pub rows: Arc<Layout>,
    /// The presentation [`Self::build_selected`] projects the rows for; only
    /// [`Self::transition`] changes it.
    presented: rows::Presentation,
    /// The code size in the front end's units, which every size in the window follows; only
    /// `Self::transition` changes it, so the lists keep their place.
    pub code_size: f32,
    /// The code size zoom resets to.
    default_code_size: f32,
    /// The side-by-side diff's code offset; see [`Self::diff_text`].
    pub text: TextPan,
    /// The unified diff's code offset, apart from the side-by-side one, since the two
    /// layouts' lines run to other widths.
    pub unified_text: TextPan,
    /// The buffer's code offset, which follows its cursor.
    pub buffer_text: TextPan,
    /// Whether the buffer's cursor waits to be revealed sideways until the buffer list has a
    /// width; see [`Self::reveal_buffer_column`].
    buffer_column_waits: bool,
    /// The settings list, while it is open.
    pub settings_panel: Option<settings::Panel>,
    /// The screen rows of each display hunk of [`Self::rows`].
    pub hunk_rows: Vec<Range<usize>>,
    /// Tracks the installed view and offloaded selected-diff layouts for large files and folders.
    selected_layout: selected::SelectedLayout,
    /// Model-owned navigation intent applied once the next requested layout installs.
    pending_nav: selected::PendingNav,
    cursor: cursor::DiffCursor,
    presented_frame: Option<Arc<PresentedFrame>>,
    layout_generation: u64,
    /// The hunk Enter last followed a move from, by its first unit, and which of its moves, so
    /// Enter there again follows the next.
    followed: Option<(review_core::UnitId, usize)>,
    /// What folds, and the text and highlights the rows are laid out from.
    pub folds: Folds,
    places: HashMap<String, Place>,
    /// Where the diff is scrolled.
    pub diff_scroll: ListScroll,
    /// The momentum the mouse wheel has built.
    wheel_momentum: crate::scroll::WheelMomentum,
    /// The file shown in full, in the buffer mode.
    pub buffer: Option<buffer::Buffer>,
    /// The last buffer identity handed out.
    buffer_ids: u64,
    /// Where the buffer is scrolled.
    pub(crate) buffer_scroll: ListScroll,
    /// The `/` search of the diff or the buffer.
    pub find: Option<Find>,
    /// The tree's `/` filter.
    pub filter: Option<Filter>,
    /// The open picker.
    pub picker: Option<picker::Picker>,
    /// Pickers opened and searches run, one count for both, so every answer names its search.
    picker_runs: u64,
    /// The last text field identity handed out.
    field_ids: u64,
    /// The generation of the snapshot on screen, which changes whenever what it shows does, so
    /// work done for one snapshot never lands on another, even under the same revision number,
    /// as successive live captures of the working tree have.
    shown: u64,
    /// The version of the newest history installed; an older one knows less, such as a mark
    /// saved since, and is never installed over it.
    version: u64,
    /// Following the working tree, for a live review of it.
    live: Option<live::Live>,
    moves: live::Moves,
    /// The lookups of the checked-out branch's pull request, which start as the checkout's
    /// review opens.
    pulls: pulls::Pulls,
    /// What took the place of what the review was read from, which ends the review here.
    replaced: Option<Replaced>,
    /// Marks and decisions on trust waiting for the engine, saved one at a time in order.
    saves: VecDeque<marks::Save>,
    /// Whether a mark or a decision on trust is being saved.
    saving: bool,
    /// Whether a revocation takes effect in the engine's language servers' owner, whose record
    /// joins the saves after; quitting waits for it as for a save.
    revoking: bool,
    /// Edits of the configuration file waiting to be saved, one at a time in order.
    config_edits: VecDeque<remember::ConfigEdit>,
    /// Whether an edit of the configuration file is being saved.
    config_saving: bool,
    /// The approval saving now: a change being approved shows approved until saved, with those
    /// queued, and a press on it waits for it rather than asking for it again, which the
    /// engine would refuse.
    marking: Option<marks::Marking>,
    /// The key in hand.
    input: Option<guard::KeyInput>,
    /// The review key pressed last, while it may still repeat.
    press: Option<guard::Press>,
    /// Verdicts asked for but not yet recorded, shown at once.
    pub pending: HashMap<UnitId, MarkVerdict>,
    /// When the review last synced, and what a running fetch is doing.
    pub sync: Sync,
    /// Whether the app was asked to quit, and whether it may.
    pub quitting: Quitting,
    /// What the status line last said about quitting, so a note about a refused mark stays
    /// until what quitting waits for changes.
    quit_said: String,
    /// The pane widths and whether the files show.
    pub layout: PaneLayout,
    /// The status line.
    pub status: String,
    /// The displays' loading states, which show only once their work lasts.
    pub(crate) loading: loading::Loadings,
    /// Whether the status line says how the snapshot on screen stands, such as that a file is
    /// done, which no longer holds once another capture shows; an action's outcome stays.
    about_view: bool,
    /// Whether the diff is in scroll mode, where the hunk keys scroll a line.
    pub scroll_mode: bool,
    /// The place scroll mode began at, which Esc goes back to.
    scrolled_from: Option<cursor::On>,
    /// When the status line last reported a failure, for tinting it.
    pub failed_at: Option<Instant>,
    /// What the definition lookup that runs does.
    pub(crate) looking_up: Option<buffer::Looking>,
    /// Background reads of file text still running.
    pub(crate) highlighting: usize,
    /// The file the review did not change that the picker opens, while it is read.
    opening_unchanged: Option<picker::OpeningUnchanged>,
    /// Whether a read of other files' texts runs; one runs at a time.
    reading_texts: bool,
    /// The read of the selected file's text, ahead of the rest.
    urgent_text: UrgentText,
    /// The shown revision's highlighting in the background.
    highlights: highlights::Highlights,
    /// The selected file's comparison, when its versions are images.
    images: compare::Images,
    /// The selected file's pages, when it is a PDF.
    pdfs: pages::Pdfs,
    /// The selected file's data view, when the reviewer turned it on.
    data: data::Data,
    /// Whether language servers may run in the checkout; see the `trust` module.
    pub trust: Trust,
    /// Whether trust is being read again, `trust` being the last reading meanwhile.
    trust_rereading: bool,
    /// Whether the selected file's rows, blank while its text was read, lay out with the next
    /// frame, as anything that becomes markable does.
    text_waits: bool,
    /// The trust generation, which the engine's language servers' owner shares; see the
    /// `trust` module.
    trust_epoch: Arc<AtomicU64>,
    /// The definition lookup that waits for the trust it asked for, from its `g d` on: the
    /// question opens once the disk is found to hold what shows, and the lookup goes on once
    /// trust is granted, while its buffer and snapshot still show and no other key came.
    trust_resumes: Option<buffer::Lookup>,
    /// The text selection, what each pane showed, the click being counted and what a copy
    /// copied; see [`Self::selection`].
    selecting: select::Selecting,
    /// The configuration and the look.
    pub settings: Settings,
    /// How the front end's sizes follow the code size.
    scale: Scale,
    /// The frame the front end measured last.
    geometry: Geometry,
    /// Effects queued since the last update; see [`Driver::update`].
    effects: Vec<Effect>,
}

impl Model {
    /// A window for `settings` before its review opens, drawn in the sizes `scale` gives and
    /// opening in `geometry`; see [`Self::open`].
    #[must_use]
    pub fn new(settings: Settings, scale: Scale, geometry: Geometry) -> Self {
        let presented = present::opening(&settings, &scale, &geometry);
        Self {
            phase: Phase::Loading,
            engine: None,
            opened: None,
            meta: None,
            snapshot: None,
            checking: None,
            blobs: Blobs::default(),
            requested: state::Outstanding::default(),
            info: None,
            revisions: Vec::new(),
            tree: Vec::new(),
            tree_cells: 0,
            tree_collapsed: HashSet::new(),
            folders: folders::Saver::default(),
            tree_visible: Arc::new(Vec::new()),
            needs_review: false,
            tree_hidden: 0,
            tree_cursor: 0,
            tree_scroll: ListScroll::default(),
            selected: None,
            folder: None,
            mode: Mode::Tree,
            screen: Screen::Split,
            overlay: None,
            rows: Arc::new(Layout::default()),
            presented,
            code_size: settings.code_size,
            default_code_size: settings.code_size,
            text: TextPan::default(),
            unified_text: TextPan::default(),
            buffer_text: TextPan::default(),
            buffer_column_waits: false,
            settings_panel: None,
            hunk_rows: Vec::new(),
            selected_layout: selected::SelectedLayout::default(),
            pending_nav: selected::PendingNav::default(),
            cursor: cursor::DiffCursor::default(),
            presented_frame: None,
            layout_generation: 0,
            followed: None,
            folds: initial_folds(&settings),
            places: HashMap::new(),
            diff_scroll: ListScroll::default(),
            wheel_momentum: crate::scroll::WheelMomentum::default(),
            buffer: None,
            buffer_ids: 0,
            buffer_scroll: ListScroll::default(),
            find: None,
            filter: None,
            picker: None,
            picker_runs: 0,
            field_ids: 0,
            shown: 0,
            version: 0,
            live: None,
            moves: live::Moves::default(),
            pulls: pulls::Pulls::default(),
            replaced: None,
            saves: VecDeque::new(),
            saving: false,
            revoking: false,
            config_edits: VecDeque::new(),
            config_saving: false,
            marking: None,
            input: None,
            press: None,
            pending: HashMap::new(),
            sync: Sync::default(),
            quitting: Quitting::No,
            quit_said: String::new(),
            layout: settings.layout,
            status: String::new(),
            loading: loading::Loadings::default(),
            scroll_mode: false,
            scrolled_from: None,
            failed_at: None,
            about_view: false,
            looking_up: None,
            highlighting: 0,
            opening_unchanged: None,
            reading_texts: false,
            urgent_text: UrgentText::default(),
            highlights: highlights::Highlights::new(highlights::Highlights::machine_workers()),
            // A window shows images; a terminal says when it does.
            images: compare::Images::new(settings.front_end == FrontEnd::Window),
            pdfs: pages::Pdfs::default(),
            data: data::Data::default(),
            trust: Trust::Denied,
            trust_epoch: Arc::default(),
            trust_rereading: false,
            text_waits: false,
            trust_resumes: None,
            selecting: select::Selecting::default(),
            settings,
            scale,
            geometry,
            effects: Vec::new(),
        }
    }

    /// Opens the review with `opener` in the background and shows it with the first frame after
    /// it is ready.
    pub fn open(&mut self, opener: Opener) {
        let live = self.settings.live;
        let generation = Arc::clone(&self.trust_epoch);
        self.spawn(
            Lane::Selected,
            Subject::Always(Because::Opening),
            move || Outcome::Opened(open(opener, live, generation).map(Box::new)),
        );
    }

    /// Keeps the opened review, or why it could not be opened, to show with the next frame, so
    /// no key acts on rows before a frame showed them.
    ///
    /// Once the app closes, it is dropped instead, and the engine it brings stops on a thread of
    /// its own as it goes.
    fn offer_opened(&mut self, opened: Result<Box<Opened>, String>) {
        if !self.quitting.over() {
            self.opened = Some(opened);
        }
    }

    /// Shows the opened review, or why it could not be opened: the review verified, or the
    /// checkout's last recorded revision while its review state is checked behind it.
    #[tracing::instrument(skip_all)]
    fn show_opened(&mut self, opened: Result<Box<Opened>, String>) {
        let opened = match opened {
            Ok(opened) => *opened,
            Err(err) => {
                self.effect(Effect::Log(err.clone()));
                self.set_status("The review could not be opened.");
                self.phase = Phase::Failed(err);
                return;
            }
        };
        let Opened {
            engine,
            meta,
            view_state,
            ignored,
            found,
            trust,
            info,
            synced,
            shows,
            association,
        } = opened;
        if let Some(ignored) = ignored {
            self.effect(Effect::Log(ignored));
        }
        self.info = info;
        self.sync.synced = synced;
        self.trust = trust;
        self.meta = Some(meta);
        self.moves.opened();
        self.engine = Some(engine);
        if self.has_checkout() {
            self.watch_grant();
        }
        self.effect(Effect::Title(self.title()));
        self.phase = Phase::Ready;
        self.start_clock();
        self.associate(association);
        match shows {
            pending::Shows::Verified(verified) => {
                self.show_verified(*verified, Some(view_state), found);
            }
            pending::Shows::SavedPullRequest(verified) => {
                self.show_verified(*verified, Some(view_state), found);
                self.fetch_review();
            }
            pending::Shows::Pending(first) => {
                self.show_pending(*first, view_state, found.as_deref());
            }
        }
    }

    /// Says on the status line how the review opened: a configuration problem first, as a
    /// failure, then how it was `found`, then `summary` unless it is empty.
    fn say_opened(&mut self, found: Option<&str>, summary: &str) {
        let (status, failed) = opening_status(summary, found, &self.settings.problems);
        if failed {
            self.fail(status);
        } else {
            self.set_status(status);
        }
    }

    /// The step every update ends with, at `now`: follows the loading states, saves the folded
    /// folders when they changed, quits once nothing is left to save after the reviewer asked
    /// to, and hands over the effects queued since the last update.
    fn after_update(&mut self, now: Instant) -> Vec<Effect> {
        // First, as a search's result it commits moves the selection the rest saves.
        self.request_moves();
        self.follow_loading(now);
        self.sync_folder_preview();
        self.save_view_state();
        self.finish_quitting();
        std::mem::take(&mut self.effects)
    }

    /// Whether background work the model started, an eased scroll or a copy's flash is still
    /// running, or the opened review or a capture waits to show with the next frame.
    #[must_use]
    pub fn busy(&self) -> bool {
        self.publishes()
            || self.selected_layout.busy()
            || self.saving
            || !self.saves.is_empty()
            || self.trust.deciding()
            || self.quitting == Quitting::Closing
            || self.saving_config()
            || self.looking_up.is_some()
            || self.highlighting > 0
            || self.highlights.running()
            || self.images.busy()
            || self.pdfs.busy()
            || self.data.busy()
            || self.picker.as_ref().is_some_and(picker::Picker::busy)
            || self.sync.step().is_some()
            || self.live.as_ref().is_some_and(live::Live::capturing)
            || self.moves.running
            || self.folders.busy()
            || self.selecting.copied.is_some()
            || List::ALL
                .into_iter()
                .any(|list| self.list_scroll(list).is_some_and(ListScroll::animating))
            || self.pages_glide()
            || matches!(self.phase, Phase::Loading)
            || self
                .checking
                .as_ref()
                .is_some_and(pending::Pending::verifying)
    }

    /// The window title: the pull request or range under review, or for the checkout, its
    /// directory with the branch and its pull request, such as `code-review · feat/x #12`.
    #[must_use]
    pub fn title(&self) -> String {
        if let Some(title) = self.checkout_title() {
            return title;
        }
        match &self.info {
            Some(review_core::ReviewInfo::PullRequest(pr)) => {
                format!("#{} {}", pr.number, pr.title)
            }
            _ => self.meta.as_ref().map_or_else(
                || "Code review".to_owned(),
                |meta| format!("Review of {}", meta.key),
            ),
        }
    }

    /// The title of a review of the checkout, from its directory and what the capture on
    /// screen was of.
    fn checkout_title(&self) -> Option<String> {
        let meta = self.meta.as_ref()?;
        if !matches!(meta.target, ReviewTarget::Checkout { .. }) {
            return None;
        }
        let directory = meta
            .repo
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        let Some(subject) = self.live.as_ref().and_then(|live| live.subject()) else {
            return Some(directory);
        };
        let head = match (&subject.branch, &subject.head) {
            (Some(branch), _) => branch.clone(),
            (None, Some(head)) => format!("detached {}", live::abbreviated(head)),
            (None, None) => "detached".to_owned(),
        };
        // The pull request the capture on screen resolved its base with.
        let number = subject
            .pull_request
            .as_ref()
            .map_or_else(String::new, |pull_request| {
                format!(" #{}", pull_request.number)
            });
        let unknown = self.live.as_ref().is_some_and(live::Live::unknown);
        Some(match live::base_note(subject, unknown) {
            Some(note) => format!("{directory} · {head}{number} · {note}"),
            None => format!("{directory} · {head}{number}"),
        })
    }

    /// Whether the review is of the checkout, whatever it holds.
    #[must_use]
    pub fn is_checkout(&self) -> bool {
        self.meta
            .as_ref()
            .is_some_and(|meta| matches!(meta.target, ReviewTarget::Checkout { .. }))
    }

    /// For a review that follows the working tree, what the capture on screen was of, whether
    /// it may miss a change, and what keeps it from updating; see [`LiveState`].
    #[must_use]
    pub fn live_state(&self) -> Option<LiveState<'_>> {
        let live = self.live.as_ref()?;
        Some(LiveState {
            subject: live.subject(),
            pull_request: self.pulls.current(),
            lookup: self.pulls.unavailable(),
            looking_up: self.pulls.running(),
            lookup_failed: self.pulls.failed(),
            unknown: live.unknown(),
            filtered: live.filtered(),
            updating: live.updating(),
            busy: live.busy(),
        })
    }

    /// What took the place of what the review was read from, which ends the review in this
    /// window, if anything did.
    #[must_use]
    pub fn replaced(&self) -> Option<Replaced> {
        self.replaced
    }

    /// One line on where the review stands, with how many of the reviewed hunks were approved
    /// automatically as proven formatting-only.
    #[must_use]
    pub(crate) fn summary(&self) -> String {
        let (reviewed, total) = self.totals();
        let revision = self.snapshot.as_ref().map_or_else(String::new, |snapshot| {
            format!("Revision {}", snapshot.revision)
        });
        let auto = match self.auto_approved() {
            0 => String::new(),
            auto => format!(" · {auto} auto-approved"),
        };
        format!(
            "{revision} · {reviewed} of {} reviewed{auto}",
            plural(total, "hunk")
        )
    }

    /// Files whose every unit is reviewed, approved automatically included, and all files,
    /// pending marks included.
    #[must_use]
    pub fn file_totals(&self) -> (usize, usize) {
        self.tree
            .iter()
            .filter(|node| node.kind == NodeKind::File)
            .fold((0, 0), |(done, total), node| {
                let counts = &node.counts;
                (done + usize::from(counts.done() >= counts.units), total + 1)
            })
    }

    /// Reviewed and total units over every file, approved automatically and pending marks
    /// included.
    #[must_use]
    pub fn totals(&self) -> (usize, usize) {
        self.top_counts().fold((0, 0), |(reviewed, total), counts| {
            (reviewed + counts.done(), total + counts.units)
        })
    }

    /// The units over every file approved automatically as proven formatting-only, pending
    /// marks included.
    #[must_use]
    pub fn auto_approved(&self) -> usize {
        self.top_counts().map(|counts| counts.auto_approved).sum()
    }

    /// The counts of the tree's top-level nodes, which together cover every file once.
    fn top_counts(&self) -> impl Iterator<Item = &review_core::Counts> {
        self.tree
            .iter()
            .filter(|node| node.depth == 0)
            .map(|node| &node.counts)
    }

    fn set_status(&mut self, status: impl Into<String>) {
        self.status = status.into();
        self.failed_at = None;
        // A failure replaced no longer keeps the work's progress from showing.
        self.loading.failed = false;
        self.about_view = false;
        self.answered();
    }

    /// Says how the snapshot on screen stands, such as which file is next to review: the status
    /// clears once another capture shows, as it may no longer hold there.
    fn set_view_status(&mut self, status: impl Into<String>) {
        self.set_status(status);
        self.about_view = true;
    }

    /// Says `status` in the status line, as the front end's own news: input it could not
    /// take, for example.
    pub fn notice(&mut self, status: impl Into<String>) {
        self.set_status(status);
    }

    fn fail(&mut self, status: impl Into<String>) {
        self.status = status.into();
        self.failed_at = Some(Instant::now());
        self.about_view = false;
        self.loading.failed = true;
        self.answered();
    }

    /// The look on screen: the preview of the settings list, or the applied look.
    #[must_use]
    pub fn look(&self) -> &crate::look::Look {
        self.settings.appearance.shown()
    }

    /// The current theme.
    #[must_use]
    pub fn theme(&self) -> &crate::theme::Theme {
        self.look().theme.as_ref()
    }

    /// Whether trust is being read again, the trust shown meanwhile being the last one read.
    #[must_use]
    pub fn trust_rereading(&self) -> bool {
        self.trust_rereading
    }

    /// The shown revision's view, once the review is verified: everything that counts, folds
    /// or approves by review state, or marks, reads it.
    #[must_use]
    pub fn view(&self) -> Option<review_core::RevisionView<'_>> {
        let snapshot = self.snapshot.as_ref()?;
        snapshot
            .history
            .view_under_with(snapshot.revision, snapshot.policy, self.shown_completion())
            .ok()
    }

    /// What the tree and the diff lay out: the snapshot on screen, or before the review is
    /// verified, the changes of its last recorded revision once they are in.
    fn laid_out(&self) -> Option<pending::Laid> {
        let completed = self.shown_completion().cloned();
        match &self.snapshot {
            Some(snapshot) => Some(pending::Laid::Verified {
                snapshot: snapshot.clone(),
                completed,
            }),
            None => self.checking.as_ref()?.laid_out(completed),
        }
    }

    /// Which units need the reviewer now: the shown revision's policy, a preview's included,
    /// or the configured one before the review opens.
    #[must_use]
    pub fn policy(&self) -> review_core::ReviewPolicy {
        self.snapshot
            .as_ref()
            .map_or(self.settings.policy, |snapshot| snapshot.policy)
    }

    /// Decides under `policy` which units need the reviewer: the tree, the totals and the
    /// overview follow at once, and the diff once its rows are laid out again.
    fn set_policy(&mut self, policy: review_core::ReviewPolicy) {
        let Some(snapshot) = &mut self.snapshot else {
            return;
        };
        if snapshot.policy == policy {
            return;
        }
        snapshot.policy = policy;
        self.revisions = overview::summarize(&snapshot.history, policy);
        self.refresh_tree();
    }

    /// The area whose keys apply now, and which the front end gives the keyboard.
    #[must_use]
    pub fn area(&self) -> Area {
        let editing = self.typing();
        match (self.overlay, editing, self.mode) {
            (Some(Overlay::Picker), ..) => {
                if self.picker.as_ref().is_some_and(|picker| picker.editing) {
                    Area::Picker
                } else {
                    Area::PickerList
                }
            }
            (Some(Overlay::Settings), ..) => self.settings_area(),
            (Some(_), ..) => Area::Overlay,
            (None, true, _) => Area::Find,
            (None, _, Mode::Diff) if self.viewing_pages() => Area::Pages,
            (None, _, Mode::Tree) => Area::Tree,
            (None, _, Mode::Diff) => Area::Diff,
            (None, _, Mode::Buffer) => Area::Buffer,
        }
    }

    /// Whether the current mode's `/` bar takes typing.
    #[must_use]
    pub fn typing(&self) -> bool {
        match self.mode {
            Mode::Tree => self.filter.as_ref().is_some_and(|filter| filter.editing),
            mode => self
                .find
                .as_ref()
                .is_some_and(|find| find.editing && find.target == mode),
        }
    }

    /// Switches to `mode`, which then owns the keyboard.
    fn enter_mode(&mut self, mode: Mode) {
        // A search belongs to the mode it searches.
        if self.find.as_ref().is_some_and(|find| find.target != mode) {
            self.find = None;
        }
        // The page viewer belongs to the diff, so the files or the buffer close it.
        if mode != Mode::Diff {
            self.close_viewer();
            self.pending_nav.leave_diff();
        }
        if mode != Mode::Buffer {
            self.pending_nav.cancel_buffer_restore();
        }
        self.mode = mode;
        self.drop_list_selection();
    }

    /// Recomputes the file tree from the shown revision and the pending marks, or before the
    /// review is verified, from the files of its last recorded revision, which count nothing,
    /// and projects it again with the cursor on its node; see [`Self::reproject`].
    #[tracing::instrument(skip_all)]
    fn refresh_tree(&mut self) {
        let files = match (self.view(), &self.checking) {
            (Some(view), _) => state::statuses(&view, &self.pending),
            (None, Some(checking)) => checking.files(self.shown_completion()),
            (None, None) => return,
        };
        self.reproject(|model| {
            model.tree = review_core::tree::file_tree(&files);
            model.tree_cells =
                crate::paint::files::tree_cells(&model.tree, model.settings.shorten_chains);
        });
    }

    /// Lays out the selected file's diff after something it shows changed (marks, folds, text
    /// or highlights arriving, a new revision), keeping the selected hunk.
    fn rebuild(&mut self) {
        if self.folder.is_some() && self.diff_file().is_none() {
            self.rebuild_folder();
            return;
        }
        self.build_selected();
    }

    /// Lays out the selected file's diff, its text asked for first, so it never lays out
    /// without its context before its text lands.
    fn build_selected(&mut self) {
        self.request_layout();
    }

    /// The units of the selected hunk.
    #[must_use]
    pub fn hunk_units(&self) -> Vec<UnitId> {
        self.hunk()
            .and_then(|hunk| self.rows.hunks.get(hunk))
            .map(|hunk| vec![hunk.unit])
            .unwrap_or_default()
    }

    /// The row the selected hunk starts at.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn hunk_start(&self) -> Option<usize> {
        let screen = self.hunk_rows.get(self.hunk()?)?.start;
        self.rows.line_at(screen)
    }

    /// The file section of the diff cursor's place.
    #[must_use]
    pub(crate) fn hunk_section(&self) -> Option<&rows::FileSection> {
        self.rows.files.get(self.target().file?)
    }

    /// Opens the cheat sheet or the overview over the window.
    fn open_overlay(&mut self, overlay: Overlay) {
        self.set_overlay(Some(overlay));
    }

    /// `i`: opens the overview, which reads the verified review.
    fn open_overview(&mut self) {
        if self.checking.is_some() {
            self.set_status(pending::WAITS);
            return;
        }
        self.open_overlay(Overlay::Overview);
    }

    fn close_overlay(&mut self) {
        if self.overlay == Some(Overlay::Settings) {
            self.close_settings();
            return;
        }
        self.set_overlay(None);
    }

    /// `_`: back to files and diff side by side.
    fn screen_previous(&mut self) {
        self.screen = Screen::Split;
        self.layout.sidebar_visible = true;
    }

    /// `Ctrl+B`: shows or hides the files, and remembers it.
    fn toggle_sidebar(&mut self) {
        self.layout.sidebar_visible = !self.layout.sidebar_visible;
        self.screen = if self.layout.sidebar_visible {
            Screen::Split
        } else {
            Screen::Full
        };
        if !self.layout.sidebar_visible && self.mode == Mode::Tree {
            self.enter_mode(Mode::Diff);
        }
        self.remember_layout();
    }

    /// Whether the files show beside the diff, as the layout says: from the first frame on, so
    /// the panes keep their places as the review opens and fills them.
    #[must_use]
    pub fn sidebar_shown(&self) -> bool {
        self.screen == Screen::Split && self.layout.sidebar_visible
    }

    /// Sets the files pane's width, in the front end's units, as its divider is dragged; see
    /// [`Self::remember_layout`].
    pub fn set_sidebar_width(&mut self, width: f32) {
        if !self.settings.mouse.navigate {
            return;
        }
        self.layout.sidebar = crate::panes::SidebarWidth::Set(width);
    }

    /// Sets the comparison's height in logical pixels, as a drag of its edge left it, and
    /// writes it to the configuration file in the background, for the next launch.
    pub fn remember_comparison_height(&mut self, height: f32) {
        self.layout.comparison = Some(height);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "a height in logical pixels, clamped far below i64's range"
        )]
        let height = height.round() as i64;
        let values = vec![crate::config::Remembered {
            table: "layout",
            key: "comparison",
            value: height.into(),
        }];
        self.save_config(
            values,
            "Could not remember the comparison's height".to_owned(),
        );
    }

    /// The cells the tree's widest row takes from its start to the end of its name, with every
    /// folder open, which a fitted files pane follows; see [`crate::paint::files::tree_cells`].
    #[must_use]
    pub fn tree_cells(&self) -> usize {
        self.tree_cells
    }

    /// Writes the pane width to the configuration file in the background, for the next
    /// launch: the front end's own width, or `"fit"`, and whether the files show.
    pub fn remember_layout(&mut self) {
        let layout = self.layout;
        let sidebar = match layout.sidebar {
            crate::panes::SidebarWidth::Fit => "fit".into(),
            crate::panes::SidebarWidth::Set(width) => {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "a pane width in logical pixels or cells, clamped far below i64's range"
                )]
                let width = width.round() as i64;
                width.into()
            }
        };
        let values = vec![
            crate::config::Remembered {
                table: "layout",
                key: self.settings.front_end.sidebar_key(),
                value: sidebar,
            },
            crate::config::Remembered {
                table: "layout",
                key: "sidebar_visible",
                value: layout.sidebar_visible.into(),
            },
        ];
        self.save_config(values, "Could not remember the pane width".to_owned());
    }

    /// Reads, in the background, the head text of the shown revision's files that are not
    /// cached yet, and highlights the files that need it.
    fn request_syntax(&mut self) {
        self.request_texts();
        self.pump_highlights();
    }

    /// Reads the head text of the shown revision's files that are not cached or being read,
    /// for context lines and the file buffer, [`TEXT_BATCH`] at a time behind what shows, one
    /// read after another, so no read holds a worker long; the selected file's is read apart,
    /// ahead of them, by [`Self::follow_text`].
    fn request_texts(&mut self) {
        if self.engine.is_none() || self.reading_texts {
            return;
        }
        let Some(laid) = self.laid_out() else {
            return;
        };
        let Some(view) = laid.source() else {
            return;
        };
        let unread: Vec<ObjectId> = view
            .diff()
            .files
            .iter()
            .filter_map(|file| file.new.as_ref())
            .filter(|side| is_regular(side) && !self.blobs.holds(&side.oid))
            .map(|side| side.oid.clone())
            .collect();
        let batch: Vec<ObjectId> = unread
            .into_iter()
            .filter(|oid| self.requested.claim(oid))
            .take(TEXT_BATCH)
            .collect();
        if batch.is_empty() {
            return;
        }
        self.reading_texts = true;
        self.highlighting += 1;
        self.spawn_with(
            Lane::Shown,
            Subject::Always(Because::Content),
            move |parts| {
                let texts = blob_texts(&parts.review, &batch);
                Outcome::TextsRead(TextsRead {
                    asked: batch,
                    texts,
                    urgent: false,
                })
            },
        );
    }

    /// Wants the selected file's text read when it is not in memory, ahead of every other
    /// file's and whatever read of them has it, and starts the urgent read unless it is
    /// outstanding; see [`UrgentText`].
    fn follow_text(&mut self) {
        let target = self
            .selected_head()
            .filter(|oid| self.engine.is_some() && !self.blobs.holds(oid));
        let wanted = target.is_some();
        *self.urgent_text.target.lock() = target;
        if !wanted || self.urgent_text.reading {
            return;
        }
        self.urgent_text.reading = true;
        self.highlighting += 1;
        let target = Arc::clone(&self.urgent_text.target);
        self.spawn_with(
            Lane::Selected,
            Subject::Always(Because::Content),
            move |parts| {
                // The blob wanted now, which a move since the read was queued retargeted.
                let asked: Vec<ObjectId> = target.lock().clone().into_iter().collect();
                // An oversized blob, such as a large asset's, has no text to show, which its
                // size says without streaming its bytes through git.
                let fits: Vec<ObjectId> = asked
                    .iter()
                    .filter(|oid| {
                        !matches!(parts.review.snapshots().blob_size(oid),
                            Ok(size) if size > review_core::git::MAX_TEXT_BLOB_BYTES)
                    })
                    .cloned()
                    .collect();
                let texts = blob_texts(&parts.review, &fits);
                Outcome::TextsRead(TextsRead {
                    asked,
                    texts,
                    urgent: true,
                })
            },
        );
    }

    /// Starts the highlighting the shown revision needs now, the selected file first; see
    /// [`highlights`].
    fn pump_highlights(&mut self) {
        if self.engine.is_none() {
            return;
        }
        if self.highlights.indexed_for() != Some(self.shown) {
            let Some(laid) = self.laid_out() else {
                return;
            };
            let Some(view) = laid.source() else {
                return;
            };
            let files = highlight_files(&view);
            self.blobs.retain_for(&view);
            let blobs = &self.blobs;
            self.highlights
                .reindex(self.shown, files, |side| blobs.needs_highlighting(side));
        }
        let blobs = &self.blobs;
        let starts = self.highlights.pump(self.selected.as_deref(), |side| {
            blobs.needs_highlighting(side)
        });
        for start in starts {
            let known = self.blobs.known(&start.sides);
            // Only the selected file's job has a flag that cancels it.
            let lane = if start.cancel.is_some() {
                Lane::Selected
            } else {
                Lane::Shown
            };
            self.spawn_with(lane, Subject::Always(Because::Content), move |parts| {
                Outcome::Highlighted(highlight_sides(
                    &parts.review,
                    start.id,
                    start.sides,
                    &known,
                    start.cancel.as_deref(),
                ))
            });
        }
    }

    /// Takes in file texts read in the background.
    fn texts_read(&mut self, read: TextsRead) {
        // The selected file, blank while its text was read, lays out with the next frame, so
        // no key acts on rows no frame showed.
        let waited = self.rows.is_empty()
            && self
                .selected_head()
                .is_some_and(|head| !self.blobs.holds(&head) && read.asked.contains(&head));
        let textless = read
            .asked
            .iter()
            .filter(|oid| !read.texts.contains_key(*oid));
        self.blobs.textless.extend(textless.cloned());
        self.blobs.texts.extend(read.texts);
        // A late answer for a revision no longer shown is not kept.
        if let Some(view) = self.laid_out().as_ref().and_then(pending::Laid::source) {
            self.blobs.retain_for(&view);
        }
        if waited {
            self.text_waits = true;
        } else if self.selected_text_affected(&read.asked) {
            self.rebuild();
        }
        self.refresh_buffer_syntax();
        self.follow_text();
        self.request_texts();
    }

    /// Whether any blob in `asked` is the head text of a file currently shown in the diff.
    fn selected_text_affected(&self, asked: &[ObjectId]) -> bool {
        if asked.is_empty() {
            return false;
        }
        let Some(laid) = self.laid_out() else {
            return false;
        };
        let Some(view) = laid.source() else {
            return false;
        };
        let has_blob = |path: &str| {
            view.units_of_file(path)
                .first()
                .and_then(|&unit| view.file(unit).ok())
                .and_then(|file| file.new.as_ref())
                .is_some_and(|head| is_regular(head) && asked.contains(&head.oid))
        };
        match &self.folder {
            Some(folder) => folder.files.iter().any(|path| has_blob(path)),
            None => self.selected.as_deref().is_some_and(has_blob),
        }
    }

    /// The blob of the selected file's head, in what the diff lays out, when it is a regular
    /// file's.
    fn selected_head(&self) -> Option<ObjectId> {
        let path = self.diff_file()?;
        let laid = self.laid_out()?;
        let view = laid.source()?;
        let unit = *view.units_of_file(path).first()?;
        let head = view.file(unit).ok()?.new.as_ref()?;
        is_regular(head).then(|| head.oid.clone())
    }

    /// The versions whose highlights the selected file's or folder's rows show, its files'
    /// [`LayoutSides`].
    fn selected_sides(&self) -> HashSet<state::SideKey> {
        let paths: Vec<&str> = match &self.folder {
            Some(folder) => folder.files.iter().map(String::as_str).collect(),
            None => self.selected.as_deref().into_iter().collect(),
        };
        let Some(laid) = self.laid_out() else {
            return HashSet::new();
        };
        let Some(view) = laid.source() else {
            return HashSet::new();
        };
        view.diff()
            .files
            .iter()
            .filter(|file| paths.contains(&file.display_path()))
            .flat_map(|file| LayoutSides::of(&view, file).all())
            .collect()
    }

    /// Takes in what a highlight job made, keeps it for the versions the shown revision has,
    /// and starts what runs next.
    ///
    /// Every highlight job's completion lands here, so this is where each job ends; a cancelled
    /// job's highlights may be partial and are not kept, so its versions are highlighted again.
    fn highlighted(&mut self, highlighted: Highlighted) {
        let Highlighted {
            job,
            resolved,
            syntax,
            cancelled,
        } = highlighted;
        let sides = self.highlights.retire(job);
        if !cancelled {
            let resolved: HashMap<state::SideKey, crate::syntax::Resolved> = resolved
                .into_iter()
                .filter(|(side, _)| self.highlights.shows(side))
                .collect();
            let selected = self.selected_sides();
            let shown = resolved.keys().any(|side| selected.contains(side));
            let blobs: HashSet<&ObjectId> = resolved.keys().map(|side| &side.oid).collect();
            for (key, highlights) in syntax {
                if blobs.contains(&key.oid) {
                    self.blobs
                        .syntax
                        .entry(key.oid)
                        .or_default()
                        .insert(key.resolved, highlights);
                }
            }
            self.blobs.resolved.extend(resolved);
            if shown {
                self.rebuild();
            }
            self.refresh_buffer_syntax();
        }
        let blobs = &self.blobs;
        self.highlights
            .refresh(&sides, |side| blobs.needs_highlighting(side));
        self.pump_highlights();
    }
}

/// The versions of `view`'s files that can be highlighted, in review order.
fn highlight_files(view: &rows::Source<'_>) -> Vec<highlights::FileSides> {
    view.diff()
        .files
        .iter()
        .map(|file| highlights::FileSides {
            old: file
                .old
                .as_ref()
                .filter(|side| is_regular(side))
                .map(side_key),
            new: file
                .new
                .as_ref()
                .filter(|side| is_regular(side))
                .map(side_key),
            reviewed: reviewed_heads(view, file),
        })
        .collect()
}

/// Reads and highlights the file versions `sides` as job `job` of [`Model::pump_highlights`];
/// runs in the background.
///
/// A version that is binary, oversized, not UTF-8 or unreadable resolves to plain.
/// Once `cancel` is set the job stops where it is and says it was cancelled, since what it made
/// by then may be partial.
#[tracing::instrument(skip_all, fields(sides = sides.len()))]
fn highlight_sides(
    review: &Review,
    job: highlights::JobId,
    sides: Vec<state::SideKey>,
    known: &HashSet<state::SyntaxKey>,
    cancel: Option<&AtomicBool>,
) -> Highlighted {
    let cancelled = || cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed));
    let mut resolved = HashMap::new();
    let mut syntax = HashMap::new();
    let mut reader = review.snapshots().blob_reader().ok();
    for side in sides {
        if cancelled() {
            break;
        }
        let read = reader
            .as_mut()
            .and_then(|reader| reader.read(&side.oid).ok());
        let side_resolved = match &read {
            Some(review_core::git::Blob::Content(bytes)) if !bytes.contains(&0) => {
                std::str::from_utf8(bytes).ok().map(|text| {
                    let side_resolved = crate::syntax::resolve(&side.path, text);
                    let key = state::SyntaxKey {
                        oid: side.oid.clone(),
                        resolved: side_resolved.clone(),
                    };
                    let made = known.contains(&key) || syntax.contains_key(&key);
                    if side_resolved.syntax != crate::syntax::Syntax::Plain && !made {
                        let highlights = crate::syntax::highlight(&side_resolved, text, cancel);
                        syntax.insert(key, Arc::new(highlights));
                    }
                    side_resolved
                })
            }
            _ => None,
        };
        resolved.insert(
            side,
            side_resolved.unwrap_or(crate::syntax::Resolved::PLAIN),
        );
    }
    Highlighted {
        job,
        resolved,
        syntax,
        cancelled: cancelled(),
    }
}

/// What a review that follows the working tree shows besides its diff.
#[derive(Debug, Clone, Copy)]
pub struct LiveState<'a> {
    /// What the capture on screen was of: the branch, `HEAD`, the base, and the pull request
    /// it resolved the base from; `None` for a review that does not observe one.
    pub subject: Option<&'a review_core::Subject>,
    /// The branch's pull request as last looked up, if it was.
    pub pull_request: Option<&'a Found>,
    /// Why the pull request is not looked up, if it is not.
    pub lookup: Option<&'a str>,
    /// Whether a lookup of the pull request runs.
    pub looking_up: bool,
    /// Why the last lookup of the pull request failed, if it did.
    pub lookup_failed: Option<&'a str>,
    /// Whether the capture on screen was compared without the branch's pull request, which
    /// `gh` could not look up.
    pub unknown: bool,
    /// The paths the capture kept at their staged version, under a filter driver.
    pub filtered: &'a [String],
    /// Whether the view may miss a change, until it is captured again.
    pub updating: bool,
    /// What git is busy with in the checkout, which keeps the view on screen.
    pub busy: Option<review_core::Busy>,
}

/// What opening a review produced.
pub(super) struct Opened {
    engine: engine::Engine,
    meta: ReviewMeta,
    /// The folded folders and the place saved with the review.
    view_state: crate::folders::ViewState,
    /// Why the saved view state was ignored, for the developer's log.
    ignored: Option<String>,
    found: Option<String>,
    /// Whether tools may run in the checkout.
    trust: Trust,
    info: Option<review_core::ReviewInfo>,
    /// When the review last synced with its target.
    synced: Option<review_core::Synced>,
    /// What shows first.
    shows: pending::Shows,
    /// The checked-out branch and its upstream, whose pull request is looked up at once, for
    /// the checkout's review on a branch.
    association: Option<review_core::BranchIdentity>,
}

/// Opens the review with `opener` and reads what the window shows first; with `live`, as
/// `[review] live` sets it, a review of the working tree follows it; its language servers'
/// owner shares the window's trust `generation`; runs in the background.
///
/// The checkout's review shows its last recorded revision first, or empty panes without one,
/// verified behind it, and reads the branch whose pull request is looked up meanwhile.
fn open(opener: Opener, live: bool, generation: Arc<AtomicU64>) -> Result<Opened, String> {
    let Loaded {
        review,
        initial,
        found,
    } = opener()?;
    let checkout = review.checkout_review().map_err(|err| live::causes(&err))?;
    let trust = tracing::info_span!("read_trust").in_scope(|| trust::trust_of(checkout.as_ref()));
    let (view_state, ignored) = match crate::folders::load(&review) {
        Ok(view_state) => (view_state, None),
        Err(ignored) => (crate::folders::ViewState::default(), Some(ignored)),
    };
    let place = view_state.place.as_ref().map(|place| place.path.as_str());
    let shows = match initial {
        // A checkout's review shows only captures, so it follows the working tree whatever the
        // configuration says; one of the working tree against a fixed base follows it with
        // `[review] live`.
        InitialReview::Verified(history) => {
            let follows = match review.target() {
                ReviewTarget::Checkout { .. } => true,
                ReviewTarget::Worktree { .. } => live,
                ReviewTarget::PullRequest { .. } | ReviewTarget::Range { .. } => false,
            };
            pending::Shows::Verified(Box::new(pending::Verified::of(
                &review,
                history,
                follows,
                None,
                &HashSet::new(),
            )?))
        }
        InitialReview::SavedPullRequest(history) => pending::Shows::SavedPullRequest(Box::new(
            pending::Verified::of(&review, history, false, None, &HashSet::new())?,
        )),
        InitialReview::Checkout => {
            pending::Shows::Pending(Box::new(pending::Pending::read(&review, place)?))
        }
    };
    let association = match review.target() {
        // The opening's capture finds the branch again, and looks it up when it differs.
        ReviewTarget::Checkout { .. } => association(review.repo()).unwrap_or_else(|err| {
            tracing::warn!("cannot read the checked-out branch: {}", live::causes(&err));
            None
        }),
        _ => None,
    };
    let info = review.info().ok().flatten();
    let synced = review.synced().ok().flatten();
    let meta = ReviewMeta {
        key: review.key().clone(),
        repo: review
            .repo()
            .work_tree()
            .unwrap_or(review.repo().git_dir())
            .to_path_buf(),
        target: review.target().clone(),
    };
    Ok(Opened {
        engine: engine::Engine::new(review, checkout, generation),
        meta,
        view_state,
        ignored,
        found,
        trust,
        info,
        synced,
        shows,
        association,
    })
}

/// The checked-out branch and its upstream, whose pull request is looked up: none while `HEAD`
/// is detached or its branch has no commits, which no pull request can have.
fn association(
    repo: &review_core::Repo,
) -> Result<Option<review_core::BranchIdentity>, review_core::Error> {
    match repo.head()? {
        review_core::Head {
            branch: Some(branch),
            commit: Some(_),
        } => Ok(Some(repo.branch_identity(&branch)?)),
        _ => Ok(None),
    }
}

/// The status line when a review opens, and whether it reports a failure: a configuration
/// problem first, where the reviewer looks rather than only on stderr; then how the review was
/// found, as for the current branch's pull request; then the review's progress.
fn opening_status(summary: &str, found: Option<&str>, problems: &[String]) -> (String, bool) {
    let mut parts = Vec::new();
    if let Some(problem) = problems.first() {
        let more = match problems.len() - 1 {
            0 => String::new(),
            more => format!(" ({} on stderr)", plural(more, "more problem")),
        };
        parts.push(format!("Configuration: {problem}{more}"));
    }
    if let Some(found) = found {
        let mut letters = found.chars();
        parts.extend(
            letters
                .next()
                .map(|first| first.to_uppercase().chain(letters).collect::<String>()),
        );
    }
    if !summary.is_empty() {
        parts.push(summary.to_owned());
    }
    (parts.join(" · "), !problems.is_empty())
}

/// The head text of the regular files of `analysis` that `wanted` picks, by blob, for context
/// lines, read from `review`'s snapshots; a file whose head is no text has none.
fn head_texts(
    review: &Review,
    analysis: review_core::analysis::Diff<'_>,
    wanted: impl Fn(&review_core::analysis::FileChange) -> bool,
) -> HashMap<ObjectId, Arc<rows::FullText>> {
    let oids: Vec<ObjectId> = analysis
        .files
        .iter()
        .filter(|file| wanted(file))
        .filter_map(|file| file.new.as_ref())
        .filter(|side| is_regular(side))
        .map(|side| side.oid.clone())
        .collect();
    blob_texts(review, &oids)
}

/// The text of each of the blobs `oids` that holds text, read from `review`'s snapshots.
#[tracing::instrument(name = "read_texts", skip_all, fields(blobs = oids.len()))]
fn blob_texts(review: &Review, oids: &[ObjectId]) -> HashMap<ObjectId, Arc<rows::FullText>> {
    let mut texts = HashMap::new();
    if oids.is_empty() {
        return texts;
    }
    let Ok(mut reader) = review.snapshots().blob_reader() else {
        return texts;
    };
    for oid in oids {
        if let Ok(review_core::git::Blob::Content(bytes)) = reader.read(oid)
            && is_text(&bytes)
        {
            texts.insert(
                oid.clone(),
                Arc::new(rows::FullText::new(&String::from_utf8_lossy(&bytes))),
            );
        }
    }
    texts
}

/// Whether a blob's `bytes` are text to show lines of: no NUL, and no PDF, which the engine
/// makes one unit whatever its bytes.
fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0) && !crate::pdf::is_pdf(bytes)
}

/// Whether a tree entry is a regular file, whose blob is text to show; a symlink's blob is its
/// target and a submodule's is a commit, which the entry evidence shows instead.
fn is_regular(side: &review_core::analysis::EntrySide) -> bool {
    side.mode.entry_type() == review_core::git::EntryType::File
}

/// The screen rows of each display hunk: those of the rows that carry its index, which are
/// contiguous.
fn hunk_rows(layout: &Layout) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = vec![0..0; layout.hunks.len()];
    for (rows, row) in layout.stored() {
        let hunk = row.hunk;
        if let Some(range) = hunk.and_then(|hunk| ranges.get_mut(hunk)) {
            if range.start == range.end {
                *range = layout.screen_rows(rows.start);
            } else {
                range.end = layout.first_on_screen(rows.end);
            }
        }
    }
    // A hunk without any painted rows still has its index. Place its empty range in order.
    let mut end = 0;
    for range in &mut ranges {
        if range.start == range.end {
            *range = end..end;
        }
        end = range.end;
    }
    ranges
}

/// The paths of the files in `tree`, in tree order.
#[must_use]
pub fn file_paths(tree: &[TreeNode]) -> Vec<&str> {
    tree.iter()
        .filter(|node| node.kind == NodeKind::File)
        .map(|node| node.path.as_str())
        .collect()
}

/// `count` followed by `noun`, pluralized.
#[must_use]
pub fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// Initial fold configuration derived from `settings`.
fn initial_folds(settings: &Settings) -> Folds {
    Folds {
        context: settings.context,
        approved: settings.approved,
        single_file: true,
        ..Folds::default()
    }
}

#[cfg(test)]
mod opening_tests {
    use super::*;

    /// The opening status names a configuration problem first, as a failure, then how the
    /// review was found, then its progress.
    #[test]
    fn the_opening_status_says_what_matters_first() {
        let summary = "Revision 1 · 7 of 27 hunks reviewed";
        assert_eq!(
            opening_status(summary, None, &[]),
            (summary.to_owned(), false)
        );
        let found = "reviewing pull request #12 from feature (https://example.com/pull/12)";
        assert_eq!(
            opening_status(summary, Some(found), &[]),
            (
                format!(
                    "Reviewing pull request #12 from feature (https://example.com/pull/12) · \
                     {summary}"
                ),
                false
            )
        );
        let problems = [r#"there is no theme "x""#.to_owned(), "another".to_owned()];
        let (status, failed) = opening_status(summary, Some(found), &problems);
        assert!(failed);
        assert!(
            status.starts_with(
                "Configuration: there is no theme \"x\" (1 more problem on stderr) · \
                 Reviewing pull request #12"
            ),
            "{status}"
        );
        assert!(status.ends_with(summary), "{status}");
    }
}
