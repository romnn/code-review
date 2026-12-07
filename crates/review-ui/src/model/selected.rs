//! Offloading large selected-diff layouts to the background pool and installing their rows and
//! action targets atomically at publication.
//!
//! Small files and small folders lay out synchronously so everyday single-file navigation has
//! zero extra latency. Large files and folders snapshot owned inputs (`Laid`, unit IDs, `Folds`,
//! presentation and wrap room) and run `rows::build`, `rows::present`, `rows::project` and
//! `hunk_rows` on `Lane::Selected`. At most one layout job runs at a time, with a single dirty
//! slot that coalesces rapid navigation or background arrivals into one follow-up build.
//!
//! A completed layout installs into `Model` only at publication (`Model::publish`), and only
//! when the full [`LayoutKey`] still matches: target file or folder, snapshot generation,
//! history version, revision, policy, presentation, wrap width, folds, pending marks, and the
//! text/syntax/PDF/data inputs that went into the build.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use review_core::{MarkVerdict, ReviewPolicy, RevisionNumber, UnitId};

use super::data::DataLayoutKey;
use super::effects::{Because, Outcome, Subject};
use super::pending::Laid;
use super::pool::Lane;
use super::present::{Anchor, DiffAnchor, RowKey, diff_offset, same_start};
use super::preview::FolderPreview;
use super::{Mode, Model, Place, hunk_rows, move_sources, reviewed_heads};
use crate::config::{Approved, DiffLayout, DiffView};
use crate::frame::{self, List};
use crate::rows::{self, Folds, FullText, Hunk, Layout, PdfRows, Presentation, WrapRoom};
use crate::scroll;
use crate::syntax::FileSyntax;
use crate::text::TextPos;

/// How many estimated lines a file or folder diff must reach before its layout runs on
/// `Lane::Selected` instead of synchronously on the UI thread.
pub(super) const ASYNC_LAYOUT_LINES: usize = 1_500;

/// How many files a folder preview must hold before its layout runs on `Lane::Selected` even
/// when each file has few lines.
pub(super) const ASYNC_LAYOUT_FILES: usize = 16;

/// What the diff pane is laying out: one file, or a folder's visible files in tree order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LayoutTarget {
    File(String),
    Folder(FolderPreview),
}

/// Which syntax sides of one file were present when a layout was built.
///
/// Within one snapshot generation (`Model::shown`), each file's side keys are fixed and syntax
/// entries only transition from absent to present, so these flags and counts uniquely identify
/// the file's syntax input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SyntaxPresence {
    head: bool,
    base: bool,
    reviewed: usize,
    sources: usize,
}

/// The complete request identity checked both when a background layout finishes and at
/// publication before installing its rows and action targets.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct LayoutKey {
    target: LayoutTarget,
    shown: u64,
    version: u64,
    revision: Option<RevisionNumber>,
    policy: ReviewPolicy,
    presentation: Presentation,
    wrap_room: Option<WrapRoom>,
    context: usize,
    approved: Approved,
    gaps: HashMap<(String, usize), usize>,
    files: HashMap<String, bool>,
    units: HashSet<UnitId>,
    opened: HashSet<UnitId>,
    expanded: HashSet<UnitId>,
    pending: HashMap<UnitId, MarkVerdict>,
    texts_loaded: Vec<bool>,
    syntax_loaded: Vec<SyntaxPresence>,
    pdf: Option<PdfRows>,
    data: Option<DataLayoutKey>,
}

