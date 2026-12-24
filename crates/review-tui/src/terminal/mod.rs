//! The real terminal: taking it over, the main loop, and giving it back as it was, on quit, on
//! a signal and on a panic alike.
//!
//! While the review shows, the terminal is in raw mode on its alternate screen with the mouse,
//! unless the configuration lets it do nothing, bracketed paste and, where the terminal supports it, the kitty keyboard protocol's
//! disambiguation; the title shows the review, on top of the title it had, which comes back.
//! Every frame is wrapped in synchronized output, so the terminal never shows half of one.
//! Copies go to the clipboard through OSC 52, which also works over ssh, and on a local session
//! also through the platform's clipboard command, for terminals that ignore OSC 52.
//!
//! The keyboard protocol is asked for without asking the terminal whether it speaks it, which
//! would wait for an answer: one that does not ignores the request, and its keys come as it
//! sends them.
//! Only the Linux console is not asked, since it can print part of the request.
//!
//! Raw mode keeps the terminal's own keys from sending signals, so the ones that come are from
//! outside: a hang-up, an interrupt or a termination quits once the marks queued and in flight
//! are saved or have failed, since nobody may be there to see a failure.
//! A second one still lets the app quit and exit as it would, but exits a few seconds later
//! whether or not it did, and a third exits at once; whichever way out comes first exits, and
//! the other does nothing.
//! A stop from outside, which Ctrl+Z cannot send in raw mode, stops the app as it is; when it
//! continues, it takes the terminal again, which the shell may have changed, and redraws it.
//!
//! A terminal that cannot be drawn to any more, as after a hang-up, ends the session as a quit
//! does; once a write to standard output failed, nothing more is written there, while raw mode,
//! which lives on the terminal device, still comes back wherever the device takes it.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crossterm::clipboard::CopyToClipboard;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{
    BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
    SetTitle, disable_raw_mode, enable_raw_mode,
};
use crossterm::{cursor, execute, queue};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use review_ui::model::{Opener, Phase, QuitKind, Settings};
use review_ui::worker;

use crate::app::{App, FrameCadence, Message, Outgoing, next_batch};
use crate::clipboard;
use crate::color::Colors;
use crate::graphics::{Environment, Graphics, Uploads};
use crate::images::CellSize;
use crate::log::Log;

#[cfg(unix)]
mod hangup;

/// Whether raw mode is on, so the terminal's own mode comes back.
static RAW: AtomicBool = AtomicBool::new(false);

/// Whether the alternate screen, the mouse, bracketed paste and the hidden cursor are on.
static SCREEN: AtomicBool = AtomicBool::new(false);

/// Whether the kitty keyboard protocol's flags were pushed, so they are popped again.
static ENHANCED: AtomicBool = AtomicBool::new(false);

/// Whether the app captures the mouse, which it does unless the configuration lets the mouse do
/// nothing; the terminal then keeps the mouse for its own selection.
static MOUSE: AtomicBool = AtomicBool::new(true);

/// Whether the terminal's title was pushed on its stack, so it is popped again.
static TITLE: AtomicBool = AtomicBool::new(false);

/// Whether standard output, where the terminal is drawn, went away: a write to it failed, so
/// nothing more is written there.
static GONE: AtomicBool = AtomicBool::new(false);

/// How far the app got toward its exit: [`QUITTING`], [`QUIT`], [`FORCED`] or [`LEFT`].
///
/// The normal way out and a forced exit each claim the exit, once for the process; whichever
/// does first ends it, and the other does nothing.
static ENDING: AtomicU8 = AtomicU8::new(QUITTING);

/// The app runs or quits, and marks may still wait to be saved.
const QUITTING: u8 = 0;

/// The main loop ended, so quitting finished: nothing waits to be saved any more.
const QUIT: u8 = 1;

/// A forced exit claimed the exit: it gave the terminal back or does so, for good, and ends
/// the process.
const FORCED: u8 = 2;

/// The normal way out claimed the exit, so no forced exit comes any more.
const LEFT: u8 = 3;

/// Whether a forced exit claimed the exit, after which nothing takes the terminal again.
fn forced() -> bool {
    ENDING.load(Ordering::SeqCst) == FORCED
}

