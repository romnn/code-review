//! Single-owner installed diff view, unified layout execution and model-owned navigation intent.
//!
//! [`InstalledView`] owns what the diff pane currently shows (its target file or folder, snapshot
//! generation and review units) alongside `Model::rows` and `Model::hunk_rows`. Marks, folder
//! approval, hunk navigation and next-unreviewed advance act only on what is installed, so nothing
//! can act on a pane that is blank or stale while an offloaded layout runs.
//!
//! Both synchronous and offloaded layouts build one immutable [`LayoutRequest`] in a single pass
//! and execute the same [`compute_layout`] function. Small views run synchronously without
//! constructing any staleness stamp; large views (`>= ASYNC_LAYOUT_LINES` estimated lines or
//! `>= ASYNC_LAYOUT_FILES` folder files) run on `Lane::Selected`, stage in `waiting`, and install
//! atomically in [`Model::publish`] only when their O(1) [`RequestStamp`] and fold state still
//! match the model.
//!
//! Navigation intent ([`PendingNav`]: landing places, deferred advance after approval and
//! capture-time buffer restoration) lives in `Model`, not on worker jobs, so later user input
//! replaces or clears it and a late layout completion can never override newer input.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use review_core::analysis::FileChange;
use review_core::{MarkVerdict, ReviewPolicy, RevisionNumber, UnitId};

use super::data::DataLayoutKey;
use super::effects::{Because, Outcome, Subject};
use super::pending::Laid;
use super::pool::Lane;
use super::present::{Anchor, DiffAnchor, RowKey, diff_offset, same_start};
use super::preview::FolderPreview;
use super::{LayoutSides, Mode, Model, Place, hunk_rows};
use crate::config::{Approved, DiffView};
use crate::frame::{self, List};
use crate::rows::{self, DataShows, Folds, Hunk, Layout, PdfRows, Presentation, WrapRoom};
use crate::scroll;
use crate::state::SideKey;
use crate::text::TextPos;

/// How many estimated lines a file or folder diff must reach before its layout runs on
/// `Lane::Selected` instead of synchronously on the UI thread.
pub(super) const ASYNC_LAYOUT_LINES: usize = 1_500;

/// How many files a folder preview must hold before its layout runs on `Lane::Selected` even
/// when each file has few lines.
pub(super) const ASYNC_LAYOUT_FILES: usize = 16;

/// What the diff pane shows or is laying out: one file, or a folder's visible files in tree order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum InstalledTarget {
    File(String),
    Folder(FolderPreview),
}

enum DiffContent<'a> {
    File(&'a str),
    Folder(&'a FolderPreview),
}

impl InstalledTarget {
    pub(super) fn matches_selection(&self, model: &Model) -> bool {
        match (self, &model.folder, &model.selected) {
            (Self::Folder(expected), Some(current), _) => expected == current,
            (Self::File(expected), None, Some(current)) => expected == current,
            _ => false,
        }
    }

    fn content(&self) -> DiffContent<'_> {
        match self {
            Self::File(path) => DiffContent::File(path),
            Self::Folder(folder) => folder
                .only_file()
                .map_or(DiffContent::Folder(folder), DiffContent::File),
        }
    }

    fn diff_file(&self) -> Option<&str> {
        match self.content() {
            DiffContent::File(path) => Some(path),
            DiffContent::Folder(_) => None,
        }
    }

    fn presentation(&self, selected: Presentation) -> Presentation {
        if self.diff_file().is_some() {
            selected
        } else {
            Presentation {
                view: DiffView::Hunks,
                ..selected
            }
        }
    }
}

/// The diff view currently installed in `Model::rows` and `Model::hunk_rows`: the one owner of
/// both painted rows and actionable review targets.
#[derive(Debug, Clone)]
pub(super) struct InstalledView {
    /// Which file or folder's diff the installed rows belong to.
    pub(super) target: InstalledTarget,
    /// Snapshot generation (`Model::shown`) the installed rows belong to.
    pub(super) shown: u64,
    /// The units belonging to the installed file or folder, in tree/file order.
    pub(super) units: Vec<UnitId>,
    /// Enter's move links or expansion for each hunk in the installed rows.
    pub(super) activation: Arc<[super::presented::DiffActivation]>,
}

/// Extra follow-up action run once a newly selected file's rows install.
#[derive(Debug)]
pub(super) enum Destination {
    /// Open a file the reviewer comes to at the place they left it, while they left it in a
    /// hunk that still needs them or nothing in it does, else at its first hunk that does.
    OpenFile(Option<super::Place>),
    /// Show a file's text again at the place it was left, as `d` back from its data view does.
    ReturnToText(Option<super::Place>),
    /// Reveal the cursor after the viewport is reprojected.
    Reveal,
    /// Show a hunk in the diff, leaving the buffer for it: select it, or where the newly
    /// installed rows show its unit otherwise, the hunk of the unit at its line.
    Hunk(Hunk),
    /// Select the hunk of `unit` that holds zero-based `line` of `side`, and show that line.
    Line {
        unit: UnitId,
        side: review_core::Side,
        line: usize,
    },
    /// Open the file the review was quit in at the first hunk of `unit`, in view at once, or,
    /// where it has none, as [`Self::OpenFile`] does.
    Saved(UnitId),
    /// Keep the reader on `hunk` in a file laid out anew, as when the verified review replaces
    /// the pending view: where the rows still show it as it was, in view with `reveal`; else at
    /// the hunk of its unit they show instead, such as its first change since review, in view
    /// at once; else at the file's first hunk that needs review.
    Keep { hunk: Hunk, reveal: bool },
    /// Go to the next open hunk after an approval.
    Advance(ApprovalAdvance),
    /// Land a file opened from a folder's diff.
    OpenFromFolder(super::preview::Opening),
    /// `step_hunk` crossing files: select `hunk` at once (clamped to the last hunk).
    SelectHunkAtOnce(usize),
    /// `step_open_hunk` / `step_file` crossing files: select the first (`forward`) or last open
    /// hunk at once.
    SelectOpenHunk { forward: bool },
    /// `follow`: land on the end of the move the link names, its note in view.
    Follow(crate::rows::Link),
    /// `picker::open_changed`: jump to the hunk or buffer line matching the search hit.
    OpenChanged {
        path: String,
        line: usize,
        column: usize,
    },
}

