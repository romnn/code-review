//! The review window: the gpui view over [`review_ui::model`].
//!
//! The model holds every piece of the window's state that is not a gpui handle, and every
//! behavior.
//! The view draws it, reading it through [`ReviewApp`]'s [`Deref`] to [`Model`], and changes it
//! only through [`ReviewApp::update_model`], which runs the model's after-update step, runs the
//! [`Effect`]s the model queued (background jobs, each on a thread of its own, timers, the
//! clipboard, the title) and brings the gpui side in line: the text fields' inputs and the
//! focus.
//! Here live only what gpui needs: focus handles, the lists' scroll handles, the inputs of the
//! text fields, the key matcher and its timer, the text layouts the last frame painted, the
//! title bar's regions, the fonts and what the last frames measured, and the scroll benchmark
//! and latency samples.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::{Deref, Range};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AppContext as _, ClipboardItem, Context, DispatchPhase, Entity, FocusHandle, Focusable as _,
    IntoElement, MouseDownEvent, ScrollHandle, Styled as _, Subscription, TextLayout, Window,
    canvas,
};
use gpui_component::input::{InputEvent, InputState};
use indoc::formatdoc;
use review_ui::frame::{Grid, List};
use review_ui::keymap::Area;
use review_ui::model::{
    Action, Completion, Driver, Effect, Field, FieldState, Model, Opener, Overlay, Phase, Quitting,
    Settings, SheetStep, Updated, file_paths,
};
use review_ui::paint::PaletteCache;
use review_ui::rows::Layout;
use review_ui::text::{self, Pane};
use review_ui::worker;

mod chrome;
mod images;
mod ink;
mod keys;
mod measure;
mod overview;
mod pages;
mod pairs;
mod picker;
mod qa;
mod render;
mod scroll;
mod select;
mod settings;

pub use measure::Fonts;
use measure::Sizes;
use scroll::Lists;

/// How far the scroll benchmark moves per frame: thirty rows, a fast fling.
const BENCH_ROWS_PER_FRAME: f64 = 30.0;

/// How long the scroll benchmark waits for a file's diff to show from its top before it fails.
const BENCH_LAYOUT_WAIT: Duration = Duration::from_secs(60);

/// What the app does once its window is up, besides waiting for the reviewer.
#[derive(Debug, Clone, Copy)]
pub struct Startup {
    /// When the process started, for the time to the first visible hunk.
    pub process_started: Instant,
    /// Scroll through every row once, print frame statistics, and quit.
    pub bench_scroll: Option<BenchMode>,
    /// Quit once the first hunk is visible, printing how long that took.
    pub exit_after_first_frame: bool,
    /// Read QA commands from standard input; see the `qa` module.
    pub qa: bool,
}

/// How the scroll benchmark moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchMode {
    /// Sets the offset directly every frame, like a fast fling.
    Fling,
    /// Pages down with the animated scrolling that keyboard jumps use.
    Animated,
}

/// A scroll benchmark in progress.
struct Bench {
    mode: BenchMode,
    /// The file being scrolled through, the ones after it in tree order, and how many there are.
    path: String,
    rest: std::vec::IntoIter<String>,
    files: usize,
    pass: Pass,
    /// What the last platform draw painted, until the next frame callback takes it.
    drawn: Option<Drawn>,
    render_started: Option<Instant>,
    built: Option<Duration>,
    /// What the draws of the files scrolled through measured, and their rows.
    measured: Measured,
    rows: usize,
}

/// Where the scroll benchmark is in its file.
enum Pass {
    /// Waiting since then for a draw of the file's own laid-out rows from the top.
    Opening(Instant),
    /// Scrolling through `layout`, every row before `covered` painted, the last counted draw
    /// at `last`, with what this pass measured.
    Scrolling {
        layout: Arc<Layout>,
        covered: usize,
        last: Instant,
        measured: Measured,
    },
}

/// What the scroll benchmark's counted draws measured: the intervals between them, the time
/// each took to build its rows, and the rows they painted.
#[derive(Default)]
struct Measured {
    intervals: Vec<Duration>,
    work: Vec<Duration>,
    painted_rows: usize,
}

/// What a platform draw painted of the diff, for the scroll benchmark.
struct Drawn {
    rows: Range<usize>,
    /// Whether the rows were the benchmark's file's own, which layout they came from, and its
    /// screen rows.
    laid_out: bool,
    layout: Arc<Layout>,
    total: usize,
    at: Instant,
    built: Option<Duration>,
}

/// Input-to-frame latency samples.
#[derive(Default)]
struct Latency {
    pending: Option<Instant>,
    samples: Vec<Duration>,
}

/// The lines painted in the last frame, by pane, column and row, for mapping the mouse to
/// text.
type PaintedRows = Rc<RefCell<HashMap<(Pane, text::Column, usize), PaintedLine>>>;

/// The text the last frame laid out in the panes around the lists, by pane and row, for
/// mapping the mouse to text, showing the selection and handing the model what shows.
type AroundRows = Rc<RefCell<HashMap<(Pane, usize), select::AroundRow>>>;

/// What a frame's layout phase ran against: the grid, the widths of the lists the code pans
/// in, which the grid leaves out but the pan's room follows, and the page viewer's viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
struct LaidOut {
    /// The grid.
    grid: Grid,
    /// The diff list's width.
    diff_list: f32,
    /// The buffer list's width.
    buffer_list: f32,
    /// The page viewer's viewport, while it shows and once measured.
    pages: Option<review_ui::model::Viewport>,
}

impl LaidOut {
    /// What a layout phase in `geometry` runs against, with the grid `grid` it makes and the
    /// page viewer's viewport `pages`.
    fn of(
        grid: Grid,
        geometry: &review_ui::frame::Geometry,
        pages: Option<review_ui::model::Viewport>,
    ) -> Self {
        Self {
            grid,
            diff_list: geometry.diff_list,
            buffer_list: geometry.buffer_list,
            pages,
        }
    }
}

/// A line of code as the last frame painted it.
#[derive(Clone)]
struct PaintedLine {
    /// Its shown text as gpui laid it out.
    layout: TextLayout,
    width_probe: Option<pairs::WidthProbe>,
    /// How its shown text maps back to the bytes of the line.
    line: Rc<review_ui::paint::display::DisplayLine>,
}

/// The gpui input of one of the model's text fields, opened as [`FieldState::id`].
struct Input {
    field: Field,
    id: u64,
    state: Entity<InputState>,
    _subscriptions: [Subscription; 2],
}

#[derive(Clone, Copy)]
enum NextFrame {
    Confirm,
    Redraw,
}