/// Claims the exit for the normal way out, once everything after the main loop is done; when a
/// forced exit claimed it first, waits for that exit, which ends the process within its own
/// deadline.
///
/// The claim holds for the rest of the process: a later run in it has no forced exit.
pub fn finish_exit() {
    let left = ENDING.try_update(Ordering::SeqCst, Ordering::SeqCst, |ending| {
        (ending != FORCED).then_some(LEFT)
    });
    if left.is_err() {
        loop {
            std::thread::park();
        }
    }
}

/// How long a write waits, in all, for a terminal that cannot take it just then, so a terminal
/// that never drains cannot hold the app, its teardown included.
const BUSY_DEADLINE: Duration = Duration::from_secs(1);

/// xterm's control sequences that save the window title on its stack and restore it.
const PUSH_TITLE: &str = "\x1b[22;0t";
const POP_TITLE: &str = "\x1b[23;0t";

/// Takes the terminal over: raw mode, the alternate screen, the mouse unless it may do nothing,
/// bracketed paste, the keyboard protocol, and a saved title; each step is marked before it
/// runs, so [`give_back`] undoes whatever a failure left behind.
///
/// It takes the terminal again when the app continues after a stop, setting raw mode and the
/// screen's modes anew, since the shell may have put its own modes back meanwhile.
/// Returns whether it took the terminal, which it never does once a forced exit gave it back
/// for good.
#[tracing::instrument(skip_all)]
fn take_over(stdout: &mut Output) -> io::Result<bool> {
    if forced() {
        return Ok(false);
    }
    // crossterm counts raw mode as on even when a shell turned it off during a stop.
    if RAW.swap(true, Ordering::SeqCst) {
        disable_raw_mode()?;
    }
    enable_raw_mode()?;
    // A forced exit that began meanwhile may have given raw mode back before it was set again.
    if forced() {
        RAW.store(false, Ordering::SeqCst);
        disable_raw_mode()?;
        return Ok(false);
    }
    SCREEN.store(true, Ordering::SeqCst);
    // Focus reports tell the app when another tmux client may have attached.
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange,
        cursor::Hide
    )?;
    if MOUSE.load(Ordering::SeqCst) {
        execute!(stdout, EnableMouseCapture)?;
    }
    // A terminal without the protocol ignores the push, as it ignores the pop, but for older
    // Linux consoles, which print what follows the `>` or `<`.
    // Windows' console API, which crossterm uses there, takes neither.
    let linux_console = std::env::var_os("TERM").is_some_and(|term| term == "linux");
    if cfg!(unix) && !linux_console && !ENHANCED.swap(true, Ordering::SeqCst) {
        execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    if !TITLE.swap(true, Ordering::SeqCst) {
        write!(stdout, "{PUSH_TITLE}")?;
    }
    stdout.flush()?;
    Ok(true)
}

/// Standard output, which marks it [`GONE`] when a write to it fails because the terminal
/// behind it went away, and tries a write the terminal cannot take just then again.
struct Output;

impl Output {
    /// Whether standard output can still be written to, as far as anyone knows.
    fn reached() -> bool {
        !GONE.load(Ordering::SeqCst)
    }

    /// Marks standard output gone when `err` says so.
    fn failed(err: &io::Error) {
        if gone(err) {
            GONE.store(true, Ordering::SeqCst);
        }
    }
}

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        retried(|| io::stdout().write(bytes)).inspect_err(Self::failed)
    }

    fn flush(&mut self) -> io::Result<()> {
        retried(|| io::stdout().flush()).inspect_err(Self::failed)
    }
}

/// Whether the write that failed with `err` found the terminal gone for good: hung up, closed,
/// or no longer a device.
fn gone(err: &io::Error) -> bool {
    let device_gone = cfg_select! {
        unix => {
            rustix::io::Errno::from_io_error(err).is_some_and(|errno| {
                [
                    rustix::io::Errno::IO,
                    rustix::io::Errno::NXIO,
                    rustix::io::Errno::BADF,
                ]
                .contains(&errno)
            })
        }
        _ => { false }
    };
    err.kind() == io::ErrorKind::BrokenPipe || device_gone
}