/// Scroll and hunk state captured before an in-place rebuild.
#[derive(Debug, Clone)]
pub(super) struct InPlaceLanding {
    pub(super) target: f64,
    pub(super) selected: Option<(usize, Hunk)>,
    pub(super) top: Anchor,
    pub(super) top_at: f64,
    pub(super) key: Option<RowKey>,
    pub(super) select_first_entry: bool,
}

/// The diff viewport carried across a live capture.
#[derive(Debug, Clone)]
pub(super) struct CaptureLanding {
    pub(super) top: Option<(RowKey, Option<UnitId>)>,
    pub(super) anchor: Anchor,
}

/// Review buffer to restore when its file's new rows install and the reviewer is still in it.
#[derive(Debug)]
pub(super) struct BufferRestore {
    pub(super) path: String,
    pub(super) cursor: TextPos,
    pub(super) hunk: Option<Hunk>,
}

/// How the next installed view should position hunk selection and diff scroll.
#[derive(Debug, Clone)]
pub(super) enum ViewLanding {
    /// Restore the viewport of a newly shown file.
    ShowFile { place: Option<Place> },
    /// Open a new folder preview from its top.
    ShowFolder,
    /// Rebuild the current folder preview, keeping the top line anchored.
    KeepFolderTop {
        old: Arc<Layout>,
        top: Anchor,
        key: Option<RowKey>,
    },
    /// Rebuild in place, keeping the selected hunk on screen or the top line anchored.
    KeepInPlace(Box<InPlaceLanding>),
    /// Land a live capture where the reviewer was before the snapshot changed.
    KeepCapturePlace(Box<CaptureLanding>),
    /// Restore the diff's top line after a presentation, fold or policy transition.
    Transition {
        before: Arc<Layout>,
        diff: Anchor,
        remapped: bool,
    },
    /// Restore the diff's top line after wrap width changed.
    FollowWrap { place: DiffAnchor },
    /// Jump to the top of a newly shown data view, optionally revealing the selected entry.
    DataTop { reveal: bool },
    /// Jump to the top of a newly selected PDF page pair.
    StepPage,
}

impl ViewLanding {
    fn same_view(&self) -> bool {
        !matches!(
            self,
            Self::ShowFile { .. } | Self::ShowFolder | Self::DataTop { .. } | Self::StepPage
        )
    }
}

/// Model-owned navigation intent applied when the next requested layout installs.
///
/// Worker jobs carry no navigation intent: later user input replaces or clears this state so a
/// late layout completion can never override newer input.
#[derive(Debug, Default)]
pub(super) struct PendingNav {
    landing: Option<ViewLanding>,
    destination: Option<Destination>,
    buffer_restore: Option<BufferRestore>,
}

#[derive(Debug)]
pub(super) struct ApprovalAdvance {
    pub(super) approved: Vec<UnitId>,
    pub(super) after: Vec<(UnitId, Option<usize>)>,
}

impl PendingNav {
    /// Clears every pending navigation intent (used when changing target or snapshot).
    pub(super) fn reset(&mut self) {
        self.landing = None;
        self.destination = None;
        self.buffer_restore = None;
    }

    /// Sets the landing to apply when the next layout installs.
    pub(super) fn set_landing(&mut self, landing: ViewLanding) {
        self.landing = Some(landing);
    }

    /// Sets `landing` only when no earlier landing is already waiting to apply.
    pub(super) fn set_landing_if_empty(&mut self, landing: ViewLanding) {
        if self.landing.is_none() {
            self.landing = Some(landing);
        }
    }

    pub(super) fn set_destination(&mut self, destination: Option<Destination>) {
        self.destination = destination;
    }

    /// Asks the next layout to keep the reader on `hunk`, unless a destination that picks its
    /// own target waits; a reveal of the cursor gives way, to apply once the hunk is found.
    pub(super) fn keep(&mut self, hunk: Hunk) {
        let reveal = match self.destination {
            None => false,
            Some(Destination::Reveal) => true,
            Some(_) => return,
        };
        self.destination = Some(Destination::Keep { hunk, reveal });
    }

    /// Cancels an advance if a later verdict replaces any of the approval's units.
    pub(super) fn supersede_approval(&mut self, units: &[UnitId]) {
        if let Some(Destination::Advance(advance)) = &self.destination
            && units.iter().any(|unit| advance.approved.contains(unit))
        {
            self.destination = None;
        }
    }

    pub(super) fn leave_diff(&mut self) {
        match self.destination {
            Some(Destination::OpenChanged { .. }) => {
                self.destination = match &self.landing {
                    Some(ViewLanding::ShowFile { place }) => {
                        Some(Destination::OpenFile(place.clone()))
                    }
                    _ => None,
                };
            }
            Some(
                Destination::Advance(_) | Destination::OpenFromFolder(_) | Destination::Hunk(_),
            ) => {
                self.destination = None;
            }
            _ => {}
        }
    }

    /// Schedules restoration of the review buffer across a live capture.
    pub(super) fn set_buffer_restore(&mut self, restore: Option<BufferRestore>) {
        self.buffer_restore = restore;
    }

    /// Cancels any pending buffer restoration when the reviewer leaves buffer mode or opens a
    /// buffer explicitly.
    pub(super) fn cancel_buffer_restore(&mut self) {
        self.buffer_restore = None;
    }

    /// Manual scrolling replaces earlier navigation and same-view viewport anchors.
    pub(super) fn manual_scroll(&mut self) {
        self.destination = None;
        if self.landing.as_ref().is_some_and(ViewLanding::same_view) {
            self.landing = None;
        }
    }

    /// Marks a pending `KeepInPlace` landing to also select the first data-view entry.
    pub(super) fn mark_select_first_entry(&mut self) {
        if let Some(ViewLanding::KeepInPlace(in_place)) = &mut self.landing {
            in_place.select_first_entry = true;
        }
    }

