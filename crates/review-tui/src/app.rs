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
    Pointer, QuitKind, Settings, TextPress, Updated, list_of,
};
use review_ui::paint::display::DisplayLine;
use review_ui::paint::images::ComparisonPaint;
use review_ui::paint::{Palette, bars};
use review_ui::rows::Body;
use review_ui::text::{Column, Pane, SelectedText, TextPos};

use crate::color::Colors;
use crate::draw::{self, Painted, Scene, SheetScroll, first_row};
use crate::graphics::{Graphics, Uploads};
use crate::images::{self, CellSize, Images, Prepared};
use crate::keys::{self, Focus};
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

/// Something for the main loop to handle.
pub enum Message {
    /// A terminal event.
    Input(Event),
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
    matcher: Matcher<Focus>,
    editor: LineEdit,
    sender: Sender<Message>,
    timers: Vec<Timer>,
    outbox: Vec<Outgoing>,
    log: Log,
    quitting: bool,
    colors: Colors,
    /// The panes of the last frame, which the mouse lands on.
    panes: Option<Panes>,
    /// What the last frame drew that a click acts on, and where.
    clickables: Vec<(Rect, Clickable)>,
    /// The text the last frame painted as selected, where a right click copies.
    selected: Option<Painted>,
    press: Option<Press>,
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
        let opening = Panes::lay_out(area, settings.layout.sidebar, 0, false, false);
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
            panes: None,
            clickables: Vec::new(),
            selected: None,
            press: None,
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
            Message::Input(event) => self.input(event),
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