/// Whether the write that failed with `err` may succeed when tried again: it was interrupted,
/// or the terminal could not take more just then.
fn transient(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

/// Runs `write` until it does not fail [`transient`]ly, or for [`BUSY_DEADLINE`], and returns
/// how its last try went.
fn retried<T>(mut write: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let deadline = Instant::now() + BUSY_DEADLINE;
    loop {
        match write() {
            Err(err) if transient(&err) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1));
            }
            tried => return tried,
        }
    }
}

/// Gives the terminal back as it was, once, however far taking it over got; every step runs
/// even when an earlier one fails, and the first failure is returned.
///
/// Raw mode comes back first and regardless, since it lives on the terminal device: a write to
/// standard output that blocks cannot keep it on.
/// What goes to standard output goes only while it is there.
pub fn give_back() -> io::Result<()> {
    if RAW.swap(false, Ordering::SeqCst) {
        // A terminal device that went away has no mode left to restore.
        disable_raw_mode().ok();
    }
    let mut stdout = Output;
    let mut first: io::Result<()> = Ok(());
    let mut step = |result: io::Result<()>| {
        if first.is_ok() {
            first = result;
        }
    };
    let screen = SCREEN.swap(false, Ordering::SeqCst);
    if screen && Output::reached() {
        // A frame cut short, by a panic or a forced exit, leaves synchronized output on.
        step(execute!(stdout, EndSynchronizedUpdate));
        // The images a quit that could not wait left, which the terminal would keep.
        let drops = Uploads::drops_now();
        if !drops.is_empty() {
            step(write!(stdout, "{drops}").and_then(|()| stdout.flush()));
        }
    }
    if ENHANCED.swap(false, Ordering::SeqCst) && Output::reached() {
        step(execute!(stdout, PopKeyboardEnhancementFlags));
    }
    if screen && Output::reached() {
        step(execute!(
            stdout,
            DisableBracketedPaste,
            DisableFocusChange,
            DisableMouseCapture,
            LeaveAlternateScreen,
            cursor::Show
        ));
    }
    if TITLE.swap(false, Ordering::SeqCst) && Output::reached() {
        step(write!(stdout, "{POP_TITLE}").and_then(|()| stdout.flush()));
    }
    first
}

/// Installs a panic hook that gives the terminal back and prints the kept diagnostics before
/// the panic's report, then ends the process: a job thread's panic must not leave the review
/// running on a terminal no longer set up for it.
///
/// The report is written as the standard library's hook writes it, ignoring a failure: standard
/// error may be the terminal that went away, and a panic printing there, as `eprintln!` and
/// color-eyre's hook do, would abort the process.
pub fn install_panic_hook(log: Log) {
    std::panic::set_hook(Box::new(move |info| {
        // The terminal is going away with the process; a failure here cannot be reported
        // anywhere better than the panic's own report below.
        give_back().ok();
        log.replay();
        let backtrace = Backtrace::capture();
        let mut stderr = io::stderr().lock();
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        // Nowhere is left to report a failure to write the report.
        writeln!(stderr, "thread '{name}' {info}").ok();
        if backtrace.status() == BacktraceStatus::Captured {
            writeln!(stderr, "{backtrace}").ok();
        }
        std::process::exit(101);
    }));
}

/// The terminal's text for the window title `title`: the review's title without control
/// characters, which could end the title's sequence and act on the terminal.
fn clean_title(title: &str) -> String {
    title
        .chars()
        .filter(|character| !character.is_control())
        .collect()
}

/// Does what the model asked of the terminal's output.
fn send(stdout: &mut impl io::Write, outgoing: Vec<Outgoing>) -> io::Result<()> {
    for item in outgoing {
        match item {
            Outgoing::Copy(text) => queue!(stdout, CopyToClipboard::to_clipboard_from(text))?,
            Outgoing::CopyPrimary(text) => {
                queue!(stdout, CopyToClipboard::to_primary_from(text))?;
            }
            Outgoing::Title(title) => queue!(stdout, SetTitle(clean_title(&title)))?,
            Outgoing::Escape(sequence) => write!(stdout, "{sequence}")?,
        }
    }
    stdout.flush()
}