    /// Takes all pending navigation intents up front before applying them so internal selection
    /// helpers cannot accidentally cancel sibling intents for the same install.
    fn take_all(&mut self) -> Self {
        std::mem::take(self)
    }
}

/// Compact O(1) stamp capturing the scalar and single-file inputs of an offloaded request.
///
/// Constructed only for offloaded requests (never for synchronous layouts) and verified on
/// completion and publication without walking files or cloning fold maps.
#[derive(Debug, Clone, PartialEq)]
struct RequestStamp {
    id: u64,
    shown: u64,
    version: u64,
    annotation: Option<review_core::analysis::DiffKey>,
    revision: Option<RevisionNumber>,
    policy: ReviewPolicy,
    presentation: Presentation,
    wrap_room: Option<WrapRoom>,
    context: usize,
    approved: Approved,
    pdf: Option<PdfRows>,
    data: Option<DataLayoutKey>,
}

/// One immutable layout request built once on the UI thread and executed identically on both the
/// synchronous and offloaded paths.
struct LayoutRequest {
    target: InstalledTarget,
    shown: u64,
    laid: Laid,
    units: Vec<UnitId>,
    folds: Arc<Folds>,
    presentation: Presentation,
    wrap_room: Option<WrapRoom>,
    offload: bool,
    /// The versions whose highlights its rows show, its files' [`LayoutSides`].
    sides: HashSet<SideKey>,
}

/// The rows, hunk ranges, fold caches and installed-view identity computed for one request.
pub(super) struct BuiltLayout {
    view: InstalledView,
    layout: Arc<Layout>,
    hunk_rows: Vec<Range<usize>>,
    folds: Arc<Folds>,
}

struct PreparedLayout {
    stamp: RequestStamp,
    request: LayoutRequest,
}

struct RunningLayout {
    stamp: RequestStamp,
    target: InstalledTarget,
    folds: Arc<Folds>,
}

enum QueuedLayout {
    Prepared(Box<PreparedLayout>),
    /// A large folder whose file walk can wait until the worker is free.
    Folder {
        wrap_room: Option<WrapRoom>,
    },
}

impl QueuedLayout {
    fn wrap_room(&self) -> Option<WrapRoom> {
        match self {
            Self::Prepared(prepared) => prepared.stamp.wrap_room,
            Self::Folder { wrap_room } => *wrap_room,
        }
    }
}

/// Outcome of a background selected-layout job on `Lane::Selected`.
pub(super) struct LaidOut {
    stamp: RequestStamp,
    built: Option<BuiltLayout>,
}

/// A finished offloaded layout staged for publication on the next frame.
struct WaitingLayout {
    stamp: RequestStamp,
    built: BuiltLayout,
}

/// Tracks the installed view, active offloaded worker occupancy and publication-ready layout.
#[derive(Default)]
pub(super) struct SelectedLayout {
    /// Monotonic request ID shared with the active worker for early bailout when superseded.
    seq: Arc<AtomicU64>,
    /// The one worker occupying the lane, even after it has been superseded.
    in_flight: Option<RunningLayout>,
    /// The latest request to start when the lane frees up.
    queued: Option<QueuedLayout>,
    /// A finished layout waiting for `Model::publish`.
    waiting: Option<WaitingLayout>,
    /// The currently installed view in `Model::rows` and `Model::hunk_rows`.
    installed: Option<InstalledView>,
    /// Count of offloaded stamp builds in tests to verify synchronous layouts build none.
    #[cfg(test)]
    pub(super) key_builds: std::cell::Cell<usize>,
}

/// Whether an active background layout already targets the requested wrap width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActiveWrap {
    /// No asynchronous layout is active.
    Idle,
    /// An active layout already targets the requested wrap width.
    Matches,
    /// An active layout targets a different wrap width and must restart.
    Differs,
}

impl SelectedLayout {
    /// Current monotonic request ID.
    fn current_seq(&self) -> u64 {
        self.seq.load(Ordering::Relaxed)
    }

    /// Bumps the monotonic request ID and returns the new value.
    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Whether a non-superseded background layout job is running or queued.
    pub(super) fn busy(&self) -> bool {
        self.queued.is_some() || self.running().is_some()
    }

    fn running(&self) -> Option<&RunningLayout> {
        self.in_flight
            .as_ref()
            .filter(|running| running.stamp.id == self.current_seq())
    }

    /// Whether a finished layout is staged for publication on the next frame.
    pub(super) fn has_waiting(&self) -> bool {
        self.waiting.is_some()
    }

    /// Whether any non-superseded asynchronous layout is running, queued or waiting to publish.
    pub(super) fn has_active(&self) -> bool {
        self.busy() || self.waiting.is_some()
    }

    /// Compares `room` against the wrap room of the most recent active layout request.
    pub(super) fn check_wrap_room(&self, room: Option<WrapRoom>) -> ActiveWrap {
        let current = self
            .queued
            .as_ref()
            .map(QueuedLayout::wrap_room)
            .or_else(|| self.running().map(|running| running.stamp.wrap_room))
            .or_else(|| self.waiting.as_ref().map(|waiting| waiting.stamp.wrap_room));
        match current {
            None => ActiveWrap::Idle,
            Some(active) if active == room => ActiveWrap::Matches,
            Some(_) => ActiveWrap::Differs,
        }
    }

    /// Clears staged/queued requests, drops the installed view and bumps `seq` so any in-flight
    /// worker stops early.
    pub(super) fn reset(&mut self) {
        self.next_seq();
        self.waiting = None;
        self.queued = None;
        self.installed = None;
    }
}

fn same_fold_state(
    request: &Folds,
    current: &Folds,
    pending: &HashMap<UnitId, MarkVerdict>,
) -> bool {
    request.gaps == current.gaps
        && request.units == current.units
        && request.opened == current.opened
        && request.expanded == current.expanded
        && request.pending == *pending
}

