//! The terminal's host of the model: terminal input in, the model's effects out, and one
//! frame after every batch of input.
//!
//! Everything that changes the model goes through [`App::update`], which runs the effects the
//! change queued: each background job on a thread of its own, so a slow language server never
//! holds up a mark's save; timers until they are due; and the clipboard and the title for the
//! terminal.
//! Each frame starts with the model's layout phase in the geometry of the panes the terminal
//! has now, then draws.
//!
//! Keys reach the model as review-gui's do: a text field taking typing gets its editing keys
//! first, as gpui-component's input binds them; everything else goes to the shared key
//! matcher with the context stack review-gui's element tree has, and keys the matcher leaves
//! go into the field.
//!
//! The mouse acts as review-gui's pointer does, on the panes of the last frame: the wheel
//! scrolls the list under it and, sideways or with Shift, pans the code; presses and drags
//! select text, fold and open tree rows, and move the files' divider; and under an overlay
//! only the overlay reacts.

use std::ops::Range;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Terminal;
use ratatui::backend::Backend;
use ratatui::layout::{Position, Rect};
use review_ui::frame::{List, Scale, Wheel};
use review_ui::keys::{KeyDown, Keystroke, Matcher, Outcome, Replay, Resolution, Target};
use review_ui::line_edit::{Edited, LineEdit};
use review_ui::model::{
    Action, Clickable, Completion, Driver, Effect, Field, Hit, Mode, Model, Opener, Overlay, Phase,
    Pointer, QuitKind, Reach, Settings, TextPress, Updated, list_of,
};
use review_ui::paint::display::DisplayLine;
use review_ui::paint::images::ComparisonPaint;
use review_ui::paint::{Palette, PaletteCache, bars};
use review_ui::rows::Body;
use review_ui::text::{Column, Pane, TextPos};

use crate::color::Colors;
use crate::draw::{self, Painted, Scene, SheetScroll, first_row};
use crate::graphics::{Graphics, Uploads};
use crate::images::{self, CellSize, Images, Prepared};
use crate::keys;
use crate::log::Log;
use crate::measure::{self, FRAME, GUTTER, MARKER, Panes, SIGN, buffer_numbers, halves};

/// How many rows one wheel event scrolls a list: one, as vim's default `mousescroll` does,
/// since a terminal already sends several events for one notch (Alacritty three, by its
/// `scrolling.multiplier`), so more would move many rows a notch and lose the reader's place.
const WHEEL_ROWS: i32 = 1;

/// How many cells one sideways turn of the wheel pans the code of the diff or the buffer.
const WHEEL_CELLS: f64 = 6.0;

/// How soon a second press on the same cell counts as a double click.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// How often the status line's spinner turns while the review opens.
const LOADING_FRAME: Duration = Duration::from_millis(100);

/// How often the status line's failure tint fades a step.
const FLASH_FRAME: Duration = Duration::from_millis(33);

/// How long background-only completions coalesce before drawing a trailing frame.
pub const BACKGROUND_FRAME: Duration = Duration::from_millis(16);

/// Coalesces background-only traffic to at most one frame per [`BACKGROUND_FRAME`] while
/// drawing immediately on first paint, input, signals, actionable publications and outgoing
/// terminal work, with a trailing deadline so the final completion draws once the queue goes
/// quiet.
#[derive(Debug, Clone, Copy)]
pub struct FrameCadence {
    drawn: bool,
    due_now: bool,
    trailing: Option<Instant>,
}

impl Default for FrameCadence {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameCadence {
    /// Starts with the first frame due immediately.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            drawn: false,
            due_now: true,
            trailing: None,
        }
    }

    /// Whether at least one frame has been drawn.
    #[must_use]
    pub const fn drawn(&self) -> bool {
        self.drawn
    }

    /// Notes a batch processed at `now`: `immediate` for input, signals, QA commands or end of
    /// input; `background` for background job completions and graphics updates.
    pub fn record(&mut self, now: Instant, immediate: bool, background: bool) {
        if immediate {
            self.due_now = true;
            self.trailing = None;
        } else if background {
            self.trailing.get_or_insert(now + BACKGROUND_FRAME);
        }
    }

    /// Notes that the event loop woke because its deadline expired (trailing frame, timer or
    /// animation step), so a frame draws now.
    pub fn note_timeout(&mut self) {
        self.due_now = true;
        self.trailing = None;
    }

    /// Whether a frame should draw at `now`; `urgent` covers actionable publications
    /// (`Model::publishes`), outgoing terminal items (`App::has_outgoing`), quitting, or a
    /// settled QA command waiting for its final frame.
    #[must_use]
    pub fn should_draw(&self, now: Instant, urgent: bool) -> bool {
        !self.drawn
            || self.due_now
            || urgent
            || self.trailing.is_some_and(|deadline| now >= deadline)
    }

    /// Notes that a frame was drawn, clearing any pending trailing deadline.
    pub fn did_draw(&mut self) {
        self.drawn = true;
        self.due_now = false;
        self.trailing = None;
    }

    /// Combines the app's own wake deadline with any due or trailing frame deadline.
    #[must_use]
    pub fn wake_at(&self, now: Instant, app_wake: Option<Instant>) -> Option<Instant> {
        if !self.drawn || self.due_now {
            return Some(now);
        }
        match (app_wake, self.trailing) {
            (Some(app), Some(trailing)) => Some(app.min(trailing)),
            (app, trailing) => app.or(trailing),
        }
    }
}

/// Something for the main loop to handle.
pub enum Message {
    /// A terminal event, read at `at`.
    Input { event: Event, at: Instant },
    /// A background job's completion.
    Done(Completion),
    /// A QA mode command line.
    Qa(String),
    /// The input ended or failed, which ends the app.
    InputEnded(String),
    /// A signal from outside the terminal, which the terminal's main loop handles.
    #[cfg(unix)]
    Signal(Signal),
    /// How the terminal shows images, once tmux said.
    Graphics(Graphics),
    /// A comparison's images, prepared for the terminal.
    Prepared(Box<Prepared>),
}

/// A signal the app acts on, from outside the terminal: raw mode keeps the terminal's own keys
/// from sending any.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// A hang-up, an interrupt or a termination, by its name: the app quits once the marks are
    /// saved, which nobody may be there to see.
    End(&'static str),
    /// The app continues after a stop: it takes the terminal again and draws it whole.
    Continue,
}

/// Waits for the next messages: until `wake` when it is given, else until one comes; then
/// takes every message waiting with it, as one batch.
///
/// Returns `None` once every sender is gone.
pub fn next_batch(receiver: &Receiver<Message>, wake: Option<Instant>) -> Option<Vec<Message>> {
    let first = match wake {
        Some(at) => match receiver.recv_timeout(at.saturating_duration_since(Instant::now())) {
            Ok(message) => Some(message),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return None,
        },
        None => Some(receiver.recv().ok()?),
    };
    Some(
        first
            .into_iter()
            .chain(std::iter::from_fn(|| receiver.try_recv().ok()))
            .collect(),
    )
}

/// What the terminal itself must do for the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outgoing {
    /// Puts the text on the clipboard.
    Copy(String),
    /// Puts the text in the primary selection.
    CopyPrimary(String),
    /// Sets the terminal's title.
    Title(String),
    /// An escape sequence of the app's own, such as one that drops an image.
    Escape(String),
}

/// A completion waiting for its time.
struct Timer {
    at: Instant,
    completion: Completion,
}

/// The last press of the mouse, to count a quick second one as a double click.
#[derive(Debug, Clone, Copy)]
struct Press {
    at: Instant,
    position: Position,
    count: usize,
}

/// The model as the terminal holds it.
pub struct App {
    driver: Driver,
    matcher: Matcher<review_ui::model::KeyFocus>,
    editor: LineEdit,
    sender: Sender<Message>,
    timers: Vec<Timer>,
    outbox: Vec<Outgoing>,
    log: Log,
    quitting: bool,
    colors: Colors,
    /// The palette of the look on screen in `colors`, kept between frames.
    palettes: PaletteCache,
    /// The panes of the last frame, which the mouse lands on.
    panes: Option<Panes>,
    /// What the last frame drew that a click acts on, and where.
    clickables: Vec<(Rect, Clickable)>,
    /// What the last frame drew in each cell, where a press lands in code and a right click
    /// copies the selection.
    painted: Painted,
    press: Option<Press>,
    /// What the left button went down on in the text of the pane pressed, which a drag from
    /// there selects whichever way it goes; none for a press that extends a selection.
    pressed: Option<Spot>,
    /// The list the last frame drew, whose rows the pointer lands on.
    listed: Option<Listed>,
    /// Where the cheat sheet or the overview is scrolled.
    sheet: SheetScroll,
    /// The overlay `sheet` belongs to, so each one opens at its top.
    sheet_of: Option<Overlay>,
    /// Whether the divider between the files and the diff is being dragged.
    resizing: bool,
    /// The terminal's images.
    images: Images,
}

impl App {
    /// The window over the review `opener` opens in the background, with `settings`, on a
    /// screen `area` large, sending job completions to `sender`.
    #[must_use]
    pub fn new(
        settings: Settings,
        opener: Opener,
        area: Rect,
        sender: Sender<Message>,
        colors: Colors,
        log: Log,
    ) -> Self {
        // The first frame shows the review opening, without the files pane.
        let opening = Panes::lay_out(
            area,
            settings.layout.sidebar,
            0,
            false,
            false,
            review_ui::paint::header::FILE_HEADER_ROWS,
        );
        let geometry = measure::opening(&opening, settings.code_size);
        let model = Model::new(settings, Scale::fixed(measure::sizes()), geometry);
        let matcher = Matcher::new(&model.settings.keymap);
        let mut app = Self {
            driver: Driver::new(model),
            matcher,
            editor: LineEdit::default(),
            sender,
            timers: Vec::new(),
            outbox: Vec::new(),
            log,
            quitting: false,
            colors,
            palettes: PaletteCache::default(),
            panes: None,
            clickables: Vec::new(),
            painted: Painted::default(),
            press: None,
            pressed: None,
            listed: None,
            sheet: SheetScroll::default(),
            sheet_of: None,
            resizing: false,
            images: Images::new(),
        };
        app.update(|model| model.open(opener));
        app
    }

    /// The model, to read.
    #[must_use]
    pub fn model(&self) -> &Model {
        self.driver.model()
    }

    /// The panes of the last frame.
    #[must_use]
    pub fn panes(&self) -> Option<&Panes> {
        self.panes.as_ref()
    }

    /// Where the cheat sheet or the overview is scrolled.
    #[must_use]
    pub fn sheet(&self) -> SheetScroll {
        self.sheet
    }

    /// Whether the model asked to quit, which it does once everything is saved.
    #[must_use]
    pub fn quitting(&self) -> bool {
        self.quitting
    }

    /// Whether background work the model started is still running, as review-gui's QA mode
    /// waits for it.
    #[must_use]
    pub fn busy(&self) -> bool {
        self.model().busy() || self.images.busy()
    }

    /// Whether the terminal has outgoing items (copies, title changes, escape sequences) waiting
    /// to be sent.
    #[must_use]
    pub fn has_outgoing(&self) -> bool {
        !self.outbox.is_empty()
    }

    /// What the terminal must do for the model since the last call.
    pub fn take_outgoing(&mut self) -> Vec<Outgoing> {
        std::mem::take(&mut self.outbox)
    }

    /// Changes the model with `change` and runs the effects it queued; returns what `change`
    /// returned, or `None` once the app closes, when it did not run.
    pub fn update<R>(&mut self, change: impl FnOnce(&mut Model) -> R) -> Option<R> {
        let Updated { value, effects } = self.driver.update(change);
        self.run(effects);
        value
    }

    /// Hands the model what a job or a timer handed back, even once the app closes, and runs
    /// the effects it queued.
    fn complete(&mut self, completion: Completion) {
        let effects = self.driver.complete(completion);
        self.run(effects);
    }

    /// Does what `action` does, as its key would.
    pub fn dispatch(&mut self, action: Action) {
        self.update(|model| model.dispatch(action));
    }