/// What the terminal session ends with besides the review: a panic on purpose after the first
/// frame, to check that the terminal comes back.
#[derive(Debug, Clone, Copy, Default)]
pub struct Checks {
    /// Panics once the first frame is drawn.
    pub panic_after_first_frame: bool,
}

/// Shows the review `opener` opens in the terminal until the reviewer quits, drawing the first
/// frame while it opens; returns the phase the review was in when the reviewer quit, which is
/// [`Phase::Failed`] for one that could not be opened.
///
/// A terminal that can no longer be drawn to ends the session as a quit does, once the marks
/// queued and in flight are saved or have failed.
///
/// # Errors
///
/// Returns an error when the terminal cannot be taken over, set up for the session or given
/// back; it is given back either way, as far as it is still there.
pub fn run(
    settings: Settings,
    opener: Opener,
    colors: Colors,
    log: &Log,
    checks: Checks,
    environment: &Environment,
) -> io::Result<Phase> {
    MOUSE.store(settings.mouse.any(), Ordering::SeqCst);
    if let Err(err) = take_over(&mut Output) {
        // The failure to take it over is the one to report.
        give_back().ok();
        return Err(err);
    }
    let clipboard_worker = clipboard::start();
    let shown = show(
        settings,
        opener,
        colors,
        log,
        checks,
        environment,
        &clipboard_worker.sender(),
    );
    let given_back = give_back();
    // After the terminal is back, so a backlog of copies never holds it in raw mode; a copy
    // made just before quitting still reaches its command, as far as the bound allows.
    clipboard_worker.flush(clipboard::DRAIN_DEADLINE);
    let phase = shown?;
    given_back?;
    Ok(phase)
}

/// Inside tmux, starts reading whether its client's terminal shows images, which takes calls
/// of tmux, as the app starts and on each ask, when focus or a resize says another client may
/// have attached; each change goes to the main loop through `sender`, and until the first
/// reading none show, as none do when tmux cannot be read, which goes to `log`. Returns where
/// to ask, which nothing reads outside tmux.
fn read_tmux(
    environment: &Environment,
    sender: &mpsc::Sender<Message>,
    log: &Log,
) -> mpsc::Sender<()> {
    let (ask, asks) = mpsc::channel();
    if environment.tmux_pane.is_some() {
        let environment = environment.clone();
        let sender = sender.clone();
        let log = log.clone();
        std::thread::spawn(move || {
            environment.follow_tmux(&asks, |graphics| {
                if graphics.is_none() {
                    log.write(
                        "tmux could not say what its client's terminal shows; images stay off",
                    );
                }
                let graphics = graphics.unwrap_or(Graphics::None);
                sender.send(Message::Graphics(graphics)).is_ok()
            });
        });
    }
    ask
}