/// Computes rows, hunk ranges and fold caches for one immutable [`LayoutRequest`].
///
/// Shared by both the synchronous and offloaded paths so every layout goes through one pipeline.
#[tracing::instrument(skip_all, fields(units = request.units.len()))]
fn compute_layout(request: LayoutRequest, cancelled: &impl Fn() -> bool) -> Option<BuiltLayout> {
    if cancelled() {
        return None;
    }
    let view = request.laid.source()?;
    let layout = rows::build_until(&view, &request.units, &request.folds, cancelled)?;
    if cancelled() {
        return None;
    }
    let mut layout = rows::present(layout, request.presentation);
    if cancelled() {
        return None;
    }
    rows::project(&mut layout, request.wrap_room);
    if cancelled() {
        return None;
    }
    let ranges = hunk_rows(&layout);
    Some(BuiltLayout {
        view: InstalledView {
            target: request.target,
            shown: request.shown,
            units: request.units,
            activation: super::presented::DiffActivation::for_hunks(&layout, &ranges),
        },
        layout: Arc::new(layout),
        hunk_rows: ranges,
        folds: request.folds,
    })
}

impl Model {
    /// The diff view currently installed in `self.rows` and `self.hunk_rows` for the current
    /// snapshot generation, or `None` while the diff pane is blank or loading.
    pub(super) fn installed_view(&self) -> Option<&InstalledView> {
        self.selected_layout
            .installed
            .as_ref()
            .filter(|installed| installed.shown == self.shown)
    }

    /// The file whose diff `self.rows` holds for the current snapshot, or `None` while its
    /// text or layout still loads and while a folder's diff shows, even one of a single file.
    /// A re-layout that keeps the rows on screen meanwhile, such as for a new wrap width, keeps
    /// naming the file.
    #[must_use]
    pub fn laid_out_file(&self) -> Option<&str> {
        match &self.installed_view()?.target {
            InstalledTarget::File(path) => Some(path),
            InstalledTarget::Folder(_) => None,
        }
    }

    /// Whether the selected view is waiting for its initial asynchronous layout to install
    /// (so `self.rows` is blank and no review target is installed yet).
    pub(super) fn layout_pending_initial(&self) -> bool {
        self.installed_view().is_none() && self.selected_layout.has_active()
    }

    /// Whether the diff pane is covered by an overlay or picker where publishing new rows could
    /// let a close key and a mark key handled together act on rows no frame showed.
    pub(super) fn layout_waits(&self) -> bool {
        self.quitting.over()
            || !matches!(self.phase, super::Phase::Ready)
            || self.picker.is_some()
            || matches!(
                self.overlay,
                Some(super::Overlay::Help | super::Overlay::Overview | super::Overlay::Trust)
            )
    }

    /// Whether a finished selected-diff layout waits to publish on the next frame.
    pub(super) fn publishes_layout(&self) -> bool {
        self.selected_layout.has_waiting() && !self.layout_waits()
    }

    /// Publishes a staged selected-diff layout if its [`RequestStamp`] and fold state still match
    /// the model; drops stale layouts and re-requests if needed.
    pub(super) fn publish_selected_layout(&mut self) {
        if self.layout_waits() {
            return;
        }
        let Some(waiting) = self.selected_layout.waiting.take() else {
            return;
        };
        if self.matches_request(
            &waiting.stamp,
            &waiting.built.view.target,
            &waiting.built.folds,
        ) {
            self.install_built_layout(waiting.built);
            return;
        }
        if !self.selected_layout.busy() {
            self.request_layout();
        }
    }

    /// Lays out the current selected file or folder: synchronously for small views, or offloaded
    /// to `Lane::Selected` with one immutable [`LayoutRequest`] for large views.
    ///
    /// Navigation intent is read from `self.pending_nav` when the resulting layout installs.
    #[tracing::instrument(skip_all)]
    pub(super) fn request_layout(&mut self) {
        let target = self.resolve_layout_target();
        self.follow_text();
        // Until the analysis lands, the navigation waits for the rows it brings.
        let Some(laid) = self.laid_out() else {
            self.clear_installed_view_only();
            return;
        };
        let Some(view) = laid.source() else {
            return;
        };
        self.follow_comparison(&view);
        self.follow_data(&view);

        let Some(target) = target.filter(|target| {
            target
                .diff_file()
                .is_none_or(|path| !self.file_waits_for_text(&view, path))
        }) else {
            self.clear_installed_view_only();
            return;
        };
        let same_view = self
            .installed_view()
            .is_some_and(|installed| installed.target == target);
        if !same_view {
            self.clear_installed_rows();
        }

        // Fast path: when a large folder is requested while a worker is already running, avoid
        // walking its files on the UI thread until the worker finishes and requests the latest.
        if let InstalledTarget::Folder(folder) = &target
            && folder.files.len() >= ASYNC_LAYOUT_FILES
            && self.selected_layout.in_flight.is_some()
        {
            self.selected_layout.next_seq();
            self.selected_layout.waiting = None;
            self.selected_layout.queued = Some(QueuedLayout::Folder {
                wrap_room: self.wrap_room_for(false),
            });
            return;
        }

        let mut request = self.prepare_request(laid.clone(), &view, &target);
        self.layout_sides = std::mem::take(&mut request.sides);
        if !request.offload {
            self.selected_layout.next_seq();
            self.selected_layout.waiting = None;
            self.selected_layout.queued = None;
            if let Some(built) = compute_layout(request, &|| false) {
                self.install_built_layout(built);
            }
            return;
        }

        self.queue_offloaded_request(request);
    }

    /// Resolves the selected file or the folder's currently shown files.
    fn resolve_layout_target(&mut self) -> Option<InstalledTarget> {
        if let Some(path) = self.folder.as_ref().map(|folder| folder.path.clone()) {
            let files = self.folder_members(&path)?;
            if let Some(folder) = &mut self.folder {
                folder.files.clone_from(&files);
            }
            Some(InstalledTarget::Folder(FolderPreview { path, files }))
        } else {
            self.selected.clone().map(InstalledTarget::File)
        }
    }