    /// Runs what the model asked for.
    fn run(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                // Each job runs on a thread of its own, so none waits behind a slow one.
                Effect::Spawn(job) => {
                    let sender = self.sender.clone();
                    job.start(move |completion| {
                        // The main loop is gone once the app quits; nothing waits for this.
                        sender.send(Message::Done(completion)).ok();
                    });
                }
                Effect::After(delay, completion) => self.timers.push(Timer {
                    at: Instant::now() + delay,
                    completion,
                }),
                Effect::Copy(text) => self.outbox.push(Outgoing::Copy(text)),
                Effect::CopyPrimary(text) => self.outbox.push(Outgoing::CopyPrimary(text)),
                Effect::Title(title) => self.outbox.push(Outgoing::Title(title)),
                Effect::ScrollSheet(step) => self.sheet.step(step),
                // A terminal is as full as its window; the window is the terminal's own.
                Effect::Fullscreen => {}
                Effect::Quit => self.quitting = true,
                Effect::Log(message) => self.log.write(&message),
            }
        }
    }

    /// Handles one message of the main loop.
    pub fn handle(&mut self, message: Message) {
        match message {
            Message::Input { event, at } => self.input(event, at),
            Message::Done(completion) => self.complete(completion),
            // QA lines are the QA loop's, and signals the terminal's main loop's.
            #[cfg(unix)]
            Message::Qa(_) | Message::Signal(_) => {}
            #[cfg(not(unix))]
            Message::Qa(_) => {}
            Message::Graphics(graphics) => self.images.set_graphics(graphics),
            Message::Prepared(prepared) => self.images.prepared(*prepared),
            Message::InputEnded(reason) => {
                self.log
                    .write(&format!("the terminal's input ended: {reason}"));
                // Nobody can answer the app any more; it quits once the marks are saved.
                self.update(|model| model.quit(QuitKind::Unattended));
            }
        }
    }

    /// Handles a terminal event that came at `at`.
    ///
    /// A click counts towards a double click by when it came, so a slow frame between two
    /// presses never makes them two single clicks.
    #[tracing::instrument(skip_all)]
    pub fn input(&mut self, event: Event, at: Instant) {
        match event {
            Event::Key(event) => self.key(&event),
            Event::Paste(text) => self.paste(&text),
            Event::Mouse(event) => self.mouse(event, at),
            // The next frame lays out at the new size.
            Event::Resize(..) | Event::FocusGained | Event::FocusLost => {}
        }
    }

    /// A terminal key event.
    pub fn key(&mut self, event: &KeyEvent) {
        if let Some(key) = keys::key_down(event) {
            self.key_down(&key);
        }
    }

    /// A key press, normalized.
    fn key_down(&mut self, key: &KeyDown) {
        self.update(Model::answer_frame);
        let now = Instant::now();
        let focus = self.model().presented_focus();
        let typing = self.model().presented_field();
        let contexts = focus.contexts();
        let target = Target {
            contexts: &contexts,
            focus,
            takes_text: focus.field().is_some(),
        };
        // The field's editing keys come first, as a text input's own bindings do, after the
        // keys waiting for a sequence they do not go on with.
        if let Some(field) = typing
            && !self.matcher.continues(key, &target)
        {
            let replays = self.matcher.flush(&target);
            self.replay(replays);
            if self.model().presented_field() != Some(field) {
                return;
            }
            self.follow_field(field);
            if let Some(edited) = self.editor.key(&key.keystroke) {
                if edited == Edited::Text {
                    self.edit_field(field);
                }
                return;
            }
        }
        let Resolution { replays, outcome } = self.matcher.key_down(key, &target, now);
        self.replay(replays);
        match outcome {
            // A terminal sends a held key's repeats as presses, so every key is one.
            Outcome::Dispatch(action) => {
                self.update(|model| model.key(action, false));
            }
            Outcome::Pending => {}
            Outcome::Unclaimed => self.type_key(&key.keystroke),
        }
        // Enter reaches the field after the keymap, as the input reports it.
        if let Some(field) = typing
            && is_plain(&key.keystroke, "enter")
        {
            self.update(|model| {
                if model.presented_field() == Some(field) {
                    model.submit_field(field);
                }
            });
        }
    }

    /// Does what keystrokes that waited for a sequence do once they form none.
    fn replay(&mut self, replays: Vec<Replay>) {
        for Replay { keystroke, action } in replays {
            match action {
                Some(action) => self.dispatch(action),
                None => self.type_key(&keystroke),
            }
        }
    }

    /// A keystroke no binding claims: a field taking typing edits or types it; elsewhere
    /// nothing takes it.
    fn type_key(&mut self, keystroke: &Keystroke) {
        let Some(field) = self.model().presented_field() else {
            return;
        };
        self.follow_field(field);
        if let Some(edited) = self.editor.key(keystroke) {
            if edited == Edited::Text {
                self.edit_field(field);
            }
            return;
        }
        if let Some(text) = keystroke.text() {
            self.editor.insert(text);
            self.edit_field(field);
        }
    }

    /// A bracketed paste: text for the field taking typing; anywhere else it is dropped with a
    /// note, never typed as keys, so a pasted space never approves anything.
    pub fn paste(&mut self, text: &str) {
        match self.model().presented_field() {
            Some(field) => {
                self.follow_field(field);
                self.editor.insert(text);
                self.edit_field(field);
            }
            None => {
                self.update(|model| {
                    model.notice("Paste ignored");
                });
            }
        }
    }

    /// Hands the editor's text to the model's `field`.
    fn edit_field(&mut self, field: Field) {
        let text = self.editor.text().to_owned();
        self.update(|model| model.edit_field(field, &text));
        self.follow_field(field);
    }

    /// Keeps the editor on the field taking typing.
    fn follow_field(&mut self, field: Field) {
        if let Some(state) = self
            .model()
            .fields()
            .into_iter()
            .find(|state| state.field == field)
        {
            self.editor.follow(&state);
        }
    }

    /// A mouse event that came at `at`, as review-gui's pointer acts: under an overlay only the
    /// overlay reacts.
    pub fn mouse(&mut self, event: MouseEvent, at: Instant) {
        let Some(panes) = self.panes else {
            return;
        };
        let position = Position::new(event.column, event.row);
        if event.kind == MouseEventKind::Down(MouseButton::Left) {
            self.pressed = None;
        }
        match self.model().overlay {
            Some(overlay) => self.overlay_mouse(overlay, &panes, event, position, at),
            None => self.main_mouse(&panes, event, position, at),
        }
    }

    /// The mouse over `overlay`: the wheel scrolls it, a press acts on a picker's or the
    /// settings' fields and entries as review-gui's does, its text selecting as the panes' does, and a
    /// right click on the selection copies it.
    fn overlay_mouse(
        &mut self,
        overlay: Overlay,
        panes: &Panes,
        event: MouseEvent,
        position: Position,
        at: Instant,
    ) {
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                match overlay {
                    Overlay::Settings => self.press_settings(panes, position),
                    Overlay::Picker => self.press_picker(panes, position),
                    Overlay::Help | Overlay::Overview | Overlay::Trust => {}
                }
                if let Some(area) = panes.around(Pane::Overlay)
                    && area.contains(position)
                {
                    let shift = event.modifiers.contains(KeyModifiers::SHIFT);
                    self.press_around(Pane::Overlay, area, position, shift, at);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => self.drag_to(panes, position, at),
            MouseEventKind::Up(MouseButton::Left) => {
                let target = self.clickable_at(position);
                self.update(|model| model.release_text(pointer(position, at), target.as_ref()));
            }
            MouseEventKind::Up(MouseButton::Right) => self.right_click(position),
            MouseEventKind::Moved if self.model().pressed_pane().is_some() => {
                self.update(Model::cancel_press);
            }
            _ => self.overlay_wheel(overlay, panes, event, position),
        }
    }

    /// The wheel over `overlay` scrolls the cheat sheet or the overview, or the entries of a
    /// picker or the settings under the pointer.
    fn overlay_wheel(
        &mut self,
        overlay: Overlay,
        panes: &Panes,
        event: MouseEvent,
        position: Position,
    ) {
        let Some(rows) = wheel_rows(event.kind) else {
            return;
        };
        let list = match overlay {
            Overlay::Help | Overlay::Overview => {
                if self.model().settings.mouse.scroll {
                    self.sheet.scroll_by(rows);
                }
                return;
            }
            Overlay::Picker => panes
                .picker
                .filter(|at| at.list.contains(position))
                .map(|_| List::Picker),
            Overlay::Settings => panes
                .settings
                .filter(|at| at.list.contains(position))
                .map(|_| List::Settings),
            Overlay::Trust => None,
        };
        if let Some(list) = list {
            self.update(|model| model.wheel_list(list, notches(rows)));
        }
    }

    /// The mouse over the files, the diff and the buffer: the wheel scrolls the list under it
    /// and pans the code of the diff and the buffer sideways, or with Shift; a press acts as
    /// review-gui's does on what is under it, a drag selects text or moves the divider, and a
    /// right click on the selection copies it.
    fn main_mouse(&mut self, panes: &Panes, event: MouseEvent, position: Position, at: Instant) {
        let list = self.list_at(panes, position);
        let shift = event.modifiers.contains(KeyModifiers::SHIFT);
        let pannable = matches!(list, Some(List::Diff | List::Buffer));
        match event.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp if shift && pannable => {
                let cells = if event.kind == MouseEventKind::ScrollDown {
                    WHEEL_CELLS
                } else {
                    -WHEEL_CELLS
                };
                self.pan(list, cells);
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                if let (Some(list), Some(rows)) = (list, wheel_rows(event.kind)) {
                    self.update(|model| model.wheel_list(list, notches(rows)));
                }
            }
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => {
                let cells = if event.kind == MouseEventKind::ScrollRight {
                    WHEEL_CELLS
                } else {
                    -WHEEL_CELLS
                };
                self.pan(list, cells);
            }
            MouseEventKind::Down(MouseButton::Left) => self.press_at(panes, position, shift, at),
            MouseEventKind::Drag(MouseButton::Left) => self.drag_to(panes, position, at),
            MouseEventKind::Up(MouseButton::Left) => {
                let resized = std::mem::take(&mut self.resizing);
                self.update(|model| {
                    if resized {
                        model.remember_layout();
                    }
                    model.release_text(pointer(position, at), None);
                });
            }
            // A right click on the selection copies it, as `y` does, and leaves it as it is.
            MouseEventKind::Up(MouseButton::Right) => self.right_click(position),
            // The button came up somewhere the terminal did not report: the press ends.
            MouseEventKind::Moved if self.model().pressed_pane().is_some() => {
                self.update(Model::cancel_press);
            }
            _ => {}
        }
    }

    /// Pans the code of `list` sideways by `cells`, right when positive.
    fn pan(&mut self, list: Option<List>, cells: f64) {
        match list {
            Some(List::Diff) => {
                self.update(|model| model.pan_text(cells));
            }
            Some(List::Buffer) => {
                self.update(|model| model.pan_buffer(cells));
            }
            _ => {}
        }
    }

    /// A press on the settings at `position`: on the search it gives it the keys, and beside
    /// the panel it closes it.
    fn press_settings(&mut self, panes: &Panes, position: Position) {
        let Some(at) = panes.settings else {
            return;
        };
        if !self.model().settings.mouse.navigate {
            return;
        }
        let in_panel =
            at.area.contains(position) || at.edge.is_some_and(|edge| edge.contains(position));
        if !in_panel {
            self.dispatch(Action::SettingsClose);
        } else if at.search.contains(position) {
            self.dispatch(Action::SettingsSearch);
        }
    }

    /// A press on the picker at `position`: on the query it gives it the keys.
    fn press_picker(&mut self, panes: &Panes, position: Position) {
        if self.model().settings.mouse.navigate
            && panes.picker.is_some_and(|at| at.query.contains(position))
        {
            self.dispatch(Action::PickerEdit);
        }
    }

    /// The list at `position`.
    fn list_at(&self, panes: &Panes, position: Position) -> Option<List> {
        if panes
            .sidebar
            .is_some_and(|sidebar| sidebar.tree.contains(position))
        {
            return Some(List::Tree);
        }
        panes.list.contains(position).then(|| {
            if self.buffer_shown() {
                List::Buffer
            } else {
                List::Diff
            }
        })
    }

    /// Whether the file buffer shows rather than the diff.
    fn buffer_shown(&self) -> bool {
        self.model().mode == Mode::Buffer && self.model().buffer.is_some()
    }

    /// A right click at `position`, handed to the model with the text the last frame painted
    /// as selected there, if any.
    fn right_click(&mut self, position: Position) {
        let on = self.painted.selected(position);
        self.update(|model| model.right_click(on));
    }

    /// Counts a press on the divider at `position`, which came at `at`, as a quick series of
    /// presses on the same cell, and returns which press of the series it is; the model counts
    /// clicks on text.
    fn count_press(&mut self, position: Position, at: Instant) -> usize {
        let count = match self.press {
            Some(last) if last.position == position && at - last.at < DOUBLE_CLICK => {
                last.count + 1
            }
            _ => 1,
        };
        self.press = Some(Press {
            at,
            position,
            count,
        });
        count
    }

    /// A press of the left button at `position`, extending a selection when `shift`: on the
    /// divider it starts a drag or, double, resets the files' width; on text, the text there.
    fn press_at(&mut self, panes: &Panes, position: Position, shift: bool, at: Instant) {
        if panes
            .divider
            .is_some_and(|divider| divider.contains(position))
        {
            if !self.model().settings.mouse.navigate {
                return;
            }
            if self.count_press(position, at) >= 2 {
                self.resizing = false;
                self.update(Model::reset_sidebar_width);
            } else {
                self.resizing = true;
            }
            return;
        }
        let around = [Pane::Tree, Pane::Files, Pane::Header, Pane::Bars];
        if let Some((pane, area)) = around.into_iter().find_map(|pane| {
            let area = panes.around(pane)?;
            area.contains(position).then_some((pane, area))
        }) {
            self.press_around(pane, area, position, shift, at);
            return;
        }
        if !panes.list.contains(position) {
            return;
        }
        let pane = if self.buffer_shown() {
            Pane::Source
        } else {
            Pane::Diff
        };
        // A shift-press extends a selection in its own column; anything else starts in the
        // column under the pointer.
        let column = match self.model().selection() {
            Some(selection) if shift && selection.pane == pane => selection.column,
            _ => self.column_at(panes, pane, position.x),
        };
        let Some((spot, screen)) = self.text_pos(panes, pane, column, position) else {
            return;
        };
        let press = TextPress {
            pane,
            column,
            pos: spot.place(),
            screen,
            extend: shift,
            target: None,
            pointer: pointer(position, at),
        };
        self.press_on(spot, press);
    }

    /// Makes `press` on `spot`, at the place a click there acts on, where navigating goes.
    ///
    /// A press that extends a selection then ends it as far as a drag from its start reaching
    /// `spot` selects; any other keeps `spot`, which a drag from there selects from.
    fn press_on(&mut self, spot: Spot, press: TextPress) {
        let extends = self
            .model()
            .selection()
            .filter(|selection| press.extend && selection.pane == press.pane);
        let reach =
            extends.map(|selection| Reach::to(drag_ends(&Spot::at(selection.anchor), &spot).head));
        if reach.is_none() {
            self.pressed = Some(spot);
        }
        let at = press.pointer;
        self.update(|model| {
            model.press_text(press);
            if reach.is_some() {
                model.drag_text(at, reach);
            }
        });
    }

    /// The pointer dragged to `position` with the button down: the divider follows it, or the
    /// selection extends there, scrolling a row at a time past the list's edges.
    fn drag_to(&mut self, panes: &Panes, position: Position, at: Instant) {
        if self.resizing {
            let width = review_ui::panes::sidebar_cells(
                review_ui::panes::SidebarWidth::Set(f32::from(position.x)),
                0,
                panes.area.width,
            );
            self.update(|model| model.set_sidebar_width(f32::from(width)));
            return;
        }
        let Some(pane) = self.model().pressed_pane() else {
            return;
        };
        if let Some(area) = panes.around(pane) {
            let spot = self.around_pos(pane, area, position).map(|(spot, _)| spot);
            self.drag_over(position, spot, at);
            return;
        }
        let Some(list) = list_of(pane) else {
            return;
        };
        let area = panes.list;
        let overshoot = if position.y < area.top() {
            -1.0
        } else if position.y >= area.bottom() {
            1.0
        } else {
            0.0
        };
        if overshoot != 0.0 {
            self.update(|model| model.scroll_list_by(list, overshoot));
        }
        let column = self
            .model()
            .selection()
            .map_or(Column::Whole, |selection| selection.column);
        let spot = self
            .text_pos(panes, pane, column, position)
            .map(|(spot, _)| spot);
        self.drag_over(position, spot, at);
    }

    /// The pointer dragged to `position`, over `spot` of the pane pressed if over its text at
    /// all: the selection runs from where the press went down to there, as [`drag_ends`] says.
    fn drag_over(&mut self, position: Position, spot: Option<Spot>, at: Instant) {
        let from = self.pressed.clone().or_else(|| {
            let selection = self.model().selection()?;
            Some(Spot::at(selection.anchor))
        });
        // A selection a press extended keeps its start.
        let turns = self.pressed.is_some();
        let reach = spot.zip(from).map(|(to, from)| {
            let Ends { anchor, head } = drag_ends(&from, &to);
            Reach {
                head,
                anchor: turns.then_some(anchor),
            }
        });
        self.update(|model| model.drag_text(pointer(position, at), reach));
    }

    /// The column of the diff at `x`: a half of the side-by-side diff, or the whole width.
    fn column_at(&self, panes: &Panes, pane: Pane, x: u16) -> Column {
        if pane != Pane::Diff || !self.model().side_by_side() {
            return Column::Whole;
        }
        let (left, _) = halves(panes.list.width);
        if x < panes.list.x + FRAME + left {
            Column::Left
        } else {
            Column::Right
        }
    }

    /// What the pointer at `position` lands on in `pane`'s text, reading a pair's line from
    /// `column`, and the screen row it is on: above the list, the start of its first row; below
    /// it, or past the last row, the end of its last, though the screen row stays the one the
    /// pointer is on.
    fn text_pos(
        &self,
        panes: &Panes,
        pane: Pane,
        column: Column,
        position: Position,
    ) -> Option<(Spot, usize)> {
        let model = self.model();
        let list = list_of(pane)?;
        let area = panes.list;
        let last_row = model.list_rows(list).checked_sub(1)?;
        let first = first_row(model, list);
        let (pointed, edge) = if position.y < area.top() {
            (first, Some(false))
        } else if position.y >= area.bottom() {
            (
                first + usize::from(area.height.saturating_sub(1)),
                Some(true),
            )
        } else {
            // Over the list, the row the last frame drew there, whose cells the pointer lands
            // on, whatever scrolled since, as a turn of the wheel before the press.
            let drawn = self
                .listed
                .filter(|drawn| drawn.list == list)
                .map_or(first, |drawn| drawn.first);
            (drawn + usize::from(position.y - area.top()), None)
        };
        let row = pointed.min(last_row);
        let spot = match pane {
            Pane::Diff => {
                let line = model.rows.row_on_screen(row)?;
                let end = model.diff_pos(&line, column, Hit::End)?;
                match edge {
                    Some(false) => Spot::at(model.diff_pos(&line, column, Hit::Start)?),
                    Some(true) => Spot::at(end),
                    None => self
                        .row_spot(panes, Some(&line), column, row, position, |byte| {
                            model
                                .diff_pos(&line, column, Hit::Byte(byte))
                                .unwrap_or(end)
                        })
                        .unwrap_or(Spot::at(end)),
                }
            }
            Pane::Source => {
                let len = model.copyable(pane, column, row).map_or(0, str::len);
                let pos = |col: usize| TextPos {
                    row,
                    col: col.min(len),
                };
                match edge {
                    Some(false) => Spot::at(pos(0)),
                    Some(true) => Spot::at(pos(len)),
                    None => self
                        .row_spot(panes, None, column, row, position, pos)
                        .unwrap_or(Spot::at(pos(len))),
                }
            }
            Pane::Tree | Pane::Files | Pane::Header | Pane::Bars | Pane::Title | Pane::Overlay => {
                return None;
            }
        };
        Some((spot, pointed))
    }

    /// A press of the left button at `position` on `pane`, drawn in `area`, extending a
    /// selection when `shift`, on what the last frame drew there that a click acts on.
    fn press_around(
        &mut self,
        pane: Pane,
        area: Rect,
        position: Position,
        shift: bool,
        at: Instant,
    ) {
        let Some((spot, screen)) = self.around_pos(pane, area, position) else {
            return;
        };
        let target = self.clickable_at(position);
        let press = TextPress {
            pane,
            column: Column::Whole,
            pos: spot.place(),
            screen,
            extend: shift,
            target,
            pointer: pointer(position, at),
        };
        self.press_on(spot, press);
    }

    /// What the last frame drew at `position` that a click acts on.
    fn clickable_at(&self, position: Position) -> Option<Clickable> {
        self.clickables
            .iter()
            .find(|(at, _)| at.contains(position))
            .map(|(_, clickable)| clickable.clone())
    }

    /// What the pointer at `position` lands on in the text the last frame drew in `area`, where
    /// `pane` around the lists shows, and the row it is on, which may be past the last: above
    /// the area, the start of its first row; below it or its last row, the end of the last.
    fn around_pos(&self, pane: Pane, area: Rect, position: Position) -> Option<(Spot, usize)> {
        let model = self.model();
        // As that frame drew it, whatever moved since, as a turn of the wheel before the press.
        let drawn = model.drawn(pane)?;
        let last = drawn.first + drawn.rows.len().checked_sub(1)?;
        let y = position
            .y
            .clamp(area.top(), area.bottom().saturating_sub(1));
        let pointed = drawn.first + usize::from(y - area.y);
        let row = pointed.min(last);
        let text = model.copyable(pane, Column::Whole, row).unwrap_or_default();
        let pos = |col: usize| TextPos { row, col };
        let spot = if position.y < area.top() {
            Spot::at(pos(0))
        } else if position.y >= area.bottom() || pointed > last {
            Spot::at(pos(text.len()))
        } else {
            let glyphs = glyph_cells(text);
            let glyph = |cell: usize| glyphs.get(cell)?.as_ref();
            let at = position.x.checked_sub(area.x).map(usize::from);
            spot_in(glyph, glyphs.len(), text.len(), at, pos)
        };
        Some((spot, pointed))
    }

    /// What the pointer at `position` lands on in the text screen row `row` draws in `pane`,
    /// reading a pair's line from `column`, as the last frame drew it, with `pos` placing a byte
    /// of that text; `None` on a row without code, such as one of the tool's own left of its
    /// text.
    fn row_spot(
        &self,
        panes: &Panes,
        diff: Option<&review_ui::rows::Row>,
        column: Column,
        row: usize,
        position: Position,
        pos: impl Fn(usize) -> TextPos,
    ) -> Option<Spot> {
        let model = self.model();
        let area = panes.list;
        let (text, cells) = match diff {
            None => {
                let buffer = model.buffer.as_ref()?;
                let code_at = area.x + MARKER + buffer_numbers(buffer.lines.lines.len());
                (buffer.line(row), code_at..area.right())
            }
            Some(line) => {
                let (left, _) = halves(area.width);
                let (lead, end) = match &line.body {
                    Body::Code(_) => (area.x + FRAME, area.right()),
                    Body::Pair(_) => match column {
                        Column::Left => (area.x + FRAME, area.x + FRAME + left),
                        Column::Right => (
                            area.x + FRAME + left + crate::measure::DIVIDER,
                            area.right(),
                        ),
                        Column::Whole => return None,
                    },
                    // The text the tool's own row drew, from where it drew it.
                    Body::Note(_) => {
                        let text_at = crate::draw::diff::note_text_at(model, line, area)?;
                        let at = position.x.checked_sub(text_at)?;
                        let text = model.diff_shown(line, column)?;
                        let glyphs = glyph_cells(text);
                        let glyph = |cell: usize| glyphs.get(cell)?.as_ref();
                        let at = Some(usize::from(at));
                        return Some(spot_in(glyph, glyphs.len(), text.len(), at, pos));
                    }
                };
                (model.diff_shown(line, column)?, lead + GUTTER + SIGN..end)
            }
        };
        // The cells hold bytes of the text the frame drew there, which a change since, such as
        // another file shown, makes another text.
        if !self.painted.drew(position.y, &cells, text) {
            return None;
        }
        let glyph = |cell: usize| {
            let x = cells.start.checked_add(u16::try_from(cell).ok()?)?;
            self.painted.glyph(Position::new(x, position.y))
        };
        let at = position.x.checked_sub(cells.start).map(usize::from);
        Some(spot_in(glyph, cells.len(), text.len(), at, pos))
    }

    /// Runs the timers due at `now`, oldest first, and replays keys whose sequence timed out.
    pub fn tick(&mut self, now: Instant) {
        loop {
            let due = self
                .timers
                .iter()
                .enumerate()
                .filter(|(_, timer)| timer.at <= now)
                .min_by_key(|(_, timer)| timer.at)
                .map(|(index, _)| index);
            let Some(index) = due else {
                break;
            };
            let Timer { completion, .. } = self.timers.remove(index);
            self.complete(completion);
        }
        if self
            .matcher
            .deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            let focus = self.model().presented_focus();
            let contexts = focus.contexts();
            let target = Target {
                contexts: &contexts,
                focus,
                takes_text: focus.field().is_some(),
            };
            let replays = self.matcher.timeout(&target, now);
            self.replay(replays);
        }
    }

    /// When the main loop must wake by itself: at once for the opened review or a capture that
    /// waits to show with the next frame while it `draws`, else a timer, the key matcher's
    /// deadline, the end of a copy's flash while it `draws`, or the next step of something
    /// animating on screen; `None` waits for input.
    #[must_use]
    pub fn wake_at(&self, now: Instant, draws: bool) -> Option<Instant> {
        if draws && self.model().publishes() {
            return Some(now);
        }
        let animation = if matches!(self.model().phase, Phase::Loading) {
            Some(now + LOADING_FRAME)
        } else if bars::flashing(self.model(), now) {
            Some(now + FLASH_FRAME)
        } else {
            None
        };
        self.timers
            .iter()
            .map(|timer| timer.at)
            .chain(self.matcher.deadline())
            .chain(self.model().flash_ends().filter(|_| draws))
            .chain(animation)
            .min()
    }

    /// Shows the opened review or the capture that waits for the next frame, if nothing holds
    /// it back; the frame drawn next shows it, and its outgoing items, such as the title, go
    /// with that frame.
    pub fn publish(&mut self) {
        if self.model().publishes() {
            self.update(Model::publish);
        }
    }

    /// Lays out and draws one frame on `terminal`: the opened review or the capture waiting to
    /// show, the panes at its size, the model's layout phase against them, then every pane.
    ///
    /// The review and its captures show only here, after the input handled since the last
    /// frame, so every key acts on what the last frame showed.
    ///
    /// # Errors
    ///
    /// Returns the terminal's error when it cannot be measured or drawn to.
    #[tracing::instrument(skip_all)]
    pub fn render<B: Backend>(&mut self, terminal: &mut Terminal<B>) -> Result<(), B::Error> {
        let frame = self.render_frame(terminal)?;
        self.present(frame);
        Ok(())
    }

    pub(crate) fn present(&mut self, frame: review_ui::model::PresentedFrame) {
        self.driver.present(frame);
    }

    pub(crate) fn render_frame<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
    ) -> Result<review_ui::model::PresentedFrame, B::Error> {
        self.publish();
        terminal.autoresize()?;
        let area = terminal.get_frame().area();
        if let Some(field) = self.model().typing_field() {
            self.follow_field(field);
        }
        // The model reads and decodes images only while the terminal shows them.
        let shows = self.images.cell().is_some();
        if self.model().shows_images() != shows {
            self.update(|model| model.show_images(shows));
        }
        let mut panes = Panes::new(area, self.model());
        let comparison = self.comparison();
        if comparison.is_some() {
            images::lay_out(&mut panes);
        }
        let geometry = measure::geometry(&panes, self.model());
        let now = Instant::now();
        self.update(|model| model.layout(geometry, now));
        self.images
            .follow(comparison.as_ref(), &panes, &self.sender);
        self.drop_images(false);
        // Each sheet opens at its top.
        let overlay = self.model().overlay;
        if overlay != self.sheet_of {
            self.sheet_of = overlay;
            self.sheet = SheetScroll::default();
        }
        let Self {
            driver,
            editor,
            sheet,
            colors,
            palettes,
            images,
            clickables,
            painted,
            ..
        } = self;
        let model = driver.model();
        let palette = palettes.palette(model, *colors == Colors::Indexed);
        // Painting the buffer, then ratatui's diff of it against the last frame and the write of
        // what changed to the terminal.
        // This is ratatui's `draw` without its handling of the cursor, which the app hides as it
        // takes the terminal over and shows as it gives the terminal back.
        // ratatui's terminal then never hides the cursor, so it writes nothing when it drops; a
        // failed write there is reported with `eprintln!`, which panics on a terminal that went
        // away.
        let drawing = tracing::info_span!("terminal_draw").entered();
        let mut frame = terminal.get_frame();
        let scene = Scene {
            palette,
            panes: &mut panes,
            editor,
            sheet,
            clickables,
            painted,
            comparison: comparison.as_ref(),
            images: images.drawn(),
        };
        let drawn = draw::frame(frame.buffer_mut(), *colors, model, scene, now);
        terminal.flush()?;
        terminal.swap_buffers();
        terminal.backend_mut().flush()?;
        drawing.exit();
        let list = if self.buffer_shown() {
            List::Buffer
        } else {
            List::Diff
        };
        self.listed = Some(Listed {
            list,
            first: first_row(self.model(), list),
        });
        let buffer = if self.buffer_shown() && panes.list.width > 0 {
            let first = first_row(self.model(), List::Buffer);
            first..first + usize::from(panes.list.height)
        } else {
            0..0
        };
        let picker = panes
            .picker
            .filter(|at| at.list.width > 0)
            .map_or(0..0, |at| {
                let first = first_row(self.model(), List::Picker);
                first..first + usize::from(at.list.height)
            });
        let frame = self
            .model()
            .frame_targets(&review_ui::model::FrameCoverage {
                diff: drawn.diff,
                buffer,
                picker,
                said: drawn.said,
            });
        self.panes = Some(panes);
        let dropped = self.update(|model| {
            drawn.text.into_iter().fold(false, |dropped, (pane, rows)| {
                model.show_text(pane, rows) || dropped
            })
        });
        // The frame showed a selection whose text has changed since; the next one shows it
        // gone.
        if dropped == Some(true) {
            return self.render_frame(terminal);
        }
        Ok(frame)
    }

    /// The comparison the diff pane shows, while the terminal shows images, as the model knows,
    /// and the diff, not the buffer, has the pane.
    fn comparison(&self) -> Option<ComparisonPaint> {
        let model = self.model();
        if model.mode == Mode::Buffer && model.buffer.is_some() {
            return None;
        }
        review_ui::paint::images::comparison(model, &Palette::of(model))
    }

    /// Takes in how the terminal shows images, as far as it says without tmux.
    pub fn set_graphics(&mut self, graphics: Graphics) {
        self.images.set_graphics(graphics);
    }

    /// Takes in the terminal's cell size in pixels, as it reports it before a frame.
    pub fn set_cell(&mut self, cell: Option<CellSize>) {
        self.images.set_cell(cell);
    }

    /// Has the terminal drop the images no frame draws any more, and with `all`, every image
    /// the app showed, as it quits.
    pub fn drop_images(&mut self, all: bool) {
        let drops = Uploads::drops(all);
        if !drops.is_empty() {
            self.outbox.push(Outgoing::Escape(drops));
        }
    }
}