    /// Handles a terminal event.
    #[tracing::instrument(skip_all)]
    pub fn input(&mut self, event: Event) {
        match event {
            Event::Key(event) => self.key(&event),
            Event::Paste(text) => self.paste(&text),
            Event::Mouse(event) => self.mouse(event),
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
        let now = Instant::now();
        let typing = self.model().typing_field();
        let contexts = keys::contexts(self.model());
        let target = Target {
            contexts: &contexts,
            focus: Focus::of(self.model()),
            takes_text: typing.is_some(),
        };
        // The field's editing keys come first, as a text input's own bindings do, after the
        // keys waiting for a sequence they do not go on with.
        if let Some(field) = typing
            && !self.matcher.continues(key, &target)
        {
            let replays = self.matcher.flush(&target);
            self.replay(replays);
            self.follow_field();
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
            self.update(|model| model.submit_field(field));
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
        let Some(field) = self.model().typing_field() else {
            return;
        };
        self.follow_field();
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
        match self.model().typing_field() {
            Some(field) => {
                self.follow_field();
                self.editor.insert(text);
                self.edit_field(field);
            }
            None => {
                self.update(|model| {
                    model.notice("Pasted text ignored: only a / field takes text.");
                });
            }
        }
    }

    /// Hands the editor's text to the model's `field`.
    fn edit_field(&mut self, field: Field) {
        let text = self.editor.text().to_owned();
        self.update(|model| model.edit_field(field, &text));
        self.follow_field();
    }

    /// Keeps the editor on the field taking typing.
    fn follow_field(&mut self) {
        let Some(field) = self.model().typing_field() else {
            return;
        };
        if let Some(state) = self
            .model()
            .fields()
            .into_iter()
            .find(|state| state.field == field)
        {
            self.editor.follow(&state);
        }
    }

    /// A mouse event, as review-gui's pointer acts: under an overlay only the overlay reacts.
    pub fn mouse(&mut self, event: MouseEvent) {
        let Some(panes) = self.panes else {
            return;
        };
        let position = Position::new(event.column, event.row);
        match self.model().overlay {
            Some(overlay) => self.overlay_mouse(overlay, &panes, event, position),
            None => self.main_mouse(&panes, event, position),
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
                    self.press_around(Pane::Overlay, area, position, shift);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => self.drag_to(panes, position),
            MouseEventKind::Up(MouseButton::Left) => {
                let target = self.clickable_at(position);
                self.update(|model| model.release_text(pointer(position), target.as_ref()));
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
    fn main_mouse(&mut self, panes: &Panes, event: MouseEvent, position: Position) {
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
            MouseEventKind::Down(MouseButton::Left) => self.press_at(panes, position, shift),
            MouseEventKind::Drag(MouseButton::Left) => self.drag_to(panes, position),
            MouseEventKind::Up(MouseButton::Left) => {
                let resized = std::mem::take(&mut self.resizing);
                self.update(|model| {
                    if resized {
                        model.remember_layout();
                    }
                    model.release_text(pointer(position), None);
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
        let on = self.selected.as_ref().and_then(|painted| {
            let &(_, column) = painted.cells.iter().find(|(at, _)| *at == position)?;
            Some(SelectedText {
                selection: painted.selection,
                column,
            })
        });
        self.update(|model| model.right_click(on));
    }

    /// Counts a press on the divider at `position` as a quick series of presses on the same
    /// cell, and returns which press of the series it is; the model counts clicks on text.
    fn count_press(&mut self, position: Position) -> usize {
        let now = Instant::now();
        let count = match self.press {
            Some(last) if last.position == position && now - last.at < DOUBLE_CLICK => {
                last.count + 1
            }
            _ => 1,
        };
        self.press = Some(Press {
            at: now,
            position,
            count,
        });
        count
    }

    /// A press of the left button at `position`, extending a selection when `shift`: on the
    /// divider it starts a drag or, double, resets the files' width; on text, the text there.
    fn press_at(&mut self, panes: &Panes, position: Position, shift: bool) {
        if panes
            .divider
            .is_some_and(|divider| divider.contains(position))
        {
            if !self.model().settings.mouse.navigate {
                return;
            }
            if self.count_press(position) >= 2 {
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
            self.press_around(pane, area, position, shift);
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
        let Some((Pointed { on, at }, screen)) = self.text_pos(panes, pane, column, position)
        else {
            return;
        };
        let press = TextPress {
            pane,
            column,
            pos: at,
            on,
            screen,
            extend: shift,
            target: None,
            pointer: pointer(position),
        };
        self.update(|model| model.press_text(press));
    }

    /// The pointer dragged to `position` with the button down: the divider follows it, or the
    /// selection extends there, scrolling a row at a time past the list's edges.
    fn drag_to(&mut self, panes: &Panes, position: Position) {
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
            let pos = self
                .around_pos(pane, area, position)
                .map(|(pointed, _)| pointed.at);
            self.update(|model| model.drag_text(pointer(position), pos));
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
        let pos = self
            .text_pos(panes, pane, column, position)
            .map(|(pointed, _)| pointed.at);
        self.update(|model| model.drag_text(pointer(position), pos));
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

    /// Where `position` falls in `pane`'s text, reading a pair's line from `column`, and the
    /// screen row it is on: above the list, the start of its first row; below it, or past the
    /// last row, the end of its last, though the screen row stays the one the pointer is on.
    fn text_pos(
        &self,
        panes: &Panes,
        pane: Pane,
        column: Column,
        position: Position,
    ) -> Option<(Pointed<TextPos>, usize)> {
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
            (first + usize::from(position.y - area.top()), None)
        };
        let row = pointed.min(last_row);
        let byte = || self.byte_at(panes, pane, column, row, position.x);
        let pos = match pane {
            Pane::Diff => {
                let hit = match edge {
                    Some(false) => Pointed::both(Hit::Start),
                    Some(true) => Pointed::both(Hit::End),
                    None => byte().map_or(Pointed::both(Hit::End), |byte| byte.map(Hit::Byte)),
                };
                Pointed {
                    on: model.diff_pos(row, column, hit.on)?,
                    at: model.diff_pos(row, column, hit.at)?,
                }
            }
            Pane::Source => {
                let len = model.copyable(pane, column, row).map_or(0, str::len);
                let col = match edge {
                    Some(false) => Pointed::both(0),
                    Some(true) => Pointed::both(len),
                    None => byte().unwrap_or(Pointed::both(len)),
                };
                col.map(|col| TextPos {
                    row,
                    col: col.min(len),
                })
            }
            Pane::Tree | Pane::Files | Pane::Header | Pane::Bars | Pane::Title | Pane::Overlay => {
                return None;
            }
        };
        Some((pos, pointed))
    }

    /// A press of the left button at `position` on `pane`, drawn in `area`, extending a
    /// selection when `shift`, on what the last frame drew there that a click acts on.
    fn press_around(&mut self, pane: Pane, area: Rect, position: Position, shift: bool) {
        let Some((Pointed { on, at }, screen)) = self.around_pos(pane, area, position) else {
            return;
        };
        let target = self.clickable_at(position);
        let press = TextPress {
            pane,
            column: Column::Whole,
            pos: at,
            on,
            screen,
            extend: shift,
            target,
            pointer: pointer(position),
        };
        self.update(|model| model.press_text(press));
    }

    /// What the last frame drew at `position` that a click acts on.
    fn clickable_at(&self, position: Position) -> Option<Clickable> {
        self.clickables
            .iter()
            .find(|(at, _)| at.contains(position))
            .map(|(_, clickable)| clickable.clone())
    }

    /// Where `position` falls in the text the last frame drew in `area`, where `pane` around
    /// the lists shows, and the row the pointer is on, which may be past the last: above the
    /// area, the start of its first row; below it or its last row, the end of the last.
    fn around_pos(
        &self,
        pane: Pane,
        area: Rect,
        position: Position,
    ) -> Option<(Pointed<TextPos>, usize)> {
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
        let col = if position.y < area.top() {
            Pointed::both(0)
        } else if position.y >= area.bottom() || pointed > last {
            Pointed::both(text.len())
        } else {
            let cell = usize::from(position.x.saturating_sub(area.x));
            pointed_in(&DisplayLine::new(text), 0, cell, usize::from(area.width))
        };
        Some((col.map(|col| TextPos { row, col }), pointed))
    }

    /// Where column `x` falls in the text screen row `row` draws in `pane`, reading a pair's
    /// line from `column`, in bytes of that text; `None` on a row without code, such as one of
    /// the tool's own, left of where it draws its text.
    fn byte_at(
        &self,
        panes: &Panes,
        pane: Pane,
        column: Column,
        row: usize,
        x: u16,
    ) -> Option<Pointed<usize>> {
        let model = self.model();
        let area = panes.list;
        // The text, the cell it is drawn from and the cell its room ends before, and how far
        // it is moved left.
        let (text, code_at, end, skip) = match pane {
            Pane::Source => {
                let buffer = model.buffer.as_ref()?;
                let numbers = buffer_numbers(buffer.lines.lines.len());
                let skip = review_ui::scroll::whole_rows(model.buffer_text.offset());
                (
                    buffer.line(row),
                    area.x + MARKER + numbers,
                    area.right(),
                    skip,
                )
            }
            Pane::Diff => {
                let skip = review_ui::scroll::whole_rows(model.code_offset());
                let (left, _) = halves(area.width);
                let (lead, end) = match &model.rows.row_on_screen(row)?.body {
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
                        let text_at = crate::draw::diff::note_text_at(model, row, area)?;
                        let text = DisplayLine::new(model.diff_shown(row, column)?);
                        let cell = usize::from(x.checked_sub(text_at)?);
                        let room = usize::from(area.right().saturating_sub(text_at));
                        return Some(pointed_in(&text, 0, cell, room));
                    }
                };
                (
                    model.diff_shown(row, column)?,
                    lead + GUTTER + SIGN,
                    end,
                    skip,
                )
            }
            Pane::Tree | Pane::Files | Pane::Header | Pane::Bars | Pane::Title | Pane::Overlay => {
                return None;
            }
        };
        let cell = usize::from(x.saturating_sub(code_at));
        let room = usize::from(end.saturating_sub(code_at));
        Some(pointed_in(&DisplayLine::new(text), skip, cell, room))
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
            let contexts = keys::contexts(self.model());
            let target = Target {
                contexts: &contexts,
                focus: Focus::of(self.model()),
                takes_text: self.model().typing_field().is_some(),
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
        self.publish();
        let size = terminal.size()?;
        let area = Rect::new(0, 0, size.width, size.height);
        self.follow_field();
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
            images,
            clickables,
            selected,
            ..
        } = self;
        let model = driver.model();
        // Painting the buffer, then ratatui's diff of it against the last frame and the write of
        // what changed to the terminal.
        // This is ratatui's `draw` without its handling of the cursor, which the app hides as it
        // takes the terminal over and shows as it gives the terminal back.
        // ratatui's terminal then never hides the cursor, so it writes nothing when it drops; a
        // failed write there is reported with `eprintln!`, which panics on a terminal that went
        // away.
        let drawing = tracing::info_span!("terminal_draw").entered();
        terminal.autoresize()?;
        let mut frame = terminal.get_frame();
        let scene = Scene {
            panes: &mut panes,
            editor,
            sheet,
            clickables,
            selected,
            comparison: comparison.as_ref(),
            images: images.drawn(),
        };
        let drawn = draw::frame(frame.buffer_mut(), *colors, model, scene, now);
        terminal.flush()?;
        terminal.swap_buffers();
        terminal.backend_mut().flush()?;
        drop(drawing);
        self.panes = Some(panes);
        let dropped = self.update(|model| {
            drawn.into_iter().fold(false, |dropped, (pane, rows)| {
                model.show_text(pane, rows) || dropped
            })
        });
        // The frame showed a selection whose text has changed since; the next one shows it
        // gone.
        if dropped == Some(true) {
            return self.render(terminal);
        }
        Ok(())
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

/// Where a pointer falls in a row's text, as bytes or places in it.
#[derive(Debug, Clone, Copy)]
struct Pointed<T> {
    /// The start of the character drawn under it, which a click acts on.
    on: T,
    /// Where a selection from or to it begins or ends: `on`, but past the character on the
    /// last cell of a row's room, as [`pointed_in`] says.
    at: T,
}

impl<T: Copy> Pointed<T> {
    /// The pointer at `place`, both on it and at it, as past the text or above it.
    fn both(place: T) -> Self {
        Self {
            on: place,
            at: place,
        }
    }

    /// The same pointer in other units.
    fn map<U>(self, to: impl Fn(T) -> U) -> Pointed<U> {
        Pointed {
            on: to(self.on),
            at: to(self.at),
        }
    }
}

/// Where cell `cell` of a row's room, the `room` cells its text `line` is drawn in moved
/// `skip` cells left, falls in that text, in bytes of it.
///
/// A cell stands for the start of the character drawn in it, but never for a place past the
/// text the room shows: a cell after that text, or under the clip marker over the room's last
/// cell, stands for that text's end.
/// Where a selection begins or ends, the room's last cell, which has no cell after it to point
/// at, stands for that end too, so a drag that reaches the last character drawn takes it
/// whichever way it goes.
fn pointed_in(line: &DisplayLine, skip: usize, cell: usize, room: usize) -> Pointed<usize> {
    // A line that runs past its room gives the room's last cell to the clip marker, which
    // hides what lies under it, and a wide glyph that does not fit before the marker shows as
    // blanks.
    let cut = line.width() > skip + room;
    let shown = line.byte_at(skip + room.saturating_sub(usize::from(cut)));
    let on = line.byte_at(skip + cell).min(shown);
    let at = if cell + 1 >= room { shown } else { on };
    Pointed { on, at }
}

/// The pointer at the cell `position`, now.
fn pointer(position: Position) -> Pointer {
    Pointer {
        x: f32::from(position.x),
        y: f32::from(position.y),
        time: Instant::now(),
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
    use review_ui::model::Loaded;

    use super::*;

    /// The app over a fresh demo review in `dir`, on a 160×50 screen, and where its jobs
    /// report.
    ///
    /// A test that draws it takes [`crate::graphics::alone`] first, since the app registers the
    /// images it uploads where every drawing test would see them.
    fn demo(dir: &std::path::Path) -> (App, Receiver<Message>) {
        let review = prepare(&DemoPaths::under(dir), &fixture_dir(), DemoRequest::Fresh).unwrap();
        app_over(review)
    }

    /// The app over `review`, as [`demo`] opens it.
    fn app_over(review: review_core::Review) -> (App, Receiver<Message>) {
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
                    history: Some(history),
                    found: None,
                })
            }),
            Rect::new(0, 0, 160, 50),
            sender,
            Colors::TrueColor,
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

    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        app.input(Event::Key(KeyEvent::new(code, modifiers)));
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
        assert!(app.model().status.starts_with("Pasted text ignored"));

        press(&mut app, KeyCode::Char(' '), KeyModifiers::NONE);
        settle(&mut app, &receiver, &mut terminal);
        assert_ne!(app.model().totals(), before, "a typed space approves");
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
        let w = || {
            Message::Input(Event::Key(KeyEvent::new(
                KeyCode::Char('w'),
                KeyModifiers::NONE,
            )))
        };
        app.handle(w());
        assert!(app.model().look().wrap, "w wraps long lines");

        // The saves quitting waits for land, the last of them asking to quit.
        app.update(|model| model.quit(QuitKind::Interactive));
        while !app.quitting() {
            let message = receiver.recv_timeout(Duration::from_secs(10)).unwrap();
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
        app.handle(Message::Input(Event::Key(KeyEvent::new(
            KeyCode::Char(','),
            KeyModifiers::NONE,
        ))));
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
        assert!(panned.trim_end().ends_with("\"v1.md\""), "{panned:?}");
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
        for open in [
            Action::ToggleHelp,
            Action::OpenSettings,
            Action::ToggleOverview,
        ] {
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

    /// The left button at `column`, `row`, with `modifiers`.
    fn mouse_at(app: &mut App, kind: MouseEventKind, column: u16, row: u16) {
        app.mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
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
                        Some((offset, cell.text.clone()))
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
            code_at + 5,
            y,
        );
        mouse_at(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            code_at + 5,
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
    fn drag_and_copy(app: &mut App, from: (u16, u16), to: (u16, u16)) -> Option<String> {
        let _ = app.take_outgoing();
        mouse_at(app, MouseEventKind::Down(MouseButton::Left), from.0, from.1);
        mouse_at(app, MouseEventKind::Drag(MouseButton::Left), to.0, to.1);
        mouse_at(app, MouseEventKind::Up(MouseButton::Left), to.0, to.1);
        app.dispatch(Action::Copy);
        app.take_outgoing().into_iter().find_map(|out| match out {
            Outgoing::Copy(text) => Some(text),
            _ => None,
        })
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
        app.dispatch(Action::FocusDiff);
        settle(&mut app, &receiver, &mut terminal);
        let (x, y) = find_cell(&terminal, 0, "self.balances.iter()");
        let word = x + 5;
        select_cells(&mut app, &receiver, &mut terminal, (word, y), (word + 8, y));
        let status = app.model().status.clone();
        for miss in [word - 1, word + 8] {
            assert_eq!(right_copy(&mut app, miss, y), None, "beside it, at {miss}");
        }
        assert_eq!(app.model().status, status, "a miss says nothing");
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
            (space + 13, bar),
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
        select_cells(&mut app, &receiver, &mut terminal, (word, y), (word + 8, y));
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse_at(&mut app, MouseEventKind::Drag(MouseButton::Left), x + 4, y);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), x + 4, y);
        assert_eq!(right_copy(&mut app, word, y), None, "a stale frame");
        select_cells(&mut app, &receiver, &mut terminal, (word, y), (word + 8, y));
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
        app.dispatch(Action::FocusDiff);
        app.dispatch(Action::ToggleLayout);
        settle(&mut app, &receiver, &mut terminal);
        assert!(app.model().side_by_side());
        let (left, y) = find_cell(&terminal, 0, "self.balances.iter()");
        let right = last_cell_of(&terminal, y, "self.balances.iter()");
        assert!(right > left + 40, "both halves show it");
        for (from, other) in [(left + 5, right + 5), (right + 5, left + 5)] {
            select_cells(&mut app, &receiver, &mut terminal, (from, y), (from + 8, y));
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
            (name + 4, at),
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
            (word + 4, next),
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
            select_cells(&mut app, &receiver, &mut terminal, (word, y), (word + 8, y));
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
                (at + cells, row),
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
        let copied = drag_and_copy(&mut app, (x, y), (x + 5, y));
        assert_eq!(copied.as_deref(), Some("rev 1"));

        let tree = panes.sidebar.unwrap().tree;
        let y = (tree.top()..tree.bottom())
            .find(|&y| screen(&terminal)[usize::from(y)].contains(" engine.rs "))
            .unwrap();
        let x = cell_of(&terminal, y, "engine.rs");
        let copied = drag_and_copy(&mut app, (x, y), (x + 9, y));
        assert_eq!(copied.as_deref(), Some("engine.rs"));
        settle(&mut app, &receiver, &mut terminal);

        let y = panes.header.y;
        let x = cell_of(&terminal, y, "src/engine.rs");
        let copied = drag_and_copy(&mut app, (x, y), (x + 13, y));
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
        let copied = drag_and_copy(&mut app, (tree.x, last), (tree.x + 4, tree.bottom() - 1));
        assert!(copied.is_some_and(|text| !text.contains('\n')));
    }

    /// The app over a review of a branch that adds `files`, paths and contents, in a new
    /// repository under `dir`, as [`demo`] opens it.
    fn scratch(dir: &std::path::Path, files: &[(&str, &str)]) -> (App, Receiver<Message>) {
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
        git(&["init", "--quiet", "--initial-branch=main"]);
        git(&["commit", "--quiet", "--allow-empty", "-m", "base"]);
        git(&["checkout", "--quiet", "-b", "feature"]);
        for (path, content) in files {
            let full = repo.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, content).unwrap();
        }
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
        press(&mut app, KeyCode::Char('h'), KeyModifiers::NONE);
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(app.model().folder(), Some("docs"));
        let (x, y) = find_cell(&terminal, panes.list.y, notes);
        assert_eq!(double_click(&mut app, x + 15, y).as_deref(), Some(notes));
        let end = x + u16::try_from(notes.len()).unwrap();
        assert_eq!(
            drag_and_copy(&mut app, (x + 5, y), (end, y)).as_deref(),
            Some("release notes.md")
        );
        assert_eq!(
            drag_and_copy(&mut app, (x, y), (end, y)).as_deref(),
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

        // The header, too narrow for the path whole
        app.update(|model| model.show_file(path));
        settle(&mut app, &receiver, &mut terminal);
        let shown = "crates/r/s/model/select.rs";
        let (x, y) = find_cell(&terminal, panes.header.y, shown);
        assert_eq!(y, panes.header.y);
        assert_eq!(double_click(&mut app, x + 9, y).as_deref(), Some(path));
        let end = x + u16::try_from(shown.len()).unwrap();
        assert_eq!(
            drag_and_copy(&mut app, (x + 11, y), (end, y)).as_deref(),
            Some("model/select.rs")
        );
        assert_eq!(
            drag_and_copy(&mut app, (x, y), (end, y)).as_deref(),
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
        let copied = drag_and_copy(&mut app, (x, y), (x + 20, y));
        assert_eq!(copied, Some(name));
    }

    /// A drag that reaches the last cell of text cut at a pane's edge takes the last character
    /// drawn there, whichever way it goes, and never the text the edge or a clip marker hides:
    /// a path in a folder's diff, cut by the pane's edge, and lines of code, one that just
    /// fills its room with a wide glyph last, one the clip marker cuts, and one whose wide
    /// glyph the marker cuts.
    /// A double click on the last cell still takes the word drawn there.
    #[test]
    fn a_drag_to_the_cut_edge_takes_the_last_character_shown() {
        // The cells code has on screen once the files are hidden.
        const ROOM: usize = 30;
        let dir = tempfile::tempdir().unwrap();
        let _registry = crate::graphics::alone();
        let folder = "docs/a_rather_long_folder_name/another_long_folder";
        let fits = format!("{} 漢字", "w".repeat(ROOM - 5));
        let cut = format!("{}AZ_hidden", "c".repeat(ROOM - 2));
        let wide_cut = format!("{}漢tail", "d".repeat(ROOM - 2));
        let code = [fits.as_str(), &cut, &wide_cut].join("\n");
        let (mut app, receiver) = scratch(
            dir.path(),
            &[
                (&format!("{folder}/a.md"), "a\n"),
                (&format!("{folder}/b.md"), "b\n"),
                ("src/edge.rs", &format!("{code}\n")),
            ],
        );
        let width = u16::try_from(ROOM).unwrap() + FRAME + GUTTER + SIGN;
        let mut terminal = Terminal::new(TestBackend::new(width, 16)).unwrap();
        settle(&mut app, &receiver, &mut terminal);
        let last = width - 1;

        // A path in a folder's diff, cut by the pane's edge: a drag over part of it takes what
        // shows up to the edge, and one over all of it takes the path whole.
        app.update(|model| model.show_file(&format!("{folder}/a.md")));
        press(&mut app, KeyCode::Char('h'), KeyModifiers::NONE);
        settle(&mut app, &receiver, &mut terminal);
        assert_eq!(app.model().folder(), Some(folder));
        let panes = app.panes.unwrap();
        let (x, y) = find_cell(&terminal, panes.list.y, "docs/a_rather");
        let row = screen(&terminal).swap_remove(usize::from(y));
        let shown: String = row.chars().skip(usize::from(x)).collect();
        assert!(
            folder.starts_with(shown.as_str()) && shown.len() < folder.len(),
            "the edge cuts the path: {shown:?}"
        );
        let part = shown.get(5..).unwrap();
        for (from, to) in [(x + 5, last), (last, x + 5)] {
            assert_eq!(
                drag_and_copy(&mut app, (from, y), (to, y)).as_deref(),
                Some(part),
                "{from} → {to}"
            );
        }
        assert_eq!(
            drag_and_copy(&mut app, (x, y), (last, y)).as_deref(),
            Some(format!("{folder}/a.md").as_str())
        );

        // Lines of code across the whole width, each in a room of `ROOM` cells.
        app.dispatch(Action::ToggleSidebar);
        app.update(|model| model.show_file("src/edge.rs"));
        settle(&mut app, &receiver, &mut terminal);
        let panes = app.panes.unwrap();
        let code_at = panes.list.x + FRAME + GUTTER + SIGN;
        assert_eq!(
            usize::from(panes.list.right() - code_at),
            ROOM,
            "the code's room"
        );
        assert_eq!(last, panes.list.right() - 1);
        let row_of = |terminal: &Terminal<TestBackend>, start: &str| {
            let (_, y) = find_cell(terminal, panes.list.y, start);
            y
        };
        let shown_cut = format!("{}A", "c".repeat(ROOM - 2));
        let shown_wide = "d".repeat(ROOM - 2);
        for (start, copies) in [
            // Just fits: the wide glyph in the last two cells is drawn whole.
            ("wwww", fits.as_str()),
            // The clip marker over the last cell hides `Z`.
            ("cccc", &shown_cut),
            // The wide glyph would end under the marker, so none of it shows.
            ("dddd", &shown_wide),
        ] {
            let y = row_of(&terminal, start);
            for (from, to) in [(code_at, last), (last, code_at)] {
                assert_eq!(
                    drag_and_copy(&mut app, (from, y), (to, y)).as_deref(),
                    Some(copies),
                    "{start}: {from} → {to}"
                );
            }
            settle(&mut app, &receiver, &mut terminal);
        }
        let y = row_of(&terminal, "wwww");
        assert_eq!(double_click(&mut app, last, y).as_deref(), Some("漢字"));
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

        let divider = app.panes.unwrap().divider.unwrap();
        for _ in 0..2 {
            mouse_at(
                &mut app,
                MouseEventKind::Down(MouseButton::Left),
                divider.x,
                divider.y,
            );
            mouse_at(
                &mut app,
                MouseEventKind::Up(MouseButton::Left),
                divider.x,
                divider.y,
            );
        }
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

    /// Double clicks the cell at `x`, `y` and returns what that copied.
    fn double_click(app: &mut App, x: u16, y: u16) -> Option<String> {
        let _ = app.take_outgoing();
        for _ in 0..2 {
            mouse_at(app, MouseEventKind::Down(MouseButton::Left), x, y);
            mouse_at(app, MouseEventKind::Up(MouseButton::Left), x, y);
        }
        app.take_outgoing().into_iter().find_map(|out| match out {
            Outgoing::Copy(text) => Some(text),
            _ => None,
        })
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
        let copied = drag_and_copy(&mut app, (x, y), (x + 2, y));
        assert_eq!(copied.as_deref(), Some("ci"));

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
        assert_eq!(double_click(&mut app, x + 1, y).as_deref(), Some("Ctrl+P"));
        assert_eq!(app.model().status, "Copied 1 line.");
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);

        // The list takes the keys, so `y` copies rather than types.
        app.dispatch(Action::FindFiles);
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        settle(&mut app, &receiver, &mut terminal);
        let list = app.panes.unwrap().picker.unwrap().list;
        let (x, y) = find_cell(&terminal, list.y, "src/engine.rs");
        let _ = app.take_outgoing();
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse_at(&mut app, MouseEventKind::Drag(MouseButton::Left), x + 13, y);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), x + 13, y);
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        let copied = app.take_outgoing().into_iter().find_map(|out| match out {
            Outgoing::Copy(text) => Some(text),
            _ => None,
        });
        assert_eq!(copied.as_deref(), Some("src/engine.rs"));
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
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), x, y);
        // Applying it redraws the list, as a frame does between two presses.
        settle(&mut app, &receiver, &mut terminal);
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), x, y);
        let copied = app.take_outgoing().into_iter().find_map(|out| match out {
            Outgoing::Copy(text) => Some(text),
            _ => None,
        });
        assert_eq!(copied.as_deref(), Some("compact"));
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
        let status = app.model().status.clone();

        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse_at(&mut app, MouseEventKind::ScrollDown, x, y);
        settle(&mut app, &receiver, &mut terminal);
        assert_ne!(
            find_cell(&terminal, 0, "compact"),
            (x, y),
            "the list scrolled"
        );
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), x, y);
        assert_eq!(app.model().status, status, "nothing applied");

        let (x, y) = find_cell(&terminal, 0, "compact");
        mouse_at(&mut app, MouseEventKind::Down(MouseButton::Left), x, y);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), x, y);
        assert_eq!(app.model().status, "Density compact.");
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
        mouse_at(&mut app, MouseEventKind::Drag(MouseButton::Left), x + 3, y);
        mouse_at(&mut app, MouseEventKind::Up(MouseButton::Left), x + 3, y);
        let _ = app.take_outgoing();
        assert!(
            app.model().typing_field().is_some(),
            "the query takes the keys"
        );

        press(&mut app, KeyCode::Char('y'), KeyModifiers::ALT);
        let copied = app.take_outgoing().into_iter().find_map(|out| match out {
            Outgoing::Copy(text) => Some(text),
            _ => None,
        });
        assert_eq!(copied.as_deref(), Some("src"));
        assert_eq!(app.model().picker.as_ref().unwrap().query, "");
    }
}