    /// Builds one immutable [`LayoutRequest`] in a single pass over the target file or folder,
    /// computing its inputs, wrap room and offload decision together.
    fn prepare_request(
        &self,
        laid: Laid,
        view: &rows::Source<'_>,
        target: &InstalledTarget,
    ) -> LayoutRequest {
        let folds = Folds {
            context: self.folds.context,
            texts: HashMap::new(),
            gaps: self.folds.gaps.clone(),
            units: self.folds.units.clone(),
            opened: self.folds.opened.clone(),
            approved: self.folds.approved,
            view: target.presentation(self.presented).view,
            layout: self.presented.layout,
            single_file: target.diff_file().is_some(),
            pending: self.pending.clone(),
            expanded: self.folds.expanded.clone(),
            syntax: HashMap::new(),
            pdf: None,
            data: None,
        };
        match target.content() {
            DiffContent::File(path) => self.prepare_file_request(laid, view, target, path, folds),
            DiffContent::Folder(folder) => self.prepare_folder_request(laid, view, folder, folds),
        }
    }

    /// Estimates the line count of `units` for the offload threshold.
    fn estimated_unit_lines(&self, view: &rows::Source<'_>, units: &[UnitId]) -> usize {
        units
            .iter()
            .filter_map(|&unit| view.unit(unit).ok())
            .filter_map(|record| record.chunk())
            .map(|chunk| chunk.old.len + chunk.new.len + self.folds.context * 2)
            .sum()
    }

    /// Adds the text and syntax a file's rows use, and to `sides` the versions they show the
    /// highlights of, returning the line count for the whole-file view.
    fn add_file_inputs(
        &self,
        view: &rows::Source<'_>,
        file: &FileChange,
        folds: &mut Folds,
        sides: &mut HashSet<SideKey>,
    ) -> usize {
        let path = file.display_path();
        let mut lines = 0;
        if let Some(text) = file
            .new
            .as_ref()
            .and_then(|side| self.blobs.texts.get(&side.oid))
        {
            folds.texts.insert(path.to_owned(), Arc::clone(text));
            if folds.view == DiffView::File {
                lines = text.lines.len();
            }
        }
        let shown = LayoutSides::of(view, file);
        let syntax = self.blobs.file_syntax(&shown);
        folds.syntax.insert(path.to_owned(), Arc::new(syntax));
        sides.extend(shown.all());
        lines
    }

    /// Builds a single-file [`LayoutRequest`] in one pass, invoking [`Self::data_view`] at most
    /// once.
    fn prepare_file_request(
        &self,
        laid: Laid,
        view: &rows::Source<'_>,
        target: &InstalledTarget,
        path: &str,
        mut folds: Folds,
    ) -> LayoutRequest {
        let units = view.units_of_file(path);
        let mut est_lines = self.estimated_unit_lines(view, &units);
        let mut sides = HashSet::new();
        if let Some(file) = units.first().and_then(|&unit| view.file(unit).ok()) {
            est_lines = est_lines.max(self.add_file_inputs(view, file, &mut folds, &mut sides));
        }
        folds.pdf = self.pdf_rows(path);
        let data = self.data_view(view, path);
        let data_entries = data.as_ref().and_then(|data| match &data.shows {
            DataShows::Entries { entries, .. } => Some(entries.len()),
            // A package is one row, which pans rather than wraps.
            DataShows::Packages { .. } | DataShows::Fallback(_) => None,
        });
        let wrap_room = self.wrap_room_for(data_entries.is_some());
        let offload = est_lines >= ASYNC_LAYOUT_LINES
            || data_entries.is_some_and(|count| count >= ASYNC_LAYOUT_LINES);
        folds.data = data;
        LayoutRequest {
            target: target.clone(),
            shown: self.shown,
            laid,
            units,
            folds: Arc::new(folds),
            presentation: self.presented,
            wrap_room,
            offload,
            sides,
        }
    }

    /// Builds a folder [`LayoutRequest`] in one single pass over the analysis files.
    fn prepare_folder_request(
        &self,
        laid: Laid,
        view: &rows::Source<'_>,
        folder: &FolderPreview,
        mut folds: Folds,
    ) -> LayoutRequest {
        let wanted: HashSet<&str> = folder.files.iter().map(String::as_str).collect();
        let mut by_file: HashMap<&str, Vec<UnitId>> = HashMap::new();
        let mut est_lines = 0usize;
        let mut sides = HashSet::new();
        for file in view.diff().files {
            let shown = file.display_path();
            let Some(&shown) = wanted.get(shown) else {
                continue;
            };
            let file_units: Vec<UnitId> = file.units.iter().map(|&index| view.id(index)).collect();
            self.add_file_inputs(view, file, &mut folds, &mut sides);
            if est_lines < ASYNC_LAYOUT_LINES {
                est_lines += self.estimated_unit_lines(view, &file_units);
            }
            by_file.entry(shown).or_default().extend(file_units);
        }
        let offload = folder.files.len() >= ASYNC_LAYOUT_FILES || est_lines >= ASYNC_LAYOUT_LINES;
        let units: Vec<UnitId> = folder
            .files
            .iter()
            .filter_map(|path| by_file.remove(path.as_str()))
            .flatten()
            .collect();
        let target = InstalledTarget::Folder(folder.clone());
        LayoutRequest {
            presentation: target.presentation(self.presented),
            target,
            shown: self.shown,
            laid,
            units,
            folds: Arc::new(folds),
            wrap_room: self.wrap_room_for(false),
            offload,
            sides,
        }
    }

    /// Spawns or coalesces an offloaded [`LayoutRequest`] on `Lane::Selected`.
    fn queue_offloaded_request(&mut self, request: LayoutRequest) {
        let mut stamp = self.request_stamp(self.selected_layout.current_seq(), &request);
        if let Some(running) = self.selected_layout.running()
            && running.stamp == stamp
            && running.target == request.target
            && same_fold_state(&running.folds, &request.folds, &request.folds.pending)
            && running.folds.texts.len() == request.folds.texts.len()
            && running.folds.texts.iter().all(|(path, text)| {
                request
                    .folds
                    .texts
                    .get(path)
                    .is_some_and(|wanted| Arc::ptr_eq(text, wanted))
            })
            && running.folds.syntax == request.folds.syntax
        {
            return;
        }

        self.selected_layout.waiting = None;
        stamp.id = self.selected_layout.next_seq();
        let prepared = PreparedLayout { stamp, request };
        if self.selected_layout.in_flight.is_some() {
            self.selected_layout.queued = Some(QueuedLayout::Prepared(Box::new(prepared)));
        } else {
            self.start_offloaded_request(prepared);
        }
    }