/// A list as a frame drew it.
#[derive(Debug, Clone, Copy)]
struct Listed {
    /// Which list.
    list: List,
    /// The first of its screen rows on screen.
    first: usize,
}

/// What a cell under the pointer shows of a row's text.
#[derive(Debug, Clone)]
enum Spot {
    /// A glyph drawn there, by its bytes, with whether the cell is the glyph's first and
    /// whether it is its last, as a wide glyph's cells are not both.
    Glyph {
        bytes: Range<TextPos>,
        first: bool,
        last: bool,
    },
    /// No glyph: the text between the glyphs beside the cell, which it does not show, as the
    /// text a clip marker stands for, or none on a blank past the text's end; a click there
    /// acts at `click`.
    Gap {
        bytes: Range<TextPos>,
        click: TextPos,
    },
}

impl Spot {
    /// A place between characters, as above a list or past its rows.
    fn at(pos: TextPos) -> Self {
        Self::Gap {
            bytes: pos..pos,
            click: pos,
        }
    }

    /// Where a click there acts.
    fn place(&self) -> TextPos {
        match self {
            Self::Glyph { bytes, .. } => bytes.start,
            Self::Gap { click, .. } => *click,
        }
    }

    /// The text it shows, or a gap stands for.
    fn bytes(&self) -> &Range<TextPos> {
        match self {
            Self::Glyph { bytes, .. } | Self::Gap { bytes, .. } => bytes,
        }
    }

    /// Where a selection starting there begins going `forward`, or ends going back: before
    /// a glyph and after it, so it takes the glyph either way, and past a gap and before it,
    /// so it never takes the text the gap does not show.
    fn anchor(&self, forward: bool) -> TextPos {
        let bytes = self.bytes();
        match (self, forward) {
            (Self::Glyph { .. }, true) | (Self::Gap { .. }, false) => bytes.start,
            (Self::Glyph { .. }, false) | (Self::Gap { .. }, true) => bytes.end,
        }
    }

    /// Where a drag that reaches it ends going `forward`, or begins going back: past a glyph
    /// once at its last cell and before it once at its first, as a drag over a wide glyph takes
    /// it once it is over all of it, and short of a gap's text either way.
    fn reached(&self, forward: bool) -> TextPos {
        match self {
            Self::Glyph { bytes, first, last } => match (forward, *first, *last) {
                (true, _, true) | (false, false, _) => bytes.end,
                (true, _, false) | (false, true, _) => bytes.start,
            },
            Self::Gap { bytes, .. } if forward => bytes.start,
            Self::Gap { bytes, .. } => bytes.end,
        }
    }
}

/// The ends of a selection.
#[derive(Debug, Clone, Copy)]
struct Ends {
    /// Where it starts.
    anchor: TextPos,
    /// Where it ends now.
    head: TextPos,
}

/// The selection a drag from `from` to `to` makes over a terminal's cells, as a terminal selects:
/// it takes the glyph it starts on and the one it reaches, whichever way it goes, and never the
/// text a gap does not show.
fn drag_ends(from: &Spot, to: &Spot) -> Ends {
    let forward = to.reached(false) >= from.anchor(true);
    if forward {
        Ends {
            anchor: from.anchor(true),
            head: to.reached(true).max(from.bytes().end),
        }
    } else {
        Ends {
            anchor: from.anchor(false),
            head: to.reached(false).min(from.bytes().start),
        }
    }
}

/// What cell `at` shows of a row's text `len` bytes long, of the `cells` cells from where the
/// text may start, whose glyphs `glyph` gives by their bytes, with `pos` placing a byte of the
/// text; `at` is `None` left of those cells.
///
/// A cell that shows no glyph, such as a clip marker's, the blanks of a glyph cut by an edge
/// or the cells past the text, stands for the text between the glyphs beside it, from the
/// text's start or to its end where it has none on that side.
fn spot_in<'a>(
    glyph: impl Fn(usize) -> Option<&'a Range<usize>>,
    cells: usize,
    len: usize,
    at: Option<usize>,
    pos: impl Fn(usize) -> TextPos,
) -> Spot {
    let glyph = |cell: usize| if cell < cells { glyph(cell) } else { None };
    if let Some(index) = at
        && let Some(bytes) = glyph(index)
    {
        let shows = |other: Option<usize>| other.and_then(glyph) == Some(bytes);
        return Spot::Glyph {
            bytes: pos(bytes.start)..pos(bytes.end),
            first: !shows(index.checked_sub(1)),
            last: !shows(index.checked_add(1)),
        };
    }
    let split = at.map_or(0, |index| index.min(cells));
    let before = (0..split).rev().find_map(glyph);
    let after = (split..cells).find_map(glyph);
    let start = before.map_or(0, |glyph| glyph.end);
    let end = after.map_or(len, |glyph| glyph.start).max(start);
    // A click on text the cell does not show acts on the glyph beside it, the one before it
    // where there is one; a click past the text's end acts there.
    let click = match before {
        Some(glyph) if start < end => glyph.start,
        _ if start < end => end,
        _ => start,
    };
    Spot::Gap {
        bytes: pos(start)..pos(end),
        click: pos(click),
    }
}

/// The bytes of the glyph each cell of `text` shows from its first cell on, as a frame draws
/// it.
fn glyph_cells(text: &str) -> Vec<Option<Range<usize>>> {
    let line = DisplayLine::new(text);
    let mut cells = vec![None; line.width()];
    for glyph in line.glyphs() {
        for cell in glyph.cell..glyph.cell + glyph.cells {
            if let Some(slot) = cells.get_mut(cell) {
                *slot = Some(glyph.bytes.clone());
            }
        }
    }
    cells
}

/// The pointer at the cell `position` at `time`.
fn pointer(position: Position, time: Instant) -> Pointer {
    Pointer {
        x: f32::from(position.x),
        y: f32::from(position.y),
        time,
    }
}

/// The rows a turn of the wheel scrolls, down when positive; `None` for anything but the
/// wheel turned up or down.
fn wheel_rows(kind: MouseEventKind) -> Option<i32> {
    match kind {
        MouseEventKind::ScrollDown => Some(WHEEL_ROWS),
        MouseEventKind::ScrollUp => Some(-WHEEL_ROWS),
        _ => None,
    }
}

/// A wheel event's `rows` as notches arriving now, which build momentum when they keep coming
/// fast.
fn notches(rows: i32) -> Wheel {
    Wheel::Notches {
        rows: f64::from(rows),
        at: Instant::now(),
    }
}