/// The review window.
pub struct ReviewApp {
    driver: Driver,
    /// Writes the model's diagnostics to standard error, in order, off the UI thread.
    log: worker::Sender<String>,
    tree_focus: FocusHandle,
    diff_focus: FocusHandle,
    buffer_focus: FocusHandle,
    overlay_focus: FocusHandle,
    overview_scroll: ScrollHandle,
    help_scroll: ScrollHandle,
    /// The inputs of the open text fields.
    inputs: Vec<Input>,
    /// The key matcher, which every key press goes to.
    keys: keys::Keys,
    /// The edge being dragged, if any.
    resizing: Option<select::Edge>,
    /// What the button came up over that a click acts on, set by that element's own handler
    /// for the window's to hand over; see [`ReviewApp::clickable`].
    released_on: Option<review_ui::model::Clickable>,
    /// Named hit regions and window operations, for the title bar and QA mode.
    regions: Rc<chrome::Regions>,
    client_decorated: bool,
    painted: PaintedRows,
    around: AroundRows,
    /// The text the last frame painted as selected, where a right click copies.
    selected_regions: select::SelectedRegions,
    clip_frames: Option<Rc<qa::ClipFrames>>,
    fonts: Fonts,
    code_widths: pairs::WidthCache,
    /// The gpui handles of the scrolled lists, which mirror the model's offsets each frame.
    lists: Lists,
    /// The comparison's and the page viewer's rasters as gpui draws them.
    images: images::Images,
    /// The page viewer's viewport as gpui laid it out last.
    pages_measured: pages::Measured,
    /// The diff pane's width in logical pixels, which follows the window each frame.
    diff_width: f32,
    /// The code size the lists were last laid out at, which their bounds reflect.
    lists_code_size: f32,
    /// What the last frame's layout phase ran against.
    laid_out: Option<LaidOut>,
    /// Whether gpui laid the last frame out in other viewports than the layout phase expected,
    /// so the next frame lays out again.
    relayout: bool,
    /// How wide the settings panel drew last, for QA mode's `state`.
    settings_width: Cell<f32>,
    /// The palette of the look on screen, kept between frames.
    palettes: RefCell<PaletteCache>,
    bench: Option<Bench>,
    latency: Latency,
    startup: Startup,
    /// Whether the startup work waits for the review to open.
    starting: bool,
    /// How long the first hunk took to show, from process start.
    first_hunk: Option<Duration>,
    /// Whether QA mode is answering a command, so the app quits only once it has answered.
    answering: bool,
    /// The callback that switches the frame's input targets and starts the next draw.
    next_frame: Option<NextFrame>,
    /// Set only by a platform frame callback that requests a redraw.
    platform_draw: bool,
    /// The record painted during the preceding platform frame.
    awaiting_frame: Option<review_ui::model::PresentedFrame>,
    confirmed_frames: u64,
}

/// The view reads the model as its own state; it changes it only through
/// [`ReviewApp::update_model`].
impl Deref for ReviewApp {
    type Target = Model;

    fn deref(&self) -> &Model {
        self.driver.model()
    }
}