    fn start_offloaded_request(&mut self, prepared: PreparedLayout) {
        let PreparedLayout { stamp, request } = prepared;
        let id = stamp.id;
        let seq = Arc::clone(&self.selected_layout.seq);
        self.selected_layout.in_flight = Some(RunningLayout {
            stamp: stamp.clone(),
            target: request.target.clone(),
            folds: Arc::clone(&request.folds),
        });
        self.spawn(
            Lane::Selected,
            Subject::Always(Because::Layout),
            move || {
                let cancelled = || seq.load(Ordering::Relaxed) != id;
                let built = compute_layout(request, &cancelled);
                Outcome::LaidOut(Box::new(LaidOut { stamp, built }))
            },
        );
    }

    /// Builds the O(1) [`RequestStamp`] for an offloaded [`LayoutRequest`].
    fn request_stamp(&self, id: u64, request: &LayoutRequest) -> RequestStamp {
        #[cfg(test)]
        self.selected_layout
            .key_builds
            .set(self.selected_layout.key_builds.get() + 1);
        RequestStamp {
            id,
            shown: request.shown,
            version: self.version,
            annotation: request.laid.annotation_key().cloned(),
            revision: self.snapshot.as_ref().map(|snapshot| snapshot.revision),
            policy: self.policy(),
            presentation: request.presentation,
            wrap_room: request.wrap_room,
            context: request.folds.context,
            approved: request.folds.approved,
            pdf: request.folds.pdf.clone(),
            data: request
                .target
                .diff_file()
                .and_then(|path| self.data.layout_key(path)),
        }
    }

    /// Verifies in O(1) file walks (zero walks over analysis files) that an offloaded layout's
    /// [`RequestStamp`], target, folds and pending marks still match the model's current state.
    fn matches_request(
        &self,
        stamp: &RequestStamp,
        target: &InstalledTarget,
        folds: &Folds,
    ) -> bool {
        if stamp.id != self.selected_layout.current_seq()
            || stamp.shown != self.shown
            || stamp.version != self.version
            || stamp.annotation.as_ref()
                != self
                    .shown_completion()
                    .map(review_core::analysis::CompletedDiff::key)
            || stamp.revision != self.snapshot.as_ref().map(|snapshot| snapshot.revision)
            || stamp.policy != self.policy()
            || stamp.presentation != target.presentation(self.presented)
            || stamp.context != self.folds.context
            || stamp.approved != self.folds.approved
        {
            return false;
        }
        let path = target.diff_file();
        let data = path.and_then(|path| self.data.layout_key(path));
        target.matches_selection(self)
            && stamp.wrap_room
                == self.wrap_room_for(data.as_ref().is_some_and(DataLayoutKey::is_entries))
            && stamp.pdf == path.and_then(|path| self.pdf_rows(path))
            && stamp.data == data
            && same_fold_state(folds, &self.folds, &self.pending)
    }

    /// Takes in the result of a background selected-layout job: stages it for publication when
    /// its stamp and fold state still match, or drops it and starts the queued request.
    pub(super) fn laid_out_selected(&mut self, laid_out: LaidOut) {
        let LaidOut { stamp, built } = laid_out;
        if self
            .selected_layout
            .in_flight
            .take_if(|running| running.stamp.id == stamp.id)
            .is_none()
        {
            return;
        }

        if let Some(queued) = self.selected_layout.queued.take() {
            match queued {
                QueuedLayout::Prepared(prepared)
                    if self.matches_request(
                        &prepared.stamp,
                        &prepared.request.target,
                        &prepared.request.folds,
                    ) =>
                {
                    self.start_offloaded_request(*prepared);
                }
                _ => self.request_layout(),
            }
        } else if let Some(built) = built
            && self.matches_request(&stamp, &built.view.target, &built.folds)
        {
            self.selected_layout.waiting = Some(WaitingLayout { stamp, built });
        }
    }

    /// Clears the installed rows and hunk ranges without resetting active async layout tracking.
    fn clear_installed_rows(&mut self) {
        self.layout_generation += 1;
        self.rows = Arc::new(Layout::default());
        self.hunk_rows.clear();
        self.cursor.clear_target();
        self.refresh_find(Mode::Diff);
        self.selected_layout.installed = None;
    }

    /// Clears installed rows and async layout tracking while preserving pending navigation intent
    /// (for example while a newly selected file waits for its head text to land).
    fn clear_installed_view_only(&mut self) {
        self.selected_layout.reset();
        self.clear_installed_rows();
    }

    /// Clears installed rows, active layout tracking and pending navigation intent.
    pub(super) fn clear_selected_rows(&mut self) {
        self.selected_layout.reset();
        self.pending_nav.reset();
        self.clear_installed_rows();
    }

    /// Whether `path` is currently waiting for its head text to land before laying out.
    fn file_waits_for_text(&self, view: &rows::Source<'_>, path: &str) -> bool {
        if self.text_waits {
            return true;
        }
        let units = view.units_of_file(path);
        let file = units.first().and_then(|&unit| view.file(unit).ok());
        file.and_then(|file| file.new.as_ref())
            .is_some_and(|side| self.urgent_text.wants(&side.oid))
    }

    /// Installs `built`'s rows, review targets and fold caches atomically, then applies any
    /// pending model-owned navigation intent.
    fn install_built_layout(&mut self, built: BuiltLayout) {
        let data_match = self
            .selected_layout
            .installed
            .as_ref()
            .filter(|old| old.shown == built.view.shown && old.target == built.view.target)
            .and_then(|_| self.project_data_match(&built.layout));
        self.layout_generation += 1;
        self.rows = built.layout;
        self.hunk_rows = built.hunk_rows;
        let folds = Arc::unwrap_or_clone(built.folds);
        self.folds.texts = folds.texts;
        self.folds.syntax = folds.syntax;
        self.folds.view = folds.view;
        self.folds.layout = folds.layout;
        self.folds.single_file = folds.single_file;
        self.folds.pending = folds.pending;
        self.selected_layout.installed = Some(built.view);

        self.install_selected_layout(data_match.as_ref());
    }

