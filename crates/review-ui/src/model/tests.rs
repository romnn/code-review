//! The model on a fake synchronous host, for the races between input and background work that
//! scripted QA cannot pin: jobs run inline only when a test runs them, in the order it picks,
//! and timers fire only by hand.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use indoc::{formatdoc, indoc};
use review_core::demo::{DemoPaths, DemoRequest, fixture_dir, prepare};
use review_core::tree::NodeKind;
use review_core::{MarkVerdict, Review, ReviewInfo, RevisionNumber};

use super::buffer::{Definition, Lookup, Marker};
use super::effects::{Completion, Job, Outcome, Subject};
use super::loading::Progress;
use super::picker::{Found, PreviewText, Unchanged};
use super::*;
use crate::config::{DiffLayout, HunkPosition};
use crate::frame::{Chrome, CodeWidths, Geometry, Heights, List, Scale, Sizes, Wheel};
use crate::look::{Appearance, Look};
use crate::paint::code::{ClipMark, Clips};
use crate::paint::display;
use crate::rows::Presentation;
use crate::scroll;
use crate::testing::review_of;
use crate::text::{Column, Pane, SelectedText, TextPos, Value};

/// The code cells a line has room for in the fixed window, across the diff and in the buffer.
const CODE_ROOM: f64 = 40.0;

/// The sizes of the fixed window, in cells whatever the code size, with nothing beside a row's
/// code: no frame bar, gutter or sign, and no room after a buffer's line numbers.
fn cells() -> Sizes {
    Sizes {
        row_height: 1.0,
        code_cell: 1.0,
        text_cell: 1.0,
        frame: 0.0,
        divider: 0.0,
        gutter: 0.0,
        sign: 0.0,
        marker: 0.0,
        number_room: 0.0,
        half_slack: 0.0,
        note_spacing: 0.0,
        page_context: 2.0,
        chrome: Chrome::default(),
        panel_row_height: 1.0,
    }
}

/// A window whose lists each show forty rows (the picker twenty, the settings list thirty),
/// whose lines have room for forty cells of code, and whose diff pane leaves each half of a
/// side-by-side diff a hundred.
pub(super) fn fixed_window() -> Geometry {
    Geometry {
        laid_out: settings().code_size,
        diff_width: 200.0,
        diff_list: 40.0,
        diff_half: 100.0,
        drawn_code: CodeWidths::default(),
        // Room for forty cells after the four digits of a short file's line numbers.
        buffer_list: 44.0,
        heights: Heights {
            diff: Some(40.0),
            buffer: Some(40.0),
            tree: Some(40.0),
            picker: Some(20.0),
            settings: Some(30.0),
        },
    }
}

/// A host that runs nothing by itself: the effects of every update wait here until the test
/// runs a job or fires a timer.
pub(super) struct Host {
    driver: Driver,
    /// The review the window opened, as another window would hold it.
    review: Review,
    jobs: VecDeque<Job>,
    timers: Vec<Completion>,
    /// The minute clock's ticks, and a live review's periodic captures, which keep themselves
    /// going, so only a test fires them.
    clocks: Vec<Completion>,
    /// Jobs that wait for something outside the app, which only a test runs.
    waits: Vec<Job>,
    /// What the model copied to the clipboard.
    copied: Vec<String>,
    /// What the model put in the primary selection.
    primary: Vec<String>,
    /// How the model asked the front end to scroll its sheets.
    sheet_steps: Vec<SheetStep>,
    /// How many times the model asked the front end to quit.
    quits: usize,
    /// The diagnostics the model logged.
    logged: Vec<String>,
    /// The window titles the model asked for, in order.
    titles: Vec<String>,
    /// What the clock reads for the loading states: it stands still until a test fires a
    /// loading state's timer, which moves it on to that timer's deadline.
    now: Instant,
}

impl Host {
    /// The window over `review`, opened and settled: the review read, its texts and highlights
    /// in, and every save done.
    fn open(review: Review) -> Self {
        Self::open_with(review, settings())
    }

    /// The window over `review` with `settings`, opened and settled.
    pub(super) fn open_with(review: Review, settings: Settings) -> Self {
        Self::open_loaded(loaded(review), settings)
    }

    /// The window over the review `loaded` opens, with `settings`, opened and settled.
    fn open_loaded(loaded: Loaded, settings: Settings) -> Self {
        let mut host = Self::opening(loaded, settings);
        host.settle();
        assert!(
            matches!(host.model().phase, Phase::Ready),
            "the review opens"
        );
        host
    }

    /// The window over the review `loaded` opens, with `settings`, whose opening job waits to
    /// run.
    fn opening(loaded: Loaded, settings: Settings) -> Self {
        let mut host = Self {
            driver: Driver::new(Model::new(settings, Scale::fixed(cells()), fixed_window())),
            review: loaded.review.clone(),
            jobs: VecDeque::new(),
            timers: Vec::new(),
            clocks: Vec::new(),
            waits: Vec::new(),
            copied: Vec::new(),
            primary: Vec::new(),
            sheet_steps: Vec::new(),
            quits: 0,
            logged: Vec::new(),
            titles: Vec::new(),
            now: Instant::now(),
        };
        let opener: Opener = Box::new(move || Ok(loaded));
        host.update(|model| model.open(opener));
        host
    }

    pub(super) fn model(&self) -> &Model {
        self.driver.model()
    }

    /// Changes the model as a front end does, keeping the effects for the test to run.
    pub(super) fn update<R>(&mut self, change: impl FnOnce(&mut Model) -> R) -> R {
        self.try_update(change)
            .expect("the model takes no change once the app closes")
    }

    /// Changes the model as a front end does, unless the app closes, and keeps the effects for
    /// the test to run; returns what `change` returned, if it ran.
    fn try_update<R>(&mut self, change: impl FnOnce(&mut Model) -> R) -> Option<R> {
        let Updated { value, effects } = self.driver.update_at(self.now, change);
        self.keep(effects);
        value
    }

    /// Keeps `effects` for the test to run.
    fn keep(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Spawn(job) if job.waits => self.waits.push(job),
                Effect::Spawn(job) => self.jobs.push_back(job),
                // The minute clock and the periodic capture keep themselves going, so they
                // wait apart from the timers that settle.
                Effect::After(_, completion)
                    if matches!(
                        *completion.outcome,
                        Outcome::Tick(
                            super::sync::Tick::Minute
                                | super::sync::Tick::Reconcile
                                | super::sync::Tick::PullRequest
                                | super::sync::Tick::Guard
                                | super::sync::Tick::RetryOpening(_)
                        )
                    ) =>
                {
                    self.clocks.push(completion);
                }
                Effect::After(_, completion) => self.timers.push(completion),
                Effect::Copy(text) => self.copied.push(text),
                Effect::CopyPrimary(text) => self.primary.push(text),
                Effect::ScrollSheet(step) => self.sheet_steps.push(step),
                Effect::Quit => self.quits += 1,
                Effect::Title(title) => self.titles.push(title),
                Effect::Fullscreen => {}
                Effect::Log(message) => self.logged.push(message),
            }
        }
    }

    pub(super) fn dispatch(&mut self, action: Action) {
        self.try_update(|model| model.dispatch(action));
    }

    /// Draws after the scroll settles, keeping the geometry of the previous frame.
    pub(super) fn review_frame(&mut self) {
        self.try_update(|model| {
            layout_frame(model, *model.geometry(), Instant::now() + scroll::DURATION);
        });
    }

    /// Delivers a key bound to `action` as a front end does, `held` saying whether it repeats.
    fn key(&mut self, action: Action, held: bool) {
        self.try_update(|model| model.key(action, held));
    }

    /// Runs the oldest waiting job and returns its completion, not yet applied.
    fn run_job(&mut self) -> Completion {
        let job = self.jobs.pop_front().expect("a job waits");
        job.run()
    }

    /// Runs the newest waiting job and returns its completion, not yet applied.
    fn run_newest_job(&mut self) -> Completion {
        let job = self.jobs.pop_back().expect("a job waits");
        job.run()
    }

    /// Hands a job's completion to the model on the UI thread, as the front end does when the
    /// job ends.
    fn complete(&mut self, completion: Completion) {
        let effects = self.driver.complete_at(self.now, completion);
        self.keep(effects);
    }

    /// Fires the `index`th waiting timer; a loading state's moves the clock on to its deadline.
    fn fire(&mut self, index: usize) {
        let completion = self.timers.remove(index);
        if let Outcome::Tick(super::sync::Tick::Loading(at)) = *completion.outcome {
            self.now = self.now.max(at);
        }
        self.complete(completion);
    }

    /// Runs every job and fires every timer, and what they start in turn, drawing a frame,
    /// which shows the opened review or a capture that waits for one, whenever none is left,
    /// until none waits.
    pub(super) fn settle(&mut self) {
        self.settle_frames(Self::draw);
    }

    fn settle_frames(&mut self, draw: fn(&mut Self)) {
        loop {
            if let Some(job) = self.jobs.pop_front() {
                let completion = job.run();
                self.complete(completion);
            } else if !self.timers.is_empty() {
                self.fire(0);
            } else if self.model().publishes() {
                draw(self);
            } else {
                break;
            }
        }
    }

    /// The deadline the loading states' next timer wakes the model at, if one waits.
    fn loading_deadline(&self) -> Option<Instant> {
        self.timers
            .iter()
            .filter_map(|timer| match *timer.outcome {
                Outcome::Tick(super::sync::Tick::Loading(at)) => Some(at),
                _ => None,
            })
            .min()
    }

    /// Lets the time pass to the loading states' next deadline, firing that one timer, and
    /// returns the deadline.
    fn pass_loading(&mut self) -> Instant {
        let next = self.loading_deadline().expect("a loading state waits");
        self.pass_loading_to(next);
        next
    }

    /// Lets the time pass to the loading states' deadline `at`, firing its timer alone.
    fn pass_loading_to(&mut self, at: Instant) {
        let index = self
            .timers
            .iter()
            .position(|timer| {
                matches!(*timer.outcome, Outcome::Tick(super::sync::Tick::Loading(due)) if due == at)
            })
            .expect("a timer waits for that deadline");
        self.fire(index);
    }

    /// Does what drawing a frame does to the model: shows the opened review or the capture that
    /// waits for it.
    fn draw(&mut self) {
        self.prepare_frame();
        self.try_update(present_at_scroll_offset);
    }

    fn present_current(&mut self) {
        self.try_update(present_at_scroll_offset);
    }

    fn prepare_frame(&mut self) {
        self.try_update(Model::publish);
    }
}

/// `review` with its history, as an opener hands it over.
fn loaded(review: Review) -> Loaded {
    let history = review.history().unwrap();
    Loaded {
        review,
        initial: super::InitialReview::Verified(history),
        unrecorded: None,
    }
}

/// Draws a frame at the test geometry and reports the screen rows it showed.
pub(super) fn layout_frame(model: &mut Model, geometry: Geometry, now: Instant) -> bool {
    let running = model.layout(geometry, now);
    present_at_scroll_offset(model);
    running
}

/// The screen rows of the diff that a front end draws now.
fn drawn_rows(model: &Model) -> std::ops::Range<usize> {
    let offset = model.diff_scroll.offset();
    let height = model.grid().viewports.of(List::Diff).unwrap_or_default();
    let first = scroll::whole_rows(offset);
    let end = match model.settings.front_end {
        FrontEnd::Terminal => first + scroll::whole_rows(height),
        FrontEnd::Window => scroll::whole_rows((offset + height).ceil()),
    }
    .min(model.rows.screen_len());
    if model.list_shown(List::Diff) {
        first.min(end)..end
    } else {
        0..0
    }
}

/// Whether a front end draws any of hunk `hunk`'s rows now.
fn hunk_drawn(model: &Model, hunk: usize) -> bool {
    let (rows, drawn) = (&model.hunk_rows[hunk], drawn_rows(model));
    !rows.is_empty() && !drawn.is_empty() && rows.start < drawn.end && rows.end > drawn.start
}

fn present_at_scroll_offset(model: &mut Model) {
    let buffer = scroll::whole_rows(model.buffer_scroll.offset());
    let height = scroll::whole_rows(model.grid().viewports.of(List::Buffer).unwrap_or_default());
    let picker = model.list_scroll(List::Picker).map_or(0..0, |list| {
        let height = model.grid().viewports.of(List::Picker).unwrap_or_default();
        let first = scroll::whole_rows(list.offset());
        first..first + scroll::whole_rows(height)
    });
    model.present(model.frame_targets(&super::FrameCoverage {
        buffer: buffer..buffer + height,
        picker,
        said: model.said_count(),
    }));
}

/// The configuration's defaults, with no configuration file.
pub(super) fn settings() -> Settings {
    let config = crate::config::Config::default();
    let (themes, _) = crate::theme::all(None);
    let theme = themes
        .iter()
        .find(|theme| theme.name == crate::theme::DEFAULT)
        .cloned()
        .unwrap();
    let styles = crate::look::styles(&BTreeMap::new());
    let style = crate::look::find_style(&styles, crate::look::DEFAULT_STYLE).unwrap();
    let (keymap, _) = keymap::keymap(&BTreeMap::new());
    Settings {
        config_path: None,
        code_size: 17.0,
        context: config.context,
        shorten_chains: config.shorten_chains,
        mouse: crate::config::Mouse::default(),
        approved: config.approved,
        policy: config.policy,
        language_servers: true,
        live: config.live,
        removed: None,
        added: None,
        appearance: Appearance {
            applied: Look {
                theme: Arc::new(theme),
                style,
                density: config.density,
                layout: config.diff_layout,
                // These scenarios were written for hunks apart; the whole file's have their own.
                view: crate::config::DiffView::Hunks,
                hunk_position: config.hunk_position,
                cross_files: config.cross_files,
                soft_unselected: config.soft_unselected,
                token_emphasis: config.token_emphasis,
                strikethrough: config.strikethrough,
                wrap: config.wrap,
            },
            preview: None,
        },
        themes,
        styles,
        layout: PaneLayout {
            sidebar: config.layout.sidebar,
            comparison: config.layout.comparison,
            sidebar_visible: config.layout.sidebar_visible,
        },
        keymap,
        front_end: FrontEnd::Window,
        problems: Vec::new(),
    }
}

/// The defaults, with every unit needing a mark: for scenarios built on the demo's
/// formatting-only hunks still needing review.
fn marks_only() -> Settings {
    Settings {
        policy: review_core::ReviewPolicy::MARKS_ONLY,
        ..settings()
    }
}

/// The demo review, fresh, under `dir`.
fn demo(dir: &Path) -> Review {
    prepare(&DemoPaths::under(dir), &fixture_dir(), DemoRequest::Fresh).unwrap()
}

/// The positions in the visible tree of three files in a row.
fn three_files(model: &Model) -> [usize; 3] {
    let visible = model.visible_tree();
    let is_file = |position: usize| {
        visible
            .get(position)
            .and_then(|&index| model.tree.get(index))
            .is_some_and(|node| node.kind == NodeKind::File)
    };
    let first = (0..visible.len())
        .find(|&position| (position..position + 3).all(is_file))
        .expect("the demo's tree has three files in a row");
    [first, first + 1, first + 2]
}

/// The path of the node at `position` of the visible tree.
fn path_at(model: &Model, position: usize) -> String {
    let index = model.visible_tree()[position];
    model.tree[index].path.clone()
}

/// A held key shows each file's diff the moment the cursor lands on it, with nothing left to
/// wait for: the rows are always those of the file under the cursor.
#[test]
fn a_held_key_shows_each_file_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let [start, first, second] = three_files(host.model());
    let start_path = path_at(host.model(), start);
    host.update(|model| model.show_file(&start_path));
    for position in [first, second] {
        host.dispatch(Action::TreeDown);
        let path = path_at(host.model(), position);
        assert_eq!(host.model().selected.as_deref(), Some(path.as_str()));
        assert_eq!(host.model().rows.files[0].path, path);
        assert_ne!(
            host.model().rows.row_count(),
            0,
            "the diff is built at once"
        );
    }
    assert!(
        host.timers.is_empty(),
        "nothing waits for the cursor to rest"
    );
}

/// Moving quickly to the files around one and back returns to the hunk and the row left in it,
/// and a mark made right away lands on the hunk that shows.
#[test]
fn a_quick_round_trip_returns_to_the_place_left_and_marks_what_shows() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let engine = "src/engine.rs";
    host.update(|model| model.show_file(engine));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    // It opens at its last hunk, the first that needs the reviewer; a step back and forth
    // stays within it.
    host.present_current();
    host.dispatch(Action::PreviousHunk);
    host.present_current();
    host.dispatch(Action::NextHunk);
    lay_out(&mut host);
    let hunk = host.model().hunk().unwrap();
    assert!(hunk > 0, "the engine has hunks to move through");
    let units = host.model().hunk_units();
    let top = host.model().diff_scroll.target();

    // B → C → B → A → B, faster than any rest.
    host.present_current();
    host.dispatch(Action::FocusTree);
    host.present_current();
    let there_and_back = [
        Action::TreeDown,
        Action::TreeUp,
        Action::TreeUp,
        Action::TreeDown,
    ];
    for action in there_and_back {
        host.dispatch(action);
        lay_out(&mut host);
    }
    let model = host.model();
    assert_eq!(model.selected.as_deref(), Some(engine));
    assert_eq!(model.rows.files[0].path, engine);
    assert_eq!(model.hunk().unwrap(), hunk);
    assert_eq!(model.hunk_units(), units);
    assert!((model.diff_scroll.target() - top).abs() < f64::EPSILON);

    // The mark lands on that hunk.
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let saved = host.run_job();
    host.complete(saved);
    let view = host.model().view().unwrap();
    assert!(
        state::badges(&view, &units, &host.model().pending)
            .into_iter()
            .all(state::is_approved),
        "the hunk that showed is approved"
    );
}

/// Moving on while a mark is saved shows the next file at once, at its first hunk that needs the
/// reviewer, and the mark landing keeps it there.
#[test]
fn a_mark_landing_after_moving_on_keeps_the_next_file_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let review = demo(dir.path());

    // The engine's first display hunk is approved beforehand, so its first open hunk is a later
    // one.
    let engine = "src/engine.rs";
    {
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let units = view.units_of_file(engine);
        let folds = rows::Folds {
            single_file: true,
            ..rows::Folds::default()
        };
        let hunks = rows::present(
            rows::build(&crate::rows::Source::Verified(view), &units, &folds),
            Presentation::default(),
        )
        .hunks;
        assert!(hunks.len() > 2, "the engine has several hunks");
        review
            .mark(&view, &[hunks[0].unit], MarkVerdict::Accepted)
            .unwrap();
    }
    let mut host = Host::open(review);

    // Another file shows, and its first hunk is marked; the mark waits.
    let other = file_paths(&host.model().tree)
        .into_iter()
        .find(|path| *path != engine)
        .unwrap()
        .to_owned();
    host.update(|model| model.show_file(&other));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert_eq!(host.jobs.len(), 1, "the mark is being saved");

    // Back in the tree, the cursor moves on to the engine, which shows at once.
    host.present_current();
    host.dispatch(Action::FocusTree);
    let engine_position = host
        .model()
        .visible_tree()
        .iter()
        .position(|&index| host.model().tree[index].path == engine)
        .unwrap();
    host.update(|model| model.tree_cursor = engine_position - 1);
    host.present_current();
    host.dispatch(Action::TreeDown);
    assert_eq!(host.model().selected.as_deref(), Some(engine));
    assert_eq!(host.model().rows.files[0].path, engine);
    let opened_at = host.model().hunk().unwrap();

    // The mark lands: the tree takes it in, and the engine stays at the hunk it opened at.
    let saved = host.run_job();
    host.complete(saved);
    assert!(!host.model().saving);
    let model = host.model();
    assert_eq!(model.rows.files[0].path, engine);
    assert_eq!(model.hunk().unwrap(), opened_at);
    let view = model.view().unwrap();
    let approved = |hunk: usize| {
        crate::state::badges(&view, &[model.rows.hunks[hunk].unit], &model.pending)
            .into_iter()
            .all(crate::state::is_approved)
    };
    assert!(model.hunk().unwrap() > 0);
    assert!(
        (0..model.hunk().unwrap()).all(approved),
        "every hunk before is approved"
    );
    assert!(
        !approved(model.hunk().unwrap()),
        "the selected hunk needs the reviewer"
    );
}

/// A picker's searches land only while they are its newest: an older one that ends last never
/// replaces the newer one's entries.
#[test]
fn only_the_newest_picker_search_lands() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.present_current();
    host.dispatch(Action::FindFiles);
    host.settle();

    // Two queries; the newer search ends first, then the older one.
    host.update(|model| model.edit_field(Field::PickerQuery, "rows"));
    host.update(|model| model.edit_field(Field::PickerQuery, "engine"));
    assert_eq!(host.jobs.len(), 2);
    let newer = host.run_newest_job();
    host.complete(newer);
    assert!(host.model().picker.is_some());
    host.present_current();
    let older = host.run_job();
    host.complete(older);
    let picker = host.model().picker.as_ref().unwrap();
    assert!(!picker.searching);
    assert_eq!(picker.entries()[0].path, "src/engine.rs");

    // Echoing the same text back starts no search.
    host.update(|model| model.edit_field(Field::PickerQuery, "engine"));
    assert!(host.jobs.is_empty());

    host.key(Action::PickerOpen, false);
    assert!(host.model().picker.is_none());
    assert_eq!(host.model().selected.as_deref(), Some("src/engine.rs"));
    assert_eq!(host.model().mode, Mode::Diff);

    // The searches of a picker since closed never land in a newer picker.
    host.present_current();
    host.dispatch(Action::FindFiles);
    host.update(|model| model.edit_field(Field::PickerQuery, "engine"));
    host.present_current();
    host.dispatch(Action::PickerClose);
    host.present_current();
    host.dispatch(Action::FindFiles);
    let closed_opening = host.run_job();
    let closed_query = host.run_job();
    let opening = host.run_job();
    host.complete(opening);
    let listed = host.model().picker.as_ref().unwrap().entries().len();
    assert!(listed > 1, "the new picker lists every changed file");
    host.complete(closed_opening);
    host.complete(closed_query);
    let picker = host.model().picker.as_ref().unwrap();
    assert_eq!(picker.query, "");
    assert_eq!(picker.entries().len(), listed);
}

/// Typing in the picker keeps the last search's count and entries until a search lasts: a
/// quick one replaces them directly; a slow one says it searches from its delay on, asking for
/// a wake at that deadline, and Enter meanwhile opens the first entry of its result the moment
/// it lands. A new picker shows no count before its first search lands.
#[test]
fn the_picker_says_it_searches_only_once_a_search_lasts() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let count = |host: &Host| {
        let model = host.model();
        let picker = model.picker.as_ref().unwrap();
        crate::paint::picker::query(picker, &crate::paint::Palette::of(model))
            .count
            .text
    };
    let first = |host: &Host| {
        let picker = host.model().picker.as_ref().unwrap();
        picker.entries().first().map(|entry| entry.path.clone())
    };
    host.present_current();
    host.dispatch(Action::FindFiles);
    assert_eq!(count(&host), "", "no count before the first search lands");
    host.settle();
    let all = count(&host);
    assert!(all.ends_with(" files"), "{all}");

    // A quick search: the count of the last one stays until the new one replaces it, and the
    // wake asked for at its delay finds nothing to show.
    let typed = host.now;
    host.update(|model| model.edit_field(Field::PickerQuery, "engine"));
    assert!(host.model().picker.as_ref().unwrap().searching);
    assert_eq!(count(&host), all);
    assert_eq!(host.loading_deadline(), Some(typed + super::loading::DELAY));
    let found = host.run_job();
    host.complete(found);
    assert_eq!(count(&host), "1 file");
    assert_eq!(first(&host).as_deref(), Some("src/engine.rs"));
    host.pass_loading();
    assert_eq!(
        count(&host),
        "1 file",
        "a quick search never says it searches"
    );
    assert!(!host.model().busy());

    // A slow search says so from its delay on, over the last search's entries.
    host.update(|model| model.edit_field(Field::PickerQuery, "rows"));
    assert_eq!(count(&host), "1 file");
    host.pass_loading();
    assert_eq!(count(&host), "searching…");
    assert_eq!(first(&host).as_deref(), Some("src/engine.rs"));

    // Only Enter after the newest result shows opens its first entry.
    host.review_frame();
    host.update(|model| model.submit_field(Field::PickerQuery));
    assert!(host.model().picker.is_some());
    let found = host.run_job();
    host.complete(found);
    assert!(host.model().picker.is_some());
    host.present_current();
    assert!(host.model().picker.is_some());
    host.update(|model| model.submit_field(Field::PickerQuery));
    assert!(host.model().picker.is_none(), "Enter opened the result");
    assert_ne!(host.model().selected.as_deref(), Some("src/engine.rs"));
    assert!(!host.model().busy());
}

/// A double click opens the entry it hit, even while a newer search runs whose result would
/// replace the rows.
#[test]
fn a_double_click_opens_the_row_it_hit() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::FindFiles);
    host.settle();
    let second = host.model().picker.as_ref().unwrap().entries()[1]
        .path
        .clone();
    host.update(|model| model.edit_field(Field::PickerQuery, "rows"));
    assert!(host.model().picker.as_ref().unwrap().searching);
    click_picker_entry(&mut host, 1, 2);
    assert!(
        host.model().picker.is_none(),
        "the double click opened its row"
    );
    assert_eq!(host.model().selected.as_deref(), Some(second.as_str()));
    host.settle();
    assert_eq!(host.model().selected.as_deref(), Some(second.as_str()));
}

/// The content search waits for typing to pause, and a pause that a newer keystroke cut short
/// starts no search.
#[test]
fn the_content_search_waits_for_a_pause() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::SearchContent);
    host.settle();
    host.update(|model| model.edit_field(Field::PickerQuery, "bal"));
    host.update(|model| model.edit_field(Field::PickerQuery, "balance"));
    assert!(host.jobs.is_empty(), "nothing searches while typing");
    assert!(host.model().picker.as_ref().unwrap().searching);
    let pause = |host: &Host| {
        host.timers
            .iter()
            .position(|timer| matches!(*timer.outcome, Outcome::Paused(_)))
            .expect("a pause runs")
    };
    host.fire(pause(&host));
    assert!(host.jobs.is_empty(), "the first pause was cut short");
    host.fire(pause(&host));
    let found = host.run_job();
    host.complete(found);
    let picker = host.model().picker.as_ref().unwrap();
    assert!(!picker.searching);
    assert_ne!(
        picker.entries().len(),
        0,
        "the content search finds the name"
    );
    assert!(
        picker
            .entries()
            .iter()
            .all(|entry| entry.text.to_lowercase().contains("balance"))
    );
}

/// The central check drops what an older search of the open picker found: its failure never
/// shows, and the newest search still runs.
#[test]
fn an_older_search_is_dropped_centrally() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::FindFiles);
    host.settle();
    host.update(|model| model.edit_field(Field::PickerQuery, "engine"));
    let newest = host.model().picker_generation().unwrap();
    let failed = |generation| Completion {
        subject: Subject::Search(generation),
        outcome: Box::new(Outcome::Found(Found {
            results: super::picker::Results {
                entries: Vec::new(),
                truncated: false,
                error: Some("an older search failed".to_owned()),
            },
            listing: None,
        })),
    };

    host.complete(failed(newest - 1));
    let picker = host.model().picker.as_ref().unwrap();
    assert!(
        picker
            .results
            .as_ref()
            .is_some_and(|results| results.error.is_none())
    );
    assert!(picker.searching, "the newest search still runs");

    host.complete(failed(newest));
    let picker = host.model().picker.as_ref().unwrap();
    let error = picker
        .results
        .as_ref()
        .and_then(|results| results.error.as_deref());
    assert_eq!(error, Some("an older search failed"));
    assert!(!picker.searching);
}

/// The content search's preview waits for the selected hit's own file: a read that lasts says
/// so for that file alone, a hit whose text is in memory shows at once whatever another file
/// waits for, and a read shows its lines the moment it lands.
#[test]
fn the_preview_says_it_reads_only_for_its_own_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let note = |host: &Host| {
        let model = host.model();
        let picker = model.picker.as_ref().unwrap();
        match crate::paint::picker::preview(picker, &crate::paint::Palette::of(model)) {
            Some(crate::paint::picker::Preview::Note(note)) => Some(note.text),
            _ => None,
        }
    };
    host.dispatch(Action::SearchContent);
    host.settle();
    host.present_current();
    host.dispatch(Action::PickerScope);
    host.settle();
    host.update(|model| model.edit_field(Field::PickerQuery, "Ledger"));
    let pause = host
        .timers
        .iter()
        .position(|timer| matches!(*timer.outcome, Outcome::Paused(_)))
        .expect("the search waits for typing to pause");
    host.fire(pause);
    let found = run_until(&mut host, |outcome| matches!(outcome, Outcome::Found(_)));
    host.complete(found);
    let picker = host.model().picker.as_ref().unwrap();
    let unchanged = picker
        .entries()
        .iter()
        .position(|entry| entry.change.is_none())
        .expect("a hit in a file the review did not change");
    let changed = picker
        .entries()
        .iter()
        .position(|entry| entry.change.is_some())
        .expect("a hit in a changed file");
    let step = |host: &mut Host, to: usize| {
        click_picker_entry(host, to, 1);
    };

    // The unchanged file is read; once that lasts, its preview says so.
    step(&mut host, unchanged);
    host.pass_loading();
    assert_eq!(note(&host).as_deref(), Some("Reading the file…"));

    // A changed file's hit shows its lines at once.
    step(&mut host, changed);
    assert_eq!(note(&host), None, "the changed file's lines show");

    // Back on the unchanged file, its wait starts over, and its lines show the moment its
    // text lands.
    step(&mut host, unchanged);
    assert_eq!(note(&host).as_deref(), Some(""), "its wait starts over");
    host.pass_loading();
    assert_eq!(note(&host).as_deref(), Some("Reading the file…"));
    while let Some(job) = host.jobs.pop_front() {
        let completion = job.run();
        host.complete(completion);
    }
    assert_eq!(note(&host), None, "its lines show");
}

/// Opening a file the review did not change from the whole-tree picker says so on the status
/// line once the read lasts, and the buffer replaces that the moment the file is read.
#[test]
fn a_slow_open_of_an_unchanged_file_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let status_line = |host: &Host| {
        let model = host.model();
        crate::paint::bars::status_text(model, &crate::paint::Palette::of(model), Instant::now())
    };
    host.dispatch(Action::FindFiles);
    host.settle();
    host.present_current();
    host.dispatch(Action::PickerScope);
    host.update(|model| model.edit_field(Field::PickerQuery, "docs/v1.md"));
    host.settle();
    let before = status_line(&host);
    host.review_frame();
    host.update(|model| model.submit_field(Field::PickerQuery));
    assert!(host.model().picker.is_none());
    assert_eq!(status_line(&host), before, "a quick open says nothing");
    host.pass_loading();
    assert_eq!(status_line(&host), "Opening docs/v1.md…");
    while let Some(job) = host.jobs.pop_front() {
        let completion = job.run();
        host.complete(completion);
    }
    assert_eq!(host.model().mode, Mode::Buffer);
    assert_ne!(status_line(&host), "Opening docs/v1.md…");
}

/// Opens `path`, a file the review did not change, from the whole-tree picker, and returns its
/// read, run but not landed.
fn open_from_the_tree(host: &mut Host, path: &str) -> Completion {
    let search = |host: &mut Host| {
        let found = run_until(host, |outcome| matches!(outcome, Outcome::Found(_)));
        host.complete(found);
    };
    host.present_current();
    host.dispatch(Action::FindFiles);
    search(host);
    host.present_current();
    host.dispatch(Action::PickerScope);
    search(host);
    host.update(|model| model.edit_field(Field::PickerQuery, path));
    search(host);
    host.review_frame();
    host.update(|model| model.submit_field(Field::PickerQuery));
    assert!(host.model().picker.is_none());
    let read = host.jobs.pop_back().expect("the file is read").run();
    assert!(matches!(*read.outcome, Outcome::Unchanged(_)));
    read
}

/// Each open of an unchanged file waits its own delay before the status line says so: a quick
/// open after a slow one never inherits the slow one's time.
#[test]
fn each_open_of_an_unchanged_file_waits_its_own_delay() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.settle();
    let status_line = |host: &Host| {
        let model = host.model();
        crate::paint::bars::status_text(model, &crate::paint::Palette::of(model), Instant::now())
    };
    // The slow open never lands.
    let _slow = open_from_the_tree(&mut host, "docs/v1.md");
    host.pass_loading();
    assert_eq!(status_line(&host), "Opening docs/v1.md…");

    let quick = open_from_the_tree(&mut host, "docs/v2.md");
    assert!(
        !status_line(&host).starts_with("Opening"),
        "{}",
        status_line(&host)
    );
    host.complete(quick);
    assert_eq!(host.model().mode, Mode::Buffer);
    assert!(!status_line(&host).starts_with("Opening"));
}

/// Each piece of work waits from its own start, whichever the status line says: a fetch
/// started while a slow open shows takes the status line once it lasted, and once it ends, the
/// open, still running, shows again at once rather than waiting a new delay.
#[test]
fn an_open_keeps_its_age_while_a_fetch_shows() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.settle();
    let status_line = |host: &Host| {
        let model = host.model();
        crate::paint::bars::status_text(model, &crate::paint::Palette::of(model), Instant::now())
    };
    let read = open_from_the_tree(&mut host, "docs/v1.md");
    host.pass_loading();
    assert_eq!(status_line(&host), "Opening docs/v1.md…");

    host.dispatch(Action::Refresh);
    assert_eq!(
        status_line(&host),
        "Opening docs/v1.md…",
        "the fetch has not lasted yet"
    );
    host.pass_loading();
    assert_eq!(status_line(&host), "Fetching…");

    while let Some(job) = host.jobs.pop_front() {
        let completion = job.run();
        host.complete(completion);
    }
    assert!(host.model().sync.step().is_none(), "the fetch ended");
    assert_eq!(status_line(&host), "Up to date · Opening docs/v1.md…");

    host.complete(read);
    assert!(host.model().opening_unchanged.is_none());
    assert!(!status_line(&host).starts_with("Opening"));
}

/// A reopened PR shows its saved marks before a remote sync can finish.
#[test]
fn a_saved_pull_request_shows_its_approvals_before_syncing() {
    let dir = tempfile::tempdir().unwrap();
    let (_, repo) = open_checkout(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    git_in(&repo, &["commit", "-qam", "edit"]);
    let repo_handle = review_core::Repo::discover(&repo).unwrap();
    let base = repo_handle.resolve_commit("HEAD^").unwrap();
    let head = repo_handle.resolve_commit("HEAD").unwrap();
    let target = "https://example.invalid/owner/repo/pull/7";
    let data = dir.path().join("data");
    let review = Review::open(
        &data,
        repo_handle.clone(),
        review_core::ReviewTarget::parse(target, &repo_handle).unwrap(),
    )
    .unwrap();
    review
        .record_revision(review_core::RevisionInput {
            base: base.clone(),
            head,
            target: Some(base.clone()),
            merge_bases: vec![base],
        })
        .unwrap();
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    review
        .mark(&view, &view.unit_ids(), review_core::MarkVerdict::Accepted)
        .unwrap();
    let options = crate::launch::Options {
        target: Some(target.to_owned()),
        worktree: None,
        repo,
        data_dir: Some(data),
        demo: false,
        demo_dir: None,
        demo_revision: None,
        xdg_data_home: None,
        config: None,
        xdg_config_home: None,
        home: None,
    };
    let loaded = crate::launch::open(&options, &|_| {}, crate::front_end::FrontEnd::Terminal)
        .expect("opening the saved PR takes no network access");
    let mut host = Host::opening(loaded, settings());
    show_opened(&mut host);
    assert_eq!(host.model().file_totals(), (1, 1));
    assert!(host.model().sync.step().is_some(), "sync can happen now");
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(host.model().status().starts_with("Not marked: syncing"));
    assert!(host.model().pending.is_empty());
}

/// An earlier open of a file that lands while a newer open of the same file reads it leaves
/// the newer one's wait in place, which says so once it lasts and ends with its own read.
#[test]
fn an_earlier_open_never_ends_a_newer_ones_wait() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.settle();
    let status_line = |host: &Host| {
        let model = host.model();
        crate::paint::bars::status_text(model, &crate::paint::Palette::of(model), Instant::now())
    };
    let first = open_from_the_tree(&mut host, "docs/v1.md");
    let second = open_from_the_tree(&mut host, "docs/v1.md");
    host.complete(first);
    assert!(
        host.model().opening_unchanged.is_some(),
        "the newer open still waits"
    );
    host.pass_loading();
    assert_eq!(status_line(&host), "Opening docs/v1.md…");
    host.complete(second);
    assert!(host.model().opening_unchanged.is_none());
    assert!(!status_line(&host).starts_with("Opening"));
}

/// The central check drops a preview's text read for a picker since closed, so it never lands
/// in the picker opened after it.
#[test]
fn a_preview_read_for_a_closed_picker_is_dropped_centrally() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::SearchContent);
    let closed = host.model().picker.as_ref().unwrap().id;
    host.present_current();
    host.dispatch(Action::PickerClose);
    host.dispatch(Action::SearchContent);
    host.settle();
    let open = host.model().picker.as_ref().unwrap().id;
    assert_ne!(open, closed);
    // A file that could not be read, which a landing read records.
    let unreadable = |id| Completion {
        subject: Subject::Picker(id),
        outcome: Box::new(Outcome::PreviewText(PreviewText {
            path: "assets/logo.bin".to_owned(),
            text: None,
        })),
    };

    host.complete(unreadable(closed));
    let picker = host.model().picker.as_ref().unwrap();
    assert!(!picker.unreadable.contains("assets/logo.bin"));

    host.complete(unreadable(open));
    let picker = host.model().picker.as_ref().unwrap();
    assert!(picker.unreadable.contains("assets/logo.bin"));
}

/// With language servers turned off, go to definition says so and starts nothing, even in a
/// trusted checkout.
#[test]
fn go_to_definition_is_off_without_language_servers() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host_with(
        dir.path(),
        Settings {
            language_servers: false,
            ..settings()
        },
    );
    trust(&mut host);
    buffer_on_a_name(&mut host);
    host.present_current();
    host.dispatch(Action::GoToDefinition);
    let model = host.model();
    assert!(model.looking_up.is_none());
    assert!(host.jobs.is_empty(), "no lookup runs");
    assert_eq!(model.parts().servers.len(), 0);
    assert!(
        model.status().contains("off in config.toml"),
        "{}",
        model.status()
    );
}

/// The central check drops a definition once the review is no longer trusted, saying nothing,
/// though the lookup still ends.
#[test]
fn an_untrusted_lookup_is_dropped_centrally() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    trust(&mut host);
    buffer_on_a_name(&mut host);
    host.present_current();
    host.dispatch(Action::GoToDefinition);
    assert!(host.model().looking_up.is_some());
    let asked = lookup(host.model());
    host.present_current();
    host.dispatch(Action::ToggleTrust);
    assert_eq!(
        host.model().trust,
        Trust::Checking { granting: false },
        "the revocation is under way"
    );
    let status = host.model().status().clone();

    host.complete(found_for(asked));
    let model = host.model();
    assert!(model.looking_up.is_none());
    assert!(model.buffer.as_ref().unwrap().previous.is_none());
    assert_eq!(model.status(), status, "the dropped answer says nothing");
}

/// The central check drops a file read to open as a buffer for another snapshot than shows:
/// no buffer opens, though the read still ends; one read for the snapshot that shows opens.
#[test]
fn a_file_read_for_another_revision_is_dropped_centrally() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let shown = host.model().shown;
    let other = shown + 1;
    let read = |generation| Completion {
        subject: Subject::Shown(generation),
        outcome: Box::new(Outcome::Unchanged(Unchanged {
            // An id no open handed out.
            buffer: 1000,
            path: "README.md".to_owned(),
            line: 0,
            column: 0,
            text: Some(rows::FullText::new("# Ledger\n")),
            syntax: None,
        })),
    };

    host.update(|model| model.highlighting = 1);
    host.complete(read(other));
    assert_eq!(host.model().highlighting, 0, "the read ended");
    assert!(host.model().buffer.is_none(), "no buffer opens");

    host.update(|model| model.highlighting = 1);
    host.complete(read(shown));
    assert_eq!(host.model().mode, Mode::Buffer);
    assert_eq!(host.model().buffer.as_ref().unwrap().title(), "README.md");
}

/// Trusts the checkout, which no checkout is until the reviewer decides, as `Ctrl+T` and the
/// trust question's `c` do, and waits for the grant to be recorded.
fn trust(host: &mut Host) {
    host.present_current();
    host.dispatch(Action::ToggleTrust);
    assert_eq!(host.model().overlay, Some(Overlay::Trust));
    host.present_current();
    host.dispatch(Action::TrustCheckout);
    host.settle();
    assert!(host.model().trust.granted(), "{}", host.model().status());
}

/// Stands a process in for the language server `program` that a lookup of the window started
/// in `root` just now, which runs until it is stopped; returns the server as the lookup holds
/// it, and its process.
#[cfg(target_os = "linux")]
fn serve(
    host: &mut Host,
    program: &'static str,
    root: &Path,
) -> (Arc<parking_lot::Mutex<crate::lsp::Client>>, u32) {
    let launched = crate::lsp::LanguageServer::stand_in("cat", &[], root).unwrap();
    let process = launched.server.process_id();
    (
        host.model().parts().servers.insert(program, launched),
        process,
    )
}

/// Opens `a.rs` in the buffer with the cursor on a name, ready for a lookup.
fn buffer_on_a_name(host: &mut Host) {
    host.update(|model| model.show_file("a.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    host.present_current();
    host.dispatch(Action::NextWord);
    assert_eq!(host.model().mode, Mode::Buffer);
}

/// The lookup the model is running now, as its completion will name it.
fn lookup(model: &Model) -> Lookup {
    Lookup {
        cursor: model.buffer.as_ref().unwrap().cursor,
        buffer: model.buffer.as_ref().unwrap().id,
        shown: model.shown,
        epoch: model.epoch(),
    }
}

/// The completion of a definition lookup `asked` that found `definition()`.
fn found_for(asked: Lookup) -> Completion {
    Completion {
        subject: Subject::Lookup(asked),
        outcome: Box::new(Outcome::Definition(Ok(definition()))),
    }
}

/// A definition in another file of the review.
fn definition() -> Definition {
    Definition {
        path: "src/ledger.rs".to_owned(),
        line: 1,
        column: 0,
        lines: rows::FullText::new(indoc! {"
            // ledger
            fn balance() {}
        "}),
        syntax: crate::syntax::analyze(
            "src/ledger.rs",
            indoc! {"
                // ledger
                fn balance() {}
            "},
        ),
    }
}

/// A definition that arrives after trust was revoked is dropped, and the server the lookup
/// used stops once the lookup lets go of it.
#[cfg(target_os = "linux")]
#[test]
fn a_definition_after_trust_is_revoked_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    trust(&mut host);
    buffer_on_a_name(&mut host);
    host.present_current();
    host.dispatch(Action::GoToDefinition);
    assert!(host.model().looking_up.is_some());
    assert_eq!(host.jobs.len(), 1, "the lookup runs in the background");
    let asked = lookup(host.model());
    let buffer = host.model().buffer.as_ref().unwrap().id;

    // A language server runs, which the lookup uses while it waits for the answer.
    let (server, process) = serve(&mut host, "rust", dir.path());
    let in_use = server.lock();

    // Trust is revoked while the language server answers: by the time the window says so, the
    // revocation has stopped every server, the one in use included, and its process has exited
    // and is reaped, though the lookup still holds the server.
    host.present_current();
    host.dispatch(Action::ToggleTrust);
    assert_eq!(
        host.model().running_work().first(),
        Some(&Progress::Deciding { granting: false })
    );
    let revoked = host.run_newest_job();
    host.complete(revoked);
    let recorded = host.run_newest_job();
    host.complete(recorded);
    assert_eq!(host.model().trust, Trust::Denied);
    assert!(
        host.model().status().starts_with("Trust revoked"),
        "{}",
        host.model().status()
    );
    assert_eq!(host.model().parts().servers.len(), 0);
    assert!(
        !Path::new(&format!("/proc/{process}")).exists(),
        "the server's process {process} still runs"
    );
    // The lookup lets go of the server as its answer lands.
    // ast-grep-ignore: no-explicit-drop
    drop(in_use);
    // ast-grep-ignore: no-explicit-drop
    drop(server);
    let status = host.model().status().clone();
    host.complete(found_for(asked));

    let model = host.model();
    assert!(model.looking_up.is_none());
    assert_eq!(
        model.buffer.as_ref().unwrap().id,
        buffer,
        "the buffer stays"
    );
    assert!(model.buffer.as_ref().unwrap().previous.is_none());
    assert_eq!(model.status(), status, "the answer says nothing");
}

/// A definition lands only in the buffer and revision it was asked for: an answer for a buffer
/// since replaced, or for another revision, is dropped, and one for what shows moves there.
#[test]
fn a_definition_lands_only_where_it_was_asked() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    trust(&mut host);
    buffer_on_a_name(&mut host);

    // The buffer is left and opened again while the lookup runs: another buffer now.
    host.dispatch(Action::GoToDefinition);
    let asked = lookup(host.model());
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    let shown = host.model().buffer.as_ref().unwrap().id;
    assert_ne!(shown, asked.buffer);
    host.complete(found_for(asked));
    let model = host.model();
    assert_eq!(model.buffer.as_ref().unwrap().id, shown);
    assert!(model.buffer.as_ref().unwrap().previous.is_none());

    // An answer for another snapshot of the shown buffer is dropped too.
    let current = lookup(host.model());
    let other = Lookup {
        shown: current.shown + 1,
        ..current
    };
    host.update(|model| model.looking_up = Some(super::buffer::Looking::Definition));
    host.complete(found_for(other));
    assert!(host.model().buffer.as_ref().unwrap().previous.is_none());
    assert!(
        host.model().looking_up.is_none(),
        "a dropped answer still ends the lookup"
    );

    // The answer for what shows moves to the definition, which Ctrl+O leaves.
    host.complete(found_for(current));
    let buffer = host.model().buffer.as_ref().unwrap();
    assert_eq!(buffer.title(), "src/ledger.rs");
    assert_eq!(buffer.cursor.row, 1);
    assert!(buffer.previous.is_some());
}

/// Quitting waits for the marks still queued: three marks made in a burst and a quit right
/// after them are all recorded before the app quits, the reset among them too, and the status
/// line says what the app waits for.
#[test]
fn quitting_waits_for_queued_marks() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    // The engine's last two hunks are approved, the third press resetting the last again,
    // which is the mark whose loss would leave code approved.
    for _ in 0..3 {
        host.review_frame();
        host.dispatch(Action::ToggleApprove);
    }
    assert_eq!(host.model().saves.len(), 2, "one mark saves, two wait");
    let wanted = host.model().pending.clone();
    assert!(
        wanted
            .values()
            .any(|&verdict| verdict == MarkVerdict::Unseen)
    );

    host.dispatch(Action::Quit);
    assert_eq!(host.quits, 0, "nothing quits while marks wait");
    assert_eq!(status_text(host.model()), "Saving 3 changes…");

    // Each saved mark starts the next; the last one quits, once.
    let saved = host.run_job();
    host.complete(saved);
    assert_eq!(host.quits, 0);
    assert_eq!(status_text(host.model()), "Saving 2 changes…");
    host.settle();
    assert_eq!(host.quits, 1);
    assert_eq!(host.model().quitting, Quitting::Done);

    // The review recorded what the reviewer saw: the last verdict of each unit.
    assert_eq!(recorded(&host.review, &wanted), wanted);
}

/// The verdicts the review recorded for the units of `wanted`, as the marks name them: an
/// approval, or a reset for a unit nobody reviewed.
fn recorded(
    review: &Review,
    wanted: &HashMap<UnitId, MarkVerdict>,
) -> HashMap<UnitId, MarkVerdict> {
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    wanted
        .keys()
        .map(|&unit| {
            let verdict = match view.state(unit).unwrap() {
                review_core::UnitState::Reviewed {
                    verdict: review_core::Verdict::Accepted,
                    ..
                } => MarkVerdict::Accepted,
                review_core::UnitState::Reviewed {
                    verdict: review_core::Verdict::Flagged,
                    ..
                } => MarkVerdict::Flagged,
                _ => MarkVerdict::Unseen,
            };
            (unit, verdict)
        })
        .collect()
}

/// While the app waits to quit it takes no new marks: a mark key says so, the note stays on
/// the status line, and only the mark made before quitting is recorded.
#[test]
fn marks_are_refused_while_quitting_waits() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    let units: HashMap<UnitId, MarkVerdict> = host
        .model()
        .rows
        .hunks
        .iter()
        .map(|hunk| (hunk.unit, MarkVerdict::Unseen))
        .collect();
    let before = recorded(&host.review, &units);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let wanted = host.model().pending.clone();
    host.dispatch(Action::Quit);

    // The next hunk's approval, a flag and a reset are all refused.
    let marks = [
        Action::ToggleApprove,
        Action::ToggleFlag,
        Action::ResetReview,
    ];
    for action in marks {
        host.review_frame();
        host.dispatch(action);
        assert!(host.model().saves.is_empty(), "{action:?} queued nothing");
        assert_eq!(host.model().pending, wanted, "{action:?} changed nothing");
        assert_eq!(
            status_text(host.model()),
            "Not marked: quitting · Saving 1 change…"
        );
    }

    // Only the mark made before quitting is recorded.
    host.settle();
    assert_eq!(host.quits, 1);
    let mut expected = before;
    expected.extend(wanted);
    assert_eq!(recorded(&host.review, &units), expected);
}

/// Quitting again while marks wait, as a held key or a double click on the close button does,
/// drops nothing: every approval made before is recorded, and the app leaves once they are.
#[test]
fn a_second_quit_while_waiting_drops_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| model.show_file("src/parser.rs"));
    host.dispatch(Action::FocusDiff);
    for _ in 0..3 {
        host.review_frame();
        host.dispatch(Action::ToggleApprove);
    }
    assert_eq!(host.model().saves.len(), 2, "one mark saves, two wait");
    let wanted = host.model().pending.clone();
    assert!(
        wanted
            .values()
            .all(|&verdict| verdict == MarkVerdict::Accepted)
    );

    host.dispatch(Action::Quit);
    host.dispatch(Action::Quit);
    let model = host.model();
    assert_eq!(model.quitting, Quitting::Waiting(QuitKind::Interactive));
    assert_eq!(model.saves.len(), 2, "both approvals still wait");
    assert_eq!(
        model.pending, wanted,
        "every approval still shows as pending"
    );
    assert_eq!(status_text(model), "Saving 3 changes…");
    assert_eq!(host.quits, 0, "the second quit leaves no sooner");

    host.settle();
    assert_eq!(host.quits, 1);
    assert_eq!(recorded(&host.review, &wanted), wanted);
}

/// Makes every file and directory of the review data at `data` read-only, or writable again,
/// so the engine fails to record marks.
#[cfg(unix)]
fn set_writable(data: &Path, writable: bool) {
    use std::os::unix::fs::PermissionsExt as _;

    for path in walk(data) {
        let mode = match (path.is_dir(), writable) {
            (true, true) => 0o755,
            (true, false) => 0o555,
            (false, true) => 0o644,
            (false, false) => 0o444,
        };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// The review data of the host's open review.
#[cfg(unix)]
fn data_dir(host: &Host) -> std::path::PathBuf {
    host.review.dir().root().to_path_buf()
}

/// A mark that cannot be saved stops the quitting, so the failure stays on screen; quitting
/// again leaves, but not before a frame showed the failure: until then it closes the sheet
/// that covers it.
#[cfg(unix)]
#[test]
fn a_failed_mark_stops_quitting() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.dispatch(Action::Quit);

    // The review's data cannot be written, so the mark fails.
    let data = data_dir(&host);
    set_writable(&data, false);
    host.settle();
    set_writable(&data, true);

    assert_eq!(host.quits, 0, "the failure keeps the app open");
    assert_eq!(host.model().quitting, Quitting::Stopped);
    assert!(
        host.model().status().starts_with("Not saved: the mark")
            && host
                .model()
                .status()
                .ends_with("Quit again to leave anyway"),
        "{}",
        host.model().status()
    );
    host.dispatch(Action::ToggleHelp);
    host.dispatch(Action::CloseWindow);
    host.settle();
    assert_eq!(host.quits, 0, "no frame has shown the failure");
    assert_eq!(host.model().overlay, None);
    host.present_current();
    host.dispatch(Action::CloseWindow);
    host.settle();
    assert_eq!(host.quits, 1, "a second quit leaves");
}

/// A mark made after a failure stopped the quitting is the reviewer reviewing again: the next
/// quit is an ordinary one, which waits for that mark and which a failure would stop again.
#[cfg(unix)]
#[test]
fn a_mark_after_a_stopped_quit_makes_the_next_quit_ordinary() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.dispatch(Action::Quit);
    let data = data_dir(&host);
    set_writable(&data, false);
    host.settle();
    set_writable(&data, true);
    assert_eq!(host.model().quitting, Quitting::Stopped);

    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert_eq!(host.model().quitting, Quitting::No);
    let wanted = host.model().pending.clone();
    host.dispatch(Action::Quit);
    assert_eq!(
        host.model().quitting,
        Quitting::Waiting(QuitKind::Interactive)
    );
    host.settle();
    assert_eq!(host.quits, 1);
    assert_eq!(recorded(&host.review, &wanted), wanted);
}

/// However many queued marks fail, the reviewer quits with exactly two quits: the first stops
/// at the first failure, and the second leaves once every mark still queued is tried, whether
/// it comes after the last failure or while marks still wait, and no later failure stops it.
#[cfg(unix)]
#[test]
fn failing_queued_marks_need_exactly_two_quits() {
    // The second quit after every mark failed
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    for _ in 0..3 {
        host.review_frame();
        host.dispatch(Action::ToggleApprove);
    }
    host.dispatch(Action::Quit);
    let data = data_dir(&host);
    set_writable(&data, false);
    host.settle();
    set_writable(&data, true);
    assert_eq!(host.quits, 0);
    assert_eq!(host.model().quitting, Quitting::Stopped);
    host.present_current();
    host.dispatch(Action::Quit);
    host.settle();
    assert_eq!(host.quits, 1);

    // The second quit while an approval saves and another waits, three hunks approved
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/parser.rs"));
    host.dispatch(Action::FocusDiff);
    for _ in 0..3 {
        host.review_frame();
        host.dispatch(Action::ToggleApprove);
    }
    assert_eq!(host.model().saves.len(), 2);
    host.dispatch(Action::Quit);
    let data = data_dir(&host);
    set_writable(&data, false);
    let failed = host.run_job();
    host.complete(failed);
    assert_eq!(host.model().quitting, Quitting::Stopped);
    assert!(
        host.model()
            .status()
            .ends_with("Quit again to leave after saving"),
        "{}",
        host.model().status()
    );
    host.present_current();
    host.dispatch(Action::Quit);
    assert_eq!(
        host.model().quitting,
        Quitting::Waiting(QuitKind::Unattended)
    );
    assert_eq!(
        host.model().saves.len(),
        1,
        "the approval still queued is kept"
    );
    assert_eq!(host.quits, 0, "the mark being saved comes first");
    // The next mark fails too, which no longer stops the quitting, and so does the last; the
    // app leaves once both were tried.
    let failed = host.run_job();
    host.complete(failed);
    assert_eq!(
        host.model().quitting,
        Quitting::Waiting(QuitKind::Unattended)
    );
    assert_eq!(host.quits, 0, "the last approval is still tried");
    host.settle();
    set_writable(&data, true);
    assert_eq!(host.quits, 1);
    let failures = host
        .logged
        .iter()
        .filter(|message| message.starts_with("could not record the mark"))
        .count();
    assert_eq!(failures, 3, "every mark was tried: {:?}", host.logged);
}

/// A quit nobody can see, such as a hang-up's, is never stopped by a failed mark: every queued
/// mark is still tried, the log keeps each failure, and the app leaves once they settle.
#[cfg(unix)]
#[test]
fn an_unattended_quit_is_not_cancelled_by_a_failed_mark() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.update(|model| model.quit(QuitKind::Unattended));

    let data = data_dir(&host);
    set_writable(&data, false);
    host.settle();
    set_writable(&data, true);

    assert_eq!(host.quits, 1);
    assert_eq!(host.model().quitting, Quitting::Done);
    let failures = host
        .logged
        .iter()
        .filter(|message| message.starts_with("could not record the mark"))
        .count();
    assert_eq!(failures, 2, "{:?}", host.logged);

    // An unattended quit also keeps a reviewer's stopped quit from waiting for anyone.
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.dispatch(Action::Quit);
    let data = data_dir(&host);
    set_writable(&data, false);
    let failed = host.run_job();
    host.complete(failed);
    assert_eq!(host.model().quitting, Quitting::Stopped);
    host.update(|model| model.quit(QuitKind::Unattended));
    host.settle();
    set_writable(&data, true);
    assert_eq!(host.quits, 1);
}

/// Every file and directory under `root`, `root` first.
#[cfg(unix)]
fn walk(root: &Path) -> Vec<std::path::PathBuf> {
    let mut found = vec![root.to_path_buf()];
    let mut index = 0;
    while let Some(path) = found.get(index).cloned() {
        index += 1;
        if path.is_dir() {
            for entry in std::fs::read_dir(&path).unwrap() {
                found.push(entry.unwrap().path());
            }
        }
    }
    found
}

/// Folded folders save one at a time: a change while a save runs waits for it, then saves the
/// newest folds.
#[test]
fn folder_saves_never_overtake_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::CloseAllFolds);
    assert_eq!(host.jobs.len(), 1, "the folds are saved");
    host.dispatch(Action::OpenAllFolds);
    assert_eq!(
        host.jobs.len(),
        1,
        "the next save waits for the running one"
    );
    let saved = host.run_job();
    host.complete(saved);
    assert_eq!(host.jobs.len(), 1, "the newest folds are saved next");
    host.settle();
    let review = host.review.clone();
    assert_eq!(
        crate::folders::load(&review).map(|state| state.collapsed),
        Ok(Vec::<String>::new())
    );
}

/// Quitting saves where the reviewer was, and the review opens there again, at the same file
/// and hunk; moving around saves nothing. A saved file the revision does not have opens the
/// review as the first time, and a saved unit the file does not have opens the file at its
/// first hunk that needs the reviewer.
#[test]
fn the_review_opens_where_the_reviewer_quit() {
    let dir = tempfile::tempdir().unwrap();
    let reopen = || {
        prepare(
            &DemoPaths::under(dir.path()),
            &fixture_dir(),
            DemoRequest::UpTo(RevisionNumber::new(1).unwrap()),
        )
        .unwrap()
    };
    let mut host = Host::open(demo(dir.path()));
    let first = host.model().selected.clone();
    host.update(|model| model.show_file("server.go"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::FirstHunk);
    for _ in 0..5 {
        host.present_current();
        host.dispatch(Action::NextHunk);
    }
    assert_eq!(host.model().hunk().unwrap(), 5);
    assert!(host.jobs.is_empty(), "moving around saves nothing");
    host.dispatch(Action::Quit);
    host.settle();
    assert_eq!(host.quits, 1);

    let host = Host::open(reopen());
    assert_eq!(host.model().selected.as_deref(), Some("server.go"));
    assert_eq!(host.model().hunk().unwrap(), 5);

    let review = reopen();
    let save = |place: crate::folders::Place| {
        review
            .save_view_state(
                crate::folders::FRONT_END,
                &crate::folders::ViewState {
                    place: Some(place),
                    ..Default::default()
                },
            )
            .unwrap();
    };
    save(crate::folders::Place {
        path: "gone.rs".to_owned(),
        unit: None,
    });
    let host = Host::open(reopen());
    assert_eq!(host.model().selected, first);

    save(crate::folders::Place {
        path: "src/engine.rs".to_owned(),
        unit: Some("u1-9999".to_owned()),
    });
    let host = Host::open(reopen());
    assert_eq!(host.model().selected.as_deref(), Some("src/engine.rs"));
    assert_eq!(
        host.model().hunk().unwrap(),
        2,
        "at its first hunk that needs the reviewer"
    );
}

/// A review saved at a hunk deep in a file laid out in the background opens at that hunk once
/// the rows land.
#[test]
fn the_review_opens_where_the_reviewer_quit_in_a_large_file() {
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[
            ("a.rs", "fn a() {}\n".to_owned()),
            ("big.rs", numbered_lines(1_600, &[], "0")),
        ],
        &[
            ("a.rs", "fn a() { a(); }\n".to_owned()),
            ("big.rs", numbered_lines(1_600, &[10, 800, 1_550], "1")),
        ],
    );
    let mut host = Host::open_with(review.clone(), whole_file());
    host.update(|model| model.show_file("big.rs"));
    host.settle();
    host.present_current();
    host.dispatch(Action::FocusDiff);
    for _ in 0..2 {
        host.present_current();
        host.dispatch(Action::NextHunk);
    }
    assert_eq!(host.model().hunk(), Some(2));
    host.dispatch(Action::Quit);
    host.settle();

    let host = Host::open_with(review, whole_file());
    assert_eq!(host.model().shown_file(), Some("big.rs"));
    assert_eq!(host.model().hunk(), Some(2));
}

/// Approved code loses its diff colors, its signs aside, its removed lines fading as code that
/// is gone, and sits on the hunks' gray band, while code still to review keeps them, an edited
/// line on its soft background, and has a bar too, and a mark on the ruler; and in the bold
/// style only the selected hunk keeps bold line backgrounds, the others soft ones, with a bar
/// across the frame against a sliver, and line numbers in the text color against quiet ones.
#[test]
fn approved_code_reads_as_code_and_the_selected_hunk_stands_out() {
    use crate::paint::Palette;
    use crate::paint::code::{At, CodeCell, Frame, code_cell, frame, ruler};
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    // The changed lines of `hunk`, painted.
    let changed = |model: &Model, hunk: usize| -> Vec<(rows::RowKind, CodeCell, Frame)> {
        let palette = Palette::of(model);
        model.hunk_rows[hunk]
            .clone()
            .filter_map(|index| {
                let row = model.rows.row_on_screen(index).unwrap();
                let cell = row.cells().next()?;
                matches!(
                    cell.kind,
                    rows::RowKind::Added | rows::RowKind::Removed | rows::RowKind::Edited
                )
                .then(|| {
                    let at = At {
                        line: &row,
                        column: Column::Whole,
                    };
                    (
                        cell.kind,
                        code_cell(model, &palette, at, frame(model, index, &row), cell),
                        frame(model, index, &row),
                    )
                })
            })
            .collect()
    };
    host.present_current();
    host.dispatch(Action::FirstHunk);
    let model = host.model();
    let palette = Palette::of(model);
    let approved = changed(model, 0);
    assert_ne!(approved.len(), 0, "the first hunk has changed lines");
    for (kind, cell, frame) in &approved {
        assert_eq!(
            cell.background, None,
            "approved code has no line background"
        );
        assert_eq!(
            frame.band(&palette),
            Some(palette.selected_band),
            "approved code is banded, brighter while selected"
        );
        assert_ne!(cell.sign.text, " ", "its sign stays");
        let faded = (*kind == rows::RowKind::Removed).then_some(palette.faint);
        assert_eq!(cell.text_color, faded);
    }
    let soft = |line: crate::color::Hsla| palette.soften(line);
    let line = |kind: rows::RowKind| match kind {
        rows::RowKind::Removed => Some(palette.removed_line),
        rows::RowKind::Added => Some(palette.added_line),
        rows::RowKind::Edited => Some(palette.edited_line),
        _ => None,
    };
    for (kind, cell, frame) in changed(model, 2) {
        assert_eq!(
            cell.background,
            line(kind).map(soft),
            "a hunk not selected is soft"
        );
        assert_eq!(frame.band(&palette), None, "open code has no band");
        let bar = frame.bar(&palette).expect("open code has a bar too");
        assert!(bar.share() < 1.0);
        if kind != rows::RowKind::Removed {
            assert_eq!(cell.number.color, palette.faint);
        }
    }
    // The ruler marks where code still needs the reviewer, and not where it is approved, along
    // the rows the diff scrolls through.
    let rows = crate::scroll::float(model.scroll_rows(List::Diff));
    let marked = |hunk: usize| {
        let start = crate::scroll::float(model.hunk_rows[hunk].start) / rows;
        ruler(model, &palette)
            .iter()
            .any(|mark| (mark.start - start).abs() < f32::EPSILON)
    };
    assert!(marked(2) && !marked(0));
    host.present_current();
    host.dispatch(Action::LastHunk);
    let model = host.model();
    for (kind, cell, frame) in changed(model, 2) {
        assert_eq!(cell.background, line(kind), "the selected hunk is bold");
        assert!((frame.bar(&palette).unwrap().share() - 1.0).abs() < f32::EPSILON);
        if kind != rows::RowKind::Removed {
            assert_eq!(cell.number.color, palette.text);
        }
    }
    for (_, _, frame) in changed(model, 0) {
        assert_eq!(frame.band(&palette), Some(palette.band));
    }
}

/// The words the demo's rewrite of `legacy_flush` changed show on a mark, in every built-in
/// theme and diff style, in the theme's own colors, which the front end makes read where they
/// are drawn: the syntax colors on the selected hunk's lines and on the softer ones of a hunk
/// not selected, and the red and green text of a style without syntax colors. A removed or
/// added line's mark steps from the background its line is drawn on, the softer one too.
#[test]
fn marked_words_show_on_marks_in_the_themes_colors() {
    use crate::paint::code::{At, code_cell, frame};
    use crate::paint::{Ink, Palette, composite, flatten};
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    assert_eq!(
        host.model().hunk().unwrap(),
        2,
        "the rewrite is the hunk to review"
    );
    let (themes, styles) = {
        let settings = &host.model().settings;
        (settings.themes.clone(), settings.styles.clone())
    };
    for theme in themes {
        for style in &styles {
            host.update(|model| {
                let look = &mut model.settings.appearance.applied;
                look.theme = Arc::new(theme.clone());
                look.style = style.clone();
            });
            // With the tree focused, no hunk is the selected one.
            for focus in [Action::FocusDiff, Action::FocusTree] {
                host.dispatch(focus);
                let model = host.model();
                let palette = Palette::of(model);
                let mut marked = 0;
                for index in model.hunk_rows[2].clone() {
                    let row = model.rows.row_on_screen(index).unwrap();
                    let Some(cell) = row.cells().next() else {
                        continue;
                    };
                    let at = At {
                        line: &row,
                        column: Column::Whole,
                    };
                    let painted = code_cell(model, &palette, at, frame(model, index, &row), cell);
                    let editor = palette.background.to_rgb();
                    let ink = Ink {
                        foreground: painted.text_color.unwrap_or(palette.text),
                        background: painted
                            .background
                            .map_or(editor, |line| composite(editor, line)),
                    };
                    let flat = flatten(painted.shown.len(), &painted.layers, ink);
                    // A removed or added line's mark steps from the background the line is
                    // drawn on, the muted one of a hunk not selected, toward its own hue.
                    let hue = match cell.kind {
                        rows::RowKind::Removed => Some(palette.kind_deleted),
                        rows::RowKind::Added => Some(palette.kind_added),
                        _ => None,
                    };
                    let stepped = hue.map(|hue| {
                        let line = painted.background.unwrap_or(palette.background);
                        composite(editor, palette.mark(line, hue))
                    });
                    for word in cell.highlights {
                        for stretch in flat.iter().filter(|stretch| {
                            stretch.range.start < word.end && word.start < stretch.range.end
                        }) {
                            let (text, mark) = (stretch.foreground.into(), stretch.background);
                            assert_ne!(mark, ink.background, "{:?} shows its mark", cell.text);
                            assert!(
                                stepped.is_none_or(|stepped| stepped.to_bytes() == mark.to_bytes()),
                                "{} {}: {:?} marks from its own line",
                                theme.name,
                                style.name,
                                cell.text,
                            );
                            let own = theme
                                .syntax
                                .values()
                                .chain([&palette.text, &palette.removed_text, &palette.added_text])
                                .any(|own| same(*own, text));
                            assert!(
                                own,
                                "{} {}: {:?} in {:?} keeps the theme's color",
                                theme.name,
                                style.name,
                                cell.text.get(stretch.range.clone()),
                                cell.text,
                            );
                            marked += 1;
                        }
                    }
                }
                assert_ne!(
                    marked, 0,
                    "{} {}: the rewrite marks words",
                    theme.name, style.name
                );
            }
        }
    }
}

/// Selecting the demo's rewrite of `legacy_flush`, and copying it, changes only what its text
/// stands on, in every built-in theme and diff style: every character keeps the color the
/// theme gives it, which the front end makes read where it is drawn.
#[test]
fn selection_and_flash_change_only_backgrounds() {
    use crate::color::Hsla;
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let rows = host.model().hunk_rows[2].clone();
    let lines = host.model().rows.rows_on_screen(rows.clone());
    let (first, last) = (lines.start, lines.end - 1);
    let end = host
        .model()
        .copyable(Pane::Diff, Column::Whole, last)
        .unwrap()
        .len();
    let (themes, styles) = {
        let settings = &host.model().settings;
        (settings.themes.clone(), settings.styles.clone())
    };
    let mut checked = 0;
    for theme in themes {
        for style in &styles {
            host.update(|model| {
                let look = &mut model.settings.appearance.applied;
                look.theme = Arc::new(theme.clone());
                look.style = style.clone();
            });
            // A click leaves only a caret, which paints nothing.
            host.update(|model| model.press_text(text_press(first, 0)));
            host.update(release);
            let plain = painted_bytes(host.model(), rows.clone());
            host.update(|model| model.press_text(text_press(first, 0)));
            let to = TextPos {
                row: last,
                col: end,
            };
            host.update(|model| drag_to(model, to));
            host.update(release);
            let selected = painted_bytes(host.model(), rows.clone());
            host.present_current();
            host.dispatch(Action::Copy);
            let flashed = painted_bytes(host.model(), rows.clone());
            let ends = host.model().flash_ends().unwrap();
            host.update(|model| layout_frame(model, fixed_window(), ends));
            for shown in [&selected, &flashed] {
                let pairs = plain.iter().flatten().zip(shown.iter().flatten());
                for ((color, under), (shown_color, behind)) in pairs {
                    let (color, shown_color): (Hsla, Hsla) =
                        ((*color).into(), (*shown_color).into());
                    assert!(
                        same(color, shown_color),
                        "{} {}: a selected character keeps its color",
                        theme.name,
                        style.name,
                    );
                    checked += usize::from(under != behind);
                }
            }
        }
    }
    assert_ne!(checked, 0, "the selection covers code");
}

/// Whether two colors are the same as an 8-bit surface stores them.
fn same(one: crate::color::Hsla, other: crate::color::Hsla) -> bool {
    one.to_rgb().to_bytes() == other.to_rgb().to_bytes()
}

fn screen_rows(model: &Model) -> impl Iterator<Item = (usize, rows::Row<'_>)> {
    (0..model.rows.screen_len()).map(|index| (index, model.rows.row_on_screen(index).unwrap()))
}

/// The code rows of `rows` as drawn, byte by byte: each character's color and what it stands
/// on, opaque.
fn painted_bytes(
    model: &Model,
    rows: std::ops::Range<usize>,
) -> Vec<Vec<(crate::color::Rgba, crate::color::Rgba)>> {
    use crate::paint::code::{At, code_cell};
    use crate::paint::{Ink, Palette, composite, flatten};
    let palette = Palette::of(model);
    let editor = palette.background.to_rgb();
    rows.filter_map(|index| {
        let row = model.rows.row_on_screen(index).unwrap();
        let cell = row.cells().next()?;
        let at = At {
            line: &row,
            column: Column::Whole,
        };
        let painted = code_cell(
            model,
            &palette,
            at,
            crate::paint::code::frame(model, index, at.line),
            cell,
        );
        let ink = Ink {
            foreground: painted.text_color.unwrap_or(palette.text),
            background: painted
                .background
                .map_or(editor, |line| composite(editor, line)),
        };
        let flat = flatten(painted.shown.len(), &painted.layers, ink);
        let bytes = flat.iter().flat_map(|stretch| {
            stretch
                .range
                .clone()
                .map(|_| (stretch.foreground, stretch.background))
        });
        Some(bytes.collect())
    })
    .collect()
}

/// In the whole-file buffer, selected code and a copy's flash keep the syntax colors the theme
/// gives them, in every built-in theme; the front end makes them read where they are drawn.
#[test]
fn the_buffer_keeps_syntax_colors_under_the_selection() {
    use crate::paint::code::BufferLines;
    use crate::paint::{Palette, merge};
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    lay_out(&mut host);
    let themes = host.model().settings.themes.clone();
    // A line's text colors, as runs of one color each and where each ends; None between the
    // styled runs.
    let colors = |model: &Model, line: usize| -> Vec<(Option<[u8; 3]>, usize)> {
        let lines = BufferLines::of(model, Palette::of(model)).unwrap();
        let len = lines.text().lines[line].len();
        let line = lines.line(line).unwrap();
        let mut runs: Vec<(Option<[u8; 3]>, usize)> = Vec::new();
        let mut extend = |color: Option<[u8; 3]>, to: usize| match runs.last_mut() {
            Some((last, end)) if *last == color => *end = to,
            _ => runs.push((color, to)),
        };
        let mut at = 0;
        for run in merge(len, &line.layers) {
            if run.range.start > at {
                extend(None, run.range.start);
            }
            extend(
                run.style.color.map(|color| color.to_rgb().to_bytes()),
                run.range.end,
            );
            at = run.range.end;
        }
        if at < len {
            extend(None, len);
        }
        runs
    };
    for theme in themes {
        host.update(|model| {
            model.settings.appearance.applied.theme = Arc::new(theme.clone());
        });
        let press = |row| TextPress {
            pane: Pane::Source,
            column: Column::Whole,
            pos: TextPos { row, col: 0 },
            screen: row,
            extend: false,
            target: None,
            pointer: pointer_at(row, 0),
        };
        host.update(|model| model.press_text(press(40)));
        host.update(release);
        let plain: Vec<_> = (0..40).map(|line| colors(host.model(), line)).collect();
        host.update(|model| model.press_text(press(0)));
        host.update(|model| drag_to(model, TextPos { row: 39, col: 80 }));
        host.update(release);
        // Line 0 holds the cursor's block, where the press left it.
        for (line, plain) in plain.iter().enumerate().skip(1) {
            assert_eq!(
                &colors(host.model(), line),
                plain,
                "{} line {line}",
                theme.name
            );
        }
        host.present_current();
        host.dispatch(Action::Copy);
        for (line, plain) in plain.iter().enumerate().skip(1) {
            assert_eq!(
                &colors(host.model(), line),
                plain,
                "{} line {line}",
                theme.name
            );
        }
        let ends = host.model().flash_ends().unwrap();
        host.update(|model| layout_frame(model, fixed_window(), ends));
    }
}

/// A front end's palette cache gives the palette of the look on screen in the colors asked
/// for, and a new one once the theme, the diff style's fills, the configured line colors or
/// the terminal's colors change.
#[test]
fn the_palette_cache_follows_the_look() {
    use crate::paint::{Palette, PaletteCache};
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let mut cache = PaletteCache::default();
    let fresh = |model: &Model, indexed: bool| {
        if indexed {
            Palette::indexed(
                model.theme(),
                model.settings.removed,
                model.settings.added,
                model.look().style.background,
            )
        } else {
            Palette::of(model)
        }
    };
    let mut check = |host: &Host, what: &str| {
        for indexed in [false, true, true, false] {
            let model = host.model();
            assert_eq!(
                cache.palette(model, indexed),
                fresh(model, indexed),
                "{what}"
            );
        }
    };
    check(&host, "the opened look");
    let themes = host.model().settings.themes.clone();
    let light = themes.iter().find(|theme| theme.light()).unwrap().clone();
    host.update(|model| model.settings.appearance.applied.theme = Arc::new(light));
    check(&host, "another theme");
    host.update(|model| model.settings.added = Some(0x0028_5538));
    check(&host, "a configured added line");
    host.update(|model| model.settings.removed = Some(0x0055_2828));
    check(&host, "a configured removed line");
    // The soft style's lines differ from the bold and plain styles', which share theirs.
    let soft = crate::look::styles(&BTreeMap::new())
        .into_iter()
        .find(|style| style.background == crate::config::Background::Muted)
        .unwrap();
    assert_ne!(host.model().look().style.background, soft.background);
    host.update(|model| model.settings.appearance.applied.style = soft);
    check(&host, "the soft style");
}

/// The files tree's letters, names and review states read at 3:1 on every fill a row of the
/// tree is drawn on, in every built-in theme: the cursor's, the shown row's, the pane's, and
/// the hairline a window's pointer shows over a row, as review-gui makes them read there.
#[test]
fn the_tree_reads_on_every_fill() {
    use crate::paint::files::tree_row;
    use crate::paint::{Palette, Piece, composite};
    use crate::theme::{LEGIBLE, contrast};
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    lay_out(&mut host);
    let themes = host.model().settings.themes.clone();
    let mut failures = Vec::new();
    let mut fills = std::collections::BTreeSet::new();
    for theme in themes {
        host.update(|model| {
            model.settings.appearance.applied.theme = Arc::new(theme.clone());
        });
        for focus in [Action::FocusTree, Action::FocusDiff] {
            host.dispatch(focus);
            let count = host.model().visible_tree().len();
            for position in 0..count {
                host.update(|model| model.tree_cursor = position);
                let model = host.model();
                let palette = Palette::of(model);
                let row = tree_row(model, &palette, position).unwrap();
                let panel = palette.surface.to_rgb();
                let behind = row
                    .background
                    .map_or(panel, |color| composite(panel, color));
                fills.insert(format!("{focus:?} {:?}", row.background.map(|_| ())));
                let hover = composite(panel, palette.hairline);
                let pieces: [&Piece; 3] = [&row.marker, &row.name, &row.glyph];
                for piece in pieces
                    .into_iter()
                    .filter(|piece| !piece.text.trim().is_empty())
                {
                    let shown = composite(behind, piece.color);
                    let ratio = contrast(shown.into(), behind.into());
                    let hovered =
                        palette.legible(composite(hover, piece.color).into(), hover.into());
                    let on_hover = contrast(hovered, hover.into());
                    for (what, ratio) in [("", ratio), ("hovered ", on_hover)] {
                        if ratio < LEGIBLE - 0.01 {
                            failures
                                .push(format!("{} {what}{:?}: {ratio:.2}", theme.name, piece.text));
                        }
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    assert_eq!(
        fills.len(),
        3,
        "the cursor, the file shown and the pane: {fills:?}"
    );
}

/// The demo's `src/engine.rs` in the whole-file view, its diff focused and laid out.
fn engine_diff(dir: &Path) -> Host {
    let mut host = Host::open_with(demo(dir), whole_file());
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    host
}

/// The line in `column` whose text starts with `start`, painted, and its changed words.
fn painted_line(
    model: &Model,
    column: Column,
    start: &str,
) -> (crate::paint::code::CodeCell, Vec<std::ops::Range<usize>>) {
    painted_where(model, column, |text| text.starts_with(start))
}

/// The first line in `column` whose text `wanted` takes, painted, and its changed words.
fn painted_where(
    model: &Model,
    column: Column,
    wanted: impl Fn(&str) -> bool,
) -> (crate::paint::code::CodeCell, Vec<std::ops::Range<usize>>) {
    use crate::paint::code::{At, code_cell};
    let side = usize::from(column == Column::Right);
    screen_rows(model)
        .find_map(|(index, row)| {
            let cell = match column {
                Column::Whole => row.cells().next(),
                Column::Left | Column::Right => row.sides()[side],
            }?;
            if !wanted(cell.text) {
                return None;
            }
            let at = At { line: &row, column };
            let painted = code_cell(
                model,
                &crate::paint::Palette::of(model),
                at,
                crate::paint::code::frame(model, index, at.line),
                cell,
            );
            Some((painted, cell.highlights.to_vec()))
        })
        .unwrap()
}

/// What the text at byte `byte` of `line` is painted on, by its runs.
fn painted_on(line: &crate::paint::code::CodeCell, byte: usize) -> Option<crate::color::Hsla> {
    crate::paint::merge(line.shown.len(), &line.layers)
        .into_iter()
        .find(|run| run.range.contains(&byte))
        .and_then(|run| run.style.background)
}

/// The clip markers of `line` when a front end drew only its bytes `drawn`.
fn drawn(line: &crate::paint::code::CodeCell, drawn: std::ops::Range<usize>) -> Clips {
    let len = line.shown.len();
    let (left, right) = (0..drawn.start, drawn.end..len);
    line.changes
        .clips(std::slice::from_ref(&left), std::slice::from_ref(&right))
}

/// The clip marker that hides a change marked `mark`.
fn hiding(palette: &crate::paint::Palette, mark: Option<crate::color::Hsla>) -> ClipMark {
    ClipMark {
        color: palette.text,
        mark,
    }
}

/// A line of code cut off at its room's edge never hides a change silently, whatever bytes a
/// front end drew of it: the clip marker over the last cell stands on the mark of the change
/// nearest past the cut, and while the code is panned past a change, a marker over the first
/// cell does too. A cut that hides only unchanged code keeps the quiet marker, and panning past
/// only unchanged code shows none on the left.
#[test]
fn a_cut_line_says_when_it_hides_a_change() {
    let dir = tempfile::tempdir().unwrap();
    let host = engine_diff(dir.path());
    let model = host.model();
    let palette = crate::paint::Palette::of(model);
    // `legacy_flush` changed in place into `reconcile(&self, expected: …) -> Vec<String>`: its
    // deleted name at bytes 11 to 23, the inserted tokens from 23 on, all past a cut at 10.
    let (edited, _) = painted_line(model, Column::Whole, "    pub fn legacy_flushreconcile(");
    let len = edited.shown.len();
    assert_eq!(
        drawn(&edited, 0..10),
        Clips {
            left: None,
            right: Some(hiding(&palette, painted_on(&edited, 11))),
        },
        "the marker stands on the deleted name's mark, the nearest change past the cut"
    );
    assert_eq!(
        drawn(&edited, 35..len),
        Clips {
            left: Some(hiding(&palette, painted_on(&edited, 23))),
            right: None,
        },
        "panned past `reconcile`, the left marker stands on its mark"
    );
    // An added line whose changed words all show when the cut takes its last two bytes.
    let (added, words) = painted_line(model, Column::Whole, "            .map(|(account, _)|");
    let len = added.shown.len();
    let changed_end = words.last().unwrap().end;
    assert!(changed_end + 2 <= len, "unchanged code ends the line");
    assert_eq!(
        drawn(&added, 0..changed_end),
        Clips {
            left: None,
            right: Some(ClipMark::quiet(&palette)),
        },
        "a cut that hides only unchanged code keeps the quiet marker"
    );
    assert_eq!(
        drawn(&added, 4..len),
        Clips::default(),
        "panned past only unchanged code, no marker shows"
    );
}

/// The changes a clip marker looks for come from the diff, not from how they are painted:
/// with token emphasis off, a removed line's changed words show no mark, and a cut that hides
/// them still stands on one.
#[test]
fn a_cut_says_so_without_token_emphasis() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = engine_diff(dir.path());
    host.update(|model| model.settings.appearance.applied.token_emphasis = false);
    let model = host.model();
    let palette = crate::paint::Palette::of(model);
    let (removed, words) = painted_line(
        model,
        Column::Whole,
        "        for (account, cents) in &self",
    );
    let word = words.last().unwrap().clone();
    assert_eq!(
        painted_on(&removed, word.start),
        None,
        "the word shows no mark"
    );
    let right = drawn(&removed, 0..word.start).right.unwrap();
    assert_eq!(right.color, palette.text);
    assert!(
        right
            .mark
            .is_some_and(|mark| Some(mark) != removed.background),
        "the marker stands on a mark"
    );
}

/// Side by side, each half of a row is cut and marked on its own, on its own change's mark.
#[test]
fn both_halves_of_a_cut_pair_say_so() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = engine_diff(dir.path());
    host.dispatch(Action::ToggleLayout);
    lay_out(&mut host);
    let model = host.model();
    let palette = crate::paint::Palette::of(model);
    for (column, start) in [
        (Column::Left, "    pub fn legacy_flush("),
        (Column::Right, "    pub fn reconcile("),
    ] {
        let (half, _) = painted_line(model, column, start);
        assert_eq!(
            drawn(&half, 0..10).right,
            Some(hiding(&palette, painted_on(&half, 11))),
            "the {column:?} half stands on its changed name's mark"
        );
    }
}

/// A cut says when it hides a change no mark shows, a whitespace change that is no re-indent or
/// a changed line ending, on both versions of the line and in each half side by side: the
/// marker stands on a mark. A cut that hides only unchanged text past such a change stays
/// quiet, and panning past it marks the left edge.
#[test]
fn a_cut_says_when_it_hides_an_unmarked_change() {
    let dir = tempfile::tempdir().unwrap();
    let base = formatdoc! {"
        one two  three four five six
        kept line
        nine ten eleven twelve{cr}
        kept line two
        fourteen fifteen sixteen
    ", cr = '\r'};
    let head = indoc! {"
        one two three four five six
        kept line
        nine ten eleven twelve
        kept line two
        fourteen fifteen sixteen"};
    let review = review_of(
        dir.path(),
        &[("notes.txt", base.as_str())],
        &[("notes.txt", head)],
    );
    let mut host = Host::open_with(review, whole_file());
    host.update(|model| model.show_file("notes.txt"));
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let (spaced, joined) = (
        "one two  three four five six",
        "one two three four five six",
    );
    // Each line whose ending changed, removed or added, as it shows.
    let endings = [
        (true, "nine ten eleven twelve␍"),
        (false, "nine ten eleven twelve"),
        (true, "fourteen fifteen sixteen"),
        (
            false,
            "fourteen fifteen sixteen  ⊘ no newline at end of file",
        ),
    ];
    for layout in [DiffLayout::Unified, DiffLayout::SideBySide] {
        if layout == DiffLayout::SideBySide {
            host.dispatch(Action::ToggleLayout);
            lay_out(&mut host);
        }
        let model = host.model();
        assert_eq!(model.rows.presentation.layout, layout);
        let palette = crate::paint::Palette::of(model);
        let marked = |clip: Option<ClipMark>| {
            clip.is_some_and(|clip| clip.color == palette.text && clip.mark.is_some())
        };
        let column = |old: bool| match layout {
            DiffLayout::Unified => Column::Whole,
            DiffLayout::SideBySide if old => Column::Left,
            DiffLayout::SideBySide => Column::Right,
        };
        let line = |old: bool, text: &str| painted_where(model, column(old), |line| line == text).0;
        for (old, text) in [(true, spaced), (false, joined)] {
            // The second space, and on the new line the place where it was, at byte 8.
            let line = line(old, text);
            let len = line.shown.len();
            assert!(
                marked(drawn(&line, 0..5).right),
                "{text:?} cut before its change"
            );
            assert_eq!(
                drawn(&line, 0..12).right,
                Some(ClipMark::quiet(&palette)),
                "{text:?} cut past its change"
            );
            assert!(
                marked(drawn(&line, 12..len).left),
                "{text:?} panned past its change"
            );
            assert_eq!(
                drawn(&line, 4..len).left,
                None,
                "{text:?} panned before its change"
            );
        }
        for (old, text) in endings {
            let line = line(old, text);
            assert!(
                marked(drawn(&line, 0..5).right),
                "{text:?} hides its changed ending"
            );
        }
    }
}

/// A cut that hides only unchanged text stays quiet beside a change no mark shows: a line
/// deleted whole above an edited line marks nothing on the line that stays, and a space added at
/// the end of a file without a final newline is no change of its unchanged ending, whose label a
/// cut may hide.
#[test]
fn a_cut_past_only_unchanged_text_stays_quiet_beside_an_unmarked_change() {
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[
            (
                "list.txt",
                indoc! {"
                    obsolete
                    alpha beta old gamma delta
                "},
            ),
            ("tail.txt", "alpha beta"),
        ],
        &[
            ("list.txt", "alpha beta new gamma delta\n"),
            ("tail.txt", "alpha beta "),
        ],
    );
    let mut host = Host::open_with(review, whole_file());
    let ending = "  ⊘ no newline at end of file";
    for layout in [DiffLayout::Unified, DiffLayout::SideBySide] {
        if layout == DiffLayout::SideBySide {
            host.dispatch(Action::ToggleLayout);
        }
        let column = |old: bool| match layout {
            DiffLayout::Unified => Column::Whole,
            DiffLayout::SideBySide if old => Column::Left,
            DiffLayout::SideBySide => Column::Right,
        };
        host.update(|model| model.show_file("list.txt"));
        host.dispatch(Action::FocusDiff);
        lay_out(&mut host);
        let model = host.model();
        let palette = crate::paint::Palette::of(model);
        // Unified, the line shows once, its edit marked; side by side, as the head's line.
        let (kept, marks) = painted_where(model, column(false), |line| {
            line.starts_with("alpha beta ") && line.ends_with("new gamma delta")
        });
        let (len, edited) = (kept.shown.len(), marks.last().unwrap().end);
        assert_eq!(
            drawn(&kept, 6..len).left,
            None,
            "{layout:?}: panned past `alpha`"
        );
        assert_eq!(
            drawn(&kept, 0..edited + 2).right,
            Some(ClipMark::quiet(&palette)),
            "{layout:?}: cut past the edit"
        );

        host.update(|model| model.show_file("tail.txt"));
        lay_out(&mut host);
        let model = host.model();
        let palette = crate::paint::Palette::of(model);
        let old = painted_where(model, column(true), |line| {
            line == format!("alpha beta{ending}")
        })
        .0;
        let label = "alpha beta  ⊘ no newline".len();
        assert_eq!(
            drawn(&old, 0..label).right,
            Some(ClipMark::quiet(&palette)),
            "{layout:?}: the label's end cut"
        );
        let right = drawn(&old, 0..5).right.unwrap();
        assert!(
            right.mark.is_some(),
            "{layout:?}: the place where the space went cut"
        );
    }
}

/// The file view shows moved code at both ends of a move, in the move's color: the moved lines
/// where they left, under their note, signed removed, and where they arrived the lines the move
/// kept, signed added, its edited line among them shown once, its edits marked.
#[test]
fn moved_code_shows_in_the_move_color() {
    use crate::paint::code::{At, code_cell};
    use crate::paint::{Palette, Piece};
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    let painted = |model: &Model| -> Vec<(rows::RowKind, bool, Option<crate::color::Hsla>, Piece)> {
        let palette = Palette::of(model);
        screen_rows(model)
            .filter_map(|(index, row)| {
                let cell = row.cells().next()?;
                let at = At {
                    line: &row,
                    column: Column::Whole,
                };
                let painted = code_cell(
                    model,
                    &palette,
                    at,
                    crate::paint::code::frame(model, index, at.line),
                    cell,
                );
                Some((cell.kind, cell.moved, painted.background, painted.sign))
            })
            .collect()
    };
    host.update(|model| model.show_file("src/report.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let model = host.model();
    let palette = Palette::of(model);
    let source = painted(model);
    assert!(
        source.iter().filter(|(_, moved, ..)| *moved).count() >= 10,
        "the moved lines show where they left"
    );
    for (kind, moved, background, shown) in &source {
        if *moved {
            assert_eq!(*kind, rows::RowKind::Removed);
            assert_eq!(*background, Some(palette.moved_line));
            assert_eq!(*shown, Piece::new("−", palette.moved_sign));
        }
    }

    host.update(|model| model.show_file("src/format.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let model = host.model();
    let target = painted(model);
    let kept: Vec<_> = target
        .iter()
        .filter(|(kind, moved, ..)| *moved && *kind == rows::RowKind::NestedSame)
        .collect();
    assert!(kept.len() >= 8, "the lines the move kept show in its color");
    for (.., shown) in kept {
        assert_eq!(*shown, Piece::new("+", palette.moved_sign));
    }
    // The edited line shows once among them, in the move's color, what it deleted shown
    // deleted on its mark and what it inserted marked.
    let (index, row) = screen_rows(model)
        .find(|(_, row)| {
            row.cells()
                .any(|cell| cell.moved && !cell.deleted.is_empty())
        })
        .expect("a line the move edited shows once");
    let cell = row.cells().next().unwrap();
    assert_eq!(cell.kind, rows::RowKind::NestedSame);
    assert_ne!(cell.highlights.len(), 0, "it inserted something");
    let at = At {
        line: &row,
        column: Column::Whole,
    };
    let painted = code_cell(
        model,
        &palette,
        at,
        crate::paint::code::frame(model, index, at.line),
        cell,
    );
    assert_eq!(painted.background, Some(palette.moved_line));
    assert_eq!(painted.sign, Piece::new("+", palette.moved_sign));
    // Whether every byte of `range` shows on a mark of `color`.
    let marked = |range: &std::ops::Range<usize>, color| {
        painted.layers.iter().flatten().any(|run| {
            run.range.start <= range.start
                && range.end <= run.range.end
                && run.style.background == Some(color)
        })
    };
    let (deleted, inserted) = (
        palette.mark(palette.removed_line, palette.kind_deleted),
        palette.mark(palette.added_line, palette.kind_added),
    );
    assert!(
        cell.deleted.iter().all(|range| marked(range, deleted)),
        "its deleted text shows on a removed line's red mark"
    );
    assert!(
        cell.highlights.iter().all(|range| marked(range, inserted)),
        "what it inserted shows on an added line's green mark, as a hunk's does"
    );
}

/// Enter on a hunk with two moves follows the first, and on that hunk again the second: every
/// move row's `⏎ follow` leads to its own move.
#[test]
fn enter_follows_each_move_of_a_hunk_in_turn() {
    let dir = tempfile::tempdir().unwrap();
    let lines: Vec<String> = (0..8)
        .map(|index| {
            format!("    let value_{index} = compute_value({index}, &inputs, &mut state);\n")
        })
        .collect();
    let prefix = indoc! {"
        // This unchanged line wraps before the two move notes.
        // Both belong to the same hunk.

        fn keep() {
    "};
    let review = review_of(
        dir.path(),
        &[
            ("a.rs", [prefix, &lines.concat(), "}\n"].concat()),
            ("b.rs", "fn b() {}\n".to_owned()),
            ("d.rs", "fn d() {}\n".to_owned()),
        ],
        &[
            ("a.rs", [prefix, "}\n"].concat()),
            ("b.rs", ["fn b() {}\n", &lines[0..3].concat()].concat()),
            ("d.rs", ["fn d() {}\n", &lines[5..8].concat()].concat()),
        ],
    );
    let mut settings = whole_file();
    settings.appearance.applied.wrap = true;
    let mut host = Host::open_with(review, settings);
    let mut followed = Vec::new();
    for _ in 0..3 {
        host.update(|model| model.show_file("a.rs"));
        host.dispatch(Action::FocusDiff);
        lay_out(&mut host);
        let first = host.model().hunk_rows[0].start;
        assert!(host.model().rows.line_at(first).unwrap() < first);
        host.update(|model| model.select_hunk(0));
        host.dispatch(Action::Activate);
        followed.push(host.model().shown_file().unwrap_or_default().to_owned());
    }
    assert_eq!(followed, ["b.rs", "d.rs", "b.rs"]);
}

/// Two blocks leave one hunk and arrive at the two ends of one tall hunk, in reverse order: Enter
/// on the source hunk follows each move in turn, and lands its note in view, not only the
/// hunk's start.
#[test]
fn enter_brings_the_followed_move_into_view() {
    let dir = tempfile::tempdir().unwrap();
    let lines: Vec<String> = (0..6)
        .map(|index| {
            format!("    let value_{index} = compute_value({index}, &inputs, &mut state);\n")
        })
        .collect();
    let between = (0..80)
        .map(|index| format!("    let added_{index} = fresh_value({index}, &inputs);\n"))
        .collect::<Vec<_>>()
        .concat();
    let review = review_of(
        dir.path(),
        &[
            ("a.rs", ["fn keep() {\n", &lines.concat(), "}\n"].concat()),
            ("b.rs", "fn b() {}\n".to_owned()),
        ],
        &[
            ("a.rs", ["fn keep() {\n", "}\n"].concat()),
            (
                "b.rs",
                [
                    "fn b() {}\n",
                    &lines[3..6].concat(),
                    &between,
                    &lines[0..3].concat(),
                ]
                .concat(),
            ),
        ],
    );
    let mut host = Host::open(review);
    // The first block, from line 2, arrives last.
    for (status, line) in [("Move 1/2", 2), ("Move 2/2", 5)] {
        host.update(|model| model.show_file("a.rs"));
        host.dispatch(Action::FocusDiff);
        lay_out(&mut host);
        host.update(|model| model.select_hunk(0));
        host.dispatch(Action::Activate);
        lay_out(&mut host);
        let model = host.model();
        assert_eq!(model.status(), status);
        assert_eq!(model.shown_file(), Some("b.rs"));
        let row = model
            .rows
            .all_rows()
            .iter()
            .position(|row| {
                row.note()
                    .and_then(|note| note.link.as_ref())
                    .is_some_and(|link| link.place.path == "a.rs" && link.place.line == line)
            })
            .unwrap();
        let screen = model.rows.screen_rows(row);
        assert!(
            crate::scroll::shows(
                &screen,
                model.diff_scroll.target(),
                model.grid().viewports.diff
            ),
            "{status}: the note, on screen rows {screen:?}, is in view"
        );
    }
}

#[test]
fn enter_brings_the_other_end_of_a_same_file_move_into_view() {
    use std::fmt::Write as _;

    let dir = tempfile::tempdir().unwrap();
    let moved = indoc! {"
        fn relocated(input: u64) -> u64 {
            let scaled = input.wrapping_mul(123);
            let shifted = scaled.rotate_left(7);
            shifted ^ 456
        }
    "};
    let mut between = String::new();
    for index in 0..100 {
        writeln!(between, "fn keep_{index}() -> u64 {{ {index} }}").unwrap();
    }
    let review = review_of(
        dir.path(),
        &[("a.rs", [moved, &between].concat())],
        &[("a.rs", [&between, moved].concat())],
    );
    let mut host = Host::open_with(review, whole_file());
    host.update(|model| model.show_file("a.rs"));
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);

    for (from, to) in [(0, 1), (1, 0)] {
        host.update(|model| model.select_hunk(from));
        host.dispatch(Action::Activate);
        lay_out(&mut host);

        let model = host.model();
        let unit = model.rows.hunks[to].unit;
        let row = model
            .rows
            .all_rows()
            .iter()
            .position(|row| row.unit == unit && row.note().is_some_and(|note| note.link.is_some()))
            .expect("the move note at the selected end");
        let screen = model.rows.screen_rows(row);
        assert!(
            scroll::shows(
                &screen,
                model.diff_scroll.target(),
                model.grid().viewports.diff
            ),
            "following hunk {from} shows the note at hunk {to} on screen rows {screen:?}"
        );
        assert_eq!(model.hunk().unwrap(), to);
    }
}

/// The demo's `line_error` leaves `mod config` for the file's top level, and its
/// `occupancy_line` ends up in `mod worker`, each where it stands as a module's closing brace
/// moves past it: re-indented in place, which is no move. Neither shows a move's note or color,
/// and each of their lines shows once, edited in place.
#[test]
fn a_rust_reindent_in_place_is_no_move() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("scheduler.rs"));
    lay_out(&mut host);
    let model = host.model();
    let notes: Vec<String> = model
        .rows
        .all_rows()
        .iter()
        .filter(|row| row.kind() == rows::RowKind::Moved)
        .map(|row| row.text().to_owned())
        .collect();
    assert!(notes.is_empty(), "{notes:?}");
    // Re-indented where they stand, every line shows once, as the code it now is.
    for text in ["reason: reason.into()", "still free"] {
        let shown: Vec<(rows::RowKind, bool)> = model
            .rows
            .all_rows()
            .iter()
            .filter_map(|row| row.cells().next())
            .filter(|cell| cell.text.contains(text))
            .map(|cell| (cell.kind, cell.moved))
            .collect();
        assert_eq!(shown, [(rows::RowKind::Edited, false)], "{text}");
    }
}

/// The demo's Python `spread` stays where it is as `def main():` moves above it, re-indented
/// into `main`: there it becomes a function of `main`, so the re-indent is a change to review,
/// and each of its lines shows once, the indentation it gained marked.
#[test]
fn a_python_reindent_shows_each_line_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("tools/stats.py"));
    lay_out(&mut host);
    let model = host.model();
    assert!(
        model
            .rows
            .all_rows()
            .iter()
            .all(|row| row.kind() != rows::RowKind::Moved)
    );
    let shown: Vec<(rows::RowKind, Vec<std::ops::Range<usize>>)> = model
        .rows
        .all_rows()
        .iter()
        .filter_map(|row| row.cells().next())
        .filter(|cell| cell.text.contains("return max(values) - min(values)"))
        .map(|cell| (cell.kind, cell.highlights.to_vec()))
        .collect();
    assert_eq!(
        shown,
        [(rows::RowKind::Edited, std::iter::once(4..8).collect())],
        "the line once, with its gained indentation marked"
    );
}

/// A copy hands the selected text to the clipboard and the primary selection, while a drag
/// only selects; a click that selects nothing copies nothing.
#[test]
fn selections_reach_the_clipboards() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let (row, line) = engine_line(&mut host);
    host.update(|model| model.press_text(text_press(row, 0)));
    host.update(|model| drag_to(model, TextPos { row, col: 4 }));
    host.update(release);
    assert!(host.copied.is_empty() && host.primary.is_empty());

    // Copying takes the text to both.
    host.present_current();
    host.dispatch(Action::Copy);
    assert_eq!(host.copied, [line[..4].to_owned()]);
    assert_eq!(host.primary, [line[..4].to_owned()]);
    assert_eq!(host.model().status(), "Copied 1 line");

    // A click without a drag leaves an empty selection, which reaches neither clipboard.
    host.update(|model| model.press_text(text_press(row, 2)));
    host.update(release);
    host.present_current();
    host.dispatch(Action::Copy);
    assert_eq!(host.copied.len(), 1);
}

/// A right click on text the frame painted as selected copies exactly what `y` copies, flash
/// and status included, and keeps the selection; a selected row across the width counts for a
/// selection in either half. It does nothing at all, not even say so, on nothing selected, for
/// a column the selection leaves out, for a frame painted before the selection changed, for a
/// caret, for the panes' selection under an open overlay, or with selecting off.
#[test]
fn a_right_click_copies_only_on_painted_selected_text() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let (row, _) = engine_line(&mut host);
    host.update(|model| model.notice("before"));
    host.update(|model| model.right_click(None));

    host.update(|model| model.press_text(text_press(row, 0)));
    host.update(|model| drag_to(model, TextPos { row, col: 4 }));
    host.update(release);
    let painted = host.model().selection().unwrap();
    let on = |column| {
        Some(SelectedText {
            selection: painted,
            column,
        })
    };
    host.update(|model| model.right_click(None));
    host.update(|model| model.right_click(on(Column::Left)));
    assert!(host.copied.is_empty() && host.primary.is_empty());
    assert_eq!(host.model().status(), "before");

    host.present_current();
    host.dispatch(Action::Copy);
    let by_y = std::mem::take(&mut host.copied);
    host.primary.clear();
    host.update(|model| model.notice("before"));
    host.update(|model| model.right_click(on(Column::Whole)));
    assert_eq!(host.copied, by_y);
    assert_eq!(host.primary, by_y);
    assert_eq!(host.model().status(), "Copied 1 line");
    assert!(host.model().flash_ends().is_some(), "the copy flashes");
    assert_eq!(
        host.model().selection(),
        Some(painted),
        "the selection stays"
    );

    host.update(|model| model.settings.mouse.select = false);
    host.update(|model| model.right_click(on(Column::Whole)));
    host.update(|model| model.settings.mouse.select = true);
    host.dispatch(Action::ToggleHelp);
    host.update(|model| model.right_click(on(Column::Whole)));
    host.present_current();
    host.dispatch(Action::CloseOverlay);
    assert_eq!(
        host.copied.len(),
        1,
        "with selecting off or under an overlay, nothing"
    );

    // A selection in the left half copies from its row across the width, and from its own
    // half, but never from the other half's line.
    host.update(|model| {
        model.press_text(TextPress {
            column: Column::Left,
            ..text_press(row, 0)
        });
    });
    host.update(|model| drag_to(model, TextPos { row, col: 3 }));
    host.update(release);
    let left = host.model().selection().unwrap();
    for (column, copies) in [
        (Column::Right, false),
        (Column::Whole, true),
        (Column::Left, true),
    ] {
        host.copied.clear();
        host.update(|model| {
            model.right_click(Some(SelectedText {
                selection: left,
                column,
            }));
        });
        assert_eq!(!host.copied.is_empty(), copies, "{column:?}");
    }

    // The frame that painted the first selection is stale once another shows, and a caret
    // paints nothing to click.
    host.copied.clear();
    host.primary.clear();
    host.update(|model| model.right_click(on(Column::Whole)));
    host.update(|model| model.press_text(text_press(row, 2)));
    host.update(release);
    let caret = host.model().selection().unwrap();
    host.update(|model| model.notice("before"));
    host.update(|model| {
        model.right_click(Some(SelectedText {
            selection: caret,
            column: Column::Whole,
        }));
    });
    assert!(host.copied.is_empty() && host.primary.is_empty());
    assert_eq!(host.model().status(), "before");
}

/// A copy flashes what it copied in the flash's tint, and keeps the model busy so a front end
/// draws the frame that ends it; the first frame after the flash's time paints the selection
/// again. A copy that copies nothing flashes nothing.
#[test]
fn a_copy_flashes_what_it_copied() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let (row, _) = engine_line(&mut host);
    lay_out(&mut host);
    let tint = |model: &Model| crate::paint::Palette::of(model).selection_tint(model);
    let palette = crate::paint::Palette::of(host.model());
    host.update(|model| model.press_text(text_press(row, 0)));
    host.update(|model| drag_to(model, TextPos { row, col: 4 }));
    host.update(release);
    assert!(!host.model().busy(), "nothing runs before the copy");
    assert_eq!(tint(host.model()), palette.selection);

    // The copy flashes until its time has passed, and the model is busy meanwhile.
    host.present_current();
    host.dispatch(Action::Copy);
    let ends = host.model().flash_ends().unwrap();
    assert_eq!(tint(host.model()), palette.copied);
    assert!(host.model().busy());
    let early = ends.checked_sub(Duration::from_millis(1)).unwrap();
    let running = host.update(|model| layout_frame(model, fixed_window(), early));
    assert!(running, "the frame before the end asks for the next");
    assert_eq!(tint(host.model()), palette.copied);
    let running = host.update(|model| layout_frame(model, fixed_window(), ends));
    assert!(!running);
    assert_eq!(host.model().flash_ends(), None);
    assert_eq!(tint(host.model()), palette.selection);
    assert!(!host.model().busy());

    // An empty selection and struck-out text alone copy nothing, so nothing flashes.
    host.update(|model| model.press_text(text_press(row, 2)));
    host.update(release);
    host.present_current();
    host.dispatch(Action::Copy);
    assert_eq!(host.model().flash_ends(), None);
    let (row, struck) = (0..host.model().rows.row_count())
        .find_map(|row| match &host.model().rows.row(row).unwrap().body {
            rows::Body::Code(cell) => Some((row, cell.deleted.first()?.clone())),
            rows::Body::Pair(_) | rows::Body::Note(_) => None,
        })
        .unwrap();
    let end = TextPos {
        row,
        col: struck.end,
    };
    host.update(|model| model.press_text(text_press(row, struck.start)));
    host.update(|model| drag_to(model, end));
    host.update(release);
    host.present_current();
    host.dispatch(Action::Copy);
    assert!(
        host.model()
            .status()
            .starts_with("Deleted text is not copied")
    );
    assert_eq!(host.model().flash_ends(), None);
    assert!(!host.model().busy());
}

/// The next input ends a copy's flash: a fold right after a copy moves other code into the
/// copied range, which must not show as copied.
#[test]
fn a_fold_ends_the_flash_of_a_copy() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let (row, _) = engine_line(&mut host);
    lay_out(&mut host);
    let palette = crate::paint::Palette::of(host.model());
    host.update(|model| model.press_text(text_press(row, 0)));
    host.update(|model| drag_to(model, TextPos { row, col: 4 }));
    host.update(release);
    host.present_current();
    host.dispatch(Action::Copy);
    assert!(host.model().flash_ends().is_some());

    host.present_current();
    host.dispatch(Action::ToggleFold);
    assert_eq!(host.model().flash_ends(), None);
    let model = host.model();
    assert_eq!(palette.selection_tint(model), palette.selection);
}

/// A removal and the re-indent after it both stand on the line the re-indent starts on; the
/// whole file opened from either marks that one there, acts on it, and returns to it.
#[test]
fn the_buffer_acts_on_the_hunk_it_was_opened_from() {
    let dir = tempfile::tempdir().unwrap();
    let base = indoc! {"
        a:
          gone: 1
          x: 1
          y: 2
    "};
    let head = indoc! {"
        a:
            x: 1
            y: 2
    "};
    let review = review_of(
        dir.path(),
        &[("config.yaml", base)],
        &[("config.yaml", head)],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("config.yaml"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    assert_eq!(
        host.model().rows.hunks.len(),
        2,
        "the removal and the re-indent"
    );
    for hunk in [0, 1] {
        host.update(|model| model.select_hunk(hunk));
        host.present_current();
        host.dispatch(Action::ToggleBuffer);
        lay_out(&mut host);
        let model = host.model();
        let buffer = model.buffer.as_ref().unwrap();
        assert_eq!(buffer.cursor.row, 1);
        let unit = model.rows.hunks[hunk].unit;
        let marker = if hunk == 0 {
            Marker::Removed(unit)
        } else {
            Marker::Added(unit)
        };
        assert_eq!(
            buffer.markers[1],
            Some(marker),
            "the gutter shows what Space acts on"
        );
        assert_eq!(model.buffer_hunk(), Some(hunk));
        host.present_current();
        host.dispatch(Action::ToggleBuffer);
        assert_eq!(
            host.model().hunk().unwrap(),
            hunk,
            "back at the hunk it was opened from"
        );
    }
}

/// A copy of the one character under the buffer's cursor flashes it, instead of hiding the
/// flash under the cursor's block; the block is back once the flash ends. A right click finds
/// the character selected only while it shows so, never under the block.
#[test]
fn a_copy_under_the_buffers_cursor_flashes() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    lay_out(&mut host);
    let press = TextPress {
        pane: Pane::Source,
        column: Column::Whole,
        pos: TextPos { row: 0, col: 0 },
        screen: 0,
        extend: false,
        target: None,
        pointer: pointer_at(0, 0),
    };
    host.update(|model| model.press_text(press));
    host.update(|model| drag_to(model, TextPos { row: 0, col: 1 }));
    host.update(release);
    let palette = crate::paint::Palette::of(host.model());
    let line = |model: &Model| {
        let lines = crate::paint::code::BufferLines::of(model, palette).unwrap();
        lines.line(0).unwrap()
    };
    let first = |model: &Model| {
        let runs = crate::paint::merge(1, &line(model).layers);
        runs.first().unwrap().style.background
    };
    assert!(line(host.model()).selected.is_empty(), "under the block");
    host.present_current();
    host.dispatch(Action::Copy);

    // The copied character shows the flash, not the cursor's block.
    assert_eq!(first(host.model()), Some(palette.copied));
    let character = 0..1;
    assert_eq!(line(host.model()).selected, [character]);
    let ends = host.model().flash_ends().unwrap();
    host.update(|model| layout_frame(model, fixed_window(), ends));
    // Then the cursor's block again.
    assert_eq!(first(host.model()), Some(palette.text));
    assert!(
        line(host.model()).selected.is_empty(),
        "under the block again"
    );
}

/// With `[tui.mouse] copy_on_select`, ending a drag copies what it selected, as `y` does.
#[test]
fn copy_on_select_copies_when_a_drag_ends() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = settings();
    settings.mouse.copy_on_select = true;
    let mut host = Host::open_with(demo(dir.path()), settings);
    let (row, line) = engine_line(&mut host);
    host.update(|model| model.press_text(text_press(row, 0)));
    host.update(|model| drag_to(model, TextPos { row, col: 4 }));
    host.update(release);
    assert_eq!(host.copied, [line[..4].to_owned()]);
    assert_eq!(host.primary, [line[..4].to_owned()]);
    assert_eq!(host.model().status(), "Copied 1 line");
}

/// With `[tui.mouse] navigate` off, a press in the diff still selects text but neither selects its
/// hunk nor opens a gap, and a click in the files moves nothing; the keys still do.
#[test]
fn without_navigate_a_press_only_selects() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = settings();
    settings.mouse.navigate = false;
    let mut host = Host::open_with(demo(dir.path()), settings);
    let (row, line) = engine_line(&mut host);
    host.present_current();
    host.dispatch(Action::FirstHunk);
    let hunk = host.model().hunk().unwrap();
    let other = (0..host.model().rows.row_count())
        .rev()
        .find(|&other| {
            host.model()
                .rows
                .row(other)
                .unwrap()
                .hunk
                .is_some_and(|found| found != hunk)
        })
        .unwrap();
    host.update(|model| model.press_text(text_press(other, 0)));
    assert_eq!(
        host.model().hunk().unwrap(),
        hunk,
        "the press selected no hunk"
    );
    host.update(|model| model.press_text(text_press(row, 0)));
    host.update(|model| drag_to(model, TextPos { row, col: 4 }));
    host.update(release);
    host.present_current();
    host.dispatch(Action::Copy);
    assert_eq!(host.copied, [line[..4].to_owned()]);

    host.present_current();
    host.dispatch(Action::FocusTree);
    host.present_current();
    host.dispatch(Action::FocusTree);
    let cursor = host.model().tree_cursor;
    host.update(|model| model.click_tree_row(cursor + 1, cursor + 1, 1));
    assert_eq!(host.model().tree_cursor, cursor, "the click moved nothing");
    host.present_current();
    host.dispatch(Action::NextFile);
    assert_ne!(host.model().tree_cursor, cursor, "the keys still move");
}

/// A file's change letter takes its change kind's color alone: a reviewed modified file's `M`
/// stays the modified color while its name turns the done green, and a moved or a
/// formatting-only file's letter is its kind's color too, never the move's or the quiet gray.
#[test]
fn change_letters_take_their_kind_color() {
    let dir = tempfile::tempdir().unwrap();
    let host = Host::open(demo(dir.path()));
    let model = host.model();
    let palette = crate::paint::Palette::of(model);
    let rows: Vec<_> = (0..model.visible_tree().len())
        .filter_map(|position| crate::paint::files::tree_row(model, &palette, position))
        .collect();
    let row = |name: &str| {
        rows.iter()
            .find(|row| row.name.text == name)
            .unwrap_or_else(|| panic!("the demo's {name} shows"))
    };
    let reviewed = row("lib.rs");
    assert_eq!(reviewed.marker.text, "M");
    assert_eq!(
        reviewed.name.color, palette.accepted,
        "its name shows it reviewed"
    );
    assert_eq!(reviewed.marker.color, palette.kind_modified);
    // `hash.rs` is moved and `parser.rs` reformatted only.
    assert_eq!(row("hash.rs").marker.color, palette.kind_added);
    assert_eq!(row("parser.rs").marker.color, palette.kind_modified);
}

/// The bold name, the row's fill and its accent bar follow the file whose diff shows: the
/// cursor's tint while the tree has the keys, a fainter one while the diff does, and the bar
/// at the row's edge either way.
#[test]
fn the_current_file_stands_out_in_the_tree_while_reviewing_its_diff() {
    use crate::paint::files::tree_row;
    use crate::paint::{Palette, Weight};

    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    lay_out(&mut host);

    let row = |model: &Model, path: &str| {
        let position = model
            .visible_tree()
            .iter()
            .position(|&index| model.tree[index].path == path)
            .unwrap();
        tree_row(model, &Palette::of(model), position).unwrap()
    };
    let palette = Palette::of(host.model());
    let engine = row(host.model(), "src/engine.rs");
    assert_eq!(engine.background, Some(palette.cursor));
    assert!(engine.edge.is_some(), "the shown file's row is marked");
    host.dispatch(Action::FocusDiff);
    assert_eq!(host.model().mode, Mode::Diff);

    let engine = row(host.model(), "src/engine.rs");
    assert_eq!(engine.name.weight, Weight::Bold);
    assert_eq!(engine.background, Some(palette.shown_cursor));
    assert!(
        engine.edge.is_some(),
        "still marked while the diff has the keys"
    );
    let other = row(host.model(), "src/lib.rs");
    assert_eq!((other.background, other.edge), (None, None));

    host.update(|model| model.show_file("src/lib.rs"));
    let model = host.model();
    let previous = row(model, "src/engine.rs");
    assert_eq!(previous.name.weight, Weight::Regular);
    assert_eq!((previous.background, previous.edge), (None, None));
    let current = row(model, "src/lib.rs");
    assert_eq!(current.name.weight, Weight::Bold);
    assert!(current.edge.is_some());
}

/// The tree's rows as a front end draws them from the top: the indent, the marker and the name.
fn drawn_tree(model: &Model) -> Vec<String> {
    let palette = crate::paint::Palette::of(model);
    (0..model.visible_tree().len())
        .filter_map(|position| crate::paint::files::tree_row(model, &palette, position))
        .map(|row| {
            let indent = " ".repeat(row.depth * 2);
            format!(" {indent}{} {}", row.marker.text, row.name.text)
        })
        .collect()
}

/// `rows` as a front end hands them over, drawn from the top of their pane.
fn from_top(rows: Vec<String>) -> DrawnText {
    DrawnText {
        first: 0,
        rows: rows
            .into_iter()
            .map(|text| DrawnRow { text, value: None })
            .collect(),
    }
}

/// A press at byte `col` of row `row` of `pane`, around the lists.
fn around_press(pane: Pane, row: usize, col: usize) -> TextPress {
    TextPress {
        pane,
        column: Column::Whole,
        pos: TextPos { row, col },
        screen: row,
        extend: false,
        target: None,
        pointer: pointer_at(row, col),
    }
}

/// The pointer over byte `col` of row `row`, now, a cell a byte as on a terminal.
fn pointer_at(row: usize, col: usize) -> Pointer {
    let cell = |at: usize| f32::from(u16::try_from(at).unwrap());
    Pointer {
        x: cell(col),
        y: cell(row),
        time: Instant::now(),
    }
}

/// The pointer moves to `pos` with the button down.
fn drag_to(model: &mut Model, pos: TextPos) {
    model.drag_text(pointer_at(pos.row, pos.col), Some(Reach::to(pos)));
}

/// The button comes up where the pointer is, at the head of the selection the press made, over
/// nothing a click acts on.
fn release(model: &mut Model) {
    let head = model
        .selection()
        .map_or(TextPos { row: 0, col: 0 }, |selection| selection.head);
    model.release_text(pointer_at(head.row, head.col), None);
}

/// The button comes up where `press` went down, over what it went down on.
fn release_on(model: &mut Model, press: &TextPress) {
    model.release_text(press.pointer, press.target.as_ref());
}

/// Clicks `press` `times` times in a row on one spot, each press coming up where it went
/// down, the last a double click when `times` is 2.
fn click_times(host: &mut Host, press: &TextPress, times: usize) {
    for _ in 0..times {
        host.update(|model| model.press_text(press.clone()));
        host.update(|model| release_on(model, press));
    }
}

/// Selects from byte `from` to byte `to` of row `row` of `pane` with a press and a drag, and
/// copies the selection.
fn select_around(host: &mut Host, pane: Pane, row: usize, from: usize, to: usize) {
    host.update(|model| model.press_text(around_press(pane, row, from)));
    host.update(|model| drag_to(model, TextPos { row, col: to }));
    host.update(release);
    host.present_current();
    host.dispatch(Action::Copy);
}

/// Text around the lists selects as the code does and copies as the front end handed it over:
/// a tree name, the header's path and a bar's value, and a drag across rows copies them whole,
/// glyphs and all. A press in the tree also shows the file pressed. review-tui's
/// `a_drag_over_the_panes_copies_what_shows` checks the same from its screen.
#[test]
fn text_around_the_lists_copies_as_handed_over() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let tree = drawn_tree(host.model());
    host.update(|model| model.show_text(Pane::Tree, from_top(tree.clone())));
    let row = tree
        .iter()
        .position(|row| row.ends_with(" engine.rs"))
        .unwrap();
    let name = tree[row].len() - "engine.rs".len();
    select_around(&mut host, Pane::Tree, row, name, tree[row].len());
    assert_eq!(host.copied.last().unwrap(), "engine.rs");
    assert_eq!(host.model().shown_file(), Some("src/engine.rs"));

    let header = "M  src/engine.rs › fn apply   +12  −3";
    host.update(|model| model.show_text(Pane::Header, from_top(vec![header.to_owned()])));
    select_around(&mut host, Pane::Header, 0, 3, 16);
    assert_eq!(host.copied.last().unwrap(), "src/engine.rs");

    let bars = ["Copied 1 line", "Revision 2 of 3 · updated now"];
    host.update(|model| model.show_text(Pane::Bars, from_top(bars.map(str::to_owned).to_vec())));
    select_around(&mut host, Pane::Bars, 1, 9, 10);
    assert_eq!(host.copied.last().unwrap(), "2");

    // A drag across two rows takes them whole, as drawn.
    host.update(|model| model.press_text(around_press(Pane::Tree, 0, 0)));
    let end = TextPos {
        row: 1,
        col: tree[1].len(),
    };
    host.update(|model| drag_to(model, end));
    host.present_current();
    host.dispatch(Action::Copy);
    assert_eq!(host.copied.last().unwrap(), &tree[..2].join("\n"));
}

/// A double click on a tree row copies the row's name from the tree, wherever on the row and
/// though none of the name shows: on a folder, which it folds once it is a double click, and on
/// a file, where a single press only puts the cursor.
#[test]
fn a_double_click_on_a_tree_row_copies_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let folder = folder_at(host.model(), "src");
    let mut tree = drawn_tree(host.model());
    let file = tree
        .iter()
        .position(|row| row.ends_with(" ci.yaml"))
        .unwrap();
    // A pane too narrow for any of the name.
    let shown = tree[file].len() - " ci.yaml".len();
    tree[file].truncate(shown);
    host.update(|model| model.show_text(Pane::Tree, from_top(tree.clone())));
    host.update(|model| model.press_text(around_press(Pane::Tree, folder, 2)));
    assert!(
        host.model().tree_collapsed.is_empty(),
        "a press does not fold"
    );
    assert_eq!(host.model().tree_node().unwrap().path, "src");
    // On the folder's arrow
    click_times(&mut host, &around_press(Pane::Tree, folder, 2), 2);
    assert!(
        host.model().tree_collapsed.contains("src"),
        "a double click folds"
    );
    assert_eq!(host.copied, ["src".to_owned()]);

    // On the file's change letter, all that shows of its row
    host.update(|model| model.tree_fold_all(false));
    let file_press = around_press(Pane::Tree, file, tree[file].len() - 1);
    click_times(&mut host, &file_press, 2);
    assert_eq!(host.copied, ["src".to_owned(), "ci.yaml".to_owned()]);
    assert_eq!(host.primary, ["src".to_owned(), "ci.yaml".to_owned()]);
    assert_eq!(host.model().status(), "Copied 1 line");
}

/// A second press on a tree row that turns into a drag is no double click: it copies nothing
/// and selects from where it went down.
#[test]
fn a_second_press_dragged_on_a_tree_row_copies_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = settings();
    settings.mouse.copy_on_select = false;
    let mut host = Host::open_with(demo(dir.path()), settings);
    let tree = drawn_tree(host.model());
    host.update(|model| model.show_text(Pane::Tree, from_top(tree.clone())));
    let row = tree
        .iter()
        .position(|row| row.ends_with(" engine.rs"))
        .unwrap();
    let press = around_press(Pane::Tree, row, tree[row].len() - 4);
    click_times(&mut host, &press, 1);
    host.update(|model| model.press_text(press.clone()));
    let end = TextPos {
        row,
        col: tree[row].len(),
    };
    host.update(|model| drag_to(model, end));
    host.update(release);
    assert!(host.copied.is_empty(), "{:?}", host.copied);
    assert_eq!(host.model().selected_text().as_deref(), Some("e.rs"));
}

/// A double click whose button comes up over another tree node, as a scroll of the tree while
/// it is down moves one there, does nothing: no diff opens and nothing is copied.
#[test]
fn a_double_click_on_a_tree_row_scrolled_away_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let tree = drawn_tree(host.model());
    host.update(|model| model.show_text(Pane::Tree, from_top(tree.clone())));
    let row = tree
        .iter()
        .position(|row| row.ends_with(" engine.rs"))
        .unwrap();
    let press = around_press(Pane::Tree, row, tree[row].len() - 1);
    click_times(&mut host, &press, 1);
    host.update(|model| model.press_text(press.clone()));
    host.update(|model| model.scroll_list_by(List::Tree, 1.0));
    assert_eq!(host.model().list_scroll(List::Tree).unwrap().offset(), 1.0);
    host.update(|model| release_on(model, &press));
    assert_eq!(host.model().mode, Mode::Tree, "no diff opens");
    assert!(host.copied.is_empty(), "{:?}", host.copied);
}

/// A double click outside the code selects and copies the run of non-space text under it, so
/// a path, a branch or a pull request's number comes whole; in the code it copies a word.
#[test]
fn a_double_click_copies_the_value_under_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let header = "M  crates/review-ui/src/model/select.rs › fn copy   +12  −3";
    host.update(|model| model.show_text(Pane::Header, from_top(vec![header.to_owned()])));
    click_times(&mut host, &around_press(Pane::Header, 0, 20), 2);
    assert_eq!(
        host.copied.last().unwrap(),
        "crates/review-ui/src/model/select.rs"
    );

    let bars = vec!["feat/select-copy · Revision 2 of 3".to_owned()];
    host.update(|model| model.show_text(Pane::Bars, from_top(bars)));
    click_times(&mut host, &around_press(Pane::Bars, 0, 8), 2);
    assert_eq!(host.copied.last().unwrap(), "feat/select-copy");

    let (row, line) = engine_line(&mut host);
    assert_eq!(line, "        self.balances.iter()");
    click_times(&mut host, &text_press(row, 15), 2);
    assert_eq!(host.copied.last().unwrap(), "balances");
    assert_eq!(host.primary.last().unwrap(), "balances");

    host.dispatch(Action::ToggleOverview);
    let overview = vec!["#128 Split ledger helpers".to_owned()];
    host.update(|model| model.show_text(Pane::Overlay, from_top(overview)));
    click_times(&mut host, &around_press(Pane::Overlay, 0, 1), 2);
    assert_eq!(host.copied.last().unwrap(), "#128");
}

/// A path that shows shortened copies whole on a double click or a drag over all of it, and
/// as shown on a drag over part of it. The same text standing for another path is other text,
/// so a selection of the first ends once the second shows there.
#[test]
fn a_shortened_path_copies_whole_while_it_shows() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let header = |whole: &str| DrawnText {
        first: 0,
        rows: vec![DrawnRow {
            text: "M  c/r/select.rs  +1".to_owned(),
            value: Some(Value {
                bytes: 3..16,
                whole: whole.to_owned(),
            }),
        }],
    };
    let path = "crates/review-ui/select.rs";
    host.update(|model| model.show_text(Pane::Header, header(path)));
    click_times(&mut host, &around_press(Pane::Header, 0, 5), 2);
    select_around(&mut host, Pane::Header, 0, 7, 16);
    select_around(&mut host, Pane::Header, 0, 3, 16);
    assert_eq!(host.copied, [path, "select.rs", path]);

    // The next file's path shows alike.
    let other = "crates/review-tui/select.rs";
    assert!(host.update(|model| model.show_text(Pane::Header, header(other))));
    assert_eq!(host.model().selected_text(), None);
}

/// In a folder's diff, a double click on the row naming a file copies its path whole, and one
/// on the header naming the folder copies the folder, as in the tree and the file header; a
/// code row still gives a word.
#[test]
fn a_double_click_copies_a_folders_and_its_files_paths_whole() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let native = folder_at(host.model(), "native");
    host.update(|model| model.tree_move_to(native));
    lay_out(&mut host);
    let model = host.model();
    assert_eq!(model.folder(), Some("native"));
    let row = model
        .rows
        .all_rows()
        .iter()
        .position(|row| {
            row.kind() == rows::RowKind::FileHeader
                && row
                    .note()
                    .is_some_and(|note| note.text == "native/bridge.cpp")
        })
        .expect("the folder's diff names bridge.cpp");
    let screen = model.rows.screen_rows(row).start;
    // On `bridge`, where a word would stop at the `/` and the `.`.
    let pos = model
        .diff_pos(
            &model.rows.row_on_screen(screen).unwrap(),
            Column::Whole,
            Hit::Byte("native/br".len()),
        )
        .unwrap();
    click_times(
        &mut host,
        &TextPress {
            pos,
            screen,
            ..text_press(row, pos.col)
        },
        2,
    );
    assert_eq!(host.copied, ["native/bridge.cpp".to_owned()]);
    assert_eq!(host.primary, ["native/bridge.cpp".to_owned()]);
    assert_eq!(host.model().status(), "Copied 1 line");

    let header = vec!["native/  3 files   +21  −16".to_owned()];
    host.update(|model| model.show_text(Pane::Header, from_top(header)));
    click_times(&mut host, &around_press(Pane::Header, 0, 2), 2);
    assert_eq!(host.copied.last().unwrap(), "native/");

    let model = host.model();
    let code = (0..model.rows.row_count())
        .find(|&row| {
            model
                .copyable(Pane::Diff, Column::Whole, row)
                .is_some_and(|code| code == "#include <cstddef>")
        })
        .expect("bridge.cpp includes cstddef");
    let screen = model.rows.screen_rows(code).start;
    click_times(
        &mut host,
        &TextPress {
            screen,
            ..text_press(code, "#include <cs".len())
        },
        2,
    );
    assert_eq!(host.copied.last().unwrap(), "cstddef");
}

/// A double click on one of the diff's own rows takes the value under it in the text the
/// frame drew there, which for a rename's title row is what it says rather than the note behind
/// it; that selection lasts only while the frames draw the same text there, while the drawn
/// text never drops a selection of code.
#[test]
fn a_double_click_on_a_diff_row_copies_what_it_shows() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/compat.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let model = host.model();
    let row = model
        .rows
        .all_rows()
        .iter()
        .position(|row| {
            row.note()
                .is_some_and(|note| note.text.starts_with("renamed from"))
        })
        .expect("the rename has a title row");
    let shown = "renamed from src/legacy.rs to src/compat.rs";
    let mut drawn = vec![String::new(); row + 1];
    drawn[row] = shown.to_owned();
    host.update(|model| model.show_text(Pane::Diff, from_top(drawn)));
    assert_eq!(
        host.model().copyable(Pane::Diff, Column::Whole, row),
        Some(shown)
    );
    let screen = host.model().rows.screen_rows(row).start;
    let at = |text: &str| shown.find(text).unwrap();
    let on_title = |col| TextPress {
        screen,
        ..text_press(row, col)
    };
    for (col, value) in [
        (at("legacy"), "src/legacy.rs"),
        (at("compat") + 2, "src/compat.rs"),
        (at("renamed"), "renamed"),
    ] {
        click_times(&mut host, &on_title(col), 2);
        assert_eq!(host.copied.last().unwrap(), value);
    }

    // The next frame draws the same text, and the selection stays; once the row's text moves,
    // as when the diff pans, or is no longer drawn, its bytes would name other text, and it
    // goes.
    let redraw = |host: &mut Host, text: Option<&str>| {
        let mut drawn = vec![String::new(); row + 1];
        if let Some(text) = text {
            drawn[row] = text.to_owned();
        }
        host.update(|model| model.show_text(Pane::Diff, from_top(drawn)))
    };
    assert!(!redraw(&mut host, Some(shown)));
    assert_eq!(host.model().selected_text().as_deref(), Some("renamed"));
    assert!(redraw(&mut host, Some(&shown[4..])));
    assert_eq!(host.model().selected_text(), None, "a panned row drops it");
    redraw(&mut host, Some(shown));
    click_times(&mut host, &on_title(at("renamed")), 2);
    assert!(!redraw(&mut host, Some(shown)));
    host.update(|model| model.show_text(Pane::Diff, from_top(Vec::new())));
    assert_eq!(
        host.model().selected_text(),
        None,
        "a row scrolled away drops it"
    );
    // `z a` folds the hunk, whose fold row takes its title's row, and the frame then draws
    // other text there.
    redraw(&mut host, Some(shown));
    click_times(&mut host, &on_title(at("renamed")), 2);
    host.present_current();
    host.dispatch(Action::ToggleFold);
    lay_out(&mut host);
    assert_eq!(
        host.model().rows.row(row).unwrap().kind(),
        rows::RowKind::Fold,
        "the hunk folded"
    );
    assert!(
        host.model().selection().is_some(),
        "until the next frame, whose text drops it"
    );
    assert!(redraw(
        &mut host,
        Some("renamed from src/legacy.rs to src/compat.rs · to review")
    ));
    assert_eq!(
        host.model().selected_text(),
        None,
        "a row whose text changed, as a folded hunk's row, drops it"
    );

    let (code, _) = engine_line(&mut host);
    click_times(&mut host, &text_press(code, 0), 3);
    let selected = host.model().selected_text();
    assert!(selected.is_some());
    host.update(|model| model.show_text(Pane::Diff, from_top(Vec::new())));
    assert_eq!(
        host.model().selected_text(),
        selected,
        "code stays selected"
    );
}

/// A double click selects and copies only text it is on: on the spaces of a bar, and on an
/// annotation of the diff, which has no byte under the pointer, it selects nothing, so even
/// with `copy_on_select` its release copies nothing.
#[test]
fn a_double_click_off_text_copies_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = settings();
    settings.mouse.copy_on_select = true;
    let mut host = Host::open_with(demo(dir.path()), settings);
    let double_click = |host: &mut Host, press: TextPress| {
        click_times(host, &press, 2);
        assert_eq!(host.model().selected_text(), None, "{press:?}");
    };

    let bars = vec!["feat/select-copy  Revision 2 of 3".to_owned()];
    host.update(|model| model.show_text(Pane::Bars, from_top(bars)));
    double_click(&mut host, around_press(Pane::Bars, 0, 17));

    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let model = host.model();
    let note = (0..model.rows.screen_len())
        .find(|&screen| {
            let row = model.rows.row_on_screen(screen).unwrap();
            matches!(&row.body, rows::Body::Note(note) if note.kind != rows::RowKind::Gap)
        })
        .expect("the diff has an annotation");
    let pos = model
        .diff_pos(
            &model.rows.row_on_screen(note).unwrap(),
            Column::Whole,
            Hit::End,
        )
        .unwrap();
    double_click(
        &mut host,
        TextPress {
            pos,
            screen: note,
            ..text_press(pos.row, pos.col)
        },
    );

    assert!(
        host.copied.is_empty() && host.primary.is_empty(),
        "{:?}",
        host.copied
    );
}

/// A press just below the last tree row a frame drew lands on nothing: no file shows and no
/// selection starts, even where the tree's rows on screen start further down.
#[test]
fn a_press_below_the_last_tree_row_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let tree = drawn_tree(host.model());
    let drawn = DrawnText {
        first: 2,
        ..from_top(tree[2..6].to_vec())
    };
    host.update(|model| model.show_text(Pane::Tree, drawn));
    let (cursor, shown) = (
        host.model().tree_cursor,
        host.model().shown_file().map(str::to_owned),
    );
    click_times(&mut host, &around_press(Pane::Tree, 6, 0), 2);
    assert_eq!(host.model().tree_cursor, cursor);
    assert_eq!(host.model().shown_file().map(str::to_owned), shown);
    assert!(host.model().tree_collapsed.is_empty());
    assert_eq!(host.model().selection(), None);
}

/// While an overlay is open, copying takes only a selection in it, whichever overlay it is: a
/// tree selection hidden under it copies nothing, and the overlay's own copies; once it
/// closes, its selection copies nothing either.
#[test]
fn an_overlay_copies_only_its_own_selection() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let tree = drawn_tree(host.model());
    for (open, close) in [
        (Action::ToggleHelp, Action::CloseOverlay),
        (Action::ToggleOverview, Action::CloseOverlay),
        (Action::FindFiles, Action::PickerClose),
        (Action::OpenSettings, Action::SettingsClose),
    ] {
        host.update(|model| model.show_text(Pane::Tree, from_top(tree.clone())));
        host.update(|model| model.press_text(around_press(Pane::Tree, 0, 0)));
        host.update(|model| drag_to(model, TextPos { row: 0, col: 3 }));
        host.dispatch(open);
        assert!(host.model().overlay.is_some(), "{open:?}");
        host.present_current();
        host.dispatch(Action::Copy);
        assert!(host.copied.is_empty(), "{open:?}: {:?}", host.copied);
        assert!(host.model().status().starts_with("Nothing selected"));

        let overlay = vec!["#128 Split ledger helpers".to_owned()];
        host.update(|model| model.show_text(Pane::Overlay, from_top(overlay)));
        select_around(&mut host, Pane::Overlay, 0, 5, 10);
        assert_eq!(host.copied, ["Split".to_owned()], "{open:?}");
        host.copied.clear();
        host.dispatch(close);
        assert_eq!(host.model().overlay, None, "{close:?}");
        host.present_current();
        host.dispatch(Action::Copy);
        assert!(host.copied.is_empty(), "{open:?}: {:?}", host.copied);
    }
}

/// Closing an overlay or opening another ends its selection along with its text, so the
/// settings opened right after the cheat sheet closes, before any frame, as when a terminal
/// hands over `Esc , y` at once, copy nothing of the sheet.
#[test]
fn a_new_overlay_never_copies_the_last_ones_selection() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::ToggleHelp);
    let sheet = vec!["Ctrl+P  find a file by name".to_owned()];
    host.update(|model| model.show_text(Pane::Overlay, from_top(sheet)));
    click_times(&mut host, &around_press(Pane::Overlay, 0, 1), 2);
    assert_eq!(host.copied, ["Ctrl+P".to_owned()]);

    host.present_current();
    host.dispatch(Action::CloseOverlay);
    host.dispatch(Action::OpenSettings);
    host.present_current();
    host.dispatch(Action::Copy);
    assert_eq!(host.copied, ["Ctrl+P".to_owned()], "nothing more is copied");
    assert_eq!(host.model().selection(), None);
    assert_eq!(host.model().drawn(Pane::Overlay), None);
}

/// A press on `clickable` at byte `col` of row `row` of the overlay.
fn click_press(clickable: Clickable, row: usize, col: usize) -> TextPress {
    TextPress {
        target: Some(clickable),
        ..around_press(Pane::Overlay, row, col)
    }
}

/// A click on a setting applies it once the button comes up where it went down. A drag over it
/// selects its text and applies nothing, even one that comes back to where it began, and is no
/// first click of a double click; neither is a press that a redraw or an unseen release ends.
/// A double click copies the value under it, and its status says so after the button comes up.
#[test]
fn a_click_applies_a_setting_and_a_drag_only_selects() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(Model::open_settings);
    let rows = vec!["  off   approve nothing automatically".to_owned()];
    host.update(|model| model.show_text(Pane::Overlay, from_top(rows.clone())));
    let off = || Clickable::Setting(settings::Choice::AutoApprove(false));
    assert_eq!(host.model().auto_approved(), 10);

    host.update(|model| model.press_text(click_press(off(), 0, 2)));
    host.update(|model| drag_to(model, TextPos { row: 0, col: 5 }));
    host.update(release);
    assert_eq!(host.model().auto_approved(), 10, "a drag applies nothing");
    host.present_current();
    host.dispatch(Action::Copy);
    assert_eq!(host.copied, ["off".to_owned()]);

    // Back where it began, a drag is still a drag, and the press after it a first click.
    host.update(|model| model.press_text(click_press(off(), 0, 3)));
    host.update(|model| drag_to(model, TextPos { row: 0, col: 5 }));
    host.update(|model| drag_to(model, TextPos { row: 0, col: 3 }));
    host.update(release);
    assert_eq!(
        host.model().auto_approved(),
        10,
        "a drag back applies nothing"
    );
    host.update(|model| model.press_text(click_press(off(), 0, 3)));
    assert_eq!(host.copied, ["off".to_owned()], "no double click");

    // A press that the redraw or a release the front end never saw ends clicks nothing.
    host.update(|model| model.show_text(Pane::Overlay, from_top(vec!["  on".to_owned()])));
    host.update(release);
    host.update(|model| model.show_text(Pane::Overlay, from_top(rows.clone())));
    host.update(|model| model.press_text(click_press(off(), 0, 3)));
    host.update(Model::cancel_press);
    host.update(release);
    assert_eq!(
        host.model().auto_approved(),
        10,
        "an ended press applies nothing"
    );

    let click = click_press(off(), 0, 3);
    host.update(|model| model.press_text(click.clone()));
    host.update(|model| release_on(model, &click));
    assert_eq!(host.model().auto_approved(), 0, "a click applies it");

    // The second press copies nothing until it is a click.
    host.update(|model| model.show_text(Pane::Overlay, from_top(rows)));
    host.update(|model| model.press_text(click.clone()));
    assert_eq!(host.copied, ["off".to_owned()], "not at the press");
    host.update(|model| release_on(model, &click));
    assert_eq!(host.copied, ["off".to_owned(), "off".to_owned()]);
    assert_eq!(host.model().status(), "Copied 1 line");
}

/// A click acts on the setting it went down on only when the button comes up over that same
/// setting, as the frame shows it then: a setting scrolled away from under the held button,
/// or one the pointer slid onto, is no click.
#[test]
fn a_click_acts_only_on_the_target_under_its_release() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = settings();
    settings.mouse.select = false;
    let mut host = Host::open_with(demo(dir.path()), settings);
    host.update(Model::open_settings);
    let rows = vec!["  off   approve nothing automatically".to_owned()];
    host.update(|model| model.show_text(Pane::Overlay, from_top(rows)));
    let off = click_press(
        Clickable::Setting(settings::Choice::AutoApprove(false)),
        0,
        3,
    );
    let on = Clickable::Setting(settings::Choice::AutoApprove(true));

    host.update(|model| model.press_text(off.clone()));
    host.update(|model| model.release_text(off.pointer, Some(&on)));
    host.update(|model| model.press_text(off.clone()));
    host.update(|model| model.release_text(off.pointer, None));
    assert_eq!(host.model().auto_approved(), 10, "no click on another");

    host.update(|model| model.press_text(off.clone()));
    host.update(|model| release_on(model, &off));
    assert_eq!(host.model().auto_approved(), 0);
}

/// A press that extends a selection, as Shift does, selects and never clicks: it applies no
/// setting, and with copy-on-select copies what it selected.
#[test]
fn a_shift_click_only_extends_the_selection() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = settings();
    settings.mouse.copy_on_select = true;
    let mut host = Host::open_with(demo(dir.path()), settings);
    host.update(Model::open_settings);
    let rows = vec![
        "  on    approve what is safe".to_owned(),
        "  off   approve nothing automatically".to_owned(),
    ];
    host.update(|model| model.show_text(Pane::Overlay, from_top(rows)));
    host.update(|model| model.press_text(around_press(Pane::Overlay, 0, 2)));
    host.update(|model| drag_to(model, TextPos { row: 0, col: 4 }));
    host.update(release);
    assert_eq!(host.copied, ["on".to_owned()]);

    let extend = TextPress {
        extend: true,
        ..click_press(
            Clickable::Setting(settings::Choice::AutoApprove(false)),
            1,
            5,
        )
    };
    host.update(|model| model.press_text(extend.clone()));
    host.update(|model| release_on(model, &extend));
    assert_eq!(
        host.model().auto_approved(),
        10,
        "the setting is not applied"
    );
    let extended = indoc! {"
        on    approve what is safe
          off"};
    assert_eq!(host.copied.last().unwrap(), extended);
}

/// Two clicks make a double click only when the second comes soon after the first, on the
/// same spot: a slow second click or one beside the first is a first click again.
#[test]
fn a_double_click_takes_two_quick_clicks_on_one_spot() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let header = "M  src/engine.rs › fn apply   +12  −3";
    host.update(|model| model.show_text(Pane::Header, from_top(vec![header.to_owned()])));
    let press = around_press(Pane::Header, 0, 5);
    host.update(|model| model.press_text(press.clone()));
    host.update(|model| release_on(model, &press));
    let late = Pointer {
        time: press.pointer.time + Duration::from_millis(500),
        ..press.pointer
    };
    host.update(|model| {
        model.press_text(TextPress {
            pointer: late,
            ..press.clone()
        });
    });
    host.update(|model| model.release_text(late, None));
    assert!(
        host.copied.is_empty(),
        "a slow second click: {:?}",
        host.copied
    );

    let beside = around_press(Pane::Header, 0, 6);
    host.update(|model| model.press_text(beside.clone()));
    host.update(|model| release_on(model, &beside));
    assert!(host.copied.is_empty(), "a click beside: {:?}", host.copied);

    // A double click selects and copies once its second click is one, as the button comes
    // up.
    host.update(|model| model.press_text(beside.clone()));
    assert!(
        host.copied.is_empty(),
        "not at the press: {:?}",
        host.copied
    );
    host.update(|model| release_on(model, &beside));
    assert_eq!(host.copied, ["src/engine.rs".to_owned()]);

    // A new series, long after: its second press dragged away is no double click.
    let (first, second) = (later(&beside, 2_000), later(&beside, 2_100));
    host.update(|model| model.press_text(first.clone()));
    host.update(|model| release_on(model, &first));
    host.update(|model| model.press_text(second));
    host.update(|model| drag_to(model, TextPos { row: 0, col: 9 }));
    host.update(release);
    assert_eq!(host.copied.len(), 1, "{:?}", host.copied);
}

/// A change that drops the selection, as `n` showing the next file does, ends the press that
/// put its caret: the second click of a double click held across it copies nothing of the
/// file shown then when the button comes up.
#[test]
fn a_double_click_held_across_the_next_file_copies_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let (row, line) = engine_line(&mut host);
    assert_eq!(line, "        self.balances.iter()");
    let press = text_press(row, 15);
    host.update(|model| model.press_text(press.clone()));
    host.update(|model| release_on(model, &press));
    host.update(|model| model.press_text(press.clone()));
    host.present_current();
    host.dispatch(Action::NextFile);
    assert_ne!(host.model().shown_file(), Some("src/engine.rs"));
    host.update(|model| release_on(model, &press));
    assert!(host.copied.is_empty(), "{:?}", host.copied);
    assert_eq!(host.model().selection(), None);
}

/// `press` `millis` after it was made, which starts a new series of clicks when far enough.
fn later(press: &TextPress, millis: u64) -> TextPress {
    TextPress {
        pointer: Pointer {
            time: press.pointer.time + Duration::from_millis(millis),
            ..press.pointer
        },
        ..press.clone()
    }
}

/// Clicks `press`, then presses it again, as the second click of a double click, and holds
/// the button while `action` runs, and only then lets it come up; returns what was copied.
fn hold_second_click_across(host: &mut Host, press: &TextPress, action: Action) -> Vec<String> {
    host.copied.clear();
    host.update(|model| model.press_text(press.clone()));
    host.update(|model| release_on(model, press));
    host.update(|model| model.press_text(press.clone()));
    host.dispatch(action);
    host.update(|model| release_on(model, press));
    std::mem::take(&mut host.copied)
}

/// Esc in the diff drops the selection first, and with it the second click of a double click
/// held across it: the click copies nothing when the button comes up.
#[test]
fn esc_in_the_diff_ends_a_held_double_click() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let (row, _) = engine_line(&mut host);
    let press = text_press(row, 15);
    click_times(&mut host, &press, 2);
    assert_eq!(
        host.copied,
        ["balances".to_owned()],
        "a double click copies"
    );

    let copied = hold_second_click_across(&mut host, &later(&press, 2_000), Action::FocusTree);
    assert!(copied.is_empty(), "{copied:?}");
    assert_eq!(host.model().selection(), None);
}

/// Esc in the buffer drops the selection first, and with it the second click of a double
/// click held across it, as in the diff.
#[test]
fn esc_in_the_buffer_ends_a_held_double_click() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    lay_out(&mut host);
    let (row, col) = {
        let lines = &host.model().buffer.as_ref().unwrap().lines.lines;
        let row = lines.iter().position(|line| line.contains("fn ")).unwrap();
        (row, lines[row].find("fn ").unwrap())
    };
    let press = TextPress {
        pane: Pane::Source,
        screen: row,
        ..text_press(row, col)
    };
    click_times(&mut host, &press, 2);
    assert_eq!(host.copied, ["fn".to_owned()], "a double click copies");

    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    lay_out(&mut host);
    let copied = hold_second_click_across(&mut host, &later(&press, 2_000), Action::Dismiss);
    assert!(copied.is_empty(), "{copied:?}");
    assert_eq!(host.model().selection(), None);
}

/// Esc in the buffer closes its accepted find results before it drops a selection, then drops
/// the selection, and only then goes back to the diff.
#[test]
fn esc_in_the_buffer_closes_find_results_before_the_selection() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    lay_out(&mut host);

    // Find results the reviewer kept with Enter, then a drag over the buffer's text.
    host.present_current();
    host.dispatch(Action::OpenFind);
    host.update(|model| model.edit_field(Field::Find, "balance"));
    host.update(|model| model.submit_field(Field::Find));
    assert_eq!(host.model().area(), crate::keymap::Area::Buffer);
    let (row, col) = {
        let lines = &host.model().buffer.as_ref().unwrap().lines.lines;
        let row = lines.iter().position(|line| line.contains("fn ")).unwrap();
        (row, lines[row].find("fn ").unwrap())
    };
    host.update(|model| {
        model.press_text(TextPress {
            pane: Pane::Source,
            screen: row,
            ..text_press(row, col)
        });
    });
    host.update(|model| drag_to(model, TextPos { row, col: col + 2 }));
    host.update(release);
    let selection = host.model().selection();
    assert!(selection.is_some_and(|selection| !selection.is_empty()));
    assert!(host.model().find.is_some());

    // The first Esc closes the results and keeps the selection.
    host.present_current();
    host.dispatch(Action::Dismiss);
    assert!(host.model().find.is_none());
    assert_eq!(host.model().selection(), selection);

    // The next drops the selection and keeps the buffer.
    host.present_current();
    host.dispatch(Action::Dismiss);
    assert_eq!(host.model().selection(), None);
    assert_eq!(host.model().mode, Mode::Buffer);

    // The last goes back to the diff.
    host.present_current();
    host.dispatch(Action::Dismiss);
    assert_eq!(host.model().mode, Mode::Diff);
}

/// Selects the first bytes of the diff's row `row` with a drag.
fn select_in_diff(host: &mut Host, row: usize) {
    host.update(|model| model.press_text(text_press(row, 0)));
    host.update(|model| drag_to(model, TextPos { row, col: 4 }));
    host.update(release);
    assert!(
        host.model()
            .selection()
            .is_some_and(|selection| !selection.is_empty())
    );
}

/// Esc with the keys in the files drops a selection in the diff first, as Esc in the diff does,
/// so a copy then copies nothing; only the next Esc clears the filter.
#[test]
fn esc_in_the_files_drops_a_selection_in_the_diff() {
    let dir = tempfile::tempdir().unwrap();
    // With `[tui.mouse] navigate` off, a drag in the diff leaves the keys in the files.
    let mut settings = settings();
    settings.mouse.navigate = false;
    let mut host = Host::open_with(demo(dir.path()), settings);
    let (row, _) = engine_line(&mut host);
    host.present_current();
    host.dispatch(Action::FocusTree);
    filter_tree(&mut host, "engine");
    lay_out(&mut host);
    select_in_diff(&mut host, row);
    assert_eq!(host.model().area(), crate::keymap::Area::Tree);

    // The first Esc drops the selection and nothing else.
    host.present_current();
    host.dispatch(Action::ClearFilter);
    assert_eq!(host.model().selection(), None);
    assert!(host.model().filter.is_some(), "the filter stays");
    host.copied.clear();
    host.present_current();
    host.dispatch(Action::Copy);
    assert!(host.copied.is_empty(), "{:?}", host.copied);

    // The next clears the filter.
    host.present_current();
    host.dispatch(Action::ClearFilter);
    assert!(host.model().filter.is_none());
}

/// An overlay and the find bar keep their own Esc over a selection in the diff: it closes
/// them and leaves the selection, which the diff's Esc then drops.
#[test]
fn an_overlay_and_the_find_bar_close_over_a_selection() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let (row, _) = engine_line(&mut host);
    lay_out(&mut host);
    select_in_diff(&mut host, row);
    let selection = host.model().selection();

    // The cheat sheet's Esc closes it.
    host.dispatch(Action::ToggleHelp);
    host.present_current();
    host.dispatch(Action::CloseOverlay);
    assert_eq!(host.model().overlay, None);
    assert_eq!(host.model().selection(), selection);

    // The find bar's Esc closes it.
    host.present_current();
    host.dispatch(Action::OpenFind);
    assert_eq!(host.model().area(), crate::keymap::Area::Find);
    host.present_current();
    host.dispatch(Action::CloseFind);
    assert_eq!(host.model().area(), crate::keymap::Area::Diff);
    assert_eq!(host.model().selection(), selection);

    // The diff's Esc drops the selection and keeps the keys.
    host.present_current();
    host.dispatch(Action::FocusTree);
    assert_eq!(host.model().selection(), None);
    assert_eq!(host.model().area(), crate::keymap::Area::Diff);
}

/// The picker's entry slot `slot` among the results it shows now.
fn picker_entry(host: &Host, slot: usize) -> Clickable {
    let picker = host.model().picker.as_ref().unwrap();
    assert!(
        slot < picker.entries().len(),
        "{} entries",
        picker.entries().len()
    );
    Clickable::picker_entry(picker, slot).unwrap()
}

/// Clicks the picker's entry slot `slot` `times` times in a row, on the row a frame drew it
/// on below the query, as a front end hands the clicks over.
fn click_picker_entry(host: &mut Host, slot: usize, times: usize) {
    let rows = vec![String::new(); slot + 2];
    host.update(|model| model.show_text(Pane::Overlay, from_top(rows)));
    let press = click_press(picker_entry(host, slot), slot + 1, 0);
    click_times(host, &press, times);
}

/// A click on a picker's entry shows it, and a double click opens that entry, at once, even
/// while a newer search runs, and selects and copies nothing; only clicks count towards it, so
/// a press right after a drag over the entry is a first click.
#[test]
fn a_double_click_on_a_picker_entry_opens_it_and_copies_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::FindFiles);
    host.update(|model| model.edit_field(Field::PickerQuery, "engine"));
    host.settle();
    let rows = vec!["files › engine".to_owned(), "M src/engine.rs".to_owned()];
    host.update(|model| model.show_text(Pane::Overlay, from_top(rows)));

    // A drag, then a click: the first click.
    let entry = click_press(picker_entry(&host, 0), 1, 2);
    host.update(|model| model.press_text(entry.clone()));
    host.update(|model| drag_to(model, TextPos { row: 1, col: 15 }));
    host.update(release);
    host.update(|model| model.press_text(entry.clone()));
    host.update(|model| release_on(model, &entry));
    assert_eq!(host.model().overlay, Some(Overlay::Picker));

    // The second click, while a newer search runs, opens the entry clicked at once.
    host.update(|model| model.edit_field(Field::PickerQuery, "rows"));
    assert!(host.model().picker.as_ref().unwrap().searching);
    host.update(|model| model.press_text(entry.clone()));
    host.update(|model| release_on(model, &entry));
    assert_eq!(host.model().overlay, None);
    assert_eq!(host.model().shown_file(), Some("src/engine.rs"));
    assert!(host.model().selected_text().is_none());
    assert!(host.copied.is_empty(), "{:?}", host.copied);
    // The click that closed the picker keeps none of its results.
    assert!(matches!(
        &entry.target,
        Some(Clickable::PickerEntry { results, .. }) if Arc::strong_count(results) == 1
    ));
}

/// A click acts on the entry it pressed only while the picker still shows the results it
/// pressed it in: results that land between the press and the release, or between two clicks,
/// make it no click on what took that entry's place.
#[test]
fn a_click_on_replaced_picker_results_acts_on_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::FindFiles);
    host.settle();
    let rows = vec!["files".to_owned(), "one".to_owned(), "two".to_owned()];
    host.update(|model| model.show_text(Pane::Overlay, from_top(rows)));
    let selected = |host: &Host| host.model().picker.as_ref().unwrap().selected;
    assert_eq!(selected(&host), 0);

    // Results land while the button is down.
    let press = click_press(picker_entry(&host, 1), 2, 1);
    host.update(|model| model.press_text(press.clone()));
    host.update(|model| model.edit_field(Field::PickerQuery, "s"));
    host.settle();
    host.update(|model| release_on(model, &press));
    assert_eq!(selected(&host), 0, "the stale entry is not selected");

    // Results land between two clicks on the same slot.
    let press = click_press(picker_entry(&host, 1), 2, 1);
    host.update(|model| model.press_text(press.clone()));
    host.update(|model| release_on(model, &press));
    assert_eq!(selected(&host), 1);
    host.update(|model| model.edit_field(Field::PickerQuery, "sr"));
    host.settle();
    let press = click_press(picker_entry(&host, 1), 2, 1);
    host.update(|model| model.press_text(press.clone()));
    host.update(|model| release_on(model, &press));
    assert_eq!(
        host.model().overlay,
        Some(Overlay::Picker),
        "no double click"
    );
    assert_eq!(selected(&host), 1);
}

/// With `[tui.mouse] navigate` off, a press in the tree selects its text and nothing else: no
/// file shows, and a double click on a folder copies its name and folds nothing.
#[test]
fn without_navigate_the_tree_only_selects() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = settings();
    settings.mouse.navigate = false;
    let mut host = Host::open_with(demo(dir.path()), settings);
    let tree = drawn_tree(host.model());
    host.update(|model| model.show_text(Pane::Tree, from_top(tree.clone())));
    let shown = host.model().shown_file().map(str::to_owned);
    let row = tree
        .iter()
        .position(|row| row.ends_with(" engine.rs"))
        .unwrap();
    select_around(&mut host, Pane::Tree, row, 0, tree[row].len());
    assert_eq!(host.copied.last().unwrap(), &tree[row]);
    assert_eq!(host.model().shown_file().map(str::to_owned), shown);

    // A double click on a folder copies its name as shown and folds nothing.
    let folder = folder_at(host.model(), "src");
    let name = tree[folder].len() - "src".len();
    click_times(&mut host, &around_press(Pane::Tree, folder, name), 2);
    assert!(host.model().tree_collapsed.is_empty());
    assert_eq!(host.copied.last().unwrap(), "src");
}

/// A selection lives as long as the rows it covers: drawn again alike it stays, and so it does
/// when another row of its pane or another pane changes, while once its rows change, as a fold
/// changes them, it is dropped.
#[test]
fn a_selection_is_dropped_when_its_text_changes() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let tree = drawn_tree(host.model());
    host.update(|model| model.show_text(Pane::Tree, from_top(tree.clone())));
    select_around(&mut host, Pane::Tree, 0, 0, 3);
    assert!(!host.update(|model| model.show_text(Pane::Tree, from_top(tree.clone()))));
    assert!(host.model().selection().is_some());
    // Another pane's text changing leaves it.
    host.update(|model| model.show_text(Pane::Header, from_top(vec!["other".to_owned()])));
    assert!(host.model().selection().is_some());
    // So does another row of its pane, as a spinner on the bar under the status.
    let mut later = tree.clone();
    later.last_mut().unwrap().push_str(" ⠋");
    assert!(!host.update(|model| model.show_text(Pane::Tree, from_top(later))));
    assert!(host.model().selection().is_some());

    host.dispatch(Action::CloseAllFolds);
    let folded = drawn_tree(host.model());
    assert_ne!(folded, tree);
    assert!(host.update(|model| model.show_text(Pane::Tree, from_top(folded))));
    assert!(host.model().selection().is_none());
}

/// With `[tui.mouse] select` off, a press starts no selection, so a drag selects nothing and a
/// right click has nothing to copy, while the press still selects the hunk under it.
#[test]
fn without_select_a_press_only_navigates() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = settings();
    settings.mouse.select = false;
    let mut host = Host::open_with(demo(dir.path()), settings);
    engine_line(&mut host);
    host.dispatch(Action::FirstHunk);
    let first = host.model().hunk().unwrap();
    let (row, hunk) = (0..host.model().rows.row_count())
        .rev()
        .find_map(|row| {
            let hunk = host.model().rows.row(row).unwrap().hunk?;
            (hunk != first).then_some((row, hunk))
        })
        .unwrap();
    host.update(|model| model.press_text(text_press(row, 0)));
    host.update(|model| drag_to(model, TextPos { row, col: 4 }));
    host.update(release);
    assert_eq!(host.model().selection(), None);
    assert_eq!(host.model().hunk().unwrap(), hunk);
}

/// With `[tui.mouse] scroll` off, the wheel and a sideways turn move nothing, while the scroll and
/// pan keys still do.
#[test]
fn without_scroll_the_wheel_moves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = whole_file();
    settings.mouse.scroll = false;
    let mut host = Host::open_with(demo(dir.path()), settings);
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let top = |host: &Host| host.model().diff_scroll.offset();
    let before = top(&host);
    assert!(before > 0.0, "the file opens scrolled to its first change");
    host.update(|model| model.wheel_list(List::Diff, Wheel::Precise(-5.0)));
    host.update(|model| model.pan_text(4.0));
    assert_eq!(top(&host), before);
    assert_eq!(host.model().diff_text().offset(), 0.0);
    host.dispatch(Action::HalfPageUp);
    lay_out(&mut host);
    settle_scroll(&mut host);
    assert_ne!(top(&host), before, "the keys still scroll");
    host.dispatch(Action::PanRight);
    assert_ne!(host.model().diff_text().offset(), 0.0, "the keys still pan");
}

/// Shows `src/engine.rs` in the diff, and returns the first code row longer than four bytes
/// and its text.
fn engine_line(host: &mut Host) -> (usize, String) {
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    let model = host.model();
    (0..model.rows.row_count())
        .find_map(|row| {
            let code = model.copyable(Pane::Diff, Column::Whole, row)?;
            (model.rows.row(row).unwrap().is_code() && code.len() > 4)
                .then(|| (row, code.to_owned()))
        })
        .unwrap()
}

/// A single press in the diff's whole column at `row` and `col`, on rows that do not wrap,
/// so each row is its own screen row.
fn text_press(row: usize, col: usize) -> TextPress {
    TextPress {
        pane: Pane::Diff,
        column: Column::Whole,
        pos: TextPos { row, col },
        screen: row,
        extend: false,
        target: None,
        pointer: pointer_at(row, col),
    }
}

/// Runs a frame's layout phase in the fixed window, as a front end does before it draws.
pub(super) fn lay_out(host: &mut Host) {
    host.update(|model| layout_frame(model, fixed_window(), Instant::now()));
}

/// A note wider than the diff, such as a symlink's entry before a change, can be panned to its
/// end even where no code is that wide, in either layout.
#[test]
fn the_pan_reaches_the_end_of_every_note() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("docs/current"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let model = host.model();
    let (_, widest) = model.rows.widest_annotation.unwrap();
    let overflow = scroll::rows(widest) - CODE_ROOM;
    assert!(overflow > 0.0, "the symlink's entry is wider than the diff");
    assert!(
        model
            .rows
            .widest_code
            .is_none_or(|cells| scroll::rows(cells) < CODE_ROOM)
    );
    assert!(model.diff_text().extent() >= overflow);

    host.dispatch(Action::ToggleLayout);
    lay_out(&mut host);
    assert!(host.model().side_by_side());
    assert!(host.model().diff_text().extent() >= overflow);
}

/// Every one of the tool's own rows moves with the code only as far as it runs past its room,
/// with its clip marker while some of it is cut, and the pan's end shows the end of each.
#[test]
fn notes_move_with_the_code_until_their_end_shows() {
    use crate::paint::annotation::{NotePan, note_pan};

    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("docs/current"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let pans = |model: &Model| -> Vec<(usize, NotePan)> {
        model
            .rows
            .all_rows()
            .iter()
            .filter_map(|row| match &row.body {
                rows::Body::Note(note) => {
                    let cells = note.width();
                    Some((
                        cells,
                        note_pan(model, model.geometry().diff_list, scroll::float(cells)),
                    ))
                }
                _ => None,
            })
            .collect()
    };

    // Unpanned, nothing moves, and the symlink's entry, wider than the diff, is cut.
    let unpanned = pans(host.model());
    assert!(unpanned.iter().all(|(_, pan)| pan.shift == 0.0));
    let (widest, _) = host.model().rows.widest_annotation.unwrap();
    let Some(rows::Body::Note(note)) = host.model().rows.row(widest).map(|row| row.body) else {
        panic!("the widest annotation is a note");
    };
    assert!(
        note_pan(
            host.model(),
            host.model().geometry().diff_list,
            scroll::float(note.width())
        )
        .cut
    );

    // Part of the way, a row moves as far as the code or as far as it runs past, whichever is
    // less, and stays marked until then.
    host.update(|model| model.pan_text(2.0));
    for (cells, pan) in pans(host.model()) {
        let overflow = (scroll::rows(cells) - CODE_ROOM).max(0.0);
        assert_eq!(pan.shift, overflow.min(2.0), "{cells} cells");
        assert_eq!(pan.cut, pan.shift < overflow, "{cells} cells");
    }

    // At the pan's end, every row shows whole.
    host.update(|model| model.pan_text(f64::MAX));
    assert!(
        pans(host.model()).iter().all(|(_, pan)| !pan.cut),
        "{:?}",
        pans(host.model())
    );
}

/// A row moves with the code by what it draws, not by the upper bound the pan's extent comes
/// from: one that fits, however close to its room's edge, never moves or shows the marker,
/// and one that is cut moves exactly as far as it really runs past.
#[test]
fn notes_move_by_what_they_draw() {
    use crate::paint::annotation::{NotePan, note_pan};

    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("docs/current"));
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    // The symlink's entry lets the code pan well past a few cells.
    host.update(|model| model.pan_text(f64::MAX));
    assert!(host.model().diff_text().offset() > 3.0);
    let room = scroll::narrow(CODE_ROOM);
    let pan = |reach: f32| note_pan(host.model(), host.model().geometry().diff_list, reach);

    let unmoved = NotePan {
        shift: 0.0,
        cut: false,
    };
    assert_eq!(pan(room), unmoved, "a row that just fits");
    assert_eq!(pan(room - 0.5), unmoved, "a row within a cell of its edge");
    assert_eq!(
        pan(room + 3.0),
        NotePan {
            shift: 3.0,
            cut: false
        },
        "a cut row moves by its overflow and no further"
    );

    // Panned part of the way, a cut row moves with the code and stays marked.
    host.update(|model| model.set_text_offset(1.0));
    assert_eq!(
        note_pan(host.model(), host.model().geometry().diff_list, room + 3.0),
        NotePan {
            shift: 1.0,
            cut: true
        }
    );
    let narrower = host.model().geometry().diff_list - 8.0;
    assert_eq!(
        note_pan(host.model(), narrower, room),
        NotePan {
            shift: 1.0,
            cut: true
        },
        "the row starts clipping at the width drawn before the next model layout"
    );
}

/// The first row of `layout` whose line wraps, with its screen rows.
fn wrapped_row(layout: &rows::Layout) -> (usize, std::ops::Range<usize>) {
    (0..layout.row_count())
        .map(|row| (row, layout.screen_rows(row)))
        .find(|(_, screen)| screen.len() > 1)
        .unwrap()
}

/// `w` wraps long lines onto screen rows of their own, which nothing pans past, while the rows
/// stay: a drag across a break selects and copies one line, and a press past a short piece's
/// end lands at that end, not in the next piece. `w` again cuts the lines as before.
#[test]
fn long_lines_wrap_and_still_copy_as_lines() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let rows = host.model().rows.row_count();
    host.dispatch(Action::ToggleWrap);
    lay_out(&mut host);
    let model = host.model();
    assert!(model.look().wrap);
    assert!(model.rows.screen_len() > rows, "long lines take more rows");
    assert_eq!(model.rows.row_count(), rows, "the rows stay");
    for screen in 0..model.rows.screen_len() {
        let shown = model
            .diff_shown(&model.rows.row_on_screen(screen).unwrap(), Column::Whole)
            .unwrap_or_default();
        assert!(
            crate::paint::display::display_width(shown) <= 40,
            "{shown:?} fits its room"
        );
    }
    let wrapped_extent = model.unified_text.extent();

    // Only the tool's own rows still pan; the code stays where it wraps.
    host.dispatch(Action::PanRight);
    assert_eq!(host.model().code_offset(), 0.0);
    let model = host.model();
    let (row, screen) = wrapped_row(&model.rows);
    let rows::Body::Code(cell) = &model.rows.row(row).unwrap().body else {
        panic!("a wrapped line across the width");
    };
    let code = cell.code().to_owned();
    let second = model
        .rows
        .row_on_screen(screen.start + 1)
        .unwrap()
        .piece
        .shown[0]
        .clone()
        .unwrap();
    let start = model.diff_pos(
        &model.rows.row_on_screen(screen.start).unwrap(),
        Column::Whole,
        Hit::Byte(0),
    );
    let end = model.diff_pos(
        &model.rows.row_on_screen(screen.start + 1).unwrap(),
        Column::Whole,
        Hit::End,
    );
    assert_eq!(start, Some(TextPos { row, col: 0 }));
    assert_eq!(
        model.diff_pos(
            &model.rows.row_on_screen(screen.start).unwrap(),
            Column::Whole,
            Hit::Byte(1000)
        ),
        Some(TextPos {
            row,
            col: second.start
        }),
        "past the first piece's end, at its end"
    );
    host.update(|model| {
        model.press_text(TextPress {
            screen: screen.start,
            ..text_press(row, 0)
        });
        drag_to(model, end.unwrap());
    });
    assert_eq!(
        host.model().selected_text().as_deref(),
        code.get(..second.end.min(code.len())),
        "one line, without a break where it wraps"
    );

    host.dispatch(Action::ToggleWrap);
    lay_out(&mut host);
    let model = host.model();
    assert_eq!(model.rows.screen_len(), rows);
    assert_eq!(model.rows.wrapped, None);
    assert!(
        model.unified_text.extent() > wrapped_extent,
        "long lines pan again"
    );
}

/// A change of the diff's look keeps the piece of a wrapped line at the top, not only the line:
/// a style changes no row, and a larger code size wraps the line again around the same byte.
#[test]
fn a_look_change_keeps_the_wrapped_piece_at_the_top() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::ToggleWrap);
    lay_out(&mut host);
    let (row, screen) = wrapped_row(&host.model().rows);
    host.update(|model| model.drag_list_to(List::Diff, scroll::rows(screen.start + 1)));
    // The byte of the line at the top, and whether the top shows it.
    let byte = host
        .model()
        .rows
        .row_on_screen(screen.start + 1)
        .unwrap()
        .piece
        .shown[0]
        .clone()
        .unwrap()
        .start;
    let shows = |model: &Model| {
        let top = scroll::whole_rows(model.diff_scroll.offset());
        let piece = &model.rows.row_on_screen(top).unwrap().piece;
        piece.row == row && piece.shown[0].clone().unwrap().contains(&byte)
    };
    host.dispatch(Action::ToggleDiffStyle);
    assert!(shows(host.model()), "a style keeps it");
    host.dispatch(Action::ZoomIn);
    lay_out(&mut host);
    assert!(shows(host.model()), "a larger code size keeps it");
}

/// Side by side, a side whose line ended on an earlier screen row shows its background alone:
/// no number, no sign and no change bar beside the other side's wrapped line.
#[test]
fn a_finished_side_shows_no_change_bar() {
    use crate::paint::Palette;
    use crate::paint::code::{At, code_cell};

    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| {
        model.settings.appearance.applied.style.change_bar = true;
        model.show_file("src/engine.rs");
    });
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::ToggleLayout);
    host.dispatch(Action::ToggleWrap);
    let narrow = Geometry {
        diff_half: 20.0,
        ..fixed_window()
    };
    host.update(|model| layout_frame(model, narrow, Instant::now()));
    let model = host.model();
    let palette = Palette::of(model);
    // A screen row with a line on its left whose piece ended on an earlier screen row.
    let (screen, line) = (0..model.rows.screen_len())
        .find_map(|screen| {
            let line = model.rows.row_on_screen(screen)?;
            let cell = line.sides()[0].filter(|_| line.piece.shown[0].is_none())?;
            (cell.kind != rows::RowKind::Context).then_some((screen, line))
        })
        .unwrap();
    let cell = line.sides()[0].unwrap();
    let at = At {
        line: &line,
        column: Column::Left,
    };
    let painted = code_cell(
        model,
        &palette,
        at,
        crate::paint::code::frame(model, screen, at.line),
        cell,
    );
    assert_eq!(painted.bar, None);
    assert_eq!(painted.number.text, "");
    assert_eq!(painted.shown, cell.text.len()..cell.text.len());
}

/// Read partway into a wrapped added line, a switch to side by side shows that line from its
/// start in its half, never the other half's line where the byte would fall.
#[test]
fn another_layout_shows_the_wrapped_line_from_its_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::ToggleWrap);
    // Halves narrow enough that the base's line wraps too, and a diff short enough that the
    // line can scroll to its top.
    let narrow = Geometry {
        diff_half: 12.0,
        heights: Heights {
            diff: Some(6.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    host.update(|model| layout_frame(model, narrow, Instant::now()));
    let model = host.model();
    let (row, screen) = (0..model.rows.row_count())
        .map(|row| (row, model.rows.screen_rows(row)))
        .find(|&(row, ref screen)| {
            screen.len() > 1 && model.rows.row(row).unwrap().kind() == rows::RowKind::Added
        })
        .unwrap();
    let line = model.rows.row(row).unwrap().sides()[0]
        .and_then(|cell| cell.head)
        .unwrap()
        .line;
    host.update(|model| model.drag_list_to(List::Diff, scroll::rows(screen.start + 1)));
    host.dispatch(Action::ToggleLayout);
    host.update(|model| layout_frame(model, narrow, Instant::now()));
    let model = host.model();
    assert!(model.side_by_side());
    let top = scroll::whole_rows(model.diff_scroll.offset());
    let piece = &model.rows.row_on_screen(top).unwrap().piece;
    let head = model.rows.row(piece.row).unwrap().sides()[1]
        .and_then(|cell| cell.head)
        .map(|head| head.line);
    assert_eq!(head, Some(line), "the same line at the top");
    assert_eq!(
        piece.shown[1].clone().map(|shown| shown.start),
        Some(0),
        "from its start"
    );
}

/// A file's remembered place is its row alone: back from another file, after the layout changed
/// meanwhile, a wrapped line at the top shows from its start, never at a byte of other text.
#[test]
fn a_remembered_place_shows_the_wrapped_line_from_its_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::ToggleWrap);
    let short = Geometry {
        diff_half: 12.0,
        heights: Heights {
            diff: Some(6.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    host.update(|model| layout_frame(model, short, Instant::now()));
    let model = host.model();
    let (row, screen) = (0..model.rows.row_count())
        .map(|row| (row, model.rows.screen_rows(row)))
        .find(|&(row, ref screen)| {
            screen.len() > 1 && model.rows.row(row).unwrap().kind() == rows::RowKind::Added
        })
        .unwrap();
    let line = model.rows.row(row).unwrap().sides()[0]
        .and_then(|cell| cell.head)
        .unwrap()
        .line;
    host.update(|model| model.drag_list_to(List::Diff, scroll::rows(screen.start + 1)));
    host.update(|model| model.show_file("src/format.rs"));
    host.dispatch(Action::ToggleLayout);
    host.update(|model| layout_frame(model, short, Instant::now()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.update(|model| layout_frame(model, short, Instant::now()));
    let model = host.model();
    let top = scroll::whole_rows(model.diff_scroll.offset());
    let piece = &model.rows.row_on_screen(top).unwrap().piece;
    let head = model.rows.row(piece.row).unwrap().sides()[1]
        .and_then(|cell| cell.head)
        .map(|head| head.line);
    assert_eq!(head, Some(line), "the same line at the top");
    assert!(model.rows.starts_row(top), "from its start");
}

/// A wrapped line's piece carries over on the same rows, and to other rows only on the very same
/// line: the same text on another line, in another file, or on a line without a number shows
/// from its start.
#[test]
fn a_piece_carries_over_only_to_the_same_line() {
    use super::present::same_start;

    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::ToggleWrap);
    lay_out(&mut host);
    let files = host.model().rows.files.clone();
    let make = |number| {
        let mut cell = rows::plain_cell(rows::RowKind::Edited, "word ".repeat(20));
        cell.base = number;
        cell.head = number.map(|line| rows::HeadLine {
            path: files[0].path.clone(),
            line,
        });
        let mut layout =
            rows::Layout::from_rows(vec![rows::code_row(0, files[0].units[0], None, cell)]);
        layout.files.clone_from(&files);
        rows::project(
            &mut layout,
            Some(rows::WrapRoom {
                whole: 40,
                half: 20,
            }),
        );
        layout
    };
    let old = make(Some(0));
    let second = 1;
    let source = 0;
    let start = old.row_on_screen(second).unwrap().piece.start();
    assert!(start.is_some_and(|(_, byte)| byte > 0));
    assert_eq!(
        same_start(&old, second, &old, source),
        start,
        "the same line"
    );
    assert_eq!(same_start(&old, second, &old.clone(), source), start);

    let other_line = make(Some(1));
    assert_eq!(same_start(&old, second, &other_line, source), None);

    let mut other_file = old.clone();
    other_file.files[0].path = "src/other.rs".to_owned();
    assert_eq!(same_start(&old, second, &other_file, source), None);

    let unnumbered = make(None);
    assert_eq!(
        same_start(&unnumbered, second, &unnumbered, source),
        start,
        "the same rows"
    );
    assert_eq!(
        same_start(&unnumbered, second, &unnumbered.clone(), source),
        None,
        "other rows"
    );
}

/// `w` lays the rows out on screen again where they are, never copying them.
#[test]
fn wrapping_changes_the_rows_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| model.show_file("src/engine.rs"));
    lay_out(&mut host);
    let rows = Arc::as_ptr(&host.model().rows);
    host.dispatch(Action::ToggleWrap);
    assert!(host.model().rows.wrapped.is_some());
    assert!(std::ptr::eq(Arc::as_ptr(&host.model().rows), rows));
}

/// A row draws its line-ending marker after its code, which a press maps to like the code but
/// never selects: past the code, it lands at the code's end.
#[test]
fn a_press_on_a_line_ending_lands_at_the_code_end() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    let text = "let crlf = 1;␍";
    let code = "let crlf = 1;".len();
    host.update(|model| {
        let mut cell = rows::plain_cell(rows::RowKind::Context, text.to_owned());
        cell.content_len = code;
        let mut layout =
            rows::Layout::from_rows(vec![rows::code_row(0, "u1-0".parse().unwrap(), None, cell)]);
        rows::project(&mut layout, None);
        model.rows = Arc::new(layout);
    });
    let model = host.model();
    assert_eq!(
        model.diff_shown(&model.rows.row_on_screen(0).unwrap(), Column::Whole),
        Some(text)
    );
    let at = |byte| {
        model.diff_pos(
            &model.rows.row_on_screen(0).unwrap(),
            Column::Whole,
            Hit::Byte(byte),
        )
    };
    assert_eq!(at(4), Some(TextPos { row: 0, col: 4 }));
    assert_eq!(at(code + 1), Some(TextPos { row: 0, col: code }));
}

/// Finding text on a later piece of a wrapped line scrolls to the screen row that shows it,
/// not only to the line's first.
#[test]
fn a_match_on_a_wrapped_piece_shows() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::ToggleWrap);
    // Narrow enough that the line's first screen row and its last are far apart.
    let narrow = Geometry {
        diff_list: 12.0,
        ..fixed_window()
    };
    host.update(|model| layout_frame(model, narrow, Instant::now()));
    // The last piece of the last line that wraps, which is far down the file.
    let model = host.model();
    let (row, screen) = (0..model.rows.row_count())
        .rev()
        .map(|row| (row, model.rows.screen_rows(row)))
        .find(|(_, screen)| screen.len() > 6)
        .unwrap();
    let last = screen.end - 1;
    let query = model
        .diff_shown(&model.rows.row_on_screen(last).unwrap(), Column::Whole)
        .unwrap()
        .trim()
        .to_owned();
    host.update(|model| model.drag_list_to(List::Diff, 0.0));
    host.dispatch(Action::OpenFind);
    host.update(|model| model.edit_field(Field::Find, &query));
    host.update(|model| model.submit_field(Field::Find));
    let model = host.model();
    let find = model.find.as_ref().unwrap();
    let found = find.current.and_then(|current| find.matches.get(current));
    assert_eq!(found.map(|found| found.row), Some(row), "{query:?}");
    let top = model.diff_scroll.target();
    let shows = scroll::rows(last) >= top && scroll::rows(last) + 1.0 <= top + 40.0;
    assert!(shows, "screen row {last} shows from {top}");
}

/// A match several screen rows tall shows whole when the diff is tall enough for it, even when
/// the margins a match keeps around it no longer fit.
#[test]
fn a_tall_match_shows_whole() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::ToggleWrap);
    let short = Geometry {
        diff_list: 12.0,
        heights: Heights {
            diff: Some(12.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    host.update(|model| layout_frame(model, short, Instant::now()));
    // Seven screen rows of the last line without deleted text that wraps onto eight or more.
    let model = host.model();
    let (row, screen) = (0..model.rows.row_count())
        .rev()
        .filter(|&row| {
            matches!(&model.rows.row(row).unwrap().body,
                rows::Body::Code(cell) if cell.deleted.is_empty())
        })
        .map(|row| (row, model.rows.screen_rows(row)))
        .find(|(_, screen)| screen.len() >= 8)
        .unwrap();
    let piece = |index: usize| {
        model.rows.row_on_screen(index).unwrap().piece.shown[0]
            .clone()
            .unwrap()
    };
    let rows::Body::Code(cell) = &model.rows.row(row).unwrap().body else {
        panic!("a wrapped line across the width");
    };
    let query = cell.text[piece(screen.start + 1).start..piece(screen.start + 7).end].to_owned();
    let (first, last) = (screen.start + 1, screen.start + 7);
    host.update(|model| model.drag_list_to(List::Diff, 0.0));
    host.dispatch(Action::OpenFind);
    host.update(|model| model.edit_field(Field::Find, &query));
    host.update(|model| model.submit_field(Field::Find));
    let top = host.model().diff_scroll.target();
    let shows =
        |screen: usize| scroll::rows(screen) >= top && scroll::rows(screen) + 1.0 <= top + 12.0;
    assert!(
        shows(first) && shows(last),
        "screen rows {first} to {last} show from {top}"
    );
}

/// A narrower diff wraps its lines again without laying them out anew: the selection still
/// names the same text, and the text at the top stays at the top.
#[test]
fn a_resize_rewraps_and_keeps_the_selection_and_the_place() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::ToggleWrap);
    lay_out(&mut host);
    let (row, screen) = wrapped_row(&host.model().rows);
    let code = host
        .model()
        .copyable(Pane::Diff, Column::Whole, row)
        .unwrap();
    let word = code.len() - code.trim_start().len();
    // The second piece of the line at the top, and a word of the line selected.
    host.update(|model| model.drag_list_to(List::Diff, scroll::rows(screen.start + 1)));
    click_times(
        &mut host,
        &TextPress {
            screen: screen.start,
            ..text_press(row, word)
        },
        2,
    );
    let top = |model: &Model| {
        let screen = scroll::whole_rows(model.diff_scroll.offset());
        let piece = &model.rows.row_on_screen(screen).unwrap().piece;
        (piece.row, piece.shown[0].clone().unwrap())
    };
    let (_, before) = top(host.model());
    let selected = host.model().selected_text();
    assert!(selected.is_some());

    let narrower = Geometry {
        diff_list: 30.0,
        ..fixed_window()
    };
    host.update(|model| layout_frame(model, narrower, Instant::now()));
    let model = host.model();
    assert_eq!(model.rows.wrapped.map(|room| room.whole), Some(30));
    assert_eq!(model.selected_text(), selected, "the same text selected");
    let (at, piece) = top(model);
    assert_eq!(at, row, "the same line at the top");
    assert!(
        piece.start <= before.start && before.start < piece.end,
        "the piece at the top holds the byte that was there: {piece:?}, {before:?}"
    );
}

/// The pan keys move the unified diff's code half its room at a time, as far as its widest
/// line reaches and back; the side-by-side halves keep their own offset, and another file
/// starts at its left edge.
#[test]
fn the_pan_keys_move_code_half_its_room() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let widest = host.model().rows.widest_code.unwrap();
    let extent = crate::frame::pan_extent(scroll::rows(widest), CODE_ROOM);
    // The fixed window's room of 40 cells takes the file's widest line well past its end.
    assert!(extent > CODE_ROOM, "{extent}");
    let offset = |host: &Host| host.model().unified_text.offset();

    host.present_current();
    host.dispatch(Action::PanRight);
    assert_eq!(offset(&host), 20.0);
    host.present_current();
    host.dispatch(Action::PanRight);
    host.present_current();
    host.dispatch(Action::PanRight);
    assert_eq!(
        offset(&host),
        extent,
        "no further than the widest line reaches"
    );
    host.present_current();
    host.dispatch(Action::PanLeft);
    assert_eq!(offset(&host), extent - 20.0);
    assert_eq!(
        host.model().text.offset(),
        0.0,
        "the halves keep their own offset"
    );

    host.update(|model| model.show_file("src/parser.rs"));
    assert_eq!(offset(&host), 0.0, "another file starts at its left edge");
}

#[test]
fn the_diff_can_pan_past_its_cell_estimates_to_drawn_code() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let nominal = host.model().diff_text().extent();
    let geometry = Geometry {
        drawn_code: CodeWidths {
            full: 230.5,
            half: 390.5,
        },
        ..fixed_window()
    };
    let end = |host: &mut Host, geometry| {
        host.update(|model| {
            layout_frame(model, geometry, Instant::now());
            model.set_text_offset(f64::MAX);
        });
        host.model().diff_text().offset()
    };
    assert_eq!(
        end(&mut host, geometry),
        230.5 - CODE_ROOM + crate::frame::PAN_SLACK
    );
    host.dispatch(Action::ToggleLayout);
    assert!(host.model().side_by_side());
    assert_eq!(end(&mut host, geometry), 390.5 - 100.0);

    let narrower = Geometry {
        diff_width: 60.0,
        ..geometry
    };
    assert_eq!(end(&mut host, narrower), nominal);
    assert!(!host.model().side_by_side());
}

/// The buffer's code follows its cursor sideways, keeping cells beside it, and the pan keys
/// move it half its room as in the diff.
#[test]
fn the_buffer_follows_its_cursor_sideways() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    let row = host
        .model()
        .buffer
        .as_ref()
        .unwrap()
        .lines
        .lines
        .iter()
        .position(|line| line.contains("usize::MAX"))
        .unwrap();
    let column = host
        .model()
        .buffer
        .as_ref()
        .unwrap()
        .line(row)
        .find("MAX")
        .unwrap();
    let offset = |host: &Host| host.model().buffer_text.offset();

    // The cursor past the room's end: the code moves so it shows with four cells after it.
    host.update(|model| model.set_buffer_cursor(row, column));
    assert_eq!(offset(&host), scroll::rows(column) + 1.0 + 4.0 - CODE_ROOM);
    // Back at the start of the file, the code is back at its left edge.
    host.present_current();
    host.dispatch(Action::BufferTop);
    assert_eq!(offset(&host), 0.0);
    host.present_current();
    host.dispatch(Action::PanRight);
    assert_eq!(offset(&host), 20.0);
}

/// Before the buffer list's first layout its room is unknown, so the cursor is revealed
/// sideways by the first layout phase that has the list's width, never against no room, which
/// would move the cursor and the start of every line out of view, and centered by the first
/// that has its height.
#[test]
fn the_buffer_waits_for_its_width_to_follow_its_cursor_sideways() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    // The buffer list has not been laid out, as in a window before its first buffer shows.
    let window = fixed_window();
    let unmeasured = Geometry {
        buffer_list: 0.0,
        heights: Heights {
            buffer: None,
            ..window.heights
        },
        ..window
    };
    host.update(|model| layout_frame(model, unmeasured, Instant::now()));
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    let buffer = host.model().buffer.as_ref().unwrap();
    let row = buffer
        .lines
        .lines
        .iter()
        .position(|line| line.contains("usize::MAX"))
        .unwrap();
    let column = buffer.line(row).find("MAX").unwrap();
    let offset = |host: &Host| host.model().buffer_text.offset();

    // A cursor at a line's start, as a search match can put it, keeps that start in view.
    host.update(|model| model.set_buffer_cursor(row, 0));
    assert_eq!(offset(&host), 0.0);
    // A cursor past where the room will end waits for the room.
    host.update(|model| model.set_buffer_cursor(row, column));
    assert_eq!(offset(&host), 0.0);

    // The first layout with the list's width shows the cursor with four cells after it, and
    // with its height centers the cursor's line.
    host.update(|model| layout_frame(model, window, Instant::now()));
    assert_eq!(offset(&host), scroll::rows(column) + 1.0 + 4.0 - CODE_ROOM);
    let rows = host.model().list_rows(List::Buffer);
    assert_eq!(
        host.model().buffer_scroll.offset(),
        (scroll::rows(row) + 0.5 - 20.0).clamp(0.0, scroll::rows(rows) - 40.0)
    );
    // Later layouts leave the reviewer's own pan alone.
    host.update(|model| model.pan_buffer(-3.0));
    let panned = offset(&host);
    host.update(|model| layout_frame(model, window, Instant::now()));
    assert_eq!(offset(&host), panned);
}

/// A buffer cursor that showed keeps showing when its room narrows under it, as when the files
/// pane widens to fit a file that just appeared: the code moves to show it again. A cursor
/// the reviewer panned away from is left where it is.
#[test]
fn the_buffer_cursor_keeps_in_view_when_its_room_narrows() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    host.dispatch(Action::ToggleBuffer);
    let buffer = host.model().buffer.as_ref().unwrap();
    let row = buffer
        .lines
        .lines
        .iter()
        .position(|line| line.contains("usize::MAX"))
        .unwrap();
    let column = buffer.line(row).find("MAX").unwrap();
    let offset = |host: &Host| host.model().buffer_text.offset();
    // Room for the cursor with twenty cells to spare, after the four digits of the numbers.
    let window = fixed_window();
    let wide = Geometry {
        buffer_list: scroll::float(column) + 24.0,
        ..window
    };
    host.update(|model| layout_frame(model, wide, Instant::now()));
    host.update(|model| model.set_buffer_cursor(row, column));
    assert_eq!(offset(&host), 0.0, "the cursor shows at the left edge");

    // The room narrows to forty cells, which end before the cursor.
    host.update(|model| layout_frame(model, window, Instant::now()));
    assert_eq!(offset(&host), scroll::rows(column) + 1.0 + 4.0 - CODE_ROOM);

    // A cursor the reviewer panned out of view stays out of view when the room changes.
    host.update(|model| model.set_buffer_cursor(row, 0));
    assert_eq!(offset(&host), 0.0);
    host.update(|model| model.pan_buffer(3.0));
    assert_eq!(offset(&host), 3.0);
    let narrower = Geometry {
        buffer_list: window.buffer_list - 2.0,
        ..window
    };
    host.update(|model| layout_frame(model, narrower, Instant::now()));
    assert_eq!(offset(&host), 3.0, "the reviewer's pan is kept");
}

/// A fitted files pane follows the tree's widest row, every folder open: a nested file that
/// starts changing in a live review widens it, folding never moves it, and the file's change
/// going away narrows it again.
#[test]
fn the_tree_s_width_follows_the_files_that_change() {
    let dir = tempfile::tempdir().unwrap();
    let nested = "deep/nested/long_file_name.rs";
    std::fs::create_dir_all(dir.path().join("repo/deep/nested")).unwrap();
    let (review, repo) = worktree_review_of(
        dir.path(),
        &[("a.rs", "fn a() {}\n"), (nested, "fn b() {}\n")],
        &[("a.rs", "fn a() { 1 }\n")],
    );
    let mut host = Host::open(review);
    // `a.rs` at the top: its marker and name.
    assert_eq!(host.model().tree_cells(), 2 + 4);

    std::fs::write(repo.join(nested), "fn b() { 2 }\n").unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    // `long_file_name.rs` under the chain `deep/nested`: an indent, its marker and its name.
    assert_eq!(host.model().tree_cells(), 2 + 2 + 17);

    host.update(|model| model.tree_cursor = 0);
    host.present_current();
    host.dispatch(Action::FocusTree);
    host.present_current();
    host.dispatch(Action::TreeCollapse);
    assert!(host.model().tree_collapsed.contains("deep/nested"));
    assert_eq!(host.model().tree_cells(), 2 + 2 + 17, "a fold keeps it");

    std::fs::write(repo.join(nested), "fn b() {}\n").unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    assert_eq!(host.model().tree_cells(), 2 + 4);
}

/// A folded folder that a chain takes in keeps the chain folded; unfolding the chain unfolds
/// every folder of it, so none folds again when the chain parts.
#[test]
fn a_chain_folds_with_its_folders_and_unfolds_them_all() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("repo/a/b")).unwrap();
    let (review, repo) = worktree_review_of(
        dir.path(),
        &[("a/side.rs", "fn s() {}\n"), ("a/b/f.rs", "fn f() {}\n")],
        &[
            ("a/side.rs", "fn s() { 1 }\n"),
            ("a/b/f.rs", "fn f() { 1 }\n"),
        ],
    );
    let mut host = Host::open(review);
    let paths = |model: &Model| -> Vec<String> {
        model
            .visible_tree()
            .iter()
            .map(|&index| model.tree[index].path.clone())
            .collect()
    };
    host.update(|model| model.tree_cursor = 0);
    host.present_current();
    host.dispatch(Action::FocusTree);
    host.present_current();
    host.dispatch(Action::TreeCollapse);
    assert_eq!(paths(host.model()), ["a"]);

    // `a/side.rs` changes no more, so `a` holds only `a/b`: one chain, still folded.
    std::fs::write(repo.join("a/side.rs"), "fn s() {}\n").unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    assert_eq!(paths(host.model()), ["a/b"]);
    assert_eq!(host.model().tree[0].name, "a/b");

    host.update(|model| model.tree_cursor = 0);
    host.update(|model| {
        model.tree_fold("a/b", Some(false));
    });
    assert_eq!(paths(host.model()), ["a/b", "a/b/f.rs"]);
    assert!(
        host.model().tree_collapsed.is_empty(),
        "both folders unfold"
    );

    // `a/side.rs` changes again, parting the chain: nothing folds.
    std::fs::write(repo.join("a/side.rs"), "fn s() { 2 }\n").unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    assert_eq!(paths(host.model()), ["a", "a/b", "a/b/f.rs", "a/side.rs"]);
}

/// Dragging the divider sets the files pane's width, which is remembered as a number, and a
/// double click fits the tree again, which is remembered as `"fit"`.
#[test]
fn a_dragged_width_and_fitting_again_are_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.settings.config_path = Some(config.clone()));
    let remembered = || {
        crate::config::parse(&std::fs::read_to_string(&config).unwrap())
            .unwrap()
            .layout
            .sidebar
    };

    host.update(|model| model.set_sidebar_width(420.0));
    host.update(Model::remember_layout);
    assert_eq!(
        host.model().layout.sidebar,
        crate::panes::SidebarWidth::Set(420.0)
    );
    host.settle();
    assert_eq!(remembered(), crate::panes::SidebarWidth::Set(420.0));

    host.update(Model::reset_sidebar_width);
    assert_eq!(host.model().layout.sidebar, crate::panes::SidebarWidth::Fit);
    host.settle();
    assert_eq!(remembered(), crate::panes::SidebarWidth::Fit);
    assert!(
        std::fs::read_to_string(&config)
            .unwrap()
            .contains(r#"sidebar = "fit""#)
    );
}

/// Dragging the comparison's edge sets its height, which is remembered as a number in
/// `[layout]`, keeping the rest of the file: its comments, the files pane's width and
/// `[tui.mouse]`.
#[test]
fn a_dragged_comparison_height_is_remembered_keeping_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        indoc! {"
            # Mine.
            [layout]
            sidebar = 320 # dragged
            [tui.mouse]
            navigate = false
        "},
    )
    .unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.settings.config_path = Some(config.clone()));

    host.update(|model| model.remember_comparison_height(512.4));
    assert_eq!(host.model().layout.comparison, Some(512.4));
    host.settle();
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        indoc! {"
            # Mine.
            [layout]
            sidebar = 320 # dragged
            comparison = 512
            [tui.mouse]
            navigate = false
        "}
    );
}

/// Settings changed in the app apply at once and are written to the configuration file in the
/// background, one write at a time in the order made, so edits of different keys all land.
#[test]
fn settings_are_remembered_in_order_one_write_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.settings.config_path = Some(config.clone()));
    let text = || std::fs::read_to_string(&config).unwrap_or_default();

    // Two edits of different keys, one after the other: both apply at once, and only the first
    // is being written.
    host.update(|model| {
        model.set_sidebar_width(420.0);
        model.remember_layout();
    });
    host.update(|model| model.apply_wrap(true));
    assert!(host.model().look().wrap, "the setting applies at once");
    assert_eq!(host.jobs.len(), 1, "one write runs at a time");
    assert_eq!(text(), "", "nothing is written on the UI thread");

    // The first write lands the pane width alone, and starts the second.
    let first = host.run_job();
    assert!(text().contains("sidebar = 420"));
    assert!(!text().contains("wrap"));
    host.complete(first);
    assert_eq!(host.jobs.len(), 1, "the next write starts");

    // The second adds the wrap, keeping the width.
    host.settle();
    let remembered = crate::config::parse(&text()).unwrap();
    assert_eq!(
        remembered.layout.sidebar,
        crate::panes::SidebarWidth::Set(420.0)
    );
    assert!(remembered.wrap);
    assert!(!host.model().busy());
}

/// A write of the configuration that fails says so on the status line once it ends, and the
/// log keeps it.
#[test]
fn a_failed_write_of_the_configuration_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    // Not TOML, which a write would lose.
    std::fs::write(&config, "not = [toml").unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.settings.config_path = Some(config.clone()));

    host.update(|model| model.apply_wrap(true));
    assert_eq!(host.model().status(), "");
    host.settle();
    assert!(
        host.model()
            .status()
            .starts_with("Setting not saved: cannot edit"),
        "{}",
        host.model().status()
    );
    assert!(
        host.logged
            .iter()
            .any(|line| line.starts_with("could not save the configuration")),
        "{:?}",
        host.logged
    );
    assert_eq!(std::fs::read_to_string(&config).unwrap(), "not = [toml");
}

/// Once quitting is authorized the driver takes no more input: a key right after the quit, as
/// a key sequence hands on after replaying it, a divider's release and a folded folder change
/// nothing and save nothing.
#[test]
fn no_input_lands_once_quitting_is_authorized() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    // A first session saves the place, so the next quit has nothing left to save.
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::Quit);
    host.settle();
    let review = prepare(
        &DemoPaths::under(dir.path()),
        &fixture_dir(),
        DemoRequest::UpTo(RevisionNumber::new(1).unwrap()),
    )
    .unwrap();
    let mut host = Host::open(review);
    host.update(|model| model.settings.config_path = Some(config.clone()));
    host.dispatch(Action::Quit);
    assert_eq!(
        status_text(host.model()),
        "Closing…",
        "nothing is left to save"
    );
    host.settle();
    assert_eq!(
        host.quits, 1,
        "the quit is authorized once the engine stopped"
    );

    host.key(Action::ToggleWrap, false);
    host.key(Action::ToggleApprove, false);
    let released = host.try_update(|model| {
        model.set_sidebar_width(300.0);
        model.remember_layout();
    });
    assert!(released.is_none(), "the divider's release acts");
    host.try_update(|model| model.tree_fold_all(true));
    assert!(host.model().tree_collapsed.is_empty(), "the folders fold");

    assert!(!host.model().look().wrap, "no key acts");
    assert!(host.model().pending.is_empty(), "nothing is marked");
    assert!(host.jobs.is_empty(), "nothing is saved");
    assert!(!config.exists());
}

/// Quitting waits for the settings still being written to the configuration file.
#[test]
fn quitting_waits_for_the_configuration_writes() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.settings.config_path = Some(config.clone()));

    host.update(|model| model.apply_wrap(true));
    host.update(|model| model.quit(QuitKind::Interactive));
    assert_eq!(host.quits, 0, "nothing quits while a write waits");
    assert_eq!(status_text(host.model()), "Saving settings…");

    host.settle();
    assert_eq!(host.quits, 1);
    assert!(
        crate::config::parse(&std::fs::read_to_string(&config).unwrap())
            .unwrap()
            .wrap
    );
}

/// The sheet keys ask the front end to scroll the sheet it lays out, a line or half its
/// height at a time.
#[test]
fn the_sheet_keys_scroll_the_front_ends_sheet() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::ToggleHelp);
    host.present_current();
    let sheet_scrolls = [
        Action::SheetDown,
        Action::SheetUp,
        Action::SheetPageDown,
        Action::SheetPageUp,
    ];
    for action in sheet_scrolls {
        host.dispatch(action);
    }
    assert_eq!(
        host.sheet_steps,
        [
            SheetStep::Lines(1),
            SheetStep::Lines(-1),
            SheetStep::HalfPages(1),
            SheetStep::HalfPages(-1),
        ]
    );
}

/// The badges of hunk `hunk` of the shown file, pending verdicts included.
fn hunk_badges(model: &Model, hunk: usize) -> Vec<rows::Badge> {
    let view = model.view().unwrap();
    let units = model
        .rows
        .hunks
        .get(hunk)
        .map(|hunk| vec![hunk.unit])
        .unwrap_or_default();
    state::badges(&view, &units, &model.pending)
}

/// The file finder counts a file's automatic approvals as done, as the tree does: the demo's
/// `src/parser.rs`, whose hunks are all proven formatting-only, reads as finished.
#[test]
fn the_file_finder_counts_automatic_approvals() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::FindFiles);
    host.settle();
    host.update(|model| model.edit_field(Field::PickerQuery, "parser"));
    let search = host.run_job();
    host.complete(search);
    let picker = host.model().picker.as_ref().unwrap();
    let parser = picker
        .entries()
        .iter()
        .find(|entry| entry.path == "src/parser.rs")
        .and_then(|entry| entry.change)
        .unwrap();
    assert!(parser.total > 0);
    assert_eq!(parser.reviewed, parser.total);
}

/// Code the proof shows is only reformatted shows once in the unified layout, in its new layout
/// and quietly: the engine's brace reflow is its new lines, never its old line above them.
#[test]
fn a_proven_reflow_shows_its_new_lines_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("src/engine.rs"));
    lay_out(&mut host);
    let model = host.model();
    let shown = |text: &str| -> Vec<(rows::RowKind, bool)> {
        model
            .rows
            .all_rows()
            .iter()
            .filter_map(|row| row.cells().next())
            .filter(|cell| cell.text.contains(text))
            .map(|cell| (cell.kind, cell.quiet))
            .collect()
    };
    // The old line held both, on one line; each new line shows once.
    assert_eq!(
        shown("for entry in &entries[..take]"),
        [(rows::RowKind::Edited, true)]
    );
    assert_eq!(shown("self.apply(entry);"), [(rows::RowKind::Edited, true)]);
}

/// Proven formatting-only hunks that no mark decides count as done without a mark: the diff
/// opens at the first hunk that needs one, past the engine's brace reflow, and approving that
/// hunk finishes the file. Space on the reflow records an explicit reset, which makes it need
/// review; the setting turned off reopens every other such hunk.
#[test]
fn formatting_only_hunks_are_approved_automatically() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    // The demo accepted the first hunk; the reflow, the second, needs no mark.
    assert_eq!(
        host.model().hunk().unwrap(),
        2,
        "the diff opens past the reflow"
    );
    assert_eq!(hunk_badges(host.model(), 1), [rows::Badge::Auto]);
    let (reviewed, _) = host.model().totals();
    assert_eq!(host.model().auto_approved(), 10);

    // Approving the one open hunk finishes the file.
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    assert!(!host.model().file_open(), "the file needs nothing more");
    assert_eq!(host.model().totals().0, reviewed + 1);

    // Space on the reflow resets it explicitly, and it needs review again.
    host.present_current();
    host.dispatch(Action::PreviousHunk);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(
        host.model()
            .pending
            .values()
            .all(|&verdict| verdict == MarkVerdict::Unseen)
    );
    host.settle();
    assert_eq!(hunk_badges(host.model(), 1), [rows::Badge::Unreviewed]);
    assert!(host.model().file_open());
    assert_eq!(host.model().auto_approved(), 9);

    // Turned off, the other formatting-only hunks need review too; nothing was marked.
    host.update(Model::open_settings);
    host.update(|model| model.click_setting(settings::Choice::AutoApprove(false)));
    host.update(Model::close_settings);
    assert_eq!(host.model().auto_approved(), 0);
    assert_eq!(host.model().totals().0, reviewed + 1 - 10);
    let parser = host
        .model()
        .tree
        .iter()
        .find(|node| node.path == "src/parser.rs")
        .unwrap();
    assert_eq!(state::Progress::of(&parser.counts), state::Progress::Open);
}

/// The path of the shown file.
fn shown(model: &Model) -> &str {
    model.selected.as_deref().unwrap_or_default()
}

/// `n` and `N` step through the files in the visible tree's order: a folded folder's files are
/// skipped whole and folders are no stops, the diff shows each file at its first open hunk,
/// either end stays put with a note, and while a search is in the diff they step its matches.
#[test]
fn n_and_shift_n_step_through_the_visible_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let position = |model: &Model, path: &str| {
        model
            .visible_tree()
            .iter()
            .position(|&index| model.tree[index].path == path)
            .unwrap()
    };

    // In the tree, past the folded `src/` from the file before it to the one after.
    host.update(|model| {
        model.reproject(|model| {
            model.tree_collapsed.insert("src".to_owned());
        });
        model.tree_cursor = position(model, "scripts/release.sh");
    });
    host.present_current();
    host.dispatch(Action::NextFile);
    host.settle();
    assert_eq!(
        path_at(host.model(), host.model().tree_cursor),
        "tools/notify.rb"
    );
    assert_eq!(shown(host.model()), "tools/notify.rb", "the file shows");
    host.present_current();
    host.dispatch(Action::PreviousFile);
    host.settle();
    assert_eq!(
        path_at(host.model(), host.model().tree_cursor),
        "scripts/release.sh"
    );

    // In the diff, the next and previous files show, each at its first open hunk.
    host.update(|model| model.reproject(|model| model.tree_collapsed.clear()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::NextFile);
    assert_eq!(shown(host.model()), "src/format.rs");
    assert_eq!(host.model().mode, Mode::Diff);
    host.present_current();
    host.dispatch(Action::PreviousFile);
    assert_eq!(shown(host.model()), "src/engine.rs");
    assert_eq!(
        host.model().hunk().unwrap(),
        2,
        "at its first hunk that needs the reviewer"
    );

    // The ends stay put.
    host.update(|model| model.show_file("server.go"));
    host.present_current();
    host.dispatch(Action::NextFile);
    assert_eq!(shown(host.model()), "server.go");
    assert_eq!(host.model().status(), "");

    // A search in the diff takes `n` and `N` for its matches.
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::OpenFind);
    host.update(|model| model.edit_field(Field::Find, "balance"));
    host.update(|model| model.submit_field(Field::Find));
    let current = host.model().find.as_ref().unwrap().current;
    host.present_current();
    host.dispatch(Action::NextFile);
    assert_eq!(shown(host.model()), "src/engine.rs");
    assert_ne!(host.model().find.as_ref().unwrap().current, current);
    host.present_current();
    host.dispatch(Action::PreviousFile);
    assert_eq!(host.model().find.as_ref().unwrap().current, current);
}

/// Tab and Shift+Tab switch between the files and the code: the tree focuses the diff, and the
/// diff and the buffer go back to the tree.
#[test]
fn tab_switches_between_the_files_and_the_code() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    assert_eq!(host.model().mode, Mode::Tree);
    host.present_current();
    host.dispatch(Action::SwitchPane);
    assert_eq!(host.model().mode, Mode::Diff);
    host.present_current();
    host.dispatch(Action::SwitchPane);
    assert_eq!(host.model().mode, Mode::Tree);
    assert_eq!(
        path_at(host.model(), host.model().tree_cursor),
        "src/engine.rs"
    );
    host.present_current();
    host.dispatch(Action::SwitchPane);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    assert_eq!(host.model().mode, Mode::Buffer);
    host.present_current();
    host.dispatch(Action::SwitchPane);
    assert_eq!(host.model().mode, Mode::Tree);

    // Both keys are bound in each mode, Shift+Tab as Tab.
    let modes = [keymap::Area::Tree, keymap::Area::Diff, keymap::Area::Buffer];
    for area in modes {
        let keys: Vec<&str> = host
            .model()
            .settings
            .keymap
            .iter()
            .filter(|binding| binding.area == area && binding.action == "SwitchPane")
            .flat_map(|binding| binding.keys.iter().map(String::as_str))
            .collect();
        assert_eq!(keys, ["tab", "shift-tab"], "{area:?}");
    }
}

/// The bottom bar's left side as text, given `budget` cells.
fn sync_text(model: &Model, budget: f32) -> String {
    let palette = crate::paint::Palette::of(model);
    crate::paint::bars::sync_label(
        model,
        &palette,
        std::time::SystemTime::now(),
        budget,
        |text| scroll::float(text.chars().count()),
    )
    .into_iter()
    .map(|piece| piece.text)
    .collect()
}

/// The bar shows code-review's version at its left end only while every hint and its whole
/// left side fit beside it, the time since the sync as wide as it gets; the cheat sheet always
/// shows it.
#[test]
fn the_bar_shows_the_version_until_room_runs_out() {
    use std::time::{Duration, SystemTime};

    use crate::paint::bars::{BarRoom, BottomBar, bottom_bar, help, sync_label};

    let dir = tempfile::tempdir().unwrap();
    let host = Host::open(demo(dir.path()));
    let model = host.model();
    let palette = crate::paint::Palette::of(model);
    let cells = |text: &str| scroll::float(text.chars().count());
    // Times after the demo's sync, so what the bar says of it does not follow the clock.
    let synced = SystemTime::UNIX_EPOCH + Duration::from_secs(model.sync.synced.unwrap().at);
    let after = |minutes: u64| synced + Duration::from_secs(minutes * 60);
    // The left side, and how many hints show and what they take of the row with the divider.
    let bar = |now: SystemTime, row: f32, hints: f32| -> (String, usize, f32) {
        let room = BarRoom {
            row,
            hints,
            divider: 3.0,
            inner_gap: 1.0,
            gap: 2.0,
        };
        let BottomBar { label, hints } = bottom_bar(model, &palette, now, room, cells);
        // What the hints and the divider take.
        let taken = hints
            .iter()
            .map(|hint| cells(&hint.keys.text) + 1.0 + cells(&hint.label.text))
            .sum::<f32>()
            + 2.0 * scroll::float(hints.len() - 1)
            + 3.0;
        let label = label.into_iter().map(|piece| piece.text).collect();
        (label, hints.len(), taken)
    };
    let sync = |now: SystemTime| -> String {
        sync_label(model, &palette, now, f32::MAX, cells)
            .into_iter()
            .map(|piece| piece.text)
            .collect()
    };
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));

    // With room for everything, the version leads the left side.
    let (wide, all, taken) = bar(after(0), 1000.0, 1000.0);
    assert!(sync(after(0)).ends_with("synced just now"));
    assert_eq!(wide, format!("{version} · {}", sync(after(0))));

    // Every hint fits, but the left side has room only for itself: the version alone makes way.
    let (tight, hints, _) = bar(after(0), taken + cells(&sync(after(0))), 1000.0);
    assert_eq!(hints, all);
    assert_eq!(tight, sync(after(0)));

    // Once a hint makes way, the version does too, however much room the left side has.
    let (narrow, hints, _) = bar(after(0), 1000.0, 40.0);
    assert!(hints < all, "a hint made way");
    assert!(!narrow.starts_with(&version), "{narrow}");

    // Minutes after the sync, the left side is narrower than `synced just now`, but the version
    // is judged against that, so it does not show at a width it would leave as time passes.
    assert!(sync(after(5)).ends_with("synced 5m ago"));
    let room = taken + cells(&format!("{version} · {}", sync(after(5))));
    let (later, _, _) = bar(after(5), room, 1000.0);
    assert_eq!(later, sync(after(5)));
    let (later, _, _) = bar(after(5), room + 2.0, 1000.0);
    assert!(later.starts_with(&version), "{later}");

    // The cheat sheet shows the version on a row of its own, whatever room the bar has.
    let sheet = help(model, &palette, 1);
    assert_eq!(sheet.version.text, format!("code-review {version}"));
}

/// The status line says where the review stands as the window shows it nowhere else, worked
/// out as it draws, never the revision, which the bottom bar shows: hiding the files pane after
/// the status was set adds the reviewed hunks its meters counted, and showing it again takes
/// them away.
#[test]
fn the_status_counts_the_reviewed_hunks_while_the_files_pane_is_hidden() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let (reviewed, total) = host.model().totals();

    // The review opened beside the files pane, whose meters count the reviewed hunks.
    assert!(host.model().sidebar_shown());
    assert_eq!(status_text(host.model()), "");

    // Hidden, the meters count nothing, so the same status does.
    host.present_current();
    host.dispatch(Action::ToggleSidebar);
    assert!(!host.model().sidebar_shown());
    assert_eq!(
        status_text(host.model()),
        format!("{reviewed}/{total} hunks")
    );

    // Shown again, the meters count them once more.
    host.present_current();
    host.dispatch(Action::ToggleSidebar);
    assert_eq!(status_text(host.model()), "");
}

/// Where a review stands is unknown while its review state is not verified, so the status
/// line says nothing of it, not even with the files pane and its meters hidden: revoking
/// trust after the check of the review state failed says only that.
#[test]
fn the_status_counts_nothing_of_an_unverified_review() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), false);
    show_opened(&mut host);
    fail_verification(&mut host);
    host.draw();
    assert!(
        host.model().view().is_none(),
        "the review state is not verified"
    );
    host.present_current();
    host.dispatch(Action::ToggleSidebar);
    assert!(!host.model().sidebar_shown());

    trust(&mut host);
    host.present_current();
    host.dispatch(Action::ToggleTrust);
    host.settle();
    assert_eq!(host.model().trust, Trust::Denied);
    assert_eq!(status_text(host.model()), "Trust revoked");
}

/// Every status shows where the review stands, worked out as the status line draws, whichever
/// way the status was set: committing changes that already showed in a review that follows
/// the working tree says nothing, and with the files pane hidden it still counts the reviewed
/// hunks.
#[test]
fn a_capture_of_the_same_code_keeps_the_count_with_the_files_pane_hidden() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    git_in(&repo, &["checkout", "--quiet", "-b", "feature"]);
    std::fs::write(repo.join("a.rs"), two_hunks("one", "two")).unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    host.present_current();
    host.dispatch(Action::ToggleSidebar);
    assert!(!host.model().sidebar_shown());

    // The commit moves the branch, but the code that shows stays the same.
    git_in(&repo, &["commit", "--quiet", "-am", "edit"]);
    host.update(|model| model.capture(false));
    host.settle();
    let (reviewed, total) = host.model().totals();
    let status = status_text(host.model());
    assert_eq!(status, format!("{reviewed}/{total} hunks"));
}

/// The window over a review of the working tree that shows revision 1 of `a.rs`'s diff while
/// revision 2 is recorded, so the newer revision's notice shows.
fn newer_revision_host(dir: &Path) -> Host {
    let (review, repo) = worktree_review_of(
        dir,
        &[("a.rs", &two_hunks("1", "2"))],
        &[("a.rs", &two_hunks("one", "two"))],
    );
    let mut host = Host::open_with(
        review,
        Settings {
            live: false,
            ..settings()
        },
    );
    std::fs::write(repo.join("a.rs"), two_hunks("uno", "two")).unwrap();
    host.present_current();
    host.dispatch(Action::Refresh);
    host.settle();
    host.update(|model| model.show_file("a.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    assert!(
        host.model()
            .snapshot
            .as_ref()
            .and_then(crate::state::Snapshot::newer)
            .is_some()
    );
    host
}

/// The status line is fitted once, in cells here: where its row runs short, where the review
/// stands makes way first, then a message, then the newer revision, whole, then a refusal or
/// a failure, the last said first; the hunk's place never does.
#[test]
fn the_status_line_makes_way_by_rank() {
    use crate::paint::bars::{Status, StatusRoom, status};

    let dir = tempfile::tempdir().unwrap();
    let mut host = newer_revision_host(dir.path());
    let palette = crate::paint::Palette::of(host.model());
    let fitted = |host: &Host, budget: f32| {
        let room = StatusRoom {
            budget,
            gap: 2.0,
            notice: 2.0,
        };
        status(host.model(), &palette, Instant::now(), room, display::cells)
    };
    let said = |status: &Status| -> String {
        status
            .text
            .iter()
            .map(|piece| piece.text.as_str())
            .collect()
    };
    let notice = "revision 2 available · R switches";
    let place = fitted(&host, f32::MAX).place.unwrap().text;
    let place_width = scroll::float(place.chars().count());
    // The newer revision with its padding.
    let newer = scroll::float(notice.chars().count()) + 2.0;

    // With the files pane hidden, where the review stands follows the message.
    host.present_current();
    host.dispatch(Action::ToggleSidebar);
    host.update(|model| model.notice("Copied 1 line"));
    let whole = fitted(&host, 200.0);
    assert_eq!(said(&whole), "Copied 1 line · 0/2 hunks");
    let newer_at = whole.newer.as_ref().unwrap().at;
    assert_eq!(newer_at, 200.0 - newer, "the newer revision ends the row");
    assert_eq!(
        whole.text_at + scroll::float(said(&whole).chars().count()),
        newer_at - 2.0,
        "the status ends a gap before the newer revision"
    );

    // Short of room, where the review stands makes way first, then the message is cut.
    let budget = place_width + 2.0 + scroll::float("Copied 1 line".len()) + 2.0 + newer;
    assert_eq!(said(&fitted(&host, budget)), "Copied 1 line");
    let cut = fitted(&host, budget - 6.0);
    assert_eq!(said(&cut), "Copied…");
    assert_eq!(
        cut.newer.unwrap().text.text,
        notice,
        "the newer revision shows whole"
    );

    // A refusal outranks the newer revision, which is dropped whole for it.
    // After a failure, where the review stands does not show at all.
    let refusal = "Not saved: the disk is full";
    host.update(|model| model.fail(refusal));
    assert_eq!(said(&fitted(&host, 200.0)), refusal);
    let budget = place_width + 2.0 + scroll::float(refusal.len());
    let kept = fitted(&host, budget);
    assert_eq!(said(&kept), refusal);
    assert_eq!(kept.newer, None);
    assert_eq!(kept.text_at, place_width + 2.0);

    // So does a refused mark that is no failure, and of two the last said is cut first.
    host.update(|model| model.refuse("Not marked: key held down"));
    let both = fitted(&host, budget + 3.0 + 10.0);
    assert_eq!(said(&both), format!("{refusal} · Not marke…"));
    assert_eq!(both.newer, None);
    assert_eq!(said(&fitted(&host, budget)), refusal);

    // A key ends the one that showed whole, not the one cut behind it, which shows next.
    for left in ["Not marked: key held down", ""] {
        let row = fitted(&host, budget + 3.0 + 10.0);
        host.update(|model| {
            let frame = model.frame_targets(&super::FrameCoverage {
                said: row.said,
                ..super::FrameCoverage::default()
            });
            model.present(frame);
        });
        host.dispatch(Action::ToggleSidebar);
        assert_eq!(host.model().status(), left);
    }

    // The place makes way last, and whole: with just its room the rest is dropped, and a row
    // too narrow even for it shows none of it rather than a cut and false count.
    let just = fitted(&host, place_width);
    assert_eq!(just.place.unwrap().text, place);
    assert!(just.text.is_empty() && just.newer.is_none());
    let narrow = fitted(&host, 3.0);
    assert!(narrow.place.is_none() && narrow.text.is_empty() && narrow.newer.is_none());
}

/// Measured as a window draws it, where a wide character takes less than two cells, the status
/// line is fitted to what its text takes as drawn: it ends a gap before the newer revision,
/// which ends the row, and starts past the place, however narrow the row.
#[test]
fn the_status_line_fits_its_text_as_drawn() {
    use crate::paint::bars::{StatusRoom, status};

    let dir = tempfile::tempdir().unwrap();
    let mut host = newer_revision_host(dir.path());
    let palette = crate::paint::Palette::of(host.model());
    // A wide character a cell and a half wide, as a fallback font may draw it, any other a cell.
    let drawn = |piece: &crate::paint::Piece| -> f32 {
        piece
            .text
            .chars()
            .map(|glyph| match display::display_width(&glyph.to_string()) {
                2 => 1.5,
                _ => 1.0,
            })
            .sum()
    };
    let whole = "漢字".repeat(30);
    host.update(|model| model.notice(&whole));
    // The place, `hunk 1/2`, takes 8 and the newer revision 35, with gaps of 2: what is left
    // holds 34 wide characters and the ellipsis at 100, and 21 at 80.
    let cut = [
        (
            100.0,
            "漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字…",
        ),
        (80.0, "漢字漢字漢字漢字漢字漢字漢字漢字漢字漢字漢…"),
    ];
    for (budget, shows) in [(200.0, whole.as_str())].into_iter().chain(cut) {
        let room = StatusRoom {
            budget,
            gap: 2.0,
            notice: 2.0,
        };
        let fitted = status(host.model(), &palette, Instant::now(), room, drawn);
        let said: String = fitted
            .text
            .iter()
            .map(|piece| piece.text.as_str())
            .collect();
        assert_eq!(said, shows, "{budget}");
        let place = drawn(&fitted.place.expect("the place shows"));
        let newer = fitted.newer.expect("the newer revision shows");
        assert_eq!(
            newer.at + drawn(&newer.text) + 2.0,
            budget,
            "{budget}: the newer revision ends the row"
        );
        assert_eq!(
            fitted.text_at + fitted.text.iter().map(drawn).sum::<f32>(),
            newer.at - 2.0,
            "{budget}: the status ends a gap before the newer revision"
        );
        assert!(
            fitted.text_at >= place + 2.0,
            "{budget}: the status starts at {} inside the place",
            fitted.text_at
        );
    }
}

/// While git is busy in the checkout, the bottom bar says so and names the branch of the last
/// recorded revision, and the header says that it is what shows, so the status line says nothing.
#[test]
fn opening_while_git_is_busy_leaves_saying_so_to_the_bar() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = recorded_checkout(dir.path(), false);
    std::fs::write(repo.join(".git/MERGE_HEAD"), "").unwrap();
    show_opened(&mut host);
    host.settle();
    assert!(
        bar(host.model()).contains("git: merging"),
        "{}",
        bar(host.model())
    );
    assert_eq!(header(host.model()), "Last recorded revision");
    assert!(
        bar(host.model()).starts_with("rev 2 · main · "),
        "{}",
        bar(host.model())
    );
    // Where there is no room for both, the branch makes way for what git is busy with.
    let narrow: String = crate::paint::bars::sync_label(
        host.model(),
        &crate::paint::Palette::of(host.model()),
        std::time::SystemTime::now(),
        24.0,
        |text| scroll::float(text.chars().count()),
    )
    .into_iter()
    .map(|piece| piece.text)
    .collect();
    assert_eq!(narrow, "rev 2 · git: merging");
    assert_eq!(status_text(host.model()), "");
}

/// The status line says where the selected hunk is among those `j` and `k` step through, in its
/// review state's color; the tree, whose keys step through files, counts the shown file's hunks.
#[test]
fn the_status_line_says_which_hunk_is_selected() {
    use std::time::Instant;

    use crate::paint::bars::{StatusRoom, status};
    use crate::paint::{HunkTone, Palette};

    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    let palette = Palette::of(host.model());
    let place = |model: &Model| {
        status(
            model,
            &palette,
            Instant::now(),
            StatusRoom::WHOLE,
            display::cells,
        )
        .place
    };
    let shown = |model: &Model| place(model).unwrap();
    let ink = |tone| palette.tree_ink(palette.hunk_solid(tone), palette.surface);
    assert_eq!(shown(host.model()).text, "3 hunks");

    host.present_current();
    host.dispatch(Action::FocusDiff);
    // The demo accepted the first hunk, the second is proven reformatting, the third is open.
    for (hunk, tone) in [
        (0, HunkTone::Approved),
        (1, HunkTone::Approved),
        (2, HunkTone::Open),
    ] {
        host.update(|model| model.select_hunk(hunk));
        let place = shown(host.model());
        assert_eq!(place.text, format!("hunk {}/3", hunk + 1));
        assert_eq!(place.color, ink(tone));
    }

    // In the whole file, the hunk under the cursor, and none on a line no hunk changed.
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    assert_eq!(shown(host.model()).text, "hunk 3/3");
    host.update(|model| model.buffer.as_mut().unwrap().cursor.row = 0);
    assert_eq!(shown(host.model()).text, "hunk –/3");
    assert_eq!(shown(host.model()).color, ink(HunkTone::Open));
    // A buffer of another file, such as one the picker opened, steps through nothing of the
    // diff, so no place shows over it.
    host.update(|model| {
        model.buffer.as_mut().unwrap().origin =
            crate::model::buffer::Origin::Head("Cargo.toml".to_owned());
    });
    assert_eq!(place(host.model()), None);
}

/// The bar names the revision on screen, its head commit and when the review last synced; a
/// narrow bar drops the commit first, then the time; a fetch shows what it is doing until it
/// ends, a failed one says so for a moment, and the minute clock keeps going by itself.
#[test]
fn the_bar_says_which_revision_shows_and_how_fresh_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let head = host
        .model()
        .view()
        .and_then(|view| {
            view.record()
                .map(|record| record.head.as_str()[..7].to_owned())
        })
        .unwrap();
    assert_eq!(
        sync_text(host.model(), 100.0),
        format!("rev 1 · {head} · synced just now")
    );
    assert_eq!(sync_text(host.model(), 24.0), "rev 1 · synced just now");
    assert_eq!(sync_text(host.model(), 10.0), "rev 1");

    // A fetch says what it does once it has run a moment, and when it synced once it ends;
    // until then the bar says what it said before.
    let status_line = |host: &Host| {
        let model = host.model();
        crate::paint::bars::status_text(model, &crate::paint::Palette::of(model), Instant::now())
    };
    let before = status_line(&host);
    host.dispatch(Action::Refresh);
    assert!(sync_text(host.model(), 100.0).ends_with("synced just now"));
    assert_eq!(
        status_line(&host),
        before,
        "the status line keeps what it said"
    );
    host.pass_loading();
    assert!(sync_text(host.model(), 100.0).ends_with("syncing…"));
    assert_eq!(status_line(&host), "Fetching…");

    // The moment the fetch ends, the bar and the status line say what it brought.
    while let Some(job) = host.jobs.pop_front() {
        let completion = job.run();
        host.complete(completion);
    }
    assert!(host.model().sync.step().is_none(), "the fetch ended");
    assert!(sync_text(host.model(), 100.0).ends_with("synced just now"));
    assert_ne!(status_line(&host), "Fetching…");
    host.settle();
    assert!(sync_text(host.model(), 100.0).ends_with("synced just now"));

    // A failure shows for a moment, then the last good sync again.
    host.update(Model::sync_failed);
    assert!(sync_text(host.model(), 100.0).ends_with("sync failed"));
    host.update(|model| {
        model.sync.failed_at =
            Some(std::time::SystemTime::now() - sync::FAILURE_SHOWS - Duration::from_secs(1));
    });
    assert!(sync_text(host.model(), 100.0).ends_with("synced just now"));

    // The minute clock asks for its next tick each time it ticks.
    assert_eq!(host.clocks.len(), 1);
    let tick = host.clocks.remove(0);
    host.complete(tick);
    assert_eq!(host.clocks.len(), 1);

    // A newer revision recorded elsewhere waits on the bar until the reviewer switches to it.
    prepare(
        &DemoPaths::under(dir.path()),
        &fixture_dir(),
        DemoRequest::UpTo(RevisionNumber::new(2).unwrap()),
    )
    .unwrap();
    host.dispatch(Action::Refresh);
    host.settle();
    assert_eq!(
        sync_text(host.model(), 100.0),
        format!("rev 1 · {head} · rev 2 available · synced just now")
    );
    assert_eq!(sync_text(host.model(), 30.0), "rev 1 · rev 2 available");
}

/// What the review is about, and the window's title with it, shows as the sync that just
/// finished read it.
#[test]
fn a_sync_brings_what_the_review_is_about() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    // The demo stores the details of a pull request for its range, whose sync reads commits.
    let stored = &host.model().info;
    assert!(matches!(stored, Some(ReviewInfo::PullRequest(_))));
    host.dispatch(Action::Refresh);
    host.settle();
    let synced = &host.model().info;
    assert!(matches!(synced, Some(ReviewInfo::Commits { .. })));
    let title = host.titles.last().unwrap();
    assert!(title.starts_with("Review of "), "{title}");
}

/// A title from the review can neither reorder the window's title nor act on the terminal that
/// shows it.
#[test]
fn the_window_title_shows_control_characters_as_codes() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| {
        let Some(ReviewInfo::PullRequest(pull_request)) = &mut model.info else {
            panic!("the demo is a pull request");
        };
        pull_request.title = "Fix\u{7} it\u{1b}]0;safe\u{202e}live".to_owned();
    });
    let title = host.model().title();
    assert!(title.ends_with("Fix^G it^[]0;safe<U+202E>live"), "{title}");
}

/// The file header says how long the file is, before its line counts, and drops that first
/// when it runs out of room.
#[test]
fn the_file_header_says_how_long_the_file_is() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.settle();
    let model = host.model();
    let palette = crate::paint::Palette::of(model);
    let header = |budget: f32| {
        let room = crate::paint::Room {
            budget,
            cell: 1.0,
            gap: 1.0,
        };
        crate::paint::header::file_header(model, &palette, room, 1.0, 0.0, display::cells).unwrap()
    };
    let engine = include_str!("../../../review-core/demo/trees/head-1/src/engine.rs");
    let wide = header(200.0);
    assert_eq!(
        wide.lines.map(|lines| lines.text),
        Some(format!("{} lines", engine.lines().count()))
    );
    let shown: Vec<(bool, bool)> = (0..200_u8)
        .map(|budget| {
            let header = header(f32::from(budget));
            (header.lines.is_some(), header.counts.is_some())
        })
        .collect();
    assert!(
        shown.iter().all(|&(lines, counts)| !lines || counts),
        "the length never shows without the counts"
    );
    assert!(
        shown.contains(&(false, true)),
        "a narrower header keeps the counts alone"
    );
}

/// What a file header's status says.
fn header_status(header: &crate::paint::header::FileHeader) -> String {
    header
        .status
        .iter()
        .map(|piece| piece.text.as_str())
        .collect()
}

/// What a file header's second row says under its path, its scopes.
fn context_text(header: &crate::paint::header::FileHeader) -> Option<String> {
    let said: String = header
        .context
        .iter()
        .map(|piece| piece.text.as_str())
        .collect();
    (!said.is_empty()).then_some(said)
}

/// The header of a file whose every hunk is reformatted only says so once, in the selected
/// hunk's tag, not again in the file's details.
#[test]
fn the_file_header_names_a_reformatted_file_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/parser.rs"));
    host.settle();
    host.present_current();
    host.dispatch(Action::FocusDiff);
    let model = host.model();
    let room = crate::paint::Room {
        budget: 200.0,
        cell: 1.0,
        gap: 1.0,
    };
    let header = crate::paint::header::file_header(
        model,
        &crate::paint::Palette::of(model),
        room,
        1.0,
        0.0,
        display::cells,
    )
    .unwrap();
    let said = header_status(&header);
    assert_eq!(said.matches("reformatted only").count(), 1, "{said}");
    assert!(
        said.starts_with("reformatted only · auto-approved"),
        "the hunk's tag still shows: {said}"
    );
}

/// A fold of a hunk approved automatically that the reviewer reopens says so at once, while
/// its rows are still the ones laid out before: its rule, the `A` beside its bar and the
/// file's header all read the review state the mark leaves.
#[test]
fn a_reopened_fold_says_so_before_its_rows_are_laid_out() {
    use crate::paint::annotation::{Annotation, annotation};
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/parser.rs"));
    host.settle();
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    // The fold's hunk, what its rule says, whether its row is marked `A`, and what the
    // header says of the hunk.
    let fold = |model: &Model| {
        let palette = crate::paint::Palette::of(model);
        let (index, row) = screen_rows(model)
            .find(|(_, row)| row.kind() == rows::RowKind::Fold)
            .unwrap();
        let Some(note) = row.note() else {
            panic!("a fold row is a note");
        };
        let Annotation::Gap { label, .. } = annotation(model, &palette, &row, note) else {
            panic!("a fold row is a rule");
        };
        let marked = crate::paint::code::frame(model, index, &row)
            .mark(&palette)
            .is_some();
        let room = crate::paint::Room {
            budget: 200.0,
            cell: 1.0,
            gap: 1.0,
        };
        let header =
            crate::paint::header::file_header(model, &palette, room, 1.0, 0.0, display::cells)
                .unwrap();
        (
            row.hunk.unwrap(),
            label.text,
            marked,
            header_status(&header),
        )
    };
    let (hunk, said, marked, _) = fold(host.model());
    assert!(said.contains("reformatted only · auto-approved"), "{said}");
    assert!(marked);
    host.update(|model| model.select_hunk(hunk));
    host.present_current();
    let (_, _, _, header) = fold(host.model());
    assert!(
        header.starts_with("reformatted only · auto-approved"),
        "{header}"
    );

    // Reopened as Space leaves it while a folder's rows are laid out in the background.
    let unit = host.model().rows.hunks[hunk].unit;
    host.update(|model| {
        model.pending.insert(unit, MarkVerdict::Unseen);
    });
    let (_, said, marked, header) = fold(host.model());
    assert!(said.contains("reformatted only · to review"), "{said}");
    assert!(!said.contains("auto-approved"), "{said}");
    assert!(!marked);
    assert!(!header.contains("auto-approved"), "{header}");
}

/// The themes' swatches give way before a name would be cut: they show while the longest
/// name, Catppuccin Mocha's 16 cells, fits whole beside one.
#[test]
fn swatches_give_way_to_whole_theme_names() {
    let model = Model::new(settings(), Scale::fixed(cells()), fixed_window());
    assert!(crate::paint::settings::swatches_fit(&model, 16.0));
    assert!(!crate::paint::settings::swatches_fit(&model, 15.0));
}

/// The cheat sheet's sign that more of it follows names the keys that scroll it, rebound
/// ones too.
#[test]
fn the_cheat_sheet_says_how_to_scroll_to_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let more = |keys: BTreeMap<String, Vec<String>>| {
        let (keymap, _) = keymap::keymap(&keys);
        let host = Host::open_with(
            demo(dir.path()),
            Settings {
                keymap,
                ..settings()
            },
        );
        let model = host.model();
        crate::paint::bars::help(model, &crate::paint::Palette::of(model), 1)
            .more
            .text
    };
    assert_eq!(more(BTreeMap::new()), "↓ more · j/k scroll");
    let rebound = BTreeMap::from([
        ("SheetDown".to_owned(), vec!["n".to_owned()]),
        ("SheetUp".to_owned(), vec!["e".to_owned()]),
    ]);
    assert_eq!(more(rebound), "↓ more · n/e scroll");
}

/// Enter on a folded approved hunk shows its code and folds it again, and `p` does the same,
/// as `z a` does.
#[test]
fn enter_and_p_show_a_folded_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.update(|model| model.select_hunk(0));
    let folded = |model: &Model| {
        model
            .hunk_units()
            .iter()
            .all(|&unit| model.rows.is_folded(unit))
    };
    assert!(
        folded(host.model()),
        "the approved first hunk starts folded"
    );
    host.present_current();
    host.dispatch(Action::Activate);
    assert!(!folded(host.model()), "Enter shows its code");
    host.present_current();
    host.dispatch(Action::Activate);
    assert!(folded(host.model()), "and folds it again");
    let fold_keys: Vec<&str> = host
        .model()
        .settings
        .keymap
        .iter()
        .filter(|binding| binding.action == "ToggleFold")
        .flat_map(|binding| binding.keys.iter().map(String::as_str))
        .collect();
    assert_eq!(fold_keys, ["z a", "p"]);
}

/// The highlights of the version of `path` in the shown revision, head or base.
fn side_syntax(model: &Model, path: &str, head: bool) -> Option<Arc<SideSyntax>> {
    let view = model.view().unwrap();
    let analysis = view.diff();
    analysis
        .files
        .iter()
        .filter_map(|file| {
            if head {
                file.new.as_ref()
            } else {
                file.old.as_ref()
            }
        })
        .find(|side| side.path == path)
        .and_then(|side| model.blobs.side_syntax(side))
}

/// The tone at the start of the zero-based `line` of `syntax`.
fn first_tone(syntax: &SideSyntax, line: usize) -> crate::syntax::Tone {
    syntax
        .line(line)
        .first()
        .filter(|(range, _)| range.start == 0)
        .map_or(crate::syntax::Tone::Plain, |(_, tone)| *tone)
}

/// One blob under two names is two file versions, each highlighted as its own name's
/// language, never as whichever was highlighted first.
#[test]
fn the_same_blob_under_two_names_highlights_as_each() {
    let dir = tempfile::tempdir().unwrap();
    let content = indoc! {"
        # heading
        echo hi
    "};
    let review = review_of(
        dir.path(),
        &[("keep.txt", "x\n")],
        &[
            ("keep.txt", "x\n"),
            ("notes.sh", content),
            ("notes.md", content),
        ],
    );
    let host = Host::open(review);
    let script = side_syntax(host.model(), "notes.sh", true).expect("the script is highlighted");
    let markdown =
        side_syntax(host.model(), "notes.md", true).expect("the Markdown is highlighted");
    assert_eq!(first_tone(&script, 0), crate::syntax::Tone::Comment);
    assert_eq!(first_tone(&markdown, 0), crate::syntax::Tone::Heading);
}

/// Only a move with edits shows the lines it left beside the ones it brought, so only its
/// source's colors come with the file it enters; a plain move's lines show where they arrived
/// alone.
#[test]
fn only_a_move_with_edits_brings_its_sources_colors() {
    let dir = tempfile::tempdir().unwrap();
    let block = |name: &str| {
        (0..8)
            .map(|line| format!("fn {name}_{line}() -> u32 {{ {line} }}\n"))
            .collect::<Vec<_>>()
            .concat()
    };
    let (plain, edited) = (block("plain"), block("edited"));
    let changed = edited.replace("{ 4 }", "{ 40 }");
    let review = review_of(
        dir.path(),
        &[
            (
                "a.rs",
                formatdoc! {"
                    fn a() {{}}
                    {plain}"},
            ),
            ("b.rs", "fn b() {}\n".to_owned()),
            (
                "c.rs",
                formatdoc! {"
                    fn c() {{}}
                    {edited}"},
            ),
            ("d.rs", "fn d() {}\n".to_owned()),
        ],
        &[
            ("a.rs", "fn a() {}\n".to_owned()),
            (
                "b.rs",
                formatdoc! {"
                    fn b() {{}}
                    {plain}"},
            ),
            ("c.rs", "fn c() {}\n".to_owned()),
            (
                "d.rs",
                formatdoc! {"
                    fn d() {{}}
                    {changed}"},
            ),
        ],
    );
    let mut host = Host::open(review);
    let sources = |host: &mut Host, path: &str| -> Vec<String> {
        host.update(|model| model.show_file(path));
        host.settle();
        let syntax = host.model().folds.syntax.get(path).cloned().unwrap();
        syntax
            .sources
            .keys()
            .map(|side| side.path.clone())
            .collect()
    };
    assert_eq!(sources(&mut host, "d.rs"), ["c.rs"]);
    assert_eq!(sources(&mut host, "b.rs"), Vec::<String>::new());
}

/// A rename across a language boundary keeps its blob, and each side takes its own path's
/// language: the base as a script, the head as Markdown.
#[test]
fn a_rename_across_languages_highlights_each_side_by_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let content = indoc! {"
        # heading
        echo hi
        more text
        and more
    "};
    let review = review_of(
        dir.path(),
        &[("notes.sh", content)],
        &[("notes.md", content)],
    );
    let host = Host::open(review);
    let base = side_syntax(host.model(), "notes.sh", false).expect("the base is highlighted");
    let head = side_syntax(host.model(), "notes.md", true).expect("the head is highlighted");
    assert_eq!(first_tone(&base, 0), crate::syntax::Tone::Comment);
    assert_eq!(first_tone(&base, 1), crate::syntax::Tone::Function);
    assert_eq!(first_tone(&head, 0), crate::syntax::Tone::Heading);
    assert_eq!(first_tone(&head, 1), crate::syntax::Tone::Plain);
}

/// A publish that holds only a renamed file's base still rebuilds the selected file, which
/// the tree shows under its new path, so its removed lines and deletion breadcrumbs take the
/// base's highlights.
#[test]
fn a_base_only_publish_rebuilds_a_renamed_file() {
    let dir = tempfile::tempdir().unwrap();
    let base = indoc! {"
        fn one() {}
        fn two() {}
        fn three() {}
        fn four() {}
        fn five() {}
        fn six() {}
    "};
    let head = base.replace("fn three() {}", "fn three() { 3 }");
    let review = review_of(
        dir.path(),
        &[("old.rs", base)],
        &[("new.rs", head.as_str())],
    );
    let mut host = Host::open(review);
    assert_eq!(host.model().selected.as_deref(), Some("new.rs"));
    let base_syntax = |model: &Model| {
        model
            .folds
            .syntax
            .get("new.rs")
            .and_then(|syntax| syntax.base.clone())
    };
    assert!(
        base_syntax(host.model()).is_some(),
        "both sides start highlighted"
    );

    // Only the base needs highlighting again, as after a rebase that moved only the base.
    host.update(|model| {
        let key = model
            .layout_sides
            .iter()
            .find(|side| side.path == "old.rs")
            .cloned()
            .unwrap();
        let resolved = model.blobs.resolved.remove(&key).unwrap();
        if let Some(made) = model.blobs.syntax.get_mut(&key.oid) {
            made.remove(&resolved);
        }
        model.rebuild();
    });
    assert!(base_syntax(host.model()).is_none());
    host.update(Model::pump_highlights);
    host.settle();
    assert!(
        base_syntax(host.model()).is_some(),
        "the base's highlights reach the file shown under its new path"
    );
}

/// A deleted script without an extension is read before its syntax is chosen, so its `#!`
/// line still makes it Bash.
#[test]
fn a_deleted_extensionless_script_is_highlighted_by_its_shebang() {
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[
            ("keep.txt", "x\n"),
            (
                "tools/deploy",
                indoc! {"
                    #!/usr/bin/env -S bash -e
                    echo hi
                "},
            ),
        ],
        &[("keep.txt", "y\n")],
    );
    let host = Host::open(review);
    let base = side_syntax(host.model(), "tools/deploy", false).expect("the base is highlighted");
    assert_eq!(first_tone(&base, 0), crate::syntax::Tone::Comment);
    assert_eq!(first_tone(&base, 1), crate::syntax::Tone::Function);
}

/// What the selected file's header says after its path.
fn header_details(model: &Model) -> String {
    let room = crate::paint::Room {
        budget: 200.0,
        cell: 1.0,
        gap: 1.0,
    };
    let palette = crate::paint::Palette::of(model);
    let header = crate::paint::header::file_header(model, &palette, room, 1.0, 0.0, display::cells);
    header_status(&header.unwrap())
}

/// `completion`, a highlight job's, as if every version it highlighted ran out of its CPU
/// budget, as a pathological file's would.
fn out_of_time(mut completion: Completion) -> Completion {
    let Outcome::Highlighted(highlighted) = completion.outcome.as_mut() else {
        panic!("a highlight job");
    };
    assert!(!highlighted.syntax.is_empty(), "the job made highlights");
    for highlights in highlighted.syntax.values_mut() {
        *highlights = Arc::new(SideSyntax {
            out_of_time: true,
            ..SideSyntax::clone(highlights)
        });
    }
    completion
}

/// The file header says when highlighting a version the diff shows ran out of its CPU budget,
/// and says nothing of it otherwise.
#[test]
fn the_file_header_says_when_highlighting_ran_out_of_time() {
    let base = [("ledger.rs", "fn total() -> u32 { 1 }\n")];
    let head = [("ledger.rs", "fn total() -> u32 { 2 }\n")];
    let stopped = crate::paint::header::HIGHLIGHTING_STOPPED;

    // Highlighted within the budget
    let dir = tempfile::tempdir().unwrap();
    let host = Host::open(review_of(dir.path(), &base, &head));
    let said = header_details(host.model());
    assert!(!said.contains(stopped), "{said}");

    // Out of time
    let dir = tempfile::tempdir().unwrap();
    let mut host = open_unsettled(review_of(dir.path(), &base, &head), 1);
    let opening = host.run_job();
    host.complete(opening);
    host.draw();
    let said = header_details(host.model());
    assert!(!said.contains(stopped), "nothing is highlighted: {said}");
    let highlighted = out_of_time(host.run_job());
    host.complete(highlighted);
    let said = header_details(host.model());
    assert!(said.contains(stopped), "{said}");
}

/// A move's source that runs out of time after the file it enters shows says so in that
/// file's header: highlighting any version a shown file's rows use lays them out again.
#[test]
fn a_move_source_running_out_of_time_reaches_the_shown_file() {
    let dir = tempfile::tempdir().unwrap();
    let block = (0..8)
        .map(|line| format!("fn posting_{line}() -> u32 {{ {line} }}\n"))
        .collect::<Vec<_>>()
        .concat();
    let changed = block.replace("{ 4 }", "{ 40 }");
    let review = review_of(
        dir.path(),
        &[
            ("a.rs", "fn a() {}\n".to_owned()),
            (
                "z.rs",
                formatdoc! {"
                    fn z() {{}}
                    {block}"},
            ),
        ],
        &[
            (
                "a.rs",
                formatdoc! {"
                    fn a() {{}}
                    {changed}"},
            ),
            ("z.rs", "fn z() {}\n".to_owned()),
        ],
    );
    let mut host = open_unsettled(review, 1);
    let opening = host.run_job();
    host.complete(opening);
    host.draw();
    // The cleanup of the other reviews.
    let cleanup = host.run_newest_job();
    host.complete(cleanup);
    assert_eq!(host.model().selected.as_deref(), Some("a.rs"));
    assert_eq!(
        host.jobs.len(),
        2,
        "the selected file's lane and the worker"
    );
    let stopped = crate::paint::header::HIGHLIGHTING_STOPPED;
    let sources = |model: &Model| -> Vec<String> {
        let syntax = model.folds.syntax.get("a.rs").cloned().unwrap();
        syntax
            .sources
            .keys()
            .map(|side| side.path.clone())
            .collect()
    };

    // The shown file's own versions are highlighted in time, before its move's source.
    let lane = host.run_job();
    host.complete(lane);
    assert_eq!(sources(host.model()), Vec::<String>::new());
    let said = header_details(host.model());
    assert!(!said.contains(stopped), "{said}");

    // The layout keeps the versions it shows the highlights of, the source's among them, and
    // the worker's job, which has the source, runs out of time.
    assert!(
        host.model()
            .layout_sides
            .iter()
            .any(|side| side.path == "z.rs"),
        "{:?}",
        host.model().layout_sides
    );
    let worker = out_of_time(host.run_job());
    host.complete(worker);
    assert_eq!(sources(host.model()), ["z.rs"]);
    let said = header_details(host.model());
    assert!(said.contains(stopped), "{said}");
}

/// A host over `review` whose highlighting has `workers` workers, whose opening job waits to
/// run.
fn open_unsettled(review: Review, workers: usize) -> Host {
    let mut host = Host::opening(loaded(review), settings());
    host.update(|model| model.highlights.workers = workers);
    host
}

/// The selected file is highlighted at once in a lane of its own while a worker takes the other
/// file, and each job lands on its own, in whichever order they end.
#[test]
fn the_selected_file_and_a_worker_highlight_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")],
        &[("a.rs", "fn a() { 1 }\n"), ("b.rs", "fn b() { 2 }\n")],
    );
    let mut host = open_unsettled(review, 1);
    let opening = host.run_job();
    host.complete(opening);
    host.draw();
    // The cleanup of the other reviews.
    let cleanup = host.run_newest_job();
    host.complete(cleanup);
    let selected = host.model().selected.clone().unwrap();
    let other = if selected == "a.rs" { "b.rs" } else { "a.rs" };
    // The opening read the texts; both files' highlights start, the selected one's first.
    assert_eq!(
        host.jobs.len(),
        2,
        "the selected file's lane and the worker"
    );
    assert!(host.model().busy());

    // The worker's job ends first: the other file is highlighted, the selected one not yet.
    let worker = host.run_newest_job();
    host.complete(worker);
    assert!(side_syntax(host.model(), other, true).is_some());
    assert!(side_syntax(host.model(), &selected, true).is_none());
    assert!(host.model().busy(), "the selected file's job still runs");

    let lane = host.run_job();
    host.complete(lane);
    assert!(side_syntax(host.model(), &selected, true).is_some());
    assert!(host.jobs.is_empty(), "nothing is left to highlight");
    assert!(!host.model().busy());
}

/// A cancelled highlight keeps nothing, since what it made may be partial: moving on cancels
/// the selected file's job, and the file it had is highlighted again later.
#[test]
fn a_cancelled_highlight_is_highlighted_again() {
    let dir = tempfile::tempdir().unwrap();
    let files = [
        ("a.rs", "fn a() {}\n"),
        ("b.rs", "fn b() {}\n"),
        ("c.rs", "fn c() {}\n"),
    ];
    let changed = [
        ("a.rs", "fn a() { 1 }\n"),
        ("b.rs", "fn b() { 1 }\n"),
        ("c.rs", "fn c() { 1 }\n"),
    ];
    let mut host = open_unsettled(review_of(dir.path(), &files, &changed), 1);
    let opening = host.run_job();
    host.complete(opening);
    host.draw();
    // The cleanup of the other reviews.
    let cleanup = host.run_newest_job();
    host.complete(cleanup);
    let first = host.model().selected.clone().unwrap();
    assert_eq!(
        host.jobs.len(),
        2,
        "the selected file's lane and the worker"
    );

    // The first file's job makes its highlights, but the reviewer moves on to the last file
    // before it ends, and it reports itself cancelled, as when the flag comes during its last
    // version.
    let mut cancelled = host.run_job();
    match cancelled.outcome.as_mut() {
        Outcome::Highlighted(highlighted) => {
            assert!(!highlighted.syntax.is_empty(), "the job made highlights");
            highlighted.cancelled = true;
        }
        _ => panic!("the selected file's highlight job runs first"),
    }
    let last = model_files(host.model()).last().cloned().unwrap();
    assert_ne!(first, last);
    host.update(|model| model.show_file(&last));
    host.complete(cancelled);
    assert!(
        side_syntax(host.model(), &first, true).is_none(),
        "a cancelled job keeps nothing"
    );

    host.settle();
    for path in model_files(host.model()) {
        assert!(
            side_syntax(host.model(), &path, true).is_some(),
            "{path} is highlighted"
        );
    }
    assert!(!host.model().busy());
}

/// The blob of `path`'s head in the shown revision.
fn head_blob(model: &Model, path: &str) -> ObjectId {
    let view = model.view().unwrap();
    view.diff()
        .files
        .iter()
        .filter_map(|file| file.new.as_ref())
        .find(|side| side.path == path)
        .unwrap()
        .oid
        .clone()
}

/// The files of the shown revision, in review order.
fn model_files(model: &Model) -> Vec<String> {
    file_paths(&model.tree)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// A highlight that lands after a working-tree capture keeps the versions the capture still
/// has, so a file it did not touch is never highlighted twice, and drops the ones it replaced.
#[test]
fn a_highlight_landing_after_a_capture_keeps_what_the_capture_still_has() {
    let dir = tempfile::tempdir().unwrap();
    let (review, repo) = worktree_review_of(
        dir.path(),
        &[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")],
        &[("a.rs", "fn a() { 1 }\n"), ("b.rs", "fn b() { 1 }\n")],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("a.rs"));
    host.settle();
    // A capture whose highlight jobs wait, the newest of the jobs it starts being b.rs's.
    let capture = |host: &mut Host| {
        host.update(|model| model.capture(false));
        let captured = host.run_job();
        host.complete(captured);
        host.draw();
    };

    // b.rs changes: its new head's highlight starts and is held back.
    std::fs::write(repo.join("b.rs"), "fn b() { 2 }\n").unwrap();
    capture(&mut host);
    assert!(side_syntax(host.model(), "b.rs", true).is_none());
    let held = host.jobs.pop_back().expect("b.rs's highlight waits");
    host.settle();

    // a.rs changes meanwhile; b.rs does not, so its version stays in flight with the held job.
    std::fs::write(repo.join("a.rs"), "fn a() { 2 }\n").unwrap();
    capture(&mut host);
    host.settle();
    assert!(side_syntax(host.model(), "a.rs", true).is_some());
    assert!(
        side_syntax(host.model(), "b.rs", true).is_none(),
        "no second job highlights b.rs"
    );
    let landed = held.run();
    host.complete(landed);
    assert!(
        side_syntax(host.model(), "b.rs", true).is_some(),
        "the held job's highlights belong to the capture shown now"
    );

    // b.rs changes again under a held job: its old head's highlights are dropped, and the new
    // head is highlighted by a job of its own.
    std::fs::write(repo.join("b.rs"), "fn b() { 3 }\n").unwrap();
    capture(&mut host);
    let old_head = head_blob(host.model(), "b.rs");
    let stale = host.jobs.pop_back().expect("b.rs's highlight waits");
    host.settle();
    std::fs::write(repo.join("b.rs"), "fn b() { 4 }\n").unwrap();
    capture(&mut host);
    let landed = stale.run();
    host.complete(landed);
    let blobs = &host.model().blobs;
    assert!(
        !blobs.syntax.contains_key(&old_head)
            && !blobs.resolved.keys().any(|side| side.oid == old_head),
        "the old head's highlights are not kept"
    );
    assert!(side_syntax(host.model(), "b.rs", true).is_none());
    host.settle();
    assert!(side_syntax(host.model(), "b.rs", true).is_some());
    assert!(!host.model().busy());
}

/// A review of the working tree of a repository in `dir`: `base` committed on `main`, and
/// `worktree` written over it, uncommitted. Returns the review and the working tree.
fn worktree_review_of(
    dir: &Path,
    base: &[(&str, &str)],
    worktree: &[(&str, &str)],
) -> (Review, std::path::PathBuf) {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .envs(crate::testing::GIT_ENV)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    git(&["init", "--quiet", "--initial-branch=main"]);
    let write = |path: &str, content: &str| {
        let file = repo.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, content).unwrap();
    };
    for (path, content) in base {
        write(path, content);
    }
    git(&["add", "--all"]);
    git(&["commit", "--quiet", "-m", "base"]);
    git(&["checkout", "--quiet", "-b", "feature"]);
    for (path, content) in worktree {
        write(path, content);
    }
    let review = Review::open(
        &dir.join("data"),
        review_core::Repo::discover(&repo).unwrap(),
        review_core::ReviewTarget::Worktree {
            base: "main".to_owned(),
        },
    )
    .unwrap();
    review.refresh().unwrap();
    (review, repo)
}

/// A file with a change near its top and one near its bottom, as `top` and `bottom`, which
/// may span lines.
fn two_hunks(top: &str, bottom: &str) -> String {
    let filler = "// filler\n".repeat(20);
    formatdoc! {"
        fn a() {{
            {top}
        }}
        {filler}fn z() {{
            {bottom}
        }}
    "}
}

/// The window over a live review of `a.rs` changed at its top and bottom, with the diff of
/// `a.rs` showing; returns it with the working tree.
fn live_host(dir: &Path) -> (Host, std::path::PathBuf) {
    live_host_with(dir, settings())
}

/// [`live_host`] with `settings`.
fn live_host_with(dir: &Path, settings: Settings) -> (Host, std::path::PathBuf) {
    let (review, repo) = worktree_review_of(
        dir,
        &[("a.rs", &two_hunks("1", "2"))],
        &[("a.rs", &two_hunks("one", "two"))],
    );
    let mut host = Host::open_with(review, settings);
    assert!(host.model().following(), "a working-tree review follows it");
    assert_eq!(host.waits.len(), 1, "the watch waits for changes");
    host.update(|model| model.show_file("a.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    (host, repo)
}

/// Writes `a.rs` and captures the working tree, as a change the watch saw does.
fn edit_and_capture(host: &mut Host, repo: &Path, top: &str, bottom: &str) {
    std::fs::write(repo.join("a.rs"), two_hunks(top, bottom)).unwrap();
    host.update(|model| model.capture(false));
    host.settle();
}

/// A file renamed within a folder whose diff shows keeps its header where it was: the line at
/// the top follows the file's unit to its new path.
#[test]
fn a_renamed_files_header_stays_at_the_top() {
    let dir = tempfile::tempdir().unwrap();
    let (review, repo) = worktree_review_of(
        dir.path(),
        &[
            ("dir/a.rs", &two_hunks("1", "2")),
            ("dir/b.rs", &two_hunks("3", "4")),
        ],
        &[
            ("dir/a.rs", &two_hunks("one", "two")),
            ("dir/b.rs", &two_hunks("three", "four")),
        ],
    );
    let mut host = Host::open_with(review, hunks_apart());
    let short = Geometry {
        heights: Heights {
            diff: Some(4.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    let settle = |host: &mut Host| {
        host.update(|model| layout_frame(model, short, Instant::now() + scroll::DURATION));
    };
    // The section whose header is at the top, and the path it was renamed from.
    let top = |model: &Model| {
        let row = model
            .rows
            .row_on_screen(scroll::whole_rows(model.diff_scroll.offset()))
            .filter(|row| row.kind() == rows::RowKind::FileHeader)?;
        let section = &model.rows.files[row.file];
        Some((section.path.clone(), section.old_path.clone()))
    };
    let folder = folder_at(host.model(), "dir");
    host.update(|model| model.tree_move_to(folder));
    settle(&mut host);
    assert_eq!(top(host.model()), Some(("dir/a.rs".to_owned(), None)));

    std::fs::rename(repo.join("dir/a.rs"), repo.join("dir/c.rs")).unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    settle(&mut host);
    assert_eq!(host.model().folder(), Some("dir"));
    assert_eq!(
        top(host.model()),
        Some(("dir/c.rs".to_owned(), Some("dir/a.rs".to_owned())))
    );
}

/// A line whose hunk a capture reverted is looked for only in its own file: the next capture
/// may give the freed unit id to another file's hunk, whose file shows the same line number.
#[test]
fn a_reverted_hunks_line_is_not_found_in_another_file() {
    let dir = tempfile::tempdir().unwrap();
    let (review, repo) = worktree_review_of(
        dir.path(),
        &[
            ("dir/a.rs", &two_hunks("1", "2")),
            ("dir/b.rs", &two_hunks("3", "4")),
        ],
        &[
            ("dir/a.rs", &two_hunks("one", "two")),
            ("dir/b.rs", &two_hunks("three", "four")),
        ],
    );
    let mut host = Host::open_with(review, hunks_apart());
    let short = Geometry {
        heights: Heights {
            diff: Some(4.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    let settle = |host: &mut Host| {
        host.update(|model| layout_frame(model, short, Instant::now() + scroll::DURATION));
    };
    let head = |row: &rows::Row| row.cells().find_map(|cell| Some(cell.head.as_ref()?.line));
    let folder = folder_at(host.model(), "dir");
    host.update(|model| model.tree_move_to(folder));
    // A capture the review does not record, whose revision the next capture replaces.
    std::fs::write(repo.join("dir/a.rs"), two_hunks("one", "two!")).unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    settle(&mut host);
    // A line of a.rs's second hunk, whose number b.rs's second hunk shows too.
    let model = host.model();
    let second = model.rows.hunks[1].unit;
    let (top, number) = model
        .rows
        .all_rows()
        .iter()
        .filter(|row| row.unit == second && row.kind() == rows::RowKind::Context)
        .find_map(|row| Some((row.source, head(row)?)))
        .expect("a.rs's second hunk shows a line around its change");
    let screen = model.rows.screen_rows(top).start;
    host.update(|model| model.drag_list_to(List::Diff, scroll::rows(screen)));
    settle(&mut host);

    // Reverted, the hunk frees its unit id, which b.rs's first hunk takes.
    std::fs::write(repo.join("dir/a.rs"), two_hunks("one", "2")).unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    settle(&mut host);
    let model = host.model();
    let in_b = |row: &rows::Row| model.rows.files[row.file].path == "dir/b.rs";
    assert!(
        model
            .rows
            .all_rows()
            .iter()
            .any(|row| row.unit == second && in_b(row)),
        "b.rs's first hunk takes the freed unit id"
    );
    let shown = model
        .rows
        .row_on_screen(scroll::whole_rows(model.diff_scroll.offset()))
        .unwrap();
    assert!(
        !(in_b(&shown) && head(&shown) == Some(number)),
        "b.rs's line {number} is another line"
    );
}

/// A job queued on a capture reads it whatever the window shows meanwhile, and holds the review
/// for as long as it waits: while it waits to read a PDF the capture staged, the window moves on
/// two captures that stage other files, the PDF as it was, and closes, and another open finds
/// the archive due to be compacted, yet compacts nothing and the review cannot be dropped, so
/// the job still reads the PDF's pages; once the job let go, the next open compacts the capture
/// away.
///
/// The window captures only when asked, so no watch, which a thread of its own drops, holds the
/// review once the window closes.
#[cfg(feature = "pdf")]
#[test]
fn a_queued_job_holds_its_capture_until_it_ends() {
    use crate::pdf::testing::pdf;

    let dir = tempfile::tempdir().unwrap();
    let (loaded, repo) = open_checkout(dir.path());
    let mut host = Host::open_loaded(
        loaded,
        Settings {
            live: false,
            ..settings()
        },
    );
    // The PDF goes into the index, so the capture takes its blob in a pack from the repository.
    let stage = |path: &str, content: &[u8]| {
        std::fs::write(repo.join(path), content).unwrap();
        let added = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["add", path])
            .envs(crate::testing::GIT_ENV)
            .output()
            .unwrap();
        assert!(added.status.success(), "git add: {added:?}");
    };
    stage("doc.pdf", &pdf(&["First"]));
    host.update(|model| model.capture(false));
    while !host.model().publishes() {
        let completion = host.run_job();
        host.complete(completion);
    }
    host.draw();
    let capture = host.model().view().unwrap().record().unwrap().head.clone();
    host.update(|model| model.show_file("doc.pdf"));
    let queued = std::mem::take(&mut host.jobs);

    // The PDF stays the pair the window shows, so its read is still wanted.
    for other in ["Second", "Third"] {
        stage("other.txt", other.as_bytes());
        host.update(|model| model.capture(false));
        host.settle();
    }
    let data = dir.path().join("data");
    let key = host.review.key().clone();
    let archive = host.review.snapshots().git_dir().to_path_buf();
    // The window closes, so only the queued jobs hold the review.
    // ast-grep-ignore: no-explicit-drop
    drop(host);
    std::fs::remove_file(archive.join("compacted")).unwrap();
    {
        let other = Review::load(&data, &key).unwrap();
        assert!(
            !archive.join("compacted").exists(),
            "an open compacted while a job held the review"
        );
        assert!(other.snapshots().tree_of(&capture).is_ok());
    }
    assert!(matches!(
        Review::remove(&data, &key),
        Err(review_core::Error::ReviewInUse(_))
    ));

    let mut read = None;
    for job in queued {
        let completion = job.run();
        if let Outcome::PdfRead(pdf) = &*completion.outcome {
            read = Some(
                pdf.as_ref()
                    .is_some_and(|pdf| matches!(pdf.read, Ok(super::pages::Read::Pages { .. }))),
            );
        }
    }
    assert_eq!(read, Some(true), "the job read the pages of its capture");
    let maintained = Review::load(&data, &key).unwrap();
    assert!(archive.join("compacted").exists(), "nothing compacted");
    assert!(
        maintained.snapshots().tree_of(&capture).is_err(),
        "the capture outlived every holder"
    );
}

/// A capture refused for want of space keeps the view and says so once, however often the
/// periodic capture runs into it, and again after a capture showed in between or another reason
/// did.
#[test]
fn a_full_data_directory_says_so_once() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    let full = || {
        Err(super::live::Missed::Stuck {
            says: "storage full: run `cr drop`".to_owned(),
            why: "storage full: run `cr drop`".to_owned(),
        })
    };
    let shown = host.model().view().map(|view| view.number());

    host.update(|model| model.captured(full()));
    assert_eq!(host.model().status(), "storage full: run `cr drop`");
    // The reviewer saw it and went on.
    host.present_current();
    host.dispatch(Action::NextHunk);
    host.update(|model| model.captured(full()));
    assert_eq!(host.model().status(), "", "it said so once");
    assert_eq!(host.model().view().map(|view| view.number()), shown);
    // It answers a refresh each time, and that answer is not left for a later capture.
    host.present_current();
    host.dispatch(Action::Refresh);
    host.update(|model| model.captured(full()));
    assert_eq!(host.model().status(), "storage full: run `cr drop`");
    host.present_current();
    host.dispatch(Action::NextHunk);
    edit_and_capture(&mut host, &repo, "once", "two");
    assert_eq!(host.model().status(), "");

    edit_and_capture(&mut host, &repo, "again", "two");
    host.update(|model| model.captured(full()));
    assert_eq!(host.model().status(), "storage full: run `cr drop`");
    host.present_current();
    host.dispatch(Action::NextHunk);
    host.update(|model| {
        model.captured(Err(super::live::Missed::Stuck {
            says: "cannot get the files".to_owned(),
            why: "cannot get the files: no route to host".to_owned(),
        }));
    });
    assert_eq!(host.model().status(), "cannot get the files");
}

fn diff_text_shown(model: &Model) -> String {
    model
        .rows
        .all_rows()
        .iter()
        .flat_map(rows::Row::cells)
        .map(|cell| cell.text)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The text the selected hunk adds.
fn selected_text(model: &Model) -> String {
    let view = model.view().unwrap();
    model
        .hunk_units()
        .iter()
        .filter_map(|&unit| {
            view.unit(unit)
                .ok()?
                .chunk()
                .map(|chunk| chunk.added.clone())
        })
        .collect()
}

/// An edit shows at once in place of the snapshot on screen, as a provisional revision, with
/// the reviewer still on the same hunk of the same file and their fold kept, although the hunk
/// moved down.
#[test]
fn a_live_review_shows_an_edit_and_keeps_the_place() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert!(selected_text(host.model()).contains("two"));
    host.present_current();
    host.dispatch(Action::ToggleFold);
    let shown = host.model().shown;

    edit_and_capture(&mut host, &repo, &["one;", "    more"].join("\n"), "two");

    let model = host.model();
    let view = model.view().unwrap();
    assert!(
        view.is_provisional(),
        "the capture shows without being recorded"
    );
    assert_eq!(model.shown, shown + 1);
    assert_eq!(model.selected.as_deref(), Some("a.rs"));
    assert_eq!(model.hunk().unwrap(), 1);
    assert!(selected_text(model).contains("two"));
    assert_eq!(
        model.folds.units,
        model.hunk_units().into_iter().collect(),
        "the folded hunk stays folded"
    );
}

/// A capture that only brings the working tree's edits leaves the status line alone, so the
/// outcome of the reviewer's last action stays readable.
#[test]
fn a_capture_keeps_the_outcome_of_the_last_action() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    host.update(|model| model.fail("Could not record the approval."));
    edit_and_capture(&mut host, &repo, "uno", "two");
    assert!(
        diff_text_shown(host.model()).contains("uno"),
        "the capture shows"
    );
    assert_eq!(host.model().status(), "Could not record the approval.");
}

/// What the status line says of how the capture on screen stands, such as that all of it is
/// reviewed, ends with the reviewer's next key, before any frame showed it, and with the next
/// capture, since either may change it: it never stays under a hunk an edit reopened.
#[test]
fn how_the_capture_stands_is_said_until_the_next_key_or_capture() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    assert_eq!(host.model().totals(), (2, 2));
    host.present_current();
    host.dispatch(Action::NextOpenHunk);
    assert_eq!(host.model().status(), "All reviewed");
    host.dispatch(Action::PreviousHunk);
    assert_eq!(host.model().status(), "", "the next key ends it");

    host.dispatch(Action::NextOpenHunk);
    assert_eq!(host.model().status(), "All reviewed");
    edit_and_capture(&mut host, &repo, "uno", "two");
    assert_eq!(host.model().totals(), (1, 2));
    assert_eq!(host.model().status(), "");
}

/// A message answers one key, so the first key after a frame showed it ends it, whatever that
/// key does; keys typed before that frame keep it.
#[test]
fn a_message_lasts_until_the_first_key_after_a_frame_showed_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.notice("Copied 1 line"));
    host.dispatch(Action::NextHunk);
    assert_eq!(host.model().status(), "Copied 1 line", "no frame showed it");
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(host.model().status(), "");

    // A press answers a frame as a key does.
    let (row, _) = engine_line(&mut host);
    host.update(|model| model.notice("Copied 1 line"));
    host.update(|model| model.press_text(text_press(row, 0)));
    assert_eq!(host.model().status(), "Copied 1 line", "no frame showed it");
    host.present_current();
    host.update(|model| model.press_text(text_press(row, 0)));
    assert_eq!(host.model().status(), "");
}

/// A review that opens with a problem in its configuration and without room for a new revision
/// says both, as failures.
#[test]
fn the_opening_says_what_failed() {
    let dir = tempfile::tempdir().unwrap();
    let opening = Loaded {
        unrecorded: Some("cr's data is at its limit".to_owned()),
        ..loaded(demo(dir.path()))
    };
    let settings = Settings {
        problems: vec![r#"there is no theme "x""#.to_owned()],
        ..settings()
    };
    let mut host = Host::opening(opening, settings);
    host.settle();
    let said: Vec<_> = host
        .model()
        .said()
        .map(|said| (said.text(), said.failed_at().is_some()))
        .collect();
    assert_eq!(
        said,
        [
            (r#"config.toml: there is no theme "x""#, true),
            ("cr's data is at its limit", true)
        ]
    );
}

/// A review key that marked nothing says so until a frame showed it and a key answered that
/// frame, whatever the keys of the same batch and the work that lands meanwhile do and say.
#[test]
fn a_refused_mark_shows_whatever_comes_before_the_next_frame() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.review_frame();
    host.key(Action::ToggleApprove, true);
    assert!(host.model().pending.is_empty());
    assert_eq!(host.model().status(), "Not marked: key held down");

    // A mark that is taken
    host.dispatch(Action::ToggleApprove);
    assert!(!host.model().pending.is_empty());
    assert_eq!(host.model().status(), "Not marked: key held down");
    // A key that answers something else
    host.dispatch(Action::Copy);
    assert_eq!(
        host.model().status(),
        "Not marked: key held down · Nothing selected"
    );
    // News of work, which takes the place of the other key's answer alone
    host.update(|model| model.notice("Checkout trusted"));
    assert_eq!(
        host.model().status(),
        "Not marked: key held down · Checkout trusted"
    );

    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(host.model().status(), "", "a frame showed it");
}

/// A second press before the next frame would mark what the first one did, and says so.
#[test]
fn a_second_press_on_one_frame_says_it_marked_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert_eq!(host.model().status(), "");
    host.dispatch(Action::ToggleApprove);
    assert_eq!(host.model().status(), "Already marked");
}

/// Text that reaches a field without a key, as an input method commits it, ends a message too.
#[test]
fn text_entered_in_a_field_ends_a_message() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.present_current();
    host.dispatch(Action::OpenFind);
    host.update(|model| model.notice("Copied 1 line"));
    host.present_current();
    host.update(|model| model.edit_field(Field::Filter, "検索"));
    assert_eq!(host.model().status(), "");
}

/// A failure shows until a frame showed it and a key answered that frame: neither a mark
/// taken in the same batch nor news takes its place, and then it ends as any message does.
#[test]
fn a_failure_shows_until_a_key_answers_a_frame_that_showed_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.review_frame();
    host.update(|model| model.fail("Not saved"));
    host.dispatch(Action::ToggleApprove);
    assert!(!host.model().pending.is_empty());
    assert_eq!(host.model().status(), "Not saved");
    host.update(|model| model.notice("Checkout trusted"));
    assert_eq!(host.model().status(), "Not saved · Checkout trusted");

    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(host.model().status(), "");
}

/// `r` always answers, since what changed may be out of view.
#[test]
fn a_refresh_that_brings_edits_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("uno", "two")).unwrap();
    host.update(Model::recapture);
    host.settle();
    assert_eq!(host.model().status(), "Updated");
}

/// The answer to a refresh the reviewer asked for never takes the place of a refusal said
/// meanwhile, and ends with the next capture, as it says how the one it answered on stood.
#[test]
fn a_refresh_answers_beside_a_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    host.update(Model::recapture);
    host.key(Action::ToggleApprove, true);
    host.settle();
    assert_eq!(
        host.model().status(),
        "Not marked: key held down · Up to date"
    );

    edit_and_capture(&mut host, &repo, "uno", "two");
    assert_eq!(host.model().status(), "Not marked: key held down");
}

/// A changed hunk loses the cursor. Selecting it again makes it possible to mark its capture.
#[test]
fn a_capture_requires_selecting_a_changed_hunk_again() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    edit_and_capture(&mut host, &repo, "uno", "two");
    assert!(diff_text_shown(host.model()).contains("uno"));
    assert_eq!(host.model().hunk(), None);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(host.model().pending.is_empty());
    host.dispatch(Action::FirstHunk);

    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(!host.model().pending.is_empty(), "the mark is queued");
    host.settle();
    let review = host.review.clone();
    let recorded = review.history().unwrap();
    assert_eq!(recorded.revisions().len(), 2, "the capture was recorded");
    assert!(!host.model().view().unwrap().is_provisional());
}

/// A capture that lands after the last frame shows with the next one: a key pressed before
/// that acts on what the last frame showed, and the capture taken again once that mark saved
/// shows the code that changed since as still to review.
#[test]
fn a_key_before_the_next_frame_acts_on_what_the_last_frame_showed() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    edit_and_capture(&mut host, &repo, "uno", "two");
    host.dispatch(Action::FirstHunk);
    let shown = host.model().shown;

    std::fs::write(repo.join("a.rs"), two_hunks("tres", "two")).unwrap();
    host.update(|model| model.capture(false));
    while let Some(job) = host.jobs.pop_front() {
        let completion = job.run();
        host.complete(completion);
    }
    assert!(
        host.model().publishes(),
        "the capture waits for the next frame"
    );
    assert_eq!(host.model().shown, shown);
    assert!(selected_text(host.model()).contains("uno"));

    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    let review = host.review.clone();
    let history = review.history().unwrap();
    let recorded = history.current_view().unwrap();
    assert!(
        recorded.unit_ids().into_iter().any(|unit| {
            recorded
                .unit(unit)
                .ok()
                .and_then(|unit| unit.chunk().cloned())
                .is_some_and(|chunk| chunk.added.contains("uno"))
                && matches!(
                    recorded.state(unit),
                    Ok(review_core::UnitState::Reviewed {
                        verdict: review_core::Verdict::Accepted,
                        ..
                    })
                )
        }),
        "the mark is on the code the last frame showed"
    );
    let view = host.model().view().unwrap();
    let tres = view
        .unit_ids()
        .into_iter()
        .find(|&unit| {
            view.unit(unit)
                .ok()
                .and_then(|unit| unit.chunk().cloned())
                .is_some_and(|chunk| chunk.added.contains("tres"))
        })
        .expect("the capture shows");
    assert!(
        !matches!(
            view.state(tres),
            Ok(review_core::UnitState::Reviewed { .. })
        ),
        "the code that changed since is still to review"
    );
}

/// A review that opens shows an empty status line and bar until the opening lasts, with
/// nothing before it to keep, and then says it opens.
#[test]
fn the_opening_says_so_once_it_lasts() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::opening(loaded(demo(dir.path())), settings());
    let status_line = |host: &Host| {
        let model = host.model();
        crate::paint::bars::status_text(model, &crate::paint::Palette::of(model), Instant::now())
    };
    assert_eq!(status_line(&host), "");
    assert_eq!(bar(host.model()), "");
    host.pass_loading();
    assert_eq!(status_line(&host), "Opening…");
    assert!(
        bar(host.model()).ends_with("opening…"),
        "{}",
        bar(host.model())
    );
}

/// Opening the review starts no timer but the one-off deadline of its loading state, so none
/// ticks on once it opened: the front ends draw the loading view's frames themselves for as
/// long as it opens.
#[test]
fn opening_starts_no_timer() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::opening(loaded(demo(dir.path())), settings());
    let ticking = |host: &Host| {
        host.timers
            .iter()
            .any(|timer| !matches!(*timer.outcome, Outcome::Tick(super::sync::Tick::Loading(_))))
    };
    assert!(!ticking(&host), "nothing ticks while it opens");
    let opened = host.run_job();
    host.complete(opened);
    host.draw();
    assert!(matches!(host.model().phase, Phase::Ready));
    host.pass_loading();
    assert!(host.timers.is_empty(), "nothing ticks once it opened");
}

/// The review shows with the first frame after it opened, as a capture does: a key handled
/// before that frame, such as one in the same batch as the opening's completion, acts on the
/// loading view, where nothing is to review, and never marks the rows the frame then shows.
#[test]
fn a_key_before_the_first_frame_marks_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::opening(loaded(demo(dir.path())), marks_only());
    let opened = host.run_job();
    host.complete(opened);
    assert!(
        matches!(host.model().phase, Phase::Loading),
        "the review waits for the next frame"
    );
    assert!(host.model().publishes());

    host.key(Action::ToggleApprove, false);
    assert_eq!(host.model().status(), "Nothing here to review");
    assert!(host.model().pending.is_empty(), "nothing is marked");
    assert!(host.jobs.is_empty(), "nothing is saved");

    host.draw();
    assert!(matches!(host.model().phase, Phase::Ready));
    assert!(host.model().pending.is_empty());
    host.key(Action::ToggleApprove, false);
    assert!(
        !host.model().pending.is_empty(),
        "a key after the frame marks what it showed"
    );
}

/// A key held down since before a hunk changed never marks it, however long it repeats; a new
/// press does.
#[test]
fn a_key_held_across_a_change_never_marks_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    edit_and_capture(&mut host, &repo, "uno", "two");
    host.dispatch(Action::FirstHunk);
    host.review_frame();
    edit_and_capture(&mut host, &repo, "tres", "two");
    host.key(Action::ToggleApprove, true);
    assert!(
        host.model().status().starts_with("Not marked"),
        "still held"
    );
    assert!(host.model().saves.is_empty());

    host.dispatch(Action::FirstHunk);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(!host.model().pending.is_empty(), "a new press marks");
}

/// A capture waits while a mark is saved, and is taken again afterwards, since the mark may
/// have recorded the snapshot it was compared with.
#[test]
fn a_capture_waits_for_marks_and_is_taken_again() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    host.present_current();
    host.dispatch(Action::NextHunk);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(!host.model().saves.is_empty() || host.model().saving);

    std::fs::write(repo.join("a.rs"), two_hunks("uno", "two")).unwrap();
    // Only the capture runs: the mark's save waits behind it.
    host.update(|model| model.capture(false));
    let capture = host.run_newest_job();
    host.complete(capture);
    assert!(host.model().live.as_ref().unwrap().has_waiting());
    assert!(!selected_text(host.model()).contains("uno"));

    host.settle();
    let model = host.model();
    assert!(!model.live.as_ref().unwrap().has_waiting());
    let view = model.view().unwrap();
    assert!(view.is_provisional());
    assert!(
        view.unit_ids()
            .iter()
            .filter_map(|&unit| view.unit(unit).ok()?.chunk())
            .any(|chunk| chunk.added.contains("uno"))
    );
    let two = view
        .unit_ids()
        .into_iter()
        .find(|&unit| {
            view.unit(unit)
                .ok()
                .and_then(|unit| unit.chunk())
                .is_some_and(|chunk| chunk.added.contains("two"))
        })
        .unwrap();
    assert!(view.state(two).unwrap().is_reviewed(), "the mark carried");
}

/// A capture compared with a snapshot that is no longer on screen never lands: it is taken
/// again from the snapshot that shows.
#[test]
fn a_capture_of_another_snapshot_is_taken_again() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    let shown = host.model().shown;
    host.dispatch(Action::ToggleHelp);
    edit_and_capture(&mut host, &repo, "uno", "two");
    assert!(
        host.model().live.as_ref().unwrap().has_waiting(),
        "help holds it back"
    );

    // A second capture is compared with the snapshot still on screen...
    std::fs::write(repo.join("a.rs"), two_hunks("uno", "dos")).unwrap();
    host.update(|model| model.capture(false));
    // ...which the first replaces with the frame after help closes.
    host.present_current();
    host.dispatch(Action::CloseOverlay);
    host.draw();
    assert_eq!(host.model().shown, shown + 1);
    assert!(diff_text_shown(host.model()).contains("uno"));

    host.settle();
    let model = host.model();
    assert_eq!(model.shown, shown + 2, "the stale capture was taken again");
    let view = model.view().unwrap();
    assert!(
        view.unit_ids()
            .iter()
            .filter_map(|&unit| view.unit(unit).ok()?.chunk())
            .any(|chunk| chunk.added.contains("dos"))
    );
    // Compared with the snapshot on screen, the top hunk did not change, so it takes a mark;
    // compared with the one before, it would have, and would refuse it.
    host.dispatch(Action::FirstHunk);
    assert!(diff_text_shown(host.model()).contains("uno"));
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(
        !host.model().pending.is_empty(),
        "{}",
        host.model().status()
    );
}

/// A change on disk reaches the window through the watch: its wait ends, and the capture it
/// starts shows the change.
#[test]
fn the_watch_brings_a_change_to_the_window() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("uno", "two")).unwrap();
    // The watch says a change started, then that it settled.
    for _ in 0..2 {
        let wait = host.waits.pop().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(wait.run()).ok());
        let waited = receiver
            .recv_timeout(pool::PATIENCE)
            .expect("the watch sees the change");
        host.complete(waited);
        assert_eq!(host.waits.len(), 1, "the next wait starts");
    }
    host.settle();
    assert!(diff_text_shown(host.model()).contains("uno"));
}

/// Once the watch could not watch a directory, as when the system's limit on watches is
/// reached, captures look twice, as without a watch.
#[cfg(target_os = "linux")]
#[test]
fn a_watch_short_of_the_tree_confirms_its_captures() {
    use std::os::unix::fs::DirBuilderExt as _;

    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    let covers_all = |host: &Host| {
        host.model()
            .parts()
            .watch
            .lock()
            .started()
            .is_some_and(|watch| watch.covers_all())
    };
    assert!(covers_all(&host));
    std::fs::DirBuilder::new()
        .mode(0o000)
        .create(repo.join("sealed"))
        .unwrap();
    if std::fs::read_dir(repo.join("sealed")).is_ok() {
        eprintln!("skipped: permissions do not apply to this user");
        return;
    }
    // The watch says a change started, then that it settled, having tried to watch the new
    // directory.
    for _ in 0..2 {
        let wait = host.waits.pop().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(wait.run()).ok());
        let waited = receiver
            .recv_timeout(pool::PATIENCE)
            .expect("the watch sees the directory");
        host.complete(waited);
    }
    assert!(!covers_all(&host), "captures look twice");
}

/// Reviews of a range never follow anything, and `[review] live = false` turns following off.
#[test]
fn only_a_working_tree_review_follows_it() {
    let dir = tempfile::tempdir().unwrap();
    let host = Host::open(demo(dir.path()));
    assert!(!host.model().following());

    let dir = tempfile::tempdir().unwrap();
    let (review, _) = worktree_review_of(
        dir.path(),
        &[("a.rs", "fn a() {}\n")],
        &[("a.rs", "fn a() { 1 }\n")],
    );
    let host = Host::open_with(
        review,
        Settings {
            live: false,
            ..settings()
        },
    );
    assert!(!host.model().following());
    assert!(host.waits.is_empty());
}

/// A review of the working tree against a fixed ref shares the checkout's one grant, which
/// covers the code the checkout holds after later edits.
#[test]
fn a_working_tree_review_shares_the_checkouts_trust() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    trust(&mut host);
    assert!(
        host.model().status().starts_with("Checkout trusted"),
        "{}",
        host.model().status()
    );
    assert!(checkout_review(&host).trusted().unwrap());

    edit_and_capture(&mut host, &repo, "uno", "two");
    assert_eq!(host.model().trust, Trust::Granted, "the grant covers edits");
}

/// The review of the working tree's checkout, which holds the trust in it.
fn checkout_review(host: &Host) -> Review {
    host.review
        .checkout_review()
        .unwrap()
        .expect("the review has a checkout")
}

/// A review of a range has no code on disk: go to definition says so before it asks for trust,
/// and `Ctrl+T` says why there is nothing to trust; nothing runs.
#[test]
fn a_review_without_code_on_disk_asks_for_no_trust() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    host.present_current();
    host.dispatch(Action::NextWord);
    assert!(!crate::paint::bars::hint_available(
        host.model(),
        "GoToDefinition"
    ));

    host.present_current();
    host.dispatch(Action::GoToDefinition);
    let model = host.model();
    assert_eq!(model.overlay, None);
    assert!(model.looking_up.is_none());
    assert!(host.jobs.is_empty(), "a lookup runs");
    assert!(
        model
            .status()
            .starts_with("Needs a checkout of this branch"),
        "{}",
        model.status()
    );

    host.present_current();
    host.dispatch(Action::ToggleTrust);
    let model = host.model();
    assert_eq!(model.overlay, None);
    assert_eq!(model.trust, Trust::Denied);
    assert!(host.jobs.is_empty(), "a decision is saved");
    assert!(
        model
            .status()
            .starts_with("Needs a checkout of this branch"),
        "{}",
        model.status()
    );
}

/// Whether the process `id` has stopped: gone, or a zombie that only its owner's wait reaps.
#[cfg(target_os = "linux")]
fn stopped(id: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{id}/stat")).map_or(true, |stat| {
        stat.rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
    })
}

/// A language server runs in the checkout across the captures that show, so it indexes once,
/// and a lookup re-syncs the file it asks about instead.
#[cfg(target_os = "linux")]
#[test]
fn a_server_outlives_the_captures_that_show() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    trust(&mut host);
    let (_, process) = serve(&mut host, "rust", dir.path());

    edit_and_capture(&mut host, &repo, "uno", "two");
    edit_and_capture(&mut host, &repo, "eins", "two");
    assert_eq!(host.model().trust, Trust::Granted);
    assert_eq!(host.model().parts().servers.len(), 1);
    assert!(!stopped(process), "a capture stopped the server");
}

/// When a capture reads the trust again and finds it gone, as when another window revoked
/// it, the language servers stop as they do on a revocation here.
#[cfg(target_os = "linux")]
#[test]
fn trust_lost_elsewhere_stops_the_servers() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    trust(&mut host);
    let (_, process) = serve(&mut host, "rust", dir.path());

    // Another window revokes the grant.
    host.review.set_trusted(false).unwrap();
    host.update(Model::changed);
    host.settle();
    assert_eq!(host.model().trust, Trust::Denied);
    assert_eq!(host.model().parts().servers.len(), 0);
    assert!(stopped(process));
}

/// A revocation stops lookups at the key press: one that started before and reaches the
/// launch of its language server after the press starts none, though the grant stays stored
/// until the revocation is recorded, and its answer says nothing.
#[test]
fn a_revocation_stops_lookups_at_the_key_press() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    trust(&mut host);
    buffer_on_a_name(&mut host);
    host.present_current();
    host.dispatch(Action::GoToDefinition);
    let lookup = host.jobs.pop_back().expect("the lookup waits");
    host.present_current();
    host.dispatch(Action::ToggleTrust);
    assert!(host.model().trust.deciding());

    // The lookup reaches the launch before the revocation is recorded.
    let checkout = checkout_review(&host);
    assert!(checkout.trusted().unwrap(), "the grant is stored");
    let answered = lookup.run();
    assert!(
        matches!(
            &*answered.outcome,
            Outcome::Definition(Err(super::buffer::Unanswered::Stale))
        ),
        "the lookup stopped before the launch"
    );
    assert_eq!(host.model().parts().servers.len(), 0);
    host.complete(answered);
    assert!(host.model().looking_up.is_none());
    assert_eq!(
        host.model().running_work(),
        [Progress::Deciding { granting: false }],
        "the answer says nothing"
    );

    host.settle();
    assert_eq!(host.model().trust, Trust::Denied);
    assert!(!checkout.trusted().unwrap());
}

/// A definition asked for before a revocation never lands, even once trust is granted again
/// in the same buffer and snapshot: the trust generation it was asked in is gone.
#[test]
fn a_definition_from_before_a_revocation_never_lands_after_a_regrant() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    trust(&mut host);
    buffer_on_a_name(&mut host);
    host.dispatch(Action::GoToDefinition);
    let asked = lookup(host.model());
    // The lookup would start a language server, so it never runs here.
    drop(host.jobs.pop_back());
    host.update(|model| model.looking_up = None);
    host.dispatch(Action::ToggleTrust);
    host.settle();
    trust(&mut host);

    host.update(|model| model.looking_up = Some(super::buffer::Looking::Definition));
    host.complete(found_for(asked));
    let model = host.model();
    assert!(model.looking_up.is_none());
    assert!(
        model.buffer.as_ref().unwrap().previous.is_none(),
        "the answer from before the revocation landed"
    );
}

/// Trust found denied, as when another window revoked it, stops the language servers before
/// the window shows the denial, so none from before it is there to use once trust is granted
/// again on the same code, and nothing that runs late stops one started after.
#[cfg(target_os = "linux")]
#[test]
fn a_denial_stops_the_servers_before_it_shows() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    trust(&mut host);
    let (_, before) = serve(&mut host, "rust", dir.path());

    // Another window revokes the grant, and a capture of the same code shows.
    host.review.set_trusted(false).unwrap();
    host.update(Model::changed);
    let captured = host.run_newest_job();
    host.complete(captured);
    host.draw();
    assert_eq!(
        host.model().trust,
        Trust::Granted,
        "the grant shows until it is read again"
    );
    let checked = host.run_newest_job();
    assert!(stopped(before), "the server from before the denial runs");
    host.complete(checked);
    assert_eq!(host.model().trust, Trust::Denied);

    // Trust is granted again, and a lookup starts the same server anew.
    trust(&mut host);
    let (_, after) = serve(&mut host, "rust", dir.path());
    host.settle();
    assert!(
        !stopped(after),
        "the server started after the grant is stopped"
    );
}

/// A lookup that finds the stored grant gone, as another window revoked it, stops the language
/// servers before its answer lands, and the window shows trust denied.
#[cfg(target_os = "linux")]
#[test]
fn a_lookup_that_finds_trust_denied_stops_the_servers_first() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    trust(&mut host);
    buffer_on_a_name(&mut host);
    let (_, process) = serve(&mut host, "rust-analyzer", dir.path());
    checkout_review(&host).set_trusted(false).unwrap();

    host.present_current();
    host.dispatch(Action::GoToDefinition);
    let answered = host.run_newest_job();
    assert!(stopped(process), "the server runs as the answer lands");
    host.complete(answered);
    assert_eq!(host.model().trust, Trust::Denied);
    assert!(
        host.model().status().contains("no longer applies"),
        "{}",
        host.model().status()
    );
}

/// A wait for the working tree holds only what waits on the watch, never the engine: a window
/// dropped without stopping it, as on a panic, still lets go of the engine and the review,
/// which ends the wait.
#[cfg(target_os = "linux")]
#[test]
fn a_wait_for_the_working_tree_never_keeps_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    let parts = host.model().weak_parts();
    let wait = host.waits.pop().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || sender.send(wait.run()).ok());

    // Closing the window without stopping the wait is what this test checks.
    // ast-grep-ignore: no-explicit-drop
    drop(host);
    assert!(parts.upgrade().is_none(), "the engine outlived the window");
    let waited = receiver
        .recv_timeout(pool::PATIENCE)
        .expect("the wait ends");
    assert!(matches!(
        &*waited.outcome,
        Outcome::Waited(waited) if waited.waited == crate::watch::Waited::Closed
    ));
}

/// The window over a live review of `a.rs`, as [`live_host`] opens it, with the completion of
/// the job that started the watch, which kept the watch, held back before it lands.
fn live_host_holding_the_watch(dir: &Path) -> (Host, Completion) {
    let (review, _) = worktree_review_of(
        dir,
        &[("a.rs", &two_hunks("1", "2"))],
        &[("a.rs", &two_hunks("one", "two"))],
    );
    let mut host = Host::opening(loaded(review), settings());
    loop {
        if let Some(job) = host.jobs.pop_front() {
            let completion = job.run();
            if matches!(*completion.outcome, Outcome::Watching(Ok(_))) {
                return (host, completion);
            }
            host.complete(completion);
        } else if !host.timers.is_empty() {
            host.fire(0);
        } else {
            assert!(host.model().publishes(), "the watch starts");
            host.draw();
        }
    }
}

/// How many periodic captures of the working tree are armed.
fn reconciles(host: &Host) -> usize {
    host.clocks
        .iter()
        .filter(|clock| matches!(*clock.outcome, Outcome::Tick(super::sync::Tick::Reconcile)))
        .count()
}

/// A watch that finishes starting after the review ended in the window is dropped rather
/// than kept: the engine's slot for it stays closed, and what waits on it sees it closed.
#[test]
fn a_watch_that_starts_after_the_review_ended_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let (review, _) = worktree_review_of(
        dir.path(),
        &[("a.rs", &two_hunks("1", "2"))],
        &[("a.rs", &two_hunks("one", "two"))],
    );
    // Without `[review] live` no watch starts, so the test starts one, as the job does before
    // it installs it.
    let mut host = Host::open_with(
        review,
        Settings {
            live: false,
            ..settings()
        },
    );
    let (watch, mut waiter) =
        crate::watch::Watch::start(host.model().parts().review.ignore_rules()).unwrap();

    host.update(|model| model.stop(Replaced::Log, false));
    host.settle();
    host.model().parts().install(watch);
    assert!(matches!(
        *host.model().parts().watch.lock(),
        super::engine::WatchSlot::Closed
    ));
    assert_eq!(waiter.wait(), crate::watch::Waited::Closed);
}

/// A watch that started before the review ended in the window, and whose start lands after,
/// arms nothing: no wait for changes and no periodic capture; the job that ends the review
/// drops the watch it kept.
#[test]
fn a_watch_that_lands_after_the_review_ended_arms_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, started) = live_host_holding_the_watch(dir.path());
    assert!(host.model().parts().watch.lock().started().is_some());

    // The start lands before the job that ends the review runs.
    host.update(|model| model.stop(Replaced::Log, false));
    host.complete(started);
    assert!(host.waits.is_empty(), "no wait for changes");
    assert_eq!(reconciles(&host), 0, "no periodic capture");

    host.settle();
    assert!(matches!(
        *host.model().parts().watch.lock(),
        super::engine::WatchSlot::Closed
    ));
}

/// Quitting closes the watch as the end of the review does: a change the watch saw that lands
/// while the engine stops arms no next wait, and the watch is gone once the app quits.
#[test]
fn a_change_that_lands_while_quitting_arms_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    let watch = Arc::downgrade(host.model().parts().watch.lock().started().unwrap());
    let armed = reconciles(&host);

    // The wait sees a change start, and its result is held back.
    std::fs::write(repo.join("a.rs"), two_hunks("uno", "two")).unwrap();
    let wait = host.waits.pop().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || sender.send(wait.run()).ok());
    let stirred = receiver
        .recv_timeout(pool::PATIENCE)
        .expect("the watch sees the change");
    assert!(matches!(
        &*stirred.outcome,
        Outcome::Waited(waited) if waited.waited == crate::watch::Waited::Stirred
    ));

    // Everything is saved and the job that stops the engine waits to run when the change
    // lands.
    host.update(|model| model.quit(QuitKind::Interactive));
    while !host.model().quitting.over() {
        let completion = host.run_job();
        host.complete(completion);
    }
    host.complete(stirred);
    assert!(host.waits.is_empty(), "no next wait for changes");
    assert_eq!(reconciles(&host), armed, "no other periodic capture");

    host.settle();
    assert_eq!(host.quits, 1);
    assert!(watch.upgrade().is_none(), "the watch stopped");
}

/// Once everything is saved for quitting and the engine stops, no input acts and no capture
/// shows, so nothing the reviewer does then goes unsaved; the engine stops without waiting for
/// a job still running, which keeps the review until it lets go.
#[cfg(target_os = "linux")]
#[test]
fn closing_takes_no_input_and_waits_for_no_capture() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    // A job still runs with the engine's parts, and a capture lands while the engine stops.
    let parts = host.model().weak_parts();
    let running = parts.upgrade();
    std::fs::write(repo.join("a.rs"), two_hunks("uno", "two")).unwrap();
    host.update(|model| model.capture(false));
    let captured = host.run_newest_job();

    host.dispatch(Action::Quit);
    while host.model().quitting != Quitting::Closing {
        let saved = host.run_job();
        host.complete(saved);
    }
    assert_eq!(status_text(host.model()), "Closing…");
    host.key(Action::ToggleWrap, false);
    host.key(Action::ToggleApprove, false);
    host.key(Action::CloseAllFolds, false);
    host.complete(captured);
    host.draw();
    let model = host.model();
    assert!(!model.look().wrap, "a key acts");
    assert!(model.pending.is_empty(), "a mark is taken");
    assert!(model.tree_collapsed.is_empty(), "a folder folds");
    assert!(!selected_text(model).contains("uno"), "the capture shows");

    host.settle();
    assert_eq!(host.quits, 1);
    assert!(
        parts.upgrade().is_some(),
        "the review went while a job held it"
    );
    // The job letting go of the review is what this test checks.
    // ast-grep-ignore: no-explicit-drop
    drop(running);
    assert!(parts.upgrade().is_none(), "the review outlived its jobs");
}

/// Once the engine stops as the app quits, the driver takes no change, a double click on a
/// folder included, while what the jobs hand back still lands, so the app quits.
#[test]
fn closing_takes_no_click_and_still_quits() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::Quit);
    while host.model().quitting != Quitting::Closing {
        let saved = host.run_job();
        host.complete(saved);
    }
    let folder = host
        .model()
        .tree
        .iter()
        .position(|node| node.kind == NodeKind::Directory)
        .expect("the demo has a folder");
    let clicked = host.try_update(|model| model.click_tree_row(folder, folder, 2));
    assert!(clicked.is_none(), "the click acts");
    assert!(host.model().tree_collapsed.is_empty(), "the folder folds");

    host.settle();
    assert_eq!(host.quits, 1, "the engine's stop does not land");
}

/// An eased scroll still on its way when the engine starts to stop ends there, since layout,
/// which moves it on, takes no turn any more: once the app quits, nothing keeps it busy.
#[test]
fn closing_ends_an_eased_scroll() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    host.dispatch(Action::HalfPageDown);
    assert!(host.model().diff_scroll.animating());

    host.dispatch(Action::Quit);
    host.settle();
    assert_eq!(host.quits, 1);
    assert!(!host.model().busy(), "the scroll keeps the app busy");
}

/// A grant made with no definition waiting for it says it was made, and goes to no definition.
#[test]
fn a_grant_with_no_definition_waiting_goes_to_none() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host_with(
        dir.path(),
        Settings {
            language_servers: false,
            ..settings()
        },
    );
    assert!(host.model().buffer.is_none());
    trust(&mut host);
    assert!(
        host.model().status().starts_with("Checkout trusted"),
        "{}",
        host.model().status()
    );
}

/// A capture that read the trust before a revocation was recorded never shows that reading:
/// it counts for nothing once the revocation began, and trust is read again for the capture,
/// the revocation showing meanwhile.
#[test]
fn a_capture_that_read_trust_before_a_revocation_never_shows_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    trust(&mut host);

    // A capture reads the grant, and the reviewer revokes it before the capture shows.
    std::fs::write(repo.join("a.rs"), two_hunks("uno", "2")).unwrap();
    host.update(Model::changed);
    let capture = host.run_newest_job();
    host.dispatch(Action::ToggleTrust);
    let revoked = host.run_newest_job();
    host.complete(capture);
    host.complete(revoked);
    let recorded = host.run_newest_job();
    host.complete(recorded);
    assert_eq!(host.model().trust, Trust::Denied);
    assert!(host.model().live.as_ref().unwrap().has_waiting());

    // The capture shows with the next frame, without its reading of the grant.
    host.draw();
    assert!(
        diff_text_shown(host.model()).contains("uno"),
        "the capture shows"
    );
    assert_eq!(host.model().trust, Trust::Denied, "the revocation shows");
    host.settle();
    assert_eq!(host.model().trust, Trust::Denied);
}

/// A revocation that cannot be recorded stops the language servers all the same, keeps the
/// window denied whatever is read later, since the grant stays stored, until the reviewer
/// grants trust again, and stops a quit the reviewer waits for, so its warning stays in view.
#[cfg(target_os = "linux")]
#[test]
fn a_revocation_that_fails_stops_the_servers_and_stays_denied() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    trust(&mut host);
    let (_, process) = serve(&mut host, "rust", dir.path());

    // The review's data cannot be written while the revocation is recorded and the reviewer
    // waits to quit.
    host.dispatch(Action::ToggleTrust);
    host.dispatch(Action::Quit);
    let data = data_dir(&host);
    set_writable(&data, false);
    host.settle();
    set_writable(&data, true);
    let model = host.model();
    assert_eq!(model.trust, Trust::Denied);
    assert_eq!(model.parts().servers.len(), 0);
    assert!(stopped(process), "the server still runs");
    assert!(host.review.trusted().unwrap(), "the grant is still stored");
    assert_eq!(host.quits, 0, "the failure keeps the app open");
    assert_eq!(model.quitting, Quitting::Stopped);
    assert!(
        model
            .status()
            .starts_with("Trust revoked only until cr closes")
            && model.status().ends_with("Quit again to leave anyway"),
        "{}",
        model.status()
    );

    // A capture of another branch says nothing over the failure while the quit is stopped.
    git_in(&repo, &["checkout", "--quiet", "-b", "other"]);
    host.update(Model::changed);
    host.settle();
    assert!(
        host.model()
            .status()
            .starts_with("Trust revoked only until cr closes"),
        "{}",
        host.model().status()
    );

    // Captures of the same code and of other code read the stored grant; the window stays
    // denied.
    host.update(Model::changed);
    host.settle();
    assert_eq!(host.model().trust, Trust::Denied);
    std::fs::write(repo.join("a.rs"), two_hunks("uno", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    assert_eq!(host.model().trust, Trust::Denied);

    // A grant made again counts.
    trust(&mut host);
}

/// Quitting waits for a decision on trust as for a mark, takes no new decision meanwhile, and
/// then waits for the engine to stop the language servers, after which nothing holds the
/// review.
#[cfg(target_os = "linux")]
#[test]
fn quitting_waits_for_trust_and_the_engine() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    let parts = host.model().weak_parts();
    trust(&mut host);
    let (_, process) = serve(&mut host, "rust", dir.path());

    // A mark saves while the reviewer quits; no decision on trust is taken meanwhile.
    host.dispatch(Action::NextHunk);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.dispatch(Action::Quit);
    host.dispatch(Action::ToggleTrust);
    assert_eq!(
        status_text(host.model()),
        "Trust not changed: quitting · Saving 1 change…"
    );
    assert_eq!(host.model().trust, Trust::Granted);

    // Once everything is saved, the engine stops, and only then does the app quit.
    while host.model().quitting != Quitting::Closing {
        let saved = host.run_job();
        host.complete(saved);
    }
    assert_eq!(host.quits, 0);
    assert_eq!(
        status_text(host.model()),
        "Trust not changed: quitting · Closing…"
    );
    assert!(parts.upgrade().is_some());
    host.settle();
    assert_eq!(host.quits, 1);
    assert!(stopped(process), "the server still runs");
    assert!(
        parts.upgrade().is_none(),
        "the engine still holds the review"
    );

    // A revocation under way is recorded before the app quits.
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    trust(&mut host);
    host.present_current();
    host.dispatch(Action::ToggleTrust);
    host.dispatch(Action::Quit);
    assert_eq!(status_text(host.model()), "Saving 1 change…");
    host.settle();
    assert_eq!(host.quits, 1);
    assert!(!checkout_review(&host).trusted().unwrap());
}

/// Go to definition that asked for trust goes on once the grant is recorded, in the buffer it
/// asked in, unless another key came first.
#[test]
fn a_definition_waiting_for_trust_goes_on_once_granted() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    host.update(|model| model.show_file("a.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    host.present_current();
    host.dispatch(Action::NextWord);
    let ask = |host: &mut Host| {
        host.present_current();
        host.dispatch(Action::GoToDefinition);
        // The question comes once the disk is found to hold what shows.
        let checked = host.run_newest_job();
        host.complete(checked);
        assert_eq!(host.model().overlay, Some(Overlay::Trust));
        host.present_current();
        host.dispatch(Action::TrustCheckout);
        assert!(host.model().trust.deciding());
    };

    ask(&mut host);
    let granted = host.run_newest_job();
    host.complete(granted);
    assert!(
        host.model().looking_up.is_some(),
        "{}",
        host.model().status()
    );
    // The lookup would start a language server, so it never runs here.
    drop(host.jobs.pop_back());
    host.update(|model| model.looking_up = None);
    host.present_current();
    host.dispatch(Action::ToggleTrust);
    host.settle();
    assert_eq!(host.model().trust, Trust::Denied);

    ask(&mut host);
    host.present_current();
    host.dispatch(Action::CursorDown);
    host.settle();
    assert!(host.model().trust.granted());
    assert!(host.model().looking_up.is_none(), "another key came first");
}

/// The disk check of an untrusted go to definition says it checks the disk while it runs, even
/// once another key cut the wait for trust: the job that runs is what the status line says.
#[test]
fn the_disk_check_says_what_runs_after_another_key() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    let status_line = |host: &Host| {
        let model = host.model();
        crate::paint::bars::status_text(model, &crate::paint::Palette::of(model), Instant::now())
    };
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    host.update(|model| model.show_file("a.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    host.present_current();
    host.dispatch(Action::NextWord);
    host.present_current();
    host.dispatch(Action::GoToDefinition);
    assert_eq!(
        host.model().looking_up,
        Some(super::buffer::Looking::OnDisk)
    );
    host.present_current();
    host.dispatch(Action::CursorDown);
    host.pass_loading();
    assert_eq!(status_line(&host), "Checking the disk…");
}

/// A capture that waits behind an overlay leaves the model idle. Replacing the picker with
/// Help closes the picker, and closing Help lets the capture show.
#[test]
fn a_capture_waiting_behind_the_picker_and_help_leaves_the_model_idle() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    host.settle();
    host.dispatch(Action::FindFiles);
    host.settle();
    // An editor saves a burst, which the bar says once it lasts, then settles.
    host.update(Model::stirred);
    host.pass_loading();
    assert!(
        bar(host.model()).contains("updating…"),
        "{}",
        bar(host.model())
    );
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    while let Some(job) = host.jobs.pop_front() {
        let completion = job.run();
        host.complete(completion);
    }
    assert!(host.model().live.as_ref().unwrap().has_waiting());
    assert!(
        bar(host.model()).contains("updating…"),
        "the bar still says so"
    );
    assert!(!host.model().busy(), "nothing runs while the capture waits");

    host.present_current();
    host.dispatch(Action::ToggleHelp);
    host.settle();
    assert!(host.model().picker.is_none());
    assert!(host.model().live.as_ref().unwrap().has_waiting());
    host.present_current();
    host.dispatch(Action::CloseOverlay);
    host.settle();
    assert!(!host.model().live.as_ref().unwrap().has_waiting());
    assert!(!bar(host.model()).contains("updating…"));
}

/// A capture cuts the way back from a definition into a buffer of the old snapshot, whose
/// change markers number the old snapshot's hunks.
#[test]
fn a_capture_cuts_the_way_back_to_an_old_review_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    trust(&mut host);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    host.update(|model| model.looking_up = Some(super::buffer::Looking::Definition));
    let asked = lookup(host.model());
    host.complete(found_for(asked));
    assert!(host.model().buffer.as_ref().unwrap().previous.is_some());

    edit_and_capture(&mut host, &repo, "uno", "two");
    let model = host.model();
    assert_eq!(model.mode, Mode::Buffer);
    let buffer = model.buffer.as_ref().unwrap();
    assert_eq!(buffer.title(), "src/ledger.rs");
    assert!(
        buffer.previous.is_none(),
        "no way back into the old snapshot"
    );
}

/// In a review buffer, the cursor stays on the hunk the keys acted on when lines above it come
/// and go, rather than on its old row.
#[test]
fn a_review_buffer_keeps_its_hunk_under_the_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    host.present_current();
    host.dispatch(Action::NextHunk);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    assert_eq!(host.model().buffer_hunk(), Some(1));

    let more = ["one;", "    a;", "    b;", "    c;", "    d"].join("\n");
    edit_and_capture(&mut host, &repo, &more, "two");
    let model = host.model();
    assert_eq!(model.mode, Mode::Buffer);
    assert_eq!(model.buffer_hunk(), Some(model.hunk().unwrap()));
    assert!(selected_text(model).contains("two"));
}

/// Reverting the only changed file in a folder closes its review buffer and shows the file
/// the tree cursor lands on.
#[test]
fn a_capture_leaves_the_buffer_of_a_folder_that_disappears() {
    let dir = tempfile::tempdir().unwrap();
    let before = "const VALUE: u32 = 0;";
    let after = "const VALUE: u32 = 1;";
    let (review, repo) = worktree_review_of(
        dir.path(),
        &[("src/a.rs", before), ("z.rs", before)],
        &[("src/a.rs", after), ("z.rs", after)],
    );
    let mut host = Host::open(review);
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));
    lay_out(&mut host);
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::ToggleBuffer);
    assert_eq!(host.model().folder(), Some("src"));
    assert_eq!(host.model().mode, Mode::Buffer);
    assert_eq!(host.model().buffer.as_ref().unwrap().title(), "src/a.rs");

    std::fs::write(repo.join("src/a.rs"), before).unwrap();
    host.update(|model| model.capture(false));
    host.settle();

    let model = host.model();
    assert_eq!(model.tree_node().unwrap().path, "z.rs");
    assert_eq!(model.mode, Mode::Diff);
    assert!(model.buffer.is_none());
    assert_eq!(model.folder(), None);
    assert_eq!(model.shown_file(), Some("z.rs"));
    assert_eq!(model.hunk(), None);
}

/// A folder the tree cursor lands on because the one under it went takes the review keys as
/// soon as a frame shows the cursor there; before that frame, a key acts on what showed.
#[test]
fn a_folder_the_cursor_lands_on_takes_review_keys_once_shown() {
    let dir = tempfile::tempdir().unwrap();
    let (review, repo) = worktree_review_of(
        dir.path(),
        &[("a.rs", "fn a() {}\n")],
        &[("a.rs", "fn a() { 1 }\n")],
    );
    for (path, text) in [("x/one.rs", "fn one() {}\n"), ("y/two.rs", "fn two() {}\n")] {
        std::fs::create_dir_all(repo.join(path).parent().unwrap()).unwrap();
        std::fs::write(repo.join(path), text).unwrap();
    }
    review.refresh().unwrap();
    let mut host = Host::open(review);
    host.update(|model| model.show_file("a.rs"));
    let folder = host
        .model()
        .visible_tree()
        .iter()
        .position(|&index| host.model().tree[index].path == "x")
        .unwrap();
    host.update(|model| model.tree_cursor = folder);
    assert_eq!(host.model().tree_node().unwrap().path, "x");

    std::fs::remove_dir_all(repo.join("x")).unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    assert_eq!(host.model().tree_node().unwrap().path, "y");
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(!host.model().pending.is_empty(), "y is approved");
    assert_eq!(host.model().status(), "");
}

/// A capture of the snapshot on screen with marks another window saved since shows them, and
/// so does `R`, which reads them first.
#[test]
fn marks_saved_elsewhere_show_with_the_next_capture() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    assert_eq!(host.model().file_totals(), (0, 1));
    let review = host.review.clone();
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    review
        .mark(&view, &view.unit_ids(), MarkVerdict::Accepted)
        .unwrap();

    host.update(|model| model.capture(false));
    host.settle();
    assert_eq!(host.model().file_totals(), (1, 1));

    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    review
        .mark(&view, &view.unit_ids(), MarkVerdict::Unseen)
        .unwrap();
    host.dispatch(Action::Refresh);
    host.settle();
    assert_eq!(host.model().file_totals(), (0, 1), "R shows the reset");
    host.update(|model| model.capture(false));
    host.settle();
    assert_eq!(host.model().file_totals(), (0, 1));
}

/// A capture keeps the reviewer in the diff when they left the buffer for it.
#[test]
fn a_capture_does_not_reopen_a_buffer_left_for_the_diff() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    assert_eq!(host.model().mode, Mode::Diff);
    edit_and_capture(&mut host, &repo, "uno", "two");
    assert_eq!(host.model().mode, Mode::Diff);
}

/// The defaults with the whole file shown, as the apps open.
fn whole_file() -> Settings {
    let mut settings = settings();
    settings.appearance.applied.view = crate::config::DiffView::File;
    settings
}

/// The whole-file view with `[diff] cross_files` on.
fn crossing_files() -> Settings {
    let mut settings = whole_file();
    settings.appearance.applied.cross_files = true;
    settings
}

/// By default the hunk keys stay within the file: `n` on the last hunk and `]` past the last
/// hunk to review keep the selection and say which file is next.
#[test]
fn hunk_keys_stay_in_the_file_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    let engine = "src/engine.rs";
    host.update(|model| model.show_file(engine));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    host.dispatch(Action::LastHunk);
    let last = host.model().hunk().unwrap();
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(host.model().selected.as_deref(), Some(engine));
    assert_eq!(host.model().hunk().unwrap(), last);
    assert_eq!(host.model().status(), "");
    host.present_current();
    host.dispatch(Action::FirstHunk);
    host.present_current();
    host.dispatch(Action::PreviousHunk);
    assert_eq!(host.model().hunk().unwrap(), 0);
    assert_eq!(host.model().status(), "");
    // The engine's only open hunk is its last; past it `]` stays, whether it is open or
    // approved, and says nothing the window does not show.
    host.present_current();
    host.dispatch(Action::NextOpenHunk);
    assert_eq!(host.model().hunk().unwrap(), 2);
    host.present_current();
    host.dispatch(Action::NextOpenHunk);
    assert_eq!(host.model().selected.as_deref(), Some(engine));
    assert_eq!(host.model().hunk().unwrap(), 2);
    assert_eq!(host.model().status(), "");
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert_eq!(host.model().status(), "");
    host.present_current();
    host.dispatch(Action::NextOpenHunk);
    assert_eq!(host.model().selected.as_deref(), Some(engine));
    assert_eq!(host.model().status(), "");
}

/// With `[diff] cross_files`, `n` past a file's last hunk goes on to the next file in the tree
/// at its first hunk, and `N` comes back to the last hunk, reviewed or not.
#[test]
fn hunks_step_on_into_the_next_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), crossing_files());
    let engine = "src/engine.rs";
    host.update(|model| model.show_file(engine));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    assert!(
        host.model()
            .rows
            .all_rows()
            .iter()
            .all(|row| row.kind() != rows::RowKind::Header),
        "the whole file shows without hunk headers"
    );
    host.present_current();
    host.dispatch(Action::FirstHunk);
    assert_eq!(host.model().hunk().unwrap(), 0);
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(
        host.model().hunk().unwrap(),
        1,
        "an approved hunk is a stop too"
    );
    host.present_current();
    host.dispatch(Action::LastHunk);
    let last = host.model().hunk().unwrap();
    let next = host
        .model()
        .adjacent_file(true)
        .map(|position| path_at(host.model(), position))
        .unwrap();
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(host.model().selected.as_deref(), Some(next.as_str()));
    assert_eq!(host.model().rows.files[0].path, next);
    assert_eq!(host.model().hunk().unwrap(), 0);
    assert!(
        !host.model().diff_scroll.animating(),
        "another file shows at its hunk at once, without a glide from its last place"
    );
    host.present_current();
    host.dispatch(Action::PreviousHunk);
    assert_eq!(host.model().selected.as_deref(), Some(engine));
    assert_eq!(host.model().hunk().unwrap(), last);
}

/// `]` skips approved hunks and, with `[diff] cross_files`, goes on into the next file that
/// needs the reviewer, at its first such hunk, and `[` comes back.
#[test]
fn hunks_to_review_step_past_approved_ones_and_on_into_the_next_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), crossing_files());
    let engine = "src/engine.rs";
    host.update(|model| model.show_file(engine));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    // The demo accepted the first hunk and the reflow needs no mark, so the engine's only open
    // hunk is its last.
    host.present_current();
    host.dispatch(Action::FirstHunk);
    host.present_current();
    host.dispatch(Action::NextOpenHunk);
    let open = host.model().hunk().unwrap();
    assert_eq!(open, 2);
    let next = host.model().next_open_file().unwrap();
    host.present_current();
    host.dispatch(Action::NextOpenHunk);
    assert_eq!(host.model().selected.as_deref(), Some(next.as_str()));
    let hunk = host.model().hunk().unwrap();
    assert!(
        !hunk_badges(host.model(), hunk)
            .into_iter()
            .all(state::is_approved),
        "it lands on a hunk that needs the reviewer"
    );
    // Back before the next file's first open hunk is the engine's last one.
    while host
        .model()
        .open_hunk_before(host.model().hunk().unwrap())
        .is_some()
    {
        host.present_current();
        host.dispatch(Action::PreviousOpenHunk);
    }
    host.present_current();
    host.dispatch(Action::PreviousOpenHunk);
    assert_eq!(host.model().selected.as_deref(), Some(engine));
    assert_eq!(host.model().hunk().unwrap(), open);
}

/// By default a hunk the keys go to shows with a fifth of the diff clear above it and, as far
/// as it fits, below it, landing a fifth down whichever way the keys go, so the code around it
/// shows and a long hunk shows from its start.
#[test]
fn hunks_land_a_fifth_down() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("server.go"));
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let viewport = host.model().grid().viewports.diff.unwrap();
    let margin = (viewport * scroll::READING_LINE).floor();
    let max = crate::frame::max_offset(host.model().scroll_rows(List::Diff), Some(viewport));
    let count = host.model().hunk_rows.len();
    for hunk in (0..count).chain((0..count).rev()) {
        host.update(|model| model.select_hunk(hunk));
        let model = host.model();
        let rows = &model.hunk_rows[hunk];
        let (start, end) = (scroll::rows(rows.start), scroll::rows(rows.end));
        let top = model.diff_scroll.target();
        assert!(
            start - top >= margin || top == 0.0,
            "hunk {hunk} keeps its margin above: {start} at {top}"
        );
        assert!(
            end - top <= viewport - margin || end - start > viewport - 2.0 * margin || top >= max,
            "hunk {hunk} keeps its margin below: {end} at {top}"
        );
    }
}

/// A file seen for the first time shows from its first change that needs the reviewer, at the
/// reading line, not from its first line.
#[test]
fn a_file_opens_at_its_first_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    lay_out(&mut host);
    host.update(|model| model.show_file("src/engine.rs"));
    lay_out(&mut host);
    let model = host.model();
    assert_eq!(
        model.hunk().unwrap(),
        2,
        "the first hunk that needs the reviewer"
    );
    let viewport = model.grid().viewports.diff.unwrap();
    let start = scroll::rows(model.hunk_rows[2].start);
    let top = model.diff_scroll.offset();
    let max = crate::frame::max_offset(model.scroll_rows(List::Diff), Some(viewport));
    assert!(top > 0.0, "not from the file's first line");
    assert!(
        (start - top - (viewport * scroll::READING_LINE).floor()).abs() < f64::EPSILON
            || (top - max).abs() < f64::EPSILON,
        "its start at the reading line: {start} at {top}"
    );
}

/// Lays the window out once every eased scroll has arrived.
fn settle_scroll(host: &mut Host) {
    host.update(|model| layout_frame(model, fixed_window(), Instant::now() + scroll::DURATION));
}

/// The lines the diff's top row shows: its head and its base line.
fn top_line(model: &Model) -> (Option<usize>, Option<usize>) {
    let row = &model
        .rows
        .row(scroll::whole_rows(model.diff_scroll.offset()))
        .unwrap();
    let cell = row.cells().next().expect("the top row shows code");
    (cell.head.as_ref().map(|head| head.line), cell.base)
}

/// `j` and `k` move between hunks, and in scroll mode, which `s` turns on and off, scroll the
/// diff a line instead, keeping the selection while it shows.
#[test]
fn scroll_mode_makes_the_hunk_keys_scroll() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    host.dispatch(Action::FirstHunk);
    settle_scroll(&mut host);
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(host.model().hunk().unwrap(), 1);
    settle_scroll(&mut host);
    host.present_current();
    host.dispatch(Action::ToggleScrollMode);
    assert!(host.model().scroll_mode);
    let top = host.model().diff_scroll.target();
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert!((host.model().diff_scroll.target() - (top + 1.0)).abs() < f64::EPSILON);
    assert_eq!(
        host.model().hunk().unwrap(),
        1,
        "the selection stays while it shows"
    );
    host.present_current();
    host.dispatch(Action::PreviousHunk);
    assert!((host.model().diff_scroll.target() - top).abs() < f64::EPSILON);
    host.present_current();
    host.dispatch(Action::ToggleScrollMode);
    assert!(!host.model().scroll_mode);
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(host.model().hunk().unwrap(), 2);
}

/// Esc in scroll mode leaves it and goes back to the hunk it began at, however far the view
/// scrolled and whichever hunk the selection followed to; the next Esc goes to the files.
#[test]
fn escape_leaves_scroll_mode_at_its_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("scheduler.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    host.dispatch(Action::FirstHunk);
    host.present_current();
    host.dispatch(Action::NextHunk);
    settle_scroll(&mut host);
    host.present_current();
    host.dispatch(Action::ToggleScrollMode);
    for _ in 0..200 {
        host.present_current();
        host.dispatch(Action::NextHunk);
    }
    settle_scroll(&mut host);
    assert_ne!(
        host.model().hunk().unwrap(),
        1,
        "the selection followed the view"
    );
    host.present_current();
    host.dispatch(Action::FocusTree);
    assert!(!host.model().scroll_mode);
    assert_eq!(host.model().mode, Mode::Diff);
    assert_eq!(
        host.model().hunk().unwrap(),
        1,
        "back at the hunk scroll mode began at"
    );
    host.present_current();
    host.dispatch(Action::FocusTree);
    assert_eq!(host.model().mode, Mode::Tree);
}

/// Scrolling a line, and when the selected hunk leaves the view, the hunk on screen
/// nearest the reading line becomes the selected one, so Space marks what shows; however the
/// diff scrolls, the scrollbar's track included.
#[test]
fn the_selected_hunk_follows_the_view() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    host.dispatch(Action::FirstHunk);
    settle_scroll(&mut host);
    let top = host.model().diff_scroll.target();
    host.dispatch(Action::LineDown);
    assert!((host.model().diff_scroll.target() - (top + 1.0)).abs() < f64::EPSILON);
    host.dispatch(Action::LineUp);
    assert!((host.model().diff_scroll.target() - top).abs() < f64::EPSILON);
    settle_scroll(&mut host);
    let on_screen = |model: &Model, hunk: usize| {
        scroll::shows(
            &model.hunk_rows[hunk],
            model.diff_scroll.offset(),
            model.grid().viewports.diff,
        )
    };
    let mut moved = false;
    for _ in 0..host.model().rows.row_count() {
        host.dispatch(Action::LineDown);
        settle_scroll(&mut host);
        let model = host.model();
        assert!(
            on_screen(model, model.hunk().unwrap())
                || !(0..model.hunk_rows.len()).any(|hunk| on_screen(model, hunk)),
            "the selected hunk shows whenever any does"
        );
        moved |= model.hunk().unwrap() > 0;
    }
    assert!(moved, "scrolling down selects later hunks");

    // A click on the scrollbar's track pages too.
    host.dispatch(Action::FirstHunk);
    settle_scroll(&mut host);
    let before = host.model().diff_scroll.offset();
    host.update(|model| model.page_list_toward(List::Diff, 1000.0));
    // The first frame takes the page and starts its scroll, the next one sees it arrive.
    lay_out(&mut host);
    settle_scroll(&mut host);
    let model = host.model();
    assert!(model.diff_scroll.offset() > before, "the track paged");
    assert!(on_screen(model, model.hunk().unwrap()));
}

/// In the hunks view, an approved hunk folds the moment it is approved, while Space moves on to
/// the next hunk, so the save landing later, even while that scroll is on its way, moves no
/// row: the next hunk shows from its start and stays selected.
#[test]
fn a_saved_approval_keeps_the_line_at_the_top() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    let short = Geometry {
        heights: Heights {
            diff: Some(8.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    let settle = |host: &mut Host| {
        host.update(|model| layout_frame(model, short, Instant::now() + scroll::DURATION));
    };
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    settle(&mut host);
    // The reflow needs a mark here; approving it moves on to the last hunk.
    host.dispatch(Action::FirstHunk);
    host.dispatch(Action::NextHunk);
    settle(&mut host);
    assert_eq!(host.model().hunk().unwrap(), 1);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert_eq!(host.model().hunk().unwrap(), 2);
    let folded = |model: &Model| {
        model
            .rows
            .all_rows()
            .iter()
            .any(|row| row.hunk == Some(1) && row.note().is_some_and(|note| note.folded))
    };
    assert!(folded(host.model()), "the approved reflow folds at once");
    let rows = host.model().rows.row_count();
    // The save lands before the scroll to the next hunk arrives.
    let saved = host.run_job();
    host.complete(saved);
    assert_eq!(host.model().rows.row_count(), rows, "the save moves no row");
    settle(&mut host);
    let model = host.model();
    assert!(folded(model));
    let start = scroll::rows(model.hunk_rows[2].start);
    let top = model.diff_scroll.offset();
    assert!(
        start >= top && start < top + 8.0,
        "the next hunk shows from its start"
    );
    assert_eq!(model.hunk().unwrap(), 2, "and stays selected");
}

/// While an eased scroll is still on its way, the selection follows only what is on screen,
/// never where the scroll is heading, so Space cannot mark a hunk before it shows.
#[test]
fn a_scroll_on_its_way_selects_nothing_unseen() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    host.dispatch(Action::FirstHunk);
    settle_scroll(&mut host);
    let first = host.model().hunk_units();
    // Half a page down shows the next hunk once the scroll arrives.
    // The frame is laid out at an instant from before the scroll started, so it is still on
    // its way however long the dispatch took.
    let before = Instant::now();
    host.dispatch(Action::HalfPageDown);
    host.update(|model| layout_frame(model, fixed_window(), before));
    assert_eq!(host.model().hunk_units(), first, "nothing else showed yet");
    host.key(Action::ToggleApprove, false);
    let marked: Vec<UnitId> = host.model().pending.keys().copied().collect();
    assert!(
        marked.iter().all(|unit| first.contains(unit)),
        "only the hunk that showed is marked, or nothing: {marked:?}"
    );
}

/// Switching between unified and side by side keeps the line at the top, though a line edited in
/// place shows once in one layout and as two lines in the other.
#[test]
fn switching_the_layout_keeps_the_place() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    let short = Geometry {
        heights: Heights {
            diff: Some(8.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    let settle = |host: &mut Host| {
        host.update(|model| layout_frame(model, short, Instant::now() + scroll::DURATION));
    };
    // The head line the top row shows, on either side of a pair.
    let top_head = |model: &Model| {
        let row = &model
            .rows
            .row(scroll::whole_rows(model.diff_scroll.offset()))
            .unwrap();
        row.cells()
            .find_map(|cell| cell.head.as_ref().map(|head| head.line))
    };
    host.update(|model| model.show_file("src/engine.rs"));
    host.dispatch(Action::FocusDiff);
    settle(&mut host);
    // A head line past the first hunk, which shows once unified, at the top.
    let past = host.model().hunk_rows[0].end;
    let start = (past..host.model().rows.row_count())
        .find(|&row| {
            host.model()
                .rows
                .row(row)
                .unwrap()
                .cells()
                .any(|cell| cell.head.is_some())
        })
        .unwrap();
    host.update(|model| model.drag_list_to(List::Diff, scroll::rows(start)));
    settle(&mut host);
    let line = top_head(host.model());
    assert!(line.is_some(), "a head line at the top");
    host.dispatch(Action::ToggleLayout);
    settle(&mut host);
    assert_eq!(
        host.model().presented.layout,
        crate::config::DiffLayout::SideBySide
    );
    assert_eq!(top_head(host.model()), line, "side by side keeps the line");
    host.dispatch(Action::ToggleLayout);
    settle(&mut host);
    assert_eq!(top_head(host.model()), line, "unified keeps it too");
}

/// A hunk whose first row side by side is a line inserted above the first old line and the new
/// line it pairs with keeps each line at its own row: switching to side by side with that old
/// line at the top shows its pair there, not the inserted line, and the pair at the top comes
/// back there when the file shows again in the same layout.
#[test]
fn a_pair_below_an_inserted_line_keeps_its_place() {
    let dir = tempfile::tempdir().unwrap();
    let filler = (0..40)
        .map(|line| format!("fn filler_{line}() {{}}\n"))
        .collect::<Vec<_>>()
        .concat();
    let old = formatdoc! {"
        fn total(first: u32, second: &Value, third: &Value) -> u32 {{
            let total = first
                + second.compute(alpha)
                + third.compute(beta);
            total
        }}
        {filler}"};
    let new = formatdoc! {"
        fn total(first: u32, second: &Value, third: &Value) -> u32 {{
            let total = first
                + inserted.weight()
                + second.weighted_running_mean_of_all(alpha, 2)
                + third.weighted_running_mean_of_all(beta, 3);
            total
        }}
        {filler}"};
    let review = review_of(
        dir.path(),
        &[("t.rs", old.as_str()), ("u.rs", "fn other() {}\n")],
        &[("t.rs", new.as_str()), ("u.rs", "fn other() { 1 }\n")],
    );
    let mut host = Host::open_with(review, whole_file());
    let short = Geometry {
        heights: Heights {
            diff: Some(4.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    let settle = |host: &mut Host| {
        host.update(|model| layout_frame(model, short, Instant::now() + scroll::DURATION));
    };
    // The code of each side of the top row.
    let top = |model: &Model| -> Vec<Option<String>> {
        let row = &model
            .rows
            .row(scroll::whole_rows(model.diff_scroll.offset()))
            .unwrap();
        row.sides()
            .iter()
            .map(|cell| cell.map(|cell| cell.code().trim().to_owned()))
            .collect()
    };
    let row_of = |model: &Model, text: &str| {
        (0..model.rows.row_count())
            .find(|&row| {
                model
                    .rows
                    .row(row)
                    .unwrap()
                    .cells()
                    .any(|cell| cell.base.is_some() && cell.code().contains(text))
            })
            .unwrap()
    };
    host.update(|model| model.show_file("t.rs"));
    host.dispatch(Action::FocusDiff);
    settle(&mut host);
    let old_line = row_of(host.model(), "second.compute(alpha)");
    host.update(|model| model.drag_list_to(List::Diff, scroll::rows(old_line)));
    settle(&mut host);
    assert_eq!(
        top(host.model()),
        [Some("+ second.compute(alpha)".to_owned()), None]
    );
    host.dispatch(Action::ToggleLayout);
    settle(&mut host);
    assert!(host.model().side_by_side());
    let pair = [
        Some("+ second.compute(alpha)".to_owned()),
        Some("+ second.weighted_running_mean_of_all(alpha, 2)".to_owned()),
    ];
    assert_eq!(top(host.model()), pair, "the old line's pair at the top");

    let pair_row = row_of(host.model(), "second.compute(alpha)");
    host.update(|model| model.drag_list_to(List::Diff, scroll::rows(pair_row)));
    settle(&mut host);
    host.update(|model| model.show_file("u.rs"));
    settle(&mut host);
    host.update(|model| model.show_file("t.rs"));
    settle(&mut host);
    assert_eq!(top(host.model()), pair, "the pair back at the top");
}

/// Switching between the whole file and hunks apart keeps the line at the top, and a file left
/// in one view comes back at its line in the other.
#[test]
fn the_view_keeps_the_place() {
    let dir = tempfile::tempdir().unwrap();
    // Approved hunks show in the hunks view too, so the first hunk's code shows in both.
    let settings = Settings {
        approved: crate::config::Approved::Shown,
        ..whole_file()
    };
    let mut host = Host::open_with(demo(dir.path()), settings);
    // A diff eight rows tall, so neither view of the engine fits it and each can put any of its
    // lines at the top.
    let short = Geometry {
        heights: Heights {
            diff: Some(8.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    let settle = |host: &mut Host| {
        host.update(|model| layout_frame(model, short, Instant::now() + scroll::DURATION));
    };
    let engine = "src/engine.rs";
    host.update(|model| model.show_file(engine));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    settle(&mut host);
    // The first hunk's first line at the top: a changed line, which both views show.
    let start = host.model().hunk_rows[0].start;
    host.update(|model| model.drag_list_to(List::Diff, scroll::rows(start)));
    settle(&mut host);
    let line = top_line(host.model());
    assert_eq!(
        line,
        (Some(7), None),
        "the first hunk's line, edited in place"
    );
    host.dispatch(Action::ToggleView);
    settle(&mut host);
    assert_eq!(host.model().presented.view, crate::config::DiffView::Hunks);
    assert_eq!(top_line(host.model()), line, "hunks apart keep the line");
    host.dispatch(Action::ToggleView);
    settle(&mut host);
    assert_eq!(top_line(host.model()), line, "the whole file keeps it too");

    // Left in one view at a hunk that still needs review, the engine comes back at its line in
    // the other, either way.
    let open = host.model().first_review_hunk().unwrap();
    host.update(|model| model.select_hunk_at_once(open));
    let start = host.model().hunk_rows[open].start;
    host.update(|model| model.drag_list_to(List::Diff, scroll::rows(start)));
    settle(&mut host);
    let line = top_line(host.model());
    for _ in 0..2 {
        host.update(|model| model.show_file("src/format.rs"));
        host.dispatch(Action::ToggleView);
        settle(&mut host);
        host.update(|model| model.show_file(engine));
        settle(&mut host);
        assert_eq!(top_line(host.model()), line);
    }
}

/// A file left at a hunk already approved comes back at its first hunk that needs review, as
/// after changes to a file approved before, while one left at a hunk or a line of one that
/// still needs review comes back there; with nothing left to review it comes back where it was
/// left.
#[test]
fn a_file_comes_back_at_what_needs_review() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let server = "server.go";
    let back = |host: &mut Host| {
        host.update(|model| model.show_file("src/format.rs"));
        host.settle();
        host.update(|model| model.show_file(server));
        host.settle();
        host.model().hunk()
    };
    host.update(|model| model.show_file(server));
    host.settle();
    // Its first hunk approved, the next two still to review.
    let approved = 0;
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    assert_eq!(host.model().mode, Mode::Diff);
    host.update(|model| model.select_hunk_at_once(approved));
    host.dispatch(Action::ToggleApprove);
    host.settle();
    assert!(!host.model().hunk_open(approved));
    let first = host.model().open_hunk_after(None).unwrap();
    let later = host.model().open_hunk_after(Some(first)).unwrap();
    host.update(|model| model.select_hunk_at_once(approved));
    assert_eq!(
        back(&mut host),
        Some(first),
        "from an approved hunk, the first to review"
    );
    host.update(|model| model.select_hunk_at_once(later));
    assert_eq!(
        back(&mut host),
        Some(later),
        "a hunk still to review is kept"
    );
    // So is a line of it, where a search leaves the cursor.
    let text = host
        .model()
        .rows
        .row(host.model().hunk_rows[later].start)
        .and_then(|row| {
            let cell = row.cells().next()?;
            Some(cell.code().split_whitespace().next()?.to_owned())
        })
        .expect("the hunk shows a line");
    host.dispatch(Action::FocusDiff);
    folder_search(&mut host, &text);
    assert!(matches!(host.model().cursor.on, super::cursor::On::Line(_)));
    assert_eq!(host.model().hunk(), Some(later));
    assert_eq!(
        back(&mut host),
        Some(later),
        "a line of a hunk to review is kept"
    );

    // With every hunk approved, the place decides.
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    for _ in 0..host.model().rows.hunks.len() {
        let Some(open) = host.model().open_hunk_after(None) else {
            break;
        };
        host.update(|model| model.select_hunk_at_once(open));
        host.present_current();
        host.dispatch(Action::ToggleApprove);
        host.settle();
    }
    assert_eq!(host.model().open_hunk_after(None), None);
    host.update(|model| model.select_hunk_at_once(approved));
    assert_eq!(
        back(&mut host),
        Some(approved),
        "nothing to review: where it was left"
    );
}

/// A folder's diff opens at its first hunk that needs review, as a file's does, rather than
/// at its top: here past the hunk approved before the reviewer left it. Tab keeps it.
#[test]
fn a_folders_diff_opens_at_what_needs_review() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let open_src = |host: &mut Host| {
        let src = folder_at(host.model(), "src");
        host.update(|model| model.tree_move_to(src));
        host.settle();
        host.present_current();
    };
    open_src(&mut host);
    host.dispatch(Action::SwitchPane);
    host.present_current();
    let first = host.model().first_review_hunk().unwrap();
    host.update(|model| model.select_hunk_at_once(first));
    host.dispatch(Action::ToggleApprove);
    host.settle();
    host.update(|model| model.show_file("server.go"));
    host.settle();
    open_src(&mut host);
    let model = host.model();
    assert_eq!(model.folder(), Some("src"));
    let hunk = model.hunk().expect("a hunk to review is selected");
    assert!(model.hunk_open(hunk));
    assert_eq!(Some(hunk), model.first_review_hunk());
    assert!(model.cursor_shows());
    // Tab gives the diff the keys on that hunk.
    host.dispatch(Action::SwitchPane);
    host.present_current();
    assert_eq!(host.model().hunk(), Some(hunk));
}

/// Enter on a fold row in a folder's diff opens it in place, as `za` and a click do; on an
/// open hunk it still opens the hunk's file.
#[test]
fn enter_on_a_fold_row_in_a_folders_diff_opens_it_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));
    host.settle();
    host.present_current();
    host.dispatch(Action::SwitchPane);
    host.present_current();
    let folded = (0..host.model().rows.hunks.len())
        .find(|&hunk| !host.model().hunk_open(hunk))
        .expect("the folder's diff folds an approved hunk");
    let unit = host.model().rows.hunks[folded].unit;
    host.update(|model| model.select_hunk_at_once(folded));
    host.present_current();
    host.dispatch(Action::Activate);
    let model = host.model();
    assert_eq!(model.folder(), Some("src"), "it stays in the folder's diff");
    assert_eq!(model.diff_file(), None);
    assert!(!model.rows.is_folded(unit), "Enter opened the fold row");
    host.present_current();
    host.dispatch(Action::Activate);
    assert_eq!(
        host.model().diff_file(),
        Some("src/engine.rs"),
        "Enter on the open hunk opens its file"
    );
}

/// Tab on a folder keeps the hunk its diff opened at while it shows, even where the reading
/// line falls on another file, as under a short first file above an approved one.
#[test]
fn tab_keeps_the_hunk_a_folders_diff_opened_at() {
    use std::fmt::Write as _;

    let dir = tempfile::tempdir().unwrap();
    let body = |by: u32| {
        (0..30).fold(String::new(), |mut body, at| {
            writeln!(body, "fn f{at}() -> u32 {{ {} }}", at + by).unwrap();
            body
        })
    };
    let review = crate::testing::review_of(
        dir.path(),
        &[
            ("src/a.rs", "fn a() {}\n".to_owned()),
            ("src/b.rs", body(0)),
        ],
        &[
            ("src/a.rs", "fn a() { 1; }\n".to_owned()),
            ("src/b.rs", body(1)),
        ],
    );
    {
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let units = view.units_of_file("src/b.rs");
        review.mark(&view, &units, MarkVerdict::Accepted).unwrap();
    }
    let mut host = Host::open(review);
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));
    host.settle();
    host.present_current();
    let hunk = host
        .model()
        .hunk()
        .expect("the folder's diff opens at a hunk");
    assert!(host.model().hunk_open(hunk));
    host.dispatch(Action::SwitchPane);
    host.present_current();
    assert_eq!(host.model().mode, Mode::Diff);
    assert_eq!(host.model().hunk(), Some(hunk));
}

/// Tab into a file that came back mid-review partway down a tall hunk keeps the view it came
/// back at while that hunk shows, rather than going to the hunk's start.
#[test]
fn tab_keeps_the_view_a_file_came_back_at() {
    use std::fmt::Write as _;

    let dir = tempfile::tempdir().unwrap();
    let tall = (0..80).fold(String::from("fn a() {}\n"), |mut text, at| {
        writeln!(text, "let x{at} = {at};").unwrap();
        text
    });
    let review = crate::testing::review_of(
        dir.path(),
        &[
            ("a.rs", "fn a() {}\n".to_owned()),
            ("b.rs", "fn b() {}\n".to_owned()),
        ],
        &[("a.rs", tall), ("b.rs", "fn b() { b(); }\n".to_owned())],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("a.rs"));
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.update(|model| model.drag_list_to(List::Diff, scroll::rows(30)));
    host.present_current();
    assert_eq!(host.model().hunk(), Some(0));

    host.dispatch(Action::FocusTree);
    host.update(|model| model.show_file("b.rs"));
    host.settle();
    host.update(|model| model.show_file("a.rs"));
    host.settle();
    host.present_current();
    let offset = host.model().diff_scroll.target();
    assert!(offset > 0.0, "the file came back partway down its hunk");
    host.dispatch(Action::SwitchPane);
    host.present_current();
    assert_eq!(host.model().mode, Mode::Diff);
    assert_eq!(host.model().hunk(), Some(0));
    assert!((host.model().diff_scroll.target() - offset).abs() < f64::EPSILON);
}

/// With `[diff] hunk_position = "center"`, every hunk the keys go to lands in the middle of the
/// diff, and `z z` centers the selected hunk once in either position.
#[test]
fn hunks_can_land_in_the_middle() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = whole_file();
    settings.appearance.applied.hunk_position = crate::config::HunkPosition::Center;
    let mut host = Host::open_with(demo(dir.path()), settings);
    host.update(|model| model.show_file("scripts/install.sh"));
    host.dispatch(Action::FocusDiff);
    settle_scroll(&mut host);
    let centered = |model: &Model| {
        let rows = &model.hunk_rows[model.hunk().unwrap()];
        let viewport = model.grid().viewports.diff.unwrap();
        let expected = scroll::centered(
            viewport,
            scroll::rows(rows.start),
            scroll::rows(rows.end),
            scroll::READING_LINE,
        );
        let max = crate::frame::max_offset(model.scroll_rows(List::Diff), Some(viewport));
        (model.diff_scroll.offset() - expected.min(max)).abs() < f64::EPSILON
    };
    host.dispatch(Action::FirstHunk);
    settle_scroll(&mut host);
    for _ in 1..host.model().hunk_rows.len() {
        host.dispatch(Action::NextHunk);
        settle_scroll(&mut host);
        assert!(
            centered(host.model()),
            "hunk {}",
            host.model().hunk().unwrap()
        );
    }

    // With margins, `z z` still centers once.
    host.update(|model| {
        model.settings.appearance.applied.hunk_position = crate::config::HunkPosition::Margin;
    });
    host.dispatch(Action::FirstHunk);
    settle_scroll(&mut host);
    host.dispatch(Action::LineDown);
    host.dispatch(Action::LineDown);
    settle_scroll(&mut host);
    host.dispatch(Action::CenterHunk);
    settle_scroll(&mut host);
    assert!(centered(host.model()));
}

/// Where a hunk on rows `top..bottom` of a viewport `viewport` rows tall lands at `position`.
fn landing(position: HunkPosition, viewport: f64, top: usize, bottom: usize) -> f64 {
    let (top, bottom) = (scroll::rows(top), scroll::rows(bottom));
    match position {
        HunkPosition::Margin => scroll::reading(viewport, top, scroll::READING_LINE),
        HunkPosition::Center => scroll::centered(viewport, top, bottom, scroll::READING_LINE),
    }
}

/// A hunk at a long file's end lands where every other does, a fifth down or in the middle,
/// over blank rows past the file's end; paging down, the wheel and the scrollbar go no further
/// than where the last row would land.
#[test]
fn the_last_hunk_of_a_long_file_lands_past_its_end() {
    for position in [HunkPosition::Margin, HunkPosition::Center] {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = whole_file();
        settings.appearance.applied.hunk_position = position;
        let mut host = Host::open_with(demo(dir.path()), settings);
        host.update(|model| model.show_file("server.go"));
        host.dispatch(Action::FocusDiff);
        settle_scroll(&mut host);
        host.dispatch(Action::LastHunk);
        settle_scroll(&mut host);
        let model = host.model();
        let viewport = model.grid().viewports.diff.unwrap();
        let rows = model.list_rows(List::Diff);
        let hunk = model.hunk_rows[model.hunk().unwrap()].clone();
        let lands = landing(position, viewport, hunk.start, hunk.end);
        assert!(
            lands > crate::frame::max_offset(rows, Some(viewport)),
            "{position:?}: the last hunk lands past where the rows end"
        );
        assert_eq!(model.diff_scroll.offset(), lands, "{position:?}");

        let end = landing(position, viewport, rows - 1, rows);
        for _ in 0..rows {
            host.dispatch(Action::HalfPageDown);
        }
        settle_scroll(&mut host);
        assert_eq!(
            host.model().diff_scroll.offset(),
            end,
            "{position:?}: paging down"
        );
        host.dispatch(Action::FirstHunk);
        settle_scroll(&mut host);
        host.update(|model| model.wheel_list(List::Diff, Wheel::Precise(scroll::rows(rows))));
        assert_eq!(
            host.model().diff_scroll.offset(),
            end,
            "{position:?}: the wheel"
        );
        host.update(|model| model.drag_list_to(List::Diff, 0.0));
        assert_eq!(
            host.model().diff_scroll.offset(),
            0.0,
            "{position:?}: the scrollbar"
        );
        host.update(|model| model.drag_list_to(List::Diff, scroll::rows(rows)));
        assert_eq!(
            host.model().diff_scroll.offset(),
            end,
            "{position:?}: the scrollbar"
        );
    }
}

/// A file whose rows fit stays at the top, even with its last hunk too far down to land, and
/// the file tree, whatever it holds, ends at its last row.
#[test]
fn a_short_file_and_the_tree_end_at_their_last_row() {
    for position in [HunkPosition::Margin, HunkPosition::Center] {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = whole_file();
        settings.appearance.applied.hunk_position = position;
        let mut host = Host::open_with(demo(dir.path()), settings);
        host.update(|model| model.show_file("deploy/chart/templates/deployment.yaml"));
        host.present_current();
        host.dispatch(Action::FocusDiff);
        settle_scroll(&mut host);
        host.present_current();
        host.dispatch(Action::LastHunk);
        settle_scroll(&mut host);
        let model = host.model();
        let viewport = model.grid().viewports.diff.unwrap();
        let rows = model.list_rows(List::Diff);
        let hunk = &model.hunk_rows[model.hunk().unwrap()];
        assert!(scroll::rows(rows) <= viewport, "the file fits");
        assert!(landing(position, viewport, hunk.start, hunk.end) > 0.0);
        assert_eq!(model.scroll_rows(List::Diff), rows);
        assert_eq!(model.diff_scroll.offset(), 0.0, "{position:?}");

        let rows = model.list_rows(List::Tree);
        let viewport = model.grid().viewports.tree;
        assert_eq!(model.scroll_rows(List::Tree), rows);
        host.update(|model| model.wheel_list(List::Tree, Wheel::Precise(scroll::rows(rows))));
        assert_eq!(
            host.model().tree_scroll.offset(),
            crate::frame::max_offset(rows, viewport)
        );
    }
}

/// The unit of `install.sh` a few lines below the changes above it: its last change, the
/// checksum download.
fn joined_unit(model: &Model) -> UnitId {
    let view = model.view().unwrap();
    view.units_of_file("scripts/install.sh")
        .into_iter()
        .find(|&unit| {
            view.unit(unit)
                .ok()
                .and_then(|record| {
                    record
                        .chunk()
                        .map(|chunk| chunk.added.contains("checksums"))
                })
                .unwrap_or(false)
        })
        .unwrap()
}

/// A buffer's change markers name units, so after the view changes, the hunk under the buffer's
/// cursor is still the one holding the line's change.
#[test]
fn the_buffer_marks_the_unit_under_its_cursor_whatever_the_view() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("scripts/install.sh"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let unit = joined_unit(host.model());
    let hunk = host.model().hunk_of(unit).unwrap();
    host.update(|model| model.select_hunk(hunk));
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    assert_eq!(host.model().buffer_hunk(), Some(hunk));
    host.update(|model| model.apply_view(crate::config::DiffView::Hunks));
    let shown = host.model().buffer_hunk().unwrap();
    assert_eq!(host.model().rows.hunks[shown].unit, unit);
}

/// A file left with a hunk selected comes back to the hunk holding the same change in the other
/// view.
#[test]
fn a_file_comes_back_at_its_change_in_the_other_view() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    let install = "scripts/install.sh";
    host.update(|model| model.show_file(install));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let unit = joined_unit(host.model());
    let hunk = host.model().hunk_of(unit).unwrap();
    host.update(|model| model.select_hunk(hunk));
    host.update(|model| model.show_file("scripts/release.sh"));
    host.dispatch(Action::ToggleView);
    host.update(|model| model.show_file(install));
    assert_eq!(host.model().hunk_units(), [unit]);
    // And back.
    host.update(|model| model.show_file("scripts/release.sh"));
    host.dispatch(Action::ToggleView);
    host.update(|model| model.show_file(install));
    assert_eq!(host.model().hunk_units(), [unit]);
}

/// A file left with a later hunk selected comes back to it after a capture of an edit to another
/// file: the place it kept follows its unit into the captured snapshot.
#[test]
fn a_capture_keeps_the_places_of_other_files() {
    let dir = tempfile::tempdir().unwrap();
    let (review, repo) = worktree_review_of(
        dir.path(),
        &[
            ("a.rs", &two_hunks("1", "2")),
            ("b.rs", &two_hunks("3", "4")),
        ],
        &[
            ("a.rs", &two_hunks("one", "two")),
            ("b.rs", &two_hunks("three", "four")),
        ],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("a.rs"));
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::LastHunk);
    assert!(selected_text(host.model()).contains("two"));
    host.update(|model| model.show_file("b.rs"));

    std::fs::write(repo.join("b.rs"), two_hunks("three", "fourth")).unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    assert!(host.model().view().unwrap().is_provisional());

    host.update(|model| model.show_file("a.rs"));
    assert!(
        selected_text(host.model()).contains("two"),
        "a.rs comes back at the hunk it was left at"
    );
}

/// `a.rs` with changes at `a`, `b` and `c`, `b` a few lines above `c` and far below `a`.
fn three_hunks(a: &str, b: &str, c: &str) -> String {
    let far = "// filler\n".repeat(20);
    let near = "// filler\n".repeat(4);
    formatdoc! {"
        fn a() {{
            {a}
        }}
        {far}fn b() {{
            {b}
        }}
        {near}fn c() {{
            {c}
        }}
    "}
}

/// A live review of `a.rs`, changed at hunks A, B and C, and of `other.rs`, under `settings`,
/// with `a.rs`'s diff focused; returns it with the working tree.
fn three_hunk_host(dir: &Path, settings: Settings) -> (Host, std::path::PathBuf) {
    let (review, repo) = worktree_review_of(
        dir,
        &[
            ("a.rs", &three_hunks("1", "removed_line(2);", "3")),
            ("other.rs", &two_hunks("4", "5")),
        ],
        &[
            ("a.rs", &three_hunks("one", "added_line(2);", "three")),
            ("other.rs", &two_hunks("four", "five")),
        ],
    );
    let mut host = Host::open_with(review, settings);
    host.update(|model| model.show_file("a.rs"));
    host.dispatch(Action::FocusDiff);
    host.present_current();
    assert_eq!(host.model().rows.hunks.len(), 3);
    (host, repo)
}

/// Comes back to `a.rs` from `other.rs` after a capture of `a.rs` as `contents`.
fn capture_away(host: &mut Host, repo: &Path, contents: &str) {
    host.update(|model| model.show_file("other.rs"));
    host.settle();
    std::fs::write(repo.join("a.rs"), contents).unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    host.update(|model| model.show_file("a.rs"));
    host.settle();
}

/// A hunk approved when the reviewer left the file, which a capture then changes and so
/// reopens, gives way to the first hunk to review: it is not where they were reviewing.
#[test]
fn a_hunk_reopened_by_a_capture_gives_way_to_the_first_to_review() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = three_hunk_host(dir.path(), settings());
    host.update(|model| model.select_hunk_at_once(1));
    host.present_current();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    host.update(|model| model.select_hunk_at_once(1));
    assert!(!host.model().hunk_open(1));
    capture_away(
        &mut host,
        &repo,
        &three_hunks("one", "added_line(22);", "three"),
    );
    assert!(host.model().hunk_open(1), "the change reopened it");
    assert_eq!(host.model().hunk(), Some(0));
}

/// A hunk left while it needed review that a capture then changes is no longer surely the one
/// the reviewer was reviewing, so the first hunk to review comes first.
#[test]
fn a_hunk_a_capture_changes_gives_way_to_the_first_to_review() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = three_hunk_host(dir.path(), settings());
    host.update(|model| model.select_hunk_at_once(1));
    assert!(host.model().hunk_open(1));
    capture_away(
        &mut host,
        &repo,
        &three_hunks("one", "added_line(22);", "three"),
    );
    assert!(host.model().hunk_open(1));
    assert_eq!(host.model().hunk(), Some(0));
}

/// A line of a hunk to review, where a search leaves the cursor, brings the file back at that
/// hunk while captures leave it as it was, the head side of the file changing elsewhere
/// included, and at the line itself while its side's file stays the same; once a capture takes
/// the hunk away and the line stays as unchanged code nearer another hunk, the first hunk to
/// review comes first.
#[test]
fn a_line_left_in_a_hunk_comes_back_only_with_that_hunk() {
    let dir = tempfile::tempdir().unwrap();
    // The whole file, so that a line left behind shows as unchanged code.
    let (mut host, repo) = three_hunk_host(dir.path(), whole_file());
    for line in ["removed_line", "added_line"] {
        folder_search(&mut host, line);
        let on_line = |host: &Host| match &host.model().cursor.on {
            super::cursor::On::Line(at) => Some((at.line.side, at.line.line)),
            _ => None,
        };
        let left = on_line(&host);
        assert!(left.is_some());
        assert_eq!(host.model().hunk(), Some(1));
        // A capture of an edit to C keeps hunk B as it was.
        capture_away(
            &mut host,
            &repo,
            &three_hunks("one", "added_line(2);", &format!("{line}_c")),
        );
        assert_eq!(host.model().hunk(), Some(1), "B, the hunk the {line} is in");
        // The base did not change, so the removed line itself comes back.
        let back = on_line(&host);
        assert_eq!(back.is_some(), line == "removed_line", "{line}");
        if back.is_some() {
            assert_eq!(back, left);
        }
    }

    // B reverted: its old line is unchanged code now, nearest C.
    folder_search(&mut host, "removed_line");
    capture_away(
        &mut host,
        &repo,
        &three_hunks("one", "removed_line(2);", "third"),
    );
    assert_eq!(host.model().rows.hunks.len(), 2);
    assert_eq!(host.model().hunk(), Some(0), "A, the first to review");
    folder_search(&mut host, "removed_line");
    assert_eq!(host.model().hunk(), Some(1), "the line's nearest hunk is C");
}

/// Runs git in `repo`, as a reviewer does in their terminal.
fn git_in(repo: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .envs(crate::testing::GIT_ENV)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

/// The review of a checkout in `dir`, on a clean `main` with `a.rs`, which `origin/main` is
/// level with, opened as the model's opener opens it; the repository has no remote to look a
/// pull request up on.
/// Returns it with the working tree.
fn open_checkout(dir: &Path) -> (Loaded, std::path::PathBuf) {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(repo.join("a.rs"), two_hunks("1", "2")).unwrap();
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "base"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let loaded = crate::launch::open_checkout(
        &dir.join("data"),
        review_core::Repo::discover(&repo).unwrap(),
    )
    .unwrap();
    (loaded, repo)
}

/// The window over the review of a checkout in `dir`, as [`open_checkout`] opens it, opened and
/// settled.
/// Returns it with the working tree.
fn checkout_host(dir: &Path) -> (Host, std::path::PathBuf) {
    let (loaded, repo) = open_checkout(dir);
    let host = Host::open_loaded(loaded, settings());
    assert!(host.model().following(), "the checkout's review follows it");
    (host, repo)
}

/// Opening a review looks after the others nobody has open: a cleanup writes down that one is
/// closed, and a later start removes it once the days the configuration file sets are over, which
/// the log says; the one in the window is left alone.
#[test]
fn opening_a_review_cleans_up_the_others() {
    use crate::launch::Options;
    use clap::{Args as _, FromArgMatches as _};

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (loaded, repo) = open_checkout(dir.path());
    // ast-grep-ignore: no-explicit-drop
    drop(loaded);
    let discover = || review_core::Repo::discover(&repo).unwrap();
    let target = ReviewTarget::Worktree {
        base: "HEAD".to_owned(),
    };
    let other = Review::open(&data, discover(), target).unwrap();
    let key = other.key().clone();
    let closed = other.dir().root().to_path_buf();
    // ast-grep-ignore: no-explicit-drop
    drop(other);
    let config = dir.path().join("config.toml");
    let start = |keep: &str| {
        std::fs::write(&config, format!("review.keep_days = {keep}")).unwrap();
        let loaded = crate::launch::open_checkout(&data, discover()).unwrap();
        let command = Options::augment_args(clap::Command::new("cr"));
        let options =
            command.get_matches_from(["cr".as_ref(), "--config".as_ref(), config.as_os_str()]);
        let options = Options::from_arg_matches(&options).unwrap();
        let configured = crate::launch::load_config(&options);
        let settings = crate::launch::settings(configured, FrontEnd::Terminal).unwrap();
        Host::open_loaded(loaded, settings)
    };
    let host = start("60");
    let idle = |root: &Path| root.join("idle.json");
    assert!(idle(&closed).exists());
    assert!(!idle(host.review.dir().root()).exists());

    // As if it was found closed ninety days ago, and nothing used it since.
    let long_ago = std::time::SystemTime::now() - Duration::from_hours(24 * 90);
    let seconds = long_ago
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::write(idle(&closed), seconds.to_string()).unwrap();
    for file in std::fs::read_dir(&closed).unwrap() {
        let file = file.unwrap().path();
        if file.is_file() {
            let file = std::fs::File::options().write(true).open(file).unwrap();
            file.set_modified(long_ago).unwrap();
        }
    }
    for (keep, stays) in [("91", true), (r#""forever""#, true), ("90", false)] {
        let host = start(keep);
        assert_eq!(closed.exists(), stays, "kept for {keep}");
        let said = format!(
            "removed the review {key}, which nobody opened for as long as reviews are kept"
        );
        assert_eq!(host.logged.contains(&said), !stays, "{:?}", host.logged);
    }
}

/// The overview's revisions are those of the capture on screen each time it opens.
#[test]
fn the_overview_lists_the_revisions_on_screen() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    let units = |host: &Host| -> Vec<usize> {
        let revisions = &host.model().revisions;
        revisions.iter().map(|revision| revision.units).collect()
    };
    let edit = |host: &mut Host, text: &str| {
        std::fs::write(repo.join("a.rs"), text).unwrap();
        host.update(Model::changed);
        host.settle();
    };
    edit(&mut host, &two_hunks("one", "2"));
    host.dispatch(Action::ToggleOverview);
    assert_eq!(units(&host), [1]);
    host.present_current();
    host.dispatch(Action::CloseOverlay);
    edit(&mut host, &two_hunks("one", "two"));
    host.dispatch(Action::ToggleOverview);
    assert_eq!(units(&host), [2]);
}

/// An edit made after the opening capture, while the review was still on its way to the
/// screen, shows with the first capture once the watch starts.
#[test]
fn an_edit_made_while_the_review_opens_shows() {
    let dir = tempfile::tempdir().unwrap();
    let (loaded, repo) = open_checkout(dir.path());
    let mut host = Host::opening(loaded, settings());
    let opened = host.run_job();
    host.complete(opened);
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();

    host.draw();
    assert_eq!(
        file_paths(&host.model().tree),
        Vec::<&str>::new(),
        "the review shows as the opening captured it"
    );
    host.settle();
    assert_eq!(file_paths(&host.model().tree), ["a.rs"]);
}

/// Quitting while the review opens quits at once, and the review that opens after it never
/// shows: its engine goes as it lands, letting go of the review.
#[cfg(target_os = "linux")]
#[test]
fn a_review_opened_after_quitting_never_shows() {
    let dir = tempfile::tempdir().unwrap();
    let (loaded, _repo) = open_checkout(dir.path());
    let mut host = Host::opening(loaded, settings());
    host.dispatch(Action::Quit);
    assert_eq!(host.quits, 1, "nothing waits for the opening");

    let opened = host.run_job();
    let Outcome::Opened(Ok(shown)) = &*opened.outcome else {
        panic!("the review opens");
    };
    let parts = shown.engine.weak();
    host.complete(opened);
    let model = host.model();
    assert!(matches!(model.phase, Phase::Loading), "nothing shows");
    assert!(!model.publishes(), "nothing waits for a frame");
    assert!(!model.following());
    assert!(host.jobs.is_empty(), "nothing starts");
    assert!(parts.upgrade().is_none(), "the engine outlived the review");
}

/// The files pane's header, as review-tui shows it.
fn header(model: &Model) -> String {
    let header = crate::paint::files::files_header(model, &crate::paint::Palette::of(model));
    match header.number {
        Some(number) => format!("{} {}", number.text, header.name.text),
        None => header.name.text,
    }
}

/// The diff's card, when it shows one.
fn card(model: &Model) -> Option<(String, String)> {
    crate::paint::header::diff_state(model, &crate::paint::Palette::of(model))
        .map(|card| (card.title.text, card.detail.text))
}

/// The bottom bar's left side, as one line.
fn bar(model: &Model) -> String {
    crate::paint::bars::sync_label(
        model,
        &crate::paint::Palette::of(model),
        std::time::SystemTime::now(),
        f32::MAX,
        |text| scroll::float(text.chars().count()),
    )
    .into_iter()
    .map(|piece| piece.text)
    .collect()
}

/// A clean default branch opens empty and says why; an edit shows at once, without a restart.
#[test]
fn a_clean_checkout_opens_empty_and_shows_an_edit() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    let model = host.model();
    assert_eq!(file_paths(&model.tree), Vec::<&str>::new());
    assert_eq!(header(model), "main → origin/main");
    assert_eq!(
        card(model),
        Some((
            "Nothing to review".to_owned(),
            "main is level with origin/main. Nothing to review; changes appear here as you \
             make them."
                .to_owned()
        ))
    );
    assert_eq!(model.title(), "repo · main");
    assert!(
        bar(model).ends_with(" · live · untrusted"),
        "{}",
        bar(model)
    );
    assert_eq!(model.status(), "");

    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    let model = host.model();
    assert_eq!(file_paths(&model.tree), ["a.rs"]);
    assert!(
        model.view().unwrap().is_provisional(),
        "nothing is recorded"
    );
    assert_eq!(card(model), None);
}

/// A new branch and a rename keep the same files on screen and direct marks to the new branch.
#[test]
fn a_new_branch_is_announced_and_moves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    git_in(&repo, &["checkout", "--quiet", "-b", "feat"]);
    host.update(Model::changed);
    host.settle();
    let model = host.model();
    assert_eq!(file_paths(&model.tree), ["a.rs"]);
    assert_eq!(header(model), "feat → origin/main");
    assert_eq!(model.title(), "repo · feat");
    assert_eq!(model.status(), "");

    git_in(&repo, &["branch", "-m", "feat/renamed"]);
    host.update(Model::changed);
    host.settle();
    assert_eq!(header(host.model()), "feat/renamed → origin/main");
    assert_eq!(host.model().status(), "");
    host.update(|model| model.show_file("a.rs"));
    host.dispatch(Action::FocusDiff);
    host.review_frame();
    host.key(Action::ToggleApprove, false);
    host.settle();
    let history = host.review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        view.record().unwrap().branch.as_deref(),
        Some("feat/renamed")
    );
}

/// A capture taken before the watch saw another change never shows: the view on screen stays,
/// as updating, and a mark on it is queued, for the engine to check against what showed.
#[test]
fn a_capture_older_than_a_change_never_shows() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    host.update(|model| model.show_file("a.rs"));
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::FirstHunk);
    let shown = host.model().shown;

    std::fs::write(repo.join("a.rs"), two_hunks("uno", "2")).unwrap();
    host.update(Model::changed);
    let first = host.run_newest_job();
    // The watch sees another change while the first capture runs.
    std::fs::write(repo.join("a.rs"), two_hunks("uno", "dos")).unwrap();
    host.update(Model::changed);
    assert!(host.model().live.as_ref().unwrap().updating());
    host.complete(first);
    assert_eq!(host.model().shown, shown, "the older capture does not show");
    host.pass_loading();
    assert!(bar(host.model()).contains("updating…"));
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(
        !host.model().status().starts_with("Not marked"),
        "{}",
        host.model().status()
    );
    assert!(!host.model().pending.is_empty(), "queued");

    host.settle();
    let model = host.model();
    assert_eq!(model.shown, shown + 1, "the newest capture shows");
    assert!(!model.live.as_ref().unwrap().updating());
    assert!(
        model
            .view()
            .unwrap()
            .unit_ids()
            .iter()
            .filter_map(|&unit| model.view().unwrap().unit(unit).ok()?.chunk().cloned())
            .any(|chunk| chunk.added.contains("dos"))
    );
}

/// While git is busy in the checkout, the view stays and still takes marks, which mark what it
/// shows; once git is done, the checkout is captured again.
#[test]
fn a_busy_checkout_keeps_the_view_and_takes_marks() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    host.update(|model| model.show_file("a.rs"));
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::FirstHunk);
    let shown = host.model().shown;

    let merge_head = repo.join(".git/MERGE_HEAD");
    std::fs::write(&merge_head, "0000000000000000000000000000000000000000\n").unwrap();
    std::fs::write(repo.join("a.rs"), two_hunks("conflict", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    let model = host.model();
    assert_eq!(model.shown, shown, "the view stays");
    assert!(bar(model).contains("git: merging"), "{}", bar(model));
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(!host.model().pending.is_empty(), "the mark is queued");
    host.settle();
    assert!(host.model().pending.is_empty(), "and saved");

    std::fs::remove_file(&merge_head).unwrap();
    host.update(Model::changed);
    host.settle();
    let model = host.model();
    assert!(model.shown > shown);
    assert!(model.live.as_ref().unwrap().busy().is_none());
    assert!(bar(model).contains("live"));
}

/// Opening during a stopped rebase waits and shows the branch as soon as Git finishes.
#[test]
fn opening_a_checkout_during_a_rebase_recovers_without_reopening() {
    let dir = tempfile::tempdir().unwrap();
    let (loaded, repo) = open_checkout(dir.path());
    git_in(&repo, &["checkout", "-qb", "feature"]);
    std::fs::write(repo.join("a.rs"), two_hunks("feature", "2")).unwrap();
    git_in(&repo, &["commit", "-qam", "feature"]);
    git_in(&repo, &["checkout", "-q", "main"]);
    std::fs::write(repo.join("a.rs"), two_hunks("upstream", "2")).unwrap();
    git_in(&repo, &["commit", "-qam", "upstream"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git_in(&repo, &["checkout", "-q", "feature"]);
    let result = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["rebase", "origin/main"])
        .envs(crate::testing::GIT_ENV)
        .output()
        .unwrap();
    assert!(!result.status.success(), "the rebase stops at a conflict");

    let mut host = Host::opening(loaded, settings());
    host.settle();
    assert!(host.model().view().is_none());
    assert_eq!(
        status_text(host.model()),
        "Waiting for git: rebase in progress…"
    );
    assert!(host.review.history().unwrap().current().is_none());
    let retry = host
        .clocks
        .iter()
        .position(|clock| {
            matches!(
                *clock.outcome,
                Outcome::Tick(super::sync::Tick::RetryOpening(_))
            )
        })
        .expect("the opening will try again");

    std::fs::write(repo.join("a.rs"), two_hunks("resolution", "2")).unwrap();
    git_in(&repo, &["add", "a.rs"]);
    git_in(&repo, &["-c", "core.editor=true", "rebase", "--continue"]);
    let retry = host.clocks.remove(retry);
    host.complete(retry);
    host.settle();

    let model = host.model();
    assert_eq!(header(model), "feature → origin/main");
    let view = model.view().unwrap();
    assert!(view.is_provisional());
    assert_eq!(view.record().unwrap().branch.as_deref(), Some("feature"));
    assert_eq!(file_paths(&model.tree), ["a.rs"]);
    assert_eq!(status_text(model), "", "nothing waits any more");
}

/// A checkout replaced by another clone stops being captured and says to reopen.
#[test]
fn a_replaced_checkout_stops_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    host.update(Model::changed);
    host.settle();
    let model = host.model();
    assert_eq!(model.replaced(), Some(Replaced::Clone));
    assert!(model.status().starts_with("The checkout was replaced"));
    assert_eq!(
        card(model).map(|(title, _)| title).as_deref(),
        Some("This checkout was replaced")
    );
    host.update(Model::changed);
    assert!(host.jobs.is_empty(), "nothing is captured any more");
}

/// The state of the one unit of the view on screen that adds `needle`.
fn state_adding(model: &Model, needle: &str) -> review_core::UnitState {
    let view = model.view().unwrap();
    let mut found = view.unit_ids().into_iter().filter(|&unit| {
        view.unit(unit)
            .unwrap()
            .chunk()
            .is_some_and(|chunk| chunk.added.contains(needle))
    });
    let unit = found.next().expect("a unit adds the needle");
    assert!(found.next().is_none(), "several units add {needle:?}");
    view.state(unit).unwrap()
}

/// The verdict of the one unit of the view on screen that adds `needle`, if it has one.
fn verdict_adding(model: &Model, needle: &str) -> Option<review_core::Verdict> {
    match state_adding(model, needle) {
        review_core::UnitState::Reviewed { verdict, .. } => Some(verdict),
        _ => None,
    }
}

/// The window over the review of a checkout in `dir`, on a branch `feat` whose commit edits
/// both hunks of `a.rs` to `top` and `bottom`, settled; returns it with the working tree.
fn feature_host(dir: &Path, top: &str, bottom: &str) -> (Host, std::path::PathBuf) {
    let (mut host, repo) = checkout_host(dir);
    git_in(&repo, &["checkout", "--quiet", "-b", "feat"]);
    std::fs::write(repo.join("a.rs"), two_hunks(top, bottom)).unwrap();
    git_in(&repo, &["commit", "--quiet", "-am", "feature"]);
    host.update(Model::changed);
    host.settle();
    (host, repo)
}

/// `gA` queues one save that approves what the commits hold, says how many units it
/// approved, and leaves a flag the reviewer set and the uncommitted file as they were; again,
/// it finds nothing left to approve.
#[test]
fn approving_what_is_committed_keeps_every_mark() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = feature_host(dir.path(), "committed top", "committed bottom");
    std::fs::write(repo.join("b.rs"), "fn local() {}\n").unwrap();
    host.update(Model::changed);
    host.settle();
    host.update(|model| model.show_file("a.rs"));
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::LastHunk);
    host.review_frame();
    host.dispatch(Action::ToggleFlag);
    host.settle();

    host.dispatch(Action::ApproveCommitted);
    assert_eq!(host.model().saves_waiting(), 1, "one save for the batch");
    // The window keeps only the kind of the mark saving, never a copy of its batch.
    assert!(matches!(
        host.model().marking,
        Some(super::marks::Marking::Committed)
    ));
    assert_eq!(host.model().running_work(), [Progress::ApprovingCommitted]);
    host.settle();
    let model = host.model();
    assert_eq!(model.status(), "1 unit approved");
    assert_eq!(
        verdict_adding(model, "committed top"),
        Some(review_core::Verdict::Accepted)
    );
    assert_eq!(
        verdict_adding(model, "committed bottom"),
        Some(review_core::Verdict::Flagged)
    );
    assert_eq!(state_adding(model, "fn local"), review_core::UnitState::New);

    host.dispatch(Action::ApproveCommitted);
    host.settle();
    assert_eq!(host.model().status(), "Nothing committed left to approve");
}

/// `gA` approves the capture the last frame showed, even with a newer one waiting for the
/// next frame, which then shows its edit as new beside the approval it carries.
#[test]
fn approving_what_is_committed_marks_the_capture_on_screen() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = feature_host(dir.path(), "// committed top", "2");
    std::fs::write(
        repo.join("a.rs"),
        two_hunks("// committed top", "// local bottom"),
    )
    .unwrap();
    host.update(Model::changed);
    host.settle();
    let model = host.model();
    let shown = model.shown;
    let shown_head = model.view().unwrap().record().unwrap().head.clone();
    std::fs::write(repo.join("b.rs"), "fn later() {}\n").unwrap();
    host.update(Model::changed);
    let capture = host.run_newest_job();
    host.complete(capture);
    assert!(host.model().live.as_ref().unwrap().has_waiting());

    host.dispatch(Action::ApproveCommitted);
    host.settle();
    let model = host.model();
    assert_eq!(model.status(), "1 unit approved");
    assert!(model.shown > shown, "the newer capture shows");
    let snapshot = model.snapshot.as_ref().unwrap();
    let recorded = snapshot.history.view(RevisionNumber::FIRST).unwrap();
    assert_eq!(
        recorded.record().unwrap().head,
        shown_head,
        "the capture on screen at the key is recorded"
    );
    assert_eq!(
        verdict_adding(model, "committed top"),
        Some(review_core::Verdict::Accepted)
    );
    assert_eq!(
        state_adding(model, "local bottom"),
        review_core::UnitState::New
    );
    assert_eq!(state_adding(model, "fn later"), review_core::UnitState::New);
}

/// A key bound to approving what is committed acts only on a fresh press: held from before
/// the verified review showed, its repeats approve nothing, and so does a repeat of a press
/// that acted.
#[test]
fn approving_what_is_committed_takes_a_fresh_press() {
    let dir = tempfile::tempdir().unwrap();
    let (loaded, repo) = open_checkout(dir.path());
    git_in(&repo, &["checkout", "--quiet", "-b", "feat"]);
    std::fs::write(repo.join("a.rs"), two_hunks("committed top", "2")).unwrap();
    git_in(&repo, &["commit", "--quiet", "-am", "feature"]);
    let mut host = Host::opening(loaded, settings());
    // Pressed while the review opens, which refuses it.
    host.key(Action::ApproveCommitted, false);
    assert_eq!(host.model().saves_waiting(), 0);
    host.settle();
    host.review_frame();

    host.key(Action::ApproveCommitted, true);
    let model = host.model();
    assert_eq!(model.saves_waiting(), 0, "{}", model.status());
    assert!(
        model.status().starts_with("Not marked: key held down"),
        "{}",
        model.status()
    );

    host.key(Action::ApproveCommitted, false);
    assert_eq!(host.model().saves_waiting(), 1);
    host.key(Action::ApproveCommitted, true);
    assert_eq!(host.model().saves_waiting(), 1, "the repeat queues nothing");
    host.settle();
    // The repeat's refusal stays beside the outcome of the press, as no frame showed it yet.
    assert_eq!(
        host.model().status(),
        "Not marked: key held down · 1 unit approved"
    );
}

/// `gA` queues nothing where nothing tells what is committed: in a review of a range or of
/// the working tree against a ref, and in the checkout's review while its last recorded
/// revision shows because git is busy.
#[test]
fn approving_what_is_committed_needs_a_capture_of_the_checkout() {
    let refused = |mut host: Host, why: &str| {
        host.dispatch(Action::ApproveCommitted);
        let model = host.model();
        assert_eq!(model.saves_waiting(), 0, "{}", model.status());
        assert!(
            model.status().starts_with("Not marked: ") && model.status().contains(why),
            "{}",
            model.status()
        );
    };
    let dir = tempfile::tempdir().unwrap();
    refused(
        Host::open(demo(&dir.path().join("demo"))),
        "only a checkout's review",
    );
    let (worktree, _repo) = live_host(&dir.path().join("worktree"));
    refused(worktree, "only a checkout's review");
    let busy_dir = dir.path().join("busy");
    std::fs::create_dir_all(&busy_dir).unwrap();
    let (mut busy, repo) = recorded_checkout(&busy_dir, false);
    std::fs::write(repo.join(".git/MERGE_HEAD"), "").unwrap();
    show_opened(&mut busy);
    busy.settle();
    refused(busy, "still being read");
}

/// The event log of the review of the checkout in `dir`, as [`open_checkout`] opens it.
fn log_of(dir: &Path) -> std::path::PathBuf {
    let reviews = dir.join("data").join("reviews");
    let review = std::fs::read_dir(reviews).unwrap().next().unwrap().unwrap();
    review.path().join("events.jsonl")
}

/// The window over the review of a checkout in `dir` whose top hunk of `a.rs` is approved and
/// saved, with the bottom one selected.
fn approved_checkout_host(dir: &Path) -> Host {
    let (mut host, repo) = checkout_host(dir);
    std::fs::write(repo.join("a.rs"), two_hunks("one", "two")).unwrap();
    host.update(Model::changed);
    host.settle();
    host.dispatch(Action::FocusDiff);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    assert!(log_of(dir).exists(), "the approval recorded the capture");
    host
}

/// A review whose event log was replaced, here by a shorter one, stops being captured, says
/// to reopen, and marks nothing more.
#[test]
fn a_replaced_log_stops_the_review_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = approved_checkout_host(dir.path());
    let log = log_of(dir.path());
    let text = std::fs::read_to_string(&log).unwrap();
    let first = text.lines().next().unwrap();
    std::fs::write(&log, format!("{first}\n")).unwrap();

    host.update(Model::changed);
    host.settle();
    let model = host.model();
    assert_eq!(model.replaced(), Some(Replaced::Log));
    assert!(model.status().starts_with("The review log was replaced"));
    assert!(bar(model).contains("log replaced"));
    host.update(Model::changed);
    assert!(host.jobs.is_empty(), "nothing is captured any more");
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    assert!(
        host.model()
            .status()
            .starts_with("Not marked: the review log was replaced")
    );
    assert_eq!(std::fs::read_to_string(&log).unwrap(), format!("{first}\n"));
}

/// A mark made after the event log was replaced, before any capture saw it, writes nothing,
/// stops the review, and drops the marks still queued.
#[test]
fn a_mark_on_a_replaced_log_writes_nothing_and_stops_the_review() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = approved_checkout_host(dir.path());
    let log = log_of(dir.path());
    let text = std::fs::read_to_string(&log).unwrap();
    let first = text.lines().next().unwrap();
    std::fs::write(&log, format!("{first}\n")).unwrap();

    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(!host.model().pending.is_empty(), "the mark shows at once");
    host.settle();
    let model = host.model();
    assert_eq!(model.replaced(), Some(Replaced::Log));
    assert!(model.status().starts_with("The review log was replaced"));
    assert!(model.pending.is_empty() && model.saves.is_empty());
    assert!(
        matches!(
            *model.parts().watch.lock(),
            super::engine::WatchSlot::Closed
        ),
        "the working tree is not watched any more"
    );
    assert_eq!(std::fs::read_to_string(&log).unwrap(), format!("{first}\n"));
}

/// A quit that waits for the one mark being saved, which the event log replaced meanwhile
/// refuses, stops and says the mark was lost, which the app's log keeps as well.
#[test]
fn a_mark_a_replaced_log_refused_stops_the_quit_that_waited_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = approved_checkout_host(dir.path());
    let log = log_of(dir.path());
    let text = std::fs::read_to_string(&log).unwrap();
    let first = text.lines().next().unwrap();
    std::fs::write(&log, format!("{first}\n")).unwrap();

    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(host.model().saves.is_empty(), "the mark is being saved");
    host.dispatch(Action::Quit);
    host.settle();
    let model = host.model();
    assert_eq!(host.quits, 0, "the app does not close over the lost mark");
    assert_eq!(model.quitting, Quitting::Stopped);
    assert!(model.status().contains("Unsaved marks are lost"));
    assert!(
        host.logged
            .iter()
            .any(|line| line.starts_with("could not record the mark of 1 unit"))
    );
}

/// The pull request's lookup: an answer for another branch is dropped, the branch's lands with
/// news and a capture that may move the base, and its merge is news too; a failure keeps what
/// was found, as stale.
#[test]
fn the_pull_request_follows_the_branch() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    git_in(&repo, &["checkout", "--quiet", "-b", "feat"]);
    host.update(Model::changed);
    host.settle();
    let association = host.model().pulls.association().cloned().unwrap();
    assert_eq!(association.branch, "feat");
    let pull_request = |state| review_core::github::BranchPullRequest {
        number: 12,
        url: "https://github.com/owner/repo/pull/12".to_owned(),
        state,
        base_branch: "main".to_owned(),
        base_repository: review_core::github::Repository {
            host: "github.com".to_owned(),
            owner: "owner".to_owned(),
            name: "repo".to_owned(),
        },
        head_branch: "feat".to_owned(),
        head_repository: None,
        author: None,
    };
    let looked = |looked: super::pulls::Looked| Completion {
        subject: Subject::Always(super::effects::Because::Live),
        outcome: Box::new(Outcome::PullRequest(Box::new(looked))),
    };
    let open = review_core::github::PullRequestState::Open;

    let other = review_core::BranchIdentity {
        branch: "other".to_owned(),
        remote: None,
        merge: None,
        push_remote: None,
        upstream: None,
        on_remotes: Vec::new(),
    };
    host.complete(looked(super::pulls::Looked::found(
        other,
        Some(pull_request(open)),
    )));
    assert_eq!(header(host.model()), "feat → origin/main", "dropped");

    let status = host.model().status().clone();
    host.complete(looked(super::pulls::Looked::found(
        association.clone(),
        Some(pull_request(open)),
    )));
    assert_eq!(host.model().status(), status);
    assert!(
        host.model().live.as_ref().unwrap().updating(),
        "a capture with the pull request follows"
    );
    host.settle();
    let model = host.model();
    assert_eq!(model.status(), "");
    assert!(!model.live.as_ref().unwrap().updating());
    // The checkout lacks the pull request's base, until the merge leaves it nothing to miss.
    assert_eq!(
        header(model),
        "#12 feat · PR base unavailable · using origin/main"
    );
    assert_eq!(
        model.title(),
        "repo · feat #12 · PR base unavailable · using origin/main"
    );
    // The window's title follows the pull request once the capture that used it shows.
    assert_eq!(
        host.titles.last().map(String::as_str),
        Some("repo · feat #12 · PR base unavailable · using origin/main")
    );

    host.complete(looked(super::pulls::Looked::failed(association.clone())));
    let state = host.model().live_state().unwrap();
    assert!(state.pull_request.unwrap().stale.is_some());
    assert_eq!(
        header(host.model()),
        "#12 feat · PR base unavailable · using origin/main",
        "kept"
    );

    host.complete(looked(super::pulls::Looked::found(
        association,
        Some(pull_request(review_core::github::PullRequestState::Merged)),
    )));
    host.settle();
    assert_eq!(header(host.model()), "#12 merged · feat → origin/main");
}

/// A capture that lands only after the notice of a write it overlapped still takes marks on
/// what it showed: the watch says so at the burst's first change, before it settles, and a
/// capture that lands while the burst is under way does not show, but a press on the one on
/// screen is queued, not refused.
#[test]
fn a_change_under_way_still_takes_marks_on_the_capture_it_overlapped() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    host.update(|model| model.show_file("a.rs"));
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::FirstHunk);
    let shown = host.model().shown;

    // A capture completes and shows; the notice of a write it overlapped arrives after it.
    std::fs::write(repo.join("a.rs"), two_hunks("uno", "2")).unwrap();
    host.update(Model::changed);
    let capture = host.run_newest_job();
    host.complete(capture);
    host.draw();
    assert_eq!(host.model().shown, shown + 1);
    host.dispatch(Action::FirstHunk);
    std::fs::write(repo.join("a.rs"), two_hunks("uno", "dos")).unwrap();
    host.update(Model::stirred);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(
        !host.model().status().starts_with("Not marked"),
        "{}",
        host.model().status()
    );
    assert!(!host.model().pending.is_empty(), "queued");

    // A capture taken while the burst is under way does not show either.
    host.update(|model| model.capture(false));
    host.settle();
    assert_eq!(host.model().shown, shown + 1, "nothing shows mid-burst");
    assert!(host.model().live.as_ref().unwrap().updating());

    // Once the burst settles, its capture shows and takes marks.
    host.update(Model::changed);
    host.settle();
    let model = host.model();
    assert_eq!(model.shown, shown + 2);
    assert!(!model.live.as_ref().unwrap().updating());
}

/// During continuous writes, a bounded checkpoint publishes its fully archived snapshot while
/// keeping `updating…` visible until the final quiet capture lands.
#[test]
fn a_checkpoint_shows_progress_mid_burst_while_keeping_updating() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    host.settle();
    let shown = host.model().shown;

    std::fs::write(repo.join("a.rs"), two_hunks("mid", "2")).unwrap();
    host.update(Model::stirred);
    host.pass_loading();
    assert!(host.model().live.as_ref().unwrap().updating());
    assert!(bar(host.model()).contains("updating…"));

    // A checkpoint runs and publishes while the burst is still active.
    host.update(Model::checkpoint);
    host.settle();
    assert_eq!(host.model().shown, shown + 1, "checkpoint shows mid-burst");
    assert!(diff_text_shown(host.model()).contains("mid"));
    assert!(
        host.model().live.as_ref().unwrap().updating(),
        "updating stays visible until quiet"
    );
    assert!(bar(host.model()).contains("updating…"));

    // Once the burst goes quiet, the final capture lands and clears updating.
    std::fs::write(repo.join("a.rs"), two_hunks("final", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    assert_eq!(host.model().shown, shown + 2);
    assert!(diff_text_shown(host.model()).contains("final"));
    assert!(!host.model().live.as_ref().unwrap().updating());
    assert!(!bar(host.model()).contains("updating…"));
}

/// A capture superseded while in flight skips derivation and hands off to its successor once
/// the working tree settles.
#[test]
fn a_superseded_capture_skips_derivation_and_starts_its_successor() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    host.settle();
    let shown = host.model().shown;

    // Start one capture, then supersede it with a settled change before its job runs.
    std::fs::write(repo.join("a.rs"), two_hunks("stale", "2")).unwrap();
    host.update(Model::changed);
    let stale_job = host.jobs.pop_back().expect("first capture job");

    std::fs::write(repo.join("a.rs"), two_hunks("fresh", "2")).unwrap();
    host.update(Model::changed);
    assert!(
        host.jobs.is_empty(),
        "successor waits until the in-flight capture finishes"
    );

    let completion = stale_job.run();
    assert!(matches!(
        &*completion.outcome,
        Outcome::Captured(Err(super::live::Missed::Superseded))
    ));
    host.complete(completion);
    assert!(
        !host.jobs.is_empty(),
        "successor capture starts immediately after superseded completion"
    );

    host.settle();
    assert_eq!(host.model().shown, shown + 1);
    assert!(diff_text_shown(host.model()).contains("fresh"));
    assert!(!host.model().live.as_ref().unwrap().updating());
}

/// A capture resolves its base with the pull request found for the branch it sees checked out,
/// whichever branch the lookups are about when it is taken, and the header shows the pull
/// request that capture used.
#[test]
fn a_capture_takes_the_pull_request_of_the_branch_it_sees() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    git_in(&repo, &["checkout", "--quiet", "-b", "feat"]);
    host.update(Model::changed);
    host.settle();
    let feat = host.model().pulls.association().cloned().unwrap();
    let pull_request = review_core::github::BranchPullRequest {
        number: 12,
        url: "https://github.com/owner/repo/pull/12".to_owned(),
        state: review_core::github::PullRequestState::Open,
        base_branch: "main".to_owned(),
        base_repository: review_core::github::Repository {
            host: "github.com".to_owned(),
            owner: "owner".to_owned(),
            name: "repo".to_owned(),
        },
        head_branch: "feat".to_owned(),
        head_repository: None,
        author: None,
    };
    host.complete(Completion {
        subject: Subject::Always(super::effects::Because::Live),
        outcome: Box::new(Outcome::PullRequest(Box::new(super::pulls::Looked::found(
            feat,
            Some(pull_request),
        )))),
    });
    host.settle();
    assert_eq!(
        header(host.model()),
        "#12 feat · PR base unavailable · using origin/main"
    );

    // Off to another branch, which has no pull request found, and back.
    git_in(&repo, &["checkout", "--quiet", "-b", "other"]);
    host.update(Model::changed);
    host.settle();
    assert_eq!(header(host.model()), "other → origin/main");
    git_in(&repo, &["checkout", "--quiet", "feat"]);
    host.update(Model::changed);
    let capture = host.run_newest_job();
    host.complete(capture);
    host.draw();
    let model = host.model();
    let subject = model.live_state().unwrap().subject.unwrap();
    assert_eq!(
        subject.pull_request.as_ref().map(|found| found.number),
        Some(12),
        "the first capture back on feat has its pull request"
    );
    assert_eq!(
        header(model),
        "#12 feat · PR base unavailable · using origin/main"
    );
}

/// A pull request found while a capture of its branch runs, which was taken without it, sends
/// a capture again, though nothing about the pull request is news by the time it shows.
#[test]
fn a_pull_request_found_during_a_capture_captures_again() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    git_in(&repo, &["checkout", "--quiet", "-b", "feat"]);
    // The switch's capture runs, given no pull request.
    host.update(Model::changed);
    let capture = host.run_newest_job();
    let feat = host.review.repo().branch_identity("feat").unwrap();
    let pull_request = review_core::github::BranchPullRequest {
        number: 12,
        url: "https://github.com/owner/repo/pull/12".to_owned(),
        state: review_core::github::PullRequestState::Open,
        base_branch: "main".to_owned(),
        base_repository: review_core::github::Repository {
            host: "github.com".to_owned(),
            owner: "owner".to_owned(),
            name: "repo".to_owned(),
        },
        head_branch: "feat".to_owned(),
        head_repository: None,
        author: None,
    };
    // A lookup answers for feat while the window still follows main.
    host.complete(Completion {
        subject: Subject::Always(super::effects::Because::Live),
        outcome: Box::new(Outcome::PullRequest(Box::new(super::pulls::Looked::found(
            feat,
            Some(pull_request),
        )))),
    });
    host.complete(capture);
    host.settle();
    assert_eq!(
        header(host.model()),
        "#12 feat · PR base unavailable · using origin/main"
    );
}

/// Where no lookup of the pull request can run, it runs again once the branch moves, or after
/// the longest wait, without `r`.
#[test]
fn an_unavailable_lookup_is_tried_again() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    git_in(&repo, &["checkout", "--quiet", "-b", "feat"]);
    host.update(Model::changed);
    host.settle();
    let feat = host.model().pulls.association().cloned().unwrap();
    let looked = |looked: super::pulls::Looked| Completion {
        subject: Subject::Always(super::effects::Because::Live),
        outcome: Box::new(Outcome::PullRequest(Box::new(looked))),
    };
    host.complete(looked(super::pulls::Looked::unavailable(feat)));
    let state = host.model().live_state().unwrap();
    assert!(state.lookup.is_some());
    assert!(!state.looking_up);

    // Not before its time.
    host.update(Model::look_up_pull_request);
    assert!(!host.model().live_state().unwrap().looking_up);
    // Once due, as after `gh auth login`.
    host.update(|model| model.pulls.make_due());
    host.update(Model::pull_request_due);
    assert!(host.model().live_state().unwrap().looking_up);
    host.settle();
    assert!(host.model().live_state().unwrap().lookup.is_some());

    // On another branch, at once.
    git_in(&repo, &["checkout", "--quiet", "-b", "other"]);
    host.update(Model::changed);
    let capture = host.run_newest_job();
    host.complete(capture);
    host.draw();
    let state = host.model().live_state().unwrap();
    assert!(state.looking_up);
    assert!(state.lookup.is_none());
}

/// The checkout is never trusted by default: the first tool asks, and the grant covers the
/// code the checkout holds after later edits, until it is revoked.
#[test]
fn trust_in_the_checkout_is_asked_for_and_lasts() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    assert_eq!(host.model().trust, Trust::Denied);

    host.dispatch(Action::ToggleTrust);
    assert_eq!(host.model().overlay, Some(Overlay::Trust));
    // A capture read while the question shows waits behind it, with the trust it read then,
    // which no longer counts once the grant is made.
    host.update(Model::changed);
    let capture = host.run_newest_job();
    host.complete(capture);
    assert!(host.model().live.as_ref().unwrap().has_waiting());
    host.present_current();
    host.dispatch(Action::TrustCheckout);
    assert!(host.model().trust.deciding());
    host.pass_loading();
    assert!(bar(host.model()).ends_with("checking trust"));
    host.settle();
    assert!(!host.model().live.as_ref().unwrap().has_waiting());
    let model = host.model();
    assert_eq!(model.overlay, None);
    assert_eq!(model.trust, Trust::Granted);
    assert!(bar(model).ends_with(" · trusted"), "{}", bar(model));

    std::fs::write(repo.join("a.rs"), two_hunks("uno", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    assert_eq!(host.model().trust, Trust::Granted, "it lasts");

    host.dispatch(Action::ToggleTrust);
    assert_eq!(
        host.model().running_work(),
        [Progress::Deciding { granting: false }]
    );
    host.settle();
    assert_eq!(host.model().trust, Trust::Denied);
    assert!(host.model().status().starts_with("Trust revoked"));
}

/// A decision on trust changes each display once: until it lasts, the bar and the overview keep
/// the trust it changes and the status line says nothing; then they say trust is checked until
/// the decision is recorded, and then the trust and the outcome it decided.
#[test]
fn a_decision_on_trust_changes_each_display_once() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = checkout_host(dir.path());
    let status_line = |host: &Host| {
        let model = host.model();
        crate::paint::bars::status_text(model, &crate::paint::Palette::of(model), Instant::now())
    };
    let overview_trust = |host: &Host| {
        let model = host.model();
        match crate::paint::overview::overview(model, &crate::paint::Palette::of(model)).about {
            crate::paint::overview::About::Commits { details, .. } => details
                .last()
                .map(|piece| piece.text.clone())
                .unwrap_or_default(),
            _ => String::new(),
        }
    };
    trust(&mut host);
    host.present_current();

    // Until the revocation lasts, what showed stays.
    host.dispatch(Action::ToggleTrust);
    assert!(host.model().trust.deciding());
    assert!(
        bar(host.model()).ends_with(" · trusted"),
        "{}",
        bar(host.model())
    );
    assert!(overview_trust(&host).starts_with("Trusted"));
    assert_eq!(status_line(&host), "");

    // Then each says it checks.
    host.pass_loading();
    assert!(bar(host.model()).ends_with(" · checking trust"));
    assert!(overview_trust(&host).starts_with("Checking whether"));
    assert_eq!(status_line(&host), "Revoking trust…");

    // The moment the decision is recorded, each shows the outcome.
    while let Some(job) = host.jobs.pop_front() {
        let completion = job.run();
        host.complete(completion);
    }
    assert_eq!(host.model().trust, Trust::Denied);
    assert!(bar(host.model()).ends_with(" · untrusted"));
    assert!(overview_trust(&host).starts_with("Untrusted"));
    assert!(status_line(&host).starts_with("Trust revoked"));
}

/// The status line's progress follows the messages and never covers one, be it a failure or
/// the refusal of a mark; while the app waits to quit, what it waits for shows in its place.
#[test]
fn the_status_line_progress_follows_the_message() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let status_line = |host: &Host| {
        let model = host.model();
        crate::paint::bars::status_text(model, &crate::paint::Palette::of(model), Instant::now())
    };
    host.dispatch(Action::Refresh);
    host.update(|model| model.refuse("Not marked: still loading"));
    assert_eq!(status_line(&host), "Not marked: still loading");
    host.pass_loading();
    assert_eq!(status_line(&host), "Not marked: still loading · Fetching…");
    host.update(|model| model.fail("Not saved"));
    assert_eq!(
        status_line(&host),
        "Not marked: still loading · Not saved · Fetching…"
    );
    host.settle();
    assert!(!status_line(&host).contains("Fetching…"));

    host.dispatch(Action::Refresh);
    host.pass_loading();
    host.present_current();
    host.dispatch(Action::Quit);
    assert!(!status_line(&host).contains("Fetching…"));
}

/// Loading states share one outstanding wake: a fetch queues one timer for its delay, a search
/// that starts later reuses it, and once it fires, one timer waits for the search's own
/// deadline, never a second one for a deadline a queued timer already serves.
#[test]
fn loading_states_share_one_wake() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let wakes = |host: &Host| {
        host.timers
            .iter()
            .filter(|timer| matches!(*timer.outcome, Outcome::Tick(super::sync::Tick::Loading(_))))
            .count()
    };
    host.dispatch(Action::Refresh);
    let fetch = host
        .loading_deadline()
        .expect("the fetch waits for its delay");
    assert_eq!(wakes(&host), 1);

    host.now += super::loading::DELAY / 3;
    let searched = host.now;
    host.dispatch(Action::FindFiles);
    assert_eq!(
        wakes(&host),
        1,
        "the fetch's wake comes first, and serves the search"
    );

    host.pass_loading_to(fetch);
    assert_eq!(wakes(&host), 1, "one wake for the search's deadline");
    assert_eq!(
        host.loading_deadline(),
        Some(searched + super::loading::DELAY)
    );
    host.pass_loading();
    assert_eq!(wakes(&host), 0);
}

/// What the files pane's counts say, as the files line draws them.
fn files_counts(model: &Model) -> String {
    let room = crate::paint::Room {
        budget: 200.0,
        cell: 1.0,
        gap: 1.0,
    };
    let [files, _] =
        crate::paint::files::progress_lines(model, &crate::paint::Palette::of(model), room);
    files.counts.text
}

/// A check of the review state that lasts changes the bar, the files pane's counts and its
/// header together: they say it checks from its delay on, and the verified review replaces all
/// of it with the next frame.
#[test]
fn a_lasting_check_of_the_review_state_shows_and_ends_as_one() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), false);
    show_opened(&mut host);
    assert!(host.model().checking().is_some());
    assert_eq!(files_counts(host.model()), "");
    assert_eq!(header(host.model()), "Last recorded revision");

    host.pass_loading();
    assert_eq!(files_counts(host.model()), "checking…");
    assert_eq!(
        header(host.model()),
        "Last recorded revision · checking review state"
    );
    assert!(bar(host.model()).contains("Checking review state"));

    verify_behind(&mut host);
    assert!(
        host.model().publishes(),
        "the verified review asks for a frame"
    );
    host.draw();
    assert!(
        host.model().checking().is_none(),
        "the verified review shows"
    );
    assert_ne!(files_counts(host.model()), "checking…");
    assert!(!bar(host.model()).contains("Checking review state"));
}

/// A verified review that came just before the check's delay passed, and waits for the next
/// frame, never has the check say it runs: the deadline finds the check over.
#[test]
fn a_check_that_ended_before_its_delay_never_says_it_checks() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), false);
    show_opened(&mut host);
    let deadline = host
        .loading_deadline()
        .expect("the check waits for its delay");
    verify_behind(&mut host);
    assert!(
        host.model().publishes(),
        "the verified review waits for a frame"
    );
    host.pass_loading_to(deadline);
    assert_ne!(files_counts(host.model()), "checking…");
    assert!(!bar(host.model()).contains("Checking review state"));
    host.draw();
    assert!(
        host.model().checking().is_none(),
        "the verified review shows"
    );
}

/// Hands the pending view's verification a failure, as its job would.
fn fail_verification(host: &mut Host) {
    let verified = run_until(host, |outcome| matches!(outcome, Outcome::Verified(..)));
    let Outcome::Verified(_, request) = *verified.outcome else {
        panic!("not the verification's outcome");
    };
    host.complete(Completion {
        subject: verified.subject,
        outcome: Box::new(Outcome::Verified(
            Err(super::pending::Unverified::Failed("broken".to_owned())),
            request,
        )),
    });
}

/// A check of the review state that fails before its delay passed says so with the next frame
/// and keeps the last recorded revision, whose counts say it was not checked; the deadline the
/// check asked for finds it over.
#[test]
fn a_quickly_failed_check_of_the_review_state_never_says_it_checks() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), false);
    show_opened(&mut host);
    fail_verification(&mut host);
    host.draw();
    assert!(host.model().status().starts_with("Not checked: "));
    assert_eq!(files_counts(host.model()), "not checked");

    host.pass_loading();
    assert_eq!(files_counts(host.model()), "not checked");
    assert_eq!(header(host.model()), "Last recorded revision");
    assert!(!bar(host.model()).contains("Checking"));
    assert!(!host.model().busy());
}

/// A check of the review state that fails after it said it checks stops saying so the moment
/// the failure comes, and the failure shows with the next frame, over the progress.
#[test]
fn a_failure_ends_the_check_it_said_it_ran() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), false);
    let status_line = |host: &Host| {
        let model = host.model();
        crate::paint::bars::status_text(model, &crate::paint::Palette::of(model), Instant::now())
    };
    show_opened(&mut host);
    host.pass_loading();
    assert_eq!(files_counts(host.model()), "checking…");
    assert_eq!(status_line(&host), "Checking…");

    fail_verification(&mut host);
    assert!(host.model().publishes(), "the failure asks for a frame");
    assert_ne!(files_counts(host.model()), "checking…");
    assert!(!bar(host.model()).contains("Checking"));
    host.draw();
    assert!(status_line(&host).starts_with("Not checked: "));
    assert_eq!(files_counts(host.model()), "not checked");
}

/// A lookup on a view the disk has moved past, as before the capture of an edit shows, is
/// refused before any language server is asked or started.
#[test]
fn a_lookup_on_a_view_the_disk_moved_past_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    trust(&mut host);
    buffer_on_a_name(&mut host);
    std::fs::write(repo.join("b.rs"), "fn b() {}\n").unwrap();

    host.present_current();
    host.dispatch(Action::GoToDefinition);
    host.settle();
    assert_eq!(host.model().status(), "The code on disk changed (r)");
    assert_eq!(host.model().parts().servers.len(), 0);
}

/// A revision older than the code on disk, as a review that does not follow the working tree
/// shows once `R` recorded a newer one, stops the language servers and refuses go to
/// definition, until `R` shows the newest; the grant stays.
#[cfg(target_os = "linux")]
#[test]
fn an_older_revision_stops_the_servers_and_refuses_lookups() {
    let dir = tempfile::tempdir().unwrap();
    let (review, repo) = worktree_review_of(
        dir.path(),
        &[("a.rs", &two_hunks("1", "2"))],
        &[("a.rs", &two_hunks("one", "two"))],
    );
    let mut host = Host::open_with(
        review,
        Settings {
            live: false,
            ..settings()
        },
    );
    trust(&mut host);
    let (_, process) = serve(&mut host, "rust-analyzer", dir.path());

    std::fs::write(repo.join("a.rs"), two_hunks("uno", "two")).unwrap();
    host.present_current();
    host.dispatch(Action::Refresh);
    host.settle();
    // The notice names the newer revision and its key, so the status does not.
    assert_eq!(host.model().status(), "");
    assert_eq!(host.model().parts().servers.len(), 0);
    assert!(stopped(process), "the server runs for an older revision");
    assert_eq!(host.model().trust, Trust::Granted);

    buffer_on_a_name(&mut host);
    host.present_current();
    host.dispatch(Action::GoToDefinition);
    assert_eq!(host.model().status(), "Needs the newer revision (R)");
    assert!(host.model().looking_up.is_none(), "a lookup runs");

    // The bottom bar names the revision that shows now, so the status says nothing.
    host.present_current();
    host.dispatch(Action::Refresh);
    host.settle();
    assert_eq!(host.model().status(), "");
    buffer_on_a_name(&mut host);
    host.present_current();
    host.dispatch(Action::GoToDefinition);
    assert!(
        host.model().looking_up.is_some(),
        "{}",
        host.model().status()
    );
}

/// A checkout replaced by another clone stops the language servers in the capture that finds
/// it, no grant applies to the new clone's code, and go to definition says to reopen the review.
#[cfg(target_os = "linux")]
#[test]
fn a_replaced_clone_stops_the_servers() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    trust(&mut host);
    let (_, process) = serve(&mut host, "rust-analyzer", dir.path());

    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "again"]);
    host.update(Model::changed);
    let captured = host.run_newest_job();
    assert_eq!(host.model().parts().servers.len(), 0);
    assert!(stopped(process), "the server runs in another clone");
    host.complete(captured);
    assert_eq!(host.model().replaced(), Some(Replaced::Clone));
    assert_eq!(host.model().trust, Trust::Denied);

    buffer_on_a_name(&mut host);
    host.present_current();
    host.dispatch(Action::GoToDefinition);
    assert!(
        host.model()
            .status()
            .starts_with("The checkout was replaced"),
        "{}",
        host.model().status()
    );
    assert!(host.model().looking_up.is_none(), "a lookup runs");
}

/// A mark made after another clone took the checkout's place, before any capture or wake of
/// the guard saw it, stops the language servers for good and ends the review, saying the mark
/// was lost.
#[cfg(target_os = "linux")]
#[test]
fn a_mark_on_a_replaced_clone_stops_the_servers_and_the_review() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    trust(&mut host);
    let (_, process) = serve(&mut host, "rust-analyzer", dir.path());

    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "again"]);
    host.dispatch(Action::FocusDiff);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(!host.model().pending.is_empty(), "the mark shows at once");
    let marked = host.run_newest_job();
    assert_eq!(host.model().parts().servers.len(), 0);
    assert!(stopped(process), "the server runs in another clone");
    host.complete(marked);
    let model = host.model();
    assert_eq!(model.replaced(), Some(Replaced::Clone));
    assert!(
        model.pending.is_empty() && model.saves.is_empty(),
        "the lost mark no longer shows as reviewed"
    );
    assert!(
        model.status().starts_with("The checkout was replaced")
            && model.status().contains("Unsaved marks are lost"),
        "{}",
        model.status()
    );
}

/// A verification that found another clone in the checkout's place ends the review even when
/// it lands after the review showed, as its worker closed the language servers for good.
#[test]
fn a_superseded_verification_that_found_the_clone_replaced_ends_the_review() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = checkout_host(dir.path());
    let replaced = Err(super::pending::Unverified::Replaced(Replaced::Clone));
    host.update(|model| model.verified(replaced, 0));
    assert_eq!(host.model().replaced(), Some(Replaced::Clone));
}

/// `src/main.rs` of [`rust_checkout_host`]'s crate, calling `function` of `src/util.rs` at the
/// same place whatever its name.
fn calling(function: &str) -> String {
    formatdoc! {"
        mod util;

        fn main() {{
            let _ = util::{function}();
        }}
    "}
}

/// The window over the review of a checkout under `dir` of a Rust crate whose `src/util.rs`
/// defines `helper` on its first line and `other` on its fifth, and whose `src/main.rs` calls
/// `helper`, uncommitted; returns it with the working tree.
fn rust_checkout_host(dir: &Path) -> (Host, std::path::PathBuf) {
    let repo = dir.join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    // A workspace of its own, which the project's around `target/` does not claim, whose build
    // output git ignores, as in any Rust checkout.
    std::fs::write(
        repo.join("Cargo.toml"),
        indoc! {r#"
            [package]
            name = "probe"
            version = "0.1.0"
            edition = "2024"

            [workspace]
        "#},
    )
    .unwrap();
    std::fs::write(
        repo.join(".gitignore"),
        indoc! {"
            /target
            /Cargo.lock
        "},
    )
    .unwrap();
    std::fs::write(
        repo.join("src/util.rs"),
        indoc! {"
            pub fn helper() -> u32 {
                7
            }

            pub fn other() -> u32 {
                8
            }
        "},
    )
    .unwrap();
    std::fs::write(
        repo.join("src/main.rs"),
        indoc! {"
            mod util;

            fn main() {}
        "},
    )
    .unwrap();
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "base"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    std::fs::write(repo.join("src/main.rs"), calling("helper")).unwrap();
    let loaded = crate::launch::open_checkout(
        &dir.join("data"),
        review_core::Repo::discover(&repo).unwrap(),
    )
    .unwrap();
    (Host::open_loaded(loaded, settings()), repo)
}

/// Opens `src/main.rs` of [`rust_checkout_host`]'s crate in the buffer with the cursor on the
/// function it calls.
fn buffer_on_the_call(host: &mut Host) {
    host.update(|model| model.show_file("src/main.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::FirstHunk);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    host.update(|model| model.set_buffer_cursor(3, "    let _ = util::".len()));
    assert_eq!(host.model().mode, Mode::Buffer);
}

/// Go to definition runs a language server in the checkout and follows a call into another
/// file; after an edit moves the call to another function, the same server answers about the
/// edited text; skipped where rust-analyzer is not installed.
#[test]
fn go_to_definition_runs_in_the_checkout() {
    if !crate::lsp::rust_analyzer_installed() {
        eprintln!("skipped: rust-analyzer is not installed");
        return;
    }
    let dir = crate::lsp::scratch_dir();
    let (mut host, repo) = rust_checkout_host(dir.path());
    trust(&mut host);
    let look_up = |host: &mut Host, row: usize| {
        buffer_on_the_call(host);
        host.present_current();
        host.dispatch(Action::GoToDefinition);
        host.settle();
        let model = host.model();
        let buffer = model.buffer.as_ref().unwrap();
        assert_eq!(buffer.title(), "src/util.rs", "{}", model.status());
        assert_eq!(buffer.cursor.row, row, "{}", model.status());
    };
    look_up(&mut host, 0);

    // The call names `other` now, and a capture shows it.
    std::fs::write(repo.join("src/main.rs"), calling("other")).unwrap();
    host.update(Model::changed);
    host.settle();
    host.dispatch(Action::ToggleBuffer);
    look_up(&mut host, 4);
    assert_eq!(host.model().parts().servers.len(), 1, "the server was kept");
    host.model().parts().servers.close();
}

/// Puts [`crate::lsp::FAKE_SERVER`] in the window's servers as the language server for Rust in
/// `root`, with its records and cues in `markers`, answering with line `line` of the file
/// `target` once `markers` holds `go`.
#[cfg(target_os = "linux")]
fn cued_server(host: &mut Host, root: &Path, target: &Path, line: usize, markers: &Path) {
    std::fs::write(
        markers.join("answer"),
        format!("{} {line}", target.display()),
    )
    .unwrap();
    let args = [
        "-c",
        crate::lsp::FAKE_SERVER,
        "fake-server",
        markers.to_str().unwrap(),
    ];
    let server = crate::lsp::LanguageServer::stand_in("sh", &args, root).unwrap();
    drop(host.model().parts().servers.insert("rust-analyzer", server));
}

/// Waits until `path` exists, [`pool::PATIENCE`] at most.
#[cfg(target_os = "linux")]
fn wait_for(path: &Path) {
    let waited = Instant::now();
    while !path.exists() {
        assert!(
            waited.elapsed() < pool::PATIENCE,
            "{} never appears",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// An answer that arrives once the code on disk moved past what shows is dropped, though that
/// code showed when the lookup began: the server answers only once a new file landed.
#[cfg(target_os = "linux")]
#[test]
fn an_answer_is_dropped_once_the_disk_moves() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    let markers = dir.path().join("markers");
    std::fs::create_dir(&markers).unwrap();
    trust(&mut host);
    buffer_on_a_name(&mut host);
    let target = repo.canonicalize().unwrap().join("a.rs");
    cued_server(&mut host, &repo, &target, 2, &markers);

    // With the disk as it shows, the answer lands.
    let asked_at = host.model().buffer.as_ref().unwrap().cursor;
    std::fs::write(markers.join("go"), "").unwrap();
    host.present_current();
    host.dispatch(Action::GoToDefinition);
    host.settle();
    assert_eq!(host.model().buffer.as_ref().unwrap().cursor.row, 2);
    std::fs::remove_file(markers.join("go")).unwrap();
    std::fs::remove_file(markers.join("asked")).unwrap();
    host.update(|model| model.set_buffer_cursor(asked_at.row, asked_at.col));

    // A file lands while the server works on the question.
    host.present_current();
    host.dispatch(Action::GoToDefinition);
    let lookup = host.jobs.pop_back().expect("the lookup waits");
    let running = std::thread::spawn(move || lookup.run());
    wait_for(&markers.join("asked"));
    std::fs::write(repo.join("b.rs"), "fn b() {}\n").unwrap();
    std::fs::write(markers.join("go"), "").unwrap();
    let answered = running.join().unwrap();
    assert!(
        matches!(
            &*answered.outcome,
            Outcome::Definition(Err(super::buffer::Unanswered::Moved))
        ),
        "the answer stands"
    );
    host.complete(answered);
    assert!(
        host.model().status().contains("code on disk changed"),
        "{}",
        host.model().status()
    );
}

/// A definition in a file whose text on disk is not the snapshot's, as a file git keeps at its
/// staged version under a filter driver, is refused, though the tree on disk is the
/// snapshot's.
#[cfg(target_os = "linux")]
#[test]
fn a_definition_in_a_file_unlike_the_snapshot_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (review, repo) = worktree_review_of(
        dir.path(),
        &[
            ("a.rs", &two_hunks("1", "2")),
            (".gitattributes", "util.rs filter=crypt\n"),
            ("util.rs", "fn helper() {}\n"),
        ],
        &[
            ("a.rs", &two_hunks("one", "two")),
            (
                "util.rs",
                indoc! {"
                    // edited, and kept at its staged version
                    fn helper() {}
                "},
            ),
        ],
    );
    let mut host = Host::open(review);
    let markers = dir.path().join("markers");
    std::fs::create_dir(&markers).unwrap();
    std::fs::write(markers.join("go"), "").unwrap();
    trust(&mut host);
    buffer_on_a_name(&mut host);
    let target = repo.canonicalize().unwrap().join("util.rs");
    cued_server(&mut host, &repo, &target, 0, &markers);

    host.present_current();
    host.dispatch(Action::GoToDefinition);
    host.settle();
    let model = host.model();
    assert_eq!(
        model.status(),
        "No definition: util.rs on disk is not what shows"
    );
    assert_eq!(model.buffer.as_ref().unwrap().title(), "a.rs");
}

/// Go to definition works in a sparse partial clone whose working tree is compared with a fixed
/// ref, without the remote: the review on screen has the file the clone lacks, and the review of
/// the checkout, which holds the trust, never captured it.
#[cfg(target_os = "linux")]
#[test]
fn a_definition_opens_in_a_partial_clone_without_its_remote() {
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("origin");
    std::fs::create_dir_all(origin.join("docs")).unwrap();
    git_in(&origin, &["init", "--quiet", "--initial-branch=main"]);
    git_in(&origin, &["config", "uploadpack.allowFilter", "true"]);
    std::fs::write(origin.join("a.rs"), two_hunks("1", "2")).unwrap();
    std::fs::write(origin.join("docs/left_out.md"), "# Not checked out").unwrap();
    git_in(&origin, &["add", "--all"]);
    git_in(&origin, &["commit", "--quiet", "-m", "base"]);
    let url = format!("file://{}", origin.display());
    let clone = ["clone", "--quiet", "--sparse", "--filter=blob:none"];
    git_in(dir.path(), &[&clone[..], &[&url, "repo"]].concat());
    let repo = dir.path().join("repo");
    std::fs::write(repo.join("a.rs"), two_hunks("one", "two")).unwrap();
    let review = Review::open(
        &dir.path().join("data"),
        review_core::Repo::discover(&repo).unwrap(),
        review_core::ReviewTarget::Worktree {
            base: "HEAD".to_owned(),
        },
    )
    .unwrap();
    review.refresh().unwrap();
    std::fs::remove_dir_all(&origin).unwrap();

    let mut host = Host::open(review);
    let markers = dir.path().join("markers");
    std::fs::create_dir(&markers).unwrap();
    std::fs::write(markers.join("go"), "").unwrap();
    trust(&mut host);
    buffer_on_a_name(&mut host);
    let target = repo.canonicalize().unwrap().join("a.rs");
    cued_server(&mut host, &repo, &target, 2, &markers);

    host.present_current();
    host.dispatch(Action::GoToDefinition);
    host.settle();
    let model = host.model();
    assert_eq!(
        model.buffer.as_ref().unwrap().cursor.row,
        2,
        "{}",
        model.status()
    );
}

/// A definition outside the checkout, as in the standard library, opens as read from disk, as
/// the snapshot cannot hold it.
#[cfg(target_os = "linux")]
#[test]
fn a_definition_outside_the_checkout_opens_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    let markers = dir.path().join("markers");
    std::fs::create_dir(&markers).unwrap();
    std::fs::write(markers.join("go"), "").unwrap();
    let outside = dir.path().canonicalize().unwrap().join("library.rs");
    std::fs::write(&outside, "pub fn library() {}\n").unwrap();
    trust(&mut host);
    buffer_on_a_name(&mut host);
    cued_server(&mut host, &repo, &outside, 0, &markers);

    host.present_current();
    host.dispatch(Action::GoToDefinition);
    host.settle();
    let model = host.model();
    let path = outside.display().to_string();
    assert_eq!(model.buffer.as_ref().unwrap().title(), path);
    assert_eq!(model.buffer.as_ref().unwrap().cursor.row, 0);
}

/// An untrusted lookup asks for trust only once the disk is found to hold what shows: on a
/// view the disk moved past, it says why it cannot run and asks nothing.
#[test]
fn an_untrusted_lookup_asks_for_trust_only_for_code_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    buffer_on_a_name(&mut host);
    std::fs::write(repo.join("b.rs"), "fn b() {}\n").unwrap();
    host.present_current();
    host.dispatch(Action::GoToDefinition);
    assert_eq!(host.model().overlay, None);
    host.settle();
    let model = host.model();
    assert_eq!(model.overlay, None);
    assert_eq!(model.trust, Trust::Denied);
    assert!(
        model.status().contains("code on disk changed"),
        "{}",
        model.status()
    );

    std::fs::remove_file(repo.join("b.rs")).unwrap();
    host.present_current();
    host.dispatch(Action::GoToDefinition);
    host.settle();
    assert_eq!(host.model().overlay, Some(Overlay::Trust));
}

/// An untrusted lookup on a file whose text on disk is not what shows, as one git keeps at its
/// staged version under a filter driver while the tree on disk is the snapshot's, is refused
/// before the trust question, which would grant trust for a lookup that cannot run.
#[test]
fn an_untrusted_lookup_on_a_file_unlike_on_disk_asks_for_no_trust() {
    let dir = tempfile::tempdir().unwrap();
    let (review, _repo) = worktree_review_of(
        dir.path(),
        &[
            ("a.rs", &two_hunks("1", "2")),
            (".gitattributes", "util.rs filter=crypt\n"),
            ("util.rs", "fn helper() {}\n"),
        ],
        &[
            ("a.rs", &two_hunks("one", "two")),
            (
                "util.rs",
                indoc! {"
                    // edited, and kept at its staged version
                    fn helper() {}
                "},
            ),
        ],
    );
    let mut host = Host::open(review);
    // `util.rs`, which the snapshot holds unchanged, opens as a buffer of its text there.
    let shown = host.model().shown;
    host.complete(Completion {
        subject: Subject::Shown(shown),
        outcome: Box::new(Outcome::Unchanged(Unchanged {
            // An id no open handed out.
            buffer: 1000,
            path: "util.rs".to_owned(),
            line: 0,
            column: 3,
            text: Some(rows::FullText::new("fn helper() {}\n")),
            syntax: None,
        })),
    });
    assert_eq!(host.model().buffer.as_ref().unwrap().title(), "util.rs");

    host.present_current();
    host.dispatch(Action::GoToDefinition);
    host.settle();
    let model = host.model();
    assert_eq!(model.overlay, None, "the trust question opened");
    assert_eq!(
        model.status(),
        "No definition: util.rs on disk is not what shows"
    );
}

/// The trust question an untrusted lookup asks once the disk is found to hold what shows
/// opens only if no other key came meanwhile: Help opened and closed while the disk is
/// checked cancels it.
#[test]
fn a_key_while_the_disk_is_checked_cancels_the_trust_question() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    buffer_on_a_name(&mut host);
    host.dispatch(Action::GoToDefinition);
    host.dispatch(Action::ToggleHelp);
    host.present_current();
    host.dispatch(Action::CloseOverlay);
    let status = host.model().status().clone();

    host.settle();
    assert_eq!(host.model().overlay, None, "the trust question opened");
    assert_eq!(
        host.model().status(),
        status,
        "the cancelled check said something"
    );
    assert!(host.model().looking_up.is_none());
}

/// A lookup queued before the review ends in the window starts no language server, though it
/// reaches the servers only after: neither once a capture found the review's log replaced,
/// which closes their set before its outcome lands, nor once the app quits.
#[test]
fn a_lookup_queued_before_the_review_ends_starts_no_server() {
    let queued = |host: &mut Host| {
        trust(host);
        buffer_on_a_name(host);
        host.present_current();
        host.dispatch(Action::GoToDefinition);
        host.jobs.pop_back().expect("the lookup waits")
    };
    let refused = |answered: &Completion| {
        matches!(
            &*answered.outcome,
            Outcome::Definition(Err(super::buffer::Unanswered::Stale))
        )
    };

    // Another log, shorter than the one a mark grew, which the capture finds; the grant lives
    // in the checkout's log.
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    host.present_current();
    host.dispatch(Action::NextHunk);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    let lookup = queued(&mut host);
    let log = host.review.dir().root().join("events.jsonl");
    let text = std::fs::read_to_string(&log).unwrap();
    let first = text.lines().next().unwrap();
    std::fs::write(&log, format!("{first}\n")).unwrap();
    host.update(|model| model.capture(false));
    let captured = host.run_newest_job();
    assert!(matches!(
        &*captured.outcome,
        Outcome::Captured(Err(super::live::Missed::Replaced(Replaced::Log)))
    ));
    let answered = lookup.run();
    assert!(refused(&answered), "the lookup ran on");
    assert_eq!(host.model().parts().servers.len(), 0);

    // The quit, before the job that stops the engine runs.
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    let lookup = queued(&mut host);
    host.dispatch(Action::Quit);
    while host.model().quitting != Quitting::Closing {
        let saved = host.run_job();
        host.complete(saved);
    }
    let answered = lookup.run();
    assert!(refused(&answered), "the lookup ran on");
    host.settle();
    assert_eq!(host.quits, 1);
}

/// Wakes the watch on the grant, as its time comes, which queues its reading.
#[cfg(target_os = "linux")]
fn wake_guard(host: &mut Host) {
    let position = host
        .clocks
        .iter()
        .position(|clock| matches!(*clock.outcome, Outcome::Tick(super::sync::Tick::Guard)))
        .expect("the watch on the grant is due");
    let tick = host.clocks.remove(position);
    host.complete(tick);
}

/// Wakes the watch on the grant, as its time comes, and lands the reading it starts.
#[cfg(target_os = "linux")]
fn fire_guard(host: &mut Host) {
    wake_guard(host);
    host.settle();
}

/// Stands a process in for rust-analyzer, as a lookup would start it, held by nothing;
/// returns its process.
#[cfg(target_os = "linux")]
fn looked_up(host: &mut Host, root: &Path) -> u32 {
    let (_, process) = serve(host, "rust-analyzer", root);
    process
}

/// A revocation in another window stops this window's language servers within the watch's
/// period, though no capture shows to read the grant again: the window follows nothing and an
/// overlay is open.
#[cfg(target_os = "linux")]
#[test]
fn a_revocation_elsewhere_stops_the_servers_whatever_shows() {
    let dir = tempfile::tempdir().unwrap();
    let (review, _repo) = worktree_review_of(
        dir.path(),
        &[("a.rs", &two_hunks("1", "2"))],
        &[("a.rs", &two_hunks("one", "two"))],
    );
    let mut host = Host::open_with(
        review,
        Settings {
            live: false,
            ..settings()
        },
    );
    trust(&mut host);
    let process = looked_up(&mut host, dir.path());
    host.dispatch(Action::ToggleHelp);
    assert_eq!(host.model().overlay, Some(Overlay::Help));

    checkout_review(&host).set_trusted(false).unwrap();
    fire_guard(&mut host);
    assert_eq!(host.model().parts().servers.len(), 0);
    assert!(stopped(process), "the server still runs");
    assert_eq!(host.model().trust, Trust::Denied);
    assert!(
        host.model().status().starts_with("Trust no longer applies"),
        "{}",
        host.model().status()
    );
    assert!(
        host.clocks
            .iter()
            .any(|clock| matches!(*clock.outcome, Outcome::Tick(super::sync::Tick::Guard))),
        "the watch ended"
    );
}

/// The watch on the grant wakes every period from the review's opening, reading nothing while
/// no server runs, so a server that starts long after, as for a lookup slow to reach its
/// launch, is still watched: another window's revocation stops it at the next wake.
#[cfg(target_os = "linux")]
#[test]
fn the_watch_on_the_grant_wakes_whatever_ran_before() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    trust(&mut host);

    // Two wakes without a server read nothing, so the window does not learn of another
    // window's revocation, which that window takes back.
    checkout_review(&host).set_trusted(false).unwrap();
    fire_guard(&mut host);
    fire_guard(&mut host);
    assert_eq!(host.model().trust, Trust::Granted, "a wake read the grant");
    checkout_review(&host).set_trusted(true).unwrap();

    // A lookup's server is admitted while the grant applies, then the grant goes.
    let mut process = None;
    let launch = || {
        let launched = crate::lsp::LanguageServer::stand_in("cat", &[], dir.path());
        process = launched
            .as_ref()
            .ok()
            .map(|launched| launched.server.process_id());
        launched.map_err(|err| err.to_string())
    };
    let parts = host.model().parts();
    let read = || super::trust::trust_of(parts.checkout.as_ref());
    let admitted = parts
        .servers
        .admit(host.model().epoch(), "rust-analyzer", read, launch);
    assert!(admitted.is_ok(), "{:?}", admitted.err());
    checkout_review(&host).set_trusted(false).unwrap();

    fire_guard(&mut host);
    assert!(stopped(process.unwrap()), "the server still runs");
    assert_eq!(host.model().trust, Trust::Denied);
}

/// Trust found denied while a decision is under way, here by the watch on the grant after
/// another window revoked it, stops the servers but leaves trust being checked: only the
/// decision's outcome ends it, so no other decision starts meanwhile.
#[cfg(target_os = "linux")]
#[test]
fn a_denial_found_while_trust_is_decided_leaves_it_checking() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    trust(&mut host);
    let process = looked_up(&mut host, dir.path());
    host.dispatch(Action::ToggleTrust);
    checkout_review(&host).set_trusted(false).unwrap();

    // The watch reads the grant before the revocation's own jobs run.
    wake_guard(&mut host);
    let guarded = host.run_newest_job();
    assert!(matches!(&*guarded.outcome, Outcome::Guarded(_)));
    host.complete(guarded);
    assert!(stopped(process), "the server still runs");
    assert!(host.model().trust.deciding());
    host.dispatch(Action::ToggleTrust);
    assert_eq!(host.model().overlay, None, "another decision began");

    host.settle();
    assert_eq!(host.model().trust, Trust::Denied);
}

/// A revocation stops the language servers at once, in a job of its own, while its record
/// waits in the save queue behind a mark being saved.
#[cfg(target_os = "linux")]
#[test]
fn a_revocation_stops_the_servers_before_it_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = live_host(dir.path());
    trust(&mut host);
    let process = looked_up(&mut host, dir.path());
    host.dispatch(Action::NextHunk);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.dispatch(Action::ToggleTrust);
    let recording = |host: &Host| {
        host.model()
            .saves
            .iter()
            .any(|save| matches!(save, super::marks::Save::Trust(_)))
    };

    // Only the revocation's own job is queued, not its record.
    assert!(!recording(&host), "the record waits in the save queue");
    let revoked = host.run_newest_job();
    assert!(matches!(&*revoked.outcome, Outcome::Revoked));
    assert!(stopped(process), "the server still runs");
    assert!(
        checkout_review(&host).trusted().unwrap(),
        "the revocation was recorded"
    );

    // Once it took effect, its record joins the save queue, behind the mark.
    host.complete(revoked);
    assert!(recording(&host), "the record is not queued");
    assert!(host.model().trust.deciding());
    host.settle();
    assert_eq!(host.model().trust, Trust::Denied);
    assert!(!checkout_review(&host).trusted().unwrap());
}

/// While git is busy in the checkout, no capture shows, and the watch on the grant still stops
/// the language servers once another window revoked it.
#[cfg(target_os = "linux")]
#[test]
fn a_revocation_elsewhere_stops_the_servers_while_git_is_busy() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    trust(&mut host);
    let process = looked_up(&mut host, dir.path());

    std::fs::write(repo.join(".git/index.lock"), "").unwrap();
    host.review.set_trusted(false).unwrap();
    host.update(Model::changed);
    host.settle();
    assert!(host.model().live_state().unwrap().busy.is_some());
    assert!(!stopped(process), "the busy capture read the grant");

    fire_guard(&mut host);
    assert!(stopped(process), "the server still runs");
    assert_eq!(host.model().trust, Trust::Denied);
}

/// The checkout of a review of the working tree replaced by another clone stops its language
/// servers at the watch's next reading, through the checkout's review bound as the window
/// opened, though the review's own key names no clone.
#[cfg(target_os = "linux")]
#[test]
fn a_replaced_clone_stops_the_servers_of_a_working_tree_review() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    trust(&mut host);
    let process = looked_up(&mut host, dir.path());

    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "again"]);
    fire_guard(&mut host);
    assert_eq!(host.model().parts().servers.len(), 0);
    assert!(stopped(process), "the server runs in another clone");
    assert_eq!(host.model().trust, Trust::Denied);
}

/// A review of a range that learns of a newer revision reads no trust, as it has no checkout.
#[test]
fn a_range_with_a_newer_revision_reads_no_trust() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    prepare(
        &DemoPaths::under(dir.path()),
        &fixture_dir(),
        DemoRequest::UpTo(review_core::RevisionNumber::new(2).unwrap()),
    )
    .unwrap();
    host.dispatch(Action::Refresh);
    let refreshed = host.run_newest_job();
    host.complete(refreshed);
    assert_eq!(
        host.model()
            .snapshot
            .as_ref()
            .unwrap()
            .newer()
            .map(review_core::RevisionNumber::get),
        Some(2)
    );
    assert_eq!(host.model().trust, Trust::Denied, "trust is read");
    assert!(host.jobs.is_empty(), "a job runs");
}

/// A capture that waits behind an overlay never shows once the watch saw a change after it:
/// the view stays, as updating, until the capture of that change lands.
#[test]
fn a_waiting_capture_older_than_a_change_never_shows() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    let shown = host.model().shown;
    host.dispatch(Action::ToggleHelp);
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    let capture = host.run_newest_job();
    host.complete(capture);
    assert!(host.model().live.as_ref().unwrap().has_waiting());

    std::fs::write(repo.join("a.rs"), two_hunks("one", "two")).unwrap();
    host.update(Model::changed);
    host.present_current();
    host.dispatch(Action::CloseOverlay);
    host.draw();
    let model = host.model();
    assert_eq!(
        model.shown, shown,
        "the waiting capture is older than the change"
    );
    assert!(model.live.as_ref().unwrap().updating());

    host.settle();
    let model = host.model();
    assert_eq!(model.shown, shown + 1);
    assert!(!model.live.as_ref().unwrap().updating());
    assert_eq!(
        model.totals(),
        (0, 2),
        "the newest capture shows, with both hunks"
    );
}

/// The position in the visible tree of the folder at `path`.
fn folder_at(model: &Model, path: &str) -> usize {
    model
        .visible_tree()
        .iter()
        .position(|&index| {
            let node = &model.tree[index];
            node.kind == NodeKind::Directory && node.path == path
        })
        .expect("the demo has the folder")
}

/// The files of the folder at `path`, in tree order.
fn files_under(model: &Model, path: &str) -> Vec<String> {
    model
        .tree
        .iter()
        .filter(|node| node.kind == NodeKind::File && review_core::tree::is_under(&node.path, path))
        .map(|node| node.path.clone())
        .collect()
}

/// A folder shows its files in tree order under their paths.
/// Returning to a file restores the reviewer's place.
#[test]
fn a_folder_under_the_cursor_shows_its_files_diffs() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    let engine = "src/engine.rs";
    host.update(|model| model.show_file(engine));
    lay_out(&mut host);
    let top = host.model().diff_scroll.offset();
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));

    // The folder's diff: a section per file in tree order, under a header row each, with no
    // file shown in place of it.
    let expected = files_under(host.model(), "src");
    assert!(expected.len() > 1, "src has several files");
    let model = host.model();
    assert_eq!(model.folder(), Some("src"));
    assert_eq!(model.shown_file(), None);
    let sections: Vec<&str> = model
        .rows
        .files
        .iter()
        .map(|section| section.path.as_str())
        .collect();
    assert_eq!(sections, expected);
    let headers = model
        .rows
        .all_rows()
        .iter()
        .filter(|row| row.kind() == rows::RowKind::FileHeader)
        .count();
    assert_eq!(headers, expected.len());
    assert_eq!(model.rows.presentation.view, crate::config::DiffView::Hunks);

    // Another folder shows its own files.
    let docs = folder_at(host.model(), "docs");
    host.update(|model| model.tree_move_to(docs));
    assert_eq!(host.model().folder(), Some("docs"));
    assert_eq!(
        host.model().rows.files[0].path,
        files_under(host.model(), "docs")[0]
    );

    // The engine again, where it was left.
    host.update(|model| model.show_file(engine));
    let model = host.model();
    assert_eq!(model.folder(), None);
    assert_eq!(model.shown_file(), Some(engine));
    assert_eq!(model.rows.files.len(), 1);
    assert!((model.diff_scroll.offset() - top).abs() < f64::EPSILON);
}

/// A one-file folder and its file show exactly the same rows after a fold and a gap expansion.
#[test]
fn a_files_rows_are_the_same_under_its_folder() {
    use crate::config::DiffView;
    use crate::rows::RowKind;

    let dir = tempfile::tempdir().unwrap();
    let path = "src/b.txt";
    let before = numbered_lines(47, &[], "0");
    let after = numbered_lines(47, &[2, 9, 37, 44], "1");
    let review = review_of(dir.path(), &[(path, &before)], &[(path, &after)]);

    for view in [DiffView::File, DiffView::Hunks] {
        let mut settings = settings();
        settings.appearance.applied.view = view;
        let mut host = Host::open_with(review.clone(), settings);
        let parent = folder_at(host.model(), "src");
        host.update(|model| model.tree_move_to(parent));
        lay_out(&mut host);
        host.settle();
        assert_eq!(host.model().folder(), Some("src"));
        assert_eq!(host.model().rows.presentation.view, view);

        host.dispatch(Action::SwitchPane);
        select_shown(&mut host, 0);
        host.dispatch(Action::ToggleFold);
        let model = host.model();
        assert_eq!(model.rows.hunks.len(), 4, "folded hunks keep their stops");
        let header = model.hunk_start().unwrap();
        assert!(model.rows.row(header).unwrap().note().unwrap().folded);
        if view == DiffView::Hunks {
            let rows = &model.rows.all_rows();
            let gap = rows
                .iter()
                .position(|row| row.kind() == RowKind::Gap)
                .unwrap();
            let before = rows.len();
            host.update(|model| model.open_gap(gap));
            assert!(host.model().rows.row_count() > before);
        }
        let folder = Arc::clone(&host.model().rows);
        host.update(|model| model.show_file(path));
        host.settle();
        assert_eq!(host.model().shown_file(), Some(path));
        assert_eq!(host.model().rows.all_rows(), folder.all_rows(), "{view:?}");
    }
}

/// The window over a working-tree review of `files`, each changed near its top and its
/// bottom, with the diff of the folder `src` focused and laid out; returns it with the working
/// tree.
fn folder_host(dir: &Path, files: &[&str]) -> (Host, std::path::PathBuf) {
    let (before, after) = (two_hunks("1", "2"), two_hunks("one", "two"));
    let base: Vec<(&str, &str)> = files.iter().map(|&path| (path, before.as_str())).collect();
    let worktree: Vec<(&str, &str)> = files.iter().map(|&path| (path, after.as_str())).collect();
    let (review, repo) = worktree_review_of(dir, &base, &worktree);
    let mut host = Host::open_with(review, hunks_apart());
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));
    lay_out(&mut host);
    host.dispatch(Action::SwitchPane);
    lay_out(&mut host);
    (host, repo)
}

/// A folder diff with a match just below a.rs's change and well above b.rs's first change.
fn folder_match_host(dir: &Path) -> (Host, std::path::PathBuf) {
    folder_match_host_with_context(dir, 40)
}

pub(super) fn folder_match_layout(dir: &Path, layout: crate::config::DiffLayout) -> Arc<Layout> {
    let dir = tempfile::tempdir_in(dir).unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    if host.model().rows.presentation.layout != layout {
        host.dispatch(Action::ToggleLayout);
        host.settle();
        folder_match_frame(&mut host);
    }
    assert_eq!(host.model().rows.presentation.layout, layout);
    Arc::clone(&host.model().rows)
}

fn folder_match_host_with_context(dir: &Path, context: usize) -> (Host, std::path::PathBuf) {
    folder_match_host_with_a(
        dir,
        context,
        "fn a() -> u32 { 1 }\n",
        "fn a() -> u32 { 2 }\n",
    )
}

fn folder_match_host_with_a(
    dir: &Path,
    context: usize,
    a_before: &str,
    a_after: &str,
) -> (Host, std::path::PathBuf) {
    let b = |first: u32, second: u32| {
        formatdoc! {"
            // {}anchor_token
            {}const FIRST: u32 = {first};
            {}const SECOND: u32 = {second};
        ", "unchanged context ".repeat(5), "// before first change\n".repeat(32), "// between changes\n".repeat(32)}
    };
    let (b_before, b_after) = (b(1, 2), b(10, 20));
    let (review, repo) = worktree_review_of(
        dir,
        &[
            ("src/a.rs", a_before),
            ("src/b.rs", &b_before),
            ("src/c.rs", "fn c() -> u32 { 1 }\n"),
        ],
        &[
            ("src/a.rs", a_after),
            ("src/b.rs", &b_after),
            ("src/c.rs", "fn c() -> u32 { 2 }\n"),
        ],
    );
    let mut settings = hunks_apart();
    settings.context = context;
    settings.appearance.applied.layout = crate::config::DiffLayout::Unified;
    let mut host = Host::open_with(review, settings);
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));
    host.settle();
    folder_match_frame(&mut host);
    host.dispatch(Action::SwitchPane);
    folder_match_frame(&mut host);
    (host, repo)
}

fn folder_match_frame(host: &mut Host) {
    let short = Geometry {
        heights: Heights {
            diff: Some(12.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    host.draw();
    host.update(|model| layout_frame(model, short, Instant::now() + scroll::DURATION));
}

#[test]
fn review_1_navigation_repeats_between_frames() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    host.key(Action::FirstHunk, false);
    host.review_frame();
    host.key(Action::NextHunk, false);
    host.key(Action::NextHunk, false);
    assert_eq!(host.model().hunk(), Some(2));
}

#[test]
fn review_1_enter_targets_the_presented_hunk_after_navigation() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    host.key(Action::FirstHunk, false);
    host.review_frame();
    host.key(Action::NextHunk, false);
    host.key(Action::Activate, false);
    assert_eq!(host.model().diff_file(), Some("src/a.rs"));
}

#[test]
fn review_1_save_finishes_after_navigation() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    host.key(Action::FirstHunk, false);
    host.review_frame();
    let unit = host.model().hunk_units()[0];
    host.key(Action::ToggleApprove, false);
    let save = run_until(&mut host, |outcome| matches!(outcome, Outcome::Marked(_)));
    assert!(host.model().saving);
    host.key(Action::NextHunk, false);
    host.key(Action::NextHunk, false);
    let end = host.model().hunk();
    assert_ne!(end, Some(0));
    host.complete(save);
    host.settle();
    assert_eq!(host.model().hunk(), end);
    assert!(matches!(
        host.model().view().unwrap().standing(unit),
        Ok(review_core::Standing::Reviewed(
            review_core::Verdict::Accepted
        ))
    ));
}

#[test]
fn review_1_find_targets_the_presented_pane() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    find_folder_match(&mut host);
    host.key(Action::ToggleBuffer, false);
    assert_eq!(host.model().mode, Mode::Buffer);
    host.key(Action::OpenFind, false);
    assert!(host.model().search_of(Mode::Buffer).is_none());
}

#[test]
fn review_1_half_page_targets_the_presented_pane() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    find_folder_match(&mut host);
    host.key(Action::ToggleBuffer, false);
    let at = host.model().buffer.as_ref().unwrap().cursor;
    host.key(Action::HalfPageDown, false);
    assert_eq!(host.model().buffer.as_ref().unwrap().cursor, at);
}

#[test]
fn review_1_hunk_navigation_uses_the_presented_scroll_mode() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    host.key(Action::FirstHunk, false);
    host.review_frame();
    host.key(Action::ToggleScrollMode, false);
    host.key(Action::NextHunk, false);
    assert_eq!(host.model().hunk(), Some(1));
}

#[test]
fn review_1_held_press_does_not_alias_another_provisional_capture() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    edit_and_capture(&mut host, &repo, "shown", "two");
    lay_out(&mut host);
    host.update(|model| model.select_hunk(0));
    host.review_frame();
    let unit = host.model().hunk_units()[0];
    std::fs::write(repo.join("a.rs"), two_hunks("unseen", "two")).unwrap();
    host.update(|model| model.capture(false));
    host.settle_frames(Host::prepare_frame);
    host.update(|model| model.select_hunk(0));
    assert_eq!(host.model().hunk_units(), [unit]);
    host.key(Action::ToggleApprove, false);
    assert!(host.model().saving);
    host.review_frame();
    host.key(Action::ToggleApprove, true);
    assert!(host.model().pending.is_empty());
    assert!(host.model().status().starts_with("Not marked"));
}

#[test]
fn frame_boundary_wheel_then_open_uses_the_shown_file() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    host.dispatch(Action::FirstHunk);
    folder_match_frame(&mut host);
    let next = scroll::rows(host.model().hunk_rows[1].start);
    let delta = next - host.model().diff_scroll.offset();
    host.update(|model| model.wheel_list(List::Diff, Wheel::Precise(delta)));
    assert_eq!(hunk_file(host.model()), "src/b.rs");
    host.key(Action::ToggleBuffer, false);
    assert_eq!(host.model().buffer.as_ref().unwrap().title(), "src/a.rs");
}

#[test]
fn frame_boundary_drag_then_mark_uses_the_shown_selection() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host_with_context(dir.path(), 0);
    host.dispatch(Action::FirstHunk);
    folder_match_frame(&mut host);
    let model = host.model();
    assert!(hunk_drawn(model, 1), "the next hunk is already on screen");
    let unit = model.rows.hunks[0].unit;
    let next = scroll::rows(model.hunk_rows[1].start);
    host.update(|model| model.drag_list_to(List::Diff, next));
    assert_eq!(hunk_file(host.model()), "src/b.rs");
    host.key(Action::ToggleApprove, false);
    assert_eq!(
        host.model().pending,
        HashMap::from([(unit, MarkVerdict::Accepted)])
    );
}

#[test]
fn frame_boundary_gap_then_open_uses_the_shown_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host_with_context(dir.path(), 0);
    host.dispatch(Action::FirstHunk);
    folder_match_frame(&mut host);
    let gap = host
        .model()
        .rows
        .all_rows()
        .iter()
        .position(|row| row.kind() == rows::RowKind::Gap)
        .unwrap();
    host.update(|model| model.open_gap(gap));
    host.key(Action::ToggleBuffer, false);
    assert_eq!(host.model().buffer.as_ref().unwrap().title(), "src/a.rs");
}

#[test]
fn frame_boundary_search_then_open_uses_the_shown_match() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    find_folder_match(&mut host);
    host.key(Action::FirstHunk, false);
    host.key(Action::ToggleBuffer, false);
    assert_eq!(host.model().buffer.as_ref().unwrap().title(), "src/b.rs");
}

/// `data.json` of the data review shown as text in `layout`, its diff focused, on the first
/// match of a search for `query`.
fn data_text_at_match(dir: &Path, layout: crate::config::DiffLayout, query: &str) -> Host {
    let mut host = Host::open(data_review(dir));
    host.update(|model| model.apply_layout(layout));
    host.update(|model| model.show_file("data.json"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::OpenFind);
    host.update(|model| model.edit_field(Field::Find, query));
    host.update(|model| model.submit_field(Field::Find));
    host.present_current();
    host
}

/// `d`, as the reviewer presses it, and the frame that shows its result.
fn toggle_data(host: &mut Host) {
    host.dispatch(Action::ToggleData);
    host.settle();
    lay_out(host);
}

/// Once Enter closes the find bar, the status line says which match the search is on, for as
/// long as the cursor is on it; while the bar is open, its own count says it.
#[test]
fn the_status_line_says_the_match_once_the_find_bar_closed() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    lay_out(&mut host);
    host.dispatch(Action::OpenFind);
    host.update(|model| model.edit_field(Field::Find, "balanced"));
    assert_eq!(status_text(host.model()), "No matches");
    host.update(|model| model.edit_field(Field::Find, "balance"));
    assert_eq!(status_text(host.model()), "");

    // Enter is input that answers the frame, as any key.
    host.present_current();
    host.update(Model::answer_frame);
    host.update(|model| model.submit_field(Field::Find));
    assert_eq!(status_text(host.model()), "Match 11/12");
    host.present_current();
    host.dispatch(Action::FindNext);
    assert_eq!(status_text(host.model()), "Match 12/12");
    host.present_current();
    host.dispatch(Action::BufferBottom);
    assert_eq!(status_text(host.model()), "");
    host.present_current();
    host.dispatch(Action::FindNext);
    assert_eq!(status_text(host.model()), "Match 1/12");
    host.present_current();
    host.dispatch(Action::Dismiss);
    assert_eq!(status_text(host.model()), "");
}

/// `d` twice in a data file comes back to the search match the reviewer was on, in a hunk that
/// still needs them, and `n` goes on to the next.
#[test]
fn the_data_view_and_back_keep_the_search_match() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = data_text_at_match(dir.path(), crate::config::DiffLayout::Unified, "the");
    host.key(Action::NextFile, false);
    host.present_current();
    let find = host.model().search_of(Mode::Diff).unwrap();
    let (matches, second) = (Arc::clone(&find.matches), find.current.unwrap());
    assert!(
        host.model()
            .hunk()
            .is_some_and(|hunk| host.model().hunk_open(hunk)),
        "the match is in a hunk that needs review"
    );
    let current = |host: &Host| {
        let find = host.model().search_of(Mode::Diff).unwrap();
        find.current.map(|current| find.matches[current].clone())
    };

    toggle_data(&mut host);
    assert!(host.model().shows_data());
    toggle_data(&mut host);
    assert!(!host.model().shows_data());
    assert_eq!(
        current(&host).as_ref(),
        matches.get(second),
        "the same match"
    );
    host.key(Action::NextFile, false);
    assert_eq!(current(&host).as_ref(), matches.get(second + 1), "the next");
}

/// A line the reviewer left that the rows no longer show in its hunk, as one side by side shows
/// and the unified layout does not, brings the diff back at that hunk.
#[test]
fn a_line_no_longer_shown_comes_back_at_its_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let layout = crate::config::DiffLayout::SideBySide;
    let mut host = data_text_at_match(dir.path(), layout, r#""a": 1, "b""#);
    let hunk = host.model().hunk().unwrap();
    let unit = host.model().rows.hunks[hunk].unit;
    assert!(matches!(host.model().cursor.on, super::cursor::On::Line(_)));
    toggle_data(&mut host);
    host.update(|model| model.apply_layout(crate::config::DiffLayout::Unified));
    host.settle();
    lay_out(&mut host);
    toggle_data(&mut host);
    assert!(matches!(host.model().cursor.on, super::cursor::On::Hunk(_)));
    assert_eq!(host.model().hunk_units(), [unit]);
}

#[test]
fn review_2_find_does_not_use_a_text_row_in_cached_data() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = data_shown(data_review(dir.path()), "data.json");
    host.key(Action::ToggleData, false);
    lay_out(&mut host);
    host.review_frame();
    host.key(Action::ToggleData, false);
    assert!(host.model().shows_data());
    host.key(Action::OpenFind, false);
    assert!(host.model().search_of(Mode::Diff).is_none());
    host.review_frame();
    host.key(Action::OpenFind, false);
    assert_eq!(
        host.model().search_of(Mode::Diff).unwrap().origin,
        host.model().search_spot()
    );
}

#[test]
fn review_2_pan_stays_in_the_presented_diff_after_opening_a_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), marks_only());
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.review_frame();
    host.key(Action::ToggleBuffer, false);
    assert_eq!(host.model().mode, Mode::Buffer);
    host.key(Action::PanRight, false);
    assert_eq!(host.model().buffer_text.offset(), 0.0);
    assert_eq!(host.model().unified_text.offset(), 20.0);
}

#[test]
fn picker_enter_ignores_the_previous_query_after_an_edit() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    host.key(Action::FindFiles, false);
    host.update(|model| model.edit_field(Field::PickerQuery, "a.rs"));
    host.settle();
    host.review_frame();
    host.update(|model| model.edit_field(Field::PickerQuery, "b.rs"));
    host.key(Action::PickerOpen, false);
    assert!(host.model().picker.is_some());
    host.settle_frames(Host::prepare_frame);
    host.review_frame();
    assert_eq!(
        host.model().picker.as_ref().unwrap().entry().unwrap().path,
        "src/b.rs"
    );
    host.key(Action::PickerOpen, false);
    assert_eq!(host.model().shown_file(), Some("src/b.rs"));
}

#[test]
fn review_2_tree_keys_keep_file_and_folder_identities_apart() {
    for action in [Action::Activate, Action::FocusDiff] {
        let dir = tempfile::tempdir().unwrap();
        let review = review_of(
            dir.path(),
            &[("foo", "old file")],
            &[("foo/child.rs", "new file")],
        );
        let mut host = Host::open(review);
        let deleted = host
            .model()
            .visible_tree()
            .iter()
            .position(|&index| {
                let node = &host.model().tree[index];
                node.path == "foo" && node.kind == NodeKind::File
            })
            .unwrap();
        host.update(|model| model.tree_move_to(deleted));
        host.review_frame();
        host.key(action, false);
        assert_eq!(host.model().mode, Mode::Diff, "{action:?}");
        assert_eq!(host.model().shown_file(), Some("foo"), "{action:?}");
    }
}

#[test]
fn frame_boundary_cached_data_marks_the_shown_text_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = data_shown(data_review(dir.path()), "data.json");
    host.present_current();
    host.dispatch(Action::ToggleData);
    lay_out(&mut host);
    host.dispatch(Action::FirstHunk);
    host.review_frame();
    let unit = host.model().hunk_units()[0];
    host.key(Action::ToggleData, false);
    assert!(host.model().shows_data());
    host.key(Action::ToggleApprove, false);
    assert_eq!(
        host.model().pending,
        HashMap::from([(unit, MarkVerdict::Accepted)])
    );
}

#[test]
fn frame_boundary_space_after_the_buffer_key_marks_the_hunk_the_diff_showed() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    find_folder_match(&mut host);
    let unit = host.model().hunk_units()[0];
    host.key(Action::ToggleBuffer, false);
    assert_eq!(host.model().mode, Mode::Buffer);
    host.key(Action::ToggleApprove, false);
    assert_eq!(
        host.model().pending,
        HashMap::from([(unit, MarkVerdict::Accepted)])
    );
}

#[test]
fn frame_boundary_picker_enter_uses_the_shown_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    host.dispatch(Action::FindFiles);
    host.settle();
    host.present_current();
    host.dispatch(Action::PickerBrowse);
    host.review_frame();
    let shown = host
        .model()
        .picker
        .as_ref()
        .unwrap()
        .entry()
        .unwrap()
        .path
        .clone();
    host.key(Action::PickerNext, false);
    assert_ne!(
        host.model().picker.as_ref().unwrap().entry().unwrap().path,
        shown
    );
    host.key(Action::PickerOpen, false);
    assert_eq!(host.model().diff_file(), Some(shown.as_str()));
}

#[test]
fn frame_boundary_content_picker_enter_requires_a_presented_result() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    host.dispatch(Action::SearchContent);
    host.review_frame();
    host.update(|model| model.edit_field(Field::PickerQuery, "SECOND"));
    host.review_frame();
    host.key(Action::PickerOpen, false);
    host.settle_frames(Host::prepare_frame);
    assert!(host.model().picker.as_ref().unwrap().entry().is_some());
    host.key(Action::PickerOpen, false);
    host.review_frame();
    assert!(host.model().picker.is_some());
    host.key(Action::PickerOpen, false);
    assert_eq!(host.model().diff_file(), Some("src/b.rs"));
    assert!(host.model().picker.is_none());
    host.key(Action::ToggleBuffer, false);
    assert_eq!(
        host.model().mode,
        Mode::Diff,
        "the picker was the last frame"
    );
    host.review_frame();
    host.key(Action::ToggleBuffer, false);
    assert_eq!(host.model().mode, Mode::Buffer);
}

#[test]
fn review_1_refresh_does_not_switch_to_an_unseen_revision() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.settle();
    host.review_frame();
    let shown = host.model().snapshot.as_ref().unwrap().revision;
    let newer = prepare(
        &DemoPaths::under(dir.path()),
        &fixture_dir(),
        DemoRequest::UpTo(RevisionNumber::new(2).unwrap()),
    )
    .unwrap();
    host.update(|model| model.take_history(newer.history().unwrap()));
    host.key(Action::Refresh, false);
    assert_eq!(host.model().snapshot.as_ref().unwrap().revision, shown);
}

#[test]
fn frame_boundary_revision_switch_cannot_open_an_unseen_blob() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.settle();
    host.review_frame();
    let shown = host.model().snapshot.as_ref().unwrap().revision;
    let newer = prepare(
        &DemoPaths::under(dir.path()),
        &fixture_dir(),
        DemoRequest::UpTo(RevisionNumber::new(2).unwrap()),
    )
    .unwrap();
    host.update(|model| model.take_history(newer.history().unwrap()));
    host.review_frame();
    host.key(Action::Refresh, false);
    assert_ne!(host.model().snapshot.as_ref().unwrap().revision, shown);
    host.settle_frames(Host::prepare_frame);
    host.key(Action::ToggleBuffer, false);
    assert!(host.model().buffer.is_none());
}

#[test]
fn frame_boundary_committed_approval_keeps_the_presented_capture() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = feature_host(dir.path(), "committed top", "2");
    host.review_frame();
    let snapshot = host.model().snapshot.clone().unwrap();
    let old = host
        .model()
        .live
        .as_ref()
        .unwrap()
        .subject()
        .unwrap()
        .clone();
    std::fs::write(repo.join("a.rs"), two_hunks("committed top", "new bottom")).unwrap();
    host.update(|model| model.capture(false));
    host.settle_frames(Host::prepare_frame);
    host.key(Action::ApproveCommitted, false);
    let completed = run_until(&mut host, |outcome| matches!(outcome, Outcome::Marked(_)));
    let Outcome::Marked(marked) = *completed.outcome else {
        panic!("expected a completed mark")
    };
    assert!(matches!(marked.job.mark, state::Mark::Committed { subject, .. } if *subject == old));
    assert!(
        marked
            .job
            .history
            .same_revision(&snapshot.history, snapshot.revision)
    );
}

#[test]
fn frame_boundary_capture_prepared_but_not_shown_keeps_the_mark_subject() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    edit_and_capture(&mut host, &repo, "shown", "two");
    host.dispatch(Action::FirstHunk);
    host.review_frame();
    let unit = host.model().hunk_units()[0];
    std::fs::write(repo.join("a.rs"), two_hunks("unseen", "two")).unwrap();
    host.update(|model| model.capture(false));
    host.settle_frames(Host::prepare_frame);
    host.key(Action::ToggleApprove, false);
    assert!(
        host.model().pending.is_empty(),
        "another snapshot is being prepared"
    );
    let completed = run_until(&mut host, |outcome| matches!(outcome, Outcome::Marked(_)));
    let Outcome::Marked(marked) = *completed.outcome else {
        panic!("expected a completed mark")
    };
    assert!(
        matches!(marked.job.mark, state::Mark::Units { units, verdict: MarkVerdict::Accepted } if units == [unit])
    );
    let view = marked.job.history.view(marked.job.revision).unwrap();
    assert!(
        view.unit(unit)
            .unwrap()
            .chunk()
            .unwrap()
            .added
            .contains("shown")
    );
}

/// Searches through the diff's find field and checks that both the match and the neighbouring
/// file's hunk show, above b.rs's changes.
fn find_folder_match(host: &mut Host) {
    folder_search(host, "anchor_token");
    host.dispatch(Action::NextFile);
    folder_match_frame(host);

    let model = host.model();
    let find = model.search_of(Mode::Diff).unwrap();
    let found = &find.matches[find.current.unwrap()];
    let row = &model.rows.row(found.row).unwrap();
    assert_eq!(model.rows.files[row.file].path, "src/b.rs");
    assert_eq!(row.hunk, None);
    let shows = |rows: &Range<usize>| {
        scroll::shows(
            rows,
            model.diff_scroll.offset(),
            model.grid().viewports.diff,
        )
    };
    assert!(shows(&model.rows.screen_rows(found.row)), "the match shows");
    assert!(shows(&model.hunk_rows[0]), "a.rs's hunk shows");
    assert!(
        !shows(&model.hunk_rows[1]),
        "b.rs's first hunk is below the view"
    );
    assert!(
        !shows(&model.hunk_rows[2]),
        "b.rs's second hunk is below the view"
    );
}

fn folder_search(host: &mut Host, query: &str) {
    host.present_current();
    host.dispatch(Action::OpenFind);
    folder_match_frame(host);
    host.update(|model| model.edit_field(Field::Find, query));
    folder_match_frame(host);
    host.update(|model| model.submit_field(Field::Find));
    folder_match_frame(host);
}

#[test]
fn a_folder_match_opens_its_own_file() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    for key in [Action::ToggleBuffer, Action::Activate] {
        find_folder_match(&mut host);
        let model = host.model();
        assert_eq!(hunk_file(model), "src/b.rs", "the cursor's file");
        let palette = crate::paint::Palette::of(model);
        let header = crate::paint::header::file_header(
            model,
            &palette,
            crate::paint::Room {
                budget: 120.0,
                cell: 1.0,
                gap: 1.0,
            },
            1.0,
            0.0,
            display::cells,
        )
        .unwrap();
        assert_eq!(header.name.text, "a.rs", "a.rs's hunk is at the top");
        assert_eq!(crate::paint::bars::hunk_place(model).unwrap().0, "hunk 2/4");
        for row in model.hunk_rows[0].clone() {
            let line = model.rows.row_on_screen(row).unwrap();
            assert!(!matches!(
                crate::paint::code::frame(model, row, &line),
                crate::paint::code::Frame::Hunk { selected: true, .. }
            ));
        }
        host.dispatch(key);
        folder_match_frame(&mut host);
        assert_eq!(host.model().diff_file(), Some("src/b.rs"));
        if key == Action::ToggleBuffer {
            assert_eq!(host.model().buffer.as_ref().unwrap().title(), "src/b.rs");
            host.dispatch(Action::ToggleBuffer);
        }
        host.dispatch(Action::FocusTree);
        let folder = folder_at(host.model(), "src");
        host.update(|model| model.tree_move_to(folder));
        folder_match_frame(&mut host);
        host.dispatch(Action::SwitchPane);
        folder_match_frame(&mut host);
    }
}

#[test]
fn a_review_key_marks_the_hunk_beside_a_folder_match_at_once() {
    for front_end in [FrontEnd::Terminal, FrontEnd::Window] {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, _) = folder_match_host(dir.path());
        host.update(|model| model.settings.front_end = front_end);
        find_folder_match(&mut host);
        for (action, verdict) in [
            (Action::ToggleFlag, MarkVerdict::Flagged),
            (Action::ResetReview, MarkVerdict::Unseen),
            (Action::ToggleApprove, MarkVerdict::Accepted),
        ] {
            host.dispatch(Action::FirstHunk);
            folder_match_frame(&mut host);
            host.dispatch(Action::NextFile);
            folder_match_frame(&mut host);
            let unit = host.model().hunk_units()[0];
            host.key(action, false);
            assert_eq!(
                host.model().pending,
                HashMap::from([(unit, verdict)]),
                "{front_end:?}"
            );
            host.settle();
            folder_match_frame(&mut host);
        }
    }
}

#[test]
fn a_folder_match_survives_layout_and_density() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    find_folder_match(&mut host);
    for action in [Action::ToggleLayout, Action::ToggleWrap] {
        host.dispatch(action);
        folder_match_frame(&mut host);
        assert_folder_match(host.model());
        if action == Action::ToggleLayout {
            let model = host.model();
            let found = model.current_match().unwrap();
            assert_ne!(found.row, model.rows.row(found.row).unwrap().source);
        }
    }
    host.update(Model::open_settings);
    host.update(|model| {
        model.click_setting(settings::Choice::Density(
            crate::config::Density::Comfortable,
        ));
    });
    host.update(Model::close_settings);
    folder_match_frame(&mut host);
    assert_folder_match(host.model());
    let model = host.model();
    let found = model.current_match().unwrap();
    let pieces = model.rows.screen_rows(found.row);
    assert!(pieces.len() > 1);
    assert!(model.target().rows().unwrap().start > pieces.start);
    let almost_closed = Geometry {
        diff_half: 12.0,
        diff_list: 12.0,
        heights: Heights {
            diff: Some(4.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    host.update(|model| layout_frame(model, almost_closed, Instant::now() + scroll::DURATION));
    let model = host.model();
    assert_folder_match(model);
    assert!(hunk_drawn(model, 0), "the tail of a.rs is still visible");
    assert!(
        !scroll::shows(
            model.target().rows().unwrap(),
            model.diff_scroll.offset(),
            model.grid().viewports.diff,
        ),
        "the match is now outside the viewport"
    );
    host.dispatch(Action::ToggleBuffer);
    assert_eq!(host.model().buffer.as_ref().unwrap().title(), "src/b.rs");
}

#[test]
fn a_head_match_survives_layout_but_the_hidden_base_match_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    folder_search(&mut host, "FIRST: u32 = 10");
    assert_eq!(hunk_file(host.model()), "src/b.rs");
    host.dispatch(Action::ToggleLayout);
    folder_match_frame(&mut host);
    assert_eq!(host.model().current_match().unwrap().column, Column::Right);

    folder_search(&mut host, "FIRST: u32 = 1;");
    assert_eq!(host.model().current_match().unwrap().column, Column::Left);
    host.dispatch(Action::ToggleLayout);
    folder_match_frame(&mut host);
    assert!(host.model().current_match().is_none());
    assert_eq!(hunk_file(host.model()), "src/b.rs");
    assert_eq!(host.model().hunk(), None);
}

fn assert_folder_match(model: &Model) {
    let found = model.current_match().expect("the active match remains");
    let row = &model.rows.row(found.row).unwrap();
    assert_eq!(model.rows.files[row.file].path, "src/b.rs");
    assert_eq!(hunk_file(model), "src/b.rs");
    assert!(
        cursor::cell_in(row, found.column)
            .unwrap()
            .text
            .contains("anchor_token"),
        "the match is in the resolved cell"
    );
}

#[test]
fn a_folder_match_steps_from_its_own_row() {
    for (action, hunk) in [
        (Action::NextHunk, 1),
        (Action::PreviousHunk, 0),
        (Action::NextOpenHunk, 1),
        (Action::PreviousOpenHunk, 0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, _) = folder_match_host(dir.path());
        find_folder_match(&mut host);
        host.dispatch(action);
        folder_match_frame(&mut host);
        assert_eq!(host.model().hunk(), Some(hunk), "{action:?}");
        assert!(host.model().current_match().is_none());
        assert!(hunk_drawn(host.model(), hunk));
    }
}

#[test]
fn a_folder_match_follows_only_manual_scroll_and_escape_returns_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    find_folder_match(&mut host);
    host.dispatch(Action::ToggleScrollMode);
    host.update(|model| model.wheel_list(List::Diff, Wheel::Precise(1.0)));
    folder_match_frame(&mut host);
    assert_folder_match(host.model());
    host.update(|model| model.wheel_list(List::Diff, Wheel::Precise(5.0)));
    folder_match_frame(&mut host);
    assert_eq!(hunk_file(host.model()), "src/b.rs");
    assert_eq!(host.model().hunk(), None);
    assert!(host.model().current_match().is_none());
    host.dispatch(Action::FocusTree);
    folder_match_frame(&mut host);
    assert_folder_match(host.model());

    host.dispatch(Action::FirstHunk);
    folder_match_frame(&mut host);
    let sliver = scroll::rows(host.model().hunk_rows[0].end) - 0.5;
    host.update(|model| model.drag_list_to(List::Diff, sliver));
    folder_match_frame(&mut host);
    assert!(hunk_drawn(host.model(), 0));
    assert_eq!(hunk_file(host.model()), "src/b.rs");
    assert_eq!(host.model().hunk(), None);
    let change = scroll::rows(host.model().hunk_rows[1].start);
    host.update(|model| model.drag_list_to(List::Diff, change));
    folder_match_frame(&mut host);
    assert_eq!(host.model().hunk(), Some(1));
}

#[test]
fn a_folder_match_carries_only_on_the_same_blob() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = folder_match_host(dir.path());
    find_folder_match(&mut host);
    let b = repo.join("src/b.rs");
    let before = std::fs::read_to_string(&b).unwrap();
    for (path, text, keeps_match) in [
        (
            repo.join("src/c.rs"),
            "fn c() -> u32 { 3 }\n".to_owned(),
            true,
        ),
        (
            repo.join("src/a.rs"),
            "fn a() -> u32 { 5 }\n".to_owned(),
            true,
        ),
        (
            b,
            formatdoc!(
                "
            // inserted above
            {before}
        "
            ),
            false,
        ),
    ] {
        std::fs::write(path, text).unwrap();
        host.update(|model| model.capture(false));
        host.settle();
        folder_match_frame(&mut host);
        if keeps_match {
            assert_folder_match(host.model());
        } else {
            assert_eq!(hunk_file(host.model()), "src/b.rs");
            assert!(host.model().current_match().is_none());
            assert_eq!(host.model().hunk(), None);
            for action in [Action::ToggleApprove, Action::ToggleBuffer] {
                host.dispatch(action);
                let status = host.model().status().to_lowercase();
                assert!(status.contains("no hunk selected"), "{status}");
                assert!(host.model().pending.is_empty());
            }
        }
    }
}

#[test]
fn a_folder_match_yields_to_the_content_picker() {
    for (query, path, hunk) in [("SECOND", "src/b.rs", 2), ("fn a()", "src/a.rs", 0)] {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, _) = folder_match_host(dir.path());
        find_folder_match(&mut host);
        let unit = host.model().rows.hunks[hunk].unit;
        host.present_current();
        host.dispatch(Action::SearchContent);
        host.update(|model| model.edit_field(Field::PickerQuery, query));
        host.settle();
        host.present_current();
        host.dispatch(Action::PickerOpen);
        host.settle();
        folder_match_frame(&mut host);
        assert_eq!(host.model().diff_file(), Some(path));
        assert_eq!(host.model().hunk_units(), [unit]);
        assert!(host.model().current_match().is_none());
        host.dispatch(Action::ToggleLayout);
        folder_match_frame(&mut host);
        assert_eq!(host.model().hunk_units(), [unit]);
        host.key(Action::ToggleApprove, false);
        assert_eq!(
            host.model().pending,
            HashMap::from([(unit, MarkVerdict::Accepted)])
        );
    }
}

fn assert_folder_match_is_drawn(model: &Model) {
    assert_folder_match(model);
    let found = model.current_match().unwrap();
    let screen = model.rows.first_on_screen(found.row);
    let drawn = drawn_rows(model);
    assert!(
        drawn.contains(&screen),
        "the match at {screen} must be present in {drawn:?}"
    );
}

#[test]
fn a_folder_match_supersedes_a_waiting_destination() {
    let destination_moves = [
        Action::ToggleFold,
        Action::ToggleApprove,
        Action::ToggleLayout,
    ];
    for action in destination_moves {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, _) = folder_match_host_with_context(dir.path(), 240);
        find_folder_match(&mut host);
        host.dispatch(Action::FirstHunk);
        folder_match_frame(&mut host);
        if action == Action::ToggleLayout {
            host.update(Model::rebuild_folder);
        } else {
            host.dispatch(action);
        }
        assert!(
            host.model().selected_layout.has_active(),
            "{action:?} queued a layout"
        );
        host.dispatch(Action::NextFile);
        folder_match_frame(&mut host);
        host.settle();
        folder_match_frame(&mut host);
        assert_folder_match_is_drawn(host.model());
        host.dispatch(Action::ToggleBuffer);
        host.settle();
        folder_match_frame(&mut host);
        assert_eq!(host.model().buffer.as_ref().unwrap().title(), "src/b.rs");
    }
}

#[test]
fn a_folder_match_supersedes_a_waiting_unfold() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [10, 40];
    let spacer = "// between units\n".repeat(20);
    let base = formatdoc!(
        "
        fn a() {{}}
        {spacer}const OTHER: u32 = 0;
    "
    );
    let head = |label| {
        formatdoc!(
            "
        {}{spacer}const OTHER: u32 = 1;
    ",
            statements(&lines, label)
        )
    };
    let (mut host, repo) = folder_match_host_with_a(dir.path(), 240, &base, &head("1"));
    host.present_current();
    host.dispatch(Action::FirstHunk);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();

    std::fs::write(repo.join("src/a.rs"), head("2")).unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    folder_match_frame(&mut host);
    host.dispatch(Action::FirstHunk);
    assert!(
        host.model()
            .hunk()
            .is_some_and(|hunk| host.model().rows.hunks[hunk].change.is_some())
    );
    host.present_current();
    host.dispatch(Action::ToggleFold);
    host.settle();
    folder_match_frame(&mut host);

    folder_search(&mut host, "anchor_token");
    host.present_current();
    host.dispatch(Action::FirstHunk);
    folder_match_frame(&mut host);
    host.review_frame();
    host.dispatch(Action::ToggleFold);
    assert!(host.model().selected_layout.has_active());
    host.present_current();
    host.dispatch(Action::NextFile);
    host.settle();
    folder_match_frame(&mut host);
    assert_folder_match_is_drawn(host.model());
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    host.settle();
    assert_eq!(host.model().buffer.as_ref().unwrap().title(), "src/b.rs");
}

#[test]
fn clicking_folder_context_names_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_match_host(dir.path());
    find_folder_match(&mut host);
    let at = host.model().current_match().unwrap().row;
    host.dispatch(Action::FirstHunk);
    folder_match_frame(&mut host);
    host.update(|model| model.press_text(text_press(at, 4)));
    assert_eq!(hunk_file(host.model()), "src/b.rs");
    assert_eq!(host.model().hunk(), Some(1));

    host.update(|model| {
        model.folds.context = 3;
        model.rebuild_folder();
    });
    folder_match_frame(&mut host);
    let at = host
        .model()
        .rows
        .all_rows()
        .iter()
        .position(|row| row.file == 1 && row.kind() == rows::RowKind::Gap)
        .unwrap();
    host.dispatch(Action::FirstHunk);
    assert_eq!(hunk_file(host.model()), "src/a.rs");
    host.update(|model| model.open_gap(at));
    folder_match_frame(&mut host);
    assert_eq!(hunk_file(host.model()), "src/b.rs");
    assert_eq!(host.model().hunk(), None);
}

#[test]
fn a_deleted_match_file_leaves_no_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = folder_match_host(dir.path());
    find_folder_match(&mut host);
    std::fs::remove_file(repo.join("src/b.rs")).unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    folder_match_frame(&mut host);
    assert!(host.model().hunk().is_none());
    assert!(host.model().current_match().is_none());
}

#[test]
fn a_data_search_keeps_its_match_and_d_returns_to_text() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(data_review(dir.path()));
    host.update(|model| model.show_file("data.json"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::LastHunk);
    let text_place = host.model().hunk_units();
    host.present_current();
    host.dispatch(Action::ToggleData);
    host.settle();
    lay_out(&mut host);
    host.dispatch(Action::OpenFind);
    host.update(|model| model.edit_field(Field::Find, "lexer"));
    host.update(|model| model.submit_field(Field::Find));
    let matched = |model: &Model| {
        let found = model.current_match().expect("a data search result");
        let entry = model.rows.entry_at(found.row).unwrap();
        let row = model.rows.row(found.row).unwrap();
        let cell = super::cursor::cell_in(&row, found.column).unwrap();
        (entry, cell.own_code())
    };
    let before = matched(host.model());
    host.dispatch(Action::ToggleLayout);
    lay_out(&mut host);
    assert_eq!(matched(host.model()), before);
    host.present_current();
    host.dispatch(Action::ToggleData);
    host.settle();
    assert_eq!(host.model().hunk_units(), text_place);
}

#[test]
fn a_buffer_capture_keeps_the_cursor_on_unchanged_text() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = live_host(dir.path());
    host.dispatch(Action::ToggleBuffer);
    let row = 10;
    host.update(|model| model.set_buffer_cursor(row, 0));
    assert!(host.model().buffer_hunk().is_none());
    edit_and_capture(&mut host, &repo, "uno", "two");
    assert_eq!(host.model().mode, Mode::Buffer);
    assert_eq!(host.model().buffer.as_ref().unwrap().cursor.row, row);
    assert!(host.model().buffer_hunk().is_none());
}

fn target_hunk_shows(model: &Model) -> bool {
    model
        .hunk()
        .and_then(|hunk| model.hunk_rows.get(hunk))
        .is_some_and(|rows| {
            scroll::shows(
                rows,
                model.diff_scroll.target(),
                model.grid().viewports.diff,
            )
        })
}

/// The path of the file the selected hunk is in.
fn hunk_file(model: &Model) -> String {
    model
        .hunk_section()
        .expect("a hunk is selected")
        .path
        .clone()
}

/// Selects hunk `hunk` and lets its scroll end, so it shows.
fn select_shown(host: &mut Host, hunk: usize) {
    host.update(|model| model.select_hunk(hunk));
    settle_scroll(host);
}

/// The path the file header names, the scopes under it and its status.
fn header_names(model: &Model) -> (String, Option<String>, String) {
    let room = crate::paint::Room {
        budget: 160.0,
        cell: 1.0,
        gap: 1.0,
    };
    let palette = crate::paint::Palette::of(model);
    let header =
        crate::paint::header::file_header(model, &palette, room, 1.0, 0.0, display::cells).unwrap();
    (
        header.path.clone(),
        context_text(&header),
        header_status(&header),
    )
}

/// Puts the screen row of `file`'s first row of code at the top of the diff.
fn scroll_to_code_of(host: &mut Host, file: usize) {
    let model = host.model();
    let header = model.rows.files[file].header_row;
    let code = model.rows.first_on_screen(header + 1);
    host.update(|model| model.diff_scroll.jump(scroll::rows(code)));
    lay_out(host);
    assert_eq!(scroll::whole_rows(host.model().diff_scroll.offset()), code);
}

/// In a folder's diff the header names the file whose code is at the top of the diff,
/// whichever pane has the keys, so code whose own file header scrolled off above still says
/// which file it is in; the selected hunk's scopes show under its own file alone, and only
/// while the diff has the keys: with the tree's, the header tells of the file at the top alone.
#[test]
fn a_folders_header_names_the_file_at_the_top() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_host(dir.path(), &["src/a.rs", "src/b.rs", "src/c.rs"]);
    let named = |path: &str, scope: Option<&str>| {
        (path.to_owned(), scope.map(str::to_owned), String::new())
    };
    // The diff has the keys on a.rs's first hunk, at the top.
    assert_eq!(host.model().mode, Mode::Diff);
    assert_eq!(header_names(host.model()), named("src/a.rs", Some("fn a")));

    // The tree has the keys, the cursor still on a.rs's hunk.
    host.dispatch(Action::SwitchPane);
    assert_eq!(host.model().mode, Mode::Tree);
    scroll_to_code_of(&mut host, 1);
    assert_eq!(header_names(host.model()), named("src/b.rs", None));
    host.update(|model| model.diff_scroll.jump(0.0));
    lay_out(&mut host);
    assert_eq!(header_names(host.model()), named("src/a.rs", None));

    // The diff has the keys on b.rs's second hunk, with b.rs's code at the top.
    host.dispatch(Action::SwitchPane);
    host.update(|model| model.select_hunk(3));
    lay_out(&mut host);
    assert_eq!(hunk_file(host.model()), "src/b.rs");
    scroll_to_code_of(&mut host, 1);
    assert_eq!(header_names(host.model()), named("src/b.rs", Some("fn z")));
}

/// `j` onto a hunk that changed since review, the first of a folder's second file, while the
/// first file's tail is at the top: the header names the file at the top, and its second row
/// keeps the hunk's warning, after the hunk's path within the folder, which tells it from the
/// file of the same name at the top.
#[test]
fn a_hunk_below_the_top_file_keeps_its_warning_in_the_header() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = ("src/client/mod.rs", "src/server/mod.rs");
    let (review, repo) = worktree_review_of(
        dir.path(),
        &[(a, &statements(&[], "0")), (b, &statements(&[], "0"))],
        &[(a, &statements(&[58], "1")), (b, &statements(&[1], "1"))],
    );
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    review
        .mark(&view, &view.units_of_file(b), MarkVerdict::Flagged)
        .unwrap();
    std::fs::write(repo.join(b), statements(&[1], "2")).unwrap();
    review.refresh().unwrap();
    let mut host = Host::open_with(review, hunks_apart());
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));
    host.settle();
    lay_out(&mut host);
    host.dispatch(Action::SwitchPane);
    select_shown(&mut host, 0);
    assert_eq!(hunk_file(host.model()), a);

    host.dispatch(Action::NextHunk);
    settle_scroll(&mut host);
    let model = host.model();
    assert_eq!(hunk_file(model), b);
    assert_eq!(model.top_file(), Some(0), "a.rs's tail is at the top");
    let room = crate::paint::Room {
        budget: 160.0,
        cell: 1.0,
        gap: 1.0,
    };
    let palette = crate::paint::Palette::of(model);
    let header =
        crate::paint::header::file_header(model, &palette, room, 1.0, 0.0, display::cells).unwrap();
    assert_eq!(header.path, a);
    assert_eq!(
        context_text(&header),
        None,
        "the hunk's scopes are not the top file's"
    );
    assert_eq!(
        header_status(&header),
        "server/mod.rs · changed since flagged in revision 1 · shown whole"
    );

    // With the tree's keys, no hunk is selected for the reviewer, and the header tells of the
    // file at the top alone.
    host.dispatch(Action::SwitchPane);
    assert_eq!(host.model().mode, Mode::Tree);
    assert_eq!(
        header_names(host.model()),
        (a.to_owned(), None, String::new())
    );
}

/// Tab on a folder focuses the folder's diff, with the tree cursor still on the folder; `j` and
/// `k` step through every hunk of its files, across the file separators, and stop at either
/// end of the folder.
#[test]
fn tab_on_a_folder_focuses_its_diff() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_host(dir.path(), &["src/a.rs", "src/b.rs"]);
    let model = host.model();
    assert_eq!(model.mode, Mode::Diff);
    assert_eq!(model.folder(), Some("src"));
    assert_eq!(model.tree_node().unwrap().path, "src");
    assert_eq!(sections(model), ["src/a.rs", "src/b.rs"]);
    assert_eq!(model.rows.hunks.len(), 4, "two hunks of each file");
    assert_eq!(
        (model.hunk().unwrap(), hunk_file(model).as_str()),
        (0, "src/a.rs")
    );

    host.dispatch(Action::NextHunk);
    host.dispatch(Action::NextHunk);
    let model = host.model();
    assert_eq!(
        (model.hunk().unwrap(), hunk_file(model).as_str()),
        (2, "src/b.rs")
    );
    assert_eq!(model.tree_node().unwrap().path, "src");
    host.dispatch(Action::PreviousHunk);
    assert_eq!(hunk_file(host.model()), "src/a.rs");
    // Both ends stop in the folder, `[diff] cross_files` too.
    for cross_files in [false, true] {
        host.update(|model| model.settings.appearance.applied.cross_files = cross_files);
        host.dispatch(Action::LastHunk);
        host.dispatch(Action::NextHunk);
        let model = host.model();
        assert_eq!(model.hunk().unwrap(), 3);
        assert_eq!(model.status(), "");
        assert_eq!(model.folder(), Some("src"));
        host.dispatch(Action::FirstHunk);
        host.dispatch(Action::PreviousHunk);
        let model = host.model();
        assert_eq!(model.hunk().unwrap(), 0);
        assert_eq!(model.status(), "");
        assert_eq!(model.folder(), Some("src"));
    }

    // Back in the tree, the folder's diff stays.
    host.dispatch(Action::SwitchPane);
    let model = host.model();
    assert_eq!((model.mode, model.folder()), (Mode::Tree, Some("src")));
}

/// Space in a folder's diff approves the selected hunk, in its own file, and moves on to the
/// next hunk that needs review across the files, the tree cursor staying on the folder while
/// its progress counts the approval; `]` then skips the approved hunk into the next file.
#[test]
fn space_in_a_folders_diff_approves_and_moves_on_across_files() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_host(dir.path(), &["src/a.rs", "src/b.rs"]);
    let accepted = |model: &Model| model.tree_node().unwrap().counts.accepted;
    let before = accepted(host.model());
    select_shown(&mut host, 1);
    let unit = host.model().hunk_units()[0];
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let model = host.model();
    assert_eq!(model.pending.get(&unit), Some(&MarkVerdict::Accepted));
    let view = model.view().unwrap();
    assert_eq!(view.file(unit).unwrap().display_path(), "src/a.rs");
    assert_eq!(
        (model.hunk().unwrap(), hunk_file(model).as_str()),
        (2, "src/b.rs")
    );
    host.settle();
    let model = host.model();
    assert_eq!(model.folder(), Some("src"));
    assert_eq!(model.tree_node().unwrap().path, "src");
    assert_eq!(
        accepted(model),
        before + 1,
        "the folder counts the approval"
    );

    select_shown(&mut host, 0);
    host.dispatch(Action::NextOpenHunk);
    let model = host.model();
    assert_eq!(
        (model.hunk().unwrap(), hunk_file(model).as_str()),
        (2, "src/b.rs")
    );
    let next = model.hunk_units();

    // Approving the last hunk of a.rs folds it to its path and advances to b.rs.
    select_shown(&mut host, 0);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    settle_scroll(&mut host);
    let model = host.model();
    assert_eq!(model.hunk_units(), next);
    assert!(target_hunk_shows(model));
    let header = model.rows.files[0].header_row;
    assert_eq!(model.rows.row(header + 1).unwrap().file, 1);
}

/// `=` and Enter in a folder's diff open the selected hunk's file: `=` as the whole file at the
/// hunk, Enter in its own diff with the hunk selected and the tree cursor on the file.
#[test]
fn a_folders_diff_opens_the_selected_hunks_file() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_host(dir.path(), &["src/a.rs", "src/b.rs"]);
    select_shown(&mut host, 3);
    host.dispatch(Action::ToggleBuffer);
    let model = host.model();
    assert_eq!(model.mode, Mode::Buffer);
    let buffer = model.buffer.as_ref().unwrap();
    assert!(
        matches!(&buffer.origin, buffer::Origin::Review(path) if path == "src/b.rs"),
        "{:?}",
        buffer.origin
    );
    assert_eq!(
        buffer.line(buffer.cursor.row).trim(),
        "two",
        "the cursor is on the hunk's change, b.rs's bottom one"
    );

    let (mut host, _) = folder_host(
        dir.path().join("enter").as_path(),
        &["src/a.rs", "src/b.rs"],
    );
    select_shown(&mut host, 2);
    let unit = host.model().hunk_units()[0];
    host.dispatch(Action::Activate);
    let model = host.model();
    assert_eq!(model.mode, Mode::Diff);
    assert_eq!(model.folder(), None);
    assert_eq!(model.shown_file(), Some("src/b.rs"));
    assert_eq!(model.tree_node().unwrap().path, "src/b.rs");
    assert_eq!(model.hunk_units(), [unit]);
}

/// A folder's diff steps only through the files the tree shows of it: a filter's hidden file
/// is never stepped to, while a folded folder's files all show and are stepped through.
#[test]
fn a_folders_diff_steps_only_through_the_files_the_tree_shows() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_host(dir.path(), &["src/a.rs", "src/b.rs", "src/ca.rs"]);
    let stepped = |host: &mut Host| {
        host.present_current();
        host.dispatch(Action::FirstHunk);
        let mut files = vec![hunk_file(host.model())];
        for _ in 1..host.model().rows.hunks.len() {
            host.present_current();
            host.dispatch(Action::NextHunk);
            files.push(hunk_file(host.model()));
        }
        files.dedup();
        files
    };
    assert_eq!(stepped(&mut host), ["src/a.rs", "src/b.rs", "src/ca.rs"]);

    host.present_current();
    host.dispatch(Action::FocusTree);
    filter_tree(&mut host, "a");
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));
    host.present_current();
    host.dispatch(Action::SwitchPane);
    assert_eq!(host.model().folder(), Some("src"));
    assert_eq!(stepped(&mut host), ["src/a.rs", "src/ca.rs"]);

    host.present_current();
    host.dispatch(Action::FocusTree);
    host.present_current();
    host.dispatch(Action::ClearFilter);
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));
    host.present_current();
    host.dispatch(Action::TreeCollapse);
    assert!(host.model().tree_collapsed.contains("src"));
    host.present_current();
    host.dispatch(Action::SwitchPane);
    assert_eq!(host.model().tree_node().unwrap().path, "src");
    assert_eq!(stepped(&mut host), ["src/a.rs", "src/b.rs", "src/ca.rs"]);
}

/// A folder's diff shows the files the tree's filter keeps, and widens to all of them once the
/// filter clears, so a review key on the folder acts on exactly the files its diff shows.
#[test]
fn a_folders_diff_follows_the_filter() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    filter_tree(&mut host, "src/engine");
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));
    let sections = |model: &Model| -> Vec<String> {
        model
            .rows
            .files
            .iter()
            .map(|section| section.path.clone())
            .collect()
    };
    assert_eq!(sections(host.model()), ["src/engine.rs"]);

    // Cleared, the filter leaves the cursor on the folder, whose diff shows all its files.
    filter_tree(&mut host, "");
    assert_eq!(host.model().tree_node().unwrap().path, "src");
    let all = files_under(host.model(), "src");
    assert_eq!(sections(host.model()), all);

    // A review key acts on exactly the files the folder's diff shows.
    let mut target = host.model().review_target().unwrap();
    let view = host.model().view().unwrap();
    let mut shown: Vec<_> = all
        .iter()
        .flat_map(|path| view.units_of_file(path))
        .collect();
    shown.sort_unstable();
    target.sort_unstable();
    assert_eq!(target, shown);
}

/// A filter that narrows a folder's diff to one file keeps a line of a file it hides from
/// finding the same line number in the file left: a line number names a line only in its file.
#[test]
fn a_hidden_files_line_is_not_found_in_the_file_left() {
    let dir = tempfile::tempdir().unwrap();
    let settings = Settings {
        approved: crate::config::Approved::Shown,
        ..hunks_apart()
    };
    let mut host = Host::open_with(demo(dir.path()), settings);
    let short = Geometry {
        heights: Heights {
            diff: Some(4.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    let settle = |host: &mut Host| {
        host.update(|model| layout_frame(model, short, Instant::now() + scroll::DURATION));
    };
    let head = |row: &rows::Row| row.cells().find_map(|cell| Some(cell.head.as_ref()?.line));
    let sections = |model: &Model| -> Vec<String> {
        model
            .rows
            .files
            .iter()
            .map(|section| section.path.clone())
            .collect()
    };
    let top_head = |model: &Model| {
        let top = scroll::whole_rows(model.diff_scroll.offset());
        model.rows.row_on_screen(top).as_ref().and_then(head)
    };
    let folder = folder_at(host.model(), "config");
    host.update(|model| model.tree_move_to(folder));
    settle(&mut host);
    let model = host.model();
    assert_eq!(
        sections(model),
        ["config/rules.lua", "config/settings.json"]
    );
    // A line of the approved settings.json whose number rules.lua shows too.
    let rows = &model.rows.all_rows();
    let (top, number) = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.file == 1)
        .find_map(|(index, row)| {
            let number = head(row)?;
            let in_rules = rows
                .iter()
                .any(|other| other.file == 0 && head(other) == Some(number));
            in_rules.then_some((index, number))
        })
        .expect("both files show a line of the same number");
    let screen = model.rows.screen_rows(top).start;
    host.update(|model| model.drag_list_to(List::Diff, scroll::rows(screen)));
    settle(&mut host);
    assert_eq!(top_head(host.model()), Some(number));

    host.dispatch(Action::ToggleNeedsReview);
    settle(&mut host);
    let model = host.model();
    assert_eq!(model.folder(), Some("config"));
    assert_eq!(sections(model), ["config/rules.lua"]);
    assert_ne!(
        top_head(model),
        Some(number),
        "rules.lua's line of that number is another line"
    );
}

/// Types `query` into the tree's `/` filter as the reviewer does, and keeps it with Enter;
/// an empty query clears it.
fn filter_tree(host: &mut Host, query: &str) {
    host.present_current();
    host.dispatch(Action::OpenFind);
    host.update(|model| model.edit_field(Field::Filter, query));
    host.update(|model| model.submit_field(Field::Filter));
}

/// The files the visible tree shows, in tree order.
fn shown_files(model: &Model) -> Vec<String> {
    model
        .visible_tree()
        .iter()
        .map(|&index| &model.tree[index])
        .filter(|node| node.kind == NodeKind::File)
        .map(|node| node.path.clone())
        .collect()
}

/// The tree's files, in tree order, that need review (`true`) or are done.
fn files_needing_review(model: &Model, needing: bool) -> Vec<String> {
    model
        .tree
        .iter()
        .filter(|node| {
            node.kind == NodeKind::File
                && state::Progress::of(&node.counts).needs_attention() == needing
        })
        .map(|node| node.path.clone())
        .collect()
}

/// The paths of the file sections the diff shows.
fn sections(model: &Model) -> Vec<String> {
    model
        .rows
        .files
        .iter()
        .map(|section| section.path.clone())
        .collect()
}

/// `O` narrows the tree to the files that still need review, keeping their folders open
/// whatever the folds, which fold keys leave alone, and counts the files it hides; `O` again
/// shows every file with the folds as they were and the cursor where it was.
#[test]
fn the_tree_shows_only_the_files_that_need_review() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));
    host.present_current();
    host.dispatch(Action::TreeCollapse);
    let folded = host.model().visible_tree();
    let done = files_needing_review(host.model(), false);
    assert!(
        done.iter().any(|path| path.starts_with("src/")),
        "the demo approved files of src/: {done:?}"
    );

    host.dispatch(Action::ToggleNeedsReview);
    let model = host.model();
    assert!(model.needs_review());
    assert_eq!(shown_files(model), files_needing_review(model, true));
    assert_eq!(model.review_hidden(), done.len());
    assert!(model.tree_collapsed.contains("src"), "the fold is kept");
    assert!(
        shown_files(model)
            .iter()
            .any(|path| path.starts_with("src/")),
        "the folded folder shows its files that need review"
    );
    assert_eq!(model.tree_node().unwrap().path, "src");
    assert!(!model.folded(&model.tree[model.visible_tree()[model.tree_cursor]]));

    // A fold key changes no saved fold while the tree is filtered, and says so.
    host.present_current();
    host.dispatch(Action::Activate);
    let model = host.model();
    assert_eq!(model.status(), "Folders stay open while filtering");
    assert!(model.tree_collapsed.contains("src"));
    // So does a double click on the folder, which still copies its name.
    let src_row = model.tree_cursor;
    host.update(|model| model.show_text(Pane::Tree, from_top(drawn_tree(model))));
    click_times(&mut host, &around_press(Pane::Tree, src_row, 2), 2);
    assert_eq!(host.copied.last().map(String::as_str), Some("src"));
    assert_eq!(host.model().status(), "Folders stay open while filtering");

    host.dispatch(Action::ToggleNeedsReview);
    let model = host.model();
    assert!(!model.needs_review());
    assert_eq!(model.visible_tree(), folded, "the folds show again");
    assert_eq!(model.review_hidden(), 0);
    assert_eq!(model.tree_node().unwrap().path, "src");

    // A jump that clears `/` alone, `O` staying, keeps the saved fold of its folder.
    host.dispatch(Action::ToggleNeedsReview);
    filter_tree(&mut host, "tools/");
    host.update(|model| model.show_file("src/engine.rs"));
    let model = host.model();
    assert_eq!(model.filter_query(), None);
    assert!(model.needs_review());
    assert!(model.tree_collapsed.contains("src"));
}

/// The review filter combines with `/`: the tree shows the files that match the query and need
/// review, and counts the matching ones it hides.
/// A jump to an approved file, as from the file finder, clears the review filter.
#[test]
fn the_review_filter_combines_with_the_path_filter() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    filter_tree(&mut host, "SRC/");
    host.dispatch(Action::ToggleNeedsReview);
    let model = host.model();
    let under_src = |paths: Vec<String>| -> Vec<String> {
        paths
            .into_iter()
            .filter(|path| path.starts_with("src/"))
            .collect()
    };
    assert_eq!(
        shown_files(model),
        under_src(files_needing_review(model, true))
    );
    let hidden = under_src(files_needing_review(model, false));
    assert_ne!(hidden.len(), 0);
    assert_eq!(model.review_hidden(), hidden.len());

    // A jump to an approved file clears the review filter.
    host.update(|model| model.show_file(&hidden[0]));
    let model = host.model();
    assert!(!model.needs_review());
    assert_eq!(model.tree_node().unwrap().path, hidden[0]);
}

/// A file approved under the cursor stays, counted as shown, until the cursor leaves it: then
/// it goes, and the cursor and the diff are on the file moved to; a refused mark brings the
/// file back.
#[cfg(unix)]
#[test]
fn an_approved_file_stays_until_the_cursor_leaves_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::ToggleNeedsReview);
    let hidden = host.model().review_hidden();
    host.update(|model| model.show_file("android/LedgerBridge.java"));
    host.settle();
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let shown =
        |model: &Model| shown_files(model).contains(&"android/LedgerBridge.java".to_owned());
    assert!(shown(host.model()), "the approved file stays");
    assert_eq!(host.model().review_hidden(), hidden, "it counts as shown");

    // Moved off before its mark is saved, it goes.
    host.dispatch(Action::TreeDown);
    let model = host.model();
    assert!(!shown(model), "it goes");
    assert_eq!(model.review_hidden(), hidden + 1);
    assert_eq!(model.tree_node().unwrap().path, "android/Main.kt");
    assert_eq!(model.selected.as_deref(), Some("android/Main.kt"));

    // The engine refuses the mark, which brings the file back.
    let data = data_dir(&host);
    set_writable(&data, false);
    host.settle();
    set_writable(&data, true);
    let model = host.model();
    assert!(shown(model), "the refused mark brings it back");
    assert_eq!(model.tree_node().unwrap().path, "android/Main.kt");
    assert_eq!(sections(model), ["android/Main.kt"]);
}

/// Approves the file under the tree cursor, which shows, and saves the mark.
fn approve_in_tree(host: &mut Host, path: &str) {
    host.update(|model| model.show_file(path));
    host.settle();
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
}

/// Rows that change above the cursor, as when files need review again, leave the cursor on its
/// file at its row on screen.
#[test]
fn rows_changing_above_the_cursor_keep_its_row() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::ToggleNeedsReview);
    host.update(|model| model.show_file("web/view.tsx"));
    lay_out(&mut host);
    let screen_row = |model: &Model| scroll::rows(model.tree_cursor) - model.tree_scroll.offset();
    let row = screen_row(host.model());
    assert!(host.model().tree_scroll.offset() > 0.0, "the tree scrolls");
    let rows = host.model().visible_tree().len();

    // The automatically approved files need review once marks alone decide.
    host.update(|model| model.set_policy(review_core::ReviewPolicy::MARKS_ONLY));
    let model = host.model();
    assert!(model.visible_tree().len() > rows, "rows came back");
    assert_eq!(model.tree_node().unwrap().path, "web/view.tsx");
    assert!((screen_row(model) - row).abs() < f64::EPSILON);
}

/// A file approved under the cursor stays, with the review filter on, through a switch to a
/// newer revision that keeps it approved and through `/` queries that match it, and goes with
/// one that does not.
#[test]
fn an_approved_file_stays_through_revisions_and_queries() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::ToggleNeedsReview);
    approve_in_tree(&mut host, "android/Main.kt");
    prepare(
        &DemoPaths::under(dir.path()),
        &fixture_dir(),
        DemoRequest::UpTo(RevisionNumber::new(2).unwrap()),
    )
    .unwrap();
    host.present_current();
    host.dispatch(Action::Refresh);
    host.settle();
    host.present_current();
    host.dispatch(Action::Refresh);
    host.settle();
    let model = host.model();
    assert_eq!(model.snapshot.as_ref().unwrap().revision.get(), 2);
    assert!(model.needs_review(), "the filter stays on");
    assert!(
        files_needing_review(model, false).contains(&"android/Main.kt".to_owned()),
        "the approval carried over"
    );
    assert_eq!(model.tree_node().unwrap().path, "android/Main.kt");
    assert_eq!(sections(model), ["android/Main.kt"]);

    filter_tree(&mut host, "Main");
    assert_eq!(host.model().tree_node().unwrap().path, "android/Main.kt");
    filter_tree(&mut host, "android/");
    assert_eq!(host.model().tree_node().unwrap().path, "android/Main.kt");
    filter_tree(&mut host, "Ledger");
    let model = host.model();
    assert_eq!(shown_files(model), ["android/LedgerBridge.java"]);
    assert_eq!(model.tree_node().unwrap().path, "android/LedgerBridge.java");
    assert_eq!(sections(model), ["android/LedgerBridge.java"]);
}

/// A click on a folder below a file approved under the cursor lands on that folder, though the
/// file goes from the rows above it; the folder's diff shows only its files that need review,
/// and Space does not mark the folder whole, which would mark the hidden ones too.
#[test]
fn a_folder_clicked_shows_and_marks_only_the_files_that_need_review() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::ToggleNeedsReview);
    approve_in_tree(&mut host, "android/Main.kt");
    let model = host.model();
    let position = folder_at(model, "src");
    let index = model.visible_tree()[position];
    host.update(|model| model.click_tree_row(position, index, 1));
    host.settle();
    let model = host.model();
    assert!(!shown_files(model).contains(&"android/Main.kt".to_owned()));
    assert_eq!(model.tree_node().unwrap().path, "src");
    assert_eq!(model.folder(), Some("src"));
    let wanted: Vec<String> = files_needing_review(model, true)
        .into_iter()
        .filter(|path| review_core::tree::is_under(path, "src"))
        .collect();
    assert_ne!(wanted.len(), files_under(model, "src").len());
    assert_eq!(sections(model), wanted);

    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let model = host.model();
    assert_eq!(model.pending.len(), 0, "nothing is marked");
    assert_eq!(model.status(), "Not marked: approved files are hidden (O)");
}

/// Filters that leave no file show no diff and say why, and rows that show again come with the
/// diff of the file under the cursor: after erasing a query that matched nothing, typed in the
/// field as the reviewer does, or turning the review filter off.
#[test]
fn filters_that_leave_no_file_say_so() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    // No path holds a tilde.
    host.dispatch(Action::OpenFind);
    host.update(|model| model.edit_field(Field::Filter, "~"));
    assert_eq!(host.model().selected, None);
    assert_eq!(
        card(host.model()).map(|(title, _)| title).as_deref(),
        Some("No files match the filter")
    );
    host.update(|model| model.edit_field(Field::Filter, ""));
    host.update(|model| model.submit_field(Field::Filter));
    host.settle();
    let model = host.model();
    let file = model.tree_node().unwrap();
    assert_eq!(file.kind, NodeKind::File);
    assert_eq!(sections(model), std::slice::from_ref(&file.path));

    let done = files_needing_review(host.model(), false);
    filter_tree(&mut host, &done[0]);
    assert_eq!(host.model().selected.as_deref(), Some(done[0].as_str()));
    host.dispatch(Action::ToggleNeedsReview);
    let model = host.model();
    assert!(model.visible_tree().is_empty());
    assert_eq!(model.selected, None);
    assert_eq!(model.rows.row_count(), 0);
    assert_eq!(
        card(model).map(|(title, _)| title).as_deref(),
        Some("No files match the filters")
    );

    // Off again, the cursor and the diff are back on the file they left.
    host.dispatch(Action::ToggleNeedsReview);
    host.settle();
    let model = host.model();
    assert_eq!(shown_files(model), [done[0].clone()]);
    assert_eq!(model.tree_node().unwrap().path, done[0]);
    assert_eq!(model.selected.as_deref(), Some(done[0].as_str()));
    assert_eq!(sections(model), [done[0].clone()]);
}

/// Once no file needs review, the tree says so and the diff shows no file; when edits on disk
/// make files need review again, the first of them is selected and shows at once, never one a
/// stale cursor points at, though the file the cursor left is gone.
#[test]
fn an_empty_tree_comes_back_at_its_first_file() {
    let dir = tempfile::tempdir().unwrap();
    let paths = ["src/a.rs", "src/b.rs", "src/c.rs"];
    let (before, after) = (two_hunks("1", "2"), two_hunks("one", "two"));
    let base: Vec<(&str, &str)> = paths.iter().map(|&path| (path, before.as_str())).collect();
    let worktree: Vec<(&str, &str)> = paths.iter().map(|&path| (path, after.as_str())).collect();
    let (review, repo) = worktree_review_of(dir.path(), &base, &worktree);
    let mut host = Host::open(review);
    for path in paths {
        approve_in_tree(&mut host, path);
    }
    host.dispatch(Action::ToggleNeedsReview);
    let model = host.model();
    assert!(model.visible_tree().is_empty());
    assert_eq!(model.review_hidden(), 3);
    assert_eq!(model.selected, None);
    assert_eq!(
        card(model).map(|(title, _)| title).as_deref(),
        Some("No files need review")
    );

    // The cursor left c.rs, which is reverted and gone; a.rs and b.rs need review again.
    std::fs::write(repo.join("src/c.rs"), &before).unwrap();
    std::fs::write(repo.join("src/a.rs"), two_hunks("uno", "two")).unwrap();
    std::fs::write(repo.join("src/b.rs"), two_hunks("uno", "two")).unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    let model = host.model();
    assert_eq!(shown_files(model), ["src/a.rs", "src/b.rs"]);
    assert_eq!(model.tree_node().unwrap().path, "src/a.rs");
    assert_eq!(model.selected.as_deref(), Some("src/a.rs"));
    assert_eq!(sections(model), ["src/a.rs"]);
}

/// An approved file the review filter hides comes back when an edit on disk changes it, and
/// the reviewer stays on the file they were on.
#[test]
fn an_edited_approved_file_comes_back_beside_the_selection() {
    let dir = tempfile::tempdir().unwrap();
    let (before, after) = (two_hunks("1", "2"), two_hunks("one", "two"));
    let (review, repo) = worktree_review_of(
        dir.path(),
        &[("a.rs", &before), ("b.rs", &before)],
        &[("a.rs", &after), ("b.rs", &after)],
    );
    let mut host = Host::open(review);
    host.dispatch(Action::ToggleNeedsReview);
    host.update(|model| model.show_file("a.rs"));
    host.settle();
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    host.dispatch(Action::TreeDown);
    host.settle();
    let model = host.model();
    assert_eq!(shown_files(model), ["b.rs"]);
    assert_eq!(model.review_hidden(), 1);

    edit_and_capture(&mut host, &repo, "uno", "two");
    let model = host.model();
    assert_eq!(
        shown_files(model),
        ["a.rs", "b.rs"],
        "a.rs needs review again"
    );
    assert_eq!(model.review_hidden(), 0);
    assert_eq!(model.selected.as_deref(), Some("b.rs"));
    assert_eq!(model.tree_node().unwrap().path, "b.rs");
    assert_eq!(sections(model), ["b.rs"]);
}

/// Turns `O` on with the tree cursor on the folder whose diff shows, and approves its
/// `hunks` hunks one after another from its diff.
fn finish_under_o(host: &mut Host, hunks: usize) {
    host.present_current();
    host.dispatch(Action::FocusTree);
    host.dispatch(Action::ToggleNeedsReview);
    host.present_current();
    host.dispatch(Action::SwitchPane);
    lay_out(host);
    for _ in 0..hunks {
        settle_scroll(host);
        host.review_frame();
        host.dispatch(Action::ToggleApprove);
    }
    host.settle();
}

/// Under `O`, the files a folder's diff shows stay while the tree cursor is on the folder,
/// approved or not, as an approved file under the cursor does: approving the folder's last
/// hunk keeps the cursor and the diff on it. Once the cursor leaves, the files done hide and
/// the diff shows the file the cursor is on, so no key marks a file the tree hides.
#[test]
fn a_folder_done_under_o_stays_until_the_cursor_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_host(dir.path(), &["src/a.rs", "src/b.rs", "z.rs"]);
    finish_under_o(&mut host, 4);
    let model = host.model();
    assert_eq!(model.mode, Mode::Diff);
    assert_eq!(model.tree_node().unwrap().path, "src");
    assert_eq!(model.folder(), Some("src"));
    assert_eq!(shown_files(model), ["src/a.rs", "src/b.rs", "z.rs"]);
    assert_eq!(model.status(), "");

    // Down to a.rs, which stays while the cursor is on it, and on to z.rs.
    host.present_current();
    host.dispatch(Action::FocusTree);
    host.present_current();
    host.dispatch(Action::TreeDown);
    assert_eq!(shown_files(host.model()), ["src/a.rs", "z.rs"]);
    assert_eq!(host.model().shown_file(), Some("src/a.rs"));
    host.present_current();
    host.dispatch(Action::TreeDown);
    let model = host.model();
    assert_eq!(shown_files(model), ["z.rs"]);
    assert_eq!(model.tree_node().unwrap().path, "z.rs");
    assert_eq!((model.folder(), model.shown_file()), (None, Some("z.rs")));
    host.present_current();
    host.dispatch(Action::SwitchPane);
    let units = host.model().review_target().unwrap();
    let view = host.model().view().unwrap();
    assert!(
        units
            .iter()
            .all(|&unit| view.file(unit).unwrap().display_path() == "z.rs")
    );
}

/// `n` from a folder's diff done under `O` goes on past the folder's files to the next file,
/// and lets them go, so none of them can be opened again by another `n`.
#[test]
fn n_from_a_folder_done_under_o_lets_its_files_go() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_host(dir.path(), &["src/a.rs", "src/b.rs", "z.rs"]);
    finish_under_o(&mut host, 4);
    assert_eq!(shown_files(host.model()), ["src/a.rs", "src/b.rs", "z.rs"]);
    host.present_current();
    host.dispatch(Action::NextFile);
    let model = host.model();
    assert_eq!(model.tree_node().unwrap().path, "z.rs");
    assert_eq!((model.folder(), model.shown_file()), (None, Some("z.rs")));
    assert_eq!(shown_files(model), ["z.rs"]);
    host.present_current();
    host.dispatch(Action::NextFile);
    assert_eq!(host.model().shown_file(), Some("z.rs"));
}

/// `R` to a revision that changes only another folder keeps a folder done under `O`, with its
/// files, the tree cursor and the diff on it.
#[test]
fn a_revision_switch_keeps_a_folder_done_under_o() {
    let dir = tempfile::tempdir().unwrap();
    let (before, after) = (two_hunks("1", "2"), two_hunks("one", "two"));
    let files = ["src/a.rs", "src/b.rs", "lib/z.rs"];
    let base: Vec<(&str, &str)> = files.iter().map(|&path| (path, before.as_str())).collect();
    let head: Vec<(&str, &str)> = files.iter().map(|&path| (path, after.as_str())).collect();
    let review = review_of(dir.path(), &base, &head);
    let mut host = Host::open_with(review, hunks_apart());
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));
    finish_under_o(&mut host, 4);
    assert_eq!(host.model().tree_node().unwrap().path, "src");

    let repo = dir.path().join("repo");
    std::fs::write(repo.join("lib/z.rs"), two_hunks("uno", "two")).unwrap();
    git_in(&repo, &["commit", "--quiet", "--all", "-m", "again"]);
    host.present_current();
    host.dispatch(Action::Refresh);
    host.settle();
    host.present_current();
    host.dispatch(Action::Refresh);
    host.settle();
    let model = host.model();
    assert_eq!(model.snapshot.as_ref().unwrap().revision.get(), 2);
    assert_eq!(model.mode, Mode::Diff);
    assert_eq!(model.tree_node().unwrap().path, "src");
    assert_eq!(model.folder(), Some("src"));
    assert_eq!(shown_files(model), ["lib/z.rs", "src/a.rs", "src/b.rs"]);
}

/// A file opened from a folder's diff while its text is read opens only while the keys stay
/// where it was opened: `=` and then Esc to the files, and the text landing opens nothing.
#[test]
fn an_opening_left_for_the_files_never_takes_the_keys_back() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_host(dir.path(), &["src/a.rs", "src/b.rs"]);
    select_shown(&mut host, 3);
    host.update(|model| model.blobs.texts.clear());
    host.dispatch(Action::ToggleBuffer);
    assert!(host.model().rows.is_empty(), "b.rs waits for its text");
    host.dispatch(Action::FocusTree);
    host.settle();
    let model = host.model();
    assert_eq!(model.mode, Mode::Tree);
    assert!(model.buffer.is_none());
    assert_eq!(model.tree_node().unwrap().path, "src/b.rs");
}

/// A capture of the working tree keeps the folder's diff the reviewer is in, with the tree
/// cursor on the folder and the hunk they were on selected.
#[test]
fn a_capture_keeps_the_folders_diff() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = folder_host(dir.path(), &["src/a.rs", "src/b.rs"]);
    assert!(host.model().following());
    select_shown(&mut host, 3);
    std::fs::write(repo.join("src/a.rs"), two_hunks("uno", "two")).unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    let model = host.model();
    assert_eq!(model.mode, Mode::Diff);
    assert_eq!(model.folder(), Some("src"));
    assert_eq!(model.tree_node().unwrap().path, "src");
    assert_eq!(
        (model.hunk().unwrap(), hunk_file(model).as_str()),
        (3, "src/b.rs")
    );
    assert!(
        model
            .rows
            .all_rows()
            .iter()
            .any(|row| row.cells().any(|cell| cell.text.contains("uno"))),
        "the capture shows"
    );
}

/// `R` switching to a newer revision keeps the folder's diff the reviewer is in, at its first
/// hunk that needs the reviewer.
#[test]
fn a_revision_switch_keeps_the_folders_diff() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));
    host.present_current();
    host.dispatch(Action::SwitchPane);
    folder_search(&mut host, "reconcile");
    assert!(host.model().current_match().is_some());
    host.present_current();
    host.dispatch(Action::ToggleScrollMode);
    assert!(host.model().scrolled_from.is_some());
    prepare(
        &DemoPaths::under(dir.path()),
        &fixture_dir(),
        DemoRequest::UpTo(RevisionNumber::new(2).unwrap()),
    )
    .unwrap();
    host.present_current();
    host.dispatch(Action::Refresh);
    host.settle();
    host.present_current();
    host.dispatch(Action::Refresh);
    host.settle();
    let model = host.model();
    assert_eq!(model.snapshot.as_ref().unwrap().revision.get(), 2);
    assert_eq!(model.mode, Mode::Diff);
    assert_eq!(model.folder(), Some("src"));
    assert_eq!(model.tree_node().unwrap().path, "src");
    assert_eq!(sections(model), files_under(model, "src"));
    assert!(model.hunk().is_some());
    assert_eq!(model.hunk(), model.first_review_hunk());
    assert!(model.current_match().is_none());
    assert!(model.scrolled_from.is_none());
    host.present_current();
    host.dispatch(Action::FocusTree);
    assert!(
        host.model().current_match().is_none(),
        "Escape ignores the old match"
    );
    host.present_current();
    host.dispatch(Action::NextFile);
    assert_eq!(host.model().search_of(Mode::Diff).unwrap().current, Some(0));
}

/// A file of a folder's diff whose hunks the reviewer folded still needs review: approving the
/// other file's last hunk says so, never that the folder is done.
#[test]
fn a_folded_file_still_needs_review_in_a_folders_diff() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = folder_host(dir.path(), &["src/a.rs", "src/z.rs"]);
    for hunk in [3, 2] {
        select_shown(&mut host, hunk);
        host.dispatch(Action::ToggleFold);
    }
    let model = host.model();
    assert_eq!(model.rows.hunks.len(), 2, "z.rs folds to its path");
    for hunk in [0, 1] {
        select_shown(&mut host, hunk);
        host.review_frame();
        host.dispatch(Action::ToggleApprove);
    }
    assert_eq!(host.model().status(), "Folded hunks left to review");
}

/// Enter and `=` on a hunk of a file whose text is still being read open the file at that hunk
/// once its text lands.
#[test]
fn a_folders_file_opens_at_its_hunk_once_its_text_lands() {
    let dir = tempfile::tempdir().unwrap();
    for buffer in [false, true] {
        let (mut host, _) = folder_host(
            dir.path().join(buffer.to_string()).as_path(),
            &["src/a.rs", "src/b.rs"],
        );
        select_shown(&mut host, 3);
        let unit = host.model().hunk_units()[0];
        host.update(|model| model.blobs.texts.clear());
        host.dispatch(if buffer {
            Action::ToggleBuffer
        } else {
            Action::Activate
        });
        let model = host.model();
        assert_eq!(model.shown_file(), Some("src/b.rs"));
        assert!(model.rows.is_empty(), "b.rs waits for its text");
        host.dispatch(Action::ToggleWrap);
        host.settle();
        let model = host.model();
        assert_eq!(model.hunk_units(), [unit]);
        if buffer {
            assert_eq!(model.mode, Mode::Buffer);
            let buffer = model.buffer.as_ref().unwrap();
            assert_eq!(buffer.line(buffer.cursor.row).trim(), "two");
        } else {
            assert_eq!(model.mode, Mode::Diff);
            assert!(target_hunk_shows(model));
        }
    }
}

/// Hiding the files from a folder gives its diff the keys, as Tab does.
#[test]
fn leaving_the_tree_from_a_folder_focuses_its_diff() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));
    lay_out(&mut host);
    assert_eq!(host.model().folder(), Some("src"));
    host.dispatch(Action::ToggleSidebar);
    let model = host.model();
    assert_eq!(model.mode, Mode::Diff);
    assert_eq!(model.folder(), Some("src"));
    assert_eq!(model.tree_node().unwrap().path, "src");
}

/// A notch of the wheel scrolls its rows; notches kept coming fast scroll further, and a
/// precise scroll, such as a touchpad's, always scrolls exactly its rows.
#[test]
fn the_wheel_builds_momentum_in_the_diff() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("scheduler.rs"));
    lay_out(&mut host);
    host.update(|model| model.drag_list_to(List::Diff, 0.0));
    let start = Instant::now();
    let notch = |host: &mut Host, at: Instant| {
        let before = host.model().diff_scroll.offset();
        host.update(|model| model.wheel_list(List::Diff, Wheel::Notches { rows: 3.0, at }));
        host.model().diff_scroll.offset() - before
    };
    assert!((notch(&mut host, start) - 3.0).abs() < f64::EPSILON);
    let mut last = 0.0;
    for step in 1..20 {
        last = notch(&mut host, start + Duration::from_millis(20 * step));
    }
    assert!(last > 6.0, "a fast wheel scrolls further: {last}");
    let before = host.model().diff_scroll.offset();
    host.update(|model| model.wheel_list(List::Diff, Wheel::Precise(3.0)));
    assert!((host.model().diff_scroll.offset() - before - 3.0).abs() < f64::EPSILON);
}

/// A desktop wheel's notch glides the diff and the files pane to its rows over the frames of
/// one eased scroll, never jumping, and stops at either end of the list, past-end rows included;
/// a touchpad's pixels move them at once, by fractions of a row.
#[test]
fn notches_glide_in_the_diff_and_the_tree() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    host.update(|model| model.show_file("scheduler.rs"));
    // A short files pane, so the tree scrolls too.
    let window = Geometry {
        heights: Heights {
            tree: Some(5.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    let frame =
        |host: &mut Host, now: Instant| host.update(|model| layout_frame(model, window, now));
    let start = Instant::now();
    frame(&mut host, start);
    for list in [List::Diff, List::Tree] {
        let offset = |host: &Host| host.model().list_scroll(list).unwrap().offset();
        let end = {
            let model = host.model();
            crate::frame::max_offset(model.scroll_rows(list), model.grid().viewports.of(list))
        };
        assert!(end > 6.0, "{list:?} scrolls: {end}");
        host.update(|model| model.drag_list_to(list, 0.0));
        let at = start + Duration::from_secs(1);
        host.update(|model| model.wheel_list(list, Wheel::Glide { rows: 3.0, at }));
        assert_eq!(offset(&host), 0.0, "{list:?}: the notch does not jump");
        frame(&mut host, at + scroll::DURATION / 3);
        let midway = offset(&host);
        assert!(midway > 0.0 && midway < 3.0, "{list:?}: {midway}");
        frame(&mut host, at + scroll::DURATION);
        assert_eq!(offset(&host), 3.0, "{list:?}");

        host.update(|model| model.wheel_list(list, Wheel::Precise(0.25)));
        assert_eq!(offset(&host), 3.25, "{list:?}: a touchpad moves at once");

        let at = start + Duration::from_secs(3);
        host.update(|model| model.wheel_list(list, Wheel::Glide { rows: -30.0, at }));
        frame(&mut host, at + scroll::DURATION);
        assert_eq!(offset(&host), 0.0, "{list:?}: the top");
        let at = start + Duration::from_secs(5);
        host.update(|model| model.wheel_list(list, Wheel::Glide { rows: 9999.0, at }));
        frame(&mut host, at + scroll::DURATION);
        assert_eq!(offset(&host), end, "{list:?}: the end");
    }
}

/// A key that moves the tree cursor while the files pane glides keeps the row it reveals: the
/// glide ends and never resumes over it. The model counts as busy while the pane glides.
#[test]
fn a_key_mid_glide_keeps_the_revealed_row() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    let window = Geometry {
        heights: Heights {
            tree: Some(5.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    let frame =
        |host: &mut Host, now: Instant| host.update(|model| layout_frame(model, window, now));
    let start = Instant::now();
    frame(&mut host, start);
    host.update(|model| model.tree_move_to(0));
    frame(&mut host, start);
    let at = start + Duration::from_secs(1);
    host.update(|model| model.wheel_list(List::Tree, Wheel::Glide { rows: 30.0, at }));
    frame(&mut host, at + scroll::DURATION / 4);
    assert!(host.model().tree_scroll.offset() > 1.0);
    assert!(host.model().busy(), "the files pane glides");
    host.dispatch(Action::TreeDown);
    // A notch before the next frame still gives way to the reveal the key queued.
    let notch = at + scroll::DURATION / 4;
    host.update(|model| {
        model.wheel_list(
            List::Tree,
            Wheel::Glide {
                rows: 3.0,
                at: notch,
            },
        );
    });
    let cursor = host.model().tree_cursor;
    for later in [2, 4, 10] {
        frame(&mut host, at + scroll::DURATION * later / 4);
        let model = host.model();
        let viewport = model.grid().viewports.tree;
        assert!(
            scroll::shows(&(cursor..cursor + 1), model.tree_scroll.offset(), viewport),
            "{later}: row {cursor} at {}",
            model.tree_scroll.offset()
        );
    }
    assert!(!host.model().tree_scroll.animating());
}

/// `f` switches between the whole file and hunks apart wherever `v` does.
#[test]
fn f_switches_the_view() {
    let (bindings, _) = keymap::keymap(&BTreeMap::new());
    for area in [Area::Tree, Area::Diff] {
        assert!(
            bindings.iter().any(|binding| binding.action == "ToggleView"
                && binding.area == area
                && binding.keys.iter().any(|key| key == "f")),
            "{area:?}"
        );
    }
}

/// A click on a change in a folder's diff gives the folder's diff the keys with the change
/// clicked selected.
#[test]
fn a_click_in_a_folders_diff_selects_the_change_clicked() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    let folders: Vec<usize> = (0..host.model().visible_tree().len())
        .filter(|&position| {
            let model = host.model();
            model.tree[model.visible_tree()[position]].kind == NodeKind::Directory
        })
        .collect();
    // A folder whose diff has a changed line of a file after its first.
    let (row, unit) = folders
        .into_iter()
        .find_map(|position| {
            host.update(|model| model.tree_move_to(position));
            let model = host.model();
            model
                .rows
                .all_rows()
                .iter()
                .enumerate()
                .find_map(|(index, row)| {
                    row.hunk?;
                    let later = row.file > 0;
                    let changed = row.cells().next().is_some_and(|cell| {
                        matches!(cell.kind, rows::RowKind::Added | rows::RowKind::Removed)
                    });
                    (later && changed).then_some((index, row.unit))
                })
        })
        .expect("a folder's diff has a changed line of a later file");
    lay_out(&mut host);
    host.update(|model| model.drag_list_to(List::Diff, scroll::rows(row) - 5.0));
    lay_out(&mut host);
    let model = host.model();
    assert!(
        scroll::shows(
            &(row..row + 1),
            model.diff_scroll.offset(),
            model.grid().viewports.diff
        ),
        "the row clicked is on screen"
    );
    let folder = model.folder().map(str::to_owned);
    host.update(|model| model.press_text(text_press(row, 0)));
    let model = host.model();
    assert_eq!(model.mode, Mode::Diff);
    assert_eq!(model.folder(), folder.as_deref());
    assert!(
        model.hunk_units().contains(&unit),
        "the change clicked is selected"
    );
}

/// A press in the blank space below a diff's last row presses nothing: neither the last file
/// of a folder's diff nor the last hunk of a file's, which front ends find the place of.
#[test]
fn a_press_below_the_last_row_presses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), whole_file());
    let folder = (0..host.model().visible_tree().len())
        .find(|&position| {
            let model = host.model();
            model.tree[model.visible_tree()[position]].kind == NodeKind::Directory
        })
        .unwrap();
    host.update(|model| model.tree_move_to(folder));
    lay_out(&mut host);
    // The place a front end finds below the last row: on the last row, past the rows pressed.
    let below = |model: &Model| {
        let rows = model.list_rows(List::Diff);
        TextPress {
            screen: rows,
            ..text_press(rows - 1, 0)
        }
    };
    let press = below(host.model());
    host.update(|model| model.press_text(press));
    let model = host.model();
    assert_eq!(model.mode, Mode::Tree);
    assert!(model.folder().is_some(), "the folder's diff still shows");

    host.update(|model| model.show_file("server.go"));
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::FirstHunk);
    lay_out(&mut host);
    let press = below(host.model());
    host.update(|model| model.press_text(press));
    assert_eq!(
        host.model().hunk().unwrap(),
        0,
        "the last hunk is not selected"
    );
    assert_eq!(host.model().selection(), None);
}

/// The defaults with each hunk apart.
fn hunks_apart() -> Settings {
    let mut settings = settings();
    settings.appearance.applied.view = crate::config::DiffView::Hunks;
    settings
}

/// In the hunks view, fewer than ten unchanged lines between two changes show whole, while a
/// longer stretch folds into a gap row.
#[test]
fn a_few_unchanged_lines_between_changes_show_whole() {
    let dir = tempfile::tempdir().unwrap();
    let text = |changed: &[usize]| -> String {
        let lines: Vec<String> = (0..40)
            .map(|line| {
                if changed.contains(&line) {
                    format!("changed {line}")
                } else {
                    format!("line {line}")
                }
            })
            .collect();
        lines.join("\n") + "\n"
    };
    let base = text(&[]);
    // Changes at lines 2, 11 and 30: eight unchanged lines between the first two, eighteen
    // between the last two.
    let head = text(&[2, 11, 30]);
    let (review, _repo) = worktree_review_of(dir.path(), &[("a.txt", &base)], &[("a.txt", &head)]);
    let mut host = Host::open_with(review, hunks_apart());
    host.update(|model| model.show_file("a.txt"));
    let model = host.model();
    let lines: Vec<usize> = model
        .rows
        .all_rows()
        .iter()
        .filter(|row| row.kind() == rows::RowKind::Context)
        .filter_map(|row| row.cells().next()?.head.as_ref().map(|head| head.line))
        .collect();
    assert!(
        (3..11).all(|line| lines.contains(&line)),
        "the eight lines between the first changes show: {lines:?}"
    );
    let all = model.rows.all_rows();
    let gaps: Vec<&str> = all
        .iter()
        .filter_map(|row| match &row.body {
            rows::Body::Note(note) if note.kind == rows::RowKind::Gap => Some(note.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(gaps, ["12 unchanged lines"], "only the long stretch folds");
}

/// Switching the view keeps the code exactly where it is on screen, also when a row only the
/// hunks view has, a gap of unchanged lines, is at the top.
#[test]
fn switching_the_view_keeps_the_code_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), hunks_apart());
    // A diff ten rows tall, which the demo's files more than fill.
    let short = Geometry {
        heights: Heights {
            diff: Some(10.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    let lay_out = |host: &mut Host| host.update(|model| layout_frame(model, short, Instant::now()));
    host.update(|model| model.show_file("scheduler.rs"));
    lay_out(&mut host);
    // A gap at the top, past the file's start.
    let gap = host
        .model()
        .rows
        .all_rows()
        .iter()
        .enumerate()
        .skip(5)
        .find(|(_, row)| row.kind() == rows::RowKind::Gap)
        .map(|(index, _)| index)
        .expect("scheduler.rs has gaps");
    host.update(|model| model.drag_list_to(List::Diff, scroll::rows(gap)));
    lay_out(&mut host);
    let screen = |model: &Model| -> Vec<Option<usize>> {
        let top = scroll::whole_rows(model.diff_scroll.offset());
        (top..top + 10)
            .map(|row| {
                model
                    .rows
                    .row(row)?
                    .cells()
                    .next()?
                    .head
                    .as_ref()
                    .map(|head| head.line)
            })
            .collect()
    };
    let before = screen(host.model());
    assert_eq!(before[0], None, "the gap is at the top");
    host.dispatch(Action::ToggleView);
    lay_out(&mut host);
    let after = screen(host.model());
    // Every line the hunks view showed below the gap, up to the next row it alone has, is at
    // the same row in the file view.
    for (row, line) in before.iter().enumerate().skip(1) {
        if line.is_none() {
            break;
        }
        assert_eq!(after[row], *line, "row {row}: {before:?} then {after:?}");
    }
}

/// Moving from a folder onto its first file keeps the file's code on the same rows: the empty
/// row a single file's diff starts with stands where the folder's diff names the file.
#[test]
fn a_folder_and_its_first_file_show_the_code_on_the_same_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), hunks_apart());
    let folder = folder_at(host.model(), "android");
    host.update(|model| model.tree_move_to(folder));
    let lines = |model: &Model| -> Vec<Option<usize>> {
        model
            .rows
            .all_rows()
            .iter()
            .take(8)
            .map(|row| row.cells().next()?.head.as_ref().map(|head| head.line))
            .collect()
    };
    let in_folder = lines(host.model());
    assert_eq!(host.model().rows.files.len(), 2, "the folder has two files");
    host.dispatch(Action::TreeDown);
    assert_eq!(host.model().shown_file(), Some("android/LedgerBridge.java"));
    lay_out(&mut host);
    assert!((host.model().diff_scroll.offset()).abs() < f64::EPSILON);
    assert_eq!(lines(host.model()), in_folder);
}

/// A folder's diff of one file shows only the file's header, as the file's own diff does,
/// while a folder of two files shows each file's header in its rows, and the diff's header
/// names the file at its top.
#[test]
fn a_folder_of_one_file_shows_only_the_files_header() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open_with(demo(dir.path()), hunks_apart());
    let header = |model: &Model| {
        let room = crate::paint::Room {
            budget: 160.0,
            cell: 1.0,
            gap: 1.0,
        };
        let palette = crate::paint::Palette::of(model);
        crate::paint::header::file_header(model, &palette, room, 1.0, 0.0, display::cells).unwrap()
    };
    let file_headers = |model: &Model| {
        model
            .rows
            .all_rows()
            .iter()
            .filter(|row| row.kind() == rows::RowKind::FileHeader)
            .count()
    };

    let folder = folder_at(host.model(), "src/generated");
    host.update(|model| model.tree_move_to(folder));
    let model = host.model();
    assert_eq!(model.folder(), Some("src/generated"));
    let shown = header(model);
    assert_eq!(shown.dir.text, "src/generated/");
    assert_eq!(shown.name.text, "schema.rs");
    assert!(
        !header_status(&shown).contains("file"),
        "{:?}",
        shown.status
    );
    assert_eq!(file_headers(model), 0);

    let folder = folder_at(host.model(), "android");
    host.update(|model| model.tree_move_to(folder));
    let model = host.model();
    assert_eq!(model.folder(), Some("android"));
    let shown = header(model);
    assert_eq!(shown.dir.text, "android/");
    assert_eq!(shown.name.text, "LedgerBridge.java");
    assert_eq!(file_headers(model), 2);
}

/// The window over a review of the rewritten statement in `a.rs`, in the hunks view with the
/// diff focused, its re-indented units approved automatically.
fn rewritten_statement(dir: &Path) -> Host {
    let review = review_of(
        dir,
        &[("a.rs", crate::testing::REWRITTEN_BEFORE)],
        &[("a.rs", crate::testing::REWRITTEN_AFTER)],
    );
    let mut host = Host::open_with(review, settings());
    host.update(|model| model.show_file("a.rs"));
    host.settle();
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    host
}

/// The hunks of units proven formatting-only, by index.
fn reformatted_hunks(model: &Model) -> Vec<usize> {
    let view = model.view().unwrap();
    model
        .rows
        .hunks
        .iter()
        .enumerate()
        .filter(|(_, hunk)| view.unit(hunk.unit).unwrap().formatting_only())
        .map(|(index, _)| index)
        .collect()
}

/// A statement rewritten in place reads as one diff: the lines only re-indented between its
/// edits, approved automatically, show in place without a header row of their own, and none
/// folds; each line's sign says what it is, `≈` for reformatting and `~` for an edit shown
/// once, so the two read apart without color too.
#[test]
fn a_rewritten_statement_reads_as_one_diff() {
    use crate::paint::Palette;
    use crate::paint::code::{At, code_cell};
    let dir = tempfile::tempdir().unwrap();
    let host = rewritten_statement(dir.path());
    let model = host.model();
    let reformatted = reformatted_hunks(model);
    assert_eq!(reformatted.len(), 3, "{:?}", model.rows.hunks);
    for &hunk in &reformatted {
        assert_eq!(model.hunk_badge(hunk), Some(rows::Badge::Auto));
        assert!(!model.rows.hunk_notes[hunk].folded, "hunk {hunk} shows");
    }
    // No header row breaks the statement up, nor stands above it.
    assert_eq!(
        screen_rows(model)
            .filter(|(_, row)| row.kind() == rows::RowKind::Header)
            .count(),
        0
    );
    // Each code row's sign, by the text it shows.
    let palette = Palette::of(model);
    let signs: Vec<(String, String)> = screen_rows(model)
        .filter_map(|(index, row)| {
            let cell = row.cells().next()?;
            let at = At {
                line: &row,
                column: Column::Whole,
            };
            let painted = code_cell(
                model,
                &palette,
                at,
                crate::paint::code::frame(model, index, at.line),
                cell,
            );
            Some((painted.sign.text, cell.text.trim().to_owned()))
        })
        .collect();
    let sign_of = |start: &str| {
        signs
            .iter()
            .find(|(_, shown)| shown.starts_with(start))
            .map(|(sign, _)| sign.as_str())
    };
    assert_eq!(sign_of(".returning("), Some("≈"), "{signs:?}");
    assert_eq!(sign_of("show_id,"), Some("≈"), "{signs:?}");
    // The edit between them shows once, its old and new tokens on one line.
    assert_eq!(sign_of(".fetch_one("), Some("~"), "{signs:?}");
}

/// Space, Enter and a click on a line only re-indented within a rewritten statement act on that
/// line's own unit, never on the edits around it: Space takes its automatic approval back, and
/// Enter folds it into a fold row that stands for its lines alone, which Enter and a click show
/// in place again.
#[test]
fn keys_on_a_reformatted_line_act_on_its_unit() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = rewritten_statement(dir.path());
    let hunk = reformatted_hunks(host.model())[1];
    let unit = host.model().rows.hunks[hunk].unit;
    // The unit and screen row of each of the tool's rows for a hunk, by kind.
    let rows_of = |model: &Model, kind: rows::RowKind| {
        screen_rows(model)
            .filter(|(_, row)| row.kind() == kind)
            .map(|(index, row)| (row.unit, index))
            .collect::<Vec<_>>()
    };
    let fold = |host: &mut Host| {
        host.update(|model| model.select_hunk(hunk));
        host.present_current();
        host.dispatch(Action::Activate);
        lay_out(host);
    };

    // Enter folds the unit alone, which the reviewer did, into a fold row; no header row
    // stands for it or for anything after it.
    fold(&mut host);
    assert!(host.model().folds.units.contains(&unit));
    let folded = rows_of(host.model(), rows::RowKind::Fold);
    assert_eq!(
        folded.iter().map(|&(unit, _)| unit).collect::<Vec<_>>(),
        [unit]
    );
    assert_eq!(rows_of(host.model(), rows::RowKind::Header), []);
    assert!(host.model().rows.hunk_notes[hunk].folded);
    // Enter on its fold row shows it in place again.
    host.present_current();
    host.dispatch(Action::Activate);
    lay_out(&mut host);
    assert_eq!(rows_of(host.model(), rows::RowKind::Fold), []);
    assert!(!host.model().rows.hunk_notes[hunk].folded);
    // So does a click on it.
    fold(&mut host);
    let [(_, row)] = rows_of(host.model(), rows::RowKind::Fold)[..] else {
        panic!("one fold row");
    };
    let row = host.model().rows.line_at(row).unwrap();
    host.update(|model| model.open_gap(row));
    lay_out(&mut host);
    assert_eq!(rows_of(host.model(), rows::RowKind::Fold), []);

    // Space marks that unit and no other.
    let others: Vec<_> = host
        .model()
        .rows
        .hunks
        .iter()
        .map(|hunk| hunk.unit)
        .filter(|&other| other != unit)
        .collect();
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    let view = host.model().view().unwrap();
    assert_eq!(view.standing(unit).unwrap(), review_core::Standing::Open);
    for other in others {
        assert_eq!(
            view.standing(other).unwrap(),
            if view.unit(other).unwrap().formatting_only() {
                review_core::Standing::AutoApproved
            } else {
                review_core::Standing::Open
            },
            "{other}"
        );
    }
}

/// Changes since review that share a display hunk read as one diff too: units flagged at one
/// revision and changed at the next show whole, each without a header row between them, and
/// the file's header says why for the selected one. Their rows keep saying they changed since
/// review in their bar, orange, apart from a new change beside them, whose bar is the open
/// one.
#[test]
fn changes_since_review_in_one_display_hunk_show_no_headers() {
    use crate::paint::Palette;
    use crate::paint::code::frame;
    let dir = tempfile::tempdir().unwrap();
    let path = "a.rs";
    let flagged = [10, 12, 14];
    let (review, repo) = worktree_review_of(
        dir.path(),
        &[(path, &statements(&[], "0"))],
        &[(path, &statements(&flagged, "1"))],
    );
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    review
        .mark(&view, &view.units_of_file(path), MarkVerdict::Flagged)
        .unwrap();
    // The flagged lines change again, and the line after them changes for the first time.
    std::fs::write(repo.join(path), statements(&[10, 12, 14, 16], "2")).unwrap();
    review.refresh().unwrap();
    let mut host = Host::open_with(review, settings());
    host.update(|model| model.show_file(path));
    host.settle();
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let model = host.model();
    assert_eq!(model.rows.hunks.len(), 4);
    assert_eq!(
        screen_rows(model)
            .filter(|(_, row)| row.kind() == rows::RowKind::Header)
            .count(),
        0
    );
    let tags: Vec<Option<&str>> = model
        .rows
        .hunk_notes
        .iter()
        .map(|note| note.tag.as_deref())
        .collect();
    let since = Some("changed since flagged in revision 1 · shown whole");
    assert_eq!(tags, [since, since, since, None]);
    // Each changed line's bar, by whether its hunk changed since review.
    let palette = Palette::of(model);
    let bars: Vec<(bool, Option<crate::color::Hsla>)> = screen_rows(model)
        .filter(|(_, row)| {
            row.cells()
                .next()
                .is_some_and(|cell| cell.kind == rows::RowKind::Edited)
        })
        .map(|(index, row)| {
            let hunk = row.hunk.unwrap();
            let color = frame(model, index, &row).bar(&palette).map(|bar| bar.color);
            (tags[hunk].is_some(), color)
        })
        .collect();
    assert_eq!(
        bars,
        [
            (true, Some(palette.changed)),
            (true, Some(palette.changed)),
            (true, Some(palette.changed)),
            (false, Some(palette.open)),
        ]
    );
    assert_ne!(palette.changed, palette.open);
}

/// The window over a working-tree review of `path`, a 60-line function accepted at one
/// revision whose line 16 changed at the next, showing `path`; the directory holds the
/// repository.
fn accepted_then_changed(dir: &Path, path: &str) -> Host {
    accepted_then_edited(dir, path, &[15])
}

/// The window over a working-tree review of `path`, a 60-line function accepted at one
/// revision whose statements `edited` changed at the next, showing `path`; statement `n` is on
/// line `n + 2`, and the directory holds the repository.
fn accepted_then_edited(dir: &Path, path: &str, edited: &[usize]) -> Host {
    accepted_then(
        dir,
        path,
        &statements(edited, "1"),
        &statements(edited, "2"),
    )
}

/// A 60-line function whose statements `edited` assign `label`, the others `0`.
fn statements(edited: &[usize], label: &str) -> String {
    use std::fmt::Write as _;

    let mut text = "fn a() {\n".to_owned();
    for line in 0..60 {
        let value = if edited.contains(&line) { label } else { "0" };
        writeln!(text, "    let v{line} = {value};").unwrap();
    }
    text.push_str("}\n");
    text
}

/// The window over a working-tree review of `path`, `first` accepted at one revision and
/// `second` at the next, showing `path`, beside a new change to `b.rs`; the directory holds
/// the repository.
fn accepted_then(dir: &Path, path: &str, first: &str, second: &str) -> Host {
    accepted_below(dir, path, "", first, second, settings())
}

/// [`accepted_then`] with `above` above the function in every version, base too.
fn accepted_below(
    dir: &Path,
    path: &str,
    above: &str,
    first: &str,
    second: &str,
    settings: Settings,
) -> Host {
    let base = formatdoc! {"
        {above}fn a() {{
        }}
    "};
    let (first, second) = (format!("{above}{first}"), format!("{above}{second}"));
    let (first, second) = (first.as_str(), second.as_str());
    let (review, repo) = worktree_review_of(
        dir,
        &[(path, &base), ("b.rs", "fn b() {}\n")],
        &[(path, first), ("b.rs", "fn b() { b(); }\n")],
    );
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    review
        .mark(&view, &view.units_of_file(path), MarkVerdict::Accepted)
        .unwrap();
    std::fs::write(repo.join(path), second).unwrap();
    review.refresh().unwrap();
    let mut host = Host::open_with(review, settings);
    host.update(|model| model.show_file(path));
    host.settle();
    host
}

/// The head lines each change since review starts at, of the hunks that are one such change.
fn run_lines(model: &Model) -> Vec<usize> {
    model.rows.hunks.iter().filter_map(rows::Hunk::at).collect()
}

/// A long change accepted at one revision whose one line changed at the next shows what changed
/// on top of it, as a new change shows: in the hunks view the hunk is the changed line alone,
/// with the accepted lines around it as context, colored by the head they were accepted in, and
/// the rest folded into gaps.
#[test]
fn a_change_since_review_shows_on_top_of_the_accepted_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_changed(dir.path(), "a.rs");

    let rows = &host.model().rows.all_rows();
    let changed: Vec<&rows::Row> = rows
        .iter()
        .filter(|row| {
            matches!(
                row.kind(),
                rows::RowKind::Edited | rows::RowKind::Removed | rows::RowKind::Added
            )
        })
        .collect();
    let [edited] = changed.as_slice() else {
        panic!("one line changed since the review: {changed:?}");
    };
    assert_eq!(edited.kind(), rows::RowKind::Edited);
    assert_eq!(edited.text(), "    let v15 = 12;");
    // The hunk is the change alone, without a header, so its bar runs along nothing else; the
    // lines around it are the same as reviewed, so they come from the head reviewed then and
    // have no base line.
    let hunk: Vec<rows::RowKind> = rows
        .iter()
        .filter(|row| row.hunk.is_some())
        .map(rows::Row::kind)
        .collect();
    assert_eq!(hunk, [rows::RowKind::Edited]);
    let edited_row = rows
        .iter()
        .position(|row| row.kind() == rows::RowKind::Edited)
        .unwrap();
    let rows::Body::Code(before) = &rows[edited_row - 1].body else {
        panic!("context right above the change");
    };
    assert_eq!(before.text, "    let v14 = 0;");
    assert_eq!(before.base, None);
    assert_eq!(before.reviewed.as_ref().map(|line| line.line), Some(15));
    let gaps: Vec<&str> = rows
        .iter()
        .filter(|row| row.kind() == rows::RowKind::Gap)
        .map(rows::Row::text)
        .collect();
    assert_eq!(gaps, ["13 unchanged lines", "42 unchanged lines"]);
    let reviewed = rows
        .iter()
        .find_map(|row| match &row.body {
            rows::Body::Code(cell) => cell.reviewed,
            rows::Body::Pair(_) | rows::Body::Note(_) => None,
        })
        .expect("the accepted lines know the head they were accepted in");
    let syntax = host.model().folds.syntax.get("a.rs").unwrap();
    assert!(
        syntax.reviewed.contains_key(reviewed.side),
        "the head it was accepted in is highlighted"
    );

    // Opening the gap after the change shows the lines right after it first.
    let gap = host
        .model()
        .rows
        .all_rows()
        .iter()
        .rposition(|row| row.kind() == rows::RowKind::Gap)
        .unwrap();
    host.update(|model| model.open_gap(gap));
    let all = host.model().rows.all_rows();
    let after: Vec<&str> = all
        .iter()
        .skip_while(|row| row.kind() != rows::RowKind::Edited)
        .skip(1)
        .take(4)
        .map(rows::Row::text)
        .collect();
    assert_eq!(
        after,
        [
            "    let v16 = 0;",
            "    let v17 = 0;",
            "    let v18 = 0;",
            "    let v19 = 0;"
        ]
    );
}

/// In the file view, a change since review shows every line, and its hunk, bar and stop are the
/// changed line alone.
#[test]
fn a_change_since_review_is_selected_at_the_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_changed(dir.path(), "a.rs");

    host.dispatch(Action::ToggleView);
    let model = host.model();
    let hunk: Vec<rows::RowKind> = model
        .rows
        .all_rows()
        .iter()
        .filter(|row| row.hunk.is_some())
        .map(rows::Row::kind)
        .collect();
    assert_eq!(hunk, [rows::RowKind::Edited]);
    let start = model.hunk_rows[model.hunk().unwrap()].start;
    assert_eq!(
        model
            .rows
            .row_on_screen(start)
            .as_ref()
            .map(rows::Row::kind),
        Some(rows::RowKind::Edited)
    );
    assert!(
        !model
            .rows
            .all_rows()
            .iter()
            .any(|row| row.kind() == rows::RowKind::Gap),
        "the file view shows every line"
    );
}

/// A noise file that changed since it was reviewed stays folded as noise, and expanded shows its
/// whole change once, every line in order.
#[test]
fn an_expanded_noise_file_changed_since_review_shows_each_line_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_changed(dir.path(), "Cargo.lock");
    let unit = host.model().rows.hunks[0].unit;
    host.update(|model| {
        model.folds.expanded.insert(unit);
        model.rebuild();
    });
    let lines: Vec<usize> = host
        .model()
        .rows
        .all_rows()
        .iter()
        .flat_map(rows::Row::cells)
        .filter_map(|cell| cell.head.as_ref().map(|head| head.line))
        .collect();
    assert_ne!(lines, Vec::<usize>::new());
    assert!(
        lines.windows(2).all(|pair| pair[0] < pair[1]),
        "every head line once, in order: {lines:?}"
    );
}

/// Enter on a noise change's rule shows its code in place, and Enter again hides it, the change
/// selected throughout and its review state as it was; a click on the rule shows the code too.
#[test]
fn enter_shows_and_hides_a_noise_change() {
    let path = "tests/snapshots/a.snap";
    let snapshot = |edited: &str| -> String {
        (0..60)
            .map(|line| match line {
                10 | 40 => format!("row {line}{edited}\n"),
                _ => format!("row {line}\n"),
            })
            .collect()
    };
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[(path, snapshot(""))],
        &[(path, snapshot(" new"))],
    );
    let mut settings = settings();
    settings.appearance.applied.view = crate::config::DiffView::Hunks;
    let mut host = Host::open_with(review, settings);
    host.update(|model| model.show_file(path));
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let hunk = 1;
    let unit = host.model().rows.hunks[hunk].unit;
    host.update(|model| model.select_hunk(hunk));
    // The screen row of the change's rule, while it shows.
    let rule = |model: &Model| {
        screen_rows(model)
            .find(|(_, row)| row.unit == unit && row.kind() == rows::RowKind::Fold)
            .map(|(index, _)| index)
    };
    let shows_code = |model: &Model| {
        screen_rows(model).any(|(_, row)| row.unit == unit && row.kind() == rows::RowKind::Edited)
    };
    let selected = |model: &Model| model.hunk().map(|hunk| model.rows.hunks[hunk].unit);
    let enter = |host: &mut Host| {
        host.present_current();
        host.dispatch(Action::Activate);
        lay_out(host);
    };
    assert!(rule(host.model()).is_some());
    assert!(!shows_code(host.model()));

    enter(&mut host);
    assert!(host.model().folds.expanded.contains(&unit));
    assert_eq!(rule(host.model()), None);
    assert!(shows_code(host.model()));
    assert_eq!(selected(host.model()), Some(unit));
    assert_eq!(hunk_badges(host.model(), hunk), [rows::Badge::Unreviewed]);

    enter(&mut host);
    assert!(!host.model().folds.expanded.contains(&unit));
    assert!(!shows_code(host.model()));
    assert_eq!(selected(host.model()), Some(unit));
    assert_eq!(hunk_badges(host.model(), hunk), [rows::Badge::Unreviewed]);

    let row = host
        .model()
        .rows
        .line_at(rule(host.model()).unwrap())
        .unwrap();
    host.update(|model| model.open_gap(row));
    lay_out(&mut host);
    assert!(shows_code(host.model()));
    assert_eq!(selected(host.model()), Some(unit));
}

/// Two distant edits on top of an accepted change are two hunks, each a stop: Space approves
/// only the selected one, which nothing shows approved until it is saved; then its lines are
/// context, the other change is selected, and approving it too accepts the unit.
#[test]
fn each_change_since_review_is_approved_on_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 40]);
    host.present_current();
    host.dispatch(Action::FocusDiff);
    let unit = host.model().rows.hunks[0].unit;
    assert_eq!(run_lines(host.model()), [11, 41]);
    assert_eq!(host.model().rows.hunks.len(), 2, "a stop for each change");
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(host.model().hunk().unwrap(), 1);
    host.present_current();
    host.dispatch(Action::PreviousHunk);
    assert_eq!(host.model().hunk().unwrap(), 0);

    // The approval shows nothing until it is saved, so the other change never looks approved.
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(host.model().pending.is_empty());
    assert_eq!(hunk_badges(host.model(), 1), [rows::Badge::Changed]);
    host.settle();
    assert_eq!(run_lines(host.model()), [41]);
    assert_eq!(
        host.model().hunk().unwrap(),
        0,
        "the change left is selected"
    );
    assert_eq!(hunk_badges(host.model(), 0), [rows::Badge::Changed]);
    // The approved line is context now, outside every hunk, and in no file of its own; the
    // file view shows it.
    host.dispatch(Action::ToggleView);
    let approved = host
        .model()
        .rows
        .all_rows()
        .into_iter()
        .find(|row| {
            row.cells()
                .any(|cell| cell.head.as_ref().is_some_and(|head| head.line == 11))
        })
        .unwrap();
    assert_eq!(approved.kind(), rows::RowKind::Context);
    assert_eq!(approved.hunk, None);
    let rows::Body::Code(cell) = &approved.body else {
        panic!("a code row");
    };
    assert_eq!((cell.base, cell.reviewed.as_ref()), (None, None));
    host.dispatch(Action::ToggleView);

    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    let view = host.model().view().unwrap();
    assert!(
        matches!(
            view.state(unit).unwrap(),
            review_core::UnitState::Reviewed {
                verdict: review_core::Verdict::Accepted,
                ..
            }
        ),
        "the last change accepts the unit"
    );
}

/// Switching between the hunks and the file view keeps the selected change, though every
/// change of the unit has the same unit ID.
#[test]
fn switching_views_keeps_the_selected_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 40]);
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::NextHunk);
    for _ in 0..2 {
        host.dispatch(Action::ToggleView);
        let model = host.model();
        assert_eq!(model.rows.hunks[model.hunk().unwrap()].at(), Some(41));
    }
}

/// In the buffer, the review keys act on the change under the cursor, and on nothing on a line
/// the same as reviewed between two changes, never on the whole unit.
#[test]
fn the_buffer_approves_only_the_change_under_the_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 40]);
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::NextHunk);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    assert_eq!(host.model().mode, Mode::Buffer);
    assert_eq!(host.model().buffer.as_ref().unwrap().cursor.row, 41);
    assert_eq!(host.model().buffer_hunk(), Some(1));

    host.update(|model| model.buffer.as_mut().unwrap().cursor.row = 25);
    assert_eq!(host.model().buffer_hunk(), None);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(host.model().saves.is_empty() && !host.model().saving);

    host.update(|model| model.buffer.as_mut().unwrap().cursor.row = 41);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    assert_eq!(host.model().mode, Mode::Buffer);
    assert_eq!(run_lines(host.model()), [11]);
}

/// The window over `path`, changed in three hunks: it adds a line at line 1, replaces one at
/// `same` lines on, and removes one another `same` lines on.
fn added_replaced_removed(dir: &Path, path: &str, same: usize, settings: Settings) -> Host {
    let same = "same\n".repeat(same);
    let base = formatdoc! {"
        {same}check(old)
        {same}check(user)
        {same}"};
    let head = formatdoc! {"
        new line
        {same}check(new)
        {same}{same}"};
    let (review, _repo) = worktree_review_of(dir, &[(path, &base)], &[(path, &head)]);
    let mut host = Host::open_with(review, settings);
    host.update(|model| model.show_file(path));
    host.settle();
    host.dispatch(Action::FocusDiff);
    assert_eq!(host.model().rows.hunks.len(), 3);
    host
}

/// Opens the buffer on the first hunk, moves its cursor to `row`, and presses Space there.
fn approve_in_buffer(host: &mut Host, row: usize) {
    host.update(|model| model.select_hunk_at_once(0));
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    host.update(|model| model.set_buffer_cursor(row, 0));
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
}

/// The first Space in the buffer approves the hunk its cursor is in, whether that adds, replaces
/// or removes lines and even where the reviewer folded it, and the buffer stays; the next takes
/// the approval back.
#[test]
fn space_in_the_buffer_approves_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = added_replaced_removed(dir.path(), "a.txt", 20, settings());
    host.update(|model| model.select_hunk_at_once(2));
    host.present_current();
    host.dispatch(Action::ToggleFold);
    host.settle();
    for wanted in [rows::Badge::Accepted, rows::Badge::Unreviewed] {
        for (hunk, row) in [(0, 0), (1, 21), (2, 42)] {
            approve_in_buffer(&mut host, row);
            host.settle();
            assert_eq!(host.model().mode, Mode::Buffer, "hunk {hunk}");
            assert_eq!(hunk_badges(host.model(), hunk), [wanted], "hunk {hunk}");
            host.present_current();
            host.dispatch(Action::ToggleBuffer);
        }
    }
}

/// Approving the last open hunk at its end, taller than the screen and above an approved one the
/// reviewer opened, leaves the row it folds to in view rather than the hunk that moves up.
#[test]
fn approving_a_tall_hunk_at_its_end_keeps_it_in_view() {
    let dir = tempfile::tempdir().unwrap();
    let same = "same\n".repeat(20);
    let base = format!("{same}{same}");
    let long = |label: &str| {
        (0..100).fold(String::new(), |lines, line| {
            lines + &format!("{label} {line}\n")
        })
    };
    let head = format!("{}{same}{}{same}", long("first"), long("second"));
    let (review, _repo) = worktree_review_of(dir.path(), &[("a.txt", &base)], &[("a.txt", &head)]);
    let mut host = Host::open_with(review, settings());
    host.update(|model| model.show_file("a.txt"));
    host.settle();
    host.dispatch(Action::FocusDiff);
    host.update(|model| model.select_hunk_at_once(1));
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    host.update(|model| model.select_hunk_at_once(1));
    host.present_current();
    host.dispatch(Action::ToggleFold);
    host.settle();
    assert!(host.model().hunk_rows[1].len() >= 100, "opened again");

    host.update(|model| {
        model.select_hunk_at_once(0);
        let end = scroll::rows(model.hunk_rows[0].end);
        model.drag_list_to(List::Diff, end - 10.0);
        model.go_to(cursor::On::Hunk(model.rows.hunks[0].clone()));
    });
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    host.review_frame();
    let model = host.model();
    assert_eq!(model.hunk_rows[0].len(), 1, "approved, it folds");
    assert!(hunk_drawn(model, 0));
}

/// Keys that come before the frame after `=` act on the frame before it: a fold leaves the
/// buffer open, and Space approves that frame's hunk.
#[test]
fn keys_right_after_the_buffer_key_act_on_the_frame_before() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = added_replaced_removed(dir.path(), "a.txt", 20, settings());
    host.update(|model| model.select_hunk_at_once(1));
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    host.dispatch(Action::ToggleFold);
    host.settle();
    assert_eq!(host.model().mode, Mode::Buffer);

    host.review_frame();
    host.dispatch(Action::ToggleBuffer);
    host.dispatch(Action::ToggleApprove);
    host.settle();
    // A repeat takes nothing back.
    host.review_frame();
    host.key(Action::ToggleApprove, true);
    host.settle();
    let model = host.model();
    assert_eq!(model.mode, Mode::Diff);
    let approved = |hunk| hunk_badges(model, hunk) == [rows::Badge::Accepted];
    assert_eq!([0, 1, 2].map(approved), [false, true, false]);
}

/// Space on a buffer frame drawn while a change was being approved leaves it approved and the
/// other changes open, though the approval was saved since.
#[test]
fn a_buffer_frame_from_before_a_save_approves_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 40]);
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(host.model().saving);
    host.update(|model| model.select_hunk_at_once(0));
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    host.review_frame();
    let saved = host.run_newest_job();
    host.complete(saved);
    assert!(!host.model().saving);
    host.dispatch(Action::ToggleApprove);
    host.settle();
    assert_eq!(run_lines(host.model()), [41]);
}

/// Flagging a change since review flags the whole unit, which then shows whole as one hunk.
#[test]
fn a_flag_on_a_change_since_review_flags_the_unit() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 40]);
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::NextHunk);
    host.review_frame();
    host.dispatch(Action::ToggleFlag);
    host.settle();
    let model = host.model();
    assert_eq!(model.rows.hunks.len(), 1);
    assert_eq!(model.rows.hunks[0].change, None);
    assert_eq!(hunk_badges(model, 0), [rows::Badge::Flagged]);
}

/// Change `index` of `unit` as a view of the review read now shows it.
fn shown_change(review: &Review, unit: UnitId, index: usize) -> review_core::ShownRun {
    let history = review.history().unwrap();
    let view = history.view(unit.revision()).unwrap();
    let Ok(Some(review_core::SinceReviewed::Delta(delta))) = view.since_reviewed(unit) else {
        panic!("{unit} shows what changed since it was reviewed");
    };
    delta.runs()[index].shown()
}

/// An approval of a change another window approved meanwhile is refused and says so, as a
/// failure to save: a quit waiting for it stops, so the reviewer sees it; the rows show what is
/// left.
#[test]
fn an_approval_of_a_change_approved_meanwhile_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 40]);
    host.dispatch(Action::FocusDiff);
    let unit = host.model().rows.hunks[0].unit;
    // Another window approves the first change.
    let review = host.review.clone();
    let history = review.history().unwrap();
    review
        .approve_run(
            &history.view(unit.revision()).unwrap(),
            &shown_change(&review, unit, 0),
        )
        .unwrap();

    // The keys come as a front end delivers them; Space moves on to the second change at once.
    host.review_frame();
    host.key(Action::ToggleApprove, false);
    assert_eq!(
        host.model().rows.hunks[host.model().hunk().unwrap()].at(),
        Some(41)
    );
    host.key(Action::Quit, false);
    host.settle();
    assert_eq!(host.quits, 0, "the refusal keeps the app open");
    assert_eq!(host.model().quitting, Quitting::Stopped);
    assert!(
        host.model()
            .status()
            .starts_with("Not marked: a.rs:12 changed"),
        "{}",
        host.model().status()
    );
    assert_eq!(
        run_lines(host.model()),
        [41],
        "the second change is still open"
    );
    let model = host.model();
    assert_eq!(
        model.rows.hunks[model.hunk().unwrap()].at(),
        Some(41),
        "the selection stays"
    );
}

/// Space on one change and then on the other before the first save lands approves both: an
/// approval saving never turns a press away, and the second still finds its change. The change
/// on its way shows approved alone, never its unit's other changes, and a press on it again
/// waits for it.
#[test]
fn changes_pressed_while_another_saves_are_all_approved() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 40]);
    host.dispatch(Action::FocusDiff);
    let unit = host.model().rows.hunks[0].unit;
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let model = host.model();
    assert_eq!(model.hunk().unwrap(), 1, "on to the second change at once");
    assert_eq!(model.hunk_badge(0), Some(rows::Badge::Accepted));
    assert_eq!(model.hunk_badge(1), Some(rows::Badge::Changed));
    host.dispatch(Action::PreviousHunk);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert_eq!(host.model().status(), "Already approved");
    assert_eq!(
        host.model().running_work(),
        [],
        "a press that waits says so at once, with no progress to show once it saved"
    );
    host.dispatch(Action::NextHunk);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert_eq!(host.model().saves.len(), 1, "one saves, one waits");
    host.settle();
    let view = host.model().view().unwrap();
    assert!(
        view.state(unit).unwrap().is_reviewed(),
        "{}",
        host.model().status()
    );
    assert_eq!(run_lines(host.model()), Vec::<usize>::new());
}

/// A flag of the whole unit made while the approval of one of its changes saves shows on that
/// change too, as the tree shows it, since the flag is what the unit ends up with.
#[test]
fn a_flag_after_a_change_approval_shows_on_every_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 40]);
    host.dispatch(Action::FocusDiff);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert_eq!(host.model().hunk_badge(0), Some(rows::Badge::Accepted));
    host.review_frame();
    host.dispatch(Action::ToggleFlag);
    let model = host.model();
    assert_eq!(model.hunk_badge(0), Some(rows::Badge::Flagged));
    assert_eq!(model.hunk_badge(1), Some(rows::Badge::Flagged));
}

/// Once every change of a file is on its way to approval, the keys that go on to a file that
/// needs the reviewer pass it by, although its meter still counts its unit open.
#[test]
fn a_file_whose_changes_are_all_saving_is_no_stop() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = whole_file();
    settings.appearance.applied.cross_files = true;
    let edited = [10, 40];
    let mut host = accepted_below(
        dir.path(),
        "a.rs",
        "",
        &statements(&edited, "1"),
        &statements(&edited, "2"),
        settings,
    );
    host.dispatch(Action::FocusDiff);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(host.model().saving, "the approvals are still saving");
    host.update(|model| model.show_file("b.rs"));
    host.dispatch(Action::FocusDiff);
    assert_eq!(host.model().next_open_file(), None);
    host.dispatch(Action::PreviousOpenHunk);
    assert_eq!(host.model().selected.as_deref(), Some("b.rs"));
}

/// When the approval of a long change that only removes lines saves, the rows it took go, and
/// the change Space moved on to stays on screen, so the next Space approves it.
#[test]
fn a_saved_approval_keeps_the_next_change_on_screen() {
    use std::fmt::Write as _;

    let dir = tempfile::tempdir().unwrap();
    // Sixty statements go, and one far below them changes.
    let (mut long, mut second) = (String::from("fn a() {\n"), String::from("fn a() {\n"));
    for line in 0..160 {
        let value = usize::from(line == 150);
        writeln!(long, "    let v{line} = {value};").unwrap();
        if !(19..79).contains(&line) {
            writeln!(second, "    let v{line} = {};", value * 2).unwrap();
        }
    }
    long.push_str("}\n");
    second.push_str("}\n");
    let mut host = accepted_below(dir.path(), "a.rs", "", &long, &second, whole_file());
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    assert_eq!(
        host.model().hunk_rows.len(),
        2,
        "{:?}",
        run_lines(host.model())
    );
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert_eq!(host.model().hunk().unwrap(), 1);
    assert!(target_hunk_shows(host.model()));
    host.settle();
    lay_out(&mut host);
    assert_eq!(host.model().hunk_rows.len(), 1);
    assert!(
        target_hunk_shows(host.model()),
        "{}",
        host.model().diff_scroll.offset()
    );
}

/// Approving the last change of a long unit, which then shows whole as one hunk from its start,
/// keeps the code the reviewer reads where it is on screen.
#[test]
fn approving_a_units_last_change_keeps_the_code_on_screen() {
    use std::fmt::Write as _;

    let dir = tempfile::tempdir().unwrap();
    let mut long = String::from("fn a() {\n");
    for line in 0..160 {
        writeln!(long, "    let v{line} = 0;").unwrap();
    }
    long.push_str("}\n");
    let second = long.replace("v150 = 0", "v150 = 2");
    let mut host = accepted_below(dir.path(), "a.rs", "", &long, &second, whole_file());
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    assert_eq!(run_lines(host.model()), [151]);
    let before = host.model().diff_scroll.target();
    assert!(before > 100.0, "the change is far down the unit: {before}");
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    lay_out(&mut host);
    assert_eq!(run_lines(host.model()), Vec::<usize>::new());
    let after = host.model().diff_scroll.target();
    assert!((after - before).abs() < 2.0, "{before} → {after}");
}

/// Space on a unit the reviewer folded approves it whole, its changes since review included.
#[test]
fn space_on_a_folded_unit_approves_it_whole() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 40]);
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::NextHunk);
    host.dispatch(Action::ToggleFold);
    assert_eq!(
        run_lines(host.model()),
        Vec::<usize>::new(),
        "one folded hunk"
    );
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    assert_eq!(hunk_badges(host.model(), 0), [rows::Badge::Accepted]);
}

/// A change only reformatted since it was accepted counts as reviewed where formatting-only
/// changes are approved automatically: it shows whole, as reviewed hunks do, its header says it
/// was reformatted, and Space makes it need review rather than approving a part of it. Where
/// only marks decide, it shows what changed.
#[test]
fn a_change_reformatted_since_review_counts_as_reviewed() {
    let first = indoc! {"
        fn a() {
            let total = compute(alpha,
                beta);
        }
    "};
    let second = indoc! {"
        fn a() {
            let total = compute(alpha, beta);
        }
    "};
    let dir = tempfile::tempdir().unwrap();
    let host = accepted_below(dir.path(), "a.rs", "", first, second, marks_only());
    assert!(
        !run_lines(host.model()).is_empty(),
        "marks alone show what changed"
    );

    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_below(dir.path(), "a.rs", "", first, second, settings());
    assert_eq!(run_lines(host.model()), Vec::<usize>::new());
    let tags: Vec<String> = host
        .model()
        .rows
        .all_rows()
        .iter()
        .filter_map(|row| row.note()?.tag.clone())
        .collect();
    assert_eq!(tags, ["reformatted since revision 1"]);
    // On the file in the tree, since focusing a done file's diff moves on to the next to review.
    let unit = host.model().rows.hunks[0].unit;
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    let history = host.review.history().unwrap();
    let state = history.current_view().unwrap().state(unit).unwrap();
    assert!(
        matches!(state, review_core::UnitState::Unseen { .. }),
        "Space marks it unseen: {state:?}, {}",
        host.model().status()
    );
}

/// The settings of a front end that also approves rewraps of comments automatically.
fn rewraps_approved() -> Settings {
    Settings {
        policy: review_core::ReviewPolicy {
            auto_approve_formatting: true,
            auto_approve_comment_rewraps: true,
        },
        ..settings()
    }
}

/// The tags of the hunks' notes as they are drawn, in their hunks' review state, in order.
fn note_tags(model: &Model) -> Vec<String> {
    model
        .rows
        .all_rows()
        .iter()
        .filter_map(|row| {
            let badge = row.hunk.and_then(|hunk| model.hunk_badge(hunk));
            row.note()?.header_tag(badge)
        })
        .collect()
}

/// A comment only rewrapped since it was accepted counts as reviewed where rewraps are approved
/// automatically, and its header says so; where only reformatting is, it shows what changed.
#[test]
fn a_comment_rewrapped_since_review_says_so() {
    let first = indoc! {"
        fn a() {
            // Each retry waits twice as long as the last one. The scheduler caps
            // the wait at a minute.
            wait();
        }
    "};
    let second = indoc! {"
        fn a() {
            // Each retry waits twice as long as the last one.
            // The scheduler caps the wait at a minute.
            wait();
        }
    "};
    let dir = tempfile::tempdir().unwrap();
    let host = accepted_below(dir.path(), "a.rs", "", first, second, settings());
    assert!(
        !run_lines(host.model()).is_empty(),
        "a rewrap shows what changed"
    );

    let dir = tempfile::tempdir().unwrap();
    let host = accepted_below(dir.path(), "a.rs", "", first, second, rewraps_approved());
    assert_eq!(run_lines(host.model()), Vec::<usize>::new());
    assert_eq!(
        note_tags(host.model()),
        ["comments rewrapped since revision 1"]
    );
}

/// A comment only rewrapped against the base says so, approved automatically where rewraps
/// are, and needs review where the settings list turns them off.
#[test]
fn a_rewrapped_comment_is_approved_by_opting_in() {
    let dir = tempfile::tempdir().unwrap();
    let (review, _) = worktree_review_of(
        dir.path(),
        &[(
            "a.rs",
            indoc! {"
                fn a() {
                    // Waits twice as long as the last one. The scheduler
                    // caps it.
                    wait();
                }
            "},
        )],
        &[(
            "a.rs",
            indoc! {"
                fn a() {
                    // Waits twice as long as the last one.
                    // The scheduler caps it.
                    wait();
                }
            "},
        )],
    );
    let mut host = Host::open_with(review, rewraps_approved());
    host.update(|model| model.show_file("a.rs"));
    host.settle();
    assert_eq!(host.model().auto_approved(), 1);
    assert_eq!(hunk_badges(host.model(), 0), [rows::Badge::Auto]);
    assert_eq!(
        note_tags(host.model()),
        ["comments rewrapped · auto-approved"]
    );

    host.update(Model::open_settings);
    host.update(|model| model.click_setting(settings::Choice::AutoApproveRewraps(false)));
    host.update(Model::close_settings);
    assert_eq!(host.model().auto_approved(), 0);
    assert_eq!(hunk_badges(host.model(), 0), [rows::Badge::Unreviewed]);
    assert_eq!(note_tags(host.model()), ["comments rewrapped"]);
    assert!(host.model().settings.policy.auto_approve_formatting);
}

/// A choice in the settings list saves its own switch, even one the window already has, and
/// only that, so a window that still has the other switch on never turns it back on after
/// another window turned it off.
#[test]
fn a_review_switch_saves_only_itself() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        indoc! {"
            [review]
            auto_approve_comment_rewraps = false
        "},
    )
    .unwrap();
    let mut host = Host::open_with(demo(dir.path()), rewraps_approved());
    host.update(|model| model.settings.config_path = Some(config.clone()));
    host.update(Model::open_settings);
    host.update(|model| model.click_setting(settings::Choice::AutoApprove(false)));
    host.update(Model::close_settings);
    host.settle();
    let saved = || {
        crate::config::parse(&std::fs::read_to_string(&config).unwrap())
            .unwrap()
            .policy
    };
    assert_eq!(saved(), review_core::ReviewPolicy::MARKS_ONLY);

    // Choosing what the window already has saves it again, as after a save that failed.
    std::fs::write(
        &config,
        indoc! {"
            [review]
            auto_approve_formatting = true
        "},
    )
    .unwrap();
    host.update(Model::open_settings);
    host.update(|model| model.click_setting(settings::Choice::AutoApprove(false)));
    host.update(Model::close_settings);
    host.settle();
    assert!(!saved().auto_approve_formatting);
}

/// A sibling's approval preserves this change. An explicit approval can advance the cursor.
#[test]
fn the_selected_change_is_kept_by_where_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 30, 50]);
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::NextHunk);
    let unit = host.model().rows.hunks[0].unit;
    let selected = |host: &Host| host.model().rows.hunks[host.model().hunk().unwrap()].at();
    assert_eq!(selected(&host), Some(31));
    let review = host.review.clone();
    let approve_elsewhere = |index: usize| {
        let history = review.history().unwrap();
        review
            .approve_run(
                &history.view(unit.revision()).unwrap(),
                &shown_change(&review, unit, index),
            )
            .unwrap();
    };

    approve_elsewhere(0);
    host.present_current();
    host.dispatch(Action::Refresh);
    host.settle();
    assert_eq!(run_lines(host.model()), [31, 51]);
    assert_eq!(selected(&host), Some(31), "the same change");

    approve_elsewhere(0);
    host.review_frame();
    host.key(Action::ToggleApprove, false);
    // The other window's approval shows as a change on disk would, with no key between.
    host.update(Model::fetch_review);
    host.settle();
    assert_eq!(
        selected(&host),
        Some(51),
        "the key advanced to the next change"
    );
    // The press that was saving is refused; the key still held never acts on the change now
    // selected.
    host.review_frame();
    host.key(Action::ToggleApprove, true);
    assert!(host.model().saves.is_empty() && !host.model().saving);
    assert!(
        host.model().status().contains("held down"),
        "{}",
        host.model().status()
    );
    host.present_current();
    host.dispatch(Action::FirstHunk);
    host.review_frame();
    host.key(Action::ToggleApprove, false);
    host.settle();
    assert_eq!(run_lines(host.model()), Vec::<usize>::new(), "a new press");
}

/// A key held down across the approval of a change approves that change alone, where the
/// front end tells repeats: the repeats that come while it saves wait, and once the diff moved
/// on to the next change, never act on it.
#[test]
fn held_repeats_across_an_approval_approve_only_the_first_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 40]);
    host.dispatch(Action::FocusDiff);
    host.review_frame();
    host.key(Action::ToggleApprove, false);
    for _ in 0..5 {
        host.key(Action::ToggleApprove, true);
    }
    host.settle();
    host.review_frame();
    host.key(Action::ToggleApprove, true);
    let model = host.model();
    assert_eq!(run_lines(model), [41]);
    assert_eq!(model.rows.hunks[model.hunk().unwrap()].at(), Some(41));
    assert!(model.saves.is_empty() && !model.saving);
    assert!(model.status().contains("held down"), "{}", model.status());
}

/// Quick taps of Space with a frame between them approve one change each before any save finishes.
#[test]
fn quick_taps_with_frames_approve_a_change_each() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 30, 50, 70]);
    host.dispatch(Action::FocusDiff);
    for _ in 0..4 {
        host.review_frame();
        host.key(Action::ToggleApprove, false);
    }
    host.settle();
    assert_eq!(run_lines(host.model()), Vec::<usize>::new());
    assert!(
        !host.model().status().starts_with("Not marked"),
        "{}",
        host.model().status()
    );
}

/// Space, `j` and Space typed before the first approval saves act on what each sees: the first
/// Space approves the first change and moves on to the second at once, `j` moves past it to
/// the third, and the second Space, a new press after another key, approves the third.
#[test]
fn space_j_space_before_a_save_approve_the_changes_each_sees() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 30, 50]);
    host.dispatch(Action::FocusDiff);
    let selected = |host: &Host| host.model().rows.hunks[host.model().hunk().unwrap()].at();
    assert_eq!(selected(&host), Some(11));
    host.review_frame();
    host.key(Action::ToggleApprove, false);
    assert_eq!(selected(&host), Some(31));
    host.review_frame();
    host.key(Action::NextHunk, false);
    assert_eq!(selected(&host), Some(51));
    host.review_frame();
    host.key(Action::ToggleApprove, false);
    assert!(host.model().saving && host.model().saves.len() == 1);
    host.settle();
    assert_eq!(run_lines(host.model()), [31]);
    assert_eq!(selected(&host), Some(31), "the one change left");
}

/// A recapture that moves a unit along an unchanged link keeps its selected change as itself,
/// its lines moved with the unit, never the change that came to stand where it stood.
#[test]
fn a_recapture_keeps_the_selected_change_as_itself() {
    let dir = tempfile::tempdir().unwrap();
    let header = "// header\n".repeat(10);
    let edited = [10, 30, 50];
    let mut host = accepted_below(
        dir.path(),
        "a.rs",
        &header,
        &statements(&edited, "1"),
        &statements(&edited, "2"),
        settings(),
    );
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::NextHunk);
    let selected = |host: &Host| host.model().rows.hunks[host.model().hunk().unwrap()].at();
    assert_eq!(selected(&host), Some(41));
    host.review_frame();

    // Twenty lines that change nothing reviewed come above the header.
    let above = "// new\n".repeat(20);
    let repo = dir.path().join("repo");
    std::fs::write(
        repo.join("a.rs"),
        above + &header + &statements(&edited, "2"),
    )
    .unwrap();
    host.update(|model| model.capture(false));
    host.settle();
    assert_eq!(run_lines(host.model()), [41, 61, 81]);
    assert_eq!(selected(&host), Some(61), "the same change, moved");

    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    assert_eq!(run_lines(host.model()), [41, 81]);
}

/// Coming back to a file, and switching the view on a change that only removes lines, which
/// after a partial approval has no line of any file, keep the selected change rather than the
/// unit's first.
#[test]
fn the_selected_change_survives_leaving_the_file_and_switching_views() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = edits_and_a_removal(dir.path());
    host.present_current();
    host.dispatch(Action::FocusDiff);
    let selected = |host: &Host| host.model().rows.hunks[host.model().hunk().unwrap()].at();
    assert_eq!(run_lines(host.model()), [11, 26, 41]);
    // Approving the second edit leaves the first and the removal after it, which shows against
    // text in no file.
    host.present_current();
    host.dispatch(Action::NextHunk);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    assert_eq!(run_lines(host.model()), [11, 41]);
    assert_eq!(selected(&host), Some(41));
    host.dispatch(Action::ToggleView);
    assert_eq!(selected(&host), Some(41));
    host.dispatch(Action::ToggleView);
    assert_eq!(selected(&host), Some(41));
    host.update(|model| model.show_file("b.rs"));
    host.update(|model| model.show_file("a.rs"));
    assert_eq!(selected(&host), Some(41));
}

/// The window of [`accepted_then`] where statements 10 and 25 changed and statement 40 was
/// removed: changes at lines 11 and 26, and a removal standing at line 41.
fn edits_and_a_removal(dir: &Path) -> Host {
    let first = statements(&[10, 25], "1");
    let second = statements(&[10, 25], "2").replace("    let v40 = 0;\n", "");
    accepted_then(dir, "a.rs", &first, &second)
}

/// The first Space in the buffer approves a change that only removes lines too.
#[test]
fn space_on_a_removal_in_the_buffer_approves_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = edits_and_a_removal(dir.path());
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::NextHunk);
    host.present_current();
    host.dispatch(Action::NextHunk);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    assert_eq!(host.model().buffer.as_ref().unwrap().cursor.row, 41);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    assert_eq!(host.model().mode, Mode::Buffer);
    assert_eq!(run_lines(host.model()), [11, 26]);
}

/// The buffer's gutter marks only the open changes of a unit that shows them apart, the lines
/// Space acts on.
#[test]
fn the_buffer_marks_only_the_open_changes() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 40]);
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::ToggleBuffer);
    let marked: Vec<usize> = host
        .model()
        .buffer
        .as_ref()
        .unwrap()
        .markers
        .iter()
        .enumerate()
        .filter_map(|(row, marker)| marker.map(|_| row))
        .collect();
    assert_eq!(marked, [11, 41]);
}

/// The file header's meter counts units, so one unit of two changes since review reads 0/1
/// before and after its first change is approved, and 1/1 after its last; folding the unit
/// changes nothing.
#[test]
fn the_file_meter_counts_units_not_changes() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = accepted_then_edited(dir.path(), "a.rs", &[10, 40]);
    host.dispatch(Action::FocusDiff);
    let meter = |host: &Host| {
        let model = host.model();
        let palette = crate::paint::Palette::of(model);
        let room = crate::paint::Room {
            budget: 400.0,
            cell: 1.0,
            gap: 1.0,
        };
        let header =
            crate::paint::header::file_header(model, &palette, room, 1.0, 0.0, display::cells)
                .unwrap();
        header.meter.unwrap().counts.text.trim().to_owned()
    };
    assert_eq!(meter(&host), "0/1");
    host.dispatch(Action::ToggleFold);
    assert_eq!(meter(&host), "0/1", "folding counts the same");
    host.dispatch(Action::ToggleFold);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    assert_eq!(meter(&host), "0/1");
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    assert_eq!(meter(&host), "1/1");
}

/// A press on a change whose approval is saving waits for it, even after an approval above it
/// saved meanwhile and moved where its reviewed lines are in the reviewed text: it is the same
/// change by the identity the engine compares, so it never queues an approval the engine
/// would refuse once the first lands.
#[test]
fn a_press_on_a_change_saving_waits_after_a_shift_above_it() {
    let dir = tempfile::tempdir().unwrap();
    let first = statements(&[40], "1");
    let inserted = ["    let v10 = 0;\n", "    let inserted = 0;\n"].concat();
    let second = statements(&[40], "2").replacen("    let v10 = 0;\n", &inserted, 1);
    let mut host = accepted_then(dir.path(), "a.rs", &first, &second);
    host.dispatch(Action::FocusDiff);
    let unit = host.model().rows.hunks[0].unit;
    assert_eq!(run_lines(host.model()), [12, 42]);

    // The insertion saves while the edit below it waits.
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.dispatch(Action::NextHunk);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let inserted = host.run_job();
    host.complete(inserted);
    assert!(host.model().saving, "the edit is saving now");

    // Space again on the edit, as the rows read after the insertion show it.
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(host.model().saves.is_empty(), "nothing queued twice");
    host.settle();
    let view = host.model().view().unwrap();
    assert!(
        view.state(unit).unwrap().is_reviewed(),
        "{}",
        host.model().status()
    );
}

/// `image` encoded as `format`, as a file's bytes.
fn image_file(image: &image::RgbaImage, format: image::ImageFormat) -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image.clone())
        .write_to(&mut bytes, format)
        .unwrap();
    bytes.into_inner()
}

/// A `width` × `height` image of one opaque color.
fn filled(width: u32, height: u32, color: [u8; 4]) -> image::RgbaImage {
    image::RgbaImage::from_pixel(width, height, image::Rgba(color))
}

/// The comparison `path` shows once its jobs ran, as paint draws it.
fn comparison_of(host: &mut Host, path: &str) -> Option<crate::paint::images::ComparisonPaint> {
    host.update(|model| model.show_file(path));
    host.settle();
    crate::paint::images::comparison(host.model(), &crate::paint::Palette::of(host.model()))
}

/// The text of `pieces`, as one line.
fn line_of(pieces: &[crate::paint::Piece]) -> String {
    pieces.iter().map(|piece| piece.text.as_str()).collect()
}

/// A changed image is one unit, as any binary file, and shows both versions with how many
/// pixels changed; the toggle shows the head with them tinted, and hides them again.
#[test]
fn a_changed_image_compares_its_versions() {
    let dir = tempfile::tempdir().unwrap();
    let base = filled(4, 3, [200, 30, 30, 255]);
    let mut head = base.clone();
    head.put_pixel(0, 0, image::Rgba([30, 200, 30, 255]));
    head.put_pixel(3, 2, image::Rgba([0, 0, 0, 0]));
    let review = review_of(
        dir.path(),
        &[("logo.png", image_file(&base, image::ImageFormat::Png))],
        &[("logo.png", image_file(&head, image::ImageFormat::Png))],
    );
    let mut host = Host::open(review);
    let shown = comparison_of(&mut host, "logo.png").expect("the images compare");
    assert_eq!(
        host.model().view().unwrap().units_of_file("logo.png").len(),
        1
    );

    // Both versions, labeled with their format and size, the head drawn plain at first.
    assert_eq!(shown.base.name.text, "base");
    assert_eq!(shown.base.detail.text, "PNG · 4 × 3");
    assert_eq!(shown.head.detail.text, "PNG · 4 × 3");
    assert!(shown.base.note.is_none() && shown.head.note.is_none());
    assert!(!shown.tinted);
    assert_eq!(
        line_of(&shown.status),
        "2 of 12 pixels changed (16.6%) · o tints them"
    );
    let plain = shown.head.drawing.clone().unwrap().raster;
    assert_eq!(*plain, head);
    // The file header says what the file is.
    let palette = crate::paint::Palette::of(host.model());
    let room = crate::paint::Room {
        budget: 200.0,
        cell: 1.0,
        gap: 1.0,
    };
    let header =
        crate::paint::header::file_header(host.model(), &palette, room, 1.0, 0.0, display::cells)
            .unwrap();
    assert_eq!(header_status(&header), "PNG");

    // The toggle draws the head with its changed pixels tinted, and draws it plain again.
    host.dispatch(Action::ToggleChangedPixels);
    let tinted =
        crate::paint::images::comparison(host.model(), &crate::paint::Palette::of(host.model()))
            .unwrap();
    assert!(tinted.tinted);
    assert!(tinted.head.drawing.unwrap().marks.is_some());
    assert!(line_of(&tinted.status).ends_with("o hides them"));
    host.dispatch(Action::ToggleChangedPixels);
    assert!(!comparison_of(&mut host, "logo.png").unwrap().tinted);
}

/// Images of other sizes, and images whose bytes changed but whose pixels did not, say so and
/// refuse the toggle; an added image says it has no base and a deleted one no head; a binary
/// file that is no image shows no comparison.
#[test]
fn images_say_what_they_cannot_compare() {
    let dir = tempfile::tempdir().unwrap();
    let small = filled(2, 2, [10, 10, 10, 255]);
    let wide = filled(3, 2, [10, 10, 10, 255]);
    let png = |image: &image::RgbaImage| image_file(image, image::ImageFormat::Png);
    let review = review_of(
        dir.path(),
        &[
            ("data.bin", b"DATA\0one".to_vec()),
            // Other content than new.png's, which git would take for a rename of it.
            ("gone.png", png(&wide)),
            ("same.png", png(&small)),
            ("wide.png", png(&small)),
        ],
        &[
            ("data.bin", b"DATA\0two".to_vec()),
            ("new.png", png(&small)),
            ("same.png", image_file(&small, image::ImageFormat::Bmp)),
            ("wide.png", png(&wide)),
        ],
    );
    let mut host = Host::open(review);

    let resized = comparison_of(&mut host, "wide.png").unwrap();
    assert_eq!(resized.head.detail.text, "PNG · 3 × 2");
    assert_eq!(
        line_of(&resized.status),
        "the sizes differ, so no pixels are compared"
    );
    host.present_current();
    host.dispatch(Action::ToggleChangedPixels);
    assert_eq!(
        host.model().status(),
        "Different sizes: pixels not compared"
    );
    assert!(!host.model().changed_pixels_shown());

    let same = comparison_of(&mut host, "same.png").unwrap();
    assert_eq!(same.head.detail.text, "BMP · 2 × 2");
    assert_eq!(
        line_of(&same.status),
        "the decoded images show no pixel differences"
    );

    let added = comparison_of(&mut host, "new.png").unwrap();
    assert_eq!(
        added.base.note.map(|note| note.text).as_deref(),
        Some("none: the file is new")
    );
    assert!(added.base.drawing.is_none());
    assert_eq!(line_of(&added.status), "");
    let deleted = comparison_of(&mut host, "gone.png").unwrap();
    assert_eq!(
        deleted.head.note.map(|note| note.text).as_deref(),
        Some("none: the file is deleted")
    );
    assert_eq!(deleted.base.detail.text, "PNG · 3 × 2");

    assert!(comparison_of(&mut host, "data.bin").is_none());
}

/// Nothing large is read or decoded: a blob past the ceiling stays unread and an image with
/// too many pixels undecoded, each saying so beside the other version.
#[test]
fn large_versions_are_refused_before_reading() {
    let dir = tempfile::tempdir().unwrap();
    let small = image_file(&filled(2, 2, [1, 2, 3, 255]), image::ImageFormat::Png);
    // A PNG's signature, then zeros past the ceiling.
    let mut oversized = small[..8].to_vec();
    oversized.resize(usize::try_from(crate::images::MAX_BYTES).unwrap() + 1, 0);
    // A BMP's headers, claiming 5000 × 5000 pixels of 24 bits, with no pixels after them.
    let mut huge = b"BM".to_vec();
    for field in [54_u32, 0, 54, 40, 5000, 5000] {
        huge.extend(field.to_le_bytes());
    }
    huge.extend(1_u16.to_le_bytes());
    huge.extend(24_u16.to_le_bytes());
    huge.extend([0; 24]);
    let review = review_of(
        dir.path(),
        &[("huge.bmp", small.clone()), ("large.png", small.clone())],
        &[("huge.bmp", huge), ("large.png", oversized)],
    );
    let mut host = Host::open(review);

    let large = comparison_of(&mut host, "large.png").unwrap();
    assert_eq!(large.head.detail.text, "8.3 MB");
    assert_eq!(
        large.head.note.map(|note| note.text).as_deref(),
        Some("too large to preview")
    );
    assert!(large.base.drawing.is_some());

    let huge = comparison_of(&mut host, "huge.bmp").unwrap();
    assert_eq!(huge.head.detail.text, "BMP · 5000 × 5000");
    assert_eq!(
        huge.head.note.map(|note| note.text).as_deref(),
        Some("too many pixels to preview")
    );
}

/// One comparison runs at a time and lands only for the file that shows: moving on while one
/// runs drops what it found, and the file shown then is compared next.
#[test]
fn only_the_shown_file_takes_its_comparison() {
    let dir = tempfile::tempdir().unwrap();
    let png = |shade| {
        image_file(
            &filled(2, 2, [shade, shade, shade, 255]),
            image::ImageFormat::Png,
        )
    };
    let review = review_of(
        dir.path(),
        &[("a.png", png(1)), ("b.png", png(2)), ("c.png", png(3))],
        &[("a.png", png(4)), ("b.png", png(5)), ("c.png", png(6))],
    );
    let mut host = Host::open(review);
    let pair_of = |host: &Host| {
        host.model()
            .comparison()
            .map(|compared| compared.pair.clone())
    };
    assert!(
        comparison_of(&mut host, "a.png").is_some(),
        "a.png compares"
    );
    let a = pair_of(&host);

    // b.png's comparison starts, in the job that also finds it is no PDF, and a.png's no
    // longer shows under it.
    host.update(|model| model.show_file("b.png"));
    let busy = |host: &Host| host.model().images.busy() || host.model().pdfs.busy();
    assert!(busy(&host));
    assert_eq!(pair_of(&host), None);
    // c.png shows while b.png's job runs, which no second job joins.
    host.update(|model| model.show_file("c.png"));
    let waiting: Vec<Completion> = host.jobs.drain(..).map(Job::run).collect();
    let comparing = waiting
        .iter()
        .filter(|completion| {
            matches!(
                *completion.outcome,
                Outcome::Compared(_) | Outcome::PdfRead(_)
            )
        })
        .count();
    assert_eq!(comparing, 1, "one comparison at a time");
    // b.png's comparison lands for a file no longer shown, and never shows under c.png.
    for completion in waiting {
        host.complete(completion);
        assert_eq!(pair_of(&host), None);
    }
    host.settle();
    let c = pair_of(&host).expect("c.png compares");
    assert_ne!(Some(&c), a.as_ref());
    assert!(!busy(&host));

    // The one comparison kept is c.png's: a.png compares again.
    host.update(|model| model.show_file("a.png"));
    assert_eq!(pair_of(&host), None);
    host.settle();
    assert_eq!(pair_of(&host), a);
}

/// A still image that became an animation with the same first frame: only first frames are
/// compared, which each label and the line under them say; nothing claims the versions are
/// alike.
#[test]
fn an_animation_says_what_was_compared() {
    use image::codecs::gif::GifEncoder;

    let gif = |colors: &[[u8; 4]]| {
        let mut bytes = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut bytes);
            for &color in colors {
                let delay =
                    image::Delay::from_saturating_duration(std::time::Duration::from_millis(500));
                let frame = image::Frame::from_parts(filled(4, 3, color), 0, 0, delay);
                encoder.encode_frame(frame).unwrap();
            }
        }
        bytes
    };
    let sky = [142, 202, 230, 255];
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[("spinner.gif", gif(&[sky]))],
        &[("spinner.gif", gif(&[sky, [33, 158, 188, 255]]))],
    );
    let mut host = Host::open(review);
    let shown = comparison_of(&mut host, "spinner.gif").unwrap();
    assert_eq!(shown.base.detail.text, "GIF · 4 × 3 · first frame");
    assert_eq!(shown.head.detail.text, "GIF · 4 × 3 · first frame");
    assert_eq!(
        line_of(&shown.status),
        "the first frames show no pixel differences"
    );
    host.dispatch(Action::ToggleChangedPixels);
    assert_eq!(host.model().status(), "No pixels changed");
}

/// A front end that shows no images, as a terminal without an image protocol, has nothing
/// read or decoded for a changed image, and the toggle says why; once it shows images, the
/// selected image is compared.
#[test]
fn nothing_is_decoded_where_no_image_shows() {
    let dir = tempfile::tempdir().unwrap();
    let png = |shade| {
        image_file(
            &filled(2, 2, [shade, shade, shade, 255]),
            image::ImageFormat::Png,
        )
    };
    let review = review_of(dir.path(), &[("a.png", png(1))], &[("a.png", png(2))]);
    let terminal = Settings {
        front_end: crate::front_end::FrontEnd::Terminal,
        ..settings()
    };
    let mut host = Host::open_with(review, terminal);
    host.update(|model| model.show_file("a.png"));
    let comparing = |host: &mut Host| {
        let completions: Vec<Completion> = host.jobs.drain(..).map(Job::run).collect();
        let compared = completions
            .iter()
            .filter(|completion| matches!(*completion.outcome, Outcome::Compared(_)))
            .count();
        for completion in completions {
            host.complete(completion);
        }
        compared
    };
    assert_eq!(comparing(&mut host), 0, "an image was read");
    host.settle();
    assert!(host.model().comparison().is_none());
    host.dispatch(Action::ToggleChangedPixels);
    assert_eq!(host.model().status(), "This terminal shows no images");

    host.update(|model| model.show_images(true));
    assert_eq!(comparing(&mut host), 1);
    host.settle();
    assert!(host.model().comparison().is_some());
}

/// Moving from one image to another, the new one's comparison is pending from the first frame:
/// its place shows both labels and nothing of the other file's images, and says it is decoding
/// only once its own wait passed its delay; moving on to another pending image starts that wait
/// over, and an image compared already shows at once, whatever another one waits for. Images
/// replace the note the moment they land.
#[test]
fn a_pending_comparison_keeps_its_place_and_shows_no_other_image() {
    let dir = tempfile::tempdir().unwrap();
    let png = |shade| {
        image_file(
            &filled(2, 2, [shade, shade, shade, 255]),
            image::ImageFormat::Png,
        )
    };
    let review = review_of(
        dir.path(),
        &[("a.png", png(1)), ("b.png", png(3)), ("c.png", png(5))],
        &[("a.png", png(2)), ("b.png", png(4)), ("c.png", png(6))],
    );
    let mut host = Host::open(review);
    let paint = |host: &Host| {
        crate::paint::images::comparison(host.model(), &crate::paint::Palette::of(host.model()))
    };
    let shade = |version: &crate::paint::images::VersionPaint| {
        version
            .drawing
            .as_ref()
            .map(|drawing| drawing.raster.get_pixel(0, 0).0[0])
    };
    let note = |host: &Host| {
        paint(host)
            .expect("the comparison keeps its place")
            .base
            .note
            .map(|note| note.text)
    };
    assert!(comparison_of(&mut host, "a.png").is_some());

    // A quick comparison never says it is decoding.
    host.update(|model| model.show_file("b.png"));
    let pending = paint(&host).expect("the comparison keeps its place");
    assert_eq!(pending.base.name.text, "base");
    assert_eq!(pending.head.name.text, "head");
    assert_eq!((shade(&pending.base), shade(&pending.head)), (None, None));
    assert_eq!(note(&host), None);

    // One that lasts says so once its delay passed.
    host.pass_loading();
    assert_eq!(note(&host).as_deref(), Some("decoding…"));

    // Another pending image waits its own delay, and one compared already shows at once.
    host.update(|model| model.show_file("c.png"));
    assert_eq!(note(&host), None, "c.png starts its own wait");
    host.update(|model| model.show_file("a.png"));
    let shown = paint(&host).expect("a.png compared");
    assert_eq!((shade(&shown.base), shade(&shown.head)), (Some(1), Some(2)));

    // b.png says it decodes once its wait passed its delay again; its images show the moment
    // they land.
    host.update(|model| model.show_file("b.png"));
    assert_eq!(note(&host), None);
    host.pass_loading();
    assert_eq!(note(&host).as_deref(), Some("decoding…"));
    while let Some(job) = host.jobs.pop_front() {
        let completion = job.run();
        host.complete(completion);
    }
    let landed = paint(&host).expect("b.png compares");
    assert_eq!(
        (shade(&landed.base), shade(&landed.head)),
        (Some(3), Some(4))
    );
    assert_eq!(landed.base.note, None);
}

/// The rows of the shown diff as their texts, and each header's tag after it.
fn row_texts(host: &Host) -> Vec<String> {
    host.model()
        .rows
        .all_rows()
        .iter()
        .map(|row| match &row.body {
            rows::Body::Note(note) => match &note.tag {
                Some(tag) => format!("{} [{tag}]", note.text),
                None => note.text.clone(),
            },
            _ => row.text().to_owned(),
        })
        .collect()
}

/// The page pair the shown comparison renders, one-based.
#[cfg(feature = "pdf")]
fn compared_page(host: &Host) -> Option<(Option<u32>, Option<u32>)> {
    let page = host.model().comparison()?.pair.page?;
    Some((
        page.base.map(|page| page + 1),
        page.head.map(|page| page + 1),
    ))
}

/// A changed PDF, one with a page whose text changed and an inserted page.
#[cfg(feature = "pdf")]
fn pdf_review(dir: &Path) -> Review {
    use crate::pdf::testing::pdf;
    review_of(
        dir,
        &[("doc.pdf", pdf(&["Cover", "Terms one", "Middle", "End"]))],
        &[(
            "doc.pdf",
            pdf(&["Cover", "Terms two", "Middle", "Inserted", "End"]),
        )],
    )
}

/// A changed PDF is one unit that approves the whole PDF and shows the text diff of its first
/// changed page pair under a navigator, which steps through every page; in a window, whose page
/// viewer reads the pages, nothing renders above the text.
#[cfg(feature = "pdf")]
#[test]
fn a_changed_pdf_shows_its_pages() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(pdf_review(dir.path()));
    host.update(|model| model.show_file("doc.pdf"));
    host.settle();
    assert_eq!(
        host.model().view().unwrap().units_of_file("doc.pdf").len(),
        1
    );
    let texts = row_texts(&host);
    assert!(
        texts.iter().any(|text| text.starts_with("PDF")),
        "{texts:#?}"
    );
    assert!(
        texts.contains(
            &"Base 2/4 → Head 2/5 · text changed · } next page · { previous · P views the pages"
                .to_owned()
        ),
        "{texts:#?}"
    );
    // The changed line once, its old word struck out before its new one.
    assert!(texts.contains(&"Terms onetwo".to_owned()), "{texts:#?}");
    // The file header says what the file is.
    let palette = crate::paint::Palette::of(host.model());
    let room = crate::paint::Room {
        budget: 200.0,
        cell: 1.0,
        gap: 1.0,
    };
    let header =
        crate::paint::header::file_header(host.model(), &palette, room, 1.0, 0.0, display::cells)
            .unwrap();
    assert_eq!(header_status(&header), "PDF");
    assert!(host.model().comparison().is_none());
    assert!(host.model().awaited_pair().is_none());

    for _ in 0..2 {
        host.dispatch(Action::NextPage);
    }
    host.settle();
    assert_eq!(
        host.model().page_navigator().as_deref(),
        Some("Head 4/5 · added page")
    );
    assert!(host.model().comparison().is_none());
    host.dispatch(Action::NextPage);
    host.dispatch(Action::NextPage);
    assert_eq!(host.model().status(), "");

    // In the diff, the PDF's one unit is the whole PDF, whatever page shows.
    host.dispatch(Action::FocusDiff);
    assert!(host.model().approves_pdf());
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    let view = host.model().view().unwrap();
    let unit = view.units_of_file("doc.pdf")[0];
    assert!(view.standing(unit).unwrap().is_approved());
}

/// In a terminal, pages switched fast while a page renders never show a page late: the render
/// for a page left lands under no other page, and the page shown now renders next.
#[cfg(feature = "pdf")]
#[test]
fn fast_page_switches_show_no_stale_page() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = in_terminal(pdf_review(dir.path()));
    host.update(|model| model.show_file("doc.pdf"));
    host.settle();
    assert_eq!(compared_page(&host), Some((Some(2), Some(2))));

    host.dispatch(Action::NextPage);
    let rendering = host.run_job();
    host.dispatch(Action::NextPage);
    host.dispatch(Action::NextPage);
    assert!(host.jobs.is_empty(), "a second render joined the first");
    host.complete(rendering);
    assert_eq!(
        compared_page(&host),
        None,
        "page 3's render showed under another"
    );
    host.settle();
    assert_eq!(compared_page(&host), Some((Some(4), Some(5))));
    assert_eq!(
        host.model().page_navigator().as_deref(),
        Some("Base 4/4 → Head 5/5 · extracted text identical")
    );
}

/// An encrypted PDF and one too large to read show as binary files whose title says why,
/// with no pages and no comparison.
#[cfg(feature = "pdf")]
#[test]
fn unreadable_pdfs_say_why_on_their_binary_line() {
    use crate::pdf::testing::{encrypted, pdf};
    let dir = tempfile::tempdir().unwrap();
    let mut large = b"%PDF-1.4\n".to_vec();
    large.resize(usize::try_from(crate::images::MAX_BYTES).unwrap() + 1, b'%');
    let review = review_of(
        dir.path(),
        &[
            ("locked.pdf", pdf(&["open"])),
            ("large.pdf", pdf(&["small"])),
        ],
        &[
            ("locked.pdf", encrypted(&["closed"])),
            ("large.pdf", large.clone()),
            // One new blob too large to read, named a PDF and not.
            ("big.pdf", large.clone()),
            ("big.bin", large),
        ],
    );
    let mut host = Host::open(review);
    for (path, why) in [
        ("locked.pdf", "binary content changed · head is encrypted"),
        ("large.pdf", " · head too large to read (8.3 MB)"),
    ] {
        host.update(|model| model.show_file(path));
        host.settle();
        let texts = row_texts(&host);
        assert!(texts.iter().any(|text| text.ends_with(why)), "{texts:#?}");
        assert_eq!(host.model().page_navigator(), None);
        assert!(host.model().comparison().is_none());
    }
    // Only its name makes a blob too large to read a PDF: read once for both paths, it says
    // so under the PDF's name alone.
    for (path, pdf) in [("big.pdf", true), ("big.bin", false), ("big.pdf", true)] {
        host.update(|model| model.show_file(path));
        host.settle();
        let texts = row_texts(&host);
        let says = texts
            .iter()
            .any(|text| text.ends_with(" · head too large to read (8.3 MB)"));
        assert_eq!(says, pdf, "{path}: {texts:#?}");
    }
}

/// Built without a PDF engine, a changed PDF has no pages, and its row says the build has no
/// preview rather than calling it binary content; a file that is no PDF is binary content.
// This test is of the build without PDF support alone; the PDF tests above check what the
// engine reads, and none of them is its other half.
// ast-grep-ignore: prefer-cfg-select
#[cfg(not(feature = "pdf"))]
#[test]
fn without_an_engine_a_pdf_says_it_has_no_preview() {
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[
            ("doc.pdf", b"%PDF-1.4\n% one\n".as_slice()),
            ("data.bin", b"\0one\n".as_slice()),
        ],
        &[
            ("doc.pdf", b"%PDF-1.4\n% two\n".as_slice()),
            ("data.bin", b"\0two\n".as_slice()),
        ],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("data.bin"));
    host.settle();
    let texts = row_texts(&host);
    assert!(
        texts.contains(&"binary content changed".to_owned()),
        "{texts:#?}"
    );
    host.update(|model| model.show_file("doc.pdf"));
    host.settle();
    assert_eq!(host.model().page_navigator(), None);
    assert!(!host.model().shows_pdf());
    let texts = row_texts(&host);
    assert!(
        texts.contains(&"PDF preview unavailable in this build".to_owned()),
        "{texts:#?}"
    );
    assert!(
        !texts.iter().any(|text| text.contains("binary content")),
        "{texts:#?}"
    );
    host.present_current();
    host.dispatch(Action::NextPage);
    assert_eq!(host.model().status(), "Only for a changed PDF");
    // A window without PDF support has no page viewer, and `P` says there are no pages.
    host.dispatch(Action::ViewPages);
    assert!(!host.model().viewing_pages());
    host.present_current();
    host.dispatch(Action::TogglePages);
    assert_eq!(host.model().status(), "Only for a changed PDF");
}

/// A PDF added with nothing before it shows its pages, each an added page with its whole text.
#[cfg(feature = "pdf")]
#[test]
fn an_added_pdf_shows_its_pages() {
    use crate::pdf::testing::pdf;
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[("a.txt", b"a\n".to_vec())],
        &[
            ("a.txt", b"a\n".to_vec()),
            ("doc.pdf", pdf(&["One", "Two"])),
        ],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("doc.pdf"));
    host.settle();
    assert!(host.model().shows_pdf());
    let texts = row_texts(&host);
    assert!(
        texts.contains(
            &"Head 1/2 · added page · } next page · { previous · P views the pages".to_owned()
        ),
        "{texts:#?}"
    );
    assert!(texts.contains(&"One".to_owned()), "{texts:#?}");
    host.dispatch(Action::NextPage);
    host.settle();
    assert_eq!(
        host.model().page_navigator().as_deref(),
        Some("Head 2/2 · added page")
    );
    assert!(row_texts(&host).contains(&"Two".to_owned()));
}

/// A PDF shows its page rows when it is the only file in the diff.
#[cfg(feature = "pdf")]
#[test]
fn a_folder_shows_page_rows_only_when_the_pdf_is_alone() {
    use crate::pdf::testing::pdf;
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[
            ("docs/doc.pdf", pdf(&["One", "Old"])),
            ("docs/a.txt", b"a\n".to_vec()),
        ],
        &[
            ("docs/doc.pdf", pdf(&["One", "New"])),
            ("docs/a.txt", b"b\n".to_vec()),
        ],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("docs/doc.pdf"));
    host.settle();
    assert!(
        row_texts(&host)
            .iter()
            .any(|text| text.starts_with("Base 2/2"))
    );
    let file_rows = Arc::clone(&host.model().rows);
    let docs = folder_at(host.model(), "docs");
    host.update(|model| model.tree_move_to(docs));
    host.settle();
    assert_eq!(host.model().folder(), Some("docs"));
    let texts = row_texts(&host);
    assert!(
        !texts
            .iter()
            .any(|text| text.starts_with("Base") || text == "New"),
        "{texts:#?}"
    );

    filter_tree(&mut host, "doc.pdf");
    let docs = folder_at(host.model(), "docs");
    host.update(|model| model.tree_move_to(docs));
    host.settle();
    assert_eq!(host.model().folder(), Some("docs"));
    assert_eq!(host.model().rows.all_rows(), file_rows.all_rows());
}

/// The window over `review` in a terminal that shows images, where `P` shows or hides a PDF's
/// rendered page pair above its text rather than opening the page viewer.
#[cfg(feature = "pdf")]
fn in_terminal(review: Review) -> Host {
    let terminal = Settings {
        front_end: crate::front_end::FrontEnd::Terminal,
        ..settings()
    };
    let mut host = Host::open_with(review, terminal);
    host.update(|model| model.show_images(true));
    host.settle();
    host
}

/// In a terminal, a PDF's rendered pages show until the reviewer hides them, and nothing renders
/// while they are hidden; the choice holds for every PDF, and an image shows its comparison
/// whatever it is, from the read that found it is no PDF.
#[cfg(feature = "pdf")]
#[test]
fn a_pdf_renders_its_pages_until_they_are_hidden() {
    use crate::pdf::testing::pdf;
    let dir = tempfile::tempdir().unwrap();
    let png = |shade| {
        image_file(
            &filled(2, 2, [shade, shade, shade, 255]),
            image::ImageFormat::Png,
        )
    };
    let review = review_of(
        dir.path(),
        &[
            ("a.pdf", pdf(&["One", "Two"])),
            ("b.pdf", pdf(&["Three"])),
            ("c.png", png(1)),
        ],
        &[
            ("a.pdf", pdf(&["One", "2"])),
            ("b.pdf", pdf(&["3"])),
            ("c.png", png(2)),
        ],
    );
    let mut host = in_terminal(review);
    let renders = |host: &mut Host| {
        let completions: Vec<Completion> = host.jobs.drain(..).map(Job::run).collect();
        let rendered = completions
            .iter()
            .filter(|completion| matches!(*completion.outcome, Outcome::Compared(_)))
            .count();
        for completion in completions {
            host.complete(completion);
        }
        rendered
    };
    host.update(|model| model.show_file("a.pdf"));
    host.settle();
    assert_eq!(compared_page(&host), Some((Some(2), Some(2))));

    host.present_current();
    host.dispatch(Action::TogglePages);
    assert!(host.model().comparison().is_none());
    assert!(host.model().awaited_pair().is_none());
    host.present_current();
    host.dispatch(Action::PreviousPage);
    assert_eq!(renders(&mut host), 0, "a page rendered while hidden");
    // The choice holds for another PDF, which shows its text alone too.
    host.update(|model| model.show_file("b.pdf"));
    for _ in 0..3 {
        assert_eq!(renders(&mut host), 0, "a page rendered while hidden");
    }
    host.present_current();
    host.dispatch(Action::TogglePages);
    host.settle();
    assert_eq!(compared_page(&host), Some((Some(1), Some(1))));
    // An image shows its comparison, decoded by the one read of its blobs.
    host.present_current();
    host.dispatch(Action::TogglePages);
    host.update(|model| model.show_file("c.png"));
    assert_eq!(renders(&mut host), 0, "the image was read twice");
    host.settle();
    assert!(host.model().comparison().is_some());
}

/// Coming back to an image after a PDF reads the image again to learn it is no PDF, but keeps
/// the comparison it has rather than decoding it again; in a terminal, where `P` hides a PDF's
/// pages.
#[cfg(feature = "pdf")]
#[test]
fn an_image_compared_before_is_not_decoded_again() {
    use crate::pdf::testing::pdf;
    let dir = tempfile::tempdir().unwrap();
    let png = |shade| {
        image_file(
            &filled(2, 2, [shade, shade, shade, 255]),
            image::ImageFormat::Png,
        )
    };
    let review = review_of(
        dir.path(),
        &[("a.png", png(1)), ("b.pdf", pdf(&["One"]))],
        &[("a.png", png(2)), ("b.pdf", pdf(&["Two"]))],
    );
    let mut host = in_terminal(review);
    assert!(comparison_of(&mut host, "a.png").is_some());
    // A PDF read as its text alone: its pages hidden before their render lands.
    host.update(|model| model.show_file("b.pdf"));
    let read = host.run_job();
    host.complete(read);
    host.present_current();
    host.dispatch(Action::TogglePages);
    host.settle();
    host.update(|model| model.show_file("a.png"));
    let read = host.run_job();
    let Outcome::PdfRead(Some(found)) = &*read.outcome else {
        panic!("no read of a.png");
    };
    assert!(found.comparison.is_none(), "a.png was decoded again");
    host.complete(read);
    host.settle();
    assert!(host.model().comparison().is_some());
}

/// The page viewer's viewport in the tests: 1030 wide, so each column is 500 wide and a page of
/// the test PDFs, 200 × 280 points, draws 700 high in a row 730 high; 600 high, so a row and a
/// part of the next show.
#[cfg(feature = "pdf")]
const PAGES_VIEWPORT: Viewport = Viewport {
    width: 1030.0,
    height: 600.0,
    label: 20.0,
    gap: 10.0,
};

/// The page viewer's rows as its paint draws them: each pair's index and both sides' labels,
/// each with whether its page rendered, or what shows in its place.
#[cfg(feature = "pdf")]
fn viewer_rows(host: &Host) -> Vec<(usize, String, String)> {
    let palette = crate::paint::Palette::of(host.model());
    let side = |side: &crate::paint::pages::SidePaint| {
        let shown = match (&side.drawing, &side.note) {
            (Some(_), _) => "rendered".to_owned(),
            (None, Some(note)) => note.text.clone(),
            (None, None) => "empty".to_owned(),
        };
        format!("{} [{shown}]", line_of(&side.label))
    };
    crate::paint::pages::pages(host.model(), &palette)
        .map(|paint| paint.rows)
        .unwrap_or_default()
        .iter()
        .map(|row| (row.pair, side(&row.base), side(&row.head)))
        .collect()
}

/// The page pair at the viewer's top, by index.
#[cfg(feature = "pdf")]
fn viewer_top(host: &Host) -> usize {
    host.model()
        .page_view()
        .expect("the viewer shows")
        .viewer
        .top
        .pair
}

/// A mouse wheel's notch glides the page viewer over the frames of one eased scroll, the frames
/// coming until it lands, and a notch past the end goes nowhere. On a zoomed page, Shift with
/// the wheel glides across and ends a glide down. A touchpad mid-glide moves at once and ends
/// the glide, and so does a key, even one that moves nothing.
#[cfg(feature = "pdf")]
#[test]
fn notches_glide_in_the_page_viewer() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(pdf_review(dir.path()));
    host.update(|model| model.show_file("doc.pdf"));
    host.settle();
    host.dispatch(Action::ViewPages);
    host.settle();
    host.update(|model| model.measure_pages(PAGES_VIEWPORT));
    let down = |host: &Host| {
        let view = host.model().page_view().expect("the viewer shows");
        view.layout.offset(view.viewer.top)
    };
    let across = |host: &Host| {
        host.model()
            .page_view()
            .expect("the viewer shows")
            .viewer
            .pan
    };
    let frame =
        |host: &mut Host, now| host.update(|model| layout_frame(model, fixed_window(), now));
    let start = Instant::now();
    let third = scroll::DURATION / 3;

    let top = down(&host);
    host.update(|model| model.wheel_pages(100.0, 0.0, Some(start)));
    assert_eq!(down(&host), top, "the notch does not jump");
    assert!(frame(&mut host, start + third), "the next frame follows");
    let midway = down(&host);
    assert!(top < midway && midway < top + 100.0, "{midway}");
    assert!(
        !frame(&mut host, start + scroll::DURATION),
        "the glide lands"
    );
    assert_eq!(down(&host), top + 100.0);

    let at = start + Duration::from_secs(1);
    host.update(|model| model.wheel_pages(100.0, 0.0, Some(at)));
    frame(&mut host, at + third);
    let midway = down(&host);
    host.update(|model| model.wheel_pages(-25.0, 0.0, None));
    assert_eq!(down(&host), midway - 25.0, "a touchpad moves at once");
    assert!(
        !frame(&mut host, at + scroll::DURATION),
        "and ends the glide"
    );
    assert_eq!(down(&host), midway - 25.0);

    host.update(|model| model.wheel_pages(-1e6, 0.0, None));
    assert_eq!(down(&host), 0.0);
    let at = start + Duration::from_secs(2);
    host.update(|model| model.wheel_pages(-100.0, 0.0, Some(at)));
    assert!(
        !host.model().pages_glide(),
        "past the top, a notch goes nowhere"
    );

    host.dispatch(Action::ZoomPagesIn);
    let at = start + Duration::from_secs(4);
    host.update(|model| model.wheel_pages(100.0, 0.0, Some(at)));
    frame(&mut host, at + third);
    let stopped = down(&host);
    host.update(|model| model.wheel_pages(0.0, 40.0, Some(at + third)));
    frame(&mut host, at + third * 2);
    let panning = across(&host);
    assert!(0.0 < panning && panning < 40.0, "{panning}");
    frame(&mut host, at + scroll::DURATION * 2);
    assert_eq!(
        (down(&host), across(&host)),
        (stopped, 40.0),
        "Shift ends the glide down"
    );

    let at = start + Duration::from_secs(6);
    host.update(|model| model.wheel_pages(0.0, -40.0, Some(at)));
    frame(&mut host, at + third);
    let panned = across(&host);
    host.dispatch(Action::ToggleChangedPixels);
    assert!(
        !frame(&mut host, at + scroll::DURATION),
        "a key ends the glide"
    );
    assert_eq!(across(&host), panned);
}

/// `P` opens the page viewer at the page pair the text diff shows, by the navigator's index,
/// after an inserted page too: each side labelled with its own page number, the page the pair
/// lacks saying so, and what changed marked at once.
/// `}` and `{` step by pair, `+` keeps the pair at the top, and Esc goes back to the text where
/// it was; the files taking the keys close it too.
#[cfg(feature = "pdf")]
#[test]
fn the_page_viewer_opens_at_the_text_s_page_pair() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(pdf_review(dir.path()));
    host.update(|model| model.show_file("doc.pdf"));
    host.settle();
    host.dispatch(Action::NextPage);
    host.present_current();
    host.dispatch(Action::NextPage);
    host.settle();
    assert_eq!(
        host.model().page_navigator().as_deref(),
        Some("Head 4/5 · added page")
    );

    // The viewer takes the diff's place and the keys; nothing renders before its viewport is
    // measured.
    host.present_current();
    host.dispatch(Action::ViewPages);
    assert!(host.model().viewing_pages());
    assert_eq!(host.model().area(), crate::keymap::Area::Pages);
    host.settle();
    host.update(|model| model.measure_pages(PAGES_VIEWPORT));
    assert_eq!(viewer_top(&host), 3);
    // The pair in view and one more on either side, the one in view rendering first.
    assert_eq!(
        viewer_rows(&host),
        [
            (
                2,
                "Base 3/4 [empty]".to_owned(),
                "Head 3/5 · same text [empty]".to_owned()
            ),
            (
                3,
                " [No paired page]".to_owned(),
                "Head 4/5 · added page [empty]".to_owned()
            ),
            (
                4,
                "Base 4/4 [empty]".to_owned(),
                "Head 5/5 · same text [empty]".to_owned()
            ),
        ]
    );
    host.settle();
    assert_eq!(viewer_rows(&host)[1].2, "Head 4/5 · added page [rendered]");

    // `}` puts the next pair at the top; past the last, the rows scroll to their end, and then
    // there is no more.
    host.present_current();
    host.dispatch(Action::NextPage);
    assert_eq!(viewer_top(&host), 4);
    host.present_current();
    host.dispatch(Action::NextPage);
    host.present_current();
    host.dispatch(Action::NextPage);
    assert_eq!(host.model().status(), "");
    // `{` goes to the top of the pair scrolled into, then to the one before.
    host.present_current();
    host.dispatch(Action::PreviousPage);
    host.present_current();
    host.dispatch(Action::PreviousPage);
    assert_eq!(viewer_top(&host), 3);
    // Zoomed in, the same pair stays at the top, and `0` fits the width again.
    host.dispatch(Action::ZoomPagesIn);
    assert_eq!(viewer_top(&host), 3);
    let header = |host: &Host| {
        let palette = crate::paint::Palette::of(host.model());
        line_of(
            &crate::paint::pages::pages(host.model(), &palette)
                .unwrap()
                .header,
        )
    };
    assert_eq!(header(&host), "page pair 4 of 5 · 125%");
    host.dispatch(Action::FitPages);
    assert_eq!(header(&host), "page pair 4 of 5 · fit width");

    // `PgDn` scrolls half the viewport down within the pair.
    host.present_current();
    host.dispatch(Action::HalfPageDown);
    let top = host.model().page_view().unwrap().viewer.top;
    assert_eq!(top.pair, 3);
    assert!((top.within - 300.0 / 730.0).abs() < 1e-4, "{top:?}");

    // Esc goes back to the text at the page it showed, which has the keys.
    host.present_current();
    host.dispatch(Action::ViewPages);
    assert!(!host.model().viewing_pages());
    assert_eq!(host.model().area(), crate::keymap::Area::Diff);
    assert_eq!(
        host.model().page_navigator().as_deref(),
        Some("Head 4/5 · added page")
    );
    // The files taking the keys close the viewer, which never keeps them.
    host.present_current();
    host.dispatch(Action::ViewPages);
    assert!(host.model().viewing_pages());
    host.present_current();
    host.dispatch(Action::FocusTree);
    assert!(!host.model().viewing_pages());
    assert_eq!(host.model().area(), crate::keymap::Area::Tree);
}

/// Only the pairs in view render, one at a time in the comparison's job: a render whose pair
/// scrolled away stops before it renders, one that ends with its pair out of view lands
/// nothing, and the pair in view now renders next.
/// What a render's pixels showed marks its pair, and `o` tints them; another file shown while a
/// render waits closes the viewer, whose render stops and never shows under it, and the other
/// file's comparison lands.
#[cfg(feature = "pdf")]
#[test]
fn the_page_viewer_renders_only_what_shows() {
    use crate::pdf::testing::pdf;
    let dir = tempfile::tempdir().unwrap();
    let pages = ["One", "Two", "Three", "Four", "Five"];
    let mut changed = pages;
    changed[3] = "4";
    let png = |shade| {
        image_file(
            &filled(2, 2, [shade, shade, shade, 255]),
            image::ImageFormat::Png,
        )
    };
    let review = review_of(
        dir.path(),
        &[("doc.pdf", pdf(&pages)), ("other.png", png(1))],
        &[("doc.pdf", pdf(&changed)), ("other.png", png(2))],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("doc.pdf"));
    host.settle();
    host.dispatch(Action::PreviousPage);
    host.dispatch(Action::PreviousPage);
    host.dispatch(Action::PreviousPage);
    host.present_current();
    host.dispatch(Action::ViewPages);
    host.settle();
    host.update(|model| model.measure_pages(PAGES_VIEWPORT));
    assert_eq!(viewer_top(&host), 0);
    let rendering = |host: &Host| {
        host.jobs
            .iter()
            .filter(|job| job.lane() == pool::Lane::Selected)
            .count()
    };
    assert_eq!(rendering(&host), 1, "one render at a time");

    // Scrolled two rows on before the render of the first pair ran: it stops before it renders
    // and lands nothing, and the pair in view now renders next.
    let first = host.jobs.pop_front().unwrap();
    host.update(|model| model.scroll_pages(730.0 * 2.0, 0.0));
    let stopped = first.run();
    assert!(matches!(*stopped.outcome, Outcome::Compared(None)));
    host.complete(stopped);
    assert_eq!(rendering(&host), 1);
    // That render ends with its pair scrolled away again, and is not kept.
    let second = host.run_job();
    host.update(|model| model.scroll_pages(-730.0 * 2.0, 0.0));
    host.complete(second);
    host.settle();
    let rows = viewer_rows(&host);
    assert!(rows[0].2.ends_with("[rendered]"), "{rows:#?}");
    assert!(
        rows.iter()
            .skip(1)
            .all(|row| !row.2.ends_with("[rendered]")),
        "{rows:#?}"
    );

    // The changed page's pixels mark its pair once it renders, and `o` tints them.
    host.dispatch(Action::ToggleChangedPixels);
    assert_eq!(host.model().status(), "No changed pixels here");
    host.update(|model| model.scroll_pages(730.0 * 3.0, 0.0));
    host.settle();
    let rows = viewer_rows(&host);
    let head = &rows.iter().find(|row| row.0 == 3).unwrap().2;
    assert!(head.starts_with("Head 4/5 · text changed · "), "{head}");
    assert!(head.ends_with(" of pixels changed [rendered]"), "{head}");
    host.dispatch(Action::ToggleChangedPixels);
    assert!(host.model().changed_pixels_shown());

    // Another file shown while the next pair's render waits closes the viewer: the render
    // stops, its renders go with it, and the other file's comparison lands.
    host.update(|model| model.scroll_pages(730.0, 0.0));
    let waiting = host.jobs.pop_front().unwrap();
    host.update(|model| model.show_file("other.png"));
    assert!(!host.model().viewing_pages());
    let stopped = waiting.run();
    assert!(matches!(*stopped.outcome, Outcome::Compared(None)));
    host.complete(stopped);
    host.settle();
    assert_eq!(host.model().page_rasters().count(), 0);
    assert!(host.model().comparison().is_some());
}

/// A failure delivered after another PDF's viewer is measured releases the render slot.
#[cfg(feature = "pdf")]
#[test]
fn a_late_render_failure_starts_the_viewers_waiting_render() {
    use super::compare::{CompareResult, Compared};
    use super::pages::Failure;
    use crate::pdf::testing::pdf;

    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[("a.pdf", pdf(&["A"])), ("b.pdf", pdf(&["B"]))],
        &[("a.pdf", pdf(&["Alpha"])), ("b.pdf", pdf(&["Beta"]))],
    );
    let mut host = Host::open(review);
    let view = |host: &mut Host, path| {
        host.update(|model| model.show_file(path));
        host.settle();
        host.present_current();
        host.dispatch(Action::ViewPages);
        host.update(|model| model.measure_pages(PAGES_VIEWPORT));
    };
    view(&mut host, "a.pdf");
    let mut late = run_until(&mut host, |outcome| {
        matches!(outcome, Outcome::Compared(Some(_)))
    });
    let Outcome::Compared(Some(render)) = &mut *late.outcome else {
        panic!("the render did not finish");
    };
    let CompareResult::Image(Compared { pair, .. }) = &**render else {
        panic!("the fixture did not render");
    };
    **render = CompareResult::Failed {
        pair: pair.clone(),
        failure: Failure::Terminal("head exceeded the PDF time limit".to_owned()),
    };

    view(&mut host, "b.pdf");
    assert_eq!(host.model().page_rasters().count(), 0);
    host.complete(late);
    host.settle();
    let rows = viewer_rows(&host);
    assert!(rows[0].2.ends_with("[rendered]"), "{rows:#?}");
}

/// In a terminal, the selected page pair renders above the text, a page only the head has
/// saying so, `P` shows and hides it, and no viewer opens.
#[cfg(feature = "pdf")]
#[test]
fn a_terminal_renders_the_page_pair_above_the_text() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = in_terminal(pdf_review(dir.path()));
    host.update(|model| model.show_file("doc.pdf"));
    host.settle();
    assert_eq!(compared_page(&host), Some((Some(2), Some(2))));
    let comparison = |host: &Host| {
        crate::paint::images::comparison(host.model(), &crate::paint::Palette::of(host.model()))
            .unwrap()
    };
    let shown = comparison(&host);
    assert_eq!(shown.head.detail.text, "PDF page 2 · 200 × 280 pt");
    assert!(
        line_of(&shown.status).contains("pixels changed"),
        "{:?}",
        line_of(&shown.status)
    );
    host.dispatch(Action::NextPage);
    host.dispatch(Action::NextPage);
    host.settle();
    assert_eq!(compared_page(&host), Some((None, Some(4))));
    assert_eq!(
        comparison(&host)
            .base
            .note
            .as_ref()
            .map(|note| note.text.as_str()),
        Some("none: the page is new")
    );
    host.dispatch(Action::PreviousPage);
    host.dispatch(Action::PreviousPage);
    host.present_current();
    host.dispatch(Action::ViewPages);
    assert!(!host.model().viewing_pages());
    host.dispatch(Action::TogglePages);
    assert!(!host.model().pages_shown());
    let texts = row_texts(&host);
    assert!(
        texts.contains(
            &"Base 2/4 → Head 2/5 · text changed · } next page · { previous · P shows the pages"
                .to_owned()
        ),
        "{texts:#?}"
    );
}

/// A checkout whose `a.rs` and `b.rs` changed from `main`, recorded twice by its review:
/// revision 1 with `a.rs` accepted and a note on `b.rs`, revision 2 with both statements of
/// `a.rs` changed again and the first change approved on its own; and the window over it
/// opening as the model's opener opens it, whose opening job waits to run.
/// With `stale`, the cache holds no analysis or correspondence, as after the format changed.
/// Returns it with the working tree.
fn recorded_checkout(dir: &Path, stale: bool) -> (Host, std::path::PathBuf) {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(repo.join("a.rs"), "fn a() {}\n").unwrap();
    std::fs::write(repo.join("b.rs"), "fn b() {}\n").unwrap();
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "base"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let data = dir.join("data");
    {
        let review =
            Review::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
        std::fs::write(repo.join("a.rs"), statements(&[10, 40], "1")).unwrap();
        std::fs::write(repo.join("b.rs"), "fn b() { b(); }\n").unwrap();
        review.refresh().unwrap();
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        review
            .mark(&view, &view.units_of_file("a.rs"), MarkVerdict::Accepted)
            .unwrap();
        review
            .note(&view, view.units_of_file("b.rs")[0], "why?")
            .unwrap();
        std::fs::write(repo.join("a.rs"), statements(&[10, 40], "2")).unwrap();
        review.refresh().unwrap();
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let unit = view.units_of_file("a.rs")[0];
        review
            .approve_run(&view, &shown_change(&review, unit, 0))
            .unwrap();
        if stale {
            std::fs::remove_dir_all(review.dir().root().join("analysis")).unwrap();
        }
    }
    let loaded =
        crate::launch::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
    (Host::opening(loaded, settings()), repo)
}

/// A note whose hunk split shows at the top of its file's diff, saying which unit it was written
/// on, and in the overview, which still has it once the file has no changes left.
#[test]
fn a_note_that_lost_its_hunk_still_shows() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(repo.join("a.rs"), statements(&[], "0")).unwrap();
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "base"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let data = dir.path().join("data");
    let checkout = || review_core::Repo::discover(&repo).unwrap();
    {
        let review = Review::open_checkout(&data, checkout()).unwrap();
        std::fs::write(repo.join("a.rs"), statements(&[10, 11, 12], "1")).unwrap();
        review.refresh().unwrap();
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let unit = view.units_of_file("a.rs")[0];
        review
            .note(
                &view,
                unit,
                indoc! {"
            must stay
            positive"},
            )
            .unwrap();
    }
    let overview = |host: &Host| {
        let palette = crate::paint::Palette::of(host.model());
        let notes = crate::paint::overview::overview(host.model(), &palette).notes;
        notes
            .into_iter()
            .map(|note| {
                let lines: Vec<String> = note.lines.into_iter().map(|line| line.text).collect();
                (note.origin.text, lines)
            })
            .collect::<Vec<_>>()
    };

    // On its hunk, the note is no news for the overview.
    let loaded = crate::launch::open_checkout(&data, checkout()).unwrap();
    let mut host = Host::open_loaded(loaded, settings());
    host.settle();
    assert_eq!(note_tags(host.model()), ["note · revision 1"]);
    assert_eq!(overview(&host), []);

    std::fs::write(repo.join("a.rs"), statements(&[10, 12], "1")).unwrap();
    host.update(Model::changed);
    host.settle();
    let texts = row_texts(&host);
    assert!(
        texts[1..].starts_with(&[
            "must stay [outdated note · u1-0000]".to_owned(),
            "positive".to_owned()
        ]),
        "the note leads the file's diff: {texts:#?}"
    );
    let kept = [(
        "a.rs · u1-0000".to_owned(),
        ["must stay", "positive"].map(str::to_owned).to_vec(),
    )];
    assert_eq!(overview(&host), kept);

    std::fs::write(repo.join("a.rs"), statements(&[], "0")).unwrap();
    host.update(Model::changed);
    host.settle();
    assert_eq!(file_paths(&host.model().tree), Vec::<&str>::new());
    assert_eq!(overview(&host), kept);
}

/// The window over a checkout whose `a.rs` has one change, at its bottom, which is selected, in
/// a capture nothing recorded yet, with the working tree and the review.
fn unrecorded_hunk(dir: &Path) -> (Host, std::path::PathBuf, Review) {
    let (mut host, repo) = checkout_host(dir);
    std::fs::write(repo.join("a.rs"), two_hunks("1", "after")).unwrap();
    host.update(Model::changed);
    host.settle();
    host.dispatch(Action::FocusDiff);
    host.update(|model| model.select_hunk_at_once(0));
    host.settle();
    host.draw();
    let checkout = review_core::Repo::discover(&repo).unwrap();
    let review = Review::open_checkout(&dir.join("data"), checkout).unwrap();
    assert!(review.history().unwrap().current().is_none());
    (host, repo, review)
}

/// The ID of the unit of `a.rs` in the last recorded revision, and that ID with the review's tag
/// as `Y` copies it.
fn recorded_unit(review: &Review) -> (UnitId, String) {
    let history = review.history().unwrap();
    let unit = history.current_view().unwrap().units_of_file("a.rs")[0];
    let tag = review.key().tag();
    (unit, review_core::Tagged { id: unit, tag }.to_string())
}

/// The unit ID that `Y` copies carries the review's tag, and names a recorded revision: a
/// capture nothing recorded yet is recorded first, so the ID still names its hunk once the
/// working tree moved on.
#[test]
fn a_copied_unit_id_keeps_naming_its_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo, review) = unrecorded_hunk(dir.path());
    host.dispatch(Action::YankUnitId);
    assert!(host.copied.is_empty(), "its revision is not recorded yet");
    host.settle();
    let (unit, copied) = recorded_unit(&review);
    assert_eq!(host.copied, [copied]);

    std::fs::write(repo.join("a.rs"), two_hunks("before", "after")).unwrap();
    review.refresh().unwrap();
    let history = review.history().unwrap();
    assert_ne!(history.current(), Some(unit.revision()));
    let view = history.view(unit.revision()).unwrap();
    assert!(view.excerpt(unit, 80).unwrap().contains("after"));
}

/// In a recorded revision, the unit ID is copied at once.
#[test]
fn a_recorded_unit_id_is_copied_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let (loaded, repo) = {
        let (_, repo, review) = unrecorded_hunk(dir.path());
        review.refresh().unwrap();
        let checkout = review_core::Repo::discover(&repo).unwrap();
        let data = dir.path().join("data");
        (crate::launch::open_checkout(&data, checkout).unwrap(), repo)
    };
    let mut host = Host::open_loaded(loaded, settings());
    host.settle();
    host.dispatch(Action::FocusDiff);
    host.update(|model| model.select_hunk_at_once(0));
    host.settle();
    host.draw();
    host.dispatch(Action::YankUnitId);
    let checkout = review_core::Repo::discover(&repo).unwrap();
    let review = Review::open_checkout(&dir.path().join("data"), checkout).unwrap();
    assert_eq!(host.copied, [recorded_unit(&review).1]);
}

/// Of the copies asked for while a unit ID waits for its capture, only the newest lands, a text
/// or another ID.
#[test]
fn only_the_newest_copy_lands() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _, review) = unrecorded_hunk(dir.path());
    host.dispatch(Action::YankUnitId);
    host.dispatch(Action::YankUnitId);
    host.settle();
    assert_eq!(host.copied, [recorded_unit(&review).1]);

    let dir = tempfile::tempdir().unwrap();
    let (mut host, ..) = unrecorded_hunk(dir.path());
    host.dispatch(Action::YankUnitId);
    host.update(|model| model.copy_text("later".to_owned()));
    host.settle();
    assert_eq!(host.copied, ["later"]);
}

/// A capture whose number another process's capture took can no longer be recorded, so no ID of
/// it is copied, and the window catches up with what is there now.
#[test]
fn a_unit_id_of_an_overtaken_capture_is_not_copied() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo, review) = unrecorded_hunk(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("before", "after")).unwrap();
    review.refresh().unwrap();
    host.dispatch(Action::YankUnitId);
    let completion = host.run_job();
    host.complete(completion);
    assert!(host.copied.is_empty(), "{:?}", host.copied);
    let status = status_text(host.model());
    assert!(status.starts_with("Not copied: "), "{status}");

    host.settle();
    assert_eq!(host.model().rows.hunks.len(), 2);
}

/// Runs the jobs that verify the review behind its pending view: the replay and the confirmed
/// capture in the background lane, and the lookup of the pull request on a thread of its own,
/// landing each while every other job waits, until the verified review waits for its frame.
fn verify_behind(host: &mut Host) {
    loop {
        let position = host
            .jobs
            .iter()
            .position(|job| matches!(job.lane(), pool::Lane::Background | pool::Lane::Own))
            .expect("the verification waits");
        let completion = host.jobs.remove(position).unwrap().run();
        let verified = matches!(*completion.outcome, Outcome::Verified(..));
        host.complete(completion);
        if verified {
            return;
        }
    }
}

/// Runs the waiting jobs in order, landing each, until one hands back what `wanted` picks,
/// whose completion it returns unapplied.
fn run_until(host: &mut Host, wanted: impl Fn(&Outcome) -> bool) -> Completion {
    loop {
        let completion = host.run_job();
        if wanted(&completion.outcome) {
            return completion;
        }
        host.complete(completion);
    }
}

/// Opens the review `host` opens and draws the frame that shows it.
fn show_opened(host: &mut Host) {
    let opened = run_until(host, |outcome| matches!(outcome, Outcome::Opened(_)));
    host.complete(opened);
    host.draw();
}

/// Every event in the log of `review`.
fn logged(review: &Review) -> Vec<review_core::store::events::Event> {
    review_core::store::log::LogTail::new(review.dir())
        .poll()
        .unwrap()
}

/// The checkout's review shows its last recorded revision at once, with its changes from the
/// cache, or after the format changed, its changed files until their analysis lands; the
/// reviewer moves between files while the review state is checked, and nothing counts.
#[test]
fn the_last_recorded_revision_shows_while_the_review_is_checked() {
    for stale in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, _repo) = recorded_checkout(dir.path(), stale);
        // The panes show empty while the review opens, with no card in the diff's place.
        let model = host.model();
        assert!(matches!(model.phase, Phase::Loading));
        assert!(model.sidebar_shown());
        assert_eq!(card(model), None);
        assert_eq!(crate::paint::header::no_file(model), "");
        show_opened(&mut host);
        let model = host.model();
        // Until the changes are analyzed, the diff stays empty, with no card either.
        assert_eq!(card(model), None, "stale: {stale}");
        let checking = model.checking().expect("the pending view shows");
        assert_eq!(checking.record.unwrap().number.get(), 2);
        assert_eq!(checking.changes, !stale, "stale: {stale}");
        assert!(model.snapshot.is_none());
        assert_eq!(file_paths(&model.tree), ["a.rs", "b.rs"]);
        assert_eq!(model.totals(), (0, 0), "nothing counts");
        assert!(model.busy(), "the review is checked behind it");

        host.update(|model| model.show_file("b.rs"));
        assert_eq!(host.model().selected.as_deref(), Some("b.rs"));
        if stale {
            assert!(host.model().rows.hunks.is_empty(), "nothing to lay out yet");
            let analyzed = run_until(&mut host, |outcome| matches!(outcome, Outcome::Analyzed(_)));
            host.complete(analyzed);
        }
        host.draw();
        // b.rs lays out with the frame after its text, which the pending view did not bring, is
        // read.
        let read = run_until(&mut host, |outcome| {
            matches!(outcome, Outcome::TextsRead(_))
        });
        host.complete(read);
        host.draw();
        let model = host.model();
        assert_eq!(model.selected.as_deref(), Some("b.rs"));
        assert_eq!(model.rows.hunks.len(), 1, "stale: {stale}");
        assert_eq!(model.hunk_badge(0), None, "no unit stands anywhere");
        assert!(model.checking().is_some_and(|checking| checking.changes));
    }
}

/// The analysis of the last recorded revision shows only with the next frame, keeping the file
/// the reviewer moved to, so a key handled before that frame acts on the files the last frame
/// showed.
#[test]
fn a_late_analysis_shows_with_the_next_frame() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), true);
    show_opened(&mut host);
    let analyzed = run_until(&mut host, |outcome| matches!(outcome, Outcome::Analyzed(_)));
    host.update(|model| model.show_file("b.rs"));
    host.complete(analyzed);
    assert!(host.model().publishes());
    host.present_current();
    host.dispatch(Action::FocusDiff);
    assert!(
        host.model().rows.hunks.is_empty(),
        "the changes showed before a frame"
    );

    host.draw();
    let model = host.model();
    assert_eq!(model.selected.as_deref(), Some("b.rs"));
    // The analysis brought the text of a.rs, selected when it was asked for, so b.rs waits for
    // its own, with no card meanwhile.
    assert!(model.rows.is_empty(), "b.rs lays out without its text");
    assert_eq!(card(model), None);
    let read = run_until(&mut host, |outcome| {
        matches!(outcome, Outcome::TextsRead(_))
    });
    host.complete(read);
    host.draw();
    let model = host.model();
    assert_eq!(
        model.rows.files.first().map(|file| file.path.as_str()),
        Some("b.rs")
    );
    assert_eq!(model.rows.hunks.len(), 1);
}

/// Whether the diff shows line `line` of the head file.
fn shows_line(model: &Model, line: usize) -> bool {
    model.rows.all_rows().iter().any(|row| {
        row.cells()
            .any(|cell| cell.head.as_ref().is_some_and(|head| head.line == line))
    })
}

/// A file's diff lays out once, with its context: the file the pending view shows first comes
/// with its text, and a file selected before its text is read shows nothing, not even a card,
/// until it is, rather than its changes alone first.
#[test]
fn a_diff_lays_out_once_with_its_context() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(repo.join("a.rs"), statements(&[], "0")).unwrap();
    std::fs::write(repo.join("b.rs"), statements(&[], "0")).unwrap();
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "base"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let data = dir.path().join("data");
    {
        let review =
            Review::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
        std::fs::write(repo.join("a.rs"), statements(&[10, 40], "1")).unwrap();
        std::fs::write(repo.join("b.rs"), statements(&[20], "1")).unwrap();
        review.refresh().unwrap();
    }
    let loaded =
        crate::launch::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
    let mut host = Host::opening(loaded, settings());

    // a.rs shows line 9, `let v7`, unchanged before its first change, with its first frame.
    show_opened(&mut host);
    let model = host.model();
    assert!(model.checking().is_some(), "the pending view shows");
    assert_eq!(model.selected.as_deref(), Some("a.rs"));
    assert!(shows_line(model, 9), "a.rs shows its changes alone");

    // b.rs, whose text is still being read, shows nothing until it is, then the whole file.
    host.update(|model| model.show_file("b.rs"));
    let model = host.model();
    assert!(model.rows.is_empty(), "b.rs shows its changes alone");
    assert_eq!(card(model), None);
    let read = run_until(&mut host, |outcome| {
        matches!(outcome, Outcome::TextsRead(_))
    });
    host.complete(read);
    host.draw();
    assert!(shows_line(host.model(), 20), "b.rs shows its changes alone");
}

/// A file whose rows waited for its text shows them with the next frame that can: not one
/// drawn under the overview, so Esc and Space handled together after it act on nothing, as no
/// frame showed the file's diff.
#[test]
fn rows_that_waited_for_their_text_show_with_the_next_frame() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), false);
    show_opened(&mut host);
    // The review is verified while b.rs's text, asked for by the pending view, is still read.
    verify_behind(&mut host);
    host.draw();
    assert!(
        host.model().checking().is_none(),
        "the verified review shows"
    );
    host.update(|model| model.show_file("b.rs"));
    assert!(host.model().rows.is_empty(), "b.rs waits for its text");
    host.dispatch(Action::ToggleOverview);
    assert_eq!(host.model().overlay, Some(Overlay::Overview));
    let events = std::fs::read(host.review.dir().events()).unwrap();

    // The text lands, and a frame draws under the overview, which keeps b.rs waiting.
    let read = run_until(&mut host, |outcome| {
        matches!(outcome, Outcome::TextsRead(_))
    });
    host.complete(read);
    assert!(!host.model().publishes(), "the overview holds b.rs back");
    host.draw();
    assert!(
        host.model().rows.is_empty(),
        "b.rs laid out under the overview"
    );

    // Esc and Space come together, before the frame that shows b.rs.
    host.key(Action::CloseOverlay, false);
    host.key(Action::ToggleApprove, false);
    assert!(host.model().saves.is_empty() && host.model().pending.is_empty());
    host.settle();
    assert_eq!(
        std::fs::read(host.review.dir().events()).unwrap(),
        events,
        "a key marked a diff no frame showed"
    );

    // Once a frame showed b.rs, Space marks it.
    assert!(!host.model().rows.is_empty(), "b.rs shows");
    host.key(Action::ToggleApprove, false);
    host.settle();
    assert!(
        matches!(
            logged(&host.review).pop(),
            Some(review_core::store::events::Event::Mark(_))
        ),
        "the key marked nothing"
    );
}

/// After a format change, the review is verified only once the analysis showed, with the text
/// it brought and the reads it asked for, so the verification reads no text again.
#[test]
fn a_late_analysis_shows_before_the_review_is_verified() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), true);
    show_opened(&mut host);
    let analyzed = run_until(&mut host, |outcome| matches!(outcome, Outcome::Analyzed(_)));
    host.complete(analyzed);
    while let Some(job) = host.jobs.pop_front() {
        let completion = job.run();
        assert!(
            !matches!(*completion.outcome, Outcome::Verified(..)),
            "the review is verified before its analysis shows"
        );
        host.complete(completion);
    }
    host.draw();
    let verified = run_until(&mut host, |outcome| {
        matches!(outcome, Outcome::Verified(..))
    });
    let Outcome::Verified(Ok(confirmed), _) = &*verified.outcome else {
        panic!("the review should be verified");
    };
    assert!(
        confirmed.texts.is_empty(),
        "the prepared texts were requested again"
    );
    host.complete(verified);
}

/// A grant read again shows dimmed, at the same width, until the reading lands: it is the last
/// one read, not one known to apply now.
#[test]
fn a_grant_read_again_shows_as_the_last_one_read() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    host.update(Model::changed);
    host.settle();
    trust(&mut host);
    let label = |model: &Model| {
        crate::paint::bars::sync_label(
            model,
            &crate::paint::Palette::of(model),
            std::time::SystemTime::now(),
            f32::MAX,
            |text| scroll::float(text.chars().count()),
        )
        .into_iter()
        .find(|piece| piece.text == "trusted")
        .expect("the grant shows")
        .color
    };
    let palette = crate::paint::Palette::of(host.model());
    assert_eq!(label(host.model()), palette.flagged);

    // A capture of the same code reads trust again.
    host.update(Model::changed);
    let captured = host.run_newest_job();
    host.complete(captured);
    host.draw();
    assert!(host.model().trust_rereading());
    assert_eq!(label(host.model()), palette.faint);
    host.settle();
    assert_eq!(label(host.model()), palette.flagged);
}

/// The trust on the status line never goes unknown while it is read again: not as the pending
/// view gives way to the verified review, nor as a capture of the same code after it reads it.
#[test]
fn the_trust_shown_never_goes_unknown_across_promotion() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), false);
    show_opened(&mut host);
    // Every job lands with a frame after it, each of which shows the checkout untrusted.
    let land_all = |host: &mut Host| {
        while let Some(job) = host.jobs.pop_front() {
            let completion = job.run();
            host.complete(completion);
            host.draw();
            let bar = bar(host.model());
            assert!(bar.ends_with(" · untrusted"), "{bar}");
        }
    };
    land_all(&mut host);
    assert!(
        host.model().checking().is_none(),
        "the verified review shows"
    );
    host.update(Model::changed);
    land_all(&mut host);
}

/// A review key on the pending view records nothing, also once the verified review waits for a
/// frame, and is never replayed; once that frame shows the review, the key marks the unit
/// shown, naming its evidence there.
#[test]
fn a_key_on_the_pending_view_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), false);
    show_opened(&mut host);
    host.update(|model| model.show_file("b.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    let events = std::fs::read(host.review.dir().events()).unwrap();

    let verified = run_until(&mut host, |outcome| {
        matches!(outcome, Outcome::Verified(..))
    });
    host.complete(verified);
    host.key(Action::ToggleApprove, false);
    assert_eq!(host.model().status(), super::pending::CHECKING);
    assert!(host.model().saves.is_empty() && host.model().pending.is_empty());
    host.settle();
    assert!(
        host.model().checking().is_none(),
        "the verified review shows"
    );
    assert_eq!(
        std::fs::read(host.review.dir().events()).unwrap(),
        events,
        "a key on the pending view recorded something"
    );
    // A repeat of the key held since the pending view acts on nothing the verified review
    // shows, even on the very unit its press was refused on.
    host.key(Action::ToggleApprove, true);
    host.settle();
    assert_eq!(
        std::fs::read(host.review.dir().events()).unwrap(),
        events,
        "a key held since the pending view marked the verified review"
    );

    let model = host.model();
    assert_eq!(model.selected.as_deref(), Some("b.rs"), "the file stays");
    let unit = model.hunk_units()[0];
    let evidence = model.view().unwrap().evidence_digest(unit).unwrap();
    host.review_frame();
    host.key(Action::ToggleApprove, false);
    host.settle();
    let Some(review_core::store::events::Event::Mark(mark)) = logged(&host.review).pop() else {
        panic!("the key marked nothing");
    };
    assert_eq!((mark.revision, mark.unit), (unit.revision(), unit.index()));
    assert_eq!(mark.evidence, evidence);
}

/// The pending view opens the whole file, where the review keys mark nothing either, and the
/// overview, which reads the verified review, says it waits for it.
#[test]
fn the_pending_view_opens_the_whole_file() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), false);
    show_opened(&mut host);
    host.update(|model| model.show_file("b.rs"));
    let read = run_until(&mut host, |outcome| {
        matches!(outcome, Outcome::TextsRead(_))
    });
    host.complete(read);
    let events = std::fs::read(host.review.dir().events()).unwrap();

    host.dispatch(Action::ToggleBuffer);
    assert_eq!(host.model().mode, Mode::Buffer);
    host.key(Action::ToggleApprove, false);
    assert_eq!(host.model().status(), super::pending::CHECKING);
    host.present_current();
    host.dispatch(Action::ToggleOverview);
    assert_eq!(host.model().status(), super::pending::WAITS);
    assert_eq!(host.model().overlay, None);
    assert!(host.model().checking().is_some(), "still pending");
    assert_eq!(std::fs::read(host.review.dir().events()).unwrap(), events);
}

/// The review verified behind its last recorded revision, after the format changed, derives the
/// standings, the partial approval and the note a review read from the start derives.
#[test]
fn the_verified_review_is_the_one_read_from_the_start() {
    for stale in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, _repo) = recorded_checkout(dir.path(), stale);
        show_opened(&mut host);
        host.settle();
        let model = host.model();
        assert!(model.checking().is_none(), "the verified review shows");
        let shown = &model.snapshot.as_ref().unwrap().history;
        let fresh = Review::load(&dir.path().join("data"), host.review.key())
            .unwrap()
            .history_for_display(&|_| {})
            .unwrap();
        assert_eq!(shown.revisions(), fresh.revisions(), "stale: {stale}");
        assert_eq!(shown.version(), fresh.version());
        assert_eq!(shown.warnings(), fresh.warnings());
        for record in fresh.revisions() {
            let expected = fresh.view(record.number).unwrap();
            let actual = shown.view(record.number).unwrap();
            assert_eq!(actual.notes(), expected.notes());
            assert_eq!(actual.unit_ids(), expected.unit_ids());
            for unit in expected.unit_ids() {
                assert_eq!(
                    actual.evidence_digest(unit).unwrap(),
                    expected.evidence_digest(unit).unwrap()
                );
                assert_eq!(
                    actual.standing(unit).unwrap(),
                    expected.standing(unit).unwrap()
                );
                assert_eq!(
                    actual.since_reviewed(unit).unwrap(),
                    expected.since_reviewed(unit).unwrap()
                );
            }
        }
        let view = fresh.current_view().unwrap();
        assert_eq!(view.notes().len(), 1);
        assert!(matches!(
            view.since_reviewed(view.units_of_file("a.rs")[0]),
            Ok(Some(review_core::SinceReviewed::Delta(_)))
        ));
    }
}

/// A record another window appends while the review opens shows once the review is verified,
/// since the verification reads on from where the pending view read the log; a log replaced
/// meanwhile ends the review over the pending view.
#[test]
fn the_verification_reads_on_from_the_pending_view() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), false);
    show_opened(&mut host);
    let other = Review::load(&dir.path().join("data"), host.review.key()).unwrap();
    let history = other.history().unwrap();
    let view = history.current_view().unwrap();
    other
        .mark(&view, &view.units_of_file("b.rs"), MarkVerdict::Accepted)
        .unwrap();
    host.settle();
    assert_eq!(host.model().file_totals(), (1, 2), "b.rs is done");

    // A shorter log, which every platform tells apart from the one read, and where the
    // platform tells files apart, a copy of the same bytes.
    let shorter: fn(&[u8]) -> Vec<u8> = |bytes| {
        let last = bytes[..bytes.len() - 1]
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |newline| newline + 1);
        bytes[..last].to_vec()
    };
    let replacements = if cfg!(unix) {
        vec![shorter, <[u8]>::to_vec]
    } else {
        vec![shorter]
    };
    for replacement in replacements {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, _repo) = recorded_checkout(dir.path(), false);
        show_opened(&mut host);
        let log = host.review.dir().events();
        let copy = log.with_extension("copy");
        std::fs::write(&copy, replacement(&std::fs::read(&log).unwrap())).unwrap();
        std::fs::rename(&copy, &log).unwrap();
        host.settle();
        let model = host.model();
        assert_eq!(model.replaced(), Some(Replaced::Log));
        assert!(model.checking().is_some(), "the pending view stays");
        assert!(!model.busy());
        host.review_frame();
        host.dispatch(Action::ToggleApprove);
        assert!(host.model().saves.is_empty());
    }
}

#[test]
fn verification_does_not_keep_a_pending_line_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = recorded_checkout(dir.path(), false);
    show_opened(&mut host);
    host.update(|model| model.show_file("b.rs"));
    let read = run_until(&mut host, |outcome| {
        matches!(outcome, Outcome::TextsRead(_))
    });
    host.complete(read);
    host.draw();
    host.dispatch(Action::FocusDiff);
    folder_search(&mut host, "b();");
    assert!(host.model().current_match().is_some());
    assert!(matches!(host.model().cursor.on, super::cursor::On::Line(_)));
    host.present_current();
    host.dispatch(Action::ToggleScrollMode);
    std::fs::write(
        repo.join("b.rs"),
        indoc!(
            "
            fn b() { b(); }
            fn c() { c(); }
        "
        ),
    )
    .unwrap();

    host.settle();
    folder_match_frame(&mut host);
    assert!(host.model().checking().is_none());
    assert!(host.model().current_match().is_none());
    assert!(host.model().scrolled_from.is_none());
}

/// A whole file opened from the pending view opens again from the verified review, which shows
/// the file as the checkout has it now, or else the diff does: never the pending view's text
/// under the verified review's markers.
#[test]
fn a_whole_file_opened_while_pending_shows_the_verified_text() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = recorded_checkout(dir.path(), false);
    show_opened(&mut host);
    // The verification captures the checkout as it is now, past the recorded revision.
    std::fs::write(repo.join("b.rs"), "fn b() { b(); b(); }\n").unwrap();
    host.update(|model| model.show_file("b.rs"));
    let read = run_until(&mut host, |outcome| {
        matches!(outcome, Outcome::TextsRead(_))
    });
    host.complete(read);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    assert_eq!(
        host.model().buffer.as_ref().unwrap().lines.lines,
        ["fn b() { b(); }"]
    );

    host.settle();
    let model = host.model();
    assert!(model.checking().is_none(), "the verified review shows");
    match &model.buffer {
        Some(buffer) => {
            assert_eq!(model.mode, Mode::Buffer);
            assert_eq!(buffer.lines.lines, ["fn b() { b(); b(); }"]);
        }
        None => assert_eq!(model.mode, Mode::Diff),
    }
}

/// A whole file reopened from the verified review shows its cursor where the reviewer left it
/// with the first verified frame, even a viewport away from the hunk the diff selects there.
#[test]
fn a_reopened_whole_file_shows_its_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), false);
    // The buffer shows ten rows, fewer than lie between a.rs's two changes, `let v10` and
    // `let v40`.
    let window = Geometry {
        heights: Heights {
            buffer: Some(10.0),
            ..fixed_window().heights
        },
        ..fixed_window()
    };
    let lay_out =
        |host: &mut Host| host.update(|model| layout_frame(model, window, Instant::now()));
    lay_out(&mut host);
    show_opened(&mut host);
    host.update(|model| model.show_file("a.rs"));
    let read = run_until(&mut host, |outcome| {
        matches!(outcome, Outcome::TextsRead(_))
    });
    host.complete(read);
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::ToggleBuffer);
    lay_out(&mut host);
    // The cursor goes to `let v10`, whose change the verified review approved in part, so its
    // diff selects the change at `let v40` instead.
    let row = 11;
    host.update(|model| model.set_buffer_cursor(row, 0));
    lay_out(&mut host);

    host.settle();
    lay_out(&mut host);
    let model = host.model();
    assert!(model.checking().is_none(), "the verified review shows");
    assert_eq!(model.mode, Mode::Buffer);
    assert_eq!(model.buffer.as_ref().unwrap().cursor.row, row);
    let top = model.buffer_scroll.offset();
    assert!(
        top <= scroll::rows(row) && scroll::rows(row) < top + 10.0,
        "the cursor's row {row} shows below row {top}"
    );
}

/// A verified review with nothing to review, as after the checkout's changes were reverted,
/// takes the pending view's rows off the screen, so the empty review shows as one.
#[test]
fn a_verified_review_without_changes_clears_the_pending_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = recorded_checkout(dir.path(), false);
    show_opened(&mut host);
    host.dispatch(Action::FocusDiff);
    assert!(
        !host.model().rows.hunks.is_empty(),
        "the pending view shows the recorded changes"
    );
    std::fs::write(repo.join("a.rs"), "fn a() {}\n").unwrap();
    std::fs::write(repo.join("b.rs"), "fn b() {}\n").unwrap();

    host.settle();
    let model = host.model();
    assert!(model.checking().is_none(), "the verified review shows");
    assert!(model.tree.is_empty(), "nothing is left to review");
    assert_eq!(model.selected, None);
    assert!(model.rows.hunks.is_empty() && model.rows.screen_len() == 0);
    assert_eq!(model.mode, Mode::Tree);
}

/// While git is busy in the checkout, or cr's data is full, the review is verified on its last
/// recorded revision, which then takes marks.
#[test]
fn a_busy_or_full_checkout_verifies_its_last_recorded_revision() {
    for full in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, repo) = recorded_checkout(dir.path(), false);
        // An edit the capture would show, were it taken.
        std::fs::write(repo.join("b.rs"), "fn b() { c(); }\n").unwrap();
        if full {
            let big = std::fs::File::create(dir.path().join("data/big")).unwrap();
            big.set_len(11 << 30).unwrap();
        } else {
            std::fs::write(repo.join(".git/MERGE_HEAD"), "").unwrap();
        }
        show_opened(&mut host);
        host.settle();
        let model = host.model();
        assert!(model.checking().is_none(), "full: {full}");
        assert_eq!(model.view().unwrap().number().get(), 2, "full: {full}");
        assert!(!model.view().unwrap().is_provisional());
        host.update(|model| model.show_file("b.rs"));
        host.dispatch(Action::FocusDiff);
        host.review_frame();
        host.key(Action::ToggleApprove, false);
        host.settle();
        assert!(
            matches!(
                logged(&host.review).pop(),
                Some(review_core::store::events::Event::Mark(_))
            ),
            "full: {full}: {}",
            host.model().status()
        );
    }
}

/// How many ticks wait that draw a frame for the count of revisions replayed.
fn checking_ticks(host: &Host) -> usize {
    host.timers
        .iter()
        .filter(|timer| matches!(*timer.outcome, Outcome::Tick(super::sync::Tick::Checking)))
        .count()
}

/// While the review state is checked, the bar counts the revisions the verification replayed
/// out of all the log recorded, at one width while it counts, the revision making way for it
/// when room runs out; a tick draws a frame for the count until the replay lands.
#[test]
fn the_bar_counts_the_revisions_the_verification_replayed() {
    use crate::paint::bars::checking_label;
    use review_core::Replay;
    let label = |replayed| {
        checking_label(Replay {
            replayed,
            total: 100,
        })
    };
    assert_eq!(label(7), "Checking review state   7/100");
    assert!(
        (0..=100).all(|replayed| label(replayed).chars().count() == label(0).chars().count()),
        "the count changes the label's width"
    );
    // The front ends keep thirty cells for the bar's left side, room for a review of up to
    // 999 revisions.
    let widest = checking_label(Replay {
        replayed: 0,
        total: 999,
    });
    assert!(widest.chars().count() <= 30, "{widest}");

    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), false);
    show_opened(&mut host);
    host.pass_loading();
    // In the room the front ends keep for it, the count shows alone.
    let narrow = |model: &Model| -> String {
        crate::paint::bars::sync_label(
            model,
            &crate::paint::Palette::of(model),
            std::time::SystemTime::now(),
            30.0,
            |text| scroll::float(text.chars().count()),
        )
        .into_iter()
        .map(|piece| piece.text)
        .collect()
    };
    assert_eq!(narrow(host.model()), "Checking review state 0/2");
    assert!(
        bar(host.model()).starts_with("rev 2 · "),
        "{}",
        bar(host.model())
    );
    assert_eq!(checking_ticks(&host), 1);

    // The verification replays both revisions before its outcome lands; meanwhile each tick
    // asks for the next. Then the bar says what the confirmed capture waits for, in the same
    // room.
    let replayed = run_until(&mut host, |outcome| matches!(outcome, Outcome::Replayed(_)));
    assert_eq!(narrow(host.model()), "Checking review state 2/2");
    let tick = |host: &mut Host| {
        let index = host
            .timers
            .iter()
            .position(|timer| matches!(*timer.outcome, Outcome::Tick(super::sync::Tick::Checking)))
            .expect("a tick waits");
        host.fire(index);
    };
    tick(&mut host);
    assert_eq!(checking_ticks(&host), 1, "the tick stopped while replaying");
    // Once the replay lands, the ticks stop: what the bar says next changes as jobs land, which
    // draws a frame anyway.
    host.complete(replayed);
    assert_eq!(narrow(host.model()), "rev 2 · Comparing checkout…");
    tick(&mut host);
    assert_eq!(checking_ticks(&host), 0, "the tick runs on");
    host.settle();
    let bar = bar(host.model());
    assert!(!bar.contains("Checking"), "{bar}");
}

/// The kind of `outcome`, for what a test asserts of the jobs that brought it.
fn outcome_kind(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Opened(_) => "opened",
        Outcome::Analyzed(_) => "analyzed",
        Outcome::Verified(..) => "verified",
        Outcome::TextsRead(_) => "texts",
        Outcome::PdfRead(Some(_)) => "pdf",
        Outcome::PdfRead(None) => "pdf dropped",
        Outcome::Compared(Some(_)) => "compared",
        Outcome::Compared(None) => "compared dropped",
        _ => "other",
    }
}

/// Runs every job and timer as [`Host::settle`] does, and returns the lane each job ran in
/// with the kind of what it brought.
fn settle_lanes(host: &mut Host) -> Vec<(pool::Lane, &'static str)> {
    let mut lanes = Vec::new();
    loop {
        if let Some(job) = host.jobs.pop_front() {
            let lane = job.lane();
            let completion = job.run();
            lanes.push((lane, outcome_kind(&completion.outcome)));
            host.complete(completion);
        } else if !host.timers.is_empty() {
            host.fire(0);
        } else if host.model().publishes() {
            host.draw();
        } else {
            return lanes;
        }
    }
}

/// The review's verification waits in the pool's background lane, behind what the reviewer
/// looks at: the opened review, the analysis of the revision it shows and its files' texts,
/// so a replay of the whole history never holds them back.
#[test]
fn the_verification_runs_behind_what_the_reviewer_looks_at() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), true);
    let lanes = settle_lanes(&mut host);
    let lane_of = |kind: &str| {
        lanes
            .iter()
            .find(|(_, ran)| *ran == kind)
            .map(|(lane, _)| *lane)
    };
    assert_eq!(lane_of("opened"), Some(pool::Lane::Selected));
    assert_eq!(lane_of("analyzed"), Some(pool::Lane::Selected));
    let texts: Vec<pool::Lane> = lanes
        .iter()
        .filter(|(_, ran)| *ran == "texts")
        .map(|(lane, _)| *lane)
        .collect();
    assert!(
        texts.contains(&pool::Lane::Shown),
        "the other files' texts are read"
    );
    assert!(!texts.contains(&pool::Lane::Background));
    assert_eq!(lane_of("verified"), Some(pool::Lane::Background));
    assert!(
        host.model().checking().is_none(),
        "the verified review shows"
    );
}

/// A PDF read that waits for a worker while the reviewer moves on reads nothing and lands
/// nothing, even once its file shows again, and the file shown then is read next; a read that
/// ran to its end before the reviewer moved on lands under no other file.
#[cfg(feature = "pdf")]
#[test]
fn a_superseded_preview_reads_nothing_and_lands_nothing() {
    use crate::pdf::testing::pdf;
    let dir = tempfile::tempdir().unwrap();
    let text = |text: &str| text.as_bytes().to_vec();
    let review = review_of(
        dir.path(),
        &[
            ("a.rs", text("fn a() {}\n")),
            ("b.pdf", pdf(&["One"])),
            ("c.pdf", pdf(&["Two", "Three"])),
        ],
        &[
            ("a.rs", text("fn a() { a(); }\n")),
            ("b.pdf", pdf(&["1"])),
            ("c.pdf", pdf(&["2", "3"])),
        ],
    );
    let mut host = Host::open(review);
    let navigator = |host: &Host| host.model().page_navigator().unwrap_or_default();
    // Away to c.pdf and back before the read of b.pdf runs: the one read under way is
    // superseded and lands nothing, c.pdf is never read, and b.pdf is read again.
    host.update(|model| model.show_file("b.pdf"));
    host.update(|model| model.show_file("c.pdf"));
    host.update(|model| model.show_file("b.pdf"));
    let reads: Vec<_> = settle_lanes(&mut host)
        .into_iter()
        .filter(|(_, kind)| kind.starts_with("pdf"))
        .collect();
    assert_eq!(
        reads,
        [
            (pool::Lane::Selected, "pdf dropped"),
            (pool::Lane::Selected, "pdf")
        ]
    );
    assert!(navigator(&host).contains("1/1"), "{}", navigator(&host));

    // A read of c.pdf that ends after the reviewer went back to b.pdf shows nothing, and c.pdf
    // is read again once it shows.
    host.update(|model| model.show_file("c.pdf"));
    let late = run_until(&mut host, |outcome| {
        matches!(outcome, Outcome::PdfRead(Some(_)))
    });
    host.update(|model| model.show_file("b.pdf"));
    host.complete(late);
    assert!(navigator(&host).contains("1/1"), "{}", navigator(&host));
    host.update(|model| model.show_file("c.pdf"));
    assert!(navigator(&host).is_empty(), "{}", navigator(&host));
    host.settle();
    assert!(navigator(&host).contains("1/2"), "{}", navigator(&host));
}

/// A page-count failure delivered after navigation still belongs to the failing pair.
#[cfg(feature = "pdf")]
#[test]
fn a_late_pdf_failure_stays_on_revisit() {
    use crate::pdf::testing::pdf;

    let dir = tempfile::tempdir().unwrap();
    let many = pdf(&vec![
        "";
        usize::try_from(crate::pdf::MAX_PAGES).unwrap() + 1
    ]);
    let review = review_of(
        dir.path(),
        &[("a.rs", b"fn a() {}".to_vec())],
        &[
            ("a.rs", b"fn a() { a(); }".to_vec()),
            ("good.pdf", pdf(&["Readable"])),
            ("large.pdf", many),
        ],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("large.pdf"));
    let pair = host.model().pdfs.wanted.clone().unwrap();
    let late = run_until(
        &mut host,
        |outcome| matches!(outcome, Outcome::PdfRead(Some(read)) if read.read.is_err()),
    );
    host.update(|model| model.show_file("good.pdf"));
    host.complete(late);
    host.settle();
    assert!(host.model().shows_pdf());

    host.update(|model| model.show_file("large.pdf"));
    assert!(matches!(host.model().read_pdf(&pair), Some(Err(_))));
    assert!(
        row_texts(&host)
            .iter()
            .any(|text| text.contains("more than 500 to read"))
    );
    assert!(
        !settle_lanes(&mut host)
            .iter()
            .any(|(_, kind)| kind.starts_with("pdf"))
    );
}

/// A temporarily unavailable object store produces an error on the PDF row.
/// A revisit after the store comes back reads the same pair again.
#[cfg(feature = "pdf")]
#[test]
fn a_pdf_git_read_error_is_retried_on_revisit() {
    use crate::pdf::testing::pdf;

    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[("a.rs", b"fn a() {}".to_vec()), ("doc.pdf", pdf(&["Base"]))],
        &[
            ("a.rs", b"fn a() { a(); }".to_vec()),
            ("doc.pdf", pdf(&["Head"])),
        ],
    );
    let objects = review.snapshots().git_dir().join("objects");
    let parked = dir.path().join("parked-objects");
    let mut host = Host::open(review);
    std::fs::rename(&objects, &parked).unwrap();
    host.update(|model| model.show_file("doc.pdf"));
    host.settle();
    std::fs::rename(&parked, &objects).unwrap();
    assert!(
        row_texts(&host)
            .iter()
            .any(|text| text.contains("could not be read as a PDF"))
    );

    host.update(|model| model.show_file("a.rs"));
    host.settle();
    host.update(|model| model.show_file("doc.pdf"));
    assert!(
        settle_lanes(&mut host)
            .iter()
            .any(|&(_, kind)| kind == "pdf")
    );
    assert!(host.model().shows_pdf());
}

/// In a terminal, stepping through a PDF's pages faster than they render renders only the page
/// pair that shows: a render of a page pair stepped past while it waited renders nothing.
#[cfg(feature = "pdf")]
#[test]
fn a_page_stepped_past_renders_nothing() {
    use crate::pdf::testing::pdf;
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[("a.pdf", pdf(&["One", "Two", "Three"]))],
        &[("a.pdf", pdf(&["1", "2", "3"]))],
    );
    let mut host = in_terminal(review);
    host.update(|model| model.show_file("a.pdf"));
    host.settle();
    assert_eq!(compared_page(&host), Some((Some(1), Some(1))));
    host.dispatch(Action::NextPage);
    host.dispatch(Action::NextPage);
    let renders: Vec<_> = settle_lanes(&mut host)
        .into_iter()
        .filter(|(_, kind)| kind.starts_with("compared"))
        .collect();
    assert_eq!(
        renders,
        [
            (pool::Lane::Selected, "compared dropped"),
            (pool::Lane::Selected, "compared")
        ]
    );
    assert_eq!(compared_page(&host), Some((Some(3), Some(3))));
}

/// The file header's right side keeps its column as the verified review takes the pending
/// view's place: while the review state is checked, the meter's place is blank but as wide as
/// the meter that then shows there, so the file's length and its line counts never move.
#[test]
fn the_file_header_keeps_its_columns_across_promotion() {
    use crate::paint::Room;
    use crate::paint::header::{FileHeader, file_header};
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = recorded_checkout(dir.path(), false);
    show_opened(&mut host);
    let header = |model: &Model| {
        let room = Room {
            budget: 160.0,
            cell: 1.0,
            gap: 2.0,
        };
        file_header(
            model,
            &crate::paint::Palette::of(model),
            room,
            1.0,
            0.0,
            display::cells,
        )
        .expect("a file shows")
    };
    // Where each part of the right side starts, counted from the right edge, as the front ends
    // lay them out: the file's length, the line counts, then the meter's bar and its counts.
    let columns = |header: &FileHeader| {
        let width = |text: &str| text.chars().count();
        let meter = header.meter.as_ref().expect("the meter has its place");
        let meter_width = 5 + 1 + width(&meter.counts.text);
        let counts = header.counts.as_ref().expect("the line counts show");
        let counts_width = width(&counts[0].text) + 2 + width(&counts[1].text);
        let lines = header.lines.as_ref().expect("the file's length shows");
        [
            meter_width,
            meter_width + 2 + counts_width,
            meter_width + 2 + counts_width + 2 + width(&lines.text),
        ]
    };
    let pending = header(host.model());
    assert!(host.model().checking().is_some(), "the pending view shows");
    // Nothing counts yet: the meter's place shows nothing.
    let blank = pending.meter.as_ref().unwrap();
    assert!(
        blank.counts.text.trim().is_empty(),
        "{:?}",
        blank.counts.text
    );
    assert!(blank.bar.track.a <= 0.0 && blank.bar.fill.a <= 0.0);
    host.settle();
    assert!(
        host.model().checking().is_none(),
        "the verified review shows"
    );
    let verified = header(host.model());
    let counted = &verified.meter.as_ref().unwrap().counts.text;
    // The meter counts in the place kept for it: a.rs's one unit, changed since it was marked.
    assert_eq!(counted.trim(), "0/1");
    assert_eq!(columns(&pending), columns(&verified));
}

/// Starts each of `jobs` on `pool`, as a front end starts them in the app's pool, and returns
/// where their completions arrive, in the order they end.
fn start_on(pool: &pool::Pool, jobs: Vec<Job>) -> std::sync::mpsc::Receiver<Completion> {
    let (sender, landed) = std::sync::mpsc::channel();
    for job in jobs {
        let sender = sender.clone();
        job.start_on(pool, move |completion| {
            sender.send(completion).ok();
        });
    }
    landed
}

/// The watch on the grant runs apart from the pool: with both workers busy, a lookup of a pull
/// request holding the one background work may take, it still reads the grant, so a revocation
/// in another window stops this window's servers on time.
#[test]
fn the_guard_on_the_grant_never_waits_for_a_worker() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = checkout_host(dir.path());
    let pool = pool::Pool::new(2);
    let lookup = pool.hold(pool::Lane::Background);
    let preview = pool.hold(pool::Lane::Selected);
    host.update(Model::guard_due);
    let guard = host.jobs.pop_back().expect("the guard is queued");
    let landed = start_on(&pool, vec![guard]);
    let completion = landed
        .recv_timeout(pool::PATIENCE)
        .expect("the guard waited for a worker");
    assert!(matches!(*completion.outcome, Outcome::Guarded(_)));
    drop((lookup, preview));
}

/// A checkout whose one recorded revision changes `files` files and adds `added`, opened as
/// the model's opener opens it, its last recorded revision showing while it is verified.
fn checkout_of_files(dir: &Path, files: usize, added: &[(&str, &[u8])]) -> Host {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    // Each file's own text, so each version is a blob of its own.
    let write = |label: &str| {
        for file in 0..files {
            let text = statements(&[10], &format!("{label}{file}"));
            std::fs::write(repo.join(format!("f{file:02}.rs")), text).unwrap();
        }
    };
    write("0");
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "base"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let data = dir.join("data");
    {
        let review =
            Review::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
        write("1");
        for (path, bytes) in added {
            std::fs::write(repo.join(path), bytes).unwrap();
        }
        review.refresh().unwrap();
    }
    let loaded =
        crate::launch::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
    Host::opening(loaded, settings())
}

/// The head blob of the file at `path` in what `model`'s diff lays out.
fn head_of(model: &Model, path: &str) -> ObjectId {
    let laid = model.laid_out().unwrap();
    let view = laid.source().unwrap();
    let unit = view.units_of_file(path)[0];
    view.file(unit).unwrap().new.as_ref().unwrap().oid.clone()
}

/// The review of 20 changed files opened, its pending view shown, and the jobs it queued but
/// the verification: the first of them reads the first file's text with its analysis, and a
/// read of the next 16 files' texts waits.
fn opened_with_texts_queued(dir: &Path) -> (Host, Vec<Job>) {
    let mut host = checkout_of_files(dir, 20, &[]);
    show_opened(&mut host);
    let queued = host
        .jobs
        .drain(..)
        .filter(|job| job.lane() != pool::Lane::Background)
        .collect();
    (host, queued)
}

/// A file the reviewer selects that a queued read of other files' texts has claimed shows
/// with its text before that read runs: its own read goes ahead of it, whatever it claimed.
#[test]
fn a_file_a_queued_read_claimed_shows_without_waiting_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, queued) = opened_with_texts_queued(dir.path());
    let head = head_of(host.model(), "f05.rs");
    assert!(
        host.model().requested.claims().any(|claim| *claim == head),
        "the queued read has it"
    );
    host.update(|model| model.show_file("f05.rs"));
    // Held jobs stand in for the verification and for a read that runs.
    let pool = pool::Pool::new(2);
    let verification = pool.hold(pool::Lane::Background);
    let running = pool.hold(pool::Lane::Shown);
    let landed = start_on(
        &pool,
        queued.into_iter().chain(host.jobs.drain(..)).collect(),
    );
    running.send(()).unwrap();
    loop {
        let completion = landed.recv_timeout(pool::PATIENCE).unwrap();
        let read = match &*completion.outcome {
            Outcome::TextsRead(read) => Some(read.urgent),
            _ => None,
        };
        assert_ne!(read, Some(false), "the queued read ran first");
        host.complete(completion);
        if read == Some(true) {
            break;
        }
    }
    host.draw();
    assert!(!host.model().rows.is_empty(), "the file shows");
    assert!(host.model().blobs.texts.contains_key(&head));
    assert!(
        host.model().requested.claims().any(|claim| *claim == head),
        "the queued read has not run"
    );
    verification.send(()).unwrap();
}

/// Moving across files whose texts are not read while every worker is busy leaves one read
/// of the selected file's text outstanding, which reads the file the reviewer stopped at
/// once a worker frees up, and only that one.
#[test]
fn moving_across_unread_files_reads_only_the_last() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, queued) = opened_with_texts_queued(dir.path());
    let pool = pool::Pool::new(2);
    let verification = pool.hold(pool::Lane::Background);
    let running = pool.hold(pool::Lane::Shown);
    for path in ["f17.rs", "f18.rs", "f19.rs"] {
        host.update(|model| model.show_file(path));
    }
    let last = head_of(host.model(), "f19.rs");
    let jobs: Vec<Job> = queued.into_iter().chain(host.jobs.drain(..)).collect();
    let count = jobs.len();
    let landed = start_on(&pool, jobs);
    running.send(()).unwrap();
    let urgent: Vec<Vec<ObjectId>> = (0..count)
        .filter_map(
            |_| match *landed.recv_timeout(pool::PATIENCE).unwrap().outcome {
                Outcome::TextsRead(read) if read.urgent => Some(read.asked),
                _ => None,
            },
        )
        .collect();
    assert_eq!(urgent, [vec![last]]);
    verification.send(()).unwrap();
}

/// The selected file's read of an oversized blob, such as a large asset's, looks its size up
/// and reads none of its bytes, so a move to a file whose text is not read while it runs has
/// that file read as soon as the lookup ends.
#[test]
fn a_move_past_an_oversized_file_reads_the_next_file_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let ceiling = usize::try_from(review_core::git::MAX_TEXT_BLOB_BYTES).unwrap();
    let asset = vec![b'a'; ceiling + 1];
    let mut host = checkout_of_files(dir.path(), 20, &[("asset.txt", &asset)]);
    show_opened(&mut host);
    // A held job stands in for the verification, which keeps one worker busy.
    let pool = pool::Pool::new(2);
    let verification = pool.hold(pool::Lane::Background);
    let urgent = |landed: &std::sync::mpsc::Receiver<Completion>| loop {
        let completion = landed.recv_timeout(pool::PATIENCE).unwrap();
        if matches!(&*completion.outcome, Outcome::TextsRead(read) if read.urgent) {
            return completion;
        }
    };

    host.update(|model| model.show_file("asset.txt"));
    let landed = start_on(&pool, host.jobs.drain(..).collect());
    let asset_read = urgent(&landed);
    let Outcome::TextsRead(read) = &*asset_read.outcome else {
        panic!("not a text read");
    };
    let head = head_of(host.model(), "asset.txt");
    assert_eq!(
        (read.asked.as_slice(), read.texts.len()),
        ([head.clone()].as_slice(), 0)
    );

    // The reviewer moves on while, as the model knows, that read is outstanding.
    host.update(|model| model.show_file("f19.rs"));
    host.complete(asset_read);
    assert!(host.model().blobs.textless.contains(&head));
    let landed = start_on(&pool, host.jobs.drain(..).collect());
    let next = urgent(&landed);
    host.complete(next);
    host.draw();
    assert!(
        host.model()
            .blobs
            .texts
            .contains_key(&head_of(host.model(), "f19.rs"))
    );
    assert!(!host.model().rows.is_empty(), "the next file shows");
    verification.send(()).unwrap();
}

/// A file search a newer query superseded while it waited for a worker lists and matches
/// nothing; only the newest search lists the whole tree and finds the file.
#[test]
fn a_superseded_file_search_lists_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.dispatch(Action::FindFiles);
    host.settle();
    host.present_current();
    host.dispatch(Action::PickerScope);
    for query in ["e", "en", "engine"] {
        host.update(|model| model.edit_field(Field::PickerQuery, query));
    }
    let newest = host.model().picker_generation().unwrap();
    let pool = pool::Pool::new(2);
    let first = pool.hold(pool::Lane::Selected);
    let second = pool.hold(pool::Lane::Selected);
    let jobs: Vec<Job> = host.jobs.drain(..).collect();
    let count = jobs.len();
    assert_eq!(count, 4, "the scope's search and one per query wait");
    let landed = start_on(&pool, jobs);
    first.send(()).unwrap();
    for _ in 0..count {
        let completion = landed.recv_timeout(pool::PATIENCE).unwrap();
        let Subject::Search(generation) = completion.subject else {
            panic!("not a search");
        };
        let Outcome::Found(found) = *completion.outcome else {
            panic!("not what a search finds");
        };
        if generation == newest {
            assert!(found.listing.is_some(), "the newest search lists the tree");
            assert_eq!(found.results.entries[0].path, "src/engine.rs");
        } else {
            assert!(found.listing.is_none() && found.results.entries.is_empty());
        }
    }
    second.send(()).unwrap();
}

/// The repository at `repo`, whose `gh` is a script that answers for `feat/b` with pull
/// request 7 of `github.com/owner/repo` and finds none for any other branch; the pull request
/// merges into the branch [`gh_answers`] names, `feat/a` until then, from `feat/b`.
#[cfg(unix)]
fn with_fake_gh(dir: &Path, repo: &Path) -> review_core::Repo {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    std::fs::write(
        &gh,
        indoc! {r#"
            #!/bin/sh
            bin=$(dirname "$0")
            base=$(cat "$bin/gh.base" 2>/dev/null || echo feat/a)
            if [ "$(git symbolic-ref --short HEAD)" = feat/b ]; then
                printf '{"number":7,"url":"https://github.com/owner/repo/pull/7","state":"OPEN","baseRefName":"%s","headRefName":"feat/b","headRepository":null,"headRepositoryOwner":null,"author":null}' "$base"
            else
                echo 'no pull requests found for branch' >&2
                exit 1
            fi
        "#},
    )
    .unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = bin.into_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    let mut checkout = review_core::Repo::discover(repo).unwrap();
    checkout.set_command_env([("PATH", path)]);
    checkout
}

/// Has the fake `gh` of [`with_fake_gh`] in `dir` answer with pull request 7 into `base`.
#[cfg(unix)]
fn gh_answers(dir: &Path, base: &str) {
    std::fs::write(dir.join("bin/gh.base"), base).unwrap();
}

/// The checkout of #25 in `dir`: `feat/b`, whose pull request 7 targets `feat/a`, branched from
/// `on`: `main`, as when rebased onto `origin/main` once `feat/a` was squash-merged there, or
/// `feat/a`, still stacked on it; `main`, which `origin/HEAD` names, gained `m.rs` since
/// `feat/a` forked. `gh` is the fake of [`with_fake_gh`]. With `recorded`, a revision of it
/// against `origin/main` is recorded first.
/// Opened as the model's opener opens it, its opening job waiting to run; returns it with the
/// working tree.
#[cfg(unix)]
fn stacked_checkout(dir: &Path, recorded: bool, on: &str) -> (Host, std::path::PathBuf) {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| git_in(&repo, args);
    git(&["init", "--quiet", "--initial-branch=main"]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/owner/repo.git",
    ]);
    std::fs::write(repo.join("a.rs"), two_hunks("1", "2")).unwrap();
    git(&["add", "--all"]);
    git(&["commit", "--quiet", "-m", "base"]);
    std::fs::write(repo.join("m.rs"), "fn m() {}\n").unwrap();
    git(&["add", "--all"]);
    git(&["commit", "--quiet", "-m", "m"]);
    git(&["checkout", "--quiet", "-b", "feat/a", "HEAD~"]);
    std::fs::write(repo.join("a.rs"), two_hunks("one", "2")).unwrap();
    git(&["commit", "--quiet", "-am", "a"]);
    git(&["update-ref", "refs/remotes/origin/feat/a", "HEAD"]);
    git(&["checkout", "--quiet", "main"]);
    git(&["merge", "--quiet", "--squash", "feat/a"]);
    git(&["commit", "--quiet", "-m", "squash a"]);
    git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
    ]);
    git(&["checkout", "--quiet", "-b", "feat/b", on]);
    std::fs::write(repo.join("b.rs"), "fn b() {}\n").unwrap();
    git(&["add", "--all"]);
    git(&["commit", "--quiet", "-m", "b"]);
    let checkout = with_fake_gh(dir, &repo);
    let data = dir.join("data");
    if recorded {
        let review = Review::open_checkout(&data, checkout.clone()).unwrap();
        review.refresh().unwrap();
    }
    let loaded = crate::launch::open_checkout(&data, checkout).unwrap();
    (Host::opening(loaded, settings()), repo)
}

/// Runs the waiting jobs, and those they start, landing each but those whose outcome `held`
/// picks, which it returns unlanded in the order they ran, until no job waits.
#[cfg(unix)]
fn hold_back(host: &mut Host, held: impl Fn(&Outcome) -> bool) -> Vec<Completion> {
    let mut kept = Vec::new();
    while let Some(job) = host.jobs.pop_front() {
        let completion = job.run();
        if held(&completion.outcome) {
            kept.push(completion);
        } else {
            host.complete(completion);
        }
    }
    kept
}

/// Whether `outcome` is a lookup of the pull request.
#[cfg(unix)]
fn pull_request_lookup(outcome: &Outcome) -> bool {
    matches!(outcome, Outcome::PullRequest(_))
}

/// The bottom bar's left side in the thirty cells both front ends keep for it, whatever the
/// hints beside it take, so it never moves them.
fn kept_bar(model: &Model) -> String {
    let label: String = crate::paint::bars::sync_label(
        model,
        &crate::paint::Palette::of(model),
        std::time::SystemTime::now(),
        30.0,
        |text| scroll::float(text.chars().count()),
    )
    .into_iter()
    .map(|piece| piece.text)
    .collect();
    assert!(label.chars().count() <= 30, "{label}");
    label
}

/// The header of #25's checkout once it shows: the branch, on `origin/main`, saying that its
/// pull request targets `feat/a`.
#[cfg(unix)]
const REBASED: &str = "#7 feat/b · against origin/main · PR targets feat/a";

/// Lands `completion`, a lookup the test held back or made up.
fn looked(host: &mut Host, looked: super::pulls::Looked) {
    host.complete(Completion {
        subject: Subject::Always(super::effects::Because::Live),
        outcome: Box::new(Outcome::PullRequest(Box::new(looked))),
    });
}

/// What the overview says of the checkout: its branch, pull request and base.
#[cfg(unix)]
fn commits_about(model: &Model) -> Vec<String> {
    match crate::paint::overview::overview(model, &crate::paint::Palette::of(model)).about {
        crate::paint::overview::About::Commits { details, .. } => {
            details.into_iter().map(|piece| piece.text).collect()
        }
        _ => Vec::new(),
    }
}

/// The overview's line on the branch's pull request keeps what it said while a lookup with no
/// answer yet runs, says it looks up once that lasts, and shows the answer the moment it
/// comes.
#[cfg(unix)]
#[test]
fn the_overview_says_a_lookup_once_it_lasts() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = stacked_checkout(dir.path(), false, "main");
    show_opened(&mut host);
    drop(hold_back(&mut host, pull_request_lookup));
    let branch = host.model().pulls.association().cloned().unwrap();
    looked(&mut host, super::pulls::Looked::failed(branch.clone()));
    host.settle();
    let pull_request = |host: &Host| {
        commits_about(host.model())
            .into_iter()
            .find(|line| line.contains("pull request") || line.contains("Pull request"))
            .unwrap_or_default()
    };
    let failed = pull_request(&host);
    assert!(failed.starts_with("Could not look up"), "{failed}");

    // Another lookup keeps the line until it lasts, then says it looks up.
    host.dispatch(Action::Refresh);
    drop(hold_back(&mut host, pull_request_lookup));
    assert!(host.model().pulls.running());
    assert_eq!(pull_request(&host), failed);
    host.pass_loading();
    assert_eq!(pull_request(&host), "Looking up the pull request…");

    // Its answer shows the moment it comes.
    looked(&mut host, super::pulls::Looked::found(branch, None));
    assert_eq!(pull_request(&host), "No pull request");
}

/// The checkout of [`stacked_checkout`] still stacked on `feat/a`, opened again after a first
/// review of it quit once `gh` had `answered`, or given up; `meanwhile` changes the repository
/// in between.
#[cfg(unix)]
fn reopened_checkout(dir: &Path, answered: bool, meanwhile: impl Fn(&Path)) -> Host {
    let repo = {
        let (mut host, repo) = stacked_checkout(dir, false, "feat/a");
        show_opened(&mut host);
        if !answered {
            drop(hold_back(&mut host, pull_request_lookup));
            let branch = host.model().pulls.association().cloned().unwrap();
            looked(&mut host, super::pulls::Looked::failed(branch));
        }
        host.settle();
        host.dispatch(Action::Quit);
        host.settle();
        assert_eq!(host.quits, 1);
        repo
    };
    meanwhile(&repo);
    let checkout = with_fake_gh(dir, &repo);
    let loaded = crate::launch::open_checkout(&dir.join("data"), checkout).unwrap();
    let mut host = Host::opening(loaded, settings());
    show_opened(&mut host);
    host
}

/// The first lookup after a push finds the pull request the review opened with, so the capture
/// under way stays the newest.
#[cfg(unix)]
#[test]
fn a_push_since_the_last_review_keeps_the_opening_capture() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = reopened_checkout(dir.path(), true, |repo| {
        git_in(repo, &["update-ref", "refs/remotes/origin/feat/b", "HEAD"]);
    });
    let captures = hold_back(&mut host, |outcome| {
        matches!(outcome, Outcome::Verified(..))
    });
    assert!(!host.model().pulls.running());
    assert_eq!(captures.len(), 1);
}

/// A branch reviewed before opens compared with the base it had then, and takes marks while `gh`
/// is still asked. Once `gh` says that the pull request targets another branch, the view follows
/// and keeps the mark; when `gh` fails, the base stays, and the header says so.
#[cfg(unix)]
#[test]
fn a_branch_reviewed_before_opens_without_waiting_for_gh() {
    for retargeted in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut host = reopened_checkout(dir.path(), true, |_| gh_answers(dir.path(), "main"));

        // Space approves before the lookup lands.
        let mut lookups = hold_back(&mut host, pull_request_lookup);
        host.draw();
        assert_eq!(header(host.model()), "#7 feat/b → origin/feat/a");
        assert_eq!(file_paths(&host.model().tree), ["b.rs"]);
        lookups.extend(hold_back(&mut host, pull_request_lookup));
        host.review_frame();
        host.key(Action::ToggleApprove, false);
        lookups.extend(hold_back(&mut host, pull_request_lookup));
        assert_eq!(host.model().file_totals(), (1, 1));
        assert_eq!(lookups.len(), 1);

        if retargeted {
            host.complete(lookups.remove(0));
            host.settle();
            assert_eq!(header(host.model()), "#7 feat/b → origin/main");
            assert_eq!(file_paths(&host.model().tree), ["a.rs", "b.rs"]);
            assert_eq!(host.model().file_totals(), (1, 2));
        } else {
            let branch = host.model().pulls.association().cloned().unwrap();
            looked(&mut host, super::pulls::Looked::failed(branch));
            host.settle();
            let model = host.model();
            assert_eq!(
                header(model),
                "#7 feat/b · PR base unavailable · using origin/feat/a"
            );
            assert_eq!(model.file_totals(), (1, 1));
            let about = commits_about(model);
            assert!(
                about.contains(
                    &"Compared with origin/feat/a, the pull request's base; gh could not look \
                      up whether #7 still targets feat/a"
                        .to_owned()
                ),
                "{about:?}"
            );
        }
    }
}

/// A branch `gh` never answered for opens at once the next time too, compared with the default
/// branch as it was; that it had no pull request is nothing `gh` said.
#[cfg(unix)]
#[test]
fn a_branch_gh_never_answered_for_opens_without_waiting_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = reopened_checkout(dir.path(), false, |_| {});
    drop(hold_back(&mut host, pull_request_lookup));
    host.draw();
    assert_eq!(header(host.model()), "feat/b → origin/main");
    let branch = host.model().pulls.association().cloned().unwrap();
    looked(&mut host, super::pulls::Looked::failed(branch));
    host.settle();
    assert_eq!(
        header(host.model()),
        "feat/b · PR base unavailable · using origin/main"
    );
    let about = commits_about(host.model());
    assert!(
        about
            .iter()
            .any(|line| line.starts_with("Could not look up the pull request")),
        "{about:?}"
    );
}

/// A branch that tracks another since its pull request was found opens at once the next time too,
/// once `gh` could not answer for it as it is now.
#[cfg(unix)]
#[test]
fn a_branch_that_tracks_another_since_is_not_waited_for_twice() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = reopened_checkout(dir.path(), true, |repo| {
        git_in(repo, &["branch", "--quiet", "-u", "origin/feat/a"]);
    });
    drop(hold_back(&mut host, pull_request_lookup));
    assert!(host.model().checking().is_some(), "nothing is known of it");
    let branch = host.model().pulls.association().cloned().unwrap();
    looked(&mut host, super::pulls::Looked::failed(branch.clone()));
    host.settle();
    assert!(
        host.model()
            .pulls
            .latest()
            .iter()
            .any(|found| found.branch.tracks_the_same(&branch))
    );
}

/// #25 as it opens: whichever of the replay and the first lookup of the pull request ends first,
/// with a recorded revision or none, the review stays pending until both did, the bar saying
/// what it waits for in the room kept for it, and the first frame that takes marks compares the
/// rebased branch with `origin/main`, which it is built on, saying that its pull request targets
/// `feat/a`. Space on the pending view and its repeat held from there write nothing; a fresh
/// press marks the snapshot shown.
#[cfg(unix)]
#[test]
fn the_first_markable_frame_compares_with_the_base_the_lookup_decides() {
    let cases: [(bool, bool, &[&str]); 3] = [
        (false, true, &["Comparing checkout…"]),
        (
            true,
            true,
            &["Checking review state 1/1", "rev 1 · Comparing checkout…"],
        ),
        (
            true,
            false,
            &["rev 1 · Checking PR base…", "rev 1 · Comparing checkout…"],
        ),
    ];
    for (recorded, lookup_first, steps) in cases {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, _repo) = stacked_checkout(dir.path(), recorded, "main");
        show_opened(&mut host);
        let events = logged(&host.review).len();
        let case = format!("recorded: {recorded}, lookup first: {lookup_first}");
        let mut held = hold_back(&mut host, |outcome| {
            pull_request_lookup(outcome) || matches!(outcome, Outcome::Replayed(_))
        });
        assert_eq!(held.len(), 1 + usize::from(recorded), "{case}");
        held.sort_by_key(|completion| pull_request_lookup(&completion.outcome) != lookup_first);
        let mut shown = Vec::new();
        for completion in held {
            host.key(Action::ToggleApprove, false);
            assert!(host.model().saves.is_empty(), "{case}");
            host.complete(completion);
            assert!(host.model().checking().is_some(), "{case}");
            // The bar says what the review does once the first step lasted.
            if host.loading_deadline().is_some() {
                host.pass_loading();
            }
            shown.push(kept_bar(host.model()));
        }
        assert_eq!(shown, steps, "{case}");
        verify_behind(&mut host);
        host.key(Action::ToggleApprove, true);
        host.draw();
        host.key(Action::ToggleApprove, true);
        host.settle();
        let model = host.model();
        assert!(model.checking().is_none(), "{case}");
        assert_eq!(header(model), REBASED, "{case}");
        assert_eq!(file_paths(&model.tree), ["b.rs"], "{case}");
        assert_eq!(logged(&host.review).len(), events, "{case}: a key wrote");

        host.update(|model| model.show_file("b.rs"));
        host.dispatch(Action::FocusDiff);
        let unit = host.model().hunk_units()[0];
        host.review_frame();
        host.key(Action::ToggleApprove, false);
        host.settle();
        let Some(review_core::store::events::Event::Mark(mark)) = logged(&host.review).pop() else {
            panic!("{case}: the key marked nothing");
        };
        assert_eq!((mark.revision, mark.unit), (unit.revision(), unit.index()));
    }
}

/// A stack not rebased opens on its pull request's base, which only the lookup names: a lookup
/// that finds the pull request retargeted while the review still opens takes the capture
/// anew, and so does one that finds it back on its first base; only the newest capture shows,
/// never one taken before, with the lookups as they are now but the working tree as it was.
#[cfg(unix)]
#[test]
fn a_lookup_that_changes_while_the_review_opens_takes_the_capture_anew() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = stacked_checkout(dir.path(), false, "feat/a");
    show_opened(&mut host);
    let verified = |outcome: &Outcome| matches!(outcome, Outcome::Verified(..));
    let first = hold_back(&mut host, verified);
    assert_eq!(first.len(), 1, "the capture given feat/a ran");
    std::fs::write(repo.join("c.rs"), "fn c() {}\n").unwrap();
    let mut held = vec![first];
    for base in ["main", "feat/a"] {
        gh_answers(dir.path(), base);
        host.update(|model| model.pulls.make_due());
        host.update(Model::pull_request_due);
        held.push(hold_back(&mut host, verified));
    }
    let newest = held.pop().unwrap();
    for completion in held.into_iter().flatten() {
        host.complete(completion);
        host.draw();
        assert!(host.model().checking().is_some(), "an older capture showed");
    }
    for completion in newest {
        host.complete(completion);
    }
    host.settle();
    let model = host.model();
    assert_eq!(header(model), "#7 feat/b → origin/feat/a");
    assert_eq!(file_paths(&model.tree), ["b.rs", "c.rs"]);
}

/// A checkout found detached by the first lookup is looked up again once it is on a branch
/// again before its capture: no capture shows on a branch `gh` never answered for.
#[cfg(unix)]
#[test]
fn a_checkout_detached_and_back_while_the_review_opens_is_looked_up() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = stacked_checkout(dir.path(), false, "main");
    show_opened(&mut host);
    git_in(&repo, &["checkout", "--quiet", "--detach"]);
    let detached = hold_back(&mut host, pull_request_lookup);
    git_in(&repo, &["checkout", "--quiet", "feat/b"]);
    for completion in detached {
        host.complete(completion);
    }
    host.settle();
    assert_eq!(header(host.model()), REBASED);
}

/// A branch that follows `main` and is pushed under its own name has its pull request, which
/// another branch that follows `main` too does not take over.
#[cfg(unix)]
#[test]
fn branches_that_follow_main_have_their_own_pull_requests() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = stacked_checkout(dir.path(), false, "feat/a");
    git_in(&repo, &["branch", "--quiet", "-u", "origin/main"]);
    show_opened(&mut host);
    host.settle();
    assert_eq!(header(host.model()), "#7 feat/b → origin/feat/a");

    git_in(
        &repo,
        &[
            "checkout",
            "--quiet",
            "-b",
            "feat/c",
            "--track",
            "origin/main",
        ],
    );
    host.update(Model::changed);
    host.settle();
    assert_eq!(header(host.model()), "feat/c → origin/main");
}

/// A lookup `gh` could not answer, here as it timed out, lets the review open on the default
/// branch, saying the pull request's base is unavailable, and marks work at once; `r` looks it
/// up again, the bar saying so, and once `gh` answers, the label follows the pull request while
/// the snapshot stays, and so does the mark on it.
#[cfg(unix)]
#[test]
fn a_failed_lookup_opens_on_the_default_branch_until_one_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = stacked_checkout(dir.path(), false, "main");
    show_opened(&mut host);
    // The lookup `gh` held up never ends; its timeout does.
    drop(hold_back(&mut host, pull_request_lookup));
    let feat_b = host.model().pulls.association().cloned().unwrap();
    looked(&mut host, super::pulls::Looked::failed(feat_b));
    host.settle();
    assert_eq!(
        header(host.model()),
        "feat/b · PR base unavailable · using origin/main"
    );
    host.update(|model| model.show_file("b.rs"));
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::FirstHunk);
    host.review_frame();
    host.key(Action::ToggleApprove, false);
    host.settle();
    assert_eq!(host.model().file_totals(), (1, 1));
    let shown = host.model().shown;

    host.dispatch(Action::Refresh);
    host.pass_loading();
    assert!(kept_bar(host.model()).contains("Checking PR base…"));
    host.settle();
    let model = host.model();
    assert_eq!(header(model), REBASED);
    assert_eq!(model.shown, shown, "the same snapshot, labelled anew");
    assert_eq!(model.file_totals(), (1, 1));
}

/// A lookup for the branch checked out when the review opened never lets a capture of another
/// branch show: the checkout switched before the capture ran, so the review stays pending, looks
/// that branch up and then shows it.
#[cfg(unix)]
#[test]
fn a_branch_switch_before_the_opening_capture_looks_up_the_new_branch() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = stacked_checkout(dir.path(), false, "main");
    show_opened(&mut host);
    for completion in hold_back(&mut host, pull_request_lookup) {
        host.complete(completion);
    }
    git_in(&repo, &["checkout", "--quiet", "-b", "other"]);
    let moved = run_until(&mut host, |outcome| {
        matches!(outcome, Outcome::Verified(..))
    });
    host.complete(moved);
    let model = host.model();
    assert!(model.checking().is_some(), "still pending");
    assert_eq!(
        model.pulls.association().map(|found| found.branch.as_str()),
        Some("other")
    );
    host.pass_loading();
    assert!(kept_bar(host.model()).starts_with("Checking PR base…"));
    host.settle();
    assert_eq!(header(host.model()), "other → origin/main");
}

/// A branch without commits has no pull request, so its review opens without waiting for `gh`,
/// on the empty tree.
#[cfg(unix)]
#[test]
fn an_unborn_branch_opens_without_a_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    git_in(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/owner/repo.git",
        ],
    );
    std::fs::write(repo.join("a.rs"), "fn a() {}\n").unwrap();
    let loaded =
        crate::launch::open_checkout(&dir.path().join("data"), with_fake_gh(dir.path(), &repo))
            .unwrap();
    let mut host = Host::opening(loaded, settings());
    show_opened(&mut host);
    assert!(!host.model().pulls.running());
    host.pass_loading();
    assert!(kept_bar(host.model()).starts_with("Comparing checkout…"));
    host.settle();
    assert_eq!(header(host.model()), "main → empty tree");
}

/// A checkout whose branch cannot be read as the review opens, here as git fails to read the
/// branch's configuration, still shows its last recorded revision, and is verified behind it on
/// the default branch, saying the pull request's base is unavailable, as nothing could look it
/// up.
#[cfg(unix)]
#[test]
fn a_branch_that_cannot_be_read_still_opens_on_the_recorded_revision() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = stacked_checkout(dir.path(), true, "feat/a");
    // A `git` ahead of the real one on the checkout's `PATH`, failing the configuration reads
    // a branch's identity takes.
    let git = dir.path().join("bin/git");
    std::fs::write(
        &git,
        indoc! {r#"
            #!/bin/sh
            case "$*" in *--get-regexp*branch*) echo 'fatal: bad config' >&2; exit 128;; esac
            PATH=${PATH#*:} exec git "$@"
        "#},
    )
    .unwrap();
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
    show_opened(&mut host);
    assert!(matches!(host.model().phase, Phase::Ready));
    assert!(
        host.model()
            .checking()
            .is_some_and(|checking| checking.record.is_some())
    );
    verify_behind(&mut host);
    host.draw();
    assert!(host.model().checking().is_none(), "the review is verified");
    assert_eq!(
        header(host.model()),
        "feat/b · PR base unavailable · using origin/main"
    );
    host.settle();
}

/// What a lookup found shows with the capture it sends, from what that capture was of: a
/// switch to another branch before that capture shows says only that.
#[test]
fn a_lookup_says_nothing_of_a_branch_the_checkout_left() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    git_in(&repo, &["checkout", "--quiet", "-b", "feat"]);
    host.update(Model::changed);
    host.settle();
    let feat = host.model().pulls.association().cloned().unwrap();
    looked(
        &mut host,
        super::pulls::Looked::found(feat, Some(pull_request_12())),
    );
    git_in(&repo, &["checkout", "--quiet", "-b", "other"]);
    host.update(Model::changed);
    host.settle();
    assert_eq!(host.model().status(), "");
    assert_eq!(header(host.model()), "other → origin/main");
}

/// A lookup that lands after the review ended in the window, as when its log was replaced,
/// changes nothing and asks for nothing.
#[test]
fn a_lookup_after_the_review_ended_lands_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_host(dir.path());
    git_in(&repo, &["checkout", "--quiet", "-b", "feat"]);
    host.update(Model::changed);
    host.settle();
    let feat = host.model().pulls.association().cloned().unwrap();
    host.update(|model| model.stop(Replaced::Log, false));
    let (status, clocks) = (host.model().status().clone(), host.clocks.len());
    looked(
        &mut host,
        super::pulls::Looked::found(feat, Some(pull_request_12())),
    );
    assert_eq!(host.model().status(), status);
    assert_eq!(host.clocks.len(), clocks, "a lookup was asked for");
    assert!(host.model().pulls.current().is_none());
}

/// Pull request 12 of `github.com/owner/repo`, open, from `feat` into `main`.
fn pull_request_12() -> review_core::github::BranchPullRequest {
    review_core::github::BranchPullRequest {
        number: 12,
        url: "https://github.com/owner/repo/pull/12".to_owned(),
        state: review_core::github::PullRequestState::Open,
        base_branch: "main".to_owned(),
        base_repository: review_core::github::Repository {
            host: "github.com".to_owned(),
            owner: "owner".to_owned(),
            name: "repo".to_owned(),
        },
        head_branch: "feat".to_owned(),
        head_repository: None,
        author: None,
    }
}

/// With background work's one worker of two held, as by a long replay, the opened review, the
/// analysis of the revision it shows, the selected file's text and the lookup of the pull
/// request, on a thread of its own, still run, while the replay waits; once it ends, the review
/// is verified.
#[cfg(unix)]
#[test]
fn a_held_worker_holds_up_nothing_that_shows_nor_the_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = stacked_checkout(dir.path(), true, "main");
    std::fs::remove_dir_all(host.review.dir().root().join("analysis")).unwrap();
    let pool = pool::Pool::new(2);
    let held = pool.hold(pool::Lane::Background);
    let mut waiting = Vec::new();
    // Runs all but background work on the pool, landing each, until nothing else is left.
    let show = |host: &mut Host, waiting: &mut Vec<Job>| loop {
        let (background, rest): (VecDeque<Job>, _) = host
            .jobs
            .drain(..)
            .partition(|job| job.lane() == pool::Lane::Background);
        waiting.extend(background);
        if rest.is_empty() {
            return;
        }
        let count = rest.len();
        let landed = start_on(&pool, rest.into());
        for _ in 0..count {
            host.complete(landed.recv_timeout(pool::PATIENCE).unwrap());
        }
        host.draw();
    };
    show(&mut host, &mut waiting);
    let model = host.model();
    assert!(model.checking().is_some_and(|checking| checking.changes));
    assert!(!model.rows.is_empty(), "b.rs shows");
    assert!(model.pulls.current().is_some(), "the pull request is found");
    assert_eq!(waiting.len(), 1, "the replay waits");
    let landed = start_on(&pool, waiting);
    held.send(()).unwrap();
    host.complete(landed.recv_timeout(pool::PATIENCE).unwrap());
    host.settle();
    assert_eq!(header(host.model()), REBASED);
}

/// The first version of a JSON changelog: one entry on a line of its own, an object of two
/// keys, and unchanged members between them.
const DATA_OLD: &str = indoc! {r#"
    {
      "entries": {
        "parser": {"title": "Parser", "note": "The parser reads every token of the file once and keeps its place in a stack of open scopes"}
      },
      "first": 1,
      "second": 2,
      "third": 3,
      "fourth": 4,
      "fifth": 5,
      "sixth": 6,
      "seventh": 7,
      "eighth": 8,
      "order": {"a": 1, "b": 2}
    }
"#};

/// The second version: the entry spread over lines and its note reworded, an entry added
/// after it, and the object's keys reordered.
const DATA_NEW: &str = indoc! {r#"
    {
      "entries": {
        "parser": {
          "title": "Parser",
          "note": "The lexer splits the whole file into tokens before a parser builds the tree from them in one pass"
        },
        "lexer": {"title": "Lexer", "note": "New"}
      },
      "first": 1,
      "second": 2,
      "third": 3,
      "fourth": 4,
      "fifth": 5,
      "sixth": 6,
      "seventh": 7,
      "eighth": 8,
      "order": {"b": 2, "a": 1}
    }
"#};

/// A review of the JSON changelog, beside a text file and a JSON file the head adds.
fn data_review(dir: &Path) -> Review {
    review_of(
        dir,
        &[("data.json", DATA_OLD), ("notes.txt", "a\n")],
        &[
            ("data.json", DATA_NEW),
            ("notes.txt", "b\n"),
            ("added.json", r#"{"a": 1}"#),
        ],
    )
}

/// The window over `review` with `path`'s diff open and its data view on, settled.
fn data_shown(review: Review, path: &str) -> Host {
    let mut host = Host::open(review);
    host.update(|model| model.show_file(path));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::ToggleData);
    host.settle();
    lay_out(&mut host);
    host
}

fn cells_in(model: &Model, rows: std::ops::Range<usize>) -> impl Iterator<Item = rows::Cell<'_>> {
    rows.flat_map(|index| {
        let row = model.rows.row(index).unwrap();
        row.sides()
            .map(Option::<&rows::Cell>::cloned)
            .into_iter()
            .flatten()
    })
}

/// Each data view entry's header: its path and its tag.
fn entry_headers(model: &Model) -> Vec<(String, String)> {
    model
        .rows
        .all_rows()
        .iter()
        .filter_map(rows::Row::note)
        .filter(|note| note.kind == rows::RowKind::DataPath)
        .map(|note| (note.text.clone(), note.tag.clone().unwrap_or_default()))
        .collect()
}

/// What the status line says, as its text.
fn status_text(model: &Model) -> String {
    let palette = crate::paint::Palette::of(model);
    crate::paint::bars::status_text(model, &palette, Instant::now())
}

/// The diff's keys act the same on the file shown by a folder as on the file directly.
#[test]
fn a_one_file_folders_diff_keys_act_on_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = "src/Cargo.toml";
    let manifest = |edition, version| {
        formatdoc! {"
            [package]
            name = 'example'
            edition = '{edition}'
            version = '{version}'
        "}
    };
    let review = review_of(
        dir.path(),
        &[(path, &manifest("2021", "0.1.0"))],
        &[(path, &manifest("2024", "0.2.0"))],
    );
    let mut file = Host::open(review.clone());
    let mut folder = Host::open(review);
    file.update(|model| model.show_file(path));
    let src = folder_at(folder.model(), "src");
    folder.update(|model| model.tree_move_to(src));
    lay_out(&mut file);
    lay_out(&mut folder);

    let presses = [
        Action::FocusDiff,
        Action::ToggleData,
        Action::NextHunk,
        Action::ToggleBuffer,
        Action::Copy,
        Action::ToggleBuffer,
        Action::Activate,
        Action::Activate,
    ];
    for action in presses {
        for host in [&mut file, &mut folder] {
            if action == Action::Copy {
                let row = host.model().buffer.as_ref().unwrap().cursor.row;
                let press = TextPress {
                    pane: Pane::Source,
                    column: Column::Whole,
                    pos: TextPos { row, col: 0 },
                    screen: row,
                    extend: false,
                    target: None,
                    pointer: pointer_at(row, 0),
                };
                host.update(|model| model.press_text(press));
                host.update(|model| drag_to(model, TextPos { row, col: 7 }));
                host.update(release);
            }
            host.present_current();
            host.dispatch(action);
            host.settle();
        }
        let (file_model, folder_model) = (file.model(), folder.model());
        assert_eq!(folder_model.folder(), Some("src"), "{action:?}");
        assert_eq!(
            folder_model.rows.all_rows(),
            file_model.rows.all_rows(),
            "{action:?}"
        );
        assert_eq!(folder_model.mode, file_model.mode, "{action:?}");
        assert_eq!(folder_model.hunk(), file_model.hunk(), "{action:?}");
        assert_eq!(
            folder_model.entry_head_line(),
            file_model.entry_head_line(),
            "{action:?}"
        );
        if let Some(buffer) = &file_model.buffer {
            let other = folder_model.buffer.as_ref().unwrap();
            assert!(
                matches!(&other.origin, super::buffer::Origin::Review(opened) if opened == path)
            );
            assert_eq!(other.cursor, buffer.cursor, "{action:?}");
            assert_eq!(other.cursor.row, 3, "the version entry's head line");
        }
        assert_eq!(folder.copied, file.copied, "{action:?}");
    }
    assert_eq!(folder.copied, ["version"]);
}

/// A JSON file's data view lists each change by its path, in the new version's order: the
/// reworded note of an entry that was only spread over more lines, marked word by word, the
/// added entry whole, and the reordered keys in both orders; no row is a hunk, and a long
/// value wraps though long lines do not.
#[test]
fn the_data_view_lists_changes_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let host = data_shown(data_review(dir.path()), "data.json");
    let model = host.model();
    assert!(model.shows_data());
    assert_eq!(
        entry_headers(model),
        [
            (
                "/entries/parser/note".to_owned(),
                "changed · L3 → L5".to_owned()
            ),
            ("/entries/lexer".to_owned(), "added · L7".to_owned()),
            ("/order".to_owned(), "key order · L13 → L17".to_owned()),
        ]
    );
    let rows = model.rows.all_rows();
    let kinds: Vec<rows::RowKind> = rows.iter().map(rows::Row::kind).collect();
    let header = |path: &str| {
        rows.iter()
            .position(|row| row.note().is_some_and(|note| note.text == path))
            .unwrap()
    };
    let note = header("/entries/parser/note");
    assert_eq!(
        kinds[note + 1..note + 3],
        [rows::RowKind::Removed, rows::RowKind::Added],
        "the long reword shows old above new"
    );
    let rows::Body::Code(added) = &rows[note + 2].body else {
        panic!("the new note");
    };
    assert!(added.code().starts_with(r#""The lexer"#));
    assert!(!added.highlights.is_empty(), "its changed words are marked");
    let entry = header("/entries/lexer");
    assert_eq!(
        rows[entry + 1].text(),
        r#"{"title": "Lexer", "note": "New"}"#
    );
    assert_eq!(rows[entry + 1].kind(), rows::RowKind::Added);
    let order = header("/order");
    assert_eq!(rows[order + 1].text(), r#""a", "b" → "b", "a""#);
    assert!(model.rows.hunks.is_empty() && model.hunk_rows.is_empty());
    assert!(rows.iter().all(|row| row.hunk.is_none()));
    assert!(!model.look().wrap, "long lines do not wrap");
    assert!(
        model.rows.screen_rows(note + 2).len() > 1,
        "the long note wraps onto more rows"
    );
    assert_eq!(
        model.data_state(),
        Some(DataState::Shown {
            entries: 3,
            moves: 0,
            entry: 0,
            pointer: Some("/entries/parser/note".to_owned()),
            text_only: 0,
        })
    );
}

/// In a data view the review keys act on every unit it shows whole, in the diff and in the
/// files on the file it shows alike; hiding its key reorders leaves the unit that makes one to
/// the text, listed after the entries.
#[test]
fn the_data_view_marks_the_units_it_shows_whole() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = data_shown(data_review(dir.path()), "data.json");
    let units = host.model().view().unwrap().units_of_file("data.json");
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let model = host.model();
    let marked = |model: &Model, verdict: MarkVerdict| {
        units
            .iter()
            .filter(|unit| model.pending.get(unit) == Some(&verdict))
            .count()
    };
    assert_eq!(
        marked(model, MarkVerdict::Accepted),
        units.len(),
        "{}",
        model.status()
    );
    assert_eq!(status_text(model), "");
    host.review_frame();
    host.dispatch(Action::ResetReview);
    assert_eq!(marked(host.model(), MarkVerdict::Unseen), units.len());

    host.present_current();
    host.dispatch(Action::ToggleKeyOrder);
    lay_out(&mut host);
    let model = host.model();
    assert!(
        matches!(
            model.data_state(),
            Some(DataState::Shown { text_only: 1, .. })
        ),
        "{:?}",
        model.data_state()
    );
    let notes: Vec<String> = model
        .rows
        .all_rows()
        .iter()
        .filter_map(rows::Row::note)
        .map(|note| note.text.clone())
        .collect();
    assert!(
        notes.contains(&"1 key reorder hidden · K shows them".to_owned()),
        "{notes:?}"
    );
    assert!(notes.contains(&rows::TEXT_ONLY.to_owned()), "{notes:?}");
    assert!(!notes.contains(&"/order".to_owned()), "the reorder hides");

    let model = host.model();
    let order = model.rows.data.as_ref().unwrap().text_only.clone();
    let added = |unit| {
        model
            .view()
            .unwrap()
            .unit(unit)
            .unwrap()
            .chunk()
            .unwrap()
            .added
            .clone()
    };
    assert_eq!(order.len(), 1);
    assert!(
        added(order[0]).contains(r#""order": {"b": 2, "a": 1}"#),
        "the reorder's unit"
    );

    host.present_current();
    host.dispatch(Action::FocusTree);
    assert!(host.model().shows_data());
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let model = host.model();
    assert_eq!(marked(model, MarkVerdict::Accepted), units.len() - 1);
    assert_eq!(
        model.pending.get(&order[0]),
        Some(&MarkVerdict::Unseen),
        "it stays open"
    );
    assert_eq!(status_text(model), "1 hunk left in the text view");
}

/// Enter shows the text at the hunk of the selected entry.
#[test]
fn enter_jumps_to_the_hunk_of_the_entry() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = data_shown(data_review(dir.path()), "data.json");
    host.present_current();
    host.dispatch(Action::LastHunk);
    assert_eq!(
        host.model().data_state(),
        Some(DataState::Shown {
            entries: 3,
            moves: 0,
            entry: 2,
            pointer: Some("/order".to_owned()),
            text_only: 0,
        })
    );
    host.present_current();
    host.dispatch(Action::Activate);
    lay_out(&mut host);
    let model = host.model();
    assert!(!model.shows_data());
    assert_eq!(model.data_state(), None, "the data view is off");
    assert_eq!(
        model.hunk().unwrap(),
        model.rows.hunks.len() - 1,
        "the hunk of the keys"
    );
    let rows = model
        .rows
        .rows_on_screen(model.hunk_rows[model.hunk().unwrap()].clone());
    assert!(
        cells_in(model, rows).any(|cell| cell.own_code().contains(r#""order": {"b": 2"#)),
        "the hunk shows the reordered keys"
    );
    assert_eq!(status_text(model), "");
}

/// A `Cargo.lock` in which `tallow` moves a version and the lockfile's own version changes.
fn lockfile_review(dir: &Path) -> Review {
    let lockfile = |format: u8, version: &str, checksum: &str| {
        formatdoc! {r#"
            # This file is automatically @generated by Cargo.
            # It is not intended for manual editing.
            version = {format}

            [[package]]
            name = "quill"
            version = "0.4.1"
            source = "registry+https://example.com/index"
            checksum = "aa"

            [[package]]
            name = "tallow"
            version = "{version}"
            source = "registry+https://example.com/index"
            checksum = "{checksum}"
        "#}
    };
    review_of(
        dir,
        &[("Cargo.lock", lockfile(3, "1.0.0", "bb"))],
        &[("Cargo.lock", lockfile(4, "1.1.0", "cc"))],
    )
}

/// The window over `review` in `view`, with its `Cargo.lock`'s diff open and focused, settled.
fn lockfile_shown(review: Review, view: crate::config::DiffView) -> Host {
    let mut settings = settings();
    settings.appearance.applied.view = view;
    let mut host = Host::open_with(review, settings);
    host.update(|model| model.show_file("Cargo.lock"));
    host.settle();
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    host
}

/// Both views.
const VIEWS: [crate::config::DiffView; 2] = [
    crate::config::DiffView::Hunks,
    crate::config::DiffView::File,
];

/// Dispatches `action` on the frame shown now, and lays out what follows once it settles.
fn act(host: &mut Host, action: Action) {
    host.present_current();
    host.dispatch(action);
    host.settle();
    lay_out(host);
}

/// What the rows of a lockfile's packages say, in order.
fn package_rows(model: &Model) -> Vec<String> {
    model
        .rows
        .all_rows()
        .iter()
        .filter_map(rows::Row::note)
        .filter(|note| note.kind == rows::RowKind::Package)
        .map(|note| note.text.clone())
        .collect()
}

/// The code the selected hunk's own rows show, a line each.
fn selected_code(model: &Model) -> Vec<String> {
    let rows = model
        .rows
        .rows_on_screen(model.hunk_rows[model.hunk().unwrap()].clone());
    cells_in(model, rows).map(|cell| cell.own_code()).collect()
}

/// Whether no unit of `path` is marked or has a mark saving.
fn marks_nothing(model: &Model, path: &str) -> bool {
    model.pending.is_empty()
        && model.view().is_some_and(|view| {
            view.units_of_file(path)
                .iter()
                .all(|&unit| view.standing(unit).ok() == Some(review_core::Standing::Open))
        })
}

/// Either view lists a lockfile's packages' changes in place of its text, then how many hunks
/// change it outside them, none of them a hunk, so no bar shows.
#[test]
fn a_lockfile_lists_its_packages_in_either_view() {
    for view in VIEWS {
        let dir = tempfile::tempdir().unwrap();
        let host = lockfile_shown(lockfile_review(dir.path()), view);
        let model = host.model();
        assert!(model.shows_data(), "{view:?}");
        assert_eq!(
            package_rows(model),
            [
                "tallow 1.0.0 → 1.1.0",
                "1 hunk changes the lockfile outside these packages"
            ],
            "{view:?}"
        );
        assert!(
            model.rows.all_rows().iter().all(|row| row.hunk.is_none()),
            "{view:?}: no hunk shows"
        );
        assert_eq!(model.rows.wrapped, None, "{view:?}: nothing wraps");
        assert_eq!(
            model.data_state(),
            Some(DataState::Shown {
                entries: 1,
                moves: 0,
                entry: 0,
                pointer: None,
                text_only: 0,
            }),
            "{view:?}"
        );
    }
}

/// Enter on a package shows the text at its hunk in either view, the hunk's own rows showing
/// its version, and `d` shows the packages again.
#[test]
fn enter_on_a_package_shows_its_hunk() {
    for view in VIEWS {
        let dir = tempfile::tempdir().unwrap();
        let mut host = lockfile_shown(lockfile_review(dir.path()), view);
        act(&mut host, Action::Activate);
        let model = host.model();
        assert!(!model.shows_data(), "{view:?}: the text shows");
        assert!(
            selected_code(model).contains(&r#"version = "1.1.0""#.to_owned()),
            "{view:?}: {:?}",
            selected_code(model)
        );
        assert_eq!(status_text(model), "");
        assert!(marks_nothing(model, "Cargo.lock"));

        act(&mut host, Action::ToggleData);
        assert_eq!(package_rows(host.model()).len(), 2, "{view:?}");
    }
}

/// Enter on a package whose line lies deep in a tall hunk, as the last of many packages added
/// at the end or removed from it, keeps that hunk selected and shows the package's own line,
/// in either view: the new version's for an addition, the old one's for a removal.
#[test]
fn enter_on_a_package_shows_its_line_in_a_tall_hunk() {
    use review_core::Side;

    let record = |name: &str| {
        formatdoc! {r#"
            [[package]]
            name = "{name}"
            version = "0.1.0"
            source = "registry+https://example.com/index"
        "#}
    };
    let lockfile = |names: &[String]| {
        let records: Vec<String> = names.iter().map(|name| record(name)).collect();
        formatdoc! {"
            version = 4

            {}", records.join("\n")}
    };
    let kept: Vec<String> = (0..5).map(|index| format!("anvil{index:02}")).collect();
    let many: Vec<String> = (0..20).map(|index| format!("zeal{index:02}")).collect();
    let short = lockfile(&kept);
    let long = lockfile(&[kept, many].concat());
    let header = long
        .lines()
        .position(|line| line == r#"name = "zeal19""#)
        .unwrap()
        - 1;
    let added = (&short, &long, Side::Head);
    let removed = (&long, &short, Side::Base);
    for (old, new, side) in [added, removed] {
        for view in VIEWS {
            let dir = tempfile::tempdir().unwrap();
            let review = review_of(
                dir.path(),
                &[("Cargo.lock", old.clone())],
                &[("Cargo.lock", new.clone())],
            );
            let mut host = lockfile_shown(review, view);
            host.dispatch(Action::LastHunk);
            act(&mut host, Action::Activate);
            let model = host.model();
            assert_eq!(status_text(model), "");
            let hunk = model.hunk_rows[model.hunk().unwrap()].clone();
            let (row, half) = model.rows.row_of_line(side, header).unwrap();
            let screen = model.rows.screen_row_of(row, half, 0);
            assert!(
                hunk.contains(&screen),
                "{side:?} {view:?}: the hunk holds it"
            );
            let viewport = model.grid().viewports.diff.unwrap();
            assert!(
                scroll::rows(hunk.len()) > viewport,
                "{side:?} {view:?}: the hunk is taller than the diff"
            );
            let top = model.diff_scroll.target();
            assert!(
                scroll::rows(screen) >= top && scroll::rows(screen + 1) <= top + viewport,
                "{side:?} {view:?}: the package's line shows"
            );
        }
    }
}

/// Enter on the count of the hunks that change the lockfile outside its packages shows the
/// first of them, its code shown: the lockfile's own version.
#[test]
fn enter_on_the_hunks_outside_the_packages_shows_them() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = lockfile_shown(lockfile_review(dir.path()), crate::config::DiffView::Hunks);
    host.dispatch(Action::NextHunk);
    act(&mut host, Action::Activate);
    let model = host.model();
    assert!(!model.shows_data());
    assert!(
        selected_code(model).contains(&"version = 4".to_owned()),
        "{:?}",
        selected_code(model)
    );
    assert_eq!(status_text(model), "");
    assert!(marks_nothing(model, "Cargo.lock"));
}

/// The first Space on a lockfile's packages approves the whole file, from the diff as from the
/// files, and the packages stay.
#[test]
fn space_on_a_lockfiles_packages_approves_the_file() {
    for view in VIEWS {
        for from_files in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut host = lockfile_shown(lockfile_review(dir.path()), view);
            if from_files {
                host.present_current();
                host.dispatch(Action::FocusTree);
            }
            host.review_frame();
            host.dispatch(Action::ToggleApprove);
            let model = host.model();
            assert!(model.shows_data(), "{view:?}");
            let units = model.view().unwrap().units_of_file("Cargo.lock");
            assert_eq!(model.pending.len(), units.len(), "{view:?}");
            assert_eq!(status_text(model), "");
            assert!(crate::paint::bars::hint_available(model, "ToggleApprove"));
        }
    }
}

/// `f` keeps the selected package selected, and the packages in place of the text.
#[test]
fn the_view_switch_keeps_the_selected_package() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = lockfile_shown(lockfile_review(dir.path()), crate::config::DiffView::Hunks);
    host.present_current();
    host.dispatch(Action::NextHunk);
    // To the file view and back.
    for view in VIEWS.into_iter().rev() {
        act(&mut host, Action::ToggleView);
        let model = host.model();
        assert_eq!(model.rows.presentation.view, view);
        assert!(model.shows_data(), "{view:?}");
        assert_eq!(
            model.data_state().map(|state| match state {
                DataState::Shown { entry, .. } => entry,
                _ => usize::MAX,
            }),
            Some(1),
            "{view:?}: the same package"
        );
    }
}

/// Enter on a package whose record another table splits shows the hunk of what changed of it,
/// never one of the table between, which changes the lockfile outside the package.
#[test]
fn enter_on_a_split_package_skips_the_table_between() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile = |patch: &str, flag: bool| {
        formatdoc! {r#"
            version = 4

            [[package]]
            name = "quill"
            version = "0.4.1"

            [[patch.unused]]
            name = "{patch}"
            first = 1
            second = 2
            third = 3
            fourth = 4
            fifth = 5
            sixth = 6
            seventh = 7

            [package.extra]
            flag = {flag}
        "#}
    };
    let review = review_of(
        dir.path(),
        &[("Cargo.lock", lockfile("wick", false))],
        &[("Cargo.lock", lockfile("weft", true))],
    );
    let mut host = lockfile_shown(review, crate::config::DiffView::Hunks);
    assert_eq!(
        package_rows(host.model()),
        [
            "quill 0.4.1 · extra changed",
            "1 hunk changes the lockfile outside these packages"
        ]
    );
    act(&mut host, Action::Activate);
    let code = selected_code(host.model());
    assert!(code.contains(&"flag = true".to_owned()), "{code:?}");
    assert!(
        !code
            .iter()
            .any(|line| line.contains("wick") || line.contains("weft")),
        "{code:?}"
    );
}

/// The hunks outside the packages are found by their lines: a comment deleted of two alike
/// counts, and a comment edited in a changed package's record does not.
#[test]
fn the_hunks_outside_the_packages_are_found_by_their_lines() {
    let dir = tempfile::tempdir().unwrap();
    let old = indoc! {r#"
        # A note.
        # A note.
        version = 4

        [[package]]
        name = "quill"
        version = "0.4.1"
        dependencies = [
         # pinned
         "tallow",
        ]
    "#};
    let new = indoc! {r#"
        # A note.
        version = 4

        [[package]]
        name = "quill"
        version = "0.4.1"
        dependencies = [
         # pinned for now
         "tallow",
         "wick",
        ]
    "#};
    let review = review_of(dir.path(), &[("Cargo.lock", old)], &[("Cargo.lock", new)]);
    let mut host = lockfile_shown(review, crate::config::DiffView::Hunks);
    assert_eq!(
        package_rows(host.model()),
        [
            "quill 0.4.1 · dependencies changed",
            "1 hunk changes the lockfile outside these packages"
        ]
    );
    host.dispatch(Action::NextHunk);
    act(&mut host, Action::Activate);
    let code = selected_code(host.model());
    assert!(code.contains(&"# A note.".to_owned()), "{code:?}");
    assert!(!code.iter().any(|line| line.contains("pinned")), "{code:?}");
}

/// A lockfile whose packages are the same, as when only a blank line was added, shows its
/// text under a line that says so, and its data view reports why.
#[test]
fn a_lockfile_without_a_package_change_shows_its_text() {
    let dir = tempfile::tempdir().unwrap();
    let old = indoc! {r#"
        version = 4

        [[package]]
        name = "quill"
        version = "0.4.1"
    "#};
    let new = formatdoc! {"
        {old}
    "};
    let review = review_of(
        dir.path(),
        &[("Cargo.lock", old.to_owned())],
        &[("Cargo.lock", new)],
    );
    let host = lockfile_shown(review, crate::config::DiffView::Hunks);
    let model = host.model();
    assert!(!model.shows_data());
    assert_eq!(
        model.data_state(),
        Some(DataState::Fallback("no package changed".to_owned()))
    );
    assert_eq!(model.rows.hunks.len(), 1, "its hunk shows");
    assert!(
        model
            .rows
            .all_rows()
            .iter()
            .filter_map(rows::Row::note)
            .any(|note| note.text == "No data view: no package changed · d hides this"),
        "the line says why"
    );
}

/// Find lands on a package's row and selects it, as a click does.
#[test]
fn find_lands_on_a_package() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = lockfile_shown(lockfile_review(dir.path()), crate::config::DiffView::Hunks);
    host.dispatch(Action::OpenFind);
    host.update(|model| model.edit_field(Field::Find, "outside"));
    host.update(|model| model.submit_field(Field::Find));
    let model = host.model();
    let found = model.current_match().expect("the count's row matches");
    assert_eq!(model.rows.entry_at(found.row), Some(1));
    assert_eq!(
        model.data_state(),
        Some(DataState::Shown {
            entries: 1,
            moves: 0,
            entry: 1,
            pointer: None,
            text_only: 0,
        })
    );
}

/// Enter on a package shows its hunk's code where it folds as approved.
#[test]
fn enter_on_a_package_unfolds_its_approved_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = lockfile_shown(lockfile_review(dir.path()), crate::config::DiffView::Hunks);
    let view = host.model().view().unwrap();
    let unit = view
        .units_of_file("Cargo.lock")
        .into_iter()
        .find(|&unit| {
            let chunk = view.unit(unit).unwrap().chunk().unwrap();
            chunk.added.contains(r#"version = "1.1.0""#)
        })
        .unwrap();
    act(&mut host, Action::ToggleData);
    act(&mut host, Action::FirstHunk);
    for _ in 0..host.model().rows.hunks.len() {
        if host.model().hunk_units() == [unit] {
            break;
        }
        act(&mut host, Action::NextHunk);
    }
    assert_eq!(host.model().hunk_units(), [unit]);
    act(&mut host, Action::ToggleApprove);
    assert!(host.model().rows.is_folded(unit), "folded as approved");
    act(&mut host, Action::ToggleData);
    act(&mut host, Action::Activate);
    let model = host.model();
    assert!(!model.rows.is_folded(unit));
    assert!(
        selected_code(model).contains(&r#"version = "1.1.0""#.to_owned()),
        "{:?}",
        selected_code(model)
    );
}

/// Enter on a package shows its hunk's code where it was folded by hand.
#[test]
fn enter_on_a_package_unfolds_its_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = lockfile_shown(lockfile_review(dir.path()), crate::config::DiffView::Hunks);
    act(&mut host, Action::Activate);
    let unit = host.model().hunk_units()[0];
    act(&mut host, Action::ToggleFold);
    assert!(host.model().rows.is_folded(unit), "folded by hand");
    act(&mut host, Action::ToggleData);
    assert!(host.model().shows_data());
    act(&mut host, Action::Activate);
    let model = host.model();
    assert!(!model.rows.is_folded(unit));
    assert!(
        selected_code(model).contains(&r#"version = "1.1.0""#.to_owned()),
        "{:?}",
        selected_code(model)
    );
}

/// An added lockfile lists every package as added.
#[test]
fn an_added_lockfile_lists_its_packages_as_added() {
    let dir = tempfile::tempdir().unwrap();
    let lockfile = indoc! {r#"
        version = 4

        [[package]]
        name = "quill"
        version = "0.4.1"
        source = "registry+https://example.com/index"
    "#};
    let review = review_of(
        dir.path(),
        &[("README.md", "Notes.\n")],
        &[("README.md", "Notes.\n"), ("Cargo.lock", lockfile)],
    );
    let host = lockfile_shown(review, crate::config::DiffView::Hunks);
    assert_eq!(
        package_rows(host.model()),
        [
            "+ quill 0.4.1",
            "1 hunk changes the lockfile outside these packages"
        ]
    );
}

/// `d` back from a data view shows the text at the place it was left.
#[test]
fn d_back_keeps_the_text_place() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(data_review(dir.path()));
    host.update(|model| model.show_file("data.json"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    host.dispatch(Action::LastHunk);
    host.update(|model| model.diff_scroll.stop());
    lay_out(&mut host);
    let hunk = host.model().hunk().unwrap();
    let units = host.model().hunk_units();
    let top = host.model().diff_scroll.target();
    assert!(hunk > 0, "the file has hunks to move through");

    host.present_current();
    host.dispatch(Action::ToggleData);
    host.settle();
    lay_out(&mut host);
    assert!(host.model().shows_data());
    host.present_current();
    host.dispatch(Action::NextHunk);
    host.present_current();
    host.dispatch(Action::ToggleData);
    host.update(|model| model.diff_scroll.stop());
    lay_out(&mut host);
    let model = host.model();
    assert!(!model.shows_data());
    assert_eq!(model.hunk().unwrap(), hunk);
    assert_eq!(model.hunk_units(), units);
    assert!((model.diff_scroll.target() - top).abs() < f64::EPSILON);
}

/// `d` back keeps the text's place on an approved hunk too while another needs review:
/// coming back to a file's text is not coming to the file.
#[test]
fn d_back_keeps_a_place_on_an_approved_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(data_review(dir.path()));
    host.update(|model| model.show_file("data.json"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    host.dispatch(Action::LastHunk);
    lay_out(&mut host);
    host.present_current();
    host.dispatch(Action::ToggleApprove);
    host.settle();
    lay_out(&mut host);
    host.dispatch(Action::LastHunk);
    lay_out(&mut host);
    let hunk = host.model().hunk().unwrap();
    assert!(!host.model().hunk_open(hunk));
    assert!(
        host.model()
            .first_review_hunk()
            .is_some_and(|first| first != hunk)
    );

    host.present_current();
    host.dispatch(Action::ToggleData);
    host.settle();
    lay_out(&mut host);
    assert!(host.model().shows_data());
    host.present_current();
    host.dispatch(Action::ToggleData);
    host.settle();
    lay_out(&mut host);
    assert!(!host.model().shows_data());
    assert_eq!(host.model().hunk(), Some(hunk));
}

/// A JSON file the comparison cannot read exactly, here for a comment, shows its text under
/// a line saying why, and its text is approved as any file's is.
#[test]
fn a_json_file_the_engine_falls_back_on_shows_its_text_and_why() {
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[(
            "config.json",
            indoc! {r#"
                {
                  "a": 1
                }
            "#},
        )],
        &[(
            "config.json",
            indoc! {r#"
                {
                  // why
                  "a": 2
                }
            "#},
        )],
    );
    let mut host = data_shown(review, "config.json");
    let model = host.model();
    assert!(!model.shows_data());
    let reason = "the new version has a comment at line 2";
    assert_eq!(
        model.data_state(),
        Some(DataState::Fallback(reason.to_owned()))
    );
    assert_eq!(model.data_fallback(), Some(reason));
    assert!(
        model
            .rows
            .all_rows()
            .iter()
            .any(|row| row.text() == format!("No data view: {reason} · d hides this"))
    );
    assert!(!model.rows.hunks.is_empty(), "the text shows its hunks");
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(!host.model().pending.is_empty(), "the text is approved");
}

/// Only a JSON, TOML or YAML file changed between two regular files has a data view, and no
/// template; any other says why, and nothing toggles.
#[test]
fn only_json_files_have_a_data_view() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(data_review(dir.path()));
    for (path, why) in [
        ("notes.txt", "No data view for this file"),
        ("added.json", "No data view for this file"),
    ] {
        host.update(|model| model.show_file(path));
        host.present_current();
        host.dispatch(Action::FocusDiff);
        host.present_current();
        host.dispatch(Action::ToggleData);
        assert_eq!(status_text(host.model()), why, "{path}");
        assert_eq!(host.model().data_state(), None);
        assert!(host.jobs.is_empty(), "nothing is read");
    }
}

/// A data view's read shows with the next frame, never as it lands, so no key acts on rows a
/// frame did not show; until then the text shows.
#[test]
fn the_data_lands_with_the_next_frame() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(data_review(dir.path()));
    host.update(|model| model.show_file("data.json"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::ToggleData);
    assert_eq!(host.model().data_state(), Some(DataState::Reading));
    while !host.jobs.is_empty() {
        let completion = host.run_job();
        host.complete(completion);
    }
    assert!(!host.model().shows_data(), "the text shows until a frame");
    assert!(
        !host.model().rows.hunks.is_empty(),
        "the text shows its hunks"
    );
    assert!(host.model().publishes(), "a frame is asked for");
    host.draw();
    assert!(host.model().shows_data());
}

/// A read for a file no longer shown never shows under another, whether it ends after the
/// reviewer moved on or before.
#[test]
fn a_data_read_for_another_file_never_shows() {
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[("data.json", DATA_OLD), ("other.json", r#"{"a": 1}"#)],
        &[("data.json", DATA_NEW), ("other.json", r#"{"a": 2}"#)],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("data.json"));
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::ToggleData);
    // The reviewer moves on while it reads.
    host.update(|model| model.show_file("other.json"));
    host.settle();
    assert!(!host.model().shows_data());
    assert_eq!(host.model().data_state(), None);

    // Back on the file, it reads again; this time it ends before the reviewer moves on.
    host.update(|model| model.show_file("data.json"));
    while !host.jobs.is_empty() {
        let completion = host.run_job();
        host.complete(completion);
    }
    host.update(|model| model.show_file("other.json"));
    host.draw();
    assert!(!host.model().shows_data());
    assert_eq!(host.model().rows.files[0].path, "other.json");
    host.update(|model| model.show_file("data.json"));
    host.settle();
    assert!(host.model().shows_data(), "its own file shows it");
}

/// A manifest: a package, a commented table of dependencies and another table.
const TOML_OLD: &str = indoc! {r#"
    [package]
    name = "demo"
    version = "0.1.0"

    # Pinned for the parser.
    [dependencies]
    serde = "1"
    toml_edit = "0.25"

    [dev-dependencies]
    tempfile = "3"
"#};

/// The manifest's next version: its version bumped, its comment reworded and a dependency
/// added.
const TOML_NEW: &str = indoc! {r#"
    [package]
    name = "demo"
    version = "0.1.1"

    # Pinned for the parser, until 0.26.
    [dependencies]
    serde = "1"
    toml_edit = "0.25"
    thiserror = "2"

    [dev-dependencies]
    tempfile = "3"
"#};

/// The window over a review of the manifest's change, with its data view on, settled.
fn toml_shown(dir: &Path) -> Host {
    let review = review_of(
        dir,
        &[("Cargo.toml", TOML_OLD)],
        &[("Cargo.toml", TOML_NEW)],
    );
    data_shown(review, "Cargo.toml")
}

/// A TOML file's data view lists each changed value by its path with its real lines; the
/// reworded comment shows no entry, and its hunk is left to the text.
#[test]
fn the_toml_data_view_lists_changes_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let host = toml_shown(dir.path());
    let model = host.model();
    assert!(model.shows_data(), "{}", model.status());
    assert_eq!(
        entry_headers(model),
        [
            (
                "/package/version".to_owned(),
                "changed · L3 → L3".to_owned()
            ),
            (
                "/dependencies/thiserror".to_owned(),
                "added · L9".to_owned()
            ),
            ("hunk at L5".to_owned(), "text only · open".to_owned()),
        ]
    );
    assert_eq!(
        model.data_state(),
        Some(DataState::Shown {
            entries: 2,
            moves: 0,
            entry: 0,
            pointer: Some("/package/version".to_owned()),
            text_only: 1,
        })
    );
}

/// Space in a TOML data view approves the hunks it shows whole, the changed version and the
/// added dependency, and leaves the reworded comment's hunk open.
#[test]
fn the_toml_data_view_approves_only_what_it_shows() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = toml_shown(dir.path());
    let units = host.model().view().unwrap().units_of_file("Cargo.toml");
    assert_eq!(
        units.len(),
        3,
        "a hunk each for the version, the comment and the dependency"
    );
    let comment = host.model().rows.data.as_ref().unwrap().text_only.clone();
    assert_eq!(comment.len(), 1);
    // The selected entry's bar is plain, uncapped, since Space approves more than the entry,
    // and the bar's hint says what it does approve.
    let model = host.model();
    let palette = crate::paint::Palette::of(model);
    for screen in model.entry_screen_rows().unwrap() {
        let row = model.rows.row_on_screen(screen).unwrap();
        let bar = crate::paint::code::frame(model, screen, &row).bar(&palette);
        assert_eq!(bar.map(|bar| bar.cap), Some(crate::paint::code::Cap::Inner));
    }
    let room = crate::paint::bars::BarRoom {
        row: 400.0,
        hints: 400.0,
        divider: 3.0,
        inner_gap: 1.0,
        gap: 2.0,
    };
    let cells = |text: &str| scroll::float(text.chars().count());
    let now = std::time::SystemTime::now();
    let hints = crate::paint::bars::bottom_bar(model, &palette, now, room, cells);
    assert!(
        hints
            .hints
            .iter()
            .any(|hint| hint.keys.text == "Space" && hint.label.text == "approve shown changes")
    );
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let model = host.model();
    let accepted: Vec<UnitId> = units
        .iter()
        .copied()
        .filter(|unit| model.pending.get(unit) == Some(&MarkVerdict::Accepted))
        .collect();
    assert_eq!(accepted.len(), 2, "{}", model.status());
    assert!(
        !accepted.contains(&comment[0]),
        "the comment's hunk stays open"
    );
    let added = model
        .view()
        .unwrap()
        .unit(comment[0])
        .unwrap()
        .chunk()
        .unwrap()
        .added
        .clone();
    assert!(added.contains("until 0.26"), "{added}");
    assert_eq!(status_text(model), "1 hunk left in the text view");
}

/// Enter in a TOML data view shows the text at the hunk of the selected entry's declaration.
#[test]
fn enter_jumps_to_the_toml_declaration() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = toml_shown(dir.path());
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(
        host.model().data_state().and_then(|state| match state {
            DataState::Shown { pointer, .. } => pointer,
            _ => None,
        }),
        Some("/dependencies/thiserror".to_owned())
    );
    host.present_current();
    host.dispatch(Action::Activate);
    lay_out(&mut host);
    let model = host.model();
    assert!(!model.shows_data());
    let rows = model
        .rows
        .rows_on_screen(model.hunk_rows[model.hunk().unwrap()].clone());
    let code: Vec<String> = cells_in(model, rows).map(|cell| cell.own_code()).collect();
    assert!(
        code.iter().any(|line| line.contains(r#"thiserror = "2""#)),
        "{code:?}"
    );
    assert_eq!(status_text(model), "");
}

/// A deployment: a commented replica count and a container with its arguments.
const YAML_OLD: &str = indoc! {"
    apiVersion: apps/v1
    kind: Deployment
    spec:
      # Scaled by the autoscaler.
      replicas: 2
      template:
        spec:
          containers:
            - name: web
              image: nginx:1.27
              args:
                - serve
"};

/// The deployment's next version: its comment reworded beside a changed replica count, its
/// image bumped and an argument added.
const YAML_NEW: &str = indoc! {"
    apiVersion: apps/v1
    kind: Deployment
    spec:
      # Scaled by the autoscaler, from 3 up.
      replicas: 3
      template:
        spec:
          containers:
            - name: web
              image: nginx:1.28
              args:
                - serve
                - --port=8080
"};

/// The window over a review of the deployment's change, with its data view on, settled.
fn yaml_shown(dir: &Path) -> Host {
    let review = review_of(
        dir,
        &[("deploy.yaml", YAML_OLD)],
        &[("deploy.yaml", YAML_NEW)],
    );
    data_shown(review, "deploy.yaml")
}

/// A YAML file's data view lists each changed value by its path in its document with its real
/// lines; the hunk that also rewords a comment is left to the text.
#[test]
fn the_yaml_data_view_lists_changes_by_path() {
    let dir = tempfile::tempdir().unwrap();
    let host = yaml_shown(dir.path());
    let model = host.model();
    assert!(model.shows_data(), "{}", model.status());
    assert_eq!(
        entry_headers(model),
        [
            (
                "/0/spec/replicas".to_owned(),
                "changed · L5 → L5".to_owned()
            ),
            (
                "/0/spec/template/spec/containers/0/image".to_owned(),
                "changed · L10 → L10".to_owned()
            ),
            (
                "/0/spec/template/spec/containers/0/args/1".to_owned(),
                "added · L13".to_owned()
            ),
            ("hunk at L4–5".to_owned(), "text only · open".to_owned()),
        ]
    );
    assert_eq!(
        model.data_state(),
        Some(DataState::Shown {
            entries: 3,
            moves: 0,
            entry: 0,
            pointer: Some("/0/spec/replicas".to_owned()),
            text_only: 1,
        })
    );
}

/// Space in a YAML data view approves the hunks it shows whole, the bumped image and the added
/// argument, and leaves open the hunk whose line holds a comment.
#[test]
fn the_yaml_data_view_approves_only_what_it_shows() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = yaml_shown(dir.path());
    let units = host.model().view().unwrap().units_of_file("deploy.yaml");
    assert_eq!(
        units.len(),
        3,
        "a hunk each for the replicas, the image and the argument"
    );
    let commented = host.model().rows.data.as_ref().unwrap().text_only.clone();
    assert_eq!(commented.len(), 1);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let model = host.model();
    let accepted: Vec<UnitId> = units
        .iter()
        .copied()
        .filter(|unit| model.pending.get(unit) == Some(&MarkVerdict::Accepted))
        .collect();
    assert_eq!(accepted.len(), 2, "{}", model.status());
    assert!(
        !accepted.contains(&commented[0]),
        "the commented hunk stays open"
    );
    assert_eq!(status_text(model), "1 hunk left in the text view");
}

/// A hunk the data view leaves to the text and the reviewer flagged there is not left over, so
/// approving the rest says nothing of it.
#[test]
fn a_data_view_counts_only_open_hunks_as_left_to_the_text() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = yaml_shown(dir.path());
    let commented = host.model().rows.data.as_ref().unwrap().text_only[0];
    host.update(|model| {
        model.pending.insert(commented, MarkVerdict::Flagged);
    });
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert_eq!(status_text(host.model()), "");
}

/// Enter in a YAML data view shows the text at the hunk of the selected entry's member.
#[test]
fn enter_jumps_to_the_yaml_declaration() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = yaml_shown(dir.path());
    host.present_current();
    host.dispatch(Action::NextHunk);
    host.present_current();
    host.dispatch(Action::Activate);
    lay_out(&mut host);
    let model = host.model();
    assert!(!model.shows_data());
    let rows = model
        .rows
        .rows_on_screen(model.hunk_rows[model.hunk().unwrap()].clone());
    let code: Vec<String> = cells_in(model, rows).map(|cell| cell.own_code()).collect();
    assert!(
        code.iter().any(|line| line.contains("image: nginx:1.28")),
        "{code:?}"
    );
    assert_eq!(status_text(model), "");
}

/// A template named as YAML, such as a Helm chart's, has no data view: its text is YAML only
/// once rendered, so `d` says so and nothing is read.
#[test]
fn a_yaml_template_has_no_data_view() {
    let dir = tempfile::tempdir().unwrap();
    let path = "chart/templates/deployment.yaml";
    let review = review_of(dir.path(), &[(path, YAML_OLD)], &[(path, YAML_NEW)]);
    let mut host = Host::open(review);
    host.update(|model| model.show_file(path));
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::ToggleData);
    assert_eq!(status_text(host.model()), "No data view for a template");
    assert_eq!(host.model().data_state(), None);
    assert!(host.jobs.is_empty(), "nothing is read");
}

/// A TOML file and a JSON file with the same blobs never share a read: the JSON file's data
/// shows its entries, and the TOML file's says it is no valid TOML.
#[test]
fn files_with_the_same_blobs_in_two_formats_read_apart() {
    let dir = tempfile::tempdir().unwrap();
    let (old, new) = (r#"{"a": 1}"#, r#"{"a": 2}"#);
    let review = review_of(
        dir.path(),
        &[("data.json", old), ("data.toml", old)],
        &[("data.json", new), ("data.toml", new)],
    );
    let mut host = data_shown(review, "data.json");
    assert!(matches!(
        host.model().data_state(),
        Some(DataState::Shown { entries: 1, .. })
    ));
    host.update(|model| model.show_file("data.toml"));
    host.present_current();
    host.dispatch(Action::ToggleData);
    host.settle();
    lay_out(&mut host);
    assert_eq!(
        host.model().data_state(),
        Some(DataState::Fallback(
            "the old version is not valid TOML at line 1".to_owned()
        ))
    );
}

/// The window over the checkout's review on a branch whose commit changes `data.json` from
/// [`DATA_OLD`] to [`DATA_NEW`], with the text of that file showing, settled.
/// Returns it with the working tree.
fn checkout_data_host(dir: &Path) -> (Host, std::path::PathBuf) {
    let (loaded, repo) = open_checkout(dir);
    std::fs::write(repo.join("data.json"), DATA_OLD).unwrap();
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "data"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git_in(&repo, &["checkout", "--quiet", "-b", "feat"]);
    std::fs::write(repo.join("data.json"), DATA_NEW).unwrap();
    git_in(&repo, &["commit", "--quiet", "-am", "feature"]);
    let mut host = Host::open_loaded(loaded, settings());
    host.update(Model::changed);
    host.settle();
    host.update(|model| model.show_file("data.json"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    (host, repo)
}

/// Approving everything committed refuses while a data view shows: it would approve the units
/// the view leaves to the text.
#[test]
fn approving_what_is_committed_refuses_in_a_data_view() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _repo) = checkout_data_host(dir.path());
    host.dispatch(Action::ToggleData);
    host.settle();
    lay_out(&mut host);
    assert!(host.model().shows_data());

    host.dispatch(Action::ApproveCommitted);
    let model = host.model();
    assert_eq!(model.saves_waiting(), 0, "{}", model.status());
    assert_eq!(status_text(model), "Not marked: review the text");
    host.dispatch(Action::FocusTree);
    host.dispatch(Action::ApproveCommitted);
    assert_eq!(host.model().saves_waiting(), 0, "nor from the files");

    // With the text back, the same key approves.
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::ToggleData);
    lay_out(&mut host);
    host.dispatch(Action::ApproveCommitted);
    assert_eq!(host.model().saves_waiting(), 1);
}

/// A capture that changes nothing the data view shows keeps the place in the text that `d`
/// comes back to.
#[test]
fn a_capture_keeps_the_text_place_of_a_data_view() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = checkout_data_host(dir.path());
    host.dispatch(Action::LastHunk);
    host.update(|model| model.diff_scroll.stop());
    lay_out(&mut host);
    let hunk = host.model().hunk().unwrap();
    let line = host.model().rows.hunks[hunk].at();
    assert!(hunk > 0, "the file has hunks to move through");
    host.dispatch(Action::ToggleData);
    host.settle();
    lay_out(&mut host);
    assert!(host.model().shows_data());

    std::fs::write(repo.join("b.rs"), "fn local() {}\n").unwrap();
    host.update(Model::changed);
    host.settle();
    lay_out(&mut host);
    assert!(host.model().shows_data(), "the data still shows");
    assert!(
        host.model().tree.iter().any(|node| node.path == "b.rs"),
        "the capture shows"
    );

    host.dispatch(Action::ToggleData);
    lay_out(&mut host);
    let model = host.model();
    assert!(!model.shows_data());
    assert_eq!(model.hunk().unwrap(), hunk);
    assert_eq!(model.rows.hunks[model.hunk().unwrap()].at(), line);
}

/// The data view of `old` changed to `new` in `data.json`, its first entry's text shown with
/// Enter; returns the text of the selected hunk's rows.
fn enter_on_first_entry(old: &str, new: &str) -> (Host, String) {
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(dir.path(), &[("data.json", old)], &[("data.json", new)]);
    let mut host = data_shown(review, "data.json");
    assert!(host.model().shows_data());
    host.present_current();
    host.dispatch(Action::Activate);
    lay_out(&mut host);
    let model = host.model();
    assert!(!model.shows_data(), "{}", model.status());
    let rows = model
        .rows
        .rows_on_screen(model.hunk_rows[model.hunk().unwrap()].clone());
    let text = cells_in(model, rows)
        .map(|cell| cell.own_code())
        .collect::<Vec<_>>()
        .join("\n");
    (host, text)
}

/// Enter finds the hunk of a change whose lines only the old version has: the brackets
/// around a value that is all the new version keeps.
#[test]
fn enter_finds_a_hunk_only_the_old_version_has() {
    let (host, text) = enter_on_first_entry(
        indoc! {"
            [
            1
            ]
        "},
        "1\n",
    );
    assert_eq!(status_text(host.model()), "");
    assert!(text.contains('['), "{text}");
}

/// Enter on a key reorder shows the hunk that moves keys, not an edit to an earlier value of the
/// same object.
#[test]
fn enter_on_a_key_reorder_finds_the_moved_keys() {
    let (host, text) = enter_on_first_entry(
        indoc! {r#"
            {
              "a": 1,
              "x": 0,
              "y": 0,
              "b": 2,
              "c": 3
            }
        "#},
        indoc! {r#"
            {
              "a": 9,
              "x": 0,
              "y": 0,
              "c": 3,
              "b": 2
            }
        "#},
    );
    assert_eq!(status_text(host.model()), "");
    assert!(text.contains(r#""c": 3,"#), "{text}");
    assert!(!text.contains(r#""a": 9"#), "{text}");
}

/// Enter on a key reorder shows a hunk that moves keys, never that of a key respelled with
/// another escape before them, whose own text changed but whose order did not: here the text
/// diff keeps the long array of `"b"` and moves `"a"` and `"c"` around it.
#[test]
fn enter_on_a_key_reorder_passes_a_respelled_key() {
    let old = indoc! {r#"
        {
          "é": 0,
          "k": 0,
          "a": 1,
          "c": 2,
          "b": [
            1,
            2,
            3
          ],
          "z": 0
        }
    "#};
    let new = indoc! {r#"
        {
          "\u00e9": 0,
          "k": 0,
          "b": [
            1,
            2,
            3
          ],
          "a": 1,
          "c": 2,
          "z": 0
        }
    "#};
    let (host, text) = enter_on_first_entry(old, new);
    assert_eq!(status_text(host.model()), "");
    assert!(text.contains(r#""a": 1,"#), "{text}");
    assert!(!text.contains("u00e9"), "{text}");
}

/// Enter on a key reorder shows the hunk that inserts the key that moved, not that of a key
/// respelled with another escape, which the moved key crossed.
#[test]
fn enter_on_a_key_reorder_passes_a_crossed_respelled_key() {
    let old = indoc! {r#"
        {
          "moved": 0,
          "spacer": 0,
          "é": 0,
          "keep": 0,
          "last": 0,
          "end": 0
        }
    "#};
    let new = indoc! {r#"
        {
          "spacer": 0,
          "\u00e9": 0,
          "keep": 0,
          "last": 0,
          "moved": 0,
          "end": 0
        }
    "#};
    let (_host, text) = enter_on_first_entry(old, new);
    assert!(text.contains(r#""moved": 0"#), "{text}");
    assert!(!text.contains("u00e9"), "{text}");
}

/// Enter on a key spelled with other escapes, on a line of its own, shows the hunk of the key,
/// though its value's line is unchanged.
#[test]
fn enter_on_a_respelled_key_finds_its_line() {
    let old = indoc! {r#"
        {
          "a":
            1
        }
    "#};
    let escaped = format!(r#""{}u0061""#, '\\');
    let new = old.replace(r#""a""#, &escaped);
    let (_host, text) = enter_on_first_entry(old, &new);
    assert!(text.contains(&escaped), "{text}");
}

/// Enter on a key reorder lands on the hunk that inserts the key that moved, not on the value an
/// edit changed on the line of a key before it.
#[test]
fn enter_on_a_key_moved_alone_finds_its_hunk() {
    let (host, text) = enter_on_first_entry(
        indoc! {r#"
            {
              "moved": 0,
              "spacer": 0,
              "target": 1,
              "keep": 0,
              "last": 0
            }
        "#},
        indoc! {r#"
            {
              "spacer": 0,
              "target": 2,
              "keep": 0,
              "last": 0,
              "moved": 0
            }
        "#},
    );
    assert_eq!(status_text(host.model()), "");
    assert!(text.contains(r#""moved": 0"#), "{text}");
    assert!(!text.contains(r#""target": 2"#), "{text}");
}

/// Enter on a reorder of a large object returns at once and lands on the hunk of the one key
/// that moved, whatever the number of keys before it.
#[test]
fn enter_on_a_large_reorder_is_prompt() {
    let count = 200_000;
    let members = |keys: &mut dyn Iterator<Item = usize>| {
        let lines: Vec<String> = keys.map(|key| format!(r#"  "k{key}": 0"#)).collect();
        formatdoc! {"
            {{
            {}
            }}
        ", lines.join(",\n")}
    };
    let old = members(&mut (0..count));
    let new = members(&mut (1..count).chain([0]));
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(dir.path(), &[("data.json", &old)], &[("data.json", &new)]);
    let mut host = data_shown(review, "data.json");
    assert!(host.model().shows_data());
    let started = Instant::now();
    host.dispatch(Action::Activate);
    host.settle();
    let took = started.elapsed();
    assert!(took < Duration::from_secs(20), "Enter took {took:?}");
    lay_out(&mut host);
    let model = host.model();
    assert!(!model.shows_data(), "{}", model.status());
    let rows = model
        .rows
        .rows_on_screen(model.hunk_rows[model.hunk().unwrap()].clone());
    assert!(
        cells_in(model, rows).any(|cell| cell.own_code() == r#"  "k0": 0"#),
        "the hunk of the moved key"
    );
}

/// Enter on a key reorder lands on a hunk that deletes or inserts a key, though the text diff
/// keeps a longer value unchanged and moves the keys around it instead: here the hunk that
/// inserts `"a"` and `"c"` after the array of `"b"`, which kept its place in the text.
#[test]
fn enter_on_a_key_reorder_finds_the_keys_the_text_moves() {
    let (host, text) = enter_on_first_entry(
        indoc! {r#"
            {
              "a": 1,
              "c": 2,
              "b": [
                1,
                2,
                3
              ],
              "z": 0
            }
        "#},
        indoc! {r#"
            {
              "b": [
                1,
                2,
                3
              ],
              "a": 1,
              "c": 2,
              "z": 0
            }
        "#},
    );
    assert_eq!(status_text(host.model()), "");
    let model = host.model();
    let rows = model
        .rows
        .rows_on_screen(model.hunk_rows[model.hunk().unwrap()].clone());
    let kinds: Vec<_> = cells_in(model, rows)
        .filter(|cell| cell.own_code().contains(r#""a": 1,"#))
        .map(|cell| cell.kind)
        .collect();
    assert_eq!(kinds, [rows::RowKind::Added], "{text}");
}

/// Enter on a key reorder returns at once however many keys before the one the text moves lie
/// on lines a hunk changes: here every line, reindented.
#[test]
fn enter_past_many_changed_key_lines_is_prompt() {
    let count = 20_000;
    let members = |indent: &str, keys: &mut dyn Iterator<Item = usize>| {
        let lines: Vec<String> = keys.map(|key| format!(r#"{indent}"k{key}": 0"#)).collect();
        formatdoc! {"
            {{
            {}
            }}
        ", lines.join(",\n")}
    };
    let old = members("  ", &mut (0..count));
    let new = members("    ", &mut (1..count).chain([0]));
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(dir.path(), &[("data.json", &old)], &[("data.json", &new)]);
    let mut host = data_shown(review, "data.json");
    assert!(host.model().shows_data());
    let started = Instant::now();
    host.dispatch(Action::Activate);
    host.settle();
    let took = started.elapsed();
    assert!(took < Duration::from_secs(5), "Enter took {took:?}");
    lay_out(&mut host);
    let model = host.model();
    assert!(!model.shows_data(), "{}", model.status());
    let rows = model
        .rows
        .rows_on_screen(model.hunk_rows[model.hunk().unwrap()].clone());
    assert!(
        cells_in(model, rows).any(|cell| cell.own_code() == r#"    "k0": 0"#),
        "the hunk of the moved key"
    );
}

/// A review key in a data view acts once per press: a repeat while it is held marks nothing,
/// there or on the folder selected next, though that resolves to the units of the file the
/// data view showed.
#[test]
fn a_held_key_in_a_data_view_marks_once() {
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[("config/data.json", DATA_OLD), ("notes.txt", "a\n")],
        &[("config/data.json", DATA_NEW), ("notes.txt", "b\n")],
    );
    let mut host = data_shown(review, "config/data.json");
    let units = host
        .model()
        .view()
        .unwrap()
        .units_of_file("config/data.json");
    host.dispatch(Action::FocusTree);
    assert!(host.model().shows_data());
    host.key(Action::ToggleApprove, false);
    let approved = |model: &Model| {
        units
            .iter()
            .all(|unit| model.pending.get(unit) == Some(&MarkVerdict::Accepted))
    };
    assert!(approved(host.model()), "{}", host.model().status());
    host.key(Action::ToggleApprove, true);
    assert!(approved(host.model()), "a repeat toggles nothing back");
    assert_eq!(status_text(host.model()), "Not marked: key held down");

    let position = folder_at(host.model(), "config");
    let index = host.model().visible_tree()[position];
    host.update(|model| model.click_tree_row(position, index, 1));
    host.settle();
    assert_eq!(host.model().folder(), Some("config"));
    assert!(host.model().shows_data());
    host.key(Action::ToggleApprove, true);
    let model = host.model();
    assert!(
        model.pending.is_empty(),
        "the folder's repeat marks nothing"
    );
    assert!(
        model.saves.is_empty() && !model.saving,
        "nothing more is saved"
    );
    assert_eq!(status_text(model), "Not marked: key held down");
}

/// A changelog whose four unreleased entries are released, the first reworded on the way.
const MOVES_OLD: &str = indoc! {r#"
    {
      "unreleased": [
        {"title": "first"},
        {"title": "second"},
        {"title": "third"},
        {"title": "fourth"}
      ],
      "footer": "old"
    }
"#};

/// The release of [`MOVES_OLD`]: three entries moved unchanged, one reworded, one new among
/// them, and the footer changed after them.
const MOVES_NEW: &str = indoc! {r#"
    {
      "unreleased": [],
      "releases": [
        {
          "version": "v1",
          "entries": [
            {"title": "first, reworded"},
            {"title": "second"},
            {"title": "new"},
            {"title": "third"},
            {"title": "fourth"}
          ]
        }
      ],
      "footer": "new"
    }
"#};

/// The window over the changelog's release with its data view on, settled.
fn moves_shown(dir: &Path) -> Host {
    let review = review_of(
        dir,
        &[("changelog.json", MOVES_OLD)],
        &[("changelog.json", MOVES_NEW)],
    );
    data_shown(review, "changelog.json")
}

/// The entry the data view selects, by the path its state reports.
fn selected_pointer(model: &Model) -> Option<String> {
    match model.data_state() {
        Some(DataState::Shown { pointer, .. }) => pointer,
        _ => None,
    }
}

/// The entry the data view selects, by its index.
fn selected_entry(model: &Model) -> Option<usize> {
    match model.data_state() {
        Some(DataState::Shown { entry, .. }) => Some(entry),
        _ => None,
    }
}

/// The entries moved unchanged show as one summary, folded, though a new entry stands among
/// them, after the containers they split and the values those still add, each once; the state
/// counts the moves.
#[test]
fn moved_entries_show_as_one_folded_summary() {
    let dir = tempfile::tempdir().unwrap();
    let host = moves_shown(dir.path());
    let model = host.model();
    let headers: Vec<String> = entry_headers(model)
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    assert_eq!(
        headers,
        [
            "/unreleased/0",
            "/releases/0/version",
            "/releases/0/entries/0",
            "/releases/0/entries/2",
            "/footer",
        ],
        "the plain entries"
    );
    let notes: Vec<&rows::Note> = model
        .rows
        .entries()
        .filter_map(|(_, row)| row.note())
        .collect();
    let summary: Vec<&&rows::Note> = notes
        .iter()
        .filter(|note| note.kind == rows::RowKind::DataGroup)
        .collect();
    assert_eq!(summary.len(), 1);
    assert_eq!(
        summary[0].text,
        "▸ 3 entries moved from /unreleased to /releases/0/entries"
    );
    assert!(
        notes
            .iter()
            .all(|note| note.kind != rows::RowKind::DataMoved),
        "the moves are folded"
    );
    let containers = notes
        .iter()
        .filter(|note| note.kind == rows::RowKind::DataContainer && note.tag.is_some())
        .count();
    assert_eq!(containers, 3, "each container once");
    assert!(
        model
            .rows
            .all_rows()
            .iter()
            .all(|row| !row.text().contains("second")),
        "no moved value shows"
    );
    assert_eq!(
        model.data_state(),
        Some(DataState::Shown {
            entries: 12,
            moves: 3,
            entry: 0,
            pointer: Some("/unreleased/0".to_owned()),
            text_only: 0,
        })
    );
}

/// `j` and `k` step over a folded summary as one entry, and through its moves once it is
/// expanded; Enter on it expands and folds it in place, and it stays expanded for the pair.
#[test]
fn enter_expands_and_folds_a_summary_of_moves() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = moves_shown(dir.path());
    for _ in 0..6 {
        host.present_current();
        host.dispatch(Action::NextHunk);
    }
    assert_eq!(
        selected_pointer(host.model()).as_deref(),
        Some("/releases/0/entries")
    );
    let summary = selected_entry(host.model());
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(
        selected_pointer(host.model()).as_deref(),
        Some("/releases/0/entries/2"),
        "the new entry among the moves stands after their summary"
    );
    host.present_current();
    host.dispatch(Action::PreviousHunk);
    assert_eq!(selected_entry(host.model()), summary, "back on the summary");

    host.present_current();
    host.dispatch(Action::Activate);
    lay_out(&mut host);
    let moved: Vec<String> = host
        .model()
        .rows
        .all_rows()
        .iter()
        .filter_map(rows::Row::note)
        .filter(|note| note.kind == rows::RowKind::DataMoved)
        .map(|note| note.text.clone())
        .collect();
    assert_eq!(
        moved,
        [
            "  /unreleased/1 → /releases/0/entries/1",
            "  /unreleased/2 → /releases/0/entries/3",
            "  /unreleased/3 → /releases/0/entries/4",
        ]
    );
    assert_eq!(
        selected_entry(host.model()),
        summary,
        "the summary stays selected"
    );
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(
        selected_pointer(host.model()).as_deref(),
        Some("/releases/0/entries/1")
    );
    host.present_current();
    host.dispatch(Action::PreviousHunk);
    host.present_current();
    host.dispatch(Action::Activate);
    lay_out(&mut host);
    assert!(
        host.model()
            .rows
            .all_rows()
            .iter()
            .filter_map(rows::Row::note)
            .all(|note| note.kind != rows::RowKind::DataMoved),
        "folded again"
    );

    // Expanded, it stays so when the data shows again for the same pair.
    host.present_current();
    host.dispatch(Action::Activate);
    host.present_current();
    host.dispatch(Action::ToggleData);
    host.present_current();
    host.dispatch(Action::ToggleData);
    host.settle();
    lay_out(&mut host);
    assert!(host.model().shows_data());
    assert!(
        host.model()
            .rows
            .all_rows()
            .iter()
            .filter_map(rows::Row::note)
            .any(|note| note.kind == rows::RowKind::DataMoved),
        "still expanded"
    );
}

#[test]
fn expanding_data_moves_keeps_a_match_in_its_entry() {
    let dir = tempfile::tempdir().unwrap();
    let path = "changelog.json";
    let moved_value = r#"{"title": "second footer_marker"}"#;
    let base = MOVES_OLD.replace(r#"{"title": "second"}"#, moved_value);
    let head = MOVES_NEW
        .replace(r#"{"title": "second"}"#, moved_value)
        .replace(r#""footer": "new""#, r#""footer": "footer_marker""#);
    let review = review_of(dir.path(), &[(path, &base)], &[(path, &head)]);
    let mut host = Host::open(review);
    host.update(|model| model.show_file(path));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::ToggleData);

    // Moves normally show only their paths, which the search skips.
    // Give this move a value row so expansion inserts a match before the footer.
    let mut completion = run_until(&mut host, |outcome| matches!(outcome, Outcome::DataRead(_)));
    let Outcome::DataRead(Some(read)) = completion.outcome.as_mut() else {
        panic!("the data read must succeed");
    };
    let entries = read.entries_mut();
    let moved = entries
        .iter()
        .position(|entry| entry.from.as_deref() == Some("/unreleased/1"))
        .unwrap();
    let summary = entries[moved].within.unwrap();
    entries[moved].shows = rows::EntryShows::Value {
        text: moved_value.to_owned(),
        chunks: Vec::new(),
    };
    host.complete(completion);
    host.settle();
    lay_out(&mut host);

    folder_search(&mut host, "footer_marker");
    let find = host.model().search_of(Mode::Diff).unwrap();
    assert_eq!(find.matches.len(), 1);
    let old_ordinal = find.current.unwrap();
    let found = host.model().current_match().expect("the changed footer");
    let before = found.row;
    let footer = host.model().rows.entry_at(before).unwrap();
    assert_eq!(
        host.model().data_entries().unwrap()[footer].pointer,
        "/footer"
    );

    host.update(|model| model.select_entry_at(summary));
    host.present_current();
    host.dispatch(Action::Activate);
    let model = host.model();
    let find = model.search_of(Mode::Diff).unwrap();
    assert_eq!(find.matches.len(), 2);
    assert_eq!(
        model.rows.entry_at(find.matches[old_ordinal].row),
        Some(moved)
    );
    let current = model.current_match().unwrap();
    assert_eq!(model.rows.entry_at(current.row), Some(footer));
    assert!(current.row > before);

    host.present_current();
    host.dispatch(Action::Activate);
    let current = host.model().current_match().unwrap();
    assert_eq!(current.row, before);
    assert_eq!(host.model().rows.entry_at(current.row), Some(footer));
}

/// Space in a data view whose moves fold under a summary marks nothing, since the summary
/// hides where each value went; once it is expanded, Space approves what the view shows.
#[test]
fn a_folded_summary_of_moves_keeps_the_data_view_unmarked() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = moves_shown(dir.path());
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let model = host.model();
    assert!(model.pending.is_empty(), "{}", model.status());
    assert_eq!(model.status(), "Not marked: moves are folded (Enter)");
    let summary = model
        .data_entries()
        .unwrap()
        .iter()
        .position(rows::DataEntry::summarizes)
        .unwrap();
    host.update(|model| model.select_entry_at(summary));
    host.present_current();
    host.dispatch(Action::Activate);
    lay_out(&mut host);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let model = host.model();
    assert!(!model.pending.is_empty(), "{}", model.status());
}

/// A review key held down since a press on the text marks nothing once the data view shows,
/// though the view acts on the same units.
#[test]
fn a_key_held_from_the_text_marks_nothing_in_the_data_view() {
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[("data.json", "{\"a\": 1}\n")],
        &[("data.json", "{\"a\": 2}\n")],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("data.json"));
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    // The data is read in the background while the text still shows, where Space is pressed;
    // the view shows before the key's next repeat, which no other key came between.
    host.dispatch(Action::ToggleData);
    lay_out(&mut host);
    assert!(
        !host.model().shows_data(),
        "the text shows until the data is read"
    );
    host.key(Action::ToggleApprove, false);
    let unit = host.model().hunk_units()[0];
    assert_eq!(
        host.model().pending.get(&unit),
        Some(&MarkVerdict::Accepted)
    );
    host.settle();
    lay_out(&mut host);
    assert!(host.model().shows_data());
    host.key(Action::ToggleApprove, true);
    let model = host.model();
    assert_ne!(
        model.pending.get(&unit),
        Some(&MarkVerdict::Unseen),
        "{}",
        model.status()
    );
    assert_eq!(status_text(model), "Not marked: key held down");
}

/// Enter on a move shows the text at its destination's hunk, here the unit that only
/// re-indents the moved lines.
#[test]
fn enter_on_a_move_jumps_to_its_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = moves_shown(dir.path());
    host.present_current();
    host.dispatch(Action::LastHunk);
    host.present_current();
    host.dispatch(Action::PreviousHunk);
    host.present_current();
    host.dispatch(Action::PreviousHunk);
    host.present_current();
    host.dispatch(Action::Activate);
    host.present_current();
    host.dispatch(Action::NextHunk);
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(
        selected_pointer(host.model()).as_deref(),
        Some("/releases/0/entries/3")
    );
    host.present_current();
    host.dispatch(Action::Activate);
    lay_out(&mut host);
    let model = host.model();
    assert!(!model.shows_data());
    // The moved lines are only re-indented in the text, so their hunk is the unit that says so.
    // It reads on between the changes beside it, without a header row, so its note, which the
    // file's header shows, says where it is.
    let hunk = model.hunk().unwrap();
    let note = &model.rows.hunk_notes[hunk];
    assert_eq!(
        (
            note.text.as_str(),
            note.header_tag(model.hunk_badge(hunk)).as_deref()
        ),
        ("L10–11", Some("reformatted only · auto-approved")),
        "the hunk of the lines the entry went to"
    );
    assert_eq!(model.status(), "");

    // `d` comes back to the move, its summary still expanded.
    host.present_current();
    host.dispatch(Action::ToggleData);
    host.settle();
    lay_out(&mut host);
    assert_eq!(
        selected_pointer(host.model()).as_deref(),
        Some("/releases/0/entries/3")
    );
    assert!(
        host.model().entry_screen_rows().is_some(),
        "the move shows, selected"
    );
}

/// The text of the selected hunk's rows, one line per row.
fn selected_hunk_text(model: &Model) -> String {
    let rows = model
        .rows
        .rows_on_screen(model.hunk_rows[model.hunk().unwrap()].clone());
    cells_in(model, rows)
        .map(|cell| cell.own_code())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Entries moved from one pretty-printed array into an empty sibling keep their lines in the
/// text, whose diff changes only the arrays' brackets: Enter on either move, once their summary
/// shows them, shows the hunk of the brackets of the array they went into.
#[test]
fn enter_on_a_move_the_text_keeps_finds_its_containers() {
    let old = indoc! {r#"
        {
          "draft": [
            "Fix login",
            "Fix export"
          ],
          "released": []
        }
    "#};
    let new = indoc! {r#"
        {
          "draft": [],
          "released": [
            "Fix login",
            "Fix export"
          ]
        }
    "#};
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(dir.path(), &[("data.json", old)], &[("data.json", new)]);
    let mut host = data_shown(review, "data.json");
    host.present_current();
    host.dispatch(Action::Activate);
    for (step, pointer) in [(1, "/released/0"), (2, "/released/1")] {
        for _ in 0..step {
            host.present_current();
            host.dispatch(Action::NextHunk);
        }
        assert_eq!(selected_pointer(host.model()).as_deref(), Some(pointer));
        host.present_current();
        host.dispatch(Action::Activate);
        lay_out(&mut host);
        let model = host.model();
        assert!(!model.shows_data(), "{pointer}: {}", model.status());
        assert!(
            selected_hunk_text(model).contains(r#""released": ["#),
            "{pointer}: {}",
            selected_hunk_text(model)
        );
        host.present_current();
        host.dispatch(Action::ToggleData);
        host.settle();
        lay_out(&mut host);
        assert!(host.model().shows_data());
        host.present_current();
        host.dispatch(Action::FirstHunk);
    }
}

/// Whether the data view shows the moves of an expanded summary.
fn shows_moves(model: &Model) -> bool {
    model
        .rows
        .all_rows()
        .iter()
        .filter_map(rows::Row::note)
        .any(|note| note.kind == rows::RowKind::DataMoved)
}

/// A summary expanded in one file stays expanded after one in another file is expanded too.
#[test]
fn expanded_moves_stay_so_in_each_file() {
    let dir = tempfile::tempdir().unwrap();
    let other = MOVES_NEW.replace(r#""footer": "new""#, r#""footer": "other""#);
    let review = review_of(
        dir.path(),
        &[("a.json", MOVES_OLD), ("b.json", MOVES_OLD)],
        &[("a.json", MOVES_NEW), ("b.json", &other)],
    );
    let mut host = data_shown(review, "a.json");
    let expand = |host: &mut Host| {
        for _ in 0..6 {
            host.present_current();
            host.dispatch(Action::NextHunk);
        }
        assert_eq!(
            selected_pointer(host.model()).as_deref(),
            Some("/releases/0/entries")
        );
        host.present_current();
        host.dispatch(Action::Activate);
        lay_out(host);
        assert!(shows_moves(host.model()));
    };
    expand(&mut host);
    host.update(|model| model.show_file("b.json"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    host.present_current();
    host.dispatch(Action::ToggleData);
    host.settle();
    lay_out(&mut host);
    assert!(!shows_moves(host.model()), "folded in the other file");
    expand(&mut host);
    host.update(|model| model.show_file("a.json"));
    host.settle();
    lay_out(&mut host);
    assert!(host.model().shows_data());
    assert!(
        shows_moves(host.model()),
        "still expanded in the first file"
    );
}

/// Enter on a member moved by renaming its key alone shows the hunk that changes the key, the
/// one line the text changes; with an unrelated change on the line of the object's opening
/// brace, it still does.
#[test]
fn enter_on_a_renamed_member_finds_its_key() {
    let old = indoc! {r#"
        {
          "draft":
            [17]
        }
    "#};
    let new = old.replace("draft", "released");
    let (host, text) = enter_on_first_entry(old, &new);
    assert_eq!(status_text(host.model()), "");
    assert!(text.contains(r#""released":"#), "{text}");

    let members = (0..10)
        .map(|at| format!(r#"  "m{at}": {at},"#))
        .collect::<Vec<_>>()
        .join("\n");
    let old = formatdoc! {r#"
        {{ "revision": 1,
        {members}
          "draft":
            [17]
        }}
    "#};
    let new = old
        .replace("draft", "released")
        .replace(r#""revision": 1"#, r#""revision": 2"#);
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(dir.path(), &[("data.json", &old)], &[("data.json", &new)]);
    let mut host = data_shown(review, "data.json");
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(selected_pointer(host.model()).as_deref(), Some("/released"));
    host.present_current();
    host.dispatch(Action::Activate);
    lay_out(&mut host);
    let text = selected_hunk_text(host.model());
    assert!(
        text.contains(r#""released":"#) && !text.contains("revision"),
        "{text}"
    );
}

/// Enter on an element of one of two arrays that only swapped names, which the text diff shows
/// as the two keys changed and nothing else, shows the hunk of the key of the array it went
/// into.
#[test]
fn enter_on_a_move_between_renamed_arrays_finds_their_keys() {
    let old = indoc! {r#"
        {
          "draft": [
            11,
            12,
            13
          ],
          "released": [
            21,
            22,
            23
          ]
        }
    "#};
    let new = old
        .replace("draft", "swap")
        .replace("released", "draft")
        .replace("swap", "released");
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(dir.path(), &[("data.json", old)], &[("data.json", &new)]);
    let mut host = data_shown(review, "data.json");
    while selected_pointer(host.model()).as_deref() != Some("/released") {
        let before = selected_entry(host.model());
        host.present_current();
        host.dispatch(Action::NextHunk);
        assert_ne!(
            selected_entry(host.model()),
            before,
            "no summary of the moves"
        );
    }
    host.present_current();
    host.dispatch(Action::Activate);
    host.present_current();
    host.dispatch(Action::NextHunk);
    assert_eq!(
        selected_pointer(host.model()).as_deref(),
        Some("/released/0")
    );
    host.present_current();
    host.dispatch(Action::Activate);
    lay_out(&mut host);
    let model = host.model();
    assert!(!model.shows_data(), "{}", model.status());
    let text = selected_hunk_text(model);
    assert!(text.contains(r#""released": ["#), "{text}");
}

/// Deleted text is struck through only while strikethrough is on: by default the deleted words
/// of a line shown once and a deleted file's name keep their red without a line through them.
#[test]
fn strikethrough_is_off_until_turned_on() {
    use crate::paint::Palette;
    use crate::paint::code::{At, code_cell};
    use crate::paint::files::tree_row;
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[("gone.txt", "old\n"), ("note.txt", "the quick brown fox\n")],
        &[("note.txt", "the slow brown fox\n")],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("note.txt"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    let struck = |model: &Model| {
        let palette = Palette::of(model);
        let words = screen_rows(model).any(|(index, row)| {
            row.cells()
                .filter(|cell| cell.kind == rows::RowKind::Edited && !cell.deleted.is_empty())
                .any(|cell| {
                    let at = At {
                        line: &row,
                        column: Column::Whole,
                    };
                    code_cell(
                        model,
                        &palette,
                        at,
                        crate::paint::code::frame(model, index, at.line),
                        cell,
                    )
                    .layers
                    .iter()
                    .flatten()
                    .any(|run| run.style.strikethrough)
                })
        });
        let tree = model.visible_tree();
        let name = (0..tree.len())
            .any(|position| tree_row(model, &palette, position).is_some_and(|row| row.struck));
        (words, name)
    };
    assert!(
        host.model()
            .rows
            .all_rows()
            .iter()
            .flat_map(rows::Row::cells)
            .any(|cell| cell.kind == rows::RowKind::Edited && !cell.deleted.is_empty()),
        "the reword shows once with its deleted word"
    );
    assert_eq!(struck(host.model()), (false, false), "off by default");
    host.update(|model| {
        let look = Look {
            strikethrough: true,
            ..model.settings.appearance.applied.clone()
        };
        model.apply_look(look, &[]);
    });
    lay_out(&mut host);
    assert_eq!(struck(host.model()), (true, true), "on, everywhere");
}

/// A note whose first line loses a word, and whose last line changes far below it, so the two
/// changes are hunks of their own.
const DELETION_OLD: &str = indoc! {"
    the quick brown fox
    1
    2
    3
    4
    5
    6
    7
    8
    last
"};

/// [`DELETION_OLD`] with the word deleted and the last line changed.
const DELETION_NEW: &str = indoc! {"
    the brown fox
    1
    2
    3
    4
    5
    6
    7
    8
    end
"};

/// With no line through it, deleted text in an approved hunk still stands out from the band it
/// sits on once another hunk is selected: its gray mark is a step from that band, in every
/// built-in theme.
#[test]
fn approved_deleted_text_stands_out_without_strikethrough() {
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[("note.txt", DELETION_OLD)],
        &[("note.txt", DELETION_NEW)],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("note.txt"));
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    host.update(|model| model.apply_approved(crate::config::Approved::Shown));
    lay_out(&mut host);
    assert_eq!(host.model().hunk().unwrap(), 1, "the next hunk is selected");
    let contrast = |one: crate::color::Rgba, other: crate::color::Rgba| {
        let (light, dark) = {
            let (a, b) = (one.luminance(), other.luminance());
            if a > b { (a, b) } else { (b, a) }
        };
        (light + 0.05) / (dark + 0.05)
    };
    let themes: Vec<String> = host
        .model()
        .settings
        .themes
        .iter()
        .map(|theme| theme.name.clone())
        .collect();
    for theme in themes {
        host.update(|model| {
            let look = crate::look::Look {
                theme: std::sync::Arc::new(model.find_theme(&theme).unwrap().clone()),
                ..model.settings.appearance.applied.clone()
            };
            model.apply_look(look, &[]);
        });
        lay_out(&mut host);
        let model = host.model();
        let (row, line) = screen_rows(model)
            .find(|(_, row)| {
                row.cells()
                    .any(|cell| cell.kind == rows::RowKind::Edited && !cell.deleted.is_empty())
            })
            .expect("the line shows once with its deleted word");
        let cell = line.cells().next().unwrap();
        // What the line stands on: the editor under the hunk's band, as the front ends draw it.
        let palette = crate::paint::Palette::of(model);
        let editor = palette.background.to_rgb();
        let band = crate::paint::code::frame(model, row, &line)
            .band(&palette)
            .map_or(editor, |band| crate::paint::composite(editor, band));
        let at = crate::paint::code::At {
            line: &line,
            column: Column::Whole,
        };
        let painted = crate::paint::code::code_cell(
            model,
            &palette,
            at,
            crate::paint::code::frame(model, row, at.line),
            cell,
        );
        let deleted = cell.deleted[0].start;
        let mark = painted
            .layers
            .iter()
            .flatten()
            .filter(|run| run.range.contains(&deleted))
            .find_map(|run| run.style.background)
            .expect("the deleted text has a mark");
        let (deleted_behind, kept_behind) = (crate::paint::composite(band, mark), band);
        assert!(
            contrast(deleted_behind, kept_behind) >= 1.1,
            "{theme}: {deleted_behind:?} on {kept_behind:?}"
        );
    }
}

/// Generates a file with `count` lines where `edited` lines carry `tag`.
fn numbered_lines(count: usize, edited: &[usize], tag: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    for line in 0..count {
        if edited.contains(&line) {
            writeln!(out, "let v{line} = {tag};").unwrap();
        } else {
            writeln!(out, "let v{line} = 0;").unwrap();
        }
    }
    out
}

#[test]
fn an_offloaded_picker_hit_respects_the_landing_and_focus() {
    for line_hit in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let base = numbered_lines(1_600, &[], "0");
        let head = numbered_lines(1_600, &[10, 800, 1_550], "unique_hit");
        let review = review_of(
            dir.path(),
            &[("a.rs", "fn a() {}\n"), ("big.rs", &base)],
            &[("a.rs", "fn a() { a(); }\n"), ("big.rs", &head)],
        );
        let mut host = Host::open_with(review, whole_file());
        host.update(|model| model.show_file("a.rs"));
        let (action, query) = if line_hit {
            (Action::SearchContent, "unique_hit")
        } else {
            (Action::FindFiles, "big.rs")
        };
        host.dispatch(action);
        host.update(|model| model.edit_field(Field::PickerQuery, query));
        host.settle();
        let hit = &host.model().picker.as_ref().unwrap().entries()[0];
        assert_eq!(hit.path, "big.rs");
        assert_eq!(hit.line.is_some(), line_hit);
        host.present_current();
        host.dispatch(Action::PickerOpen);
        assert!(host.model().layout_pending_initial());
        assert_eq!(host.model().mode, Mode::Diff);
        if line_hit {
            host.present_current();
            host.dispatch(Action::FocusTree);
        }
        host.settle();
        assert_eq!(host.model().shown_file(), Some("big.rs"));
        assert_eq!(host.model().hunk(), Some(0));
        assert_eq!(
            host.model().mode,
            if line_hit { Mode::Tree } else { Mode::Diff }
        );
    }
}

/// Large files and large folders offload their diff layout to `Lane::Selected` and install rows
/// and hunk action targets together at publication, matching a synchronous build.
#[test]
fn large_view_layout_offloads_and_publishes_rows_and_targets_together() {
    let dir = tempfile::tempdir().unwrap();
    let base_big = numbered_lines(1_600, &[], "0");
    let head_big = numbered_lines(1_600, &[10, 800, 1_550], "1");
    let mut base_files: Vec<(String, String)> = vec![
        ("small.rs".to_owned(), "fn a() {}\n".to_owned()),
        ("big.rs".to_owned(), base_big),
    ];
    let mut head_files: Vec<(String, String)> = vec![
        ("small.rs".to_owned(), "fn a() { let _ = 1; }\n".to_owned()),
        ("big.rs".to_owned(), head_big),
    ];
    for idx in 0..16 {
        let path = format!("many/f{idx:02}.rs");
        base_files.push((path.clone(), format!("fn f{idx}() -> i32 {{ 0 }}\n")));
        head_files.push((path, format!("fn f{idx}() -> i32 {{ 1 }}\n")));
    }
    let base_refs: Vec<(&str, &str)> = base_files
        .iter()
        .map(|(path, content)| (path.as_str(), content.as_str()))
        .collect();
    let head_refs: Vec<(&str, &str)> = head_files
        .iter()
        .map(|(path, content)| (path.as_str(), content.as_str()))
        .collect();
    let review = review_of(dir.path(), &base_refs, &head_refs);
    let mut host = Host::open_with(review, whole_file());

    // Switch to the small file first (synchronous, immediate).
    host.update(|model| model.show_file("small.rs"));
    assert_ne!(host.model().rows.row_count(), 0);
    assert_ne!(host.model().hunk_rows.len(), 0);
    assert_eq!(host.model().laid_out_file(), Some("small.rs"));

    // Switching to the 1,600-line file clears stale rows and spawns a `Lane::Selected` layout job.
    host.update(|model| model.show_file("big.rs"));
    assert!(
        host.model().rows.is_empty(),
        "stale rows clear while the large file lays out"
    );
    assert!(
        host.model().hunk_rows.is_empty(),
        "stale action targets clear with rows"
    );
    assert_eq!(host.model().laid_out_file(), None);
    assert!(host.model().busy());
    let header = |model: &Model| header_in_cells(model, 120.0);
    assert_eq!(
        header(host.model()),
        None,
        "an offloaded file stays blank in the header until its rows land"
    );
    assert_eq!(
        crate::paint::header::no_file(host.model()),
        "",
        "waiting for an offloaded file never says no file is selected"
    );
    let layout_job = host
        .jobs
        .iter()
        .position(|job| job.lane() == super::pool::Lane::Selected)
        .expect("a Lane::Selected layout job was queued");
    let job = host.jobs.remove(layout_job).unwrap();
    let completion = job.run();
    assert!(matches!(*completion.outcome, Outcome::LaidOut(_)));
    host.complete(completion);

    // Before publication (`draw`), neither rows nor hunk targets install.
    assert!(host.model().publishes());
    assert_eq!(host.model().rows.row_count(), 0);
    assert_eq!(host.model().hunk_rows.len(), 0);

    // At publication, rows and hunk targets install atomically together.
    host.draw();
    let model = host.model();
    assert_eq!(model.selected.as_deref(), Some("big.rs"));
    assert_eq!(model.rows.hunks.len(), 3);
    assert_eq!(model.hunk_rows.len(), 3);
    assert_eq!(model.hunk_rows, super::hunk_rows(&model.rows));
    assert_ne!(model.rows.row_count(), 0);
    assert_eq!(model.laid_out_file(), Some("big.rs"));

    // Moving the tree cursor onto the 16-file folder also offloads to `Lane::Selected`.
    let many = folder_at(host.model(), "many");
    host.update(|model| model.tree_move_to(many));
    assert_eq!(host.model().folder(), Some("many"));
    assert_eq!(host.model().rows.row_count(), 0);
    assert_eq!(host.model().hunk_rows.len(), 0);
    assert_eq!(
        header(host.model()),
        None,
        "an offloaded folder never reports zero files before its rows land"
    );
    assert_eq!(crate::paint::header::no_file(host.model()), "");
    let laid_out = run_until(&mut host, |outcome| matches!(outcome, Outcome::LaidOut(_)));
    host.complete(laid_out);
    assert!(host.model().publishes());
    assert_eq!(host.model().rows.row_count(), 0);
    host.draw();
    assert_eq!(
        host.model().laid_out_file(),
        None,
        "a folder's diff is no file's"
    );
    assert_eq!(host.model().rows.files.len(), 16);
    assert_eq!(host.model().hunk_rows.len(), 16);
    assert_eq!(host.model().hunk_rows, super::hunk_rows(&host.model().rows));
    let shown = header(host.model()).expect("the header shows once the folder is laid out");
    assert_eq!(shown.path, "many/f00.rs");
}

/// The file header of `model` fitted to `budget` cells, with gaps of a cell.
fn header_in_cells(model: &Model, budget: f32) -> Option<crate::paint::header::FileHeader> {
    let room = crate::paint::Room {
        budget,
        cell: 1.0,
        gap: 1.0,
    };
    let palette = crate::paint::Palette::of(model);
    crate::paint::header::file_header(model, &palette, room, 1.0, 0.0, display::cells)
}

/// A background layout completion is rejected if ANY dimension of its full request key changed
/// before publication: file, folds, width, layout or generation.
#[test]
fn stale_layout_is_rejected_on_every_key_dimension_at_publication() {
    let dir = tempfile::tempdir().unwrap();
    let base_big = numbered_lines(1_600, &[], "0");
    let head_big = numbered_lines(1_600, &[10, 800, 1_550], "1");
    let mut cfg = whole_file();
    cfg.appearance.applied.wrap = true;
    cfg.appearance.applied.layout = crate::config::DiffLayout::Unified;
    let review = review_of(
        dir.path(),
        &[("small.rs", "fn a() {}\n"), ("big.rs", &base_big)],
        &[("small.rs", "fn a() { 1 }\n"), ("big.rs", &head_big)],
    );
    let mut host = Host::open_with(review, cfg);
    host.update(|model| model.show_file("big.rs"));
    host.settle();
    lay_out(&mut host);
    host.settle();
    assert_eq!(host.model().rows.hunks.len(), 3);

    // Helper: capture an in-flight `LaidOut` completion for `big.rs` and run it off the UI thread.
    let start_big_rebuild = |host: &mut Host| -> Completion {
        host.update(Model::rebuild);
        run_until(host, |outcome| matches!(outcome, Outcome::LaidOut(_)))
    };

    // 1. File changed before completion lands: stale `big.rs` layout must not overwrite `small.rs`.
    let stale_file = start_big_rebuild(&mut host);
    host.update(|model| model.show_file("small.rs"));
    assert_eq!(host.model().rows.files[0].path, "small.rs");
    host.complete(stale_file);
    host.draw();
    assert_eq!(host.model().selected.as_deref(), Some("small.rs"));
    assert_eq!(host.model().rows.files[0].path, "small.rs");

    // Return to `big.rs` and settle.
    host.update(|model| model.show_file("big.rs"));
    host.settle();
    assert_eq!(host.model().rows.files[0].path, "big.rs");

    // 2. Folds changed before completion lands: folding hunk 0 invalidates the unfolded layout.
    let stale_folds = start_big_rebuild(&mut host);
    let unit0 = host.model().rows.hunks[0].unit;
    host.update(|model| {
        model.folds.units.insert(unit0);
    });
    let ptr_before = Arc::as_ptr(&host.model().rows);
    host.complete(stale_folds);
    assert!(!host.model().publishes(), "stale folded layout is rejected");
    host.draw();
    assert_eq!(Arc::as_ptr(&host.model().rows), ptr_before);
    host.update(|model| {
        model.folds.units.remove(&unit0);
    });

    // 3. Width changed while staged in `waiting`, before publication: rejected at `publish()`.
    let stale_width = start_big_rebuild(&mut host);
    host.complete(stale_width);
    assert!(
        host.model().publishes(),
        "matching layout stages in waiting"
    );
    let narrow = Geometry {
        diff_list: 24.0,
        ..fixed_window()
    };
    host.update(|model| {
        model.geometry = narrow;
    });
    let expected_wrap = host.model().wrap_room_for(false);
    host.draw();
    // Publication rejected the stale width and queued a rebuild for the narrow width.
    assert_ne!(host.model().rows.wrapped, expected_wrap);
    host.settle();
    assert_eq!(host.model().rows.wrapped, expected_wrap);

    // 4. Layout (presentation) changed while staged in `waiting`: rejected at `publish()`.
    let stale_layout = start_big_rebuild(&mut host);
    host.complete(stale_layout);
    assert!(host.model().publishes());
    host.update(|model| {
        model.presented.layout = crate::config::DiffLayout::SideBySide;
    });
    host.draw();
    assert_ne!(
        host.model().rows.presentation.layout,
        crate::config::DiffLayout::SideBySide
    );
    host.settle();
    assert_eq!(
        host.model().rows.presentation.layout,
        crate::config::DiffLayout::SideBySide
    );

    // 5. Generation (`shown`) changed while staged in `waiting`: rejected at `publish()`, clearing
    //    stale rows while the new generation lays out.
    let stale_gen = start_big_rebuild(&mut host);
    host.complete(stale_gen);
    assert!(host.model().publishes());
    host.update(|model| {
        model.shown += 1;
    });
    host.draw();
    assert!(
        host.model().rows.is_empty() && host.model().hunk_rows.is_empty(),
        "stale generation layout is rejected and never installed"
    );
    host.settle();
    assert_eq!(host.model().rows.hunks.len(), 3);
    assert_eq!(host.model().hunk_rows.len(), 3);
}

/// Background `TextsRead` for files not shown in the diff must not rebuild the selected view.
#[test]
fn unrelated_background_texts_read_does_not_rebuild_selected_view() {
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")],
        &[("a.rs", "fn a() { 1 }\n"), ("b.rs", "fn b() { 2 }\n")],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("a.rs"));
    host.settle();
    let rows_ptr = Arc::as_ptr(&host.model().rows);
    let b_oid = host
        .model()
        .view()
        .unwrap()
        .diff()
        .files
        .iter()
        .find(|file| file.display_path() == "b.rs")
        .and_then(|file| file.new.as_ref())
        .unwrap()
        .oid
        .clone();
    let completion = Completion {
        subject: Subject::Always(super::effects::Because::Content),
        outcome: Box::new(Outcome::TextsRead(super::effects::TextsRead {
            asked: vec![b_oid.clone()],
            texts: HashMap::from([(b_oid, Arc::new(rows::FullText::new("fn b() { 2 }\n")))]),
            urgent: false,
        })),
    };
    host.complete(completion);
    assert_eq!(
        Arc::as_ptr(&host.model().rows),
        rows_ptr,
        "unrelated TextsRead leaves selected rows untouched"
    );
}

/// Space on a large folder whose offloaded layout has not landed yet must approve nothing and say
/// why on the status line; once the folder view installs, Space approves the installed folder.
#[test]
fn space_on_a_loading_folder_approves_nothing_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let mut base_files = vec![("small.rs".to_owned(), "fn s() {}\n".to_owned())];
    let mut head_files = vec![("small.rs".to_owned(), "fn s() { 1 }\n".to_owned())];
    for index in 0..16 {
        base_files.push((
            format!("many/f{index:02}.rs"),
            format!("fn f{index}() {{}}\n"),
        ));
        head_files.push((
            format!("many/f{index:02}.rs"),
            format!("fn f{index}() {{ {index} }}\n"),
        ));
    }
    let base_refs: Vec<(&str, &str)> = base_files
        .iter()
        .map(|(path, content)| (path.as_str(), content.as_str()))
        .collect();
    let head_refs: Vec<(&str, &str)> = head_files
        .iter()
        .map(|(path, content)| (path.as_str(), content.as_str()))
        .collect();
    let review = review_of(dir.path(), &base_refs, &head_refs);
    let mut host = Host::open(review);
    host.update(|model| model.show_file("small.rs"));
    host.settle();

    // Move onto the 16-file folder; its layout offloads and clears the diff pane.
    let many = folder_at(host.model(), "many");
    host.update(|model| model.tree_move_to(many));
    assert_eq!(host.model().folder(), Some("many"));
    assert_eq!(host.model().rows.row_count(), 0);
    assert_eq!(host.model().hunk_rows.len(), 0);

    // Pressing Space before the folder layout lands approves nothing and explains why.
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(
        host.model().pending.is_empty(),
        "Space on a blank loading folder must not mark anything pending"
    );
    assert!(
        host.model().saves.is_empty() && !host.model().saving,
        "Space on a blank loading folder must not queue a save"
    );
    assert!(
        host.model().status().contains("loading"),
        "status should explain why the folder was not marked: {}",
        host.model().status()
    );

    // Entering the diff pane while the folder is still blank also refuses marks and navigation.
    host.dispatch(Action::SwitchPane);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(host.model().pending.is_empty());
    assert!(host.model().saves.is_empty() && !host.model().saving);
    host.dispatch(Action::NextHunk);
    assert!(
        host.model().status().contains("loading"),
        "navigation on a blank loading diff should say it is still loading: {}",
        host.model().status()
    );

    // Once the folder layout installs, Space in the tree approves all 16 files' units.
    host.dispatch(Action::FocusTree);
    host.settle();
    assert_eq!(host.model().rows.files.len(), 16);
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert_eq!(
        host.model().pending.len(),
        16,
        "Space approves the installed folder once its layout has landed"
    );
    host.settle();
    assert_eq!(host.model().totals(), (16, 17));
}

/// Leaving a review buffer with Esc while a live capture's offloaded layout is still running
/// cancels the pending buffer restoration so the late completion never reopens the buffer.
#[test]
fn leaving_buffer_while_capture_layout_runs_does_not_reopen_it() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    let base_big = numbered_lines(1_600, &[], "0");
    std::fs::write(repo.join("big.rs"), &base_big).unwrap();
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "base"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    std::fs::write(repo.join("big.rs"), numbered_lines(1_600, &[10, 800], "1")).unwrap();

    let loaded = crate::launch::open_checkout(
        &dir.path().join("data"),
        review_core::Repo::discover(&repo).unwrap(),
    )
    .unwrap();
    let mut host = Host::open_loaded(loaded, whole_file());
    host.settle();
    lay_out(&mut host);
    host.settle();
    host.dispatch(Action::SwitchPane);
    host.present_current();
    host.dispatch(Action::FirstHunk);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    assert_eq!(host.model().mode, Mode::Buffer);
    assert!(host.model().buffer.is_some());

    // Trigger a live capture; once the capture publishes, `keep_place` offloads `big.rs`.
    std::fs::write(
        repo.join("big.rs"),
        numbered_lines(1_600, &[10, 800, 1_550], "2"),
    )
    .unwrap();
    host.update(Model::changed);
    let captured = run_until(&mut host, |outcome| matches!(outcome, Outcome::Captured(_)));
    host.complete(captured);
    host.draw();
    assert!(
        host.jobs
            .iter()
            .any(|job| job.lane() == super::pool::Lane::Selected),
        "capture of large file offloads its layout"
    );

    // Reviewer presses Esc before the offloaded layout finishes.
    host.present_current();
    host.dispatch(Action::Dismiss);
    assert_eq!(host.model().mode, Mode::Diff);

    // Finishing the capture layout must NOT yank focus back into the buffer.
    host.settle();
    assert_eq!(
        host.model().mode,
        Mode::Diff,
        "late capture layout must not reopen a buffer the reviewer left"
    );
    assert!(host.model().buffer.is_none());

    // Conversely, staying in the buffer through a capture still restores it once layout lands.
    host.present_current();
    host.dispatch(Action::FirstHunk);
    host.present_current();
    host.dispatch(Action::ToggleBuffer);
    assert_eq!(host.model().mode, Mode::Buffer);
    std::fs::write(
        repo.join("big.rs"),
        numbered_lines(1_600, &[10, 800, 1_550], "3"),
    )
    .unwrap();
    host.update(Model::changed);
    host.settle();
    assert_eq!(host.model().mode, Mode::Buffer);
    assert!(host.model().buffer.is_some());
}

/// A fast mark save finishing before a large diff's offloaded layout publishes must not cancel the
/// deferred advance to the next unreviewed hunk, while explicit reviewer movement must cancel it.
#[test]
fn fast_save_does_not_cancel_advance_after_approving_a_large_diff_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let base_big = numbered_lines(1_600, &[], "0");
    let head_big = numbered_lines(1_600, &[10, 800, 1_550], "1");
    let review = review_of(
        dir.path(),
        &[("big.rs", &base_big)],
        &[("big.rs", &head_big)],
    );
    let mut host = Host::open_with(review, whole_file());
    host.settle();
    lay_out(&mut host);
    host.settle();
    host.dispatch(Action::SwitchPane);
    assert_eq!(host.model().rows.hunks.len(), 3);
    assert_eq!(host.model().hunk().unwrap(), 0);

    // Approve hunk 0: queues both a mark save and an offloaded layout.
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(host.model().saving);
    assert!(host.model().busy());

    // Let the mark save finish BEFORE the layout job runs (`mark_saved` calls `rebuild_in_place`).
    let save_idx = host
        .jobs
        .iter()
        .position(|job| job.lane() != super::pool::Lane::Selected)
        .expect("mark save job queued");
    let save = host.jobs.remove(save_idx).unwrap().run();
    assert!(matches!(*save.outcome, Outcome::Marked(_)));
    host.complete(save);

    // Once the layout publishes, the cursor must still advance to hunk 1.
    host.settle();
    assert_eq!(
        host.model().hunk().unwrap(),
        1,
        "fast save must not cancel the advance to the next unreviewed hunk"
    );

    // If the reviewer explicitly moves before the offloaded layout publishes, the pending advance
    // is cancelled and the late completion must not override their navigation.
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let save_idx = host
        .jobs
        .iter()
        .position(|job| job.lane() != super::pool::Lane::Selected)
        .expect("second mark save job queued");
    let save = host.jobs.remove(save_idx).unwrap().run();
    assert!(matches!(*save.outcome, Outcome::Marked(_)));
    host.complete(save);
    host.dispatch(Action::PreviousHunk);
    assert_eq!(host.model().hunk().unwrap(), 0);
    host.settle();
    assert_eq!(
        host.model().hunk().unwrap(),
        0,
        "explicit navigation must cancel pending advance after approval"
    );
}

/// Resetting the approved hunk before its layout lands keeps the cursor on that hunk.
#[test]
fn resetting_a_hunk_cancels_the_pending_approval_advance() {
    let dir = tempfile::tempdir().unwrap();
    let base = numbered_lines(1_600, &[], "0");
    let head = numbered_lines(1_600, &[10, 800, 1_550], "1");
    let review = review_of(dir.path(), &[("big.rs", &base)], &[("big.rs", &head)]);
    let mut host = Host::open_with(review, whole_file());
    host.settle();
    lay_out(&mut host);
    host.settle();
    host.dispatch(Action::FocusDiff);
    assert_eq!(host.model().rows.hunks.len(), 3);
    assert_eq!(host.model().hunk().unwrap(), 0);

    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    assert!(host.model().selected_layout.has_active());
    host.review_frame();
    host.dispatch(Action::ResetReview);
    let unit = host.model().rows.hunks[0].unit;
    assert_eq!(host.model().pending.get(&unit), Some(&MarkVerdict::Unseen));
    host.settle();
    assert!(host.model().hunk_open(0));
    assert_eq!(
        host.model().hunk().unwrap(),
        0,
        "the reopened hunk stays selected"
    );
}

fn large_json(value: u8) -> String {
    let entries = (0..1_600)
        .map(|index| format!(r#"  "k{index:04}": {value}"#))
        .collect::<Vec<_>>()
        .join(",\n");
    indoc::formatdoc! {"
        {{
        {entries}
        }}
    "}
}

/// A frame drawn before the text layout lands keeps the pending unwrapped request.
#[test]
fn frame_does_not_cancel_unwrapped_text_while_data_rows_are_installed() {
    let dir = tempfile::tempdir().unwrap();
    let old_json = large_json(0);
    let new_json = large_json(1);
    let review = review_of(
        dir.path(),
        &[("data.json", &old_json)],
        &[("data.json", &new_json)],
    );
    let mut cfg = whole_file();
    cfg.appearance.applied.wrap = false;
    let mut host = Host::open_with(review, cfg);
    lay_out(&mut host);
    host.settle();
    host.dispatch(Action::FocusDiff);
    host.dispatch(Action::ToggleData);
    host.settle();
    assert!(host.model().shows_data());
    assert!(host.model().rows.wrapped.is_some());

    host.dispatch(Action::ToggleData);
    assert!(host.model().selected_layout.has_active());
    host.model().data.view_builds.set(0);
    host.draw();
    lay_out(&mut host);
    assert!(host.model().shows_data());
    assert_eq!(
        host.model().data.view_builds.get(),
        0,
        "the frame uses the requested text view's wrap mode"
    );
    host.update(Model::rebuild);
    let completion = run_until(&mut host, |outcome| matches!(outcome, Outcome::LaidOut(_)));
    host.complete(completion);
    assert!(
        host.model().publishes_layout(),
        "the original text layout is ready to publish"
    );
    host.draw();
    assert!(!host.model().shows_data());
    assert_eq!(host.model().rows.wrapped, None);
}

/// Synchronous layouts build no async staleness key/stamp, and structured files build `data_view`
/// at most once per layout request.
#[test]
fn synchronous_and_structured_layouts_do_not_duplicate_request_work() {
    let dir = tempfile::tempdir().unwrap();
    let old_json = large_json(0);
    let new_json = large_json(1);
    let review = review_of(
        dir.path(),
        &[("small.rs", "fn a() {}\n"), ("data.json", &old_json)],
        &[("small.rs", "fn a() { 1 }\n"), ("data.json", &new_json)],
    );
    let mut host = Host::open(review);
    host.update(|model| model.show_file("small.rs"));
    host.settle();

    // Rebuilding a synchronous file must construct zero async request keys/stamps.
    host.model().selected_layout.key_builds.set(0);
    host.update(Model::rebuild);
    assert_eq!(
        host.model().selected_layout.key_builds.get(),
        0,
        "synchronous layouts must not build an async layout key"
    );

    // Turning on data view for a large structured file computes `data_view` once per request.
    host.update(|model| model.show_file("data.json"));
    host.settle();
    host.dispatch(Action::ToggleData);
    host.settle();
    assert!(host.model().shows_data());
    host.model().data.view_builds.set(0);
    host.update(Model::rebuild);
    assert_eq!(
        host.model().data.view_builds.get(),
        1,
        "structured layout request must call data_view only once"
    );
    host.settle();
    assert!(host.model().shows_data());
    host.update(Model::rebuild);
    host.update(|model| {
        model.folds.context += 1;
        model.rebuild();
    });
    host.model().data.view_builds.set(0);
    let completion = run_until(&mut host, |outcome| matches!(outcome, Outcome::LaidOut(_)));
    host.complete(completion);
    assert_eq!(
        host.model().data.view_builds.get(),
        0,
        "starting the queued layout reuses its prepared data view"
    );
    host.settle();
    assert!(host.model().shows_data());
}

const MOVE_SOURCE: &str = "let source_context = 0;\n";
const MOVE_TARGET: &str = "let target_context = 1;\n";
const MOVE_CODE: &str = indoc! {"
    let key = record(0);
    let value = lookup(key);
    store(key, value);
"};

fn move_block(repo: &Path, code: &str) {
    std::fs::write(repo.join("source.txt"), MOVE_SOURCE).unwrap();
    std::fs::write(repo.join("target.txt"), [MOVE_TARGET, code].concat()).unwrap();
}

fn moved_capture_of(dir: &Path, code: &str) -> (Host, std::path::PathBuf) {
    let before = [MOVE_SOURCE, code].concat();
    let files = [("source.txt", before.as_str()), ("target.txt", MOVE_TARGET)];
    let (review, repo) = worktree_review_of(dir, &files, &files);
    let mut host = Host::open(review);
    move_block(&repo, code);
    capture_before_moves(&mut host);
    (host, repo)
}

fn moved_capture(dir: &Path) -> (Host, std::path::PathBuf) {
    let (mut host, repo) = moved_capture_of(dir, MOVE_CODE);
    host.update(|model| model.show_file("target.txt"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    (host, repo)
}

fn capture_before_moves(host: &mut Host) {
    host.update(|model| model.capture(false));
    let capture = run_until(host, |outcome| matches!(outcome, Outcome::Captured(_)));
    host.complete(capture);
    host.draw();
}

#[test]
fn the_diff_shows_before_move_annotations_publish() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = moved_capture(dir.path());
    assert!(bar(host.model()).contains("finding moves and copies…"));
    assert!(selected_text(host.model()).contains("lookup(key)"));
    assert_eq!(host.model().view().unwrap().moves(), []);
    assert!(
        host.model()
            .view()
            .unwrap()
            .diff()
            .units
            .iter()
            .all(|unit| !unit.moved)
    );

    let history = Arc::clone(&host.model().snapshot.as_ref().unwrap().history);
    let moves = run_until(&mut host, |outcome| matches!(outcome, Outcome::Moves(_)));
    host.complete(moves);
    assert!(bar(host.model()).contains("finding moves and copies…"));
    assert_eq!(host.model().view().unwrap().moves(), []);

    host.draw();
    assert_eq!(host.model().view().unwrap().moves().len(), 1);
    assert!(Arc::ptr_eq(
        &history,
        &host.model().snapshot.as_ref().unwrap().history
    ));
    assert!(
        host.model()
            .view()
            .unwrap()
            .diff()
            .units
            .iter()
            .any(|unit| unit.moved)
    );
    assert!(!bar(host.model()).contains("finding moves and copies…"));
    host.settle();
}

#[test]
fn move_publication_preserves_a_mark_saved_while_pending() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = moved_capture(dir.path());
    let unit = host.model().view().unwrap().units_of_file("target.txt")[0];
    host.review_frame();
    host.dispatch(Action::ToggleApprove);
    let saved = host.run_newest_job();
    assert!(matches!(*saved.outcome, Outcome::Marked(_)));
    host.complete(saved);
    assert!(host.model().moves.running);
    assert!(bar(host.model()).contains("finding moves and copies…"));
    assert!(
        host.model()
            .view()
            .unwrap()
            .state(unit)
            .unwrap()
            .is_reviewed()
    );

    let record = host.model().view().unwrap().record().unwrap().clone();
    assert!(
        !host
            .review
            .dir()
            .analysis(&record.base, &record.head)
            .exists()
    );

    host.settle();
    let view = host.model().view().unwrap();
    assert_eq!(view.moves().len(), 1);
    assert!(view.state(unit).unwrap().is_reviewed());
    assert!(!view.is_provisional());
    let complete =
        review_core::analysis::analyze(host.review.snapshots(), &record.base, &record.head)
            .unwrap();
    assert_eq!(view.analysis(), Some(&complete));
    let reopened = Review::load(&dir.path().join("data"), host.review.key()).unwrap();
    assert_eq!(
        reopened.cached_analysis(&record).as_deref(),
        Some(&complete)
    );
}

#[test]
fn a_superseded_move_result_never_annotates_the_new_capture() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = moved_capture(dir.path());
    let stale = run_until(&mut host, |outcome| matches!(outcome, Outcome::Moves(_)));
    std::fs::write(
        repo.join("target.txt"),
        indoc! {"
        let target_context = 1;
        prepare_different_item();
        update_different_entry();
        finish_different_record();
    "},
    )
    .unwrap();
    capture_before_moves(&mut host);
    let current = host.model().view().unwrap().diff().head.clone();
    host.complete(stale);
    host.draw();

    assert_eq!(host.model().view().unwrap().diff().head, &current);
    assert_eq!(host.model().view().unwrap().moves(), []);
    assert!(bar(host.model()).contains("finding moves and copies…"));
    host.settle();
    assert_eq!(host.model().view().unwrap().moves(), []);
    assert!(!bar(host.model()).contains("finding moves and copies…"));
}

#[test]
fn a_superseded_cache_job_leaves_the_newer_provisional_analysis() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, repo) = moved_capture(dir.path());
    let first = run_until(&mut host, |outcome| matches!(outcome, Outcome::Moves(_)));
    host.settle();
    host.complete(first);
    host.draw();
    let stale_write = host.jobs.pop_front().unwrap();

    move_block(&repo, &[MOVE_CODE, "record_extra_item();\n"].concat());
    capture_before_moves(&mut host);
    host.settle();
    let view = host.model().view().unwrap();
    assert!(view.is_provisional());
    let draft = view.history().draft(view.number()).unwrap();
    let path = host.review.dir().provisional_analysis();
    let newer = std::fs::read(&path).unwrap();
    let reopened = Review::load(&dir.path().join("data"), host.review.key()).unwrap();
    assert!(reopened.cached_completion(draft).is_some());

    assert!(matches!(*stale_write.run().outcome, Outcome::MovesCached));
    assert_eq!(std::fs::read(path).unwrap(), newer);
}

#[test]
fn a_move_read_failure_leaves_the_diff_visible() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = moved_capture(dir.path());
    let mut moves = run_until(&mut host, |outcome| matches!(outcome, Outcome::Moves(_)));
    let Outcome::Moves(result) = &mut *moves.outcome else {
        panic!("the move job just ran");
    };
    let base = host.model().view().unwrap().diff().base.clone();
    result.result = Err(review_core::Error::MissingObjects(vec![base]));
    host.complete(moves);
    host.draw();

    assert!(bar(host.model()).contains("move analysis unavailable"));
    assert!(selected_text(host.model()).contains("lookup(key)"));
    assert_eq!(host.model().view().unwrap().moves(), []);
    assert!(
        host.logged
            .iter()
            .any(|line| line.contains("move analysis unavailable"))
    );
    let before = host.model().view().unwrap().diff().head.clone();
    host.present_current();
    host.dispatch(Action::Refresh);
    assert!(bar(host.model()).contains("finding moves and copies…"));
    host.settle();
    assert_eq!(host.model().view().unwrap().diff().head, &before);
    assert!(has_move_rows(&host));
    assert!(host.model().move_status().is_none());
}

fn has_move_rows(host: &Host) -> bool {
    host.model()
        .rows
        .all_rows()
        .iter()
        .any(|row| row.kind() == crate::rows::RowKind::Moved)
}

#[test]
fn an_offloaded_draft_layout_cannot_land_after_moves_publish() {
    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = moved_capture_of(dir.path(), &numbered_lines(1_600, &[], "0"));
    let mut layout = None;
    let mut moves = None;
    while layout.is_none() || moves.is_none() {
        let completion = host.run_job();
        match *completion.outcome {
            Outcome::LaidOut(_) => layout = Some(completion),
            Outcome::Moves(_) => moves = Some(completion),
            _ => host.complete(completion),
        }
    }
    assert_eq!(host.model().rows.all_rows(), []);
    assert!(bar(host.model()).contains("finding moves and copies…"));

    host.complete(moves.unwrap());
    host.draw();
    assert!(host.model().move_status().is_none());
    host.complete(layout.unwrap());
    host.draw();
    assert_eq!(
        host.model().rows.all_rows(),
        [],
        "the held draft rows were installed"
    );
    host.settle();
    assert!(has_move_rows(&host));
    assert!(host.model().move_status().is_none());
}

/// Changing the presentation keeps a search match the cursor is on, a line rather than its
/// hunk.
#[test]
fn a_presentation_change_keeps_the_search_match() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = Host::open(demo(dir.path()));
    host.update(|model| model.show_file("src/engine.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    lay_out(&mut host);
    host.present_current();
    host.dispatch(Action::OpenFind);
    host.update(|model| model.edit_field(Field::Find, "balance"));
    host.update(|model| model.submit_field(Field::Find));
    let current = |host: &Host| host.model().find.as_ref().and_then(|find| find.current);
    assert!(current(&host).is_some());
    host.present_current();
    host.dispatch(Action::ToggleView);
    lay_out(&mut host);
    assert!(current(&host).is_some(), "the match stays");
    assert!(matches!(host.model().cursor.on, cursor::On::Line(_)));
}

/// The saved place lands on its hunk when its file is selected already, as when a filter
/// selected it while the review opened.
#[test]
fn the_saved_place_lands_in_a_file_selected_already() {
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[("big.rs", numbered_lines(200, &[], "0"))],
        &[("big.rs", numbered_lines(200, &[10, 150], "1"))],
    );
    let mut host = Host::open_with(review, settings());
    assert_eq!(host.model().selected.as_deref(), Some("big.rs"));
    let unit = host.model().rows.hunks[1].unit.to_string();
    host.update(|model| {
        model.restore_view_state(crate::folders::ViewState {
            place: Some(crate::folders::Place {
                path: "big.rs".to_owned(),
                unit: Some(unit),
            }),
            ..Default::default()
        });
    });
    host.settle();
    assert_eq!(host.model().hunk(), Some(1));
}

/// Changing the presentation while a file lays out in the background keeps the file's own
/// landing, its first hunk that needs review, rather than looking for the hunk of the file shown
/// before.
#[test]
fn a_presentation_change_while_a_file_lays_out_keeps_its_landing() {
    let dir = tempfile::tempdir().unwrap();
    let review = review_of(
        dir.path(),
        &[
            ("a.rs", "fn a() {}\n".to_owned()),
            ("big.rs", numbered_lines(1_600, &[], "0")),
        ],
        &[
            ("a.rs", "fn a() { a(); }\n".to_owned()),
            ("big.rs", numbered_lines(1_600, &[10, 800, 1_550], "1")),
        ],
    );
    let mut host = Host::open_with(review, whole_file());
    host.update(|model| model.show_file("a.rs"));
    host.present_current();
    host.dispatch(Action::FocusDiff);
    assert_eq!(host.model().hunk(), Some(0));
    host.update(|model| model.show_file("big.rs"));
    assert!(host.model().layout_pending_initial());
    host.present_current();
    host.dispatch(Action::ToggleView);
    host.settle();
    assert_eq!(host.model().shown_file(), Some("big.rs"));
    assert_eq!(host.model().hunk(), Some(0));
}

/// A checkout review opens at its saved hunk although its pending view shows before the
/// analysis is read, and the file lays out in the background once it is.
#[test]
fn a_checkout_opens_where_the_reviewer_quit_once_its_analysis_lands() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(repo.join("a.rs"), "fn a() {}\n").unwrap();
    std::fs::write(repo.join("big.rs"), numbered_lines(1_600, &[], "0")).unwrap();
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "base"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    std::fs::write(repo.join("a.rs"), "fn a() { a(); }\n").unwrap();
    std::fs::write(
        repo.join("big.rs"),
        numbered_lines(1_600, &[10, 800, 1_550], "1"),
    )
    .unwrap();

    let data = dir.path().join("data");
    {
        let review =
            Review::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
        review.refresh_for_display(&mut |_| {}).unwrap();
        review
            .save_view_state(
                crate::folders::FRONT_END,
                &crate::folders::ViewState {
                    place: Some(crate::folders::Place {
                        path: "big.rs".to_owned(),
                        unit: Some("u1-0003".to_owned()),
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        // The analysis is no longer cached, so the pending view shows before it is read.
        std::fs::remove_dir_all(review.dir().root().join("analysis")).unwrap();
    }

    let loaded =
        crate::launch::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
    let mut host = Host::opening(loaded, settings());
    show_opened(&mut host);
    assert!(
        host.model().rows.hunks.is_empty(),
        "before the analysis is read"
    );
    let analyzed = run_until(&mut host, |outcome| matches!(outcome, Outcome::Analyzed(_)));
    host.complete(analyzed);
    host.settle();
    assert_eq!(host.model().shown_file(), Some("big.rs"));
    assert_eq!(host.model().hunk(), Some(2));
    assert_eq!(
        host.model().hunk_units(),
        ["u1-0003".parse::<UnitId>().unwrap()]
    );
}

/// A checkout review saved at a unit that changed since it was approved opens at that unit in
/// the pending view, which shows it whole, and stays on it once verification shows it as its
/// changes since review, at the first of them, a reveal of the cursor waiting or not.
#[test]
fn verification_keeps_the_cursor_on_its_unit() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(repo.join("a.rs"), "fn a() {}\n").unwrap();
    std::fs::write(repo.join("big.rs"), numbered_lines(60, &[], "0")).unwrap();
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "base"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    std::fs::write(repo.join("a.rs"), "fn a() { a(); }\n").unwrap();
    let changed: Vec<usize> = (20..40).collect();
    std::fs::write(repo.join("big.rs"), numbered_lines(60, &changed, "1")).unwrap();

    let data = dir.path().join("data");
    let unit = {
        let review =
            Review::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
        review.refresh_for_display(&mut |_| {}).unwrap();
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        review
            .mark(&view, &view.units_of_file("big.rs"), MarkVerdict::Accepted)
            .unwrap();
        // Two lines of the approved change change again, apart.
        std::fs::write(
            repo.join("big.rs"),
            numbered_lines(60, &changed, "1")
                .replace("let v24 = 1;", "let v24 = 2;")
                .replace("let v34 = 1;", "let v34 = 2;"),
        )
        .unwrap();
        review.refresh_for_display(&mut |_| {}).unwrap();
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let [unit] = view.units_of_file("big.rs")[..] else {
            panic!("one unit in big.rs");
        };
        review
            .save_view_state(
                crate::folders::FRONT_END,
                &crate::folders::ViewState {
                    place: Some(crate::folders::Place {
                        path: "big.rs".to_owned(),
                        unit: Some(unit.to_string()),
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        unit
    };

    let loaded =
        crate::launch::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
    let mut host = Host::opening(loaded, settings());
    show_opened(&mut host);
    assert!(host.model().checking().is_some(), "not verified yet");
    assert_eq!(host.model().shown_file(), Some("big.rs"));
    assert_eq!(host.model().hunk_units(), [unit], "the pending view");
    // A reveal of the cursor still waiting, as after a step during a relayout, gives way.
    host.update(|model| {
        model
            .pending_nav
            .set_destination(Some(super::selected::Destination::Reveal));
    });
    verify_behind(&mut host);
    host.draw();
    assert!(host.model().checking().is_none(), "verified");
    assert_eq!(host.model().hunk_units(), [unit], "the verified view");
    assert_eq!(run_lines(host.model()), [24, 34]);
    let hunk = host.model().hunk().unwrap();
    assert_eq!(host.model().rows.hunks[hunk].at(), Some(24), "the first");
}

/// In a folder's diff, a hunk verification no longer has leaves the place alone rather than go
/// to another file's first hunk to review.
#[test]
fn verification_without_the_unit_keeps_a_folder_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(repo.join("src/a.rs"), "fn a() {}\n").unwrap();
    std::fs::write(repo.join("src/z.rs"), numbered_lines(60, &[], "0")).unwrap();
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "base"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    std::fs::write(repo.join("src/a.rs"), "fn a() { a(); }\n").unwrap();
    std::fs::write(repo.join("src/z.rs"), numbered_lines(60, &[10, 40], "1")).unwrap();
    let data = dir.path().join("data");
    {
        let review =
            Review::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
        review.refresh_for_display(&mut |_| {}).unwrap();
    }
    std::fs::write(repo.join("src/z.rs"), numbered_lines(60, &[10], "1")).unwrap();

    let loaded =
        crate::launch::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
    let mut host = Host::opening(loaded, settings());
    show_opened(&mut host);
    let src = folder_at(host.model(), "src");
    host.update(|model| model.tree_move_to(src));
    host.draw();
    let last = host.model().rows.hunks.len() - 1;
    host.update(|model| model.select_hunk_at_once(last));
    let a = host.model().rows.hunks[0].unit;
    verify_behind(&mut host);
    host.draw();
    assert!(host.model().checking().is_none(), "verified");
    assert!(host.model().folder.is_some(), "the folder still shows");
    assert_ne!(host.model().hunk_units(), [a], "not a.rs's hunk");
}

/// Navigation waiting for the rows when verification lands, such as a step into a file still
/// laying out, goes where it was asked, not to the hunk the pending view showed.
#[test]
fn verification_leaves_waiting_navigation_alone() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(repo.join("big.rs"), numbered_lines(60, &[], "0")).unwrap();
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "base"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    std::fs::write(repo.join("big.rs"), numbered_lines(60, &[10, 40], "1")).unwrap();
    let data = dir.path().join("data");
    {
        let review =
            Review::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
        review.refresh_for_display(&mut |_| {}).unwrap();
    }

    let loaded =
        crate::launch::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
    let mut host = Host::opening(loaded, settings());
    show_opened(&mut host);
    host.update(|model| model.select_hunk_at_once(1));
    host.update(|model| {
        model
            .pending_nav
            .set_destination(Some(super::selected::Destination::SelectHunkAtOnce(0)));
    });
    verify_behind(&mut host);
    host.draw();
    assert!(host.model().checking().is_none(), "verified");
    assert_eq!(host.model().hunk(), Some(0));
}

/// A checkout review saved at a unit its working tree has since reverted opens on that unit in
/// the pending view, and once verification captures the revert, at the file's first hunk that
/// needs review.
#[test]
fn verification_without_the_unit_lands_on_the_first_to_review() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(repo.join("big.rs"), numbered_lines(60, &[], "0")).unwrap();
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "base"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    std::fs::write(repo.join("big.rs"), numbered_lines(60, &[10, 40], "1")).unwrap();

    let data = dir.path().join("data");
    let second = {
        let review =
            Review::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
        review.refresh_for_display(&mut |_| {}).unwrap();
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let units = view.units_of_file("big.rs");
        let [_, second] = units[..] else {
            panic!("two units in big.rs: {units:?}");
        };
        review
            .save_view_state(
                crate::folders::FRONT_END,
                &crate::folders::ViewState {
                    place: Some(crate::folders::Place {
                        path: "big.rs".to_owned(),
                        unit: Some(second.to_string()),
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        second
    };
    std::fs::write(repo.join("big.rs"), numbered_lines(60, &[10], "1")).unwrap();

    let loaded =
        crate::launch::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
    let mut host = Host::opening(loaded, settings());
    show_opened(&mut host);
    assert_eq!(host.model().hunk_units(), [second], "the pending view");
    verify_behind(&mut host);
    host.draw();
    assert!(host.model().checking().is_none(), "verified");
    assert_eq!(host.model().rows.hunks.len(), 1);
    assert_eq!(host.model().hunk(), Some(0), "the first to review");
}

fn cold_checkout_with_pending_move(dir: &Path) -> Host {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git_in(&repo, &["init", "--quiet", "--initial-branch=main"]);
    std::fs::write(repo.join("source.txt"), [MOVE_SOURCE, MOVE_CODE].concat()).unwrap();
    std::fs::write(repo.join("target.txt"), MOVE_TARGET).unwrap();
    git_in(&repo, &["add", "--all"]);
    git_in(&repo, &["commit", "--quiet", "-m", "base"]);
    git_in(&repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    move_block(&repo, MOVE_CODE);

    let data = dir.join("data");
    {
        let review =
            Review::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
        review.refresh_for_display(&mut |_| {}).unwrap();
    }

    let loaded =
        crate::launch::open_checkout(&data, review_core::Repo::discover(&repo).unwrap()).unwrap();
    let mut host = Host::opening(loaded, settings());
    show_opened(&mut host);
    let analyzed = run_until(&mut host, |outcome| matches!(outcome, Outcome::Analyzed(_)));
    host.complete(analyzed);
    host.draw();
    assert!(host.model().checking().is_some());
    assert!(bar(host.model()).contains("finding moves and copies…"));
    host
}

#[test]
fn startup_keeps_move_annotations_in_both_verification_orders() {
    for moves_first in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut host = cold_checkout_with_pending_move(dir.path());
        let moves = run_until(&mut host, |outcome| matches!(outcome, Outcome::Moves(_)));
        let verified = run_until(&mut host, |outcome| {
            matches!(outcome, Outcome::Verified(..))
        });
        assert!(
            host.model()
                .rows
                .all_rows()
                .iter()
                .any(|row| row.text().contains("lookup(key)"))
        );

        if moves_first {
            host.complete(moves);
            host.draw();
            assert!(has_move_rows(&host));
            assert!(host.model().checking().is_some());
            assert!(host.model().move_status().is_none());
            host.complete(verified);
            host.draw();
        } else {
            host.complete(verified);
            host.draw();
            assert!(host.model().checking().is_none());
            assert!(bar(host.model()).contains("finding moves and copies…"));
            assert!(
                host.model()
                    .rows
                    .all_rows()
                    .iter()
                    .any(|row| row.text().contains("lookup(key)"))
            );
            host.complete(moves);
            host.draw();
        }

        assert!(host.model().checking().is_none());
        assert!(has_move_rows(&host), "moves first: {moves_first}");
        assert!(host.model().move_status().is_none());
        assert!(!host.model().moves.running);
        host.settle();
    }
}

#[test]
fn move_status_fits_the_thirty_cell_label_during_startup_and_live_activity() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = cold_checkout_with_pending_move(dir.path());
    host.pass_loading();
    let label = kept_bar(host.model());
    assert!(label.contains("checking…"), "{label}");
    assert!(label.contains("finding moves…"), "{label}");
    host.settle();

    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = moved_capture(dir.path());
    let revision = host.model().view().unwrap().number();
    host.update(Model::recapture_for_subject);
    host.pass_loading();
    assert!(bar(host.model()).contains("updating…"));
    let label = kept_bar(host.model());
    assert!(label.contains(&format!("rev {revision}")), "{label}");
    assert!(label.contains("finding moves…"), "{label}");
    host.settle();

    let dir = tempfile::tempdir().unwrap();
    let (mut host, _) = moved_capture(dir.path());
    let branch = host.review.repo().branch_identity("feature").unwrap();
    host.update(|model| model.associate(Some(branch)));
    host.pass_loading();
    let wide = bar(host.model());
    assert!(wide.contains("Checking PR base…"), "{wide}");
    assert!(wide.contains("finding moves and copies…"), "{wide}");
    let label = kept_bar(host.model());
    assert!(label.contains("finding moves…"), "{label}");
    host.settle();
}

mod opening {
    use super::*;

    /// A configuration problem is named with how many more stderr has.
    #[test]
    fn a_configuration_problem_counts_the_others() {
        assert_eq!(config_problem(&[]), None);
        let problems = [r#"there is no theme "x""#.to_owned(), "another".to_owned()];
        assert_eq!(
            config_problem(&problems).as_deref(),
            Some(r#"config.toml: there is no theme "x" (+1 on stderr)"#)
        );
    }
}

/// Across the width the gutter numbers the head file alone: a removed line shows no number, so
/// the column never repeats or runs backwards.
#[test]
fn the_unified_gutter_numbers_only_the_head_file() {
    use crate::paint::Palette;
    use crate::paint::code::{At, code_cell};
    let dir = tempfile::tempdir().unwrap();
    let base = indoc::indoc! {"
        fn first() {}
        fn gone() {}
        fn last() {}
    "};
    let head = indoc::indoc! {"
        fn first() {}
        fn last() {}
    "};
    let review = crate::testing::review_of(dir.path(), &[("a.rs", base)], &[("a.rs", head)]);
    let mut settings = settings();
    settings.appearance.applied.view = crate::config::DiffView::Hunks;
    settings.appearance.applied.layout = crate::config::DiffLayout::Unified;
    let mut host = Host::open_with(review, settings);
    host.update(|model| model.show_file("a.rs"));
    host.settle();
    let model = host.model();
    let palette = Palette::of(model);
    let numbers: Vec<String> = screen_rows(model)
        .filter_map(|(index, row)| {
            let cell = row.cells().next()?;
            let at = At {
                line: &row,
                column: Column::Whole,
            };
            Some(
                code_cell(
                    model,
                    &palette,
                    at,
                    crate::paint::code::frame(model, index, at.line),
                    cell,
                )
                .number
                .text,
            )
        })
        .collect();
    assert_eq!(numbers, ["1", "", "2"]);
}