/// The main loop: terminal input and signals on threads of their own, job completions and
/// timers, and one frame after each batch; copies go to the clipboard commands through
/// `copier`.
/// Returns the phase the review was in when the reviewer quit or the terminal went away.
fn show(
    settings: Settings,
    opener: Opener,
    colors: Colors,
    log: &Log,
    checks: Checks,
    environment: &Environment,
    copier: &worker::Sender<clipboard::Clip>,
) -> io::Result<Phase> {
    let (sender, receiver) = mpsc::channel();
    #[cfg(unix)]
    let _hangup = hangup::watch(sender.clone(), log.clone())
        .inspect_err(|err| log.write(&format!("cannot watch the terminal for hang-up: {err}")))
        .ok();
    let input = sender.clone();
    std::thread::spawn(move || {
        loop {
            match crossterm::event::read() {
                Ok(event) => {
                    let at = Instant::now();
                    if input.send(Message::Input { event, at }).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    input.send(Message::InputEnded(err.to_string())).ok();
                    break;
                }
            }
        }
    });
    #[cfg(unix)]
    signals::watch(sender.clone(), log.clone())?;
    let mut terminal = Terminal::new(CrosstermBackend::new(Output))?;
    let size = terminal.size()?;
    let ask_tmux = read_tmux(environment, &sender, log);
    let mut app = App::new(
        settings,
        opener,
        Rect::new(0, 0, size.width, size.height),
        sender,
        colors,
        log.clone(),
    );
    app.set_graphics(environment.graphics());
    // Whether the terminal could not be drawn to; it then gets no more frames.
    let mut lost = false;
    let mut cadence = FrameCadence::new();
    loop {
        let now = Instant::now();
        let urgent = app.quitting() || app.model().publishes() || app.has_outgoing();
        let mut drew_first = false;
        if !lost && cadence.should_draw(now, urgent) {
            // Before taking what goes out, so the title the opened review or a capture brings
            // goes with its frame.
            app.publish();
            let outgoing = app.take_outgoing();
            queue_copies(&outgoing, copier);
            let reached =
                send(terminal.backend_mut(), outgoing).and_then(|()| draw(&mut terminal, &mut app));
            match reached {
                Ok(()) => {
                    drew_first = !cadence.drawn();
                    cadence.did_draw();
                }
                Err(err) => {
                    // The marks are saved before the session ends, which nobody sees any more.
                    log.write(&format!("the terminal cannot be drawn to: {err}"));
                    lost = true;
                    app.update(|model| model.quit(QuitKind::Unattended));
                }
            }
        }
        if app.quitting() {
            break;
        }
        if checks.panic_after_first_frame && drew_first {
            panic_on_purpose();
        }
        // A loop that can no longer draw only drains the saves, so no frame wakes it.
        let now = Instant::now();
        let wake = if lost {
            app.wake_at(now, false)
        } else {
            cadence.wake_at(now, app.wake_at(now, true))
        };
        let Some(batch) = next_batch(&receiver, wake) else {
            break;
        };
        handle_terminal_batch(
            batch,
            &mut app,
            #[cfg(unix)]
            &mut terminal,
            #[cfg(unix)]
            !lost,
            #[cfg(unix)]
            log,
            &ask_tmux,
            &mut cadence,
        );
    }
    // Quitting finished, so a forced exit from now on cuts short only what follows; the
    // exchange fails only once a way out claimed the exit.
    ENDING
        .compare_exchange(QUITTING, QUIT, Ordering::SeqCst, Ordering::SeqCst)
        .ok();
    // The terminal drops the images' data, which outlives the screen they were on.
    if !lost {
        app.drop_images(true);
        if let Err(err) = send(terminal.backend_mut(), app.take_outgoing()) {
            log.write(&format!("the terminal cannot be drawn to: {err}"));
        }
    }
    Ok(app.model().phase.clone())
}

/// Forwards any clipboard and primary-selection copies in `outgoing` to `copier`.
fn queue_copies(outgoing: &[Outgoing], copier: &worker::Sender<clipboard::Clip>) {
    for item in outgoing {
        match item {
            Outgoing::Copy(text) => copier.send(clipboard::Clip {
                text: text.clone(),
                board: clipboard::Board::Clipboard,
            }),
            Outgoing::CopyPrimary(text) => copier.send(clipboard::Clip {
                text: text.clone(),
                board: clipboard::Board::Primary,
            }),
            Outgoing::Title(_) | Outgoing::Escape(_) => {}
        }
    }
}

/// Processes one batch of terminal events, signals and background completions, advancing timers
/// and updating the frame cadence.
fn handle_terminal_batch(
    batch: Vec<Message>,
    app: &mut App,
    #[cfg(unix)] terminal: &mut Terminal<CrosstermBackend<Output>>,
    #[cfg(unix)] draws: bool,
    #[cfg(unix)] log: &Log,
    ask_tmux: &mpsc::Sender<()>,
    cadence: &mut FrameCadence,
) {
    let mut immediate = false;
    let mut background = false;
    if batch.is_empty() {
        cadence.note_timeout();
    }
    for message in batch {
        match message {
            #[cfg(unix)]
            Message::Signal(signal) => {
                immediate = true;
                signals::handle(signal, app, terminal, draws, log);
            }
            other => {
                match &other {
                    Message::Input { .. } | Message::InputEnded(_) | Message::Qa(_) => {
                        immediate = true;
                    }
                    Message::Done(_) | Message::Graphics(_) | Message::Prepared(_) => {
                        background = true;
                    }
                    #[cfg(unix)]
                    Message::Signal(_) => immediate = true,
                }
                if let Message::Input {
                    event: Event::FocusGained | Event::Resize(..),
                    ..
                } = other
                {
                    // Nothing reads the asks outside tmux.
                    ask_tmux.send(()).ok();
                }
                app.handle(other);
            }
        }
    }
    let now = Instant::now();
    app.tick(now);
    cadence.record(now, immediate, background);
}