    /// Publishes an installed view and delivers the navigation waiting for it.
    fn install_selected_layout(&mut self, data_match: Option<&crate::find::Match>) {
        self.remark_buffer();
        self.refresh_find_at(Mode::Diff, data_match);
        let PendingNav {
            landing,
            destination,
            buffer_restore,
        } = self.pending_nav.take_all();
        let capture_without_anchor = landing.is_some_and(|landing| self.apply_landing(landing));
        self.reproject_diff_cursor();
        if capture_without_anchor
            && let Some(rows) = self.target().rows()
            && let Some(offset) = self.stop_target(rows, self.diff_scroll.offset())
        {
            self.diff_scroll.jump(frame::clamp(
                offset,
                self.scroll_rows(List::Diff),
                self.grid().viewports.diff,
            ));
        }
        if let Some(destination) = destination {
            self.apply_destination(destination);
        }
        if let Some(restore) = buffer_restore
            && self.mode == Mode::Buffer
        {
            self.apply_buffer_restore(restore);
        }
    }

    /// Re-resolves the cursor on new screen rows. A rewrap alone leaves pending landings alone.
    pub(super) fn reproject_diff_cursor(&mut self) {
        self.cursor
            .resolve(&self.rows, &self.hunk_rows, self.find.as_mut());
    }

    pub(super) fn land_wrap(&mut self, place: DiffAnchor) {
        self.diff_scroll.stop();
        let viewport = self.grid().viewports.diff;
        self.diff_scroll.jump(frame::clamp(
            diff_offset(&self.rows, place),
            self.scroll_rows(List::Diff),
            viewport,
        ));
    }

    /// Positions the viewport and reports when a capture lost its top row.
    fn apply_landing(&mut self, landing: ViewLanding) -> bool {
        match landing {
            ViewLanding::ShowFile { place } => self.apply_show_file_landing(place.as_ref()),
            ViewLanding::ShowFolder => {
                self.diff_scroll.stop();
                self.diff_scroll.jump(0.0);
                self.text.reset();
                self.unified_text.reset();
            }
            ViewLanding::KeepFolderTop { old, top, key } => {
                if let Some(row) = key.and_then(|key| key.find(&self.rows)) {
                    let top = DiffAnchor {
                        top: Anchor { row, ..top },
                        start: same_start(&old, top.row, &self.rows, row),
                    };
                    self.diff_scroll.jump(diff_offset(&self.rows, top));
                }
            }
            ViewLanding::KeepInPlace(in_place) => self.apply_in_place_landing(&in_place),
            ViewLanding::KeepCapturePlace(capture) => return self.apply_capture_landing(*capture),
            ViewLanding::Transition {
                before,
                diff,
                remapped,
            } => self.apply_transition_landing(&before, diff, remapped),
            ViewLanding::FollowWrap { place } => self.land_wrap(place),
            ViewLanding::DataTop { reveal } => {
                if self.shows_data() {
                    self.diff_scroll.stop();
                    self.diff_scroll.jump(0.0);
                    if reveal {
                        self.reveal_entry();
                    }
                }
            }
            ViewLanding::StepPage => {
                self.diff_scroll.stop();
                self.diff_scroll.jump(0.0);
            }
        }
        false
    }

    /// Applies [`ViewLanding::KeepInPlace`] after rows install.
    fn apply_in_place_landing(&mut self, in_place: &InPlaceLanding) {
        let InPlaceLanding {
            target,
            selected,
            top,
            top_at,
            key,
            select_first_entry,
        } = in_place;
        let same = selected.as_ref().and_then(|(start, hunk)| {
            let at = self.rows.hunks.iter().position(|own| own == hunk)?;
            Some((*start, self.hunk_rows.get(at)?))
        });
        let offset = match same {
            Some((start, rows)) => Some(*target + scroll::rows(rows.start) - scroll::rows(start)),
            None => key
                .as_ref()
                .and_then(|key| key.find_line(&self.rows))
                .map(|row| {
                    let top = Anchor { row, ..*top };
                    let now_at = diff_offset(&self.rows, DiffAnchor::line(top));
                    *target + now_at - *top_at
                }),
        };
        if let Some(offset) = offset.filter(|&offset| (offset - *target).abs() > f64::EPSILON) {
            self.diff_scroll.stop();
            self.diff_scroll.jump(offset);
        }
        if *select_first_entry {
            self.data.select_first_entry(&self.rows);
        }
    }

    /// Applies [`ViewLanding::KeepCapturePlace`] after a live capture's rows install.
    fn apply_capture_landing(&mut self, capture: CaptureLanding) -> bool {
        let CaptureLanding { top, anchor } = capture;
        let found = top.and_then(|(key, unit)| key.find_moved(unit, &self.rows));
        let top_anchor = found.map_or(anchor, |row| Anchor { row, ..anchor });
        let viewport = self.grid().viewports.diff;
        self.diff_scroll.stop();
        self.diff_scroll.jump(frame::clamp(
            diff_offset(&self.rows, DiffAnchor::line(top_anchor)),
            self.scroll_rows(List::Diff),
            viewport,
        ));
        found.is_none()
    }

    /// Reopens the review buffer at the cursor saved before a live capture, while the reviewer is
    /// still in buffer mode.
    fn apply_buffer_restore(&mut self, restore: BufferRestore) {
        let BufferRestore { path, cursor, hunk } = restore;
        if self
            .installed_view()
            .and_then(|view| view.target.diff_file())
            == Some(path.as_str())
        {
            let destination = hunk.as_ref().and_then(|hunk| self.rows.hunk_like(hunk));
            self.enter_buffer_at(destination);
            if let Some(start) = self.buffer.as_ref().map(|buffer| buffer.cursor) {
                self.set_buffer_cursor(cursor.row, cursor.col);
                if destination.is_some() && self.buffer_hunk() != destination {
                    self.set_buffer_cursor(start.row, start.col);
                }
            }
        }
        if self.mode == Mode::Buffer && self.buffer.is_none() {
            self.enter_mode(Mode::Diff);
        }
    }