impl ReviewApp {
    /// Opens the review with `opener` in the background and shows it when it is ready.
    pub fn new(
        opener: Opener,
        fonts: Fonts,
        settings: Settings,
        startup: Startup,
        log: worker::Sender<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let lists = Lists::new();
        // The first frame shows the review opening, across the window without the sidebar.
        let diff_width = f32::from(window.viewport_size().width);
        let lists_code_size = settings.code_size;
        let geometry = measure::measure(&lists.handles, lists_code_size, fonts.advance, diff_width);
        let model = Model::new(settings, measure::scale(fonts.advance), geometry);
        let mut app = Self {
            keys: keys::Keys::new(&model.settings.keymap, cx),
            driver: Driver::new(model),
            log,
            tree_focus: cx.focus_handle(),
            diff_focus: cx.focus_handle(),
            buffer_focus: cx.focus_handle(),
            overlay_focus: cx.focus_handle(),
            overview_scroll: ScrollHandle::new(),
            help_scroll: ScrollHandle::new(),
            inputs: Vec::new(),
            resizing: None,
            released_on: None,
            regions: Rc::new(chrome::Regions::default()),
            client_decorated: false,
            painted: PaintedRows::default(),
            around: AroundRows::default(),
            selected_regions: select::SelectedRegions::default(),
            clip_frames: startup.qa.then(Rc::default),
            fonts,
            code_widths: pairs::WidthCache::default(),
            lists,
            images: images::Images::default(),
            pages_measured: pages::Measured::default(),
            diff_width,
            lists_code_size,
            laid_out: None,
            relayout: false,
            settings_width: Cell::new(0.0),
            palettes: RefCell::default(),
            bench: None,
            latency: Latency::default(),
            startup,
            starting: true,
            first_hunk: None,
            answering: false,
            next_frame: None,
            platform_draw: false,
            awaiting_frame: None,
            confirmed_frames: 0,
        };
        // The compositor's close button closes as Ctrl+W does, once everything is saved.
        let view = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            view.update(cx, |this, cx| {
                this.dispatch(Action::CloseWindow, window, cx);
                this.quitting == Quitting::Done
            })
            .unwrap_or(true)
        });
        let Updated { effects, .. } = app.driver.update(|model| model.open(opener));
        app.run(effects, window, cx);
        app.sync_focus(window, cx);
        cx.observe_window_bounds(window, |this, window, cx| {
            this.schedule_frame(window, cx, true);
        })
        .detach();
        // The scrollbar widget notifies its view after writing a thumb or track request.
        cx.observe_in(&cx.entity(), window, |this, _, window, cx| {
            if this.lists.scrollbar_requested() {
                this.schedule_frame(window, cx, true);
            }
        })
        .detach();
        app.schedule_frame(window, cx, true);
        if startup.qa {
            qa::start(window, cx);
        }
        app
    }

    /// Changes the model with `change`, then runs the effects it queued and brings the gpui side
    /// in line with it: the inputs of its text fields and the focus; returns what `change`
    /// returned, or `None` once the app closes, when it did not run.
    ///
    /// Every change of the model from the view goes through here, apart from the layout phase
    /// at the start of each frame and what jobs and timers hand back ([`Self::complete`]).
    fn update_model<R>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Model) -> R,
    ) -> Option<R> {
        let Updated { value, effects } = self.driver.update(change);
        self.changed(effects, window, cx);
        value
    }

    /// Hands the model what a job or a timer handed back, as [`Self::update_model`] does a
    /// change, even once the app closes.
    fn complete(&mut self, completion: Completion, window: &mut Window, cx: &mut Context<Self>) {
        let effects = self.driver.complete(completion);
        self.changed(effects, window, cx);
    }

    /// Runs the `effects` a change of the model queued and brings the gpui side in line with it.
    fn changed(&mut self, effects: Vec<Effect>, window: &mut Window, cx: &mut Context<Self>) {
        self.run(effects, window, cx);
        self.sync(window, cx);
        self.schedule_frame(window, cx, true);
    }

    /// Schedules the platform draw before any pending scene can be submitted by GPUI.
    ///
    /// GPUI runs this callback before it decides whether to redraw or submit a scene already
    /// built during input dispatch. Refreshing here replaces that scene on the same tick.
    fn schedule_frame(&mut self, window: &mut Window, cx: &mut Context<Self>, redraw: bool) {
        let scheduled = self.next_frame.is_some();
        if redraw || !scheduled {
            self.next_frame = Some(if redraw {
                NextFrame::Redraw
            } else {
                NextFrame::Confirm
            });
        }
        if scheduled {
            return;
        }
        let this = cx.entity();
        window.on_next_frame(move |window, cx| {
            this.update(cx, |this, cx| {
                let next = this.next_frame.take();
                let previous_focus = this.presented_focus();
                if let Some(frame) = this.awaiting_frame.take() {
                    this.confirmed_frames += 1;
                    this.driver.present(frame);
                }
                if matches!(next, Some(NextFrame::Redraw)) || this.publishes() {
                    let Updated { effects, .. } = this.driver.update(Model::publish);
                    this.run(effects, window, cx);
                    this.sync(window, cx);
                    // The armed draw must happen on this platform tick.
                    this.platform_draw = true;
                    window.refresh();
                } else if this.presented_focus() != previous_focus {
                    this.sync_focus(window, cx);
                }
            });
        });
    }

    /// Does what `action` does, as its key would.
    fn dispatch(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        self.update_model(window, cx, |model| model.dispatch(action));
    }

    /// Runs `action` on the model as a key press resolved to it, `held` saying whether the key
    /// repeats one held down.
    fn key(&mut self, action: Action, held: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.update_model(window, cx, |model| model.key(action, held));
    }

    /// Runs what the model asked for: jobs, each on a thread of its own, with their completions
    /// handed back to the model on the UI thread, timers, the clipboard, the title, the sheets'
    /// scrolling and quitting.
    fn run(&self, effects: Vec<Effect>, window: &mut Window, cx: &mut Context<Self>) {
        for effect in effects {
            match effect {
                Effect::Spawn(job) => {
                    let (sender, receiver) = futures_channel::oneshot::channel();
                    job.start(move |completion| {
                        // The window is gone once the app quits; nothing waits for this.
                        sender.send(completion).ok();
                    });
                    cx.spawn_in(window, async move |this, cx| {
                        let Ok(completion) = receiver.await else {
                            return;
                        };
                        this.update_in(cx, |this, window, cx| {
                            this.complete(completion, window, cx);
                        })
                        .ok();
                    })
                    .detach();
                }
                Effect::After(delay, completion) => {
                    cx.spawn_in(window, async move |this, cx| {
                        cx.background_executor().timer(delay).await;
                        this.update_in(cx, |this, window, cx| {
                            this.complete(completion, window, cx);
                        })
                        .ok();
                    })
                    .detach();
                }
                Effect::Copy(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
                // Only Linux and FreeBSD have a primary selection.
                #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                Effect::CopyPrimary(text) => cx.write_to_primary(ClipboardItem::new_string(text)),
                #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
                Effect::CopyPrimary(_) => {}
                Effect::Title(title) => window.set_window_title(&title),
                Effect::ScrollSheet(step) => self.scroll_sheet(step),
                Effect::Fullscreen => window.toggle_fullscreen(),
                // QA mode quits once it has answered the command that made the app quit.
                Effect::Quit if self.answering => {}
                Effect::Quit => cx.quit(),
                Effect::Log(message) => self.log.send(message),
            }
        }
    }

    /// Brings the gpui side in line with the model after an update: an input for every open
    /// text field, the keyboard where the model gives it, and the startup work once the review
    /// opened.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_inputs(window, cx);
        self.sync_focus(window, cx);
        if self.starting && !matches!(self.phase, Phase::Loading) {
            self.starting = false;
            self.opened(window, cx);
        }
    }

    /// Keeps an input for every open text field of the model: a field opened afresh gets a new
    /// one with its text, a closed one loses its input, and text the model changed itself goes
    /// into the input.
    fn sync_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let fields = self.fields();
        self.inputs.retain(|input| {
            fields
                .iter()
                .any(|field| field.field == input.field && field.id == input.id)
        });
        for field in fields {
            let FieldState {
                field: kind,
                id,
                text,
                placeholder,
                typing: _,
            } = field;
            if let Some(input) = self
                .inputs
                .iter()
                .find(|input| input.field == kind && input.id == id)
            {
                if *input.state.read(cx).value() != *text {
                    input
                        .state
                        .update(cx, |state, cx| state.set_value(text, window, cx));
                }
                continue;
            }
            let state = cx.new(|cx| {
                let mut state = InputState::new(window, cx).placeholder(placeholder);
                // A field reopened with its text, as the tree's filter is, continues it: the
                // caret goes at the end, where typing adds to the text.
                if !text.is_empty() {
                    state.set_value(text, window, cx);
                }
                state
            });
            let subscription = cx.subscribe_in(
                &state,
                window,
                move |this, state: &Entity<InputState>, event: &InputEvent, window, cx| {
                    this.input_event((kind, id), state, event, window, cx);
                },
            );
            let observe = cx.observe_in(&state, window, |this, _, window, cx| {
                this.schedule_frame(window, cx, true);
            });
            self.inputs.push(Input {
                field: kind,
                id,
                state,
                _subscriptions: [subscription, observe],
            });
        }
    }

    /// Hands an input's edit or Enter to the model's field `field`.
    fn input_event(
        &mut self,
        identity: (Field, u64),
        state: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.presented_focus().field_identity() != Some(identity)
            || self.presented_field() != Some(identity.0)
        {
            return;
        }
        let (field, _) = identity;
        match event {
            InputEvent::Change => {
                let text = state.read(cx).value().to_string();
                self.update_model(window, cx, |model| model.edit_field(field, &text));
            }
            InputEvent::PressEnter { .. } => {
                self.update_model(window, cx, |model| model.submit_field(field));
            }
            InputEvent::Focus | InputEvent::Blur => {}
        }
    }

    /// The input of the open text field `field`.
    fn input(&self, field: Field) -> Option<&Entity<InputState>> {
        self.inputs
            .iter()
            .find(|input| input.field == field)
            .map(|input| &input.state)
    }

    /// Gives the keyboard to what the model gives it, unless it has it already.
    ///
    /// The model alone says what has the keys, so this checks the window's focus itself:
    /// gpui moves the focus too, on a mouse press, which [`Self::focus_follower`] undoes.
    fn sync_focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(field) = self.presented_field() {
            if let Some(input) = self.input(field)
                && !input.focus_handle(cx).is_focused(window)
            {
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            return;
        }
        let handle = match self.area() {
            Area::Tree => &self.tree_focus,
            // The page viewer shows in the diff's place, with its keys.
            Area::Diff | Area::Pages => &self.diff_focus,
            Area::Buffer => &self.buffer_focus,
            Area::Overlay
            | Area::Picker
            | Area::PickerList
            | Area::SettingsList
            | Area::SettingsSearch
            | Area::Find
            | Area::Window => &self.overlay_focus,
        };
        window.focus(handle, cx);
    }

    /// An empty element whose listener gives the keyboard back to what the model gives it
    /// after every mouse press, once gpui has dispatched the press.
    ///
    /// gpui focuses the focusable element a press lands on after the press's own handlers ran.
    /// That is the element the last frame drew, such as the diff's handle on a press that
    /// just gave the tree the keys, which then hears no key.
    /// The listener goes on the window, not on an element, and hears the press as it goes down
    /// to the elements, so that neither an overlay that occludes the window's elements nor a
    /// handler that stops the press as it comes back up keeps it from hearing the press.
    fn focus_follower(cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity().downgrade();
        canvas(
            |_, _, _| {},
            move |_, (), window, _| {
                window.on_mouse_event(move |_: &MouseDownEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    let this = this.clone();
                    window.defer(cx, move |window, cx| {
                        this.update(cx, |this, cx| this.sync_focus(window, cx)).ok();
                    });
                });
            },
        )
        .absolute()
    }

    /// The review opened, or failed to: notes that its first hunk shows, and starts the scroll
    /// benchmark or quits when asked to.
    ///
    /// The review opens in the callback that schedules the platform draw of its rows.
    fn opened(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let process_started = self.startup.process_started;
        self.first_hunk = Some(process_started.elapsed());
        if let Some(mode) = self.startup.bench_scroll {
            self.start_bench(mode, window, cx);
        } else if self.startup.exit_after_first_frame {
            println!(
                "first hunk visible after {:.1?}: {} files, {} rows",
                process_started.elapsed(),
                self.tree.len(),
                self.list_rows(List::Diff)
            );
            cx.quit();
        }
    }

    /// Scrolls the cheat sheet or the overview, as the model's sheet keys ask: by rows of the
    /// code's height or by half the sheet's.
    fn scroll_sheet(&self, step: SheetStep) {
        let handle = match self.overlay {
            Some(Overlay::Help) => &self.help_scroll,
            Some(Overlay::Overview) => &self.overview_scroll,
            Some(Overlay::Picker | Overlay::Settings | Overlay::Trust) | None => return,
        };
        let delta = match step {
            SheetStep::Lines(lines) => scroll::narrow(f64::from(lines)) * self.sizes().row_height(),
            SheetStep::HalfPages(pages) => {
                scroll::narrow(f64::from(pages)) * f32::from(handle.bounds().size.height) / 2.0
            }
        };
        let offset = handle.offset();
        // gpui's offsets grow negative as the content scrolls up, as far as its maximum.
        let most = f32::from(handle.max_offset().y);
        let y = (f32::from(offset.y) - delta).clamp(-most, 0.0);
        handle.set_offset(gpui::point(offset.x, gpui::px(y)));
    }

    /// The window's sizes at the code size and the shown look's density.
    fn sizes(&self) -> Sizes {
        Sizes::new(&self.metrics(), self.fonts.advance)
    }

    /// Follows the diff pane's width this frame; a change of less than half a pixel is noise.
    fn follow_width(&mut self, width: f32) {
        if (width - self.diff_width).abs() >= 0.5 {
            self.diff_width = width;
        }
    }

    /// The sidebar's width as shown, zero when hidden.
    fn shown_sidebar_width(&self, window: &Window) -> f32 {
        if self.sidebar_shown() {
            review_ui::panes::sidebar_width(
                self.layout.sidebar,
                self.tree_fit(),
                f32::from(window.viewport_size().width),
                self.sidebar_cell(),
            )
        } else {
            0.0
        }
    }

    /// The cell the files pane's width is measured in: the window's text's, or while the
    /// settings list is open the one of the text size it opened with, so previewing a font
    /// size moves neither the panel, which takes the files pane's place, nor the diff.
    fn sidebar_cell(&self) -> f32 {
        match &self.settings_panel {
            Some(panel) => measure::Sizes {
                code_size: panel.text_code_size,
                ..self.sizes()
            }
            .ui_cell(),
            None => self.sizes().ui_cell(),
        }
    }

    fn start_bench(&mut self, mode: BenchMode, window: &mut Window, cx: &mut Context<Self>) {
        // The bench walks every file of the review, from the first.
        let paths: Vec<String> = file_paths(&self.tree)
            .into_iter()
            .map(str::to_owned)
            .collect();
        let files = paths.len();
        let mut rest = paths.into_iter();
        let Some(path) = rest.next() else {
            bench_failed("the review has no files to scroll through");
        };
        self.update_model(window, cx, |model| model.show_file(&path));
        self.bench = Some(Bench {
            mode,
            path,
            rest,
            files,
            pass: Pass::Opening(Instant::now()),
            drawn: None,
            render_started: None,
            built: None,
            measured: Measured::default(),
            rows: 0,
        });
        cx.notify();
        cx.on_next_frame(window, ReviewApp::bench_frame);
    }

    /// Notes what a platform draw painted of the diff while the scroll benchmark runs.
    fn note_bench_draw(&mut self, rows: Range<usize>) {
        let Some(bench) = &self.bench else {
            return;
        };
        // Painted, unless another pane, such as the whole-file buffer, covers the diff.
        let total = self.list_rows(List::Diff);
        let laid_out =
            self.laid_out_file() == Some(bench.path.as_str()) && (!rows.is_empty() || total == 0);
        let layout = Arc::clone(&self.rows);
        if let Some(bench) = &mut self.bench {
            bench.drawn = Some(Drawn {
                rows,
                laid_out,
                layout,
                total,
                at: Instant::now(),
                built: bench.built.take(),
            });
        }
    }

    /// Moves the scroll benchmark on from the last platform draw: counts the draw, scrolls
    /// further, moves on to the next file at the end of one, or reports and quits after the
    /// last.
    ///
    /// Only draws count, and a file only from the first draw of its own rows at the top, so
    /// waiting for a layout is never timed. A file is done once its draws painted every one
    /// of its rows. A gap fails the run; rows laid out again restart the file.
    fn bench_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let viewport = self.grid().viewports.diff.unwrap_or(0.0);
        let current = self.diff_scroll.offset();
        let animating = self.diff_scroll.animating();
        let Some(bench) = &mut self.bench else {
            return;
        };
        cx.on_next_frame(window, ReviewApp::bench_frame);
        let drawn = bench.drawn.take();
        let (total, covered) = match (&mut bench.pass, drawn) {
            (Pass::Opening(since), drawn) => match drawn {
                Some(drawn) if drawn.laid_out && drawn.rows.start == 0 => {
                    let covered = drawn.rows.end;
                    bench.pass = Pass::Scrolling {
                        layout: Arc::clone(&drawn.layout),
                        covered,
                        last: drawn.at,
                        measured: Measured::default(),
                    };
                    (drawn.total, covered)
                }
                _ if since.elapsed() > BENCH_LAYOUT_WAIT => bench_failed(&format!(
                    "{}'s diff did not show from its top within {BENCH_LAYOUT_WAIT:?}",
                    bench.path
                )),
                Some(drawn) if drawn.laid_out => {
                    // The diff opens at its first open hunk; the bench starts at its top.
                    self.update_model(window, cx, |model| model.diff_scroll.jump(0.0));
                    return;
                }
                _ => return,
            },
            (Pass::Scrolling { .. }, None) => return,
            (
                Pass::Scrolling {
                    layout,
                    covered,
                    last,
                    measured,
                },
                Some(drawn),
            ) => {
                if !drawn.laid_out || !Arc::ptr_eq(layout, &drawn.layout) {
                    // The file laid out again, as when its highlights arrive: the pass starts
                    // over on the new rows, dropping what it measured.
                    bench.pass = Pass::Opening(Instant::now());
                    self.update_model(window, cx, |model| model.diff_scroll.jump(0.0));
                    return;
                }
                if drawn.rows.start > *covered {
                    bench_failed(&format!(
                        "the bench skipped rows {}..{} of {}",
                        covered, drawn.rows.start, bench.path
                    ));
                }
                measured.intervals.push(drawn.at - *last);
                measured.work.extend(drawn.built);
                let total = drawn.total;
                // The list's slots past the last row paint nothing.
                measured.painted_rows += drawn.rows.end.min(total) - drawn.rows.start;
                *last = drawn.at;
                *covered = (*covered).max(drawn.rows.end);
                (total, *covered)
            }
        };
        if covered >= total {
            // The end of one file: on to the next, so the bench covers the whole review.
            if let Pass::Scrolling { measured, .. } = &mut bench.pass {
                bench.measured.intervals.append(&mut measured.intervals);
                bench.measured.work.append(&mut measured.work);
                bench.measured.painted_rows += measured.painted_rows;
            }
            bench.rows += total;
            if let Some(next) = bench.rest.next() {
                bench.path.clone_from(&next);
                bench.pass = Pass::Opening(Instant::now());
                self.update_model(window, cx, |model| {
                    model.diff_scroll.stop();
                    model.show_file(&next);
                });
            } else {
                println!("{}", bench_report(bench));
                cx.quit();
            }
            return;
        }
        // Never past the first row no draw painted, so every row shows.
        let most = (scroll::rows(total) - viewport).min(scroll::rows(covered));
        let mode = bench.mode;
        self.update_model(window, cx, |model| match mode {
            BenchMode::Fling => {
                model
                    .diff_scroll
                    .jump((current + BENCH_ROWS_PER_FRAME).min(most));
            }
            BenchMode::Animated => {
                if !animating {
                    model.ease_diff_to((current + viewport - 2.0).min(most));
                }
            }
        });
    }

    /// Records the time from an input event to the end of the frame that shows its effect.
    fn note_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.latency.pending.is_some() {
            cx.on_next_frame(window, |this, _, _| {
                if let Some(started) = this.latency.pending.take() {
                    this.latency.samples.push(started.elapsed());
                }
            });
        }
    }
}

