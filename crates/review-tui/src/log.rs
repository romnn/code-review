//! The developer's diagnostics, which must never be written over the screen: while the
//! terminal shows the review, they go to a log file and are kept to print on standard error
//! once the terminal is back.
//! Every app started appends to that one file, so each line there starts with its time and what
//! the app reviews.
//!
//! The log file is appended to on a thread of its own, the [`LogFile`], so a slow disk never
//! holds the main loop; only the code that runs after the main loop waits for it.
//!
//! Standard error may be the terminal that went away, so printing on it never panics, as
//! `eprintln!` would.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use review_ui::paint::overview::rfc3339;
use review_ui::worker::{self, Worker};

/// How long [`LogFile::flush`] waits for the log file's writes, so a stuck disk cannot hang
/// exit.
const FLUSH_DEADLINE: Duration = Duration::from_secs(1);

/// A message for the log file.
#[derive(Debug)]
struct Entry {
    /// When it was written, in seconds since the Unix epoch; a slow disk may take it later.
    at: u64,
    message: String,
}

/// The thread that appends a log's lines to the log file.
#[derive(Debug)]
pub struct LogFile {
    worker: Worker<Entry>,
    /// Why lines could not be appended, which the thread keeps apart from the lines the main
    /// loop holds.
    failed: Arc<Mutex<Vec<String>>>,
}

impl LogFile {
    /// Starts the thread that appends messages about `subject` to the file at `path`, creating it
    /// and its directory.
    #[must_use]
    pub fn start(path: PathBuf, subject: String) -> Self {
        let failed: Arc<Mutex<Vec<String>>> = Arc::default();
        let worker = Worker::start({
            let failed = Arc::clone(&failed);
            move |Entry { at, message }| {
                let start = format!("{} {subject}", rfc3339(at));
                // A message can have several lines, such as git's standard error.
                let lines: Vec<String> = message
                    .lines()
                    .map(|line| format!("{start}: {line}"))
                    .collect();
                if let Err(err) = append(&path, &lines) {
                    failed.lock().push(format!(
                        "cr: cannot write the log {}: {err}",
                        path.display()
                    ));
                }
            }
        });
        Self { worker, failed }
    }

    /// Waits until the lines written so far are in the file, for at most [`FLUSH_DEADLINE`].
    pub fn flush(&self) {
        self.worker.flush(FLUSH_DEADLINE);
    }
}

/// Where diagnostics go.
#[derive(Debug, Clone)]
pub struct Log {
    /// Hands lines to the log file's thread; `None` when no state directory is known.
    file: Option<worker::Sender<Entry>>,
    /// The lines kept to print once the terminal is restored, shared with the panic hook.
    held: Arc<Mutex<Vec<String>>>,
    /// Why the log file's thread could not append lines, printed with the held lines.
    failed: Arc<Mutex<Vec<String>>>,
    /// Whether lines go to standard error at once, as in QA mode, which draws off screen.
    direct: bool,
}

impl Log {
    /// A log that keeps lines for later and has `file` append them to the log file.
    #[must_use]
    pub fn held(file: Option<&LogFile>) -> Self {
        Self {
            file: file.map(|file| file.worker.sender()),
            held: Arc::default(),
            failed: file
                .map(|file| Arc::clone(&file.failed))
                .unwrap_or_default(),
            direct: false,
        }
    }

    /// A log that prints lines on standard error at once.
    #[must_use]
    pub fn direct() -> Self {
        Self {
            file: None,
            held: Arc::default(),
            failed: Arc::default(),
            direct: true,
        }
    }

    /// Records `message`.
    pub fn write(&self, message: &str) {
        let line = format!("cr: {message}");
        if self.direct {
            // Nowhere is left to say that standard error failed.
            writeln!(io::stderr(), "{line}").ok();
            return;
        }
        if let Some(file) = &self.file {
            file.send(Entry {
                at: now(),
                message: message.to_owned(),
            });
        }
        self.held.lock().push(line);
    }

    /// Prints the lines kept so far on standard error, once, and why any could not be
    /// appended to the log file.
    ///
    /// It stops at the first line standard error refuses; the log file has them all.
    pub fn replay(&self) {
        // Taken out first, so no lock is held while standard error blocks.
        let held = std::mem::take(&mut *self.held.lock());
        let failed = std::mem::take(&mut *self.failed.lock());
        let mut stderr = io::stderr().lock();
        for line in held.into_iter().chain(failed) {
            if writeln!(stderr, "{line}").is_err() {
                break;
            }
        }
    }
}

/// Returns the current time in seconds since the Unix epoch.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// Appends `lines` to the file at `path`, creating it and its directory, in one write, so that
/// they stay together when another app appends too.
fn append(path: &Path, lines: &[String]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all((lines.join("\n") + "\n").as_bytes())
}

/// The log file under the state directory: `$XDG_STATE_HOME/code-review/review-tui.log`, or
/// under `~/.local/state` without it.
#[must_use]
pub fn path(xdg_state_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    let base = match xdg_state_home.filter(|dir| dir.is_absolute()) {
        Some(dir) => dir.to_path_buf(),
        None => home?.join(".local").join("state"),
    };
    Some(base.join("code-review").join("review-tui.log"))
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    /// Held messages reach the file in order once flushed, each line with its time and what it is
    /// about, and are printed only once, without either.
    #[test]
    fn held_lines_reach_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state/review-tui.log");
        let log_file = LogFile::start(file.clone(), "/code/app".to_owned());
        let log = Log::held(Some(&log_file));
        let before = rfc3339(now());
        log.write("first");
        log.write(indoc! {"
            second
            its cause"});
        let after = rfc3339(now());
        // However long the writes take: `flush` gives up early only so a stuck disk cannot
        // hang exit.
        log_file.worker.flush(Duration::MAX);
        let text = std::fs::read_to_string(&file).unwrap();
        let (times, lines): (Vec<_>, Vec<_>) = text
            .lines()
            .map(|line| line.split_once(' ').unwrap())
            .unzip();
        assert_eq!(
            lines,
            [
                "/code/app: first",
                "/code/app: second",
                "/code/app: its cause"
            ]
        );
        assert!(
            times
                .iter()
                .all(|time| (before.as_str()..=after.as_str()).contains(time)),
            "{times:?}"
        );
        assert_eq!(
            *log.held.lock(),
            [
                "cr: first",
                indoc! {"
                    cr: second
                    its cause"}
            ]
        );
        log.replay();
        assert!(log.held.lock().is_empty());
    }

    /// The state directory comes from `XDG_STATE_HOME` when it is absolute, else from home.
    #[test]
    fn the_log_lives_in_the_state_directory() {
        // The temporary directory is absolute on every platform, which `/state` is not on
        // Windows.
        let root = std::env::temp_dir();
        let (state, home) = (root.join("state"), root.join("home"));
        assert_eq!(
            path(Some(&state), Some(&home)),
            Some(state.join("code-review").join("review-tui.log"))
        );
        assert_eq!(
            path(Some(Path::new("relative")), Some(&home)),
            Some(
                home.join(".local")
                    .join("state")
                    .join("code-review")
                    .join("review-tui.log")
            )
        );
        assert_eq!(path(None, None), None);
    }
}