/// Whether `keystroke` is `key` without modifiers.
fn is_plain(keystroke: &Keystroke, key: &str) -> bool {
    keystroke.key == key && keystroke.modifiers == review_ui::keys::Modifiers::default()
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use crossterm::event::{KeyCode, KeyModifiers};
    use ratatui::backend::TestBackend;
    use review_core::demo::{DemoPaths, DemoRequest, fixture_dir, prepare};
    use review_ui::front_end::FrontEnd;
    use review_ui::launch::{self, Configured};
    use review_ui::model::{InitialReview, Loaded};

    use super::*;

    /// The app over a fresh demo review in `dir`, on a 160×50 screen, and where its jobs
    /// report.
    ///
    /// A test that draws it takes [`crate::graphics::alone`] first, since the app registers the
    /// images it uploads where every drawing test would see them.
    fn demo(dir: &std::path::Path) -> (App, Receiver<Message>) {
        demo_in(dir, Colors::TrueColor)
    }

    /// The app over a fresh demo review in `dir`, as [`demo`] opens it, in `colors`.
    fn demo_in(dir: &std::path::Path, colors: Colors) -> (App, Receiver<Message>) {
        let review = prepare(&DemoPaths::under(dir), &fixture_dir(), DemoRequest::Fresh).unwrap();
        app_in(review, colors)
    }

    /// The app over `review`, as [`demo`] opens it.
    fn app_over(review: review_core::Review) -> (App, Receiver<Message>) {
        app_in(review, Colors::TrueColor)
    }

    /// The app over `review`, as [`demo`] opens it, in `colors`.
    fn app_in(review: review_core::Review, colors: Colors) -> (App, Receiver<Message>) {
        let history = review.history().unwrap();
        let settings = launch::settings(
            Configured {
                config: review_ui::config::Config::default(),
                path: None,
                problems: Vec::new(),
            },
            FrontEnd::Terminal,
        )
        .unwrap();
        let (sender, receiver) = mpsc::channel();
        let app = App::new(
            settings,
            Box::new(move || {
                Ok(Loaded {
                    review,
                    initial: InitialReview::Verified(history),
                    unrecorded: None,
                })
            }),
            Rect::new(0, 0, 160, 50),
            sender,
            colors,
            Log::direct(),
        );
        (app, receiver)
    }

    /// Draws frames and runs completions and timers until no background work is left.
    fn settle(app: &mut App, receiver: &Receiver<Message>, terminal: &mut Terminal<TestBackend>) {
        loop {
            app.render(terminal).unwrap();
            app.tick(Instant::now());
            if !app.busy() {
                app.render(terminal).unwrap();
                return;
            }
            match receiver.recv_timeout(Duration::from_millis(20)) {
                Ok(message) => app.handle(message),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => panic!("the jobs' channel closed"),
            }
        }
    }

    /// The messages on the status line, without what work does.
    fn said(app: &App) -> Vec<String> {
        app.model()
            .said()
            .map(|said| said.text().to_owned())
            .collect()
    }

    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        app.input(Event::Key(KeyEvent::new(code, modifiers)), Instant::now());
    }

    #[test]
    fn frame_boundary_failed_synchronized_update_leaves_the_previous_view() {
        use ratatui::backend::CrosstermBackend;
        use ratatui::{TerminalOptions, Viewport};
        use std::cell::Cell;
        use std::io::{self, Write};
        use std::rc::Rc;

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Failure {
            None,
            Flush,
            End,
        }

        struct Output {
            failure: Rc<Cell<Failure>>,
            updates: usize,
        }

        impl Write for Output {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if bytes == b"\x1b[?2026h" {
                    self.updates = 0;
                }
                if self.failure.get() == Failure::End && bytes == b"\x1b[?2026l" {
                    return Err(io::Error::other("end of synchronized update failed"));
                }
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                self.updates += 1;
                if self.failure.get() == Failure::Flush && self.updates == 2 {
                    return Err(io::Error::other("frame flush failed"));
                }
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut screen = Terminal::new(TestBackend::new(160, 9)).unwrap();
        settle(&mut app, &receiver, &mut screen);
        app.update(|model| model.show_file("src/engine.rs"));
        settle(&mut app, &receiver, &mut screen);
        app.update(|model| model.dispatch(Action::FocusDiff));
        settle(&mut app, &receiver, &mut screen);

        app.update(|model| {
            model.dispatch(Action::LastHunk);
            model.diff_scroll.stop();
            model.diff_scroll.jump(0.);
        });
        app.render(&mut screen).unwrap();
        let hunk = app.model().hunk().unwrap();
        assert!(app.model().hunk_rows[hunk].start >= usize::from(app.panes.unwrap().list.height));
        let failure = Rc::new(Cell::new(Failure::None));
        let backend = CrosstermBackend::new(Output {
            failure: Rc::clone(&failure),
            updates: 0,
        });
        let mut terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 160, 50)),
            },
        )
        .unwrap();
        app.update(|model| model.key(Action::ToggleBuffer, false));
        assert_eq!(app.model().mode, Mode::Buffer);
        for failed in [Failure::Flush, Failure::End] {
            failure.set(failed);
            assert!(crate::terminal::draw(&mut terminal, &mut app).is_err());
            app.update(|model| model.key(Action::ToggleApprove, false));
            assert_eq!(app.model().mode, Mode::Buffer);
        }

        // Space acts on the buffer once a frame showed it: the hunk replaces lines, so it goes
        // to the diff.
        failure.set(Failure::None);
        crate::terminal::draw(&mut terminal, &mut app).unwrap();
        app.update(|model| model.key(Action::ToggleApprove, false));
        assert_eq!(app.model().mode, Mode::Diff);
    }

    /// A paste in the files is never typed as keys: a pasted space approves nothing and the
    /// status line says the paste was dropped, while a typed space approves.
    #[test]
    fn pastes_never_act_as_keys() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        let before = app.model().totals();

        app.paste(" ");
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(app.model().totals(), before);
        assert_eq!(said(&app), ["Paste ignored"]);

        press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
        settle(&mut app, &receiver, &mut terminal);
        assert_ne!(app.model().totals(), before, "a typed space approves");
    }

    /// A key a text field takes, such as one that moves its caret, ends a message as any other.
    #[test]
    fn a_key_in_a_field_ends_a_message() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
        app.render(&mut terminal).unwrap();
        app.update(|model| model.notice("Copied 1 line"));
        app.render(&mut terminal).unwrap();
        press(&mut app, KeyCode::Left, KeyModifiers::NONE);
        assert_eq!(said(&app), Vec::<String>::new());
    }

    /// A message that Help covers is still to be seen once Help closes; beside Help, on a wide
    /// terminal, it was seen.
    #[test]
    fn help_hides_only_the_messages_it_covers() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        for (width, left) in [(100, vec!["Copied 1 line".to_owned()]), (260, Vec::new())] {
            let (mut app, receiver) = demo(dir.path());
            let mut terminal = Terminal::new(TestBackend::new(width, 30)).unwrap();
            settle(&mut app, &receiver, &mut terminal);
            app.dispatch(Action::ToggleHelp);
            app.update(|model| model.notice("Copied 1 line"));
            app.render(&mut terminal).unwrap();
            press(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
            assert_eq!(said(&app), left, "{width} cells wide");
        }
    }

    /// Once the model asked to quit, a key after it in the same batch does nothing, as the
    /// model takes no input once quitting is authorized.
    #[test]
    fn nothing_is_handled_once_quitting() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        let w = || Message::Input {
            event: Event::Key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE)),
            at: Instant::now(),
        };
        app.handle(w());
        assert!(app.model().look().wrap, "w wraps long lines");

        // The saves quitting waits for land, the last of them asking to quit.
        app.update(|model| model.quit(QuitKind::Interactive));
        while !app.quitting() {
            let message = receiver.recv_timeout(Duration::from_secs(120)).unwrap();
            app.handle(message);
        }

        // The key after it in the batch changes nothing.
        app.handle(w());
        assert!(app.model().look().wrap);
    }

    /// Selecting an image lays out its comparison from the first frame, while its versions are
    /// still decoded, so the file's rows sit below it at once and stay where they are once it
    /// lands.
    #[test]
    fn an_image_s_rows_stay_where_they_are_when_its_comparison_lands() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        app.set_graphics(Graphics::Kitty { tmux: false });
        app.set_cell(Some(images::CellSize {
            width: 8,
            height: 16,
        }));
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        let binary_row = |terminal: &Terminal<TestBackend>| {
            screen(terminal)
                .iter()
                .position(|row| row.contains("binary content changed"))
        };

        app.update(|model| model.show_file("web/images/chart.png"));
        app.render(&mut terminal).unwrap();
        assert!(app.model().awaited_pair().is_some());
        let pending = app.panes.as_ref().map(|panes| panes.list);
        let row = binary_row(&terminal);
        assert!(
            row.is_some(),
            "the binary row shows under the pending comparison"
        );

        settle(&mut app, &receiver, &mut terminal);
        assert!(app.model().comparison().is_some());
        assert_eq!(app.panes.as_ref().map(|panes| panes.list), pending);
        assert_eq!(binary_row(&terminal), row);
    }

    /// In every built-in theme, in 24-bit color and in xterm's 256, every glyph of text the
    /// screen shows in the files and the diff, with the demo's rewrite selected and then
    /// flashing as copied, reads on what it ended up on as the terminal shows both. In 24-bit
    /// color each holds its own floor: as well as the theme color it is drawn in reads on the
    /// editor's background, counted up to 3:1, or 3:1 for a color the theme does not name; in
    /// 256 colors, as well as the theme's least readable text does. Graphics, such as bars and
    /// rules, keep their colors.
    #[test]
    fn every_glyph_reads_where_it_is_drawn() {
        let _registry = crate::graphics::alone();
        let mut failures = Vec::new();
        for colors in [Colors::TrueColor, Colors::Indexed] {
            let dir = tempfile::tempdir().unwrap();
            let (mut app, receiver) = demo_in(dir.path(), colors);
            let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
            settle(&mut app, &receiver, &mut terminal);
            let themes = app.model().settings.themes.clone();
            for theme in themes {
                app.update(|model| {
                    model.settings.appearance.applied.theme = std::sync::Arc::new(theme.clone());
                    model.show_file("src/engine.rs");
                });
                app.render(&mut terminal).unwrap();
                app.dispatch(Action::FocusDiff);
                settle(&mut app, &receiver, &mut terminal);
                let floor = text_floor(&theme, colors);
                let rows = screen(&terminal);
                let top = rows
                    .iter()
                    .position(|row| row.contains("legacy_flush"))
                    .and_then(|top| u16::try_from(top).ok())
                    .unwrap_or_else(|| panic!("{} shows the rewrite", theme.name));
                select_cells(&mut app, &receiver, &mut terminal, (40, top), (90, top + 4));
                let palette = match colors {
                    Colors::TrueColor => Palette::of(app.model()),
                    Colors::Indexed => Palette::indexed(
                        app.model().theme(),
                        app.model().settings.removed,
                        app.model().settings.added,
                        app.model().look().style.background,
                    ),
                };
                let mut fills = Vec::new();
                for flashing in [false, true] {
                    if flashing {
                        app.dispatch(Action::Copy);
                        app.render(&mut terminal).unwrap();
                    }
                    let buffer = terminal.backend().buffer();
                    let tint = if flashing {
                        palette.copied
                    } else {
                        palette.selection
                    };
                    let tinted = buffer
                        .content
                        .iter()
                        .filter(|cell| cell.bg == colors.of(in_bytes(tint)))
                        .count();
                    fills.push(tinted);
                    for (glyph, ratio, floor) in unreadable(buffer, &floor) {
                        failures.push(format!(
                            "{} {colors:?} {}: {glyph:?} {ratio:.2} < {floor:.2}",
                            theme.name,
                            if flashing { "flash" } else { "selection" },
                        ));
                    }
                }
                assert!(
                    fills[0] > 0,
                    "{} {colors:?} paints the selection",
                    theme.name
                );
                if colors == Colors::TrueColor {
                    assert!(fills[1] > 0, "{} copying paints the flash", theme.name);
                }
                let ends = app.model().flash_ends();
                if let Some(ends) = ends {
                    app.tick(ends);
                }
                settle(&mut app, &receiver, &mut terminal);
            }
        }
        failures.dedup();
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// Marks, cursor states and flashes use separate indices in rendered terminal frames.
    #[test]
    fn indexed_frames_keep_meaning_fills_distinct() {
        use review_ui::color::{Oklab, xterm_rgb};
        use review_ui::paint::palette::STEP;

        let _registry = crate::graphics::alone();
        let dir = tempfile::tempdir().unwrap();
        let (mut app, receiver) = demo_in(dir.path(), Colors::Indexed);
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        let lightness = |index| Oklab::from(xterm_rgb(index)).l;
        let visible_step = |a, b| (lightness(a) - lightness(b)).abs() >= STEP - 0.001;

        for theme in app.model().settings.themes.clone() {
            app.update(|model| {
                model.settings.appearance.applied.theme = std::sync::Arc::new(theme.clone());
                model.show_file("src/format.rs");
            });
            app.render(&mut terminal).unwrap();
            app.dispatch(Action::FocusDiff);
            settle(&mut app, &receiver, &mut terminal);
            let moved = find_cell(&terminal, 0, "pub fn render_table(");
            let moved_fill = indexed_background(&terminal, moved);

            check_indexed_tree_focus(&mut app, &receiver, &mut terminal, &theme.name);
            check_indexed_pair(&mut app, &receiver, &mut terminal, &theme.name);
            let start = find_cell(&terminal, 0, "pub fn legacy_flush");
            let (_, edited_y) = start;
            let deleted = find_cell(&terminal, edited_y, "legacy_flushreconcile");
            let word = find_cell(&terminal, edited_y, "reconcile(&self");
            let colors = |terminal: &Terminal<TestBackend>| {
                [
                    indexed_background(terminal, start),
                    indexed_background(terminal, word),
                ]
            };
            let [edited, mark] = colors(&terminal);
            let removed = indexed_background(&terminal, deleted);
            assert_ne!(moved_fill, edited, "{} moved vs edited", theme.name);
            assert_ne!(mark, edited, "{} changed word vs line", theme.name);
            assert_ne!(removed, edited, "{} deletion vs line", theme.name);
            assert_ne!(removed, mark, "{} deletion vs insertion", theme.name);

            let (word_x, word_y) = word;
            select_cells(
                &mut app,
                &receiver,
                &mut terminal,
                start,
                (word_x + 2, word_y),
            );
            let [selected, selected_mark] = colors(&terminal);
            assert!(
                visible_step(selected, edited),
                "{} selection vs line",
                theme.name
            );
            assert!(
                visible_step(selected_mark, mark),
                "{} selected word vs word",
                theme.name
            );
            assert!(
                visible_step(selected, selected_mark),
                "{} selection mark",
                theme.name
            );

            app.dispatch(Action::Copy);
            app.render(&mut terminal).unwrap();
            let [flash, flashed_mark] = colors(&terminal);
            assert!(
                visible_step(flash, selected),
                "{} copy vs selection",
                theme.name
            );
            assert!(
                visible_step(flashed_mark, selected_mark),
                "{} marked copy vs selection",
                theme.name
            );
            assert!(
                visible_step(flash, flashed_mark),
                "{} copy mark",
                theme.name
            );
            app.tick(app.model().flash_ends().unwrap());
        }
    }

    /// Shows the rewrite's file and checks that its row distinguishes tree and diff focus.
    fn check_indexed_tree_focus(
        app: &mut App,
        receiver: &Receiver<Message>,
        terminal: &mut Terminal<TestBackend>,
        theme: &str,
    ) {
        use review_ui::color::xterm_rgb;
        use review_ui::theme::contrast;

        app.update(|model| model.show_file("src/engine.rs"));
        app.dispatch(Action::FocusTree);
        settle(app, receiver, terminal);
        let tree = find_cell(terminal, 0, "M engine.rs");
        let (_, tree_y) = tree;
        let cursor = indexed_background(terminal, tree);
        let pane = indexed_background(terminal, (0, tree_y + 1));

        app.render(terminal).unwrap();
        app.dispatch(Action::FocusDiff);
        settle(app, receiver, terminal);
        let current = indexed_background(terminal, tree);
        assert_ne!(current, pane, "{theme} current vs pane");
        let against_pane = |index| contrast(xterm_rgb(index).into(), xterm_rgb(pane).into());
        assert!(
            against_pane(cursor) > against_pane(current),
            "{theme} cursor stronger than current"
        );
    }

    /// Both sides of the rewrite mark the changed name on its own line fill.
    fn check_indexed_pair(
        app: &mut App,
        receiver: &Receiver<Message>,
        terminal: &mut Terminal<TestBackend>,
        theme: &str,
    ) {
        app.dispatch(Action::ToggleLayout);
        settle(app, receiver, terminal);
        for name in ["legacy_flush", "reconcile"] {
            let line = find_cell(terminal, 0, &format!("pub fn {name}("));
            let (_, y) = line;
            let word = find_cell(terminal, y, &format!("{name}("));
            assert_ne!(
                indexed_background(terminal, line),
                indexed_background(terminal, word),
                "{theme} {name} mark vs line",
            );
        }
        app.dispatch(Action::ToggleLayout);
        settle(app, receiver, terminal);
    }

    fn indexed_background(terminal: &Terminal<TestBackend>, (x, y): (u16, u16)) -> u8 {
        let ratatui::style::Color::Indexed(index) =
            terminal.backend().buffer().cell((x, y)).unwrap().bg
        else {
            panic!("an indexed background at {x},{y}");
        };
        index
    }

    /// `color` as a frame holds it, in whole bytes.
    fn in_bytes(color: review_ui::color::Hsla) -> review_ui::color::Rgba {
        let [red, green, blue] = color.to_rgb().to_bytes();
        review_ui::color::rgb(u32::from_be_bytes([0, red, green, blue]))
    }

    /// The floor of text in a cell of `theme` in `colors`, from its color and what it stands
    /// on. In 24-bit color it is that of the theme's text colors the frame turns into it
    /// there, as they read on the editor's background up to 3:1, or 3:1 for one the theme does
    /// not name; in 256 colors, that of the theme's least readable text.
    fn text_floor(
        theme: &review_ui::theme::Theme,
        colors: Colors,
    ) -> impl Fn(ratatui::style::Color, review_ui::color::Rgba) -> f32 {
        use review_ui::color::{Hsla, Rgba};
        use review_ui::theme::{LEGIBLE, contrast};
        let shown = move |color: Rgba| -> Hsla { colors.shown(color).into() };
        let editor = theme.ui.background.to_rgb();
        let inks: Vec<Rgba> = theme
            .syntax
            .values()
            .chain([
                &theme.ui.text,
                &theme.ui.dim,
                &theme.ui.faint,
                &theme.ui.note,
            ])
            .chain([&theme.diff.removed_text, &theme.diff.added_text])
            .map(|color| in_bytes(*color))
            .collect();
        let weakest = inks
            .iter()
            .map(|ink| contrast(shown(*ink), shown(editor)).min(LEGIBLE))
            .fold(LEGIBLE, f32::min);
        move |fg, bg| match colors {
            Colors::TrueColor => inks
                .iter()
                .filter(|ink| colors.text(**ink, bg, editor).0 == fg)
                .map(|ink| contrast((*ink).into(), editor.into()).min(LEGIBLE))
                .reduce(f32::min)
                .unwrap_or(LEGIBLE),
            Colors::Indexed => weakest,
        }
    }

    /// The glyphs of text in `buffer` that read below their `floor`, which takes a cell's
    /// color and what it stands on: each glyph, how it reads and its floor.
    fn unreadable(
        buffer: &ratatui::buffer::Buffer,
        floor: &impl Fn(ratatui::style::Color, review_ui::color::Rgba) -> f32,
    ) -> Vec<(char, f32, f32)> {
        use ratatui::style::Color;
        use review_ui::color::{Rgba, rgb, xterm_rgb};
        use review_ui::theme::contrast;
        let color = |color: Color| -> Option<Rgba> {
            match color {
                Color::Rgb(red, green, blue) => {
                    Some(rgb(u32::from_be_bytes([0, red, green, blue])))
                }
                Color::Indexed(index) => Some(xterm_rgb(index)),
                _ => None,
            }
        };
        buffer
            .content
            .iter()
            .filter_map(|cell| {
                let glyph = cell.symbol().chars().next().unwrap_or(' ');
                // Box drawing and block elements are graphics.
                if glyph.is_whitespace() || ('\u{2500}'..='\u{25a0}').contains(&glyph) {
                    return None;
                }
                let (fg, bg) = (color(cell.fg)?, color(cell.bg)?);
                let (ratio, floor) = (contrast(fg.into(), bg.into()), floor(cell.fg, bg));
                (ratio < floor - 0.01).then_some((glyph, ratio, floor))
            })
            .collect()
    }

    /// The screen's rows as text, wide symbols once.
    fn screen(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .filter_map(|x| buffer.cell((x, y)).map(ratatui::buffer::Cell::symbol))
                    .collect()
            })
            .collect()
    }

    /// While the review opens, the screen shows the panes empty where the review will fill
    /// them and only the key that quits: no card, nothing counted and no review keys, none of
    /// which does anything yet; the status line says it opens only once that lasts, which the
    /// model's tests check.
    #[test]
    fn the_loading_view_shows_only_what_works() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, _receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        app.render(&mut terminal).unwrap();
        assert!(matches!(app.model().phase, Phase::Loading));
        let screen = screen(&terminal).join("\n");
        for shown in ["files", "hunks", "q quit"] {
            assert!(screen.contains(shown), "{shown:?} does not show: {screen}");
        }
        for chrome in [
            "Reading history",
            "No file selected",
            "0/0",
            "approve",
            "? keys",
        ] {
            assert!(!screen.contains(chrome), "{chrome:?} shows: {screen}");
        }
    }

    /// While the tree shows only the files that need review, the files row says so with how
    /// many files it hides, as drawn: in full in the default pane, the count alone in a
    /// narrower one, and its number alone in the narrowest.
    #[test]
    fn the_files_row_counts_what_the_review_filter_hides() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.dispatch(Action::ToggleNeedsReview);
        let hidden = app.model().review_hidden().to_string();
        for (width, drawn) in [
            (160, vec!["Needs", "review", &hidden, "hidden"]),
            (60, vec![&hidden, "hidden"]),
            (36, vec![&hidden]),
        ] {
            let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
            settle(&mut app, &receiver, &mut terminal);
            // The files pane's progress row, left of the divider.
            let row = screen(&terminal).swap_remove(1);
            let pane = row.split('│').next().unwrap_or_default().to_owned();
            assert_eq!(
                pane.split_whitespace().collect::<Vec<_>>(),
                drawn,
                "{row:?}"
            );
        }
    }

    /// The settings, which open while the review does, keep their keys in the bottom bar.
    #[test]
    fn settings_opened_while_loading_show_their_keys() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, _receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        app.render(&mut terminal).unwrap();
        app.handle(Message::Input {
            event: Event::Key(KeyEvent::new(KeyCode::Char(','), KeyModifiers::NONE)),
            at: Instant::now(),
        });
        app.render(&mut terminal).unwrap();
        assert!(matches!(app.model().phase, Phase::Loading));
        let bar = screen(&terminal).pop().unwrap_or_default();
        assert!(bar.contains("j/k move"), "{bar}");
    }

    /// A note wider than the diff ends in the clip marker, and once the code pans as far as it
    /// goes, its end shows: a symlink's entry is never cut off for good.
    #[test]
    fn a_long_note_pans_to_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(70, 20)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.update(|model| model.show_file("docs/current"));
        app.render(&mut terminal).unwrap();
        app.dispatch(Action::FocusDiff);
        settle(&mut app, &receiver, &mut terminal);
        let row = screen(&terminal)
            .iter()
            .position(|row| row.contains("before  docs/"))
            .unwrap();
        let cut = screen(&terminal).swap_remove(row);
        assert!(cut.trim_end().ends_with('…'), "{cut:?}");
        assert!(!cut.contains("v1.md"), "{cut:?}");

        app.update(|model| model.pan_text(1000.0));
        settle(&mut app, &receiver, &mut terminal);
        let panned = screen(&terminal).swap_remove(row);
        assert!(panned.trim_end().ends_with(r#""v1.md""#), "{panned:?}");
    }

    /// A terminal too narrow to give the file finder's query any cells still draws it, its
    /// cursor and all, rather than panicking on the room it lacks.
    #[test]
    fn a_field_without_room_draws_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(30, 12)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        for character in "eng".chars() {
            press(&mut app, KeyCode::Char(character), KeyModifiers::NONE);
        }
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(app.model().overlay, Some(review_ui::model::Overlay::Picker));
    }

    /// The `/` filter takes typed keys, pastes and the editing keys, Ctrl+W among them, which
    /// a terminal has no window to close with; Enter keeps the filter and gives the tree its
    /// keys back without opening anything.
    #[test]
    fn the_filter_takes_typing() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);

        press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
        app.render(&mut terminal).unwrap();
        for character in "en q".chars() {
            press(&mut app, KeyCode::Char(character), KeyModifiers::NONE);
        }
        let query = |app: &App| {
            app.model()
                .filter
                .as_ref()
                .map(|filter| filter.query.clone())
        };
        assert_eq!(
            query(&app).as_deref(),
            Some("en q"),
            "q types rather than quits"
        );
        assert!(!app.quitting());
        press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(query(&app).as_deref(), Some("en "));
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
        app.paste("gine");
        assert_eq!(query(&app).as_deref(), Some("engine"));

        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(app.model().mode, Mode::Tree);
        assert!(
            app.model()
                .filter
                .as_ref()
                .is_some_and(|filter| !filter.editing)
        );
        assert_eq!(app.model().selected.as_deref(), Some("src/engine.rs"));
    }

    /// Escape in an overlay does what it does in review-gui: the picker's first Escape gives
    /// its list the keys and the second closes it, while the cheat sheet and the settings list
    /// close at once.
    #[test]
    fn escape_leaves_overlays_as_review_gui_does() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.dispatch(Action::FindFiles);
        settle(&mut app, &receiver, &mut terminal);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(app.model().overlay, Some(Overlay::Picker));
        assert!(
            app.model()
                .picker
                .as_ref()
                .is_some_and(|picker| !picker.editing)
        );
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(app.model().overlay, None);
        let overlays = [
            Action::ToggleHelp,
            Action::OpenSettings,
            Action::ToggleOverview,
        ];
        for open in overlays {
            app.dispatch(open);
            settle(&mut app, &receiver, &mut terminal);
            assert!(app.model().overlay.is_some(), "{open:?} opens an overlay");
            press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
            settle(&mut app, &receiver, &mut terminal);
            assert_eq!(
                app.model().overlay,
                None,
                "Escape closes what {open:?} opened"
            );
        }
    }

    /// The mouse at `column`, `row`, now.
    fn mouse_at(app: &mut App, kind: MouseEventKind, column: u16, row: u16) {
        let event = MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        app.mouse(event, Instant::now());
    }

    /// A click of the left button on the cell at `column`, `row` that came at `at`.
    fn click_at(app: &mut App, column: u16, row: u16, at: Instant) {
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            let event = MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            };
            app.handle(Message::Input {
                event: Event::Mouse(event),
                at,
            });
        }
    }

    /// A drag over code panned sideways selects the characters drawn under the pointer, which
    /// lie past the line's start by the pan, and a right click copies them.
    #[test]
    fn a_drag_over_panned_code_selects_what_shows() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        // A screen narrow enough that the file's longest lines run past the diff's edge.
        let mut terminal = Terminal::new(TestBackend::new(100, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.update(|model| model.show_file("src/engine.rs"));
        app.render(&mut terminal).unwrap();
        app.dispatch(Action::FocusDiff);
        settle(&mut app, &receiver, &mut terminal);
        app.dispatch(Action::PanRight);
        settle(&mut app, &receiver, &mut terminal);
        let skip = review_ui::scroll::whole_rows(app.model().diff_text().offset());
        assert!(skip > 0, "the pan moved the code");

        // The first row on screen whose code reaches past the pan by a word or more.
        let panes = app.panes.unwrap();
        let first = first_row(app.model(), List::Diff);
        let (offset, text) = (0..panes.list.height)
            .find_map(|offset| {
                let row = app
                    .model()
                    .rows
                    .row_on_screen(first + usize::from(offset))?;
                match &row.body {
                    Body::Code(cell) if cell.text.is_ascii() && cell.text.len() >= skip + 6 => {
                        Some((offset, cell.text.to_owned()))
                    }
                    _ => None,
                }
            })
            .unwrap();
        let y = panes.list.y + offset;
        let code_at = panes.list.x + FRAME + GUTTER + SIGN;
        let _ = app.take_outgoing();

        mouse_at(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            code_at,
            y,
        );
        mouse_at(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            code_at + 3,
            y,
        );
        mouse_at(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            code_at + 4,
            y,
        );
        mouse_at(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            code_at + 4,
            y,
        );
        settle(&mut app, &receiver, &mut terminal);
        assert!(
            !app.take_outgoing()
                .iter()
                .any(|out| matches!(out, Outgoing::Copy(_) | Outgoing::CopyPrimary(_))),
            "selecting alone copies nothing"
        );
        // A right click past the selection copies nothing; on it, it copies the five
        // characters shown from the pan on, as `y` does.
        mouse_at(
            &mut app,
            MouseEventKind::Up(MouseButton::Right),
            code_at + 9,
            y,
        );
        settle(&mut app, &receiver, &mut terminal);
        assert!(
            !app.take_outgoing()
                .iter()
                .any(|out| matches!(out, Outgoing::Copy(_))),
            "a right click off the selection copies nothing"
        );
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Right), code_at, y);
        settle(&mut app, &receiver, &mut terminal);
        assert!(
            app.take_outgoing()
                .contains(&Outgoing::Copy(text[skip..skip + 5].to_owned())),
            "a right click copies the selection: {:?}",
            &text[skip..skip + 5]
        );
    }

    /// Drags `from` → `to` on one screen row `y` with the left button, then copies with `y`,
    /// and returns what was copied.
    fn drag_and_copy(
        app: &mut App,
        terminal: &mut Terminal<TestBackend>,
        from: (u16, u16),
        to: (u16, u16),
    ) -> Option<String> {
        let _ = app.take_outgoing();
        mouse_at(app, MouseEventKind::Down(MouseButton::Left), from.0, from.1);
        mouse_at(app, MouseEventKind::Drag(MouseButton::Left), to.0, to.1);
        mouse_at(app, MouseEventKind::Up(MouseButton::Left), to.0, to.1);
        app.render(terminal).unwrap();
        app.dispatch(Action::Copy);
        app.take_outgoing().into_iter().find_map(|out| match out {
            Outgoing::Copy(text) => Some(text),
            _ => None,
        })
    }

    /// Text selected on the tree's cursor row reads at 3:1 on the selection over the band in
    /// every light theme, where the band lifts a review state's ink pale.
    #[test]
    fn selected_tree_text_reads_on_the_band() {
        use review_ui::color::Hsla;
        use review_ui::theme::contrast;

        let _registry = crate::graphics::alone();
        let dir = tempfile::tempdir().unwrap();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        let rgb = |color: ratatui::style::Color| -> Hsla {
            let ratatui::style::Color::Rgb(red, green, blue) = color else {
                panic!("{color:?} is no 24-bit color");
            };
            review_ui::color::rgb(u32::from_be_bytes([0, red, green, blue])).into()
        };
        for theme in app.model().settings.themes.clone() {
            if !theme.light() {
                continue;
            }
            app.update(|model| {
                model.settings.appearance.applied.theme = std::sync::Arc::new(theme.clone());
                model.show_file("src/engine.rs");
            });
            app.dispatch(Action::FocusTree);
            settle(&mut app, &receiver, &mut terminal);
            let (x, y) = find_cell(&terminal, 0, "M engine.rs");
            let name = x + 2;
            select_cells(&mut app, &receiver, &mut terminal, (name, y), (name + 5, y));
            let cell = terminal.backend().buffer()[(name + 2, y)].clone();
            let reads = contrast(rgb(cell.fg), rgb(cell.bg));
            assert!(reads >= 2.95, "{}: {reads:.2}", theme.name);
        }
    }

    /// Selects with a drag from `from` to `to`, then draws the frames after it.
    fn select_cells(
        app: &mut App,
        receiver: &Receiver<Message>,
        terminal: &mut Terminal<TestBackend>,
        from: (u16, u16),
        to: (u16, u16),
    ) {
        mouse_at(app, MouseEventKind::Down(MouseButton::Left), from.0, from.1);
        mouse_at(app, MouseEventKind::Drag(MouseButton::Left), to.0, to.1);
        mouse_at(app, MouseEventKind::Up(MouseButton::Left), to.0, to.1);
        settle(app, receiver, terminal);
    }

    /// What a right click on the cell `x`, `y` copies.
    fn right_copy(app: &mut App, x: u16, y: u16) -> Option<String> {
        let _ = app.take_outgoing();
        mouse_at(app, MouseEventKind::Up(MouseButton::Right), x, y);
        app.take_outgoing().into_iter().find_map(|out| match out {
            Outgoing::Copy(text) => Some(text),
            _ => None,
        })
    }

    /// Where `text` starts on screen row `y` of `terminal` the last time it shows there, in
    /// cells.
    fn last_cell_of(terminal: &Terminal<TestBackend>, y: u16, text: &str) -> u16 {
        let row = screen(terminal).swap_remove(usize::from(y));
        let at = row.rfind(text).unwrap();
        u16::try_from(DisplayLine::new(&row[..at]).width()).unwrap()
    }

    /// A right click copies on the first and the last selected character, exactly what `y`
    /// copies, keeping the selection, and copies nothing and says nothing on the characters
    /// beside the selection, on the blanks past a selected line's end or under the last row,
    /// in the gap between two of the bar's labels, or on a caret; nor once another selection
    /// replaced the one the frame painted, nor with selecting off.
    #[test]
    fn a_right_click_copies_only_on_text_painted_selected() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.update(|model| model.show_file("src/engine.rs"));
        app.render(&mut terminal).unwrap();
        app.dispatch(Action::FocusDiff);
        settle(&mut app, &receiver, &mut terminal);
        let (x, y) = find_cell(&terminal, 0, "self.balances.iter()");
        let word = x + 5;
        select_cells(&mut app, &receiver, &mut terminal, (word, y), (word + 7, y));
        let status = said(&app);
        for miss in [word - 1, word + 8] {
            assert_eq!(right_copy(&mut app, miss, y), None, "beside it, at {miss}");
        }
        assert_eq!(said(&app), status, "a miss says nothing");
        app.dispatch(Action::Copy);
        let by_y = app.take_outgoing();
        for hit in [word, word + 7] {
            assert_eq!(right_copy(&mut app, hit, y).as_deref(), Some("balances"));
        }
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Right), word, y);
        assert_eq!(app.take_outgoing(), by_y, "as `y` copies");
        assert!(app.model().selection().is_some(), "the selection stays");

        // Through the end of the line, and through the end of the last row.
        let end = x + 20;
        select_cells(&mut app, &receiver, &mut terminal, (word, y), (end, y));
        assert_eq!(
            right_copy(&mut app, end + 2, y),
            None,
            "past the line's end"
        );
        let area = app.panes.unwrap().list;
        let rows = screen(&terminal);
        let last = (area.top()..area.bottom())
            .rev()
            .find(|&y| {
                rows[usize::from(y)]
                    .chars()
                    .skip(usize::from(area.x))
                    .any(|ch| !ch.is_whitespace())
            })
            .unwrap();
        assert!(last + 2 < area.bottom(), "blank rows under the last");
        let (brace, _) = find_cell(&terminal, last, "}");
        select_cells(
            &mut app,
            &receiver,
            &mut terminal,
            (brace, last),
            (brace + 4, last + 2),
        );
        assert_eq!(right_copy(&mut app, brace, last).as_deref(), Some("}"));
        assert_eq!(
            right_copy(&mut app, brace, last + 1),
            None,
            "under the last row"
        );

        // The bar's labels stand a blank apart, which is no text.
        let (space, bar) = find_cell(&terminal, 0, "Space approve");
        select_cells(
            &mut app,
            &receiver,
            &mut terminal,
            (space, bar),
            (space + 12, bar),
        );
        assert_eq!(right_copy(&mut app, space + 5, bar), None, "the gap");
        assert_eq!(
            right_copy(&mut app, space + 12, bar).as_deref(),
            Some("Space approve")
        );

        // A caret paints nothing; a frame painted before the selection changed, or selecting
        // off, copies nothing.
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), word, y);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), word, y);
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(right_copy(&mut app, word, y), None, "a caret");
        select_cells(&mut app, &receiver, &mut terminal, (word, y), (word + 7, y));
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse_at(&mut app, MouseEventKind::Drag(MouseButton::Left), x + 4, y);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), x + 4, y);
        assert_eq!(right_copy(&mut app, word, y), None, "a stale frame");
        select_cells(&mut app, &receiver, &mut terminal, (word, y), (word + 7, y));
        app.update(|model| model.settings.mouse.select = false);
        assert_eq!(right_copy(&mut app, word, y), None, "selecting off");
    }

    /// Side by side, a right click copies a half's selection only from that half, never from
    /// the same text in the other one, and never from the clip marker over a cut line; and a
    /// wide glyph's both cells and a wrapped line's later screen row copy.
    #[test]
    fn a_right_click_copies_each_half_wide_and_wrapped_text() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.update(|model| model.show_file("src/engine.rs"));
        app.render(&mut terminal).unwrap();
        app.dispatch(Action::FocusDiff);
        app.dispatch(Action::ToggleLayout);
        settle(&mut app, &receiver, &mut terminal);
        assert!(app.model().side_by_side());
        let (left, y) = find_cell(&terminal, 0, "self.balances.iter()");
        let right = last_cell_of(&terminal, y, "self.balances.iter()");
        assert!(right > left + 40, "both halves show it");
        for (from, other) in [(left + 5, right + 5), (right + 5, left + 5)] {
            select_cells(&mut app, &receiver, &mut terminal, (from, y), (from + 7, y));
            assert_eq!(right_copy(&mut app, from, y).as_deref(), Some("balances"));
            assert_eq!(right_copy(&mut app, other, y), None, "the other half");
        }
        let (iterator, cut) = find_cell(&terminal, 0, "Iterator<Item");
        let marker = cell_of(&terminal, cut, "…");
        select_cells(
            &mut app,
            &receiver,
            &mut terminal,
            (iterator, cut),
            (marker + 1, cut),
        );
        assert_eq!(right_copy(&mut app, marker, cut), None, "the clip marker");
        assert!(right_copy(&mut app, marker - 1, cut).is_some());

        let long = "word ".repeat(60);
        let (mut app, receiver) = scratch(
            dir.path().join("wide").as_path(),
            &[(
                "wide.txt",
                &indoc::formatdoc! {"
                    名前 is a name
                    {long}
                "},
            )],
        );
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.update(|model| model.show_file("wide.txt"));
        app.render(&mut terminal).unwrap();
        app.dispatch(Action::FocusDiff);
        app.dispatch(Action::ToggleWrap);
        settle(&mut app, &receiver, &mut terminal);
        // The screen's cells read a wide glyph's second cell as a blank of its own.
        let (name, at) = find_cell(&terminal, 0, "名");
        select_cells(
            &mut app,
            &receiver,
            &mut terminal,
            (name, at),
            (name + 3, at),
        );
        for cell in name..name + 4 {
            assert_eq!(
                right_copy(&mut app, cell, at).as_deref(),
                Some("名前"),
                "{cell}"
            );
        }
        let (first, wrapped) = find_cell(&terminal, 0, "word word");
        let next = wrapped + 1;
        assert!(
            screen(&terminal)[usize::from(next)].contains("word"),
            "the line wraps"
        );
        let (word, _) = find_cell(&terminal, next, "word");
        select_cells(
            &mut app,
            &receiver,
            &mut terminal,
            (word, next),
            (word + 3, next),
        );
        assert_eq!(right_copy(&mut app, word, next).as_deref(), Some("word"));
        assert_eq!(right_copy(&mut app, first, wrapped), None, "the row above");
    }

    /// While an overlay is open, a right click copies its own selected text, in the cheat
    /// sheet, a picker and the settings, and never the panes' selection, whether the overlay
    /// covers it or it shows beside the settings.
    #[test]
    fn a_right_click_in_an_overlay_copies_only_its_text() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.update(|model| model.show_file("src/engine.rs"));
        app.render(&mut terminal).unwrap();
        app.dispatch(Action::FocusDiff);
        settle(&mut app, &receiver, &mut terminal);
        let (x, y) = find_cell(&terminal, 0, "self.balances.iter()");
        let word = x + 5;
        let cases = [
            (Action::ToggleHelp, "next file", Action::CloseOverlay),
            (Action::FindFiles, "android/Main.kt", Action::PickerClose),
            (Action::OpenSettings, "Tokyo Night", Action::SettingsClose),
        ];
        for (open, text, close) in cases {
            select_cells(&mut app, &receiver, &mut terminal, (word, y), (word + 7, y));
            app.dispatch(open);
            if open == Action::FindFiles {
                // The list takes the keys, so the query keeps none of them.
                press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
            }
            settle(&mut app, &receiver, &mut terminal);
            assert_eq!(right_copy(&mut app, word, y), None, "{open:?}: the panes'");
            let (at, row) = find_cell(&terminal, 0, text);
            let cells = u16::try_from(DisplayLine::new(text).width()).unwrap();
            select_cells(
                &mut app,
                &receiver,
                &mut terminal,
                (at, row),
                (at + cells - 1, row),
            );
            assert_eq!(
                right_copy(&mut app, at, row).as_deref(),
                Some(text),
                "{open:?}"
            );
            app.dispatch(close);
            settle(&mut app, &receiver, &mut terminal);
        }
    }

    /// Where `text` starts on screen row `y` of `terminal`, in cells.
    fn cell_of(terminal: &Terminal<TestBackend>, y: u16, text: &str) -> u16 {
        let row = screen(terminal).swap_remove(usize::from(y));
        let at = row.find(text).unwrap();
        u16::try_from(DisplayLine::new(&row[..at]).width()).unwrap()
    }

    /// The status line shows the selected hunk's place at the code view's left edge and the
    /// status at the row's right end; a status too long for the room left is cut at its end,
    /// never the place, and the hints keep the whole bottom row.
    #[test]
    fn the_status_line_shows_the_hunk_under_the_code_and_the_status_at_the_right() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.update(|model| model.show_file("src/engine.rs"));
        settle(&mut app, &receiver, &mut terminal);
        app.dispatch(Action::FocusDiff);
        app.update(|model| model.notice("Copied 1 line"));
        settle(&mut app, &receiver, &mut terminal);
        let panes = app.panes.unwrap();
        let (place, _) = review_ui::paint::bars::hunk_place(app.model()).unwrap();
        let row = |terminal: &Terminal<TestBackend>| {
            screen(terminal).swap_remove(usize::from(panes.status.y))
        };

        // The place starts under the file's name, a cell in from the code view's left edge, and
        // the status ends a cell before the row's right end.
        let line = row(&terminal);
        assert_eq!(cell_of(&terminal, panes.status.y, &place), panes.main.x + 1);
        let model = app.model();
        let palette = review_ui::paint::Palette::of(model);
        let status = review_ui::paint::bars::status_text(model, &palette, Instant::now());
        assert!(status.starts_with("Copied 1 line"), "{status}");
        assert!(line.trim_end().ends_with(&status), "{line}");
        assert_eq!(line.chars().count() - line.trim_end().chars().count(), 1);
        let hints = screen(&terminal).swap_remove(usize::from(panes.hints.y));
        assert!(hints.trim_end().ends_with("? keys"), "{hints}");
        assert!(!hints.contains(&place), "{hints}");

        // A long status gives way to the place.
        let long = "word ".repeat(40);
        app.update(|model| model.notice(long.trim_end()));
        settle(&mut app, &receiver, &mut terminal);
        let line = row(&terminal);
        assert_eq!(cell_of(&terminal, panes.status.y, &place), panes.main.x + 1);
        assert!(line.contains(&format!("{place}  word")), "{line}");
        assert!(line.trim_end().ends_with('…'), "{line}");
    }

    /// At a narrow width, the status line draws what review-ui fitted: the hunk's place whole at
    /// the code view's left edge, a refusal before the newer revision that makes way for it, and
    /// a wide character cut whole.
    #[test]
    fn a_narrow_status_line_keeps_the_place_and_the_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(76, 20)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.update(|model| model.show_file("src/engine.rs"));
        settle(&mut app, &receiver, &mut terminal);
        app.dispatch(Action::FocusDiff);
        settle(&mut app, &receiver, &mut terminal);

        // Another window records revision 2; a mark on revision 1 is refused once that shows.
        let second = review_core::RevisionNumber::new(2).unwrap();
        prepare(
            &DemoPaths::under(dir.path()),
            &fixture_dir(),
            DemoRequest::UpTo(second),
        )
        .unwrap();
        app.dispatch(Action::ToggleApprove);
        settle(&mut app, &receiver, &mut terminal);
        app.dispatch(Action::ToggleApprove);
        settle(&mut app, &receiver, &mut terminal);
        let panes = app.panes.unwrap();
        let (place, _) = review_ui::paint::bars::hunk_place(app.model()).unwrap();
        let row = |terminal: &Terminal<TestBackend>| {
            screen(terminal).swap_remove(usize::from(panes.status.y))
        };
        let notice = " revision 2 available · R switches ";

        // Too narrow for both, the newer revision makes way for the refusal; the place stays
        // whole at the code's edge.
        let line = row(&terminal);
        assert_eq!(cell_of(&terminal, panes.status.y, &place), panes.main.x + 1);
        assert!(
            line.ends_with("  Not marked: newer revision (R) "),
            "{line}"
        );
        assert!(!line.contains("R switches"), "{line}");

        // A message other than a refusal makes way for the newer revision instead, a wide
        // character cut whole; the key before it answers the frame that showed the refusal.
        // A fresh screen, as a terminal shows a wide character over both its cells, which a
        // test backend's diff leaves as they were.
        app.dispatch(Action::FocusDiff);
        app.update(|model| model.notice("漢字".repeat(30)));
        let mut terminal = Terminal::new(TestBackend::new(76, 20)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        let line = row(&terminal);
        assert_eq!(cell_of(&terminal, panes.status.y, &place), panes.main.x + 1);
        // A wide character's second cell reads as a blank.
        assert!(
            line.contains(&format!("{place}  漢 字 漢 …  {notice}")),
            "{line}"
        );
        assert!(line.ends_with(&format!("{notice} ")), "{line}");

        // With room for all of it, the refusal and the newer revision both show.
        app.dispatch(Action::ToggleApprove);
        terminal.backend_mut().resize(160, 20);
        settle(&mut app, &receiver, &mut terminal);
        let panes = app.panes.unwrap();
        let line = screen(&terminal).swap_remove(usize::from(panes.status.y));
        assert!(
            line.contains(&format!("Not marked: newer revision (R)  {notice}")),
            "{line}"
        );
    }

    /// A drag over the panes around the diff copies what the screen shows there: the file
    /// header's path, a tree name and a bar's value; a drag from the tree's last row into the
    /// blank rows under it copies no blank lines. Once the header shows another file, the
    /// selection over its path is gone.
    #[test]
    fn a_drag_over_the_panes_copies_what_shows() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.update(|model| model.show_file("src/engine.rs"));
        settle(&mut app, &receiver, &mut terminal);
        let panes = app.panes.unwrap();

        let y = panes.status.y + 1;
        let x = cell_of(&terminal, y, "rev 1");
        let copied = drag_and_copy(&mut app, &mut terminal, (x, y), (x + 4, y));
        assert_eq!(copied.as_deref(), Some("rev 1"));

        let tree = panes.sidebar.unwrap().tree;
        let y = (tree.top()..tree.bottom())
            .find(|&y| screen(&terminal)[usize::from(y)].contains(" engine.rs "))
            .unwrap();
        let x = cell_of(&terminal, y, "engine.rs");
        let copied = drag_and_copy(&mut app, &mut terminal, (x, y), (x + 8, y));
        assert_eq!(copied.as_deref(), Some("engine.rs"));
        settle(&mut app, &receiver, &mut terminal);
        // The bar at the shown file's row is a mark, not text: a drag across it copies the row
        // without it, and a drag that starts on another file, which moves the bar there, still
        // copies just what it covers.
        let copied = drag_and_copy(&mut app, &mut terminal, (tree.x, y), (x + 8, y));
        assert!(
            copied
                .as_deref()
                .is_some_and(|text| text.ends_with("M engine.rs") && !text.contains('▌')),
            "{copied:?}"
        );
        settle(&mut app, &receiver, &mut terminal);
        let below = (tree.top()..tree.bottom())
            .find(|&y| screen(&terminal)[usize::from(y)].contains(" format.rs "))
            .unwrap();
        let x = cell_of(&terminal, below, "format.rs");
        let copied = drag_and_copy(&mut app, &mut terminal, (x, below), (x + 8, below));
        assert_eq!(copied.as_deref(), Some("format.rs"));
        app.update(|model| model.show_file("src/engine.rs"));
        settle(&mut app, &receiver, &mut terminal);

        let y = panes.header.y;
        let x = cell_of(&terminal, y, "src/engine.rs");
        let copied = drag_and_copy(&mut app, &mut terminal, (x, y), (x + 12, y));
        assert_eq!(copied.as_deref(), Some("src/engine.rs"));
        settle(&mut app, &receiver, &mut terminal);
        assert!(
            app.model().selection().is_some(),
            "the drawn path is unchanged"
        );
        app.update(|model| model.show_file("src/hash.rs"));
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(app.model().selection(), None);

        // Every folder folded leaves blank rows under the tree.
        app.dispatch(Action::CloseAllFolds);
        settle(&mut app, &receiver, &mut terminal);
        let last = (tree.top()..tree.bottom())
            .rev()
            .find(|&y| {
                screen(&terminal)[usize::from(y)]
                    .chars()
                    .take(usize::from(tree.width))
                    .any(|ch| !ch.is_whitespace())
            })
            .unwrap();
        assert!(
            last + 2 < tree.bottom(),
            "the folded tree leaves blank rows"
        );
        let copied = drag_and_copy(
            &mut app,
            &mut terminal,
            (tree.x, last),
            (tree.x + 4, tree.bottom() - 1),
        );
        assert!(copied.is_some_and(|text| !text.contains('\n')));
    }

    /// The app over a review of a branch that adds `files`, paths and contents, in a new
    /// repository under `dir`, as [`demo`] opens it.
    fn scratch(dir: &std::path::Path, files: &[(&str, &str)]) -> (App, Receiver<Message>) {
        scratch_over(dir, &[], files)
    }

    /// The app over a review of a branch that writes `files` over `base`'s, paths and
    /// contents, in a new repository under `dir`, as [`demo`] opens it.
    fn scratch_over(
        dir: &std::path::Path,
        base: &[(&str, &str)],
        files: &[(&str, &str)],
    ) -> (App, Receiver<Message>) {
        scratch_moving(dir, base, &[], files)
    }

    /// The app over a review of a branch that moves `moves`' files, from and to paths, then
    /// writes `files` over `base`'s, in a new repository under `dir`, as [`demo`] opens it.
    fn scratch_moving(
        dir: &std::path::Path,
        base: &[(&str, &str)],
        moves: &[(&str, &str)],
        files: &[(&str, &str)],
    ) -> (App, Receiver<Message>) {
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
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
        let write = |files: &[(&str, &str)]| {
            for (path, content) in files {
                let full = repo.join(path);
                std::fs::create_dir_all(full.parent().unwrap()).unwrap();
                std::fs::write(full, content).unwrap();
            }
        };
        git(&["init", "--quiet", "--initial-branch=main"]);
        write(base);
        git(&["add", "--all"]);
        git(&["commit", "--quiet", "--allow-empty", "-m", "base"]);
        git(&["checkout", "--quiet", "-b", "feature"]);
        for &(from, to) in moves {
            std::fs::create_dir_all(repo.join(to).parent().unwrap()).unwrap();
            git(&["mv", from, to]);
        }
        write(files);
        git(&["add", "--all"]);
        git(&["commit", "--quiet", "-m", "head"]);
        let review = review_core::Review::open(
            &dir.join("data"),
            review_core::Repo::discover(&repo).unwrap(),
            review_core::ReviewTarget::Range {
                base: "main".to_owned(),
                head: "feature".to_owned(),
            },
        )
        .unwrap();
        review.refresh().unwrap();
        app_over(review)
    }

    /// A line cut at the diff's edge says, as the terminal draws it, that the cut hides a
    /// change: `size-one-long-line`'s manifest, cut between its changed version and its changed
    /// etag, ends in a marker on a mark on both its versions; and a line whose tab became
    /// spaces, panned until the left edge falls inside the tab, counts the tab's cells as hidden
    /// and stands its left marker on a mark, while panned short of the tab it shows none.
    #[test]
    fn a_cut_line_marks_the_change_it_hides_as_drawn() {
        /// The clip markers of each changed row showing `text`: whether a `…` stands in the
        /// code's first cell, after the sign and its space, and in its last, each on another
        /// background than the code beside it.
        fn clips(terminal: &Terminal<TestBackend>, text: &str) -> Vec<[Option<bool>; 2]> {
            let buffer = terminal.backend().buffer();
            let rows = screen(terminal);
            let rows = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.contains(text));
            rows.map(|(y, row)| {
                let y = u16::try_from(y).unwrap();
                let letters: Vec<char> = row.chars().collect();
                // The sign, after the files and the line's number.
                let sign = (30..letters.len())
                    .find(|&x| matches!(letters[x], '−' | '+'))
                    .unwrap();
                let end = letters.iter().rposition(|&letter| letter != ' ').unwrap();
                let marker = |x: usize, beside: usize| {
                    (letters[x] == '…').then(|| {
                        let bg = |x: usize| buffer.cell((u16::try_from(x).unwrap(), y)).unwrap().bg;
                        bg(x) != bg(beside)
                    })
                };
                [marker(sign + 2, sign + 3), marker(end, end - 1)]
            })
            .collect()
        }

        let _registry = crate::graphics::alone();
        let dir = tempfile::tempdir().unwrap();
        let scenario = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/scenarios/size-one-long-line"
        ));
        let review = prepare(&DemoPaths::under(dir.path()), scenario, DemoRequest::Fresh).unwrap();
        let (mut app, receiver) = app_over(review);
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.update(|model| model.show_file("public/tiles/manifest.json"));
        app.dispatch(Action::FocusDiff);
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(
            clips(&terminal, r#"{"name":"atlas-tiles","version":"4.2."#),
            [[None, Some(true)]; 2],
            "{:#?}",
            screen(&terminal)
        );

        let dir = tempfile::tempdir().unwrap();
        let words: Vec<String> = (0..30).map(|word| format!("word{word:02}")).collect();
        let words = words.join(" ");
        let (base, head) = (
            format!("alpha\tbeta {words}\n"),
            format!("alpha    beta {words}\n"),
        );
        let (mut app, receiver) = scratch_over(
            dir.path(),
            &[("notes.txt", base.as_str())],
            &[("notes.txt", head.as_str())],
        );
        settle(&mut app, &receiver, &mut terminal);
        app.update(|model| model.show_file("notes.txt"));
        app.dispatch(Action::FocusDiff);
        // Inside the tab, which takes the cells from 5 to its stop, and short of it.
        for (offset, left) in [(6.0, Some(true)), (3.0, None)] {
            app.update(|model| model.set_text_offset(offset));
            settle(&mut app, &receiver, &mut terminal);
            assert_eq!(
                clips(&terminal, "word0"),
                [[left, Some(false)]; 2],
                "panned {offset} cells: {:#?}",
                screen(&terminal)
            );
        }
    }

    /// The header's second row as the terminal draws it: the status ends in the header's last
    /// cell before its padding at every width, and a wide character its cut would split
    /// leaves its cell blank rather than spilling past the edge.
    #[test]
    fn the_header_status_ends_at_the_edge_whatever_it_cuts() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = scratch_moving(
            dir.path(),
            &[("old/設計書.md", "plan\n")],
            &[("old/設計書.md", "docs/設計書.md")],
            &[],
        );
        // The cells of the header's second row at `columns`, the last its padding.
        let mut row_at = |columns: u16| {
            let mut terminal = Terminal::new(TestBackend::new(columns, 20)).unwrap();
            settle(&mut app, &receiver, &mut terminal);
            app.update(|model| model.show_file("docs/設計書.md"));
            settle(&mut app, &receiver, &mut terminal);
            let header = app.panes.unwrap().header;
            let buffer = terminal.backend().buffer();
            (header.x..header.right())
                .filter_map(|x| buffer.cell((x, header.y + 1)))
                .map(|cell| cell.symbol().to_owned())
                .collect::<Vec<_>>()
        };
        // The cells before the padding, ending with `end`.
        let ends_with = |cells: &[String], end: &[&str]| {
            let Some((padding, shown)) = cells.split_last() else {
                return false;
            };
            padding == " "
                && shown.ends_with(&end.iter().map(|&cell| cell.to_owned()).collect::<Vec<_>>())
        };
        // Whole, the rename ends at the edge.
        let wide = row_at(100);
        assert!(ends_with(&wide, &["m", "d"]), "{wide:?}");
        assert!(wide.concat().contains("renamed from old/設"), "{wide:?}");
        // Cut after a wide character, the `…` takes the last cell.
        let cut = row_at(40);
        assert!(ends_with(&cut, &["書", " ", "…"]), "{cut:?}");
        // Cut where it would split `設`, the `…` still takes the last cell, right after the
        // folder, and the glyph shows nowhere.
        let split = row_at(33);
        assert!(ends_with(&split, &["/", "…"]), "{split:?}");
        assert!(!split.concat().contains('設'), "{split:?}");
    }

    /// A double click on a value that shows shortened copies it whole, and so does a drag over
    /// all of it, while a drag over part of it copies the part shown: a file's path in a
    /// folder's diff, spaces included, and the header's path, whose folders a narrow screen
    /// shortens.
    /// A double click anywhere on a tree row copies its name whole, cut in its middle or not,
    /// and on a folder's arrow copies the folder's name as it folds it.
    #[test]
    fn values_copy_whole_however_short_they_show() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let notes = "docs/release notes.md";
        let path = "crates/review-ui/src/model/select.rs";
        let (mut app, receiver) = scratch(
            dir.path(),
            &[
                (notes, "notes\n"),
                ("docs/guide.md", "guide\n"),
                (path, "fn copy() {}\n"),
            ],
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        let panes = app.panes.unwrap();

        // A path in a folder's diff
        app.update(|model| model.show_file(notes));
        settle(&mut app, &receiver, &mut terminal);
        press(&mut app, KeyCode::Char('h'), KeyModifiers::NONE);
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(app.model().folder(), Some("docs"));
        let (x, y) = find_cell(&terminal, panes.list.y, notes);
        assert_eq!(double_click(&mut app, x + 15, y).as_deref(), Some(notes));
        let end = x + u16::try_from(notes.len()).unwrap() - 1;
        assert_eq!(
            drag_and_copy(&mut app, &mut terminal, (x + 5, y), (end, y)).as_deref(),
            Some("release notes.md")
        );
        assert_eq!(
            drag_and_copy(&mut app, &mut terminal, (x, y), (end, y)).as_deref(),
            Some(notes)
        );

        // The tree, on a name, on the change's letter before it, and on a folder's arrow
        let tree = panes.sidebar.unwrap().tree;
        let (x, y) = find_cell(&terminal, tree.y, "relea…es.md");
        for x in [x + 1, x - 2] {
            assert_eq!(
                double_click(&mut app, x, y).as_deref(),
                Some("release notes.md")
            );
            settle(&mut app, &receiver, &mut terminal);
        }
        let (x, y) = find_cell(&terminal, tree.y, "▼ docs");
        assert_eq!(double_click(&mut app, x, y).as_deref(), Some("docs"));
        settle(&mut app, &receiver, &mut terminal);
        assert!(app.model().tree_collapsed.contains("docs"));

        // The header, whose path shows whole where it fits and shortens its folders on a screen
        // too narrow for it
        app.update(|model| model.show_file(path));
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(find_cell(&terminal, panes.header.y, path).1, panes.header.y);
        terminal.backend_mut().resize(48, 20);
        settle(&mut app, &receiver, &mut terminal);
        let panes = app.panes.unwrap();
        let shown = "crates/r/s/model/select.rs";
        let (x, y) = find_cell(&terminal, panes.header.y, shown);
        assert_eq!(y, panes.header.y);
        assert_eq!(double_click(&mut app, x + 9, y).as_deref(), Some(path));
        let end = x + u16::try_from(shown.len()).unwrap() - 1;
        assert_eq!(
            drag_and_copy(&mut app, &mut terminal, (x + 11, y), (end, y)).as_deref(),
            Some("model/select.rs")
        );
        assert_eq!(
            drag_and_copy(&mut app, &mut terminal, (x, y), (end, y)).as_deref(),
            Some(path)
        );
    }

    /// A press that arrives after the tree scrolled, before a frame shows the scroll, lands on
    /// the row the last frame drew under the pointer, as a turn of the wheel queued with it.
    #[test]
    fn a_press_after_a_scroll_lands_on_what_was_drawn() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        let tree = app.panes.unwrap().sidebar.unwrap().tree;
        let y = tree.top() + 4;
        let drawn = screen(&terminal)[usize::from(y)]
            .chars()
            .take(usize::from(tree.width))
            .collect::<String>();
        let name = drawn.split_whitespace().last().unwrap().to_owned();
        let x = cell_of(&terminal, y, &name);

        app.update(|model| model.scroll_list_by(List::Tree, 3.0));
        assert_eq!(first_row(app.model(), List::Tree), 3, "the tree scrolled");
        let copied = drag_and_copy(&mut app, &mut terminal, (x, y), (x + 20, y));
        assert_eq!(copied, Some(name));
    }

    /// The cell on screen row `y` of `terminal` at `x`, as text.
    fn cell_at(terminal: &Terminal<TestBackend>, x: u16, y: u16) -> String {
        terminal.backend().buffer()[(x, y)].symbol().to_owned()
    }

    /// A drag takes every glyph whose cells it reaches, whichever way it goes, up to the clip
    /// marker of a line cut at its room's edge and never the text the marker hides: in a room of
    /// five cells, `abcAZ_hidden` shows `abcA…` and `ab漢Z_hidden` shows `ab漢…`, a wide glyph
    /// taken once the drag reaches its second cell going forward. A drag from the marker into the
    /// next row takes nothing of the first, and a double click on a marker after a space takes
    /// no word.
    #[test]
    fn a_drag_takes_the_cells_it_reaches_up_to_a_clip_marker() {
        // The cells code has on screen once the files are hidden.
        const ROOM: u16 = 5;
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let code = indoc::indoc! {"
            abcAZ_hidden
            ab漢Z_hidden
            abc Z_hidden
        "};
        let (mut app, receiver) = scratch(dir.path(), &[("edge.txt", code)]);
        let width = FRAME + GUTTER + SIGN + ROOM;
        let mut terminal = Terminal::new(TestBackend::new(width, 16)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.dispatch(Action::ToggleSidebar);
        app.update(|model| model.show_file("edge.txt"));
        settle(&mut app, &receiver, &mut terminal);
        let list = app.panes.unwrap().list;
        let code_at = list.x + FRAME + GUTTER + SIGN;
        assert_eq!(list.right() - code_at, ROOM, "the code's room");
        let marker = code_at + ROOM - 1;
        let (_, ascii) = find_cell(&terminal, list.y, "abcA");
        let (_, wide) = find_cell(&terminal, list.y, "ab漢");
        let (_, spaced) = find_cell(&terminal, list.y, "abc ");
        for y in [ascii, wide, spaced] {
            assert_eq!(cell_at(&terminal, marker, y), "…", "row {y} is cut");
        }

        // Onto the last glyph shown and onto the marker, either way.
        for (from, to) in [
            (code_at, code_at + 3),
            (code_at + 3, code_at),
            (code_at, marker),
            (marker, code_at),
        ] {
            assert_eq!(
                drag_and_copy(&mut app, &mut terminal, (from, ascii), (to, ascii)).as_deref(),
                Some("abcA"),
                "{from} → {to}"
            );
        }
        // A wide glyph counts once the drag is over all of it, and the press's own always.
        for (from, to, copies) in [
            (code_at, code_at + 2, "ab"),
            (code_at, code_at + 3, "ab漢"),
            (code_at + 3, code_at, "ab漢"),
            (code_at + 2, code_at, "ab漢"),
            (marker, code_at, "ab漢"),
        ] {
            assert_eq!(
                drag_and_copy(&mut app, &mut terminal, (from, wide), (to, wide)).as_deref(),
                Some(copies),
                "{from} → {to}"
            );
        }
        // From the marker into the next row and back takes none of what it hides.
        for (from, to) in [
            ((marker, ascii), (code_at, wide)),
            ((code_at, wide), (marker, ascii)),
        ] {
            assert_eq!(
                drag_and_copy(&mut app, &mut terminal, from, to).as_deref(),
                Some("\na"),
                "{from:?} → {to:?}"
            );
        }
        // A double click on a marker acts on the glyph before it, here a space.
        assert_eq!(double_click(&mut app, marker, spaced), None);
    }

    /// A clip marker the code moved left past a change stands on the first cell: a drag from
    /// it, or back to it, takes only what shows after it, in the unified diff and in both
    /// halves side by side, and a double click on it takes no word, never the `H` it hides.
    #[test]
    fn a_drag_from_the_left_clip_marker_takes_none_of_what_it_hides() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let tail = "tail_".repeat(40);
        let line = |name: &str| {
            indoc::formatdoc! {"
                fn edge() {{
                    {name} H {tail};
                }}
            "}
        };
        let (mut app, receiver) = scratch_over(
            dir.path(),
            &[("src/edge.rs", &line("old_name"))],
            &[("src/edge.rs", &line("new_name"))],
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 16)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.dispatch(Action::ToggleSidebar);
        app.update(|model| model.show_file("src/edge.rs"));
        settle(&mut app, &receiver, &mut terminal);
        let list = app.panes.unwrap().list;
        let lead = list.x + FRAME + GUTTER + SIGN;
        let (left, _) = halves(list.width);
        // The unified line shows the deleted name before the new one, so its `H` comes later
        // than in either half.
        for (offset, code_at) in [
            (21.0, vec![lead]),
            (13.0, vec![lead, lead + left + crate::measure::DIVIDER]),
        ] {
            if code_at.len() == 2 {
                app.dispatch(Action::ToggleLayout);
                // The halves' pan reaches as far as the frame measures their code.
                settle(&mut app, &receiver, &mut terminal);
            }
            app.update(|model| model.set_text_offset(offset));
            settle(&mut app, &receiver, &mut terminal);
            let (_, y) = find_cell(&terminal, list.y, "… tail_");
            for x in code_at {
                assert_eq!(cell_at(&terminal, x, y), "…", "a marker at {x}");
                assert_eq!(cell_at(&terminal, x + 1, y), " ", "a space after it");
                for (from, to) in [(x, x + 5), (x + 5, x)] {
                    assert_eq!(
                        drag_and_copy(&mut app, &mut terminal, (from, y), (to, y)).as_deref(),
                        Some(" tail"),
                        "{from} → {to}"
                    );
                }
                assert_eq!(double_click(&mut app, x, y), None, "on the marker at {x}");
                settle(&mut app, &receiver, &mut terminal);
            }
        }
    }

    /// The text of one of the tool's own rows cut at the pane's edge, a hunk's header,
    /// copies through its last glyph shown, whichever way the drag over it goes.
    #[test]
    fn a_drag_takes_a_cut_hunk_header_s_last_glyph() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        // Whitespace changed in a file no proof reads, a change alone whose header says so.
        let (mut app, receiver) = scratch_over(
            dir.path(),
            &[(
                "notes.txt",
                indoc::indoc! {"
                    alpha
                      beta
                "},
            )],
            &[(
                "notes.txt",
                indoc::indoc! {"
                    alpha
                        beta
                "},
            )],
        );
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.dispatch(Action::ToggleSidebar);
        app.update(|model| model.show_file("notes.txt"));
        settle(&mut app, &receiver, &mut terminal);
        app.render(&mut terminal).unwrap();
        app.dispatch(Action::FocusDiff);
        // The hunks view, where a change alone heads its code with what kind of change it is.
        app.dispatch(Action::ToggleView);
        settle(&mut app, &receiver, &mut terminal);
        let (start, y) = find_cell(&terminal, 0, "L2");
        let marker = cell_of(&terminal, y, "…");
        let row = screen(&terminal).swap_remove(usize::from(y));
        let shown: String = row
            .chars()
            .skip(usize::from(start))
            .take(usize::from(marker - start))
            .collect();
        assert!(shown.starts_with("L2"), "{shown:?}");
        for (from, to) in [(start, marker - 1), (marker - 1, start)] {
            assert_eq!(
                drag_and_copy(&mut app, &mut terminal, (from, y), (to, y)).as_deref(),
                Some(shown.as_str()),
                "{from} → {to}"
            );
        }
    }

    /// A click on the buffer's clip marker puts the cursor on the last character shown, never
    /// on the one the marker hides.
    #[test]
    fn a_click_on_the_buffer_s_clip_marker_lands_on_what_shows() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let long = "x".repeat(80);
        let code = indoc::formatdoc! {r#"
            fn edge() {{}}
            let long = "{long}";
        "#};
        let (mut app, receiver) = scratch(dir.path(), &[("src/edge.rs", &code)]);
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.dispatch(Action::ToggleSidebar);
        app.update(|model| model.show_file("src/edge.rs"));
        app.dispatch(Action::ToggleBuffer);
        settle(&mut app, &receiver, &mut terminal);
        let list = app.panes.unwrap().list;
        let (x, y) = find_cell(&terminal, list.y, "let long");
        let marker = list.right() - 1;
        assert_eq!(cell_at(&terminal, marker, y), "…");
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), marker, y);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), marker, y);
        let cursor = app.model().buffer.as_ref().unwrap().cursor;
        assert_eq!(cursor.row, 1);
        assert_eq!(cursor.col, usize::from(marker - 1 - x));
    }

    /// A tab or a control character shown by its code counts as drawn only once all of its
    /// cells are: cut by the clip marker after one of them, it is no glyph, so a drag onto that
    /// cell or onto the marker takes only what shows before it.
    #[test]
    fn a_tab_or_a_code_cut_by_the_clip_marker_is_never_taken() {
        const ROOM: u16 = 5;
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let code = indoc::indoc! {"
            abc\tZZ_hidden
            abc\u{1b}ZZ_hidden
        "};
        let (mut app, receiver) = scratch(dir.path(), &[("edge.txt", code)]);
        let width = FRAME + GUTTER + SIGN + ROOM;
        let mut terminal = Terminal::new(TestBackend::new(width, 16)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.dispatch(Action::ToggleSidebar);
        app.update(|model| model.show_file("edge.txt"));
        settle(&mut app, &receiver, &mut terminal);
        let list = app.panes.unwrap().list;
        let code_at = list.x + FRAME + GUTTER + SIGN;
        assert_eq!(list.right() - code_at, ROOM, "the code's room");
        let marker = code_at + ROOM - 1;
        let rows: Vec<u16> = (list.top()..list.bottom())
            .filter(|&y| cell_at(&terminal, marker, y) == "…")
            .collect();
        assert_eq!(rows.len(), 2, "both lines are cut");
        for y in rows {
            for to in [code_at + 3, marker] {
                for (from, to) in [(code_at, to), (to, code_at)] {
                    assert_eq!(
                        drag_and_copy(&mut app, &mut terminal, (from, y), (to, y)).as_deref(),
                        Some("abc"),
                        "row {y}: {from} → {to}"
                    );
                }
            }
        }
    }

    /// A Shift+click that extends a selection in the buffer onto the last character a cut line
    /// shows selects it, and puts the cursor on it rather than on the character the clip marker
    /// hides.
    #[test]
    fn a_shift_click_on_a_cut_line_s_last_character_selects_it() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let code = indoc::indoc! {"
            fn edge() {}
            abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789
        "};
        let (mut app, receiver) = scratch(dir.path(), &[("src/edge.rs", code)]);
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.dispatch(Action::ToggleSidebar);
        app.update(|model| model.show_file("src/edge.rs"));
        app.dispatch(Action::ToggleBuffer);
        settle(&mut app, &receiver, &mut terminal);
        let list = app.panes.unwrap().list;
        let (x, y) = find_cell(&terminal, list.y, "abcdef");
        let edge = list.right() - 2;
        assert_eq!(cell_at(&terminal, edge + 1, y), "…");
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), x, y);
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            let event = MouseEvent {
                kind,
                column: edge,
                row: y,
                modifiers: KeyModifiers::SHIFT,
            };
            app.mouse(event, Instant::now());
        }
        let shown = usize::from(edge - x) + 1;
        let line = code.lines().nth(1).unwrap();
        assert_eq!(app.model().selected_text().as_deref(), line.get(..shown));
        let cursor = app.model().buffer.as_ref().unwrap().cursor;
        assert_eq!(
            cursor,
            TextPos {
                row: 1,
                col: shown - 1
            }
        );
    }

    /// A drag that arrives after another file's diff replaced the one the last frame drew,
    /// before a frame shows it, lands in none of its text, rather than at the drawn text's
    /// bytes, which may fall inside a character of the new text.
    #[test]
    fn a_drag_after_a_file_switch_lands_in_no_text() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let wide = "é".repeat(20);
        let (mut app, receiver) = scratch(
            dir.path(),
            &[
                ("a.txt", "abcdefghijklmnopqrst\n"),
                ("b.txt", &format!("{wide}\n")),
            ],
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.update(|model| model.show_file("a.txt"));
        settle(&mut app, &receiver, &mut terminal);
        let (x, y) = find_cell(&terminal, 0, "abcdef");
        app.update(|model| model.show_file("b.txt"));
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), x + 1, y);
        mouse_at(&mut app, MouseEventKind::Drag(MouseButton::Left), x + 2, y);
        let selection = app.model().selection().unwrap();
        for end in [selection.anchor, selection.head] {
            assert!(wide.is_char_boundary(end.col), "{end:?}");
        }
        assert_eq!(app.model().selected_text(), None, "nothing is selected");
    }

    /// A path in a folder's diff cut by the pane's edge copies, from a drag over part of it, what
    /// shows up to the edge, whichever way the drag goes, and from one over all of it the path
    /// whole.
    #[test]
    fn a_path_cut_by_the_pane_copies_what_shows_or_whole() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let folder = "docs/a_rather_long_folder_name/another_long_folder";
        let (mut app, receiver) = scratch(
            dir.path(),
            &[
                (&format!("{folder}/a.md"), "a\n"),
                (&format!("{folder}/b.md"), "b\n"),
            ],
        );
        let mut terminal = Terminal::new(TestBackend::new(38, 16)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.update(|model| model.show_file(&format!("{folder}/a.md")));
        press(&mut app, KeyCode::Char('h'), KeyModifiers::NONE);
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(app.model().folder(), Some(folder));
        let panes = app.panes.unwrap();
        let (x, y) = find_cell(&terminal, panes.list.y, "docs/a_rather");
        let last = panes.list.right() - 1;
        let row = screen(&terminal).swap_remove(usize::from(y));
        let shown: String = row.chars().skip(usize::from(x)).collect();
        assert!(
            folder.starts_with(shown.as_str()) && shown.len() < folder.len(),
            "the edge cuts the path: {shown:?}"
        );
        let part = shown.get(5..).unwrap();
        for (from, to) in [(x + 5, last), (last, x + 5)] {
            assert_eq!(
                drag_and_copy(&mut app, &mut terminal, (from, y), (to, y)).as_deref(),
                Some(part),
                "{from} → {to}"
            );
        }
        assert_eq!(
            drag_and_copy(&mut app, &mut terminal, (x, y), (last, y)).as_deref(),
            Some(format!("{folder}/a.md").as_str())
        );
    }

    /// A drag that arrives after the diff scrolled, before a frame shows the scroll, selects in
    /// the row the last frame drew under the pointer, as a turn of the wheel queued with it.
    #[test]
    fn a_drag_after_a_scroll_selects_what_was_drawn() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.update(|model| model.show_file("src/engine.rs"));
        app.render(&mut terminal).unwrap();
        app.dispatch(Action::FocusDiff);
        settle(&mut app, &receiver, &mut terminal);
        let text = "self.balances.iter()";
        let (x, y) = find_cell(&terminal, 0, text);
        let first = first_row(app.model(), List::Diff);
        app.update(|model| model.scroll_list_by(List::Diff, 1.0));
        assert_ne!(
            first_row(app.model(), List::Diff),
            first,
            "the diff scrolled"
        );
        let last = x + u16::try_from(text.len()).unwrap() - 1;
        assert_eq!(
            drag_and_copy(&mut app, &mut terminal, (x, y), (last, y)).as_deref(),
            Some(text)
        );
    }

    /// Dragging the divider sets the files' width, and a double press on it resets it.
    #[test]
    fn the_divider_drags_and_resets() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        let divider = app.panes.unwrap().divider.unwrap();
        let width = |app: &App| app.panes.unwrap().list.x;
        let before = width(&app);

        mouse_at(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            divider.x,
            divider.y,
        );
        mouse_at(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            40,
            divider.y,
        );
        mouse_at(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            40,
            divider.y,
        );
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(
            width(&app),
            41,
            "the diff starts right of the moved divider"
        );

        // The presses count by when they came, not by when the app handles them.
        let divider = app.panes.unwrap().divider.unwrap();
        let at = Instant::now();
        click_at(&mut app, divider.x, divider.y, at);
        click_at(&mut app, divider.x, divider.y, at + DOUBLE_CLICK);
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(width(&app), 41, "two slow presses keep the width");
        let at = at + DOUBLE_CLICK * 2;
        click_at(&mut app, divider.x, divider.y, at);
        settle(&mut app, &receiver, &mut terminal);
        click_at(&mut app, divider.x, divider.y, at + DOUBLE_CLICK / 2);
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(width(&app), before, "a double press resets the width");
    }

    /// Keys the terminal cannot honor do nothing: zoom keeps the code size.
    #[test]
    fn window_keys_do_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        let size = app.model().code_size;
        press(&mut app, KeyCode::Char('='), KeyModifiers::CONTROL);
        app.dispatch(Action::ZoomIn);
        assert_eq!(app.model().code_size.to_bits(), size.to_bits());
        assert!(!app.quitting());
    }

    /// What was copied since the app's last output was taken.
    fn copied(app: &mut App) -> Option<String> {
        app.take_outgoing().into_iter().find_map(|out| match out {
            Outgoing::Copy(text) => Some(text),
            _ => None,
        })
    }

    /// Double clicks the cell at `x`, `y` and returns what that copied.
    fn double_click(app: &mut App, x: u16, y: u16) -> Option<String> {
        let _ = app.take_outgoing();
        let at = Instant::now();
        click_at(app, x, y, at);
        click_at(app, x, y, at);
        copied(app)
    }

    /// The first screen row of `terminal` from `top` on that shows `text`, and the cell where
    /// it starts.
    fn find_cell(terminal: &Terminal<TestBackend>, top: u16, text: &str) -> (u16, u16) {
        let rows = screen(terminal);
        let y = (usize::from(top)..rows.len())
            .find(|&y| rows[y].contains(text))
            .unwrap_or_else(|| panic!("{text} shows"));
        let y = u16::try_from(y).unwrap();
        (cell_of(terminal, y, text), y)
    }

    /// Text in an overlay selects and copies as anywhere else: a double click copies a key in
    /// the cheat sheet and a setting's value, and `y` copies a picker's entry selected with a
    /// drag, since a double click on an entry opens it. Meanwhile a selection in the files hidden
    /// under the overlay is never copied.
    #[test]
    fn text_in_an_overlay_copies_what_it_shows() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        let tree = app.panes.unwrap().sidebar.unwrap().tree;
        let (x, y) = find_cell(&terminal, tree.y, "ci.yaml");
        let dragged = drag_and_copy(&mut app, &mut terminal, (x, y), (x + 1, y));
        assert_eq!(dragged.as_deref(), Some("ci"));

        app.dispatch(Action::ToggleHelp);
        settle(&mut app, &receiver, &mut terminal);
        let _ = app.take_outgoing();
        app.dispatch(Action::Copy);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Right), 0, 0);
        assert!(
            !app.take_outgoing()
                .iter()
                .any(|out| matches!(out, Outgoing::Copy(_))),
            "the files' selection under the sheet copies nothing"
        );
        let (x, y) = find_cell(&terminal, 0, "Ctrl+P");
        // Clicks count together by when they came, however soon they are handled.
        let at = Instant::now();
        let second = Duration::from_secs(1);
        click_at(&mut app, x + 1, y, at);
        click_at(&mut app, x + 1, y, at + second);
        assert_eq!(copied(&mut app), None);
        click_at(&mut app, x + 1, y, at + second);
        assert_eq!(copied(&mut app).as_deref(), Some("Ctrl+P"));
        assert_eq!(said(&app), ["Copied 1 line"]);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

        // The list takes the keys, so `y` copies rather than types.
        app.dispatch(Action::FindFiles);
        settle(&mut app, &receiver, &mut terminal);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        settle(&mut app, &receiver, &mut terminal);
        let list = app.panes.unwrap().picker.unwrap().list;
        let (x, y) = find_cell(&terminal, list.y, "src/engine.rs");
        let _ = app.take_outgoing();
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse_at(&mut app, MouseEventKind::Drag(MouseButton::Left), x + 12, y);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), x + 12, y);
        app.render(&mut terminal).unwrap();
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(copied(&mut app).as_deref(), Some("src/engine.rs"));
        assert_eq!(app.model().overlay, Some(Overlay::Picker));
        // A press on the cell the drag began on is a first click, never the second of a double
        // click, so it starts another drag rather than opening the entry, which a double click
        // then does.
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse_at(&mut app, MouseEventKind::Drag(MouseButton::Left), x + 3, y);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), x + 3, y);
        assert_eq!(app.model().overlay, Some(Overlay::Picker));
        assert_eq!(double_click(&mut app, x, y), None, "it opens the entry");
        assert_eq!(app.model().overlay, None);
        assert_eq!(app.model().shown_file(), Some("src/engine.rs"));

        app.dispatch(Action::OpenSettings);
        settle(&mut app, &receiver, &mut terminal);
        let (x, y) = find_cell(&terminal, 0, "compact");
        let _ = app.take_outgoing();
        let at = Instant::now();
        click_at(&mut app, x, y, at);
        // Applying it redraws the list, as a frame does between two presses.
        settle(&mut app, &receiver, &mut terminal);
        click_at(&mut app, x, y, at);
        assert_eq!(copied(&mut app).as_deref(), Some("compact"));
        settle(&mut app, &receiver, &mut terminal);
        assert!(
            app.model().selection().is_some(),
            "the value stays selected"
        );
    }

    /// With selecting off, a setting the wheel scrolls away from under the held button is not
    /// applied when the button comes up over the one that took its place; a click is.
    #[test]
    fn a_setting_scrolled_away_under_the_button_is_not_applied() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        app.update(|model| model.settings.mouse.select = false);
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.dispatch(Action::OpenSettings);
        settle(&mut app, &receiver, &mut terminal);
        let (x, y) = find_cell(&terminal, 0, "compact");
        let status = said(&app);

        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse_at(&mut app, MouseEventKind::ScrollDown, x, y);
        settle(&mut app, &receiver, &mut terminal);
        assert_ne!(
            find_cell(&terminal, 0, "compact"),
            (x, y),
            "the list scrolled"
        );
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), x, y);
        assert_eq!(said(&app), status, "nothing applied");

        let (x, y) = find_cell(&terminal, 0, "compact");
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), x, y);
        assert_eq!(
            app.model().look().density,
            review_ui::config::Density::Compact
        );
    }

    /// With `[keys] Copy = ["alt-y"]`, Alt+Y in the picker's query copies what is selected in
    /// its list, though the terminal hands the key over with its character: a key with Alt is a
    /// shortcut, which types nothing.
    #[test]
    fn an_alt_shortcut_copies_from_a_text_field() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let overrides = [("Copy".to_owned(), vec!["alt-y".to_owned()])]
            .into_iter()
            .collect();
        app.matcher = Matcher::new(&review_ui::keymap::keymap(&overrides).0);
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        app.dispatch(Action::FindFiles);
        settle(&mut app, &receiver, &mut terminal);
        let list = app.panes.unwrap().picker.unwrap().list;
        let (x, y) = find_cell(&terminal, list.y, "src/engine.rs");
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse_at(&mut app, MouseEventKind::Drag(MouseButton::Left), x + 2, y);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), x + 2, y);
        let _ = app.take_outgoing();
        assert!(
            app.model().typing_field().is_some(),
            "the query takes the keys"
        );

        app.render(&mut terminal).unwrap();
        press(&mut app, KeyCode::Char('y'), KeyModifiers::ALT);
        let copied = app.take_outgoing().into_iter().find_map(|out| match out {
            Outgoing::Copy(text) => Some(text),
            _ => None,
        });
        assert_eq!(copied.as_deref(), Some("src"));
        assert_eq!(app.model().picker.as_ref().unwrap().query, "");
    }

    #[test]
    fn enter_opens_the_picker_result_only_after_it_shows() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);

        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.model().mode, Mode::Tree);
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(app.model().overlay, Some(Overlay::Picker));
        let shown = app
            .model()
            .picker
            .as_ref()
            .unwrap()
            .entry()
            .unwrap()
            .path
            .clone();

        app.update(|model| model.scroll_list_by(List::Picker, 3.0));
        app.render(&mut terminal).unwrap();
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.model().overlay, Some(Overlay::Picker));

        app.update(|model| model.scroll_list_by(List::Picker, -3.0));
        app.render(&mut terminal).unwrap();
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        settle(&mut app, &receiver, &mut terminal);
        assert!(app.model().picker.is_none());
        assert_eq!(app.model().mode, Mode::Diff);
        assert_eq!(app.model().selected.as_deref(), Some(shown.as_str()));
    }

    #[test]
    fn dismissing_help_after_opening_a_picker_returns_enter_to_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);

        press(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('?'), KeyModifiers::NONE);
        assert_eq!(app.model().overlay, Some(Overlay::Help));

        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(app.model().overlay, Some(Overlay::Help));
        assert_eq!(app.model().mode, Mode::Tree);
        assert!(app.model().picker.is_none());

        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.render(&mut terminal).unwrap();
        assert_eq!(app.model().overlay, None);

        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(app.model().mode, Mode::Diff);
    }

    #[test]
    fn review_1_key_and_enter_wait_for_the_field_to_be_presented() {
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let (mut app, receiver) = demo(dir.path());
        let mut terminal = Terminal::new(TestBackend::new(160, 50)).unwrap();
        settle(&mut app, &receiver, &mut terminal);

        press(&mut app, KeyCode::Char('/'), KeyModifiers::NONE);
        assert!(app.model().typing_field().is_some());
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(
            app.model()
                .filter
                .as_ref()
                .is_some_and(|filter| filter.query.is_empty())
        );
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            app.model()
                .filter
                .as_ref()
                .is_some_and(|filter| filter.editing)
        );

        app.update(|model| model.mode = Mode::Tree);

        app.render(&mut terminal).unwrap();
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.model().filter_query(), Some("x"));
        assert!(app.model().typing_field().is_none());
    }

    /// First paint, input and actionable publications draw at once; a burst of background-only
    /// completions coalesces to one trailing frame at `BACKGROUND_FRAME`, and the trailing
    /// deadline still fires once the queue goes quiet.
    #[test]
    fn frame_cadence_coalesces_background_traffic_and_draws_input_at_once() {
        let start = Instant::now();
        let mut cadence = FrameCadence::new();

        // First paint always draws at once.
        assert!(!cadence.drawn());
        assert!(cadence.should_draw(start, false));
        cadence.did_draw();
        assert!(cadence.drawn());
        assert!(!cadence.should_draw(start, false));
        assert_eq!(cadence.wake_at(start, None), None);

        // Background-only completions schedule one trailing deadline without drawing immediately.
        let t1 = start + Duration::from_millis(2);
        cadence.record(t1, false, true);
        assert!(!cadence.should_draw(t1, false));
        let deadline = t1 + BACKGROUND_FRAME;
        assert_eq!(cadence.wake_at(t1, None), Some(deadline));

        // More background completions within the window keep the original deadline (no starvation).
        let t2 = t1 + Duration::from_millis(5);
        cadence.record(t2, false, true);
        assert!(!cadence.should_draw(t2, false));
        assert_eq!(cadence.wake_at(t2, None), Some(deadline));

        // Once the queue goes quiet and the trailing deadline arrives, the final frame draws.
        assert!(cadence.should_draw(deadline, false));
        cadence.did_draw();
        assert_eq!(cadence.wake_at(deadline, None), None);

        // Actionable publication (`urgent = true`) draws immediately even inside a coalescing window.
        let t3 = deadline + Duration::from_millis(1);
        cadence.record(t3, false, true);
        assert!(!cadence.should_draw(t3, false));
        assert!(cadence.should_draw(t3, true));
        cadence.did_draw();

        // Input (`immediate = true`) draws immediately and cancels any trailing deadline.
        let t4 = t3 + Duration::from_millis(1);
        cadence.record(t4, false, true);
        assert!(!cadence.should_draw(t4, false));
        cadence.record(t4 + Duration::from_millis(1), true, true);
        assert!(cadence.should_draw(t4 + Duration::from_millis(1), false));
        cadence.did_draw();

        // Timeout wake draws even if the clock reads slightly before the stored deadline.
        let t5 = t4 + Duration::from_millis(3);
        cadence.record(t5, false, true);
        cadence.note_timeout();
        assert!(cadence.should_draw(t5, false));
    }
}