    /// Applies [`ViewLanding::Transition`] after rows install.
    fn apply_transition_landing(&mut self, before: &Layout, diff: Anchor, remapped: bool) {
        let top = before.row_on_screen(diff.row);
        let source = match top.as_ref().map(|row| RowKey::of(before, row)) {
            Some(key) if remapped => key.find(&self.rows).or(top.map(|row| row.source)),
            _ => top.map(|row| row.source),
        };
        let anchor = source.map_or_else(DiffAnchor::default, |source| DiffAnchor {
            top: Anchor {
                row: source,
                ..diff
            },
            start: same_start(before, diff.row, &self.rows, source),
        });
        let viewport = self.grid().viewports.diff;
        let rows = self.scroll_rows(List::Diff);
        self.diff_scroll.jump(frame::clamp(
            diff_offset(&self.rows, anchor),
            rows,
            viewport,
        ));
    }

    /// Applies [`ViewLanding::ShowFile`] after a file's rows and review targets are installed.
    fn apply_show_file_landing(&mut self, place: Option<&Place>) {
        self.diff_scroll.stop();
        if self.shows_data() {
            self.diff_scroll.jump(0.0);
        } else {
            let top = place.map_or_else(Anchor::default, |place| match &place.key {
                Some(key)
                    if place.view != self.presented.view
                        || place.layout != self.presented.layout =>
                {
                    key.find(&self.rows)
                        .map_or(place.top, |row| Anchor { row, ..place.top })
                }
                _ => place.top,
            });
            let offset = diff_offset(&self.rows, DiffAnchor::line(top));
            self.diff_scroll.jump(offset);
            self.text.reset();
            self.unified_text.reset();
        }
    }

    /// Lands a text view laid out anew at `place`, where the reviewer left it. With
    /// `review_first`, as when they come to the file, its first hunk that needs them comes
    /// first unless they left it in a hunk that still does, as when they glanced at another
    /// file mid-review, or nothing in it does.
    fn open_text(&mut self, place: Option<super::Place>, review_first: bool) {
        use super::Left;
        use super::cursor::On;
        if self.shows_data() {
            return;
        }
        let anywhere = !review_first || self.open_hunk_after(None).is_none();
        let kept = place.and_then(|place| match place.on {
            Left::Reviewing { hunk, line } => {
                // Come to review, only the exact hunk the reviewer left while it still needs them.
                let open = self
                    .rows
                    .hunks
                    .iter()
                    .position(|shown| *shown == hunk)
                    .is_some_and(|at| self.hunk_open(at));
                if !anywhere && !open {
                    return None;
                }
                // The line or match in it while the rows show it there, or else the hunk.
                let at = self.rows.hunk_like(&hunk);
                Some(
                    match line.filter(|line| at.is_some_and(|at| self.shows_in_hunk(line, at))) {
                        Some(line) => On::Line(line),
                        None => On::Hunk(hunk),
                    },
                )
            }
            Left::Elsewhere(on) => anywhere.then_some(on),
        });
        if let Some(on) = kept {
            let on = match on {
                On::Hunk(hunk) => self
                    .rows
                    .hunk_like(&hunk)
                    .and_then(|at| self.rows.hunks.get(at))
                    .cloned()
                    .map_or(On::Nothing, On::Hunk),
                other => other,
            };
            self.go_to(on);
        } else {
            if let Some(hunk) = self
                .first_review_hunk()
                .and_then(|hunk| self.rows.hunks.get(hunk))
                .cloned()
            {
                self.go_to(On::Hunk(hunk));
            }
            if let Some(offset) = self.hunk_landing() {
                self.diff_scroll.jump(offset);
            }
        }
    }

    fn apply_destination(&mut self, destination: Destination) {
        use super::cursor::On;
        match destination {
            Destination::OpenFile(place) => self.open_text(place, true),
            Destination::Saved(unit) => match self.hunk_of(unit) {
                Some(hunk) => self.select_hunk_at_once(hunk),
                None => self.open_text(None, true),
            },
            Destination::ReturnToText(place) => self.open_text(place, false),
            Destination::Keep { hunk, reveal } => match self.rows.hunk_like(&hunk) {
                // The cursor resolves on it as it was.
                Some(at) if self.rows.hunks.get(at) == Some(&hunk) => {
                    if reveal {
                        self.reveal_cursor();
                    }
                }
                Some(at) => self.select_hunk_at_once(at),
                None => self.open_text(None, true),
            },
            Destination::Reveal => self.reveal_cursor(),
            Destination::Hunk(hunk) => {
                if self.mode != Mode::Tree
                    && let Some(hunk) = self
                        .rows
                        .hunk_like(&hunk)
                        .and_then(|hunk| self.rows.hunks.get(hunk))
                        .cloned()
                {
                    if self.mode == Mode::Buffer {
                        self.enter_mode(Mode::Diff);
                    }
                    self.go_to(On::Hunk(hunk));
                    self.reveal_hunk();
                }
            }
            Destination::Line { unit, side, line } => {
                let head = (side == review_core::Side::Head).then_some(line);
                if self.mode == Mode::Diff
                    && let Some(hunk) = self
                        .rows
                        .hunk_of(unit, head)
                        .and_then(|hunk| self.rows.hunks.get(hunk))
                        .cloned()
                {
                    self.go_to(On::Hunk(hunk));
                    self.reveal_line(side, line);
                }
            }
            Destination::Advance(advance) => {
                if self.mode == Mode::Diff && !self.shows_data() {
                    self.after_approval(&advance.after);
                }
            }
            Destination::OpenFromFolder(opening) => self.land_opening(opening),
            Destination::SelectHunkAtOnce(hunk) => self.select_hunk_at_once(hunk),
            Destination::SelectOpenHunk { forward } => {
                let hunk = if forward {
                    self.open_hunk_after(None)
                } else {
                    self.open_hunk_before(usize::MAX)
                };
                self.select_hunk_at_once(hunk.unwrap_or(0));
            }
            Destination::Follow(link) => self.land_on_link(&link),
            Destination::OpenChanged { path, line, column } => {
                if self.diff_file() == Some(path.as_str()) {
                    self.open_changed_after_layout(&path, line, column);
                }
            }
        }
    }
}