/// Draws one frame inside synchronized output; the trace tells the frames that show the review
/// from those drawn while it opens.
#[tracing::instrument(skip_all, fields(opening = matches!(app.model().phase, Phase::Loading)))]
pub(crate) fn draw<W: Write>(
    terminal: &mut Terminal<CrosstermBackend<W>>,
    app: &mut App,
) -> io::Result<()> {
    app.set_cell(cell_size());
    execute!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    let frame = app.render_frame(terminal);
    execute!(terminal.backend_mut(), EndSynchronizedUpdate)?;
    app.present(frame?);
    Ok(())
}

/// The size of the terminal's cells in pixels, as the system reports the window's size, which
/// asks the terminal nothing; `None` where it reports no pixels.
fn cell_size() -> Option<CellSize> {
    let window = crossterm::terminal::window_size().ok()?;
    let cells = |pixels: u16, cells: u16| pixels.checked_div(cells).filter(|&cell| cell > 0);
    Some(CellSize {
        width: cells(window.width, window.columns)?,
        height: cells(window.height, window.rows)?,
    })
}

/// Signals from outside the terminal, which only a Unix terminal has.
#[cfg(unix)]
mod signals {
    use std::io;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::time::Duration;

    use crossterm::execute;
    use crossterm::terminal::{Clear, ClearType};
    use ratatui::Terminal;
    use ratatui::backend::CrosstermBackend;
    use review_ui::model::QuitKind;
    use signal_hook::consts::signal::{SIGCONT, SIGHUP, SIGINT, SIGTERM};
    use signal_hook::iterator::Signals;
    use signal_hook::low_level::signal_name;

    use super::{ENDING, FORCED, Output, QUIT, QUITTING, give_back, take_over};
    use crate::app::{App, Message, Signal};
    use crate::log::Log;