/// Extra follow-up action run once a newly selected file's rows install.
#[derive(Debug, Clone)]
pub(super) enum AfterShowFile {
    /// Standard `show_selected` landing (remembered place, or first open hunk).
    Default,
    /// `step_hunk` crossing files: select `hunk` at once (clamped to the last hunk).
    SelectHunkAtOnce(usize),
    /// `step_open_hunk` crossing files: select the first (`forward`) or last open hunk at once.
    SelectOpenHunk { forward: bool },
    /// `follow`: select the hunk holding `unit` and reveal it.
    FollowUnit(UnitId),
    /// `picker::open_changed`: jump to the hunk or buffer line matching the search hit.
    OpenChanged {
        path: String,
        line: Option<usize>,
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

/// Place carried across a live capture onto the new snapshot.
#[derive(Debug, Clone)]
pub(super) struct CaptureLanding {
    pub(super) carried_hunk: Option<Hunk>,
    pub(super) hunk_line: Option<usize>,
    pub(super) top: Option<(RowKey, Option<UnitId>)>,
    pub(super) anchor: Anchor,
    pub(super) buffer: Option<TextPos>,
    pub(super) had_hunk: bool,
}

/// How the newly installed layout positions the selected hunk, diff scroll and buffer.
#[derive(Debug, Clone)]
pub(super) enum LayoutLanding {
    /// Keep the currently selected hunk, optionally revealing it.
    KeepHunk { reveal: bool },
    /// Open a file at its remembered place or first open hunk, with an optional follow-up.
    ShowFile {
        place: Option<Place>,
        after: AfterShowFile,
    },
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
    /// Move on to the next open hunk after an approval folded or marked the current one.
    AfterApproval { after: Vec<(UnitId, Option<usize>)> },
    /// Select the first hunk of `unit` in diff mode (after unfolding its changes).
    SelectUnit(UnitId),
    /// Jump to the top of a newly shown data view, optionally revealing the selected entry.
    DataTop { reveal: bool },
    /// Show a data file's text at the hunk of `unit` starting at `line`.
    ShowTextAt { unit: UnitId, line: Option<usize> },
    /// Jump to the top of a newly selected PDF page pair.
    StepPage,
}

impl LayoutLanding {
    /// Whether this landing is a background refresh (such as text or syntax arriving) that
    /// should not clobber an unapplied initial landing (`ShowFile`, `ShowFolder`,
    /// `KeepCapturePlace`).
    fn is_background_refresh(&self) -> bool {
        matches!(
            self,
            Self::KeepHunk { reveal: false } | Self::KeepFolderTop { .. }
        )
    }
}

/// The rows, action targets and fold caches computed for one layout request.
pub(super) struct BuiltLayout {
    layout: Arc<Layout>,
    hunk_rows: Vec<Range<usize>>,
    texts: HashMap<String, Arc<FullText>>,
    syntax: HashMap<String, Arc<FileSyntax>>,
    view: DiffView,
    diff_layout: DiffLayout,
    single_file: bool,
    pending: HashMap<UnitId, MarkVerdict>,
}

/// Outcome of a background selected-layout job on `Lane::Selected`.
pub(super) struct LaidOut {
    pub(super) id: u64,
    key: LayoutKey,
    built: Option<BuiltLayout>,
}

/// A layout job currently running on `Lane::Selected`.
struct InFlight {
    id: u64,
    target: LayoutTarget,
    shown: u64,
    key: LayoutKey,
    landing: LayoutLanding,
}

/// A finished layout waiting for `Model::publish` to verify its key and install it.
struct WaitingLayout {
    key: LayoutKey,
    built: BuiltLayout,
    landing: LayoutLanding,
}

/// A newer layout request queued while an earlier `Lane::Selected` job finishes.
struct DirtyLayout {
    target: LayoutTarget,
    shown: u64,
    wrap_room: Option<WrapRoom>,
    landing: LayoutLanding,
}

/// Owned inputs prepared on the UI thread and sent to `Lane::Selected`.
struct LayoutInput {
    laid: Laid,
    units: Vec<UnitId>,
    folds: Folds,
    presentation: Presentation,
    wrap_room: Option<WrapRoom>,
}

/// Tracks in-flight, queued and publication-ready selected-diff layouts.
#[derive(Default)]
pub(super) struct SelectedLayout {
    /// Monotonic sequence shared with the active job for early bailout when superseded.
    seq: Arc<AtomicU64>,
    in_flight: Option<InFlight>,
    waiting: Option<WaitingLayout>,
    dirty: Option<DirtyLayout>,
    /// The `(target, shown)` currently installed in `Model::rows`.
    installed: Option<(LayoutTarget, u64)>,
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
    /// Whether a background layout job is running or another request is queued behind it.
    pub(super) fn busy(&self) -> bool {
        self.in_flight.is_some() || self.dirty.is_some()
    }

    /// Whether a finished layout is staged for publication on the next frame.
    pub(super) fn has_waiting(&self) -> bool {
        self.waiting.is_some()
    }

    /// Whether any asynchronous layout is running, queued or waiting to publish.
    pub(super) fn has_active(&self) -> bool {
        self.in_flight.is_some() || self.waiting.is_some() || self.dirty.is_some()
    }

    /// Compares `room` against the wrap room of the most recent active layout request.
    pub(super) fn check_wrap_room(&self, room: Option<WrapRoom>) -> ActiveWrap {
        let active = if let Some(dirty) = &self.dirty {
            dirty.wrap_room
        } else if let Some(waiting) = &self.waiting {
            waiting.key.wrap_room
        } else if let Some(running) = &self.in_flight {
            running.key.wrap_room
        } else {
            return ActiveWrap::Idle;
        };
        if active == room {
            ActiveWrap::Matches
        } else {
            ActiveWrap::Differs
        }
    }

    /// Clears staged/queued requests and bumps the shared sequence so any in-flight job stops
    /// early.
    pub(super) fn reset(&mut self) {
        self.seq.fetch_add(1, Ordering::Relaxed);
        self.waiting = None;
        self.dirty = None;
        self.installed = None;
    }

    /// Replaces the `AfterShowFile` follow-up on the active `ShowFile` landing, if one is active.
    pub(super) fn set_after_show_file(&mut self, after: AfterShowFile) -> bool {
        let target = if let Some(dirty) = &mut self.dirty {
            &mut dirty.landing
        } else if let Some(waiting) = &mut self.waiting {
            &mut waiting.landing
        } else if let Some(running) = &mut self.in_flight {
            &mut running.landing
        } else {
            return false;
        };
        if let LayoutLanding::ShowFile { after: slot, .. } = target {
            *slot = after;
            true
        } else {
            false
        }
    }

    /// Overrides the landing of the active request (e.g., attaching `AfterApproval`,
    /// `SelectUnit`, `DataTop` or `StepPage` after `rebuild()`).
    pub(super) fn set_landing(&mut self, landing: LayoutLanding) -> bool {
        if let Some(dirty) = &mut self.dirty {
            dirty.landing = landing;
            return true;
        }
        if let Some(waiting) = &mut self.waiting {
            waiting.landing = landing;
            return true;
        }
        if let Some(running) = &mut self.in_flight {
            running.landing = landing;
            return true;
        }
        false
    }

    /// Marks the active `KeepInPlace` landing to also select the first data-view entry.
    pub(super) fn mark_select_first_entry(&mut self) {
        let mark = |landing: &mut LayoutLanding| {
            if let LayoutLanding::KeepInPlace(in_place) = landing {
                in_place.select_first_entry = true;
            }
        };
        if let Some(dirty) = &mut self.dirty {
            mark(&mut dirty.landing);
        } else if let Some(waiting) = &mut self.waiting {
            mark(&mut waiting.landing);
        } else if let Some(running) = &mut self.in_flight {
            mark(&mut running.landing);
        }
    }

    /// Returns a cloned pending initial landing if one already exists for `(target, shown)`.
    fn preserved_landing(&self, target: &LayoutTarget, shown: u64) -> Option<LayoutLanding> {
        if let Some(dirty) = &self.dirty
            && dirty.shown == shown
            && dirty.target == *target
        {
            return Some(dirty.landing.clone());
        }
        if let Some(waiting) = &self.waiting
            && waiting.key.shown == shown
            && waiting.key.target == *target
        {
            return Some(waiting.landing.clone());
        }
        if let Some(running) = &self.in_flight
            && running.shown == shown
            && running.target == *target
        {
            return Some(running.landing.clone());
        }
        None
    }
}

/// Runs the layout computation off the UI thread from owned inputs, returning `None` if a newer
/// request bumped `seq` past `id`.
#[tracing::instrument(skip_all, fields(units = input.units.len()))]
fn compute_layout(input: LayoutInput, seq: &AtomicU64, id: u64) -> Option<BuiltLayout> {
    let cancelled = || seq.load(Ordering::Relaxed) != id;
    if cancelled() {
        return None;
    }
    let view = input.laid.source()?;
    let layout = rows::build_until(&view, &input.units, &input.folds, &cancelled)?;
    if cancelled() {
        return None;
    }
    let mut layout = rows::present(layout, input.presentation);
    if cancelled() {
        return None;
    }
    rows::project(&mut layout, input.wrap_room);
    if cancelled() {
        return None;
    }
    let ranges = hunk_rows(&layout);
    Some(BuiltLayout {
        layout: Arc::new(layout),
        hunk_rows: ranges,
        texts: input.folds.texts,
        syntax: input.folds.syntax,
        view: input.folds.view,
        diff_layout: input.folds.layout,
        single_file: input.folds.single_file,
        pending: input.folds.pending,
    })
}

impl Model {
    /// Whether the selected view is waiting for its initial asynchronous layout to install
    /// (so `self.rows` is temporarily empty).
    pub(super) fn layout_pending_initial(&self) -> bool {
        self.rows.rows.is_empty() && self.selected_layout.has_active()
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

    /// Publishes a staged selected-diff layout if its full [`LayoutKey`] still matches the
    /// model's current state; drops stale layouts and re-queues if needed.
    pub(super) fn publish_selected_layout(&mut self) {
        if self.layout_waits() {
            return;
        }
        let Some(waiting) = self.selected_layout.waiting.take() else {
            return;
        };
        if self.current_layout_key().as_ref() == Some(&waiting.key) {
            self.install_selected_layout(
                waiting.key.target,
                waiting.key.shown,
                waiting.built,
                waiting.landing,
            );
            return;
        }
        // The request changed before publication; rebuild for the current state unless another
        // layout job is already running or queued.
        if !self.selected_layout.busy() {
            let landing = if self.same_target_and_shown(&waiting.key.target, waiting.key.shown)
                && self.rows.rows.is_empty()
            {
                waiting.landing
            } else {
                LayoutLanding::KeepHunk { reveal: false }
            };
            self.build_selected_with(landing);
        }
    }

    /// Lays out the selected file or folder diff with `landing`: synchronously for small views,
    /// or offloaded to `Lane::Selected` with owned inputs for large views.
    #[tracing::instrument(skip_all)]
    pub(super) fn build_selected_with(&mut self, mut landing: LayoutLanding) {
        self.follow_text();
        let Some(laid) = self.laid_out() else {
            self.clear_selected_rows();
            return;
        };
        let Some(view) = laid.source() else {
            return;
        };
        self.follow_comparison(&view);
        self.follow_data(&view);

        let Some(target) = self.resolve_layout_target(&view) else {
            self.clear_selected_rows();
            return;
        };
        let same_view = self
            .selected_layout
            .installed
            .as_ref()
            .is_some_and(|(installed, shown)| *installed == target && *shown == self.shown);
        if !same_view {
            if landing.is_background_refresh()
                && let Some(preserved) = self.selected_layout.preserved_landing(&target, self.shown)
            {
                landing = preserved;
            }
            self.rows = Arc::new(Layout::default());
            self.hunk_rows.clear();
            self.selected_layout.installed = None;
        }

        let key = self.layout_key_for(&view, &target);
        if !self.is_large_layout(&view, &target) {
            self.build_selected_sync(laid.clone(), &view, target, key.wrap_room, landing);
            return;
        }
        self.queue_selected_async(laid.clone(), &view, target, key, landing);
    }

    /// Resolves the current file or folder target, returning `None` when nothing can lay out now
    /// (no selection, missing folder, or a single file waiting for its head text).
    fn resolve_layout_target(&mut self, view: &rows::Source<'_>) -> Option<LayoutTarget> {
        let target = if let Some(path) = self.folder.as_ref().map(|folder| folder.path.clone()) {
            let files = self.folder_members(&path)?;
            if let Some(folder) = &mut self.folder {
                folder.files.clone_from(&files);
            }
            LayoutTarget::Folder(FolderPreview { path, files })
        } else {
            LayoutTarget::File(self.selected.clone()?)
        };
        if let LayoutTarget::File(path) = &target
            && self.file_waits_for_text(view, path)
        {
            return None;
        }
        Some(target)
    }

    /// Lays out a small file or folder synchronously and installs it immediately.
    fn build_selected_sync(
        &mut self,
        laid: Laid,
        view: &rows::Source<'_>,
        target: LayoutTarget,
        wrap_room: Option<WrapRoom>,
        landing: LayoutLanding,
    ) {
        self.selected_layout.seq.fetch_add(1, Ordering::Relaxed);
        self.selected_layout.waiting = None;
        self.selected_layout.dirty = None;
        let input = self.prepare_layout_input(laid, view, &target, wrap_room);
        let mut layout = rows::present(
            rows::build(view, &input.units, &input.folds),
            input.presentation,
        );
        rows::project(&mut layout, input.wrap_room);
        let ranges = hunk_rows(&layout);
        let built = BuiltLayout {
            layout: Arc::new(layout),
            hunk_rows: ranges,
            texts: input.folds.texts,
            syntax: input.folds.syntax,
            view: input.folds.view,
            diff_layout: input.folds.layout,
            single_file: input.folds.single_file,
            pending: input.folds.pending,
        };
        self.install_selected_layout(target, self.shown, built, landing);
    }

    /// Runs or coalesces an asynchronous layout job for a large file or folder on
    /// `Lane::Selected`.
    fn queue_selected_async(
        &mut self,
        laid: Laid,
        view: &rows::Source<'_>,
        target: LayoutTarget,
        key: LayoutKey,
        landing: LayoutLanding,
    ) {
        if let Some(waiting) = &mut self.selected_layout.waiting
            && waiting.key == key
        {
            if !landing.is_background_refresh() {
                waiting.landing = landing;
            }
            return;
        }
        if let Some(running) = &mut self.selected_layout.in_flight
            && running.key == key
            && self.selected_layout.dirty.is_none()
        {
            if !landing.is_background_refresh() {
                running.landing = landing;
            }
            return;
        }

        self.selected_layout.waiting = None;
        let next_id = self.selected_layout.seq.fetch_add(1, Ordering::Relaxed) + 1;
        if self.selected_layout.in_flight.is_some() {
            self.selected_layout.dirty = Some(DirtyLayout {
                target,
                shown: self.shown,
                wrap_room: key.wrap_room,
                landing,
            });
            return;
        }

        let input = self.prepare_layout_input(laid, view, &target, key.wrap_room);
        let seq = Arc::clone(&self.selected_layout.seq);
        let job_key = key.clone();
        self.selected_layout.in_flight = Some(InFlight {
            id: next_id,
            target,
            shown: self.shown,
            key,
            landing,
        });
        self.spawn(
            Lane::Selected,
            Subject::Always(Because::Layout),
            move || {
                let built = compute_layout(input, &seq, next_id);
                Outcome::LaidOut(Box::new(LaidOut {
                    id: next_id,
                    key: job_key,
                    built,
                }))
            },
        );
    }

    /// Takes in the result of a background selected-layout job: stages it for publication when
    /// its full [`LayoutKey`] still matches, or drops it and starts any queued request.
    pub(super) fn laid_out_selected(&mut self, laid_out: LaidOut) {
        let LaidOut { id, key, built } = laid_out;
        let finished = self
            .selected_layout
            .in_flight
            .take_if(|running| running.id == id);
        let dirty = self.selected_layout.dirty.take();

        if let (Some(built), Some(finished)) = (built, finished)
            && dirty.is_none()
            && self.current_layout_key().as_ref() == Some(&key)
        {
            self.selected_layout.waiting = Some(WaitingLayout {
                key,
                built,
                landing: finished.landing,
            });
            return;
        }

        if let Some(dirty) = dirty {
            let landing = if self.same_target_and_shown(&dirty.target, dirty.shown) {
                dirty.landing
            } else {
                LayoutLanding::KeepHunk { reveal: false }
            };
            self.build_selected_with(landing);
        }
    }

    /// Whether `target` and `shown` still match the model's current target and snapshot
    /// generation.
    fn same_target_and_shown(&self, target: &LayoutTarget, shown: u64) -> bool {
        if self.shown != shown {
            return false;
        }
        match (target, &self.folder, &self.selected) {
            (LayoutTarget::Folder(expected), Some(current), _) => expected == current,
            (LayoutTarget::File(expected), None, Some(current)) => expected == current,
            _ => false,
        }
    }

    /// Clears the diff's rows and cancels any active background layout request.
    fn clear_selected_rows(&mut self) {
        self.selected_layout.reset();
        self.rows = Arc::new(Layout::default());
        self.hunk_rows.clear();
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

    /// Computes the model's current [`LayoutKey`], or `None` when nothing can lay out now.
    pub(super) fn current_layout_key(&self) -> Option<LayoutKey> {
        let laid = self.laid_out()?;
        let view = laid.source()?;
        let target = if let Some(folder) = &self.folder {
            let files = self.folder_members(&folder.path)?;
            LayoutTarget::Folder(FolderPreview {
                path: folder.path.clone(),
                files,
            })
        } else {
            let path = self.selected.as_ref()?;
            if self.file_waits_for_text(&view, path) {
                return None;
            }
            LayoutTarget::File(path.clone())
        };
        Some(self.layout_key_for(&view, &target))
    }

    /// Builds the full [`LayoutKey`] for `target` against `view` and the model's current state.
    fn layout_key_for(&self, view: &rows::Source<'_>, target: &LayoutTarget) -> LayoutKey {
        let (presentation, pdf, data, wrap_room, texts_loaded, syntax_loaded) = match target {
            LayoutTarget::File(path) => {
                let units = view.units_of_file(path);
                let file = units.first().and_then(|&unit| view.file(unit).ok());
                let text_loaded = file
                    .and_then(|file| file.new.as_ref())
                    .is_some_and(|side| self.blobs.texts.contains_key(&side.oid));
                let syntax = file.map_or(
                    SyntaxPresence {
                        head: false,
                        base: false,
                        reviewed: 0,
                        sources: 0,
                    },
                    |file| self.syntax_presence(view, file),
                );
                let pdf = self.pdf_rows(path);
                let data = self.data.layout_key(path);
                let wrap_room =
                    self.wrap_room_for(data.as_ref().is_some_and(DataLayoutKey::is_entries));
                (
                    self.presented,
                    pdf,
                    data,
                    wrap_room,
                    vec![text_loaded],
                    vec![syntax],
                )
            }
            LayoutTarget::Folder(folder) => {
                let presentation = Presentation {
                    view: DiffView::Hunks,
                    ..self.presented
                };
                let wrap_room = self.wrap_room_for(false);
                let mut by_path: HashMap<&str, &review_core::analysis::FileChange> = HashMap::new();
                if !folder.files.is_empty() {
                    let wanted: HashSet<&str> = folder.files.iter().map(String::as_str).collect();
                    for file in &view.analysis().files {
                        let shown = file.display_path();
                        if wanted.contains(shown) {
                            by_path.insert(shown, file);
                        }
                    }
                }
                let mut texts_loaded = Vec::with_capacity(folder.files.len());
                let mut syntax_loaded = Vec::with_capacity(folder.files.len());
                for path in &folder.files {
                    if let Some(file) = by_path.get(path.as_str()) {
                        texts_loaded.push(
                            file.new
                                .as_ref()
                                .is_some_and(|side| self.blobs.texts.contains_key(&side.oid)),
                        );
                        syntax_loaded.push(self.syntax_presence(view, file));
                    } else {
                        texts_loaded.push(false);
                        syntax_loaded.push(SyntaxPresence {
                            head: false,
                            base: false,
                            reviewed: 0,
                            sources: 0,
                        });
                    }
                }
                (
                    presentation,
                    None,
                    None,
                    wrap_room,
                    texts_loaded,
                    syntax_loaded,
                )
            }
        };

        LayoutKey {
            target: target.clone(),
            shown: self.shown,
            version: self.version,
            revision: self.snapshot.as_ref().map(|snapshot| snapshot.revision),
            policy: self.policy(),
            presentation,
            wrap_room,
            context: self.folds.context,
            approved: self.folds.approved,
            gaps: self.folds.gaps.clone(),
            files: self.folds.files.clone(),
            units: self.folds.units.clone(),
            opened: self.folds.opened.clone(),
            expanded: self.folds.expanded.clone(),
            pending: self.pending.clone(),
            texts_loaded,
            syntax_loaded,
            pdf,
            data,
        }
    }

    /// Cheaply fingerprints which syntax highlights of `file` are loaded in `self.blobs`.
    fn syntax_presence(
        &self,
        view: &rows::Source<'_>,
        file: &review_core::analysis::FileChange,
    ) -> SyntaxPresence {
        let head = file
            .new
            .as_ref()
            .and_then(|side| self.blobs.side_syntax(side))
            .is_some();
        let base = file
            .old
            .as_ref()
            .and_then(|side| self.blobs.side_syntax(side))
            .is_some();
        let reviewed = reviewed_heads(view, file)
            .into_iter()
            .filter(|head| self.blobs.syntax_of(head).is_some())
            .count();
        let sources = if view.analysis().moves.is_empty() {
            0
        } else {
            move_sources(view, file)
                .into_iter()
                .filter(|source| self.blobs.syntax_of(source).is_some())
                .count()
        };
        SyntaxPresence {
            head,
            base,
            reviewed,
            sources,
        }
    }

    /// Estimates whether laying out `target` is large enough to offload to `Lane::Selected`.
    fn is_large_layout(&self, view: &rows::Source<'_>, target: &LayoutTarget) -> bool {
        let unit_lines = |units: &[UnitId]| -> usize {
            units
                .iter()
                .filter_map(|&unit| view.unit(unit).ok())
                .filter_map(|record| record.chunk())
                .map(|chunk| chunk.old.len + chunk.new.len + self.folds.context * 2)
                .sum()
        };
        match target {
            LayoutTarget::File(path) => {
                let units = view.units_of_file(path);
                let mut lines = unit_lines(&units);
                if self.presented.view == DiffView::File
                    && let Some(file) = units.first().and_then(|&unit| view.file(unit).ok())
                    && let Some(text) = file
                        .new
                        .as_ref()
                        .and_then(|side| self.blobs.texts.get(&side.oid))
                {
                    lines = lines.max(text.lines.len());
                }
                if lines >= ASYNC_LAYOUT_LINES {
                    return true;
                }
                if let Some(data) = self.data_view(view, path)
                    && let rows::DataShows::Entries { entries, .. } = data.shows
                    && entries.len() >= ASYNC_LAYOUT_LINES
                {
                    return true;
                }
                false
            }
            LayoutTarget::Folder(folder) => {
                if folder.files.len() >= ASYNC_LAYOUT_FILES {
                    return true;
                }
                let mut lines = 0;
                for path in &folder.files {
                    lines += unit_lines(&view.units_of_file(path));
                    if lines >= ASYNC_LAYOUT_LINES {
                        return true;
                    }
                }
                false
            }
        }
    }

    /// Snapshots owned inputs (`Laid`, unit IDs, `Folds`, `Presentation`, `WrapRoom`) for either
    /// synchronous or background layout computation.
    fn prepare_layout_input(
        &self,
        laid: Laid,
        view: &rows::Source<'_>,
        target: &LayoutTarget,
        wrap_room: Option<WrapRoom>,
    ) -> LayoutInput {
        let mut folds = Folds {
            context: self.folds.context,
            texts: HashMap::new(),
            gaps: self.folds.gaps.clone(),
            files: self.folds.files.clone(),
            units: self.folds.units.clone(),
            opened: self.folds.opened.clone(),
            approved: self.folds.approved,
            view: self.presented.view,
            layout: self.presented.layout,
            single_file: true,
            pending: self.pending.clone(),
            expanded: self.folds.expanded.clone(),
            syntax: HashMap::new(),
            pdf: None,
            data: None,
        };
        match target {
            LayoutTarget::File(path) => {
                let units = view.units_of_file(path);
                let file = units.first().and_then(|&unit| view.file(unit).ok());
                if let Some(file) = file {
                    if let Some(text) = file
                        .new
                        .as_ref()
                        .and_then(|side| self.blobs.texts.get(&side.oid))
                    {
                        folds.texts.insert(path.clone(), Arc::clone(text));
                    }
                    let syntax = self.blobs.file_syntax(view, file);
                    folds.syntax.insert(path.clone(), Arc::new(syntax));
                }
                folds.pdf = self.pdf_rows(path);
                folds.data = self.data_view(view, path);
                LayoutInput {
                    laid,
                    units,
                    folds,
                    presentation: self.presented,
                    wrap_room,
                }
            }
            LayoutTarget::Folder(folder) => {
                folds.view = DiffView::Hunks;
                let wanted: HashSet<&str> = folder.files.iter().map(String::as_str).collect();
                let mut by_file: HashMap<&str, Vec<UnitId>> = HashMap::new();
                for file in &view.analysis().files {
                    let shown = file.display_path();
                    let Some(&shown) = wanted.get(shown) else {
                        continue;
                    };
                    by_file
                        .entry(shown)
                        .or_default()
                        .extend(file.units.iter().map(|&index| view.id(index)));
                    if let Some(text) = file
                        .new
                        .as_ref()
                        .and_then(|side| self.blobs.texts.get(&side.oid))
                    {
                        folds.texts.insert(shown.to_owned(), Arc::clone(text));
                    }
                    let syntax = self.blobs.file_syntax(view, file);
                    folds.syntax.insert(shown.to_owned(), Arc::new(syntax));
                }
                folds.single_file = by_file.len() == 1;
                let units: Vec<UnitId> = folder
                    .files
                    .iter()
                    .filter_map(|path| by_file.remove(path.as_str()))
                    .flatten()
                    .collect();
                LayoutInput {
                    laid,
                    units,
                    folds,
                    presentation: Presentation {
                        view: DiffView::Hunks,
                        ..self.presented
                    },
                    wrap_room,
                }
            }
        }
    }

    /// Installs `built`'s rows, action targets and fold caches together, then applies `landing`.
    fn install_selected_layout(
        &mut self,
        target: LayoutTarget,
        shown: u64,
        built: BuiltLayout,
        landing: LayoutLanding,
    ) {
        let selected_hunk = self.rows.hunks.get(self.hunk).cloned();
        self.rows = built.layout;
        self.hunk_rows = built.hunk_rows;
        self.folds.texts = built.texts;
        self.folds.syntax = built.syntax;
        self.folds.view = built.view;
        self.folds.layout = built.diff_layout;
        self.folds.single_file = built.single_file;
        self.folds.pending = built.pending;
        self.selected_layout.installed = Some((target, shown));

        if let Some(found) = selected_hunk.and_then(|hunk| self.rows.hunk_like(&hunk)) {
            self.hunk = found;
        }
        self.hunk = self.hunk.min(self.hunk_rows.len().saturating_sub(1));
        self.remark_buffer();
        self.refresh_find(Mode::Diff);
        self.apply_landing(landing);
        self.land_opening();
    }

    /// Positions hunk selection, scroll offset and buffer cursor according to `landing` after
    /// rows and action targets have been installed.
    fn apply_landing(&mut self, landing: LayoutLanding) {
        match landing {
            LayoutLanding::KeepHunk { reveal } => {
                if reveal {
                    self.reveal_hunk();
                }
            }
            LayoutLanding::ShowFile { place, after } => {
                self.apply_show_file_landing(place.as_ref(), after);
            }
            LayoutLanding::ShowFolder => {
                self.hunk = 0;
                self.diff_scroll.stop();
                self.diff_scroll.jump(0.0);
                self.text.reset();
                self.unified_text.reset();
            }
            LayoutLanding::KeepFolderTop { old, top, key } => {
                if let Some(row) = key.and_then(|key| key.find(&self.rows)) {
                    let top = DiffAnchor {
                        top: Anchor { row, ..top },
                        start: same_start(&old, top.row, &self.rows, row),
                    };
                    self.diff_scroll.jump(diff_offset(&self.rows, top));
                }
            }
            LayoutLanding::KeepInPlace(in_place) => {
                self.apply_in_place_landing(&in_place);
            }
            LayoutLanding::KeepCapturePlace(capture) => {
                self.apply_capture_landing(*capture);
            }
            LayoutLanding::Transition {
                before,
                diff,
                remapped,
            } => {
                self.apply_transition_landing(&before, diff, remapped);
            }
            LayoutLanding::FollowWrap { place } => {
                self.diff_scroll.stop();
                let viewport = self.grid().viewports.diff;
                self.diff_scroll.jump(frame::clamp(
                    diff_offset(&self.rows, place),
                    self.scroll_rows(List::Diff),
                    viewport,
                ));
            }
            LayoutLanding::AfterApproval { after } => {
                self.after_approval(&after);
            }
            LayoutLanding::SelectUnit(unit) => {
                if self.mode == Mode::Diff
                    && let Some(first) = self.rows.hunk_of(unit, None)
                {
                    self.select_hunk(first);
                }
            }
            LayoutLanding::DataTop { reveal } => {
                if self.shows_data() {
                    self.diff_scroll.stop();
                    self.diff_scroll.jump(0.0);
                    if reveal {
                        self.reveal_entry();
                    }
                }
            }
            LayoutLanding::ShowTextAt { unit, line } => {
                if let Some(hunk) = self.rows.hunk_of(unit, line) {
                    self.select_hunk_at_once(hunk);
                }
            }
            LayoutLanding::StepPage => {
                self.diff_scroll.stop();
                self.diff_scroll.jump(0.0);
            }
        }
    }

    /// Applies `LayoutLanding::KeepInPlace` after rows install.
    fn apply_in_place_landing(&mut self, in_place: &InPlaceLanding) {
        let InPlaceLanding {
            target,
            selected,
            top,
            top_at,
            key,
            select_first_entry,
        } = in_place;
        let same = selected
            .as_ref()
            .filter(|(_, hunk)| self.rows.hunks.get(self.hunk) == Some(hunk));
        let offset = match same {
            Some(&(start, _)) => self
                .hunk_rows
                .get(self.hunk)
                .map(|rows| *target + scroll::rows(rows.start) - scroll::rows(start)),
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

    /// Applies `LayoutLanding::KeepCapturePlace` after a live capture's rows install.
    fn apply_capture_landing(&mut self, capture: CaptureLanding) {
        let CaptureLanding {
            carried_hunk,
            hunk_line,
            top,
            anchor,
            buffer,
            had_hunk,
        } = capture;
        let followed = carried_hunk
            .as_ref()
            .and_then(|hunk| self.rows.hunk_like(hunk));
        self.hunk = followed.unwrap_or_else(|| self.nearest_hunk(hunk_line));
        let top_anchor = top
            .and_then(|(key, unit)| key.find_moved(unit, &self.rows))
            .map_or(anchor, |row| Anchor { row, ..anchor });
        let viewport = self.grid().viewports.diff;
        self.diff_scroll.stop();
        self.diff_scroll.jump(frame::clamp(
            diff_offset(&self.rows, DiffAnchor::line(top_anchor)),
            self.scroll_rows(List::Diff),
            viewport,
        ));
        if let Some(cursor) = buffer {
            self.enter_buffer();
            if let Some(start) = self.buffer.as_ref().map(|buffer| buffer.cursor) {
                self.set_buffer_cursor(cursor.row, cursor.col);
                if had_hunk && self.buffer_hunk() != Some(self.hunk) {
                    self.set_buffer_cursor(start.row, start.col);
                }
            }
            if self.mode == Mode::Buffer && self.buffer.is_none() {
                self.enter_mode(Mode::Diff);
            }
        }
    }

    /// Applies `LayoutLanding::Transition` after rows install.
    fn apply_transition_landing(&mut self, before: &Layout, diff: Anchor, remapped: bool) {
        let top = before.row_on_screen(diff.row);
        let source = match top.map(|row| RowKey::of(before, row)) {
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

    /// Applies `LayoutLanding::ShowFile` after a file's rows and action targets are installed.
    fn apply_show_file_landing(&mut self, place: Option<&Place>, after: AfterShowFile) {
        self.hunk = 0;
        if self.shows_data() {
            self.diff_scroll.stop();
            self.diff_scroll.jump(0.0);
        } else {
            if let Some(hunk) = place.and_then(|place| self.rows.hunk_like(place.hunk.as_ref()?)) {
                self.hunk = hunk;
            }
            if place.is_none() {
                self.select_first_open_hunk();
            }
            self.diff_scroll.stop();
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
            let offset = match place {
                Some(_) => diff_offset(&self.rows, DiffAnchor::line(top)),
                None => self.hunk_landing().unwrap_or(0.0),
            };
            self.diff_scroll.jump(offset);
            self.text.reset();
            self.unified_text.reset();
        }

        match after {
            AfterShowFile::Default => {}
            AfterShowFile::SelectHunkAtOnce(hunk) => {
                self.select_hunk_at_once(hunk);
            }
            AfterShowFile::SelectOpenHunk { forward } => {
                let hunk = if forward {
                    self.open_hunk_after(None)
                } else {
                    self.open_hunk_before(usize::MAX)
                };
                self.select_hunk_at_once(hunk.unwrap_or(0));
            }
            AfterShowFile::FollowUnit(unit) => {
                if let Some(hunk) = self.rows.hunk_of(unit, None) {
                    self.select_hunk(hunk);
                }
            }
            AfterShowFile::OpenChanged { path, line, column } => {
                self.open_changed_after_layout(&path, line, column);
            }
        }
    }
}