/// Summarizes the scroll benchmark's frame intervals and per-frame work.
fn bench_report(bench: &Bench) -> String {
    let Measured {
        intervals,
        work,
        painted_rows,
    } = &bench.measured;
    formatdoc!(
        "
            scrolled {} rows of {} files ({:?}) in {} frames over {:.1?} ({} rows painted)
            frame interval: {}
            render through row building: {}",
        bench.rows,
        bench.files,
        bench.mode,
        intervals.len(),
        intervals.iter().sum::<Duration>(),
        painted_rows,
        distribution(intervals.clone()),
        distribution(work.clone()),
    )
}

/// Ends a scroll benchmark that cannot scroll through every row, without a timing.
fn bench_failed(reason: &str) -> ! {
    eprintln!("review-gui: the scroll benchmark failed: {reason}");
    std::process::exit(1);
}

/// Describes the percentiles of `values` and how many exceed one and two 60 Hz frames.
fn distribution(mut values: Vec<Duration>) -> String {
    if values.is_empty() {
        // Every file fit on its first, untimed, screen.
        return "no samples".to_owned();
    }
    values.sort_unstable();
    let percentile = |fraction: f64| -> Duration {
        let last = values.len().saturating_sub(1);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "an index into a list of frame durations"
        )]
        let index = ((last as f64) * fraction).round() as usize;
        values.get(index).copied().unwrap_or_default()
    };
    let over = |limit: Duration| values.iter().filter(|&&value| value > limit).count();
    format!(
        "p50 {:.2?}, p99 {:.2?}, max {:.2?}; over 8.3 ms: {}, over 16.7 ms: {}",
        percentile(0.5),
        percentile(0.99),
        values.last().copied().unwrap_or_default(),
        over(Duration::from_micros(8_300)),
        over(Duration::from_micros(16_700)),
    )
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use gpui::{AnyWindowHandle, Keystroke, TestAppContext, px, size};
    use review_ui::config::Config;
    use review_ui::front_end::FrontEnd;
    use review_ui::launch::{self, Configured, Options};
    use review_ui::model::{Action, Mode, Phase};

    use super::{ReviewApp, Startup};

    /// The options that open the demo review, rebuilt under the temporary directory.
    fn demo_options() -> Options {
        let demo_dir =
            std::env::temp_dir().join(format!("review-gui-frame-{}", std::process::id()));
        Options {
            target: None,
            worktree: None,
            repo: demo_dir.clone(),
            data_dir: None,
            demo: true,
            demo_dir: Some(demo_dir),
            demo_revision: None,
            xdg_data_home: None,
            config: None,
            xdg_config_home: None,
            home: None,
        }
    }

    fn demo_window(
        cx: &mut TestAppContext,
        log: review_ui::worker::Sender<String>,
    ) -> gpui::WindowHandle<ReviewApp> {
        window_on(cx, log, demo_options())
    }

    /// A window opening the review `options` name.
    fn window_on(
        cx: &mut TestAppContext,
        log: review_ui::worker::Sender<String>,
        options: Options,
    ) -> gpui::WindowHandle<ReviewApp> {
        let config = Config::default();
        cx.update(gpui_component::init);
        let fonts = cx.read(|cx| crate::code_font(&config.font, cx));
        let settings = launch::settings(
            Configured {
                config,
                path: None,
                problems: Vec::new(),
            },
            FrontEnd::Window,
        )
        .unwrap();
        let startup = Startup {
            process_started: Instant::now(),
            bench_scroll: None,
            exit_after_first_frame: false,
            qa: false,
        };

        cx.open_window(size(px(1000.), px(140.)), |window, cx| {
            ReviewApp::new(
                Box::new(move || launch::open(&options, &|_| {}, FrontEnd::Window)),
                fonts,
                settings,
                startup,
                log,
                window,
                cx,
            )
        })
    }

    fn begin_frame(cx: &TestAppContext, handle: AnyWindowHandle) {
        cx.update(|cx| {
            handle
                .update(cx, |_, window, cx| {
                    window.simulate_next_frame(cx);
                })
                .unwrap();
        });
    }

    fn frame(cx: &TestAppContext, handle: AnyWindowHandle) {
        begin_frame(cx, handle);
        cx.update(|cx| {
            handle
                .update(cx, |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
        });
    }

    /// Waits until the window shows a review, and `file` if given. A review that never opens
    /// hangs the test until nextest ends it, as `.config/nextest.toml` bounds every test.
    fn ready(cx: &TestAppContext, window: gpui::WindowHandle<ReviewApp>, file: Option<&str>) {
        loop {
            cx.run_until_parked();
            frame(cx, window.into());
            if cx.read(|cx| {
                window.read(cx).is_ok_and(|app| {
                    matches!(app.phase, Phase::Ready)
                        && !app.rows.hunks.is_empty()
                        && file.is_none_or(|file| app.shown_file() == Some(file))
                })
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The status line draws where review-ui fits it, its text measured as gpui shapes it,
    /// however narrow the window: the place at the code view's left edge, then the status,
    /// ending a gap before the newer revision, which ends the row, with wide characters
    /// narrower than two cells.
    ///
    /// gpui's test text system gives every character of the Basic Multilingual Plane one
    /// advance and ignores the font, its weight and its slant, so this checks wide characters
    /// a cell wide and where the pieces land, not how a real font shapes them.
    #[gpui::test]
    fn the_status_line_draws_where_it_is_fitted(cx: &mut TestAppContext) {
        use review_core::RevisionNumber;
        use review_core::demo::{DemoPaths, DemoRequest, fixture_dir, prepare};
        use review_ui::state::Snapshot;

        cx.executor().allow_parking();
        let log = review_ui::worker::Worker::start(|_: String| {});
        let window = demo_window(cx, log.sender());
        let handle: AnyWindowHandle = window.into();
        cx.simulate_window_resize(handle, size(px(1000.), px(600.)));
        ready(cx, window, None);
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    app.update_model(window, cx, |model| {
                        model.show_file("src/engine.rs");
                        model.mode = Mode::Diff;
                    });
                })
                .unwrap();
        });
        ready(cx, window, Some("src/engine.rs"));
        // Another window records revision 2, which a mark on revision 1 finds.
        let demo = demo_options().demo_dir.expect("the demo has a directory");
        let second = RevisionNumber::new(2).expect("2 is a revision");
        prepare(
            &DemoPaths::under(&demo),
            &fixture_dir(),
            DemoRequest::UpTo(second),
        )
        .unwrap();
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    app.dispatch(Action::ToggleApprove, window, cx);
                })
                .unwrap();
        });
        while !cx.read(|cx| {
            window
                .read(cx)
                .is_ok_and(|app| app.snapshot.as_ref().and_then(Snapshot::newer).is_some())
        }) {
            cx.run_until_parked();
            frame(cx, handle);
            std::thread::sleep(Duration::from_millis(5));
        }
        // The next key answers the frame that showed the mark's failure, which ends it.
        frame(cx, handle);
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    app.dispatch(Action::FocusDiff, window, cx);
                    app.update_model(window, cx, |model| model.notice("漢字".repeat(30)));
                })
                .unwrap();
        });
        // Each width with the message that shows and whether the newer revision does: a wide
        // character takes a cell here, so 32 and the ellipsis fit at 1000, where cells would
        // fit 16.
        let cut = format!("{}…", "漢字".repeat(16));
        let shows: [(f32, &[&str], bool); 3] = [
            (1000.0, &[cut.as_str()], true),
            (640.0, &["漢字…"], true),
            (420.0, &[], false),
        ];
        for (width, message, newer) in shows {
            cx.simulate_window_resize(handle, size(px(width), px(600.)));
            frame(cx, handle);
            cx.update(|cx| {
                window
                    .update(cx, |app, window, _| {
                        check_drawn_status(app, window, width, message, newer);
                    })
                    .unwrap();
            });
        }
    }

    /// Checks that the status line the last frame drew in a window `width` wide shows the
    /// place, then `message`, then the newer revision where `newer`, from the bounds gpui laid
    /// its pieces out in.
    fn check_drawn_status(
        app: &ReviewApp,
        window: &gpui::Window,
        width: f32,
        message: &[&str],
        newer: bool,
    ) {
        use review_ui::text::Pane;

        use super::render::{NOTICE_PADDING, STATUS_PADDING};

        let (row, pieces) = app.shown_row(Pane::Bars, 0).expect("the status line shows");
        let Some((place, rest)) = pieces.split_first() else {
            panic!("{width}: the place shows");
        };
        assert_eq!(place.text, "hunk 3/3", "{width}");
        let (pieces, newer) = match rest.split_last() {
            Some((notice, rest)) if newer => {
                assert_eq!(notice.text, "revision 2 available · R switches", "{width}");
                (rest, Some(notice))
            }
            _ => (rest, None),
        };
        let shown: Vec<&str> = pieces.iter().map(|piece| piece.text.as_str()).collect();
        assert_eq!(shown, message, "{width}: the message");
        // The row's end inside its padding, and where the status ends: a gap before the newer
        // revision's padding, or at the row's end.
        let end = f32::from(row.right()) - STATUS_PADDING;
        let gap = app.status_room(window).gap;
        let text_end = match newer {
            Some(notice) => {
                let right = f32::from(notice.bounds.right()) + NOTICE_PADDING;
                assert!((right - end).abs() < 0.5, "{width}: {right} ≠ {end}");
                f32::from(notice.bounds.left()) - NOTICE_PADDING - gap
            }
            None => end,
        };
        let (Some(first), Some(last)) = (pieces.first(), pieces.last()) else {
            return;
        };
        let right = f32::from(last.bounds.right());
        assert!(
            (right - text_end).abs() < 0.5,
            "{width}: the status ends at {right}, not {text_end}"
        );
        let place_end = f32::from(place.bounds.right());
        assert!(
            f32::from(first.bounds.left()) >= place_end + gap - 0.5,
            "{width}: the status starts inside the place, which ends at {place_end}"
        );
    }

    #[gpui::test]
    fn review_1_ordinary_draw_confirms_on_the_following_callback(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let log = review_ui::worker::Worker::start(|_: String| {});
        let window = demo_window(cx, log.sender());
        let handle: AnyWindowHandle = window.into();
        cx.simulate_window_resize(handle, size(px(1000.), px(10_000.)));
        ready(cx, window, None);
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    app.update_model(window, cx, |model| {
                        model.show_file("src/engine.rs");
                        model.mode = Mode::Diff;
                    });
                })
                .unwrap();
        });
        ready(cx, window, Some("src/engine.rs"));
        for _ in 0..4 {
            frame(cx, handle);
        }
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    app.update_model(window, cx, |model| {
                        model.dispatch(Action::FirstHunk);
                        model.diff_scroll.stop();
                    });
                })
                .unwrap();
        });
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| app.schedule_frame(window, cx, true))
                .unwrap();
        });
        frame(cx, handle);
        cx.update(|cx| {
            handle
                .update(cx, |_, window, cx| {
                    window.simulate_next_frame(cx);
                })
                .unwrap();
        });
        let second = cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    assert_eq!(app.hunk(), Some(0));
                    assert!(app.next_frame.is_none());
                    assert!(!app.publishes());
                    app.key(Action::ToggleScrollMode, false, window, cx);
                    assert!(
                        app.next_frame.is_some(),
                        "a target change schedules the platform draw"
                    );
                    app.key(Action::ToggleScrollMode, false, window, cx);
                    app.key(Action::NextHunk, false, window, cx);
                    assert_eq!(app.hunk(), Some(1));
                    app.rows.hunks[1].unit
                })
                .unwrap()
        });
        frame(cx, handle);
        cx.update(|cx| {
            window
                .update(cx, |app, _, _| {
                    assert!(
                        app.awaiting_frame.is_some(),
                        "the submitted draw recorded its targets"
                    );
                })
                .unwrap();
            handle
                .update(cx, |_, window, cx| {
                    window.simulate_next_frame(cx);
                })
                .unwrap();
        });
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    app.key(Action::ToggleApprove, false, window, cx);
                    assert!(app.pending.contains_key(&second));
                })
                .unwrap();
        });
    }

    #[gpui::test]
    fn frame_confirmation_focuses_the_settings_search_field(cx: &mut TestAppContext) {
        use gpui::Focusable as _;
        use review_ui::model::Field;

        cx.executor().allow_parking();
        let log = review_ui::worker::Worker::start(|_: String| {});
        let window = demo_window(cx, log.sender());
        let handle: AnyWindowHandle = window.into();
        ready(cx, window, None);
        cx.dispatch_keystroke(handle, Keystroke::parse("shift-t").unwrap());
        for _ in 0..4 {
            frame(cx, handle);
        }
        begin_frame(cx, handle);

        cx.dispatch_keystroke(handle, Keystroke::parse("tab").unwrap());
        frame(cx, handle);
        cx.update(|cx| {
            window
                .update(cx, |app, window, _| {
                    assert!(matches!(app.next_frame, Some(super::NextFrame::Confirm)));
                    assert!(!app.publishes());
                    assert!(app.overlay_focus.is_focused(window));
                })
                .unwrap();
        });
        begin_frame(cx, handle);
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    assert_eq!(app.presented_field(), Some(Field::SettingsSearch));
                    let input = app.input(Field::SettingsSearch).unwrap();
                    assert!(input.focus_handle(cx).is_focused(window));
                })
                .unwrap();
        });
    }

    #[gpui::test]
    fn review_1_copy_reads_the_presented_field_selection(cx: &mut TestAppContext) {
        use review_ui::model::Field;

        cx.executor().allow_parking();
        let log = review_ui::worker::Worker::start(|_: String| {});
        let window = demo_window(cx, log.sender());
        let handle: AnyWindowHandle = window.into();
        ready(cx, window, None);
        frame(cx, handle);
        let input = cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    app.key(Action::OpenFind, false, window, cx);
                    app.update_model(window, cx, |model| {
                        model.edit_field(Field::Filter, "apple pear");
                    });
                    app.input(Field::Filter).unwrap().clone()
                })
                .unwrap()
        });
        cx.update(|cx| input.update(cx, |input, cx| input.set_selected_range(0..5, cx)));
        frame(cx, handle);
        begin_frame(cx, handle);

        cx.update(|cx| input.update(cx, |input, cx| input.set_selected_range(6..10, cx)));
        cx.dispatch_keystroke(handle, Keystroke::parse("ctrl-c").unwrap());

        let copied = cx.read(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(copied.as_deref(), Some("apple"));
    }

    #[gpui::test]
    fn review_2_scrollbar_drag_wakes_a_platform_draw(cx: &mut TestAppContext) {
        use gpui::point;
        use gpui_component::scroll::ScrollbarHandle as _;

        cx.executor().allow_parking();
        let log = review_ui::worker::Worker::start(|_: String| {});
        let window = demo_window(cx, log.sender());
        let handle = window.into();
        ready(cx, window, None);
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    app.update_model(window, cx, |model| {
                        model.show_file("src/engine.rs");
                        model.mode = Mode::Diff;
                    });
                })
                .unwrap();
        });
        ready(cx, window, Some("src/engine.rs"));
        for _ in 0..6 {
            frame(cx, handle);
        }
        begin_frame(cx, handle);

        let before = cx.update(|cx| {
            window
                .update(cx, |app, _, cx| {
                    assert!(app.next_frame.is_none(), "the window is settled");
                    let bar = &app.lists.diff_bar;
                    let before = app.diff_scroll.offset();
                    bar.start_drag();
                    bar.set_offset(point(px(0.), px(0.)));
                    bar.end_drag();
                    cx.notify();
                    before
                })
                .unwrap()
        });
        assert!(before > 0.0, "the preview has scrolled");
        frame(cx, handle);
        assert!(cx.read(|cx| window.read(cx).unwrap().diff_scroll.offset()) < before);
    }

    #[gpui::test]
    fn frame_boundary_resize_then_space_before_the_platform_frame(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let log = review_ui::worker::Worker::start(|_: String| {});
        let window = demo_window(cx, log.sender());
        let handle: AnyWindowHandle = window.into();
        ready(cx, window, None);
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    app.update_model(window, cx, |model| model.show_file("src/engine.rs"));
                })
                .unwrap();
        });
        ready(cx, window, Some("src/engine.rs"));
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    app.update_model(window, cx, |model| model.mode = Mode::Diff);
                })
                .unwrap();
        });
        frame(cx, handle);
        frame(cx, handle);
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    app.update_model(window, cx, |model| {
                        model.dispatch(Action::LastHunk);
                        model.diff_scroll.stop();
                        model.diff_scroll.jump(0.);
                    });
                })
                .unwrap();
        });
        frame(cx, handle);
        frame(cx, handle);
        let units = cx.update(|cx| {
            window
                .update(cx, |app, _, _| {
                    assert_eq!(app.mode, Mode::Diff);
                    assert!(app.hunk().is_some());
                    app.hunk_units()
                })
                .unwrap()
        });
        cx.simulate_window_resize(handle, size(px(1000.), px(10_000.)));
        cx.dispatch_keystroke(handle, Keystroke::parse("space").unwrap());
        cx.update(|cx| {
            window
                .update(cx, |app, _, _| {
                    let marked: Vec<_> = app.pending.keys().copied().collect();
                    assert_eq!(marked, units, "the hunk selected off screen");
                })
                .unwrap();
        });
    }

    /// The middle of screen row `screen` of the diff, in the window.
    fn row_middle(app: &super::ReviewApp, screen: usize) -> gpui::Point<gpui::Pixels> {
        use gpui_component::scroll::ScrollbarHandle as _;
        let viewport = app.lists.handle(super::List::Diff).viewport_bounds();
        let row_height = app.sizes().row_height();
        let y = f32::from(viewport.top()) + (review_ui::scroll::float(screen) + 0.5) * row_height
            - app.offset_px(super::List::Diff);
        gpui::point(viewport.center().x, px(y))
    }

    /// The first screen row of the diff that shows a row of `kind`.
    fn first_row(app: &super::ReviewApp, kind: review_ui::rows::RowKind) -> usize {
        (0..app.rows.hunks.len() * 100)
            .find(|&screen| {
                app.rows
                    .row_on_screen(screen)
                    .is_some_and(|shown| shown.kind() == kind)
            })
            .expect("the diff shows the row")
    }

    /// A click acts once, through the pane's press alone, though the row under it changes
    /// before the button comes up: a gap opens by one step, and a fold row opens its unit and
    /// nothing at its place in the new rows, such as the gap that now leads the unit.
    #[gpui::test]
    fn a_click_on_a_gap_or_a_fold_row_acts_once(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseButton, VisualTestContext};
        use review_ui::config::DiffView;
        use review_ui::rows::RowKind;

        cx.executor().allow_parking();
        let log = review_ui::worker::Worker::start(|_: String| {});
        let window = demo_window(cx, log.sender());
        let handle: AnyWindowHandle = window.into();
        cx.simulate_window_resize(handle, size(px(1000.), px(600.)));
        ready(cx, window, None);
        // Its first hunk starts at line 40, after a gap of more than a step.
        let path = "scripts/install.sh";
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    app.update_model(window, cx, |model| {
                        model.show_file(path);
                        model.mode = Mode::Diff;
                    });
                })
                .unwrap();
        });
        ready(cx, window, Some(path));
        let mut visual = VisualTestContext::from_window(handle, cx);
        let mut click = |cx: &mut TestAppContext, find: &dyn Fn(&super::ReviewApp) -> usize| {
            cx.update(|cx| {
                window
                    .update(cx, |app, window, cx| {
                        app.update_model(window, cx, |model| {
                            model.diff_scroll.stop();
                            model.diff_scroll.jump(0.);
                        });
                    })
                    .unwrap();
            });
            for _ in 0..4 {
                frame(cx, handle);
            }
            let at =
                cx.read(|cx| row_middle(window.read(cx).unwrap(), find(window.read(cx).unwrap())));
            visual.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
            visual.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
        };
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    if app.folds.view != DiffView::Hunks {
                        app.key(Action::ToggleView, false, window, cx);
                    }
                })
                .unwrap();
        });

        click(cx, &|app| first_row(app, RowKind::Gap));
        let once = cx.read(|cx| window.read(cx).unwrap().folds.gaps.values().sum::<usize>());
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    let gap = first_row(app, RowKind::Gap);
                    app.update_model(window, cx, |model| {
                        let row = model.rows.rows_on_screen(gap..gap + 1).start;
                        model.open_gap(row);
                    });
                    let twice = app.folds.gaps.values().sum::<usize>();
                    assert_eq!(twice, 2 * once, "the click opened the gap by one step");
                    app.update_model(window, cx, |model| {
                        model.folds.gaps.clear();
                        model.dispatch(Action::FirstHunk);
                    });
                    app.key(Action::ToggleFold, false, window, cx);
                })
                .unwrap();
        });
        let unit = cx.read(|cx| window.read(cx).unwrap().rows.hunks[0].unit);
        assert!(cx.read(|cx| window.read(cx).unwrap().rows.is_folded(unit)));

        click(cx, &|app| first_row(app, RowKind::Fold));
        cx.update(|cx| {
            window
                .update(cx, |app, _, _| {
                    assert!(!app.rows.is_folded(unit), "the click opened the fold");
                    assert!(app.folds.gaps.is_empty(), "the click opened nothing else");
                })
                .unwrap();
        });
    }

    /// The options that open `main..feature` in a new repository under `dir`, where `feature`
    /// renames the demo's PDF from a path with a zero-width space, which the window shows as
    /// `<U+200B>`, to `docs/manual.pdf`, and changes it.
    #[cfg(all(feature = "pdf", debug_assertions))]
    fn renamed_pdf(dir: &std::path::Path) -> Options {
        let repo = dir.join("repo");
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env(
                    "GIT_CONFIG_GLOBAL",
                    concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/gitconfig"),
                )
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {output:?}");
        };
        let demo = |tree: &str| {
            let trees = concat!(env!("CARGO_MANIFEST_DIR"), "/../review-core/demo/trees");
            std::fs::read(format!("{trees}/{tree}/web/manual.pdf")).unwrap()
        };
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        git(&["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(repo.join("docs/old\u{200B}manual.pdf"), demo("base-1")).unwrap();
        git(&["add", "--all"]);
        git(&["commit", "--quiet", "-m", "base"]);
        git(&["checkout", "--quiet", "-b", "feature"]);
        std::fs::write(repo.join("docs/manual.pdf"), demo("head-1")).unwrap();
        git(&["rm", "--quiet", "docs/old\u{200B}manual.pdf"]);
        git(&["add", "--all"]);
        git(&["commit", "--quiet", "-m", "rename"]);
        Options {
            target: Some("main..feature".to_owned()),
            repo,
            data_dir: Some(dir.join("data")),
            demo: false,
            demo_dir: None,
            ..demo_options()
        }
    }

    /// A changed PDF's header ends its second row with the `View pages` button, whole at the
    /// row's end however narrow the window, and its status, a rename from a path with a
    /// zero-width space and `PDF`, is fitted to what the button leaves as the window draws it,
    /// the space shown as `<U+200B>`, and ends a gap before the button.
    ///
    /// It reads the button's bounds through gpui's debug selectors, which only a build with
    /// debug assertions records.
    #[cfg(all(feature = "pdf", debug_assertions))]
    #[gpui::test]
    fn the_header_status_leaves_the_pages_button_its_room(cx: &mut TestAppContext) {
        use gpui::VisualTestContext;
        use review_ui::text::Pane;

        use super::render::{GRID, HeaderRoom, Pages};

        cx.executor().allow_parking();
        let dir = std::env::temp_dir().join(format!("review-gui-pdf-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let log = review_ui::worker::Worker::start(|_: String| {});
        let window = window_on(cx, log.sender(), renamed_pdf(&dir));
        let handle: AnyWindowHandle = window.into();
        ready(cx, window, Some("docs/manual.pdf"));
        cx.update(|cx| {
            window
                .update(cx, |app, window, cx| {
                    app.update_model(window, cx, |model| model.mode = Mode::Diff);
                })
                .unwrap();
        });
        // The PDF's pages are read in the background before the button offers them.
        while !cx.read(|cx| window.read(cx).is_ok_and(|app| app.shows_pdf())) {
            cx.run_until_parked();
            frame(cx, handle);
            std::thread::sleep(Duration::from_millis(20));
        }
        let renamed = "renamed from docs/old<U+200B>manual.pdf";
        // Narrower, `PDF` makes way first, then the rename is cut: at 760 and 680 the whole
        // status would fit were the zero-width space measured as the raw text it stands for.
        let shows: [(f32, &[&str]); 5] = [
            (1000.0, &[renamed, " · ", "PDF"]),
            (760.0, &[renamed, " · ", "P…"]),
            (680.0, &["renamed from docs/old<U+200B>manual.p…"]),
            (600.0, &["renamed from docs/old<U+200B>m…"]),
            (520.0, &["renamed from docs/old<U…"]),
        ];
        let mut visual = VisualTestContext::from_window(handle, cx);
        for (width, expected) in shows {
            visual.simulate_resize(size(px(width), px(400.)));
            frame(&visual, handle);
            let button = visual.debug_bounds("view-pages").expect("the button shows");
            let label = visual
                .debug_bounds("view-pages-label")
                .expect("its label shows");
            visual.read(|cx| {
                let app = window.read(cx).unwrap();
                let HeaderRoom { room, pages, .. } = app.header_room();
                let Some(Pages { width: wide, .. }) = pages else {
                    panic!("a changed PDF's header offers its pages");
                };
                let (row, pieces) = app
                    .shown_row(Pane::Header, 1)
                    .expect("the header's second row shows");
                let texts: Vec<&str> = pieces.iter().map(|piece| piece.text.as_str()).collect();
                assert_eq!(texts, expected, "{width}");
                // The button, whole, ends the row inside its padding.
                let end = f32::from(row.right()) - GRID * 3.0;
                let right = f32::from(button.right());
                assert!(
                    (right - end).abs() < 0.5,
                    "{width}: the button ends at {right}, not {end}"
                );
                assert!(
                    (f32::from(button.size.width) - wide).abs() < 0.5,
                    "{width}: {button:?}"
                );
                assert!(
                    label.size.width > px(0.0)
                        && label.left() >= button.left()
                        && label.right() <= button.right(),
                    "{width}: the label {label:?} runs out of the button {button:?}"
                );
                // The status ends a gap before it, each piece after the last.
                let Some(last) = pieces.last() else {
                    return;
                };
                let status_end = f32::from(last.bounds.right());
                let button_start = f32::from(button.left()) - room.gap;
                assert!(
                    (status_end - button_start).abs() < 0.5,
                    "{width}: the status ends at {status_end}, not {button_start}"
                );
                for pair in pieces.windows(2) {
                    assert!(
                        pair[0].bounds.right() <= pair[1].bounds.left(),
                        "{width}: {pair:?}"
                    );
                }
            });
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