    /// How a forced exit found the app when it claimed the exit.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Claimed {
        /// Marks may still have waited to be saved.
        Quitting,
        /// Quitting had finished; only giving the terminal back and the log were left.
        Quit,
    }

    /// Claims the exit for a forced exit, and says how far the app had got; `None` when the
    /// normal way out claimed it first.
    fn claim_forced_exit() -> Option<Claimed> {
        let prior = ENDING
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |ending| {
                matches!(ending, QUITTING | QUIT).then_some(FORCED)
            })
            .ok()?;
        Some(if prior == QUIT {
            Claimed::Quit
        } else {
            Claimed::Quitting
        })
    }

    /// How long after a second signal the app exits, however far it got.
    const QUIT_DEADLINE: Duration = Duration::from_secs(3);

    /// How long a forced exit waits for the terminal to be given back and the log replayed
    /// before the app exits anyway.
    const EXIT_DEADLINE: Duration = Duration::from_millis(500);

    /// How many hang-ups, interrupts and terminations came, as far as they decide the exit.
    enum Ending {
        /// None came.
        No,
        /// One came, and asked the app to quit.
        Quitting,
        /// Two came; a third goes to the forced exit waiting on [`QUIT_DEADLINE`].
        Deadline(Sender<i32>),
    }

    /// Sends the signals the app acts on to the main loop from a thread of its own, for as
    /// long as the process lives.
    ///
    /// The first hang-up, interrupt or termination the thread sees asks the app to quit; the
    /// second exits [`QUIT_DEADLINE`] later unless the app exits first, and a third exits at
    /// once.
    /// Each counts as the thread sees it: the system merges a signal sent again before the
    /// thread took it in, and hands several waiting ones over in no particular order.
    /// The deadline holds from the second until the process exits, whatever it still does,
    /// giving the terminal back and replaying the log included.
    ///
    /// A stop is left to its default action, which stops the app as it is, so only its
    /// continuing comes here.
    pub fn watch(sender: Sender<Message>, log: Log) -> io::Result<()> {
        let mut signals = Signals::new([SIGHUP, SIGINT, SIGTERM, SIGCONT])?;
        std::thread::spawn(move || {
            let mut ending = Ending::No;
            for signal in signals.forever() {
                let name = signal_name(signal).unwrap_or("a signal");
                ending = match (signal, ending) {
                    (SIGCONT, ending) => {
                        // The main loop may have ended, and nothing is left to take the
                        // terminal again.
                        sender.send(Message::Signal(Signal::Continue)).ok();
                        ending
                    }
                    (_, Ending::No) => {
                        // A main loop that ended has quit already.
                        sender.send(Message::Signal(Signal::End(name))).ok();
                        Ending::Quitting
                    }
                    (_, Ending::Quitting) => {
                        log.write(&format!(
                            "{name} received; exiting in {} s at the latest",
                            QUIT_DEADLINE.as_secs()
                        ));
                        let (sooner, deadline) = mpsc::channel();
                        exit_later(signal, deadline, log.clone());
                        Ending::Deadline(sooner)
                    }
                    (_, Ending::Deadline(sooner)) => {
                        log.write(&format!("{name} received; exiting now"));
                        // The forced exit is under way already when it no longer waits.
                        sooner.send(signal).ok();
                        Ending::Deadline(sooner)
                    }
                };
            }
        });
        Ok(())
    }

    /// Exits with `signal`'s status [`QUIT_DEADLINE`] from now, or at once with the status of a
    /// signal that comes through `sooner`, unless the normal way out claimed the exit first.
    fn exit_later(signal: i32, sooner: Receiver<i32>, log: Log) {
        std::thread::spawn(move || {
            // The signal thread, which holds the sender, lives as long as the process.
            let signal = sooner.recv_timeout(QUIT_DEADLINE).unwrap_or(signal);
            let Some(claimed) = claim_forced_exit() else {
                return;
            };
            log.write(match claimed {
                Claimed::Quitting => {
                    "exiting before quitting finished; the marks still waiting are not saved"
                }
                Claimed::Quit => {
                    "exiting before the app finished exiting; quitting had finished, so no mark \
                     waited to be saved"
                }
            });
            exit_now(signal, &log);
        });
    }

    /// Gives the terminal back and replays the log on a thread of its own, then exits with
    /// `signal`'s status once they are done or [`EXIT_DEADLINE`] passed, whichever comes first.
    ///
    /// A terminal that stopped reading blocks every write to it, and the main loop may hold
    /// standard output while it waits; neither may keep the process from exiting.
    fn exit_now(signal: i32, log: &Log) -> ! {
        let (done, finished) = mpsc::channel();
        let log = log.clone();
        std::thread::spawn(move || {
            // A failure cannot be reported anywhere better than the exit itself.
            give_back().ok();
            log.replay();
            // Past the deadline nobody waits for this any more.
            done.send(()).ok();
        });
        // Either way the process exits now: the work is done, or it is stuck.
        finished.recv_timeout(EXIT_DEADLINE).ok();
        // `std::process::exit` would flush standard output, which can block as well.
        signal_hook::low_level::exit(128 + signal)
    }

    /// Does what `signal` asks of the app on `terminal`, while `drawing` says the terminal can
    /// still be drawn to: quits, which nobody may be there to see, or takes the terminal again
    /// after a stop.
    pub fn handle(
        signal: Signal,
        app: &mut App,
        terminal: &mut Terminal<CrosstermBackend<Output>>,
        drawing: bool,
        log: &Log,
    ) {
        match signal {
            Signal::End(name) => {
                log.write(&format!("{name} received; quitting"));
                app.update(|model| model.quit(QuitKind::Unattended));
            }
            // The shell may have reset the terminal's modes and drawn over the screen while the
            // app was stopped.
            Signal::Continue if drawing => {
                let taken = take_over(&mut Output)
                    .and_then(|taken| taken.then(|| redraw_whole(terminal)).transpose());
                if let Err(err) = taken {
                    log.write(&format!("cannot take the terminal again: {err}"));
                }
            }
            // A terminal that cannot be drawn to is not taken again.
            Signal::Continue => {}
        }
    }

    /// Has the next frame draw every cell, after the app was stopped: clears the screen and
    /// forgets what was drawn.
    ///
    /// A new [`Terminal`] forgets it; ratatui's own `clear` would ask the terminal where its
    /// cursor is, an answer the input thread reads first.
    fn redraw_whole(terminal: &mut Terminal<CrosstermBackend<Output>>) -> io::Result<()> {
        *terminal = Terminal::new(CrosstermBackend::new(Output))?;
        execute!(terminal.backend_mut(), Clear(ClearType::All))
    }
}

/// Panics, to check that the terminal comes back after a panic.
fn panic_on_purpose() -> ! {
    #[expect(
        clippy::panic,
        reason = "a panic on purpose, which the hidden check flag asks for"
    )]
    {
        panic!("a panic on purpose after the first frame");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a terminal that hung up, closed or stopped being a device counts as gone; one that
    /// cannot take a write just then is tried again, and any other failure is neither.
    #[cfg(unix)]
    #[test]
    fn only_a_terminal_that_went_away_is_gone() {
        use rustix::io::Errno;

        let os = |errno: Errno| io::Error::from_raw_os_error(errno.raw_os_error());
        for err in [
            io::Error::from(io::ErrorKind::BrokenPipe),
            os(Errno::IO),
            os(Errno::NXIO),
            os(Errno::BADF),
        ] {
            assert!(gone(&err), "{err}");
            assert!(!transient(&err), "{err}");
        }
        for err in [
            io::Error::from(io::ErrorKind::WouldBlock),
            io::Error::from(io::ErrorKind::Interrupted),
            os(Errno::AGAIN),
            os(Errno::INTR),
        ] {
            assert!(!gone(&err), "{err}");
            assert!(transient(&err), "{err}");
        }
        let full = os(Errno::NOSPC);
        assert!(!gone(&full) && !transient(&full), "{full}");
    }

    /// A write the terminal cannot take just then is tried again until it goes through, and
    /// one that keeps failing so gives up once the deadline passes.
    #[test]
    fn busy_writes_are_tried_again_for_a_while() {
        let mut tries = 0;
        let written = retried(|| {
            tries += 1;
            if tries < 3 {
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            } else {
                Ok(tries)
            }
        });
        assert_eq!(written.unwrap(), 3);

        let started = Instant::now();
        let busy = retried(|| Err::<(), _>(io::Error::from(io::ErrorKind::WouldBlock)));
        assert_eq!(busy.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert!(started.elapsed() >= BUSY_DEADLINE);

        let mut tries = 0;
        let hung_up = retried(|| {
            tries += 1;
            Err::<(), _>(io::Error::from(io::ErrorKind::BrokenPipe))
        });
        assert!(hung_up.is_err());
        assert_eq!(tries, 1, "a terminal that went away is not tried again");
    }

    /// A title from the review cannot carry control sequences to the terminal.
    #[test]
    fn titles_lose_control_characters() {
        assert_eq!(
            clean_title("#12 Fix\x07 it\x1b]0;evil\x1b\\"),
            r"#12 Fix it]0;evil\"
        );
        assert_eq!(clean_title("Review of x\u{9c}y"), "Review of xy");
    }

    /// The model's copies reach the terminal as OSC 52 sequences, to the clipboard or the
    /// primary selection.
    #[test]
    fn copies_go_out_as_osc_52() {
        let mut out = Vec::new();
        send(
            &mut out,
            vec![
                Outgoing::Copy("unit".to_owned()),
                Outgoing::CopyPrimary("x".to_owned()),
            ],
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("\x1b]52;c;dW5pdA=="), "{text:?}");
        assert!(text.contains("\x1b]52;p;eA=="), "{text:?}");
    }
}
