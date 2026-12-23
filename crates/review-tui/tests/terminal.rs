//! review-tui on a pseudo-terminal, as a terminal runs it: what it writes to the terminal, and
//! how it ends.
#![cfg(target_os = "linux")]

use std::fs::File;
use std::io::{PipeReader, PipeWriter, Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use color_eyre::eyre::{self, OptionExt as _};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout};
use nix::sys::signal::Signal;
use nix::sys::termios::{LocalFlags, tcgetattr};
use parking_lot::Mutex;
use review_core::demo::DemoPaths;
use review_core::{Counts, Repo, Review, ReviewTarget};

/// How long the app gets for what a test waits on, however loaded the machine.
const DEADLINE: Duration = Duration::from_secs(60);

/// Git's global configuration for the tests' git commands and the app's, in place of the
/// user's: the workspace's `tests/gitconfig`.
const GIT_CONFIG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/gitconfig");

/// What a terminal that speaks the kitty keyboard protocol answers its query with: its flags.
const FLAGS_ANSWER: &[u8] = b"\x1b[?0u";

/// The query of the kitty keyboard protocol's flags.
const FLAGS_QUERY: &[u8] = b"\x1b[?u";

/// The protocol's push of the disambiguation flag, and its pop.
const PUSH: &[u8] = b"\x1b[>1u";
const POP: &[u8] = b"\x1b[<1u";

/// What a terminal is asked when an app wants to know what it can show, each of which would
/// wait for an answer the input thread reads: the kitty keyboard flags, device attributes,
/// the terminal's version, its cell and window sizes, its background, its graphics, and the
/// kitty graphics protocol's query.
const QUERIES: &[&[u8]] = &[
    FLAGS_QUERY,
    b"\x1b[c",
    b"\x1b[0c",
    b"\x1b[>c",
    b"\x1b[>q",
    b"\x1b[14t",
    b"\x1b[16t",
    b"\x1b[18t",
    b"\x1b]11;?",
    b"\x1b[?1;1;0S",
    b"\x1b[?2;1;0S",
    b"_Ga=q",
    b",a=q",
];

/// The start of a kitty graphics transmission with a virtual placement, as it reaches the
/// terminal, and the same inside tmux's passthrough.
const TRANSMIT: &[u8] = b"\x1b_Gq=2,i=";
const TMUX_TRANSMIT: &[u8] = b"\x1bPtmux;\x1b\x1b_Gq=2,i=";

/// The command that drops an image's data.
const DROP: &[u8] = b"_Ga=d,d=I,i=";

/// The start of an iTerm2 inline image, as WezTerm shows it.
const INLINE: &[u8] = b"\x1b]1337;File=inline=1;";

/// The app on a pseudo-terminal of 160×50 cells of 10×20 pixels, its controlling terminal, as
/// a shell runs it.
struct Session {
    app: Child,
    /// The terminal's side of the pseudo-terminal, which types what a test sends; `None` once
    /// the terminal went away.
    terminal: Option<File>,
    /// Everything the app wrote so far.
    written: Arc<Mutex<Vec<u8>>>,
    /// Says when the app's side of the terminal closed, so all it wrote is in `written`.
    closed: Receiver<()>,
    /// Has the thread that reads what the app wrote close its copy of the terminal's side.
    hung_up: Arc<AtomicBool>,
}

/// Where the app writes in place of the terminal.
#[derive(Default)]
struct Outputs {
    stdout: Option<Stdio>,
    stderr: Option<Stdio>,
}

/// How the app ended, with everything it wrote.
struct Ended {
    status: ExitStatus,
    written: Vec<u8>,
}

impl Session {
    /// Starts the app with `args` in `cwd`, with its data, settings and log under `dir`, none
    /// of the user's git configuration, and the variables `env` on top.
    fn start(dir: &Path, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> eyre::Result<Self> {
        Self::start_with(dir, cwd, args, env, Outputs::default())
    }

    /// [`Session::start`] with standard output or error going where `outputs` says.
    fn start_with(
        dir: &Path,
        cwd: &Path,
        args: &[&str],
        env: &[(&str, &str)],
        outputs: Outputs,
    ) -> eyre::Result<Self> {
        // Make the pseudo-terminal the app's controlling terminal before running it.
        let mut command = Command::new("setsid");
        command.arg("--ctty");
        Self::start_in(command, dir, cwd, args, env, outputs)
    }

    fn start_in(
        mut command: Command,
        dir: &Path,
        cwd: &Path,
        args: &[&str],
        env: &[(&str, &str)],
        outputs: Outputs,
    ) -> eyre::Result<Self> {
        let size = nix::pty::Winsize {
            ws_row: 50,
            ws_col: 160,
            ws_xpixel: 1600,
            ws_ypixel: 1000,
        };
        let pty = nix::pty::openpty(&size, None)?;
        // `openpty` leaves the terminal's side to be inherited, which would keep it open in the
        // app after a hang-up; its copy closes on exec.
        let terminal = File::from(pty.master).try_clone()?;
        let app_side = File::from(pty.slave);
        command
            .arg(env!("CARGO_BIN_EXE_review-tui"))
            .args(args)
            .current_dir(cwd);
        let app = isolate(&mut command, dir)
            .env("TERM", "xterm-256color")
            // Not inside the tmux the tests may run in, unless a test says so.
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("TERM_PROGRAM")
            .envs(env.iter().copied())
            .stdin(app_side.try_clone()?)
            .stdout(match outputs.stdout {
                Some(stdout) => stdout,
                None => app_side.try_clone()?.into(),
            })
            .stderr(outputs.stderr.unwrap_or_else(|| app_side.into()))
            .spawn()?;
        let written: Arc<Mutex<Vec<u8>>> = Arc::default();
        let (close, closed) = mpsc::channel();
        let hung_up = Arc::new(AtomicBool::new(false));
        let mut reader = terminal.try_clone()?;
        std::thread::spawn({
            let written = Arc::clone(&written);
            let hung_up = Arc::clone(&hung_up);
            move || {
                let mut chunk = [0; 4096];
                // A blocked read would keep this copy of the terminal's side open after a
                // hang-up, so the thread waits for output only briefly at a time.
                while !hung_up.load(Ordering::SeqCst) {
                    let mut fds = [PollFd::new(reader.as_fd(), PollFlags::POLLIN)];
                    match nix::poll::poll(&mut fds, PollTimeout::from(50_u8)) {
                        Ok(0) | Err(Errno::EINTR) => continue,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                    // Reading fails once the app is gone, and with it every copy of its side.
                    let Ok(read @ 1..) = reader.read(&mut chunk) else {
                        break;
                    };
                    written
                        .lock()
                        .extend_from_slice(chunk.get(..read).unwrap_or_default());
                }
                // Nobody may wait for this any more.
                close.send(()).ok();
            }
        });
        Ok(Self {
            app,
            terminal: Some(terminal),
            written,
            closed,
            hung_up,
        })
    }

    /// Waits until the app wrote `text`.
    fn wait_for(&self, text: &str) {
        self.wait_for_output(text, |written| contains(written, text.as_bytes()));
    }

    /// Waits until the app ended a synchronized frame containing `text`.
    fn wait_for_frame_with(&self, text: &str) {
        let label = text.as_bytes();
        self.wait_for_output(text, |written| {
            written
                .windows(label.len())
                .position(|window| window == label)
                .and_then(|at| written.get(at + label.len()..))
                .is_some_and(|after| contains(after, b"\x1b[?2026l"))
        });
    }

    fn wait_for_output(&self, text: &str, ready: impl Fn(&[u8]) -> bool) {
        let deadline = Instant::now() + DEADLINE;
        while !ready(&self.written.lock()) {
            assert!(Instant::now() < deadline, "the app never wrote {text:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Sends `bytes` to the app, as the terminal does what is typed and its answers.
    fn send(&mut self, bytes: &[u8]) -> eyre::Result<()> {
        let terminal = self
            .terminal
            .as_mut()
            .ok_or_eyre("the terminal went away")?;
        Ok(terminal.write_all(bytes)?)
    }

    /// Closes every copy of the terminal's side, as when a terminal goes away: the app's side
    /// hangs up.
    fn hang_up(&mut self) {
        self.terminal = None;
        self.hung_up.store(true, Ordering::SeqCst);
    }

    /// Sends `signal` to the app, as another process does.
    fn signal(&self, signal: Signal) -> eyre::Result<()> {
        let pid = nix::unistd::Pid::from_raw(i32::try_from(self.app.id())?);
        Ok(nix::sys::signal::kill(pid, signal)?)
    }

    /// Whether the terminal's line discipline is in raw mode, as the app leaves it while it
    /// runs.
    fn raw(&self) -> eyre::Result<bool> {
        let terminal = self
            .terminal
            .as_ref()
            .ok_or_eyre("the terminal went away")?;
        let modes = tcgetattr(terminal)?;
        Ok(!modes
            .local_flags
            .contains(LocalFlags::ICANON | LocalFlags::ECHO))
    }

    /// Waits for the app to end.
    fn end(&mut self) -> eyre::Result<Ended> {
        let deadline = Instant::now() + DEADLINE;
        let status = loop {
            if let Some(status) = self.app.try_wait()? {
                break status;
            }
            assert!(Instant::now() < deadline, "the app never ended");
            std::thread::sleep(Duration::from_millis(10));
        };
        self.closed.recv_timeout(DEADLINE)?;
        Ok(Ended {
            status,
            written: std::mem::take(&mut *self.written.lock()),
        })
    }
}

impl Drop for Session {
    /// Ends an app a failed test left running.
    fn drop(&mut self) {
        if matches!(self.app.try_wait(), Ok(None)) {
            self.app.kill().ok();
            self.app.wait().ok();
        }
    }
}

/// Gives `command` the app's environment: its data, settings and log under `dir`, and none of
/// the user's git configuration.
fn isolate<'command>(command: &'command mut Command, dir: &Path) -> &'command mut Command {
    command
        .env("CODE_REVIEW_CONFIG", dir.join("config.toml"))
        .env("CODE_REVIEW_DEMO_DIR", dir.join("demo"))
        .env("CR_DATA_DIR", dir.join("data"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("GIT_CONFIG_GLOBAL", GIT_CONFIG)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", dir)
}

/// Whether `haystack` holds `needle`.
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// How often `haystack` holds `needle`.
fn count(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .filter(|window| *window == needle)
        .count()
}

/// Runs git in `repo` with `args`, as its own user, with the configuration [`GIT_CONFIG`]
/// says.
fn git(repo: &Path, args: &[&str]) -> eyre::Result<()> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", GIT_CONFIG)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()?;
    assert!(output.status.success(), "git {args:?}: {output:?}");
    Ok(())
}

/// A terminal that answers a question about the keyboard only in part, with its flags but
/// without its device attributes, still has `q` quit at once: the app asks the terminal
/// nothing and waits for no answer, pushing the keyboard protocol's flags as it takes the
/// terminal over and popping them as it gives it back.
#[test]
fn q_quits_whatever_the_terminal_answers() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut session = Session::start(dir.path(), dir.path(), &["--demo"], &[])?;
    session.wait_for("quit");
    session.send(FLAGS_ANSWER)?;
    session.send(b"q")?;
    let Ended { status, written } = session.end()?;
    assert!(status.success(), "{status}");
    assert!(
        !contains(&written, FLAGS_QUERY),
        "the app asked about the keyboard"
    );
    assert_eq!(count(&written, PUSH), 1, "the flags are pushed once");
    assert_eq!(count(&written, POP), 1, "and popped once");
    Ok(())
}

/// A review that cannot be opened shows why, and once the reviewer quits, the app gives the
/// terminal back and ends in failure.
#[test]
fn a_review_that_cannot_be_opened_ends_in_failure() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    // The directory is no repository.
    let mut session = Session::start(dir.path(), dir.path(), &[], &[])?;
    session.wait_for("Couldn't open this review");
    session.send(b"q")?;
    let Ended { status, written } = session.end()?;
    assert!(!status.success(), "{status}");
    assert!(
        contains(&written, b"\x1b[?1049l"),
        "the alternate screen is left"
    );
    Ok(())
}

/// Quitting while the review still opens, here while git is busy in a checkout with nothing
/// recorded yet to show meanwhile, ends the app at once, and successfully: the reviewer left,
/// and nothing failed.
#[test]
fn quitting_while_the_review_opens_succeeds() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo)?;
    git(&repo, &["init", "--quiet", "--initial-branch=main"])?;
    std::fs::write(repo.join("a.rs"), "fn a() {}\n")?;
    git(&repo, &["add", "--all"])?;
    git(&repo, &["commit", "--quiet", "-m", "base"])?;
    std::fs::write(repo.join(".git/index.lock"), "")?;
    let mut session = Session::start(dir.path(), &repo, &[], &[])?;
    session.wait_for("quit");
    session.send(b"q")?;
    let Ended { status, .. } = session.end()?;
    assert!(status.success(), "{status}");
    Ok(())
}

/// The Linux console, whose older kernels print what follows `>` or `<` in a sequence they do
/// not know, is asked for no keyboard protocol.
#[test]
fn the_linux_console_gets_no_keyboard_protocol() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut session = Session::start(dir.path(), dir.path(), &["--demo"], &[("TERM", "linux")])?;
    session.wait_for("quit");
    session.send(b"q")?;
    let Ended { status, written } = session.end()?;
    assert!(status.success(), "{status}");
    assert!(!contains(&written, PUSH), "the flags are pushed");
    assert!(!contains(&written, POP), "the flags are popped");
    Ok(())
}

/// No fetch can prompt on the terminal, whatever command runs ssh: here a shell wrapper, `exec`
/// before a script that asks on `/dev/tty` as ssh asks for a passphrase, for the fetch that
/// deepens a shallow clone. The script runs, cannot open the terminal, and the review shows
/// why it could not be opened.
#[test]
fn no_fetch_prompts_on_the_terminal() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir()?;
    let origin = dir.path().join("origin");
    std::fs::create_dir(&origin)?;
    git(&origin, &["init", "--quiet", "--initial-branch=main"])?;
    std::fs::write(origin.join("a.rs"), "fn a() {}\n")?;
    git(&origin, &["add", "--all"])?;
    git(&origin, &["commit", "--quiet", "-m", "base"])?;
    git(&origin, &["checkout", "--quiet", "-b", "feature"])?;
    std::fs::write(origin.join("a.rs"), "fn a() { 1 }\n")?;
    git(&origin, &["commit", "--quiet", "--all", "-m", "feature"])?;
    git(&origin, &["checkout", "--quiet", "main"])?;
    std::fs::write(origin.join("b.rs"), "fn b() {}\n")?;
    git(&origin, &["add", "--all"])?;
    git(&origin, &["commit", "--quiet", "-m", "main"])?;
    // Each branch without its parent, so the range has no merge base until a fetch deepens it.
    let url = format!("file://{}", origin.display());
    git(
        dir.path(),
        &[
            "clone",
            "--quiet",
            "--depth=1",
            "--no-single-branch",
            &url,
            "clone",
        ],
    )?;
    let clone = dir.path().join("clone");
    git(
        &clone,
        &[
            "remote",
            "set-url",
            "origin",
            "ssh://example.invalid/origin",
        ],
    )?;
    let asked = dir.path().join("asked");
    let ssh = dir.path().join("ssh");
    let script = indoc::formatdoc! {"
        #!/bin/sh
        if {{ printf 'Enter passphrase: ' >/dev/tty; }} 2>/dev/null; then
            echo prompted >'{asked}'
            read -r answer </dev/tty
        else
            echo 'no terminal' >'{asked}'
        fi
        exit 1
    ", asked = asked.display()};
    std::fs::write(&ssh, script)?;
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755))?;
    let command = format!("exec '{}'", ssh.display());

    let mut session = Session::start(
        dir.path(),
        &clone,
        &["origin/main..origin/feature"],
        &[("GIT_SSH_COMMAND", &command), ("GIT_SSH_VARIANT", "ssh")],
    )?;
    session.wait_for("Couldn't open this review");
    session.send(b"q")?;
    let Ended { status, written } = session.end()?;
    assert!(!status.success(), "{status}");
    assert_eq!(std::fs::read_to_string(&asked)?, "no terminal\n");
    assert!(!contains(&written, b"passphrase"), "the script prompted");
    Ok(())
}

/// A repository under `dir` whose `feature` branch changes one PNG, `a.png`, which the review
/// of `main..feature` shows first.
fn image_repo(dir: &Path) -> eyre::Result<std::path::PathBuf> {
    let repo = dir.join("repo");
    std::fs::create_dir(&repo)?;
    git(&repo, &["init", "--quiet", "--initial-branch=main"])?;
    let mut image = image::RgbaImage::from_pixel(64, 48, image::Rgba([20, 40, 60, 255]));
    image.save(repo.join("a.png"))?;
    git(&repo, &["add", "--all"])?;
    git(&repo, &["commit", "--quiet", "-m", "base"])?;
    git(&repo, &["checkout", "--quiet", "-b", "feature"])?;
    image.put_pixel(3, 4, image::Rgba([200, 40, 60, 255]));
    image.save(repo.join("a.png"))?;
    git(&repo, &["commit", "--quiet", "--all", "-m", "feature"])?;
    Ok(repo)
}

/// Whether `written` holds any question a terminal answers.
fn asks(written: &[u8]) -> Option<String> {
    QUERIES
        .iter()
        .find(|query| contains(written, query))
        .map(|query| String::from_utf8_lossy(query).into_owned())
}

/// Asserts that `b64` fits within the 128 KiB base64 budget and decodes to a non-empty indexed
/// PNG.
fn assert_indexed_png(b64: &str) -> eyre::Result<()> {
    assert!(b64.len() <= 128 * 1024, "preview exceeded 128 KiB base64");
    let bytes = base64_simd::STANDARD.decode_to_vec(b64)?;
    let reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info()?;
    assert_eq!(reader.info().color_type, png::ColorType::Indexed);
    assert!(reader.info().width > 0 && reader.info().height > 0);
    Ok(())
}

/// Extracts every kitty PNG transmission from `written`, unwrapping tmux passthrough when
/// `tmux`, and asserts each chunk is at most 4096 base64 bytes and each image decodes as an
/// indexed PNG within the 128 KiB base64 budget.
fn check_kitty_pngs(written: &[u8], expected: usize, tmux: bool) -> eyre::Result<()> {
    let text = String::from_utf8_lossy(written);
    let prefix = if tmux {
        "\x1bPtmux;\x1b\x1b_G"
    } else {
        "\x1b_G"
    };
    let terminator = if tmux { "\x1b\x1b\\\x1b\\" } else { "\x1b\\" };
    let mut current: Option<String> = None;
    let mut decoded_count = 0;
    let mut rest = text.as_ref();
    while let Some((_, after_prefix)) = rest.split_once(prefix) {
        let (body, after) = after_prefix
            .split_once(terminator)
            .ok_or_eyre("kitty chunk ends with ST")?;
        rest = after;
        // Skip delete commands (`a=d`), which have no payload.
        let Some((params, payload)) = body.split_once(';') else {
            continue;
        };
        assert!(payload.len() <= 4096, "chunk exceeded 4096 base64 bytes");
        if params.contains("i=") {
            assert!(params.contains("f=100"), "expected PNG format: {params}");
            assert!(params.contains("a=T") && params.contains("U=1"), "{params}");
            assert!(current.is_none(), "previous transmission never closed");
            current = Some(payload.to_owned());
        } else if let Some(acc) = &mut current {
            acc.push_str(payload);
        }
        if params.contains("m=0") {
            let b64 = current.take().ok_or_eyre("closing chunk without start")?;
            assert_indexed_png(&b64)?;
            decoded_count += 1;
        }
    }
    assert!(current.is_none(), "unterminated chunked transmission");
    assert_eq!(decoded_count, expected);
    Ok(())
}

/// Extracts every iTerm2 inline image from `written` and asserts each states its size in cells
/// and decodes as an indexed PNG within the 128 KiB base64 budget.
fn check_iterm2_pngs(written: &[u8], expected: usize) -> eyre::Result<()> {
    let text = String::from_utf8_lossy(written);
    let mut decoded_count = 0;
    let mut rest = text.as_ref();
    while let Some((_, after_prefix)) = rest.split_once("\x1b]1337;File=inline=1;") {
        let (body, after) = after_prefix
            .split_once('\x07')
            .ok_or_eyre("OSC 1337 ends with BEL")?;
        rest = after;
        let (params, b64) = body
            .split_once(':')
            .ok_or_eyre("OSC 1337 payload separator")?;
        assert!(!params.contains("px"), "expected cell dimensions: {params}");
        assert_indexed_png(b64)?;
        decoded_count += 1;
    }
    assert_eq!(decoded_count, expected);
    Ok(())
}

/// In a terminal that names itself as one that shows images, a changed image's versions go to
/// the terminal without a question asked of it, `q` still quits at once with nothing answered,
/// and the terminal is told to drop the images as the app quits.
#[test]
fn images_show_without_asking_the_terminal() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = image_repo(dir.path())?;
    let mut session = Session::start(
        dir.path(),
        &repo,
        &["main..feature"],
        &[("TERM", "xterm-ghostty")],
    )?;
    session.wait_for("pixels changed");
    session.wait_for(std::str::from_utf8(TRANSMIT)?);
    session.send(b"q")?;
    let Ended { status, written } = session.end()?;
    assert!(status.success(), "{status}");
    assert_eq!(asks(&written), None, "the app asked the terminal");
    assert_eq!(count(&written, TRANSMIT), 2, "both versions go out once");
    assert_eq!(count(&written, b"f=32"), 0, "no raw RGBA goes out");
    check_kitty_pngs(&written, 2, false)?;
    assert_eq!(count(&written, DROP), 2, "and both are dropped");
    Ok(())
}

/// WezTerm, known by `TERM_PROGRAM` under the usual `TERM`, gets both versions as iTerm2
/// inline images without a question asked of it, and never a kitty image or a drop, since an
/// inline image goes with the cells drawn over it.
#[test]
fn wezterm_gets_inline_images_without_asking() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = image_repo(dir.path())?;
    let mut session = Session::start(
        dir.path(),
        &repo,
        &["main..feature"],
        &[("TERM", "xterm-256color"), ("TERM_PROGRAM", "WezTerm")],
    )?;
    session.wait_for("pixels changed");
    let deadline = Instant::now() + DEADLINE;
    while count(&session.written.lock(), INLINE) < 2 {
        assert!(Instant::now() < deadline, "both versions never went out");
        std::thread::sleep(Duration::from_millis(10));
    }
    session.send(b"q")?;
    let Ended { status, written } = session.end()?;
    assert!(status.success(), "{status}");
    assert_eq!(asks(&written), None, "the app asked the terminal");
    assert_eq!(count(&written, INLINE), 2, "both versions go out once");
    check_iterm2_pngs(&written, 2)?;
    assert_eq!(count(&written, TRANSMIT), 0);
    assert_eq!(count(&written, DROP), 0);
    Ok(())
}

/// A `tmux` under `dir` that logs how it was called in `called`, answers with the file it
/// returns, which a test writes as a client would answer, and logs each answer it gave in
/// `answered`; the `PATH` that finds it first.
fn tmux_stub(dir: &Path) -> eyre::Result<(std::path::PathBuf, String)> {
    use std::os::unix::fs::PermissionsExt as _;

    let bin = dir.join("bin");
    std::fs::create_dir(&bin)?;
    let answer = dir.join("answer");
    let script = indoc::formatdoc! {r#"
        #!/bin/sh
        printf '%s\n' "$*" >>'{called}'
        answer=$(cat '{answer}')
        printf '%s\n' "$answer"
        printf '%s\n' "$answer" >>'{answered}'
    "#,
        called = dir.join("called").display(),
        answer = answer.display(),
        answered = dir.join("answered").display(),
    };
    let tmux = bin.join("tmux");
    std::fs::write(&tmux, script)?;
    std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755))?;
    Ok((
        answer,
        format!("{}:{}", bin.display(), std::env::var("PATH")?),
    ))
}

/// What tmux answers for the one client `pid`, in the terminal `name` with 24-bit color and
/// kitty graphics, with passthrough as `passthrough` says.
fn client(pid: u32, name: &str, passthrough: &str) -> String {
    format!("1\t{pid}\t{name}\t{name}\tRGB,kittygraphics\t{passthrough}\n")
}

/// The app inside tmux, in `repo`, with tmux's answers from `path`'s stub.
fn in_tmux(dir: &Path, repo: &Path, path: &str) -> eyre::Result<Session> {
    Session::start(
        dir,
        repo,
        &["main..feature"],
        &[
            ("PATH", path),
            ("TERM", "tmux-256color"),
            ("TMUX", "/nonexistent/tmux,1,0"),
            ("TMUX_PANE", "%7"),
        ],
    )
}

/// How often the tmux stub in `dir` was called.
fn readings(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("called")).map_or(0, |called| called.lines().count())
}

/// Every call of tmux is the one reading of the pane and its client.
fn only_read(dir: &Path) -> eyre::Result<()> {
    let called = std::fs::read_to_string(dir.join("called"))?;
    let reading = "display-message -p -t %7 #{session_attached}\t#{client_pid}\t\
                   #{client_termname}\t#{client_termtype}\t#{client_termfeatures}\t\
                   #{allow-passthrough}";
    assert!(called.lines().count() > 0, "tmux was never read");
    for line in called.lines() {
        assert_eq!(line, reading, "tmux was called for more than a reading");
    }
    Ok(())
}

/// Inside tmux, the app only reads what tmux says about its pane and client, and shows images
/// through tmux's passthrough only when the client is a terminal that shows them and
/// passthrough is already on; never does it change a setting of tmux's.
///
/// Passthrough turned off retires the images shown: tmux answers the second reading with
/// passthrough off, the app takes the answer in, draws the change as binary again, and sends
/// no image after.
#[test]
fn tmux_is_only_read() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = image_repo(dir.path())?;
    let (answer, path) = tmux_stub(dir.path())?;
    std::fs::write(&answer, client(100, "xterm-ghostty", "on"))?;
    let mut session = in_tmux(dir.path(), &repo, &path)?;
    let written = |session: &Session, what: &[u8]| count(&session.written.lock(), what);
    // Both versions of the image show.
    let deadline = Instant::now() + DEADLINE;
    while written(&session, TMUX_TRANSMIT) < 2 {
        assert!(Instant::now() < deadline, "the images never showed");
        std::thread::sleep(Duration::from_millis(10));
    }

    let binary: &[u8] = b"binary content changed";
    let (sent, shown_binary) = (written(&session, TMUX_TRANSMIT), written(&session, binary));
    // Focus has tmux read again, now with passthrough off.
    std::fs::write(&answer, client(100, "xterm-ghostty", "off"))?;
    session.send(b"\x1b[I")?;
    while written(&session, binary) == shown_binary {
        assert!(
            Instant::now() < deadline,
            "the images never gave way with passthrough off"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    session.send(b"q")?;
    let Ended { status, written } = session.end()?;
    assert!(status.success(), "{status}");
    assert_eq!(asks(&written), None, "the app asked the terminal");
    only_read(dir.path())?;
    // The app took in both answers: one it could not read, as when tmux is too slow, it says
    // it could not as it quits.
    assert!(
        !contains(&written, b"tmux could not say"),
        "the app could not read tmux"
    );
    // tmux answered twice, the second time with passthrough off.
    let answered = std::fs::read_to_string(dir.path().join("answered"))?;
    assert_eq!(
        answered,
        client(100, "xterm-ghostty", "on") + &client(100, "xterm-ghostty", "off")
    );
    assert_eq!(
        count(&written, TMUX_TRANSMIT),
        sent,
        "an image went out with passthrough off"
    );
    // Every transmission is the one inside the passthrough, carrying an indexed PNG.
    assert_eq!(
        count(&written, TRANSMIT),
        count(&written, TMUX_TRANSMIT),
        "an image went out unwrapped"
    );
    assert_eq!(count(&written, b"f=32"), 0, "no raw RGBA goes out");
    check_kitty_pngs(&written, sent, true)?;
    Ok(())
}

/// Another client attaching to the pane, as after a detach, gets the images sent again once
/// the app regains focus, since its terminal never had them; a client whose terminal shows no
/// images gets none. Between, tmux is never read: no reading repeats on its own.
#[test]
fn another_tmux_client_gets_the_images_afresh() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = image_repo(dir.path())?;
    let (answer, path) = tmux_stub(dir.path())?;
    std::fs::write(&answer, client(100, "xterm-ghostty", "on"))?;
    let mut session = in_tmux(dir.path(), &repo, &path)?;
    let sent = |session: &Session| count(&session.written.lock(), TMUX_TRANSMIT);
    let readings = || readings(dir.path());
    let deadline = Instant::now() + DEADLINE;
    while sent(&session) < 2 {
        assert!(
            Instant::now() < deadline,
            "the first client never got both images"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        contains(&session.written.lock(), b"\x1b[?1004h"),
        "the app never asked for focus reports"
    );

    // Another Ghostty attaches, which no reading notices until focus comes back.
    std::fs::write(&answer, client(200, "xterm-ghostty", "on"))?;
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(readings(), 1, "tmux was read without a reason");
    assert_eq!(sent(&session), 2);
    session.send(b"\x1b[I")?;
    while sent(&session) < 4 {
        assert!(
            Instant::now() < deadline,
            "the new client never got the images"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // A terminal without images attaches: nothing more goes out.
    std::fs::write(&answer, client(300, "alacritty", "on"))?;
    session.send(b"\x1b[I")?;
    while readings() < 3 {
        assert!(Instant::now() < deadline, "focus never read tmux again");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(500));
    session.send(b"q")?;
    let Ended { status, written } = session.end()?;
    assert!(status.success(), "{status}");
    assert_eq!(count(&written, TMUX_TRANSMIT), 4);
    assert_eq!(asks(&written), None, "the app asked the terminal");
    only_read(dir.path())
}

/// The lock file of the demo's review under `dir`, which every save of a mark takes.
fn review_lock(dir: &Path) -> eyre::Result<PathBuf> {
    let review = std::fs::read_dir(dir.join("demo/data/reviews"))?
        .next()
        .ok_or_eyre("the demo has no review")??;
    Ok(review.path().join("review.lock"))
}

/// The counts the demo's review under `dir` records for `path`, read through the engine.
fn recorded_counts(dir: &Path, path: &str) -> eyre::Result<Counts> {
    let demo = DemoPaths::under(&dir.join("demo"));
    let target = ReviewTarget::Range {
        base: "main".to_owned(),
        head: "feature".to_owned(),
    };
    let review = Review::open(&demo.data, Repo::discover(&demo.repo)?, target)?;
    let history = review.history()?;
    let file = history
        .current_view()?
        .status()
        .files
        .into_iter()
        .find(|file| file.path == path)
        .ok_or_eyre("the review has no such file")?;
    Ok(file.counts)
}

/// The demo's review under `dir` with an approval waiting to be saved: the demo opens on
/// .github/workflows/ci.yaml, whose four hunks Space approves, while the returned file holds
/// the review's lock, as another process would, until it is dropped; the app writes where
/// `outputs` says.
fn approval_waiting(dir: &Path, outputs: Outputs) -> eyre::Result<(Session, File)> {
    let mut session = Session::start_with(dir, dir, &["--demo"], &[], outputs)?;
    session.wait_for("20/302");
    let lock = File::open(review_lock(dir)?)?;
    lock.lock()?;
    session.send(b" ")?;
    session.wait_for("units).");
    Ok((session, lock))
}

/// Waits until the app's log under `dir` holds a line that `wanted` accepts, and returns the
/// log.
fn wait_for_log(dir: &Path, wanted: impl Fn(&str) -> bool) -> eyre::Result<String> {
    let log = dir.join("state/code-review/review-tui.log");
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Ok(text) = std::fs::read_to_string(&log)
            && text.lines().any(&wanted)
        {
            return Ok(text);
        }
        assert!(Instant::now() < deadline, "the log never said it");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The terminal going away, as when its tmux server is killed, ends the app as a quit does: an
/// approval still waiting for the review's lock is saved first, and the app exits successfully,
/// neither aborting nor killed by a signal.
#[test]
fn a_terminal_that_goes_away_ends_the_app_as_a_quit_does() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut session, lock) = approval_waiting(dir.path(), Outputs::default())?;
    session.hang_up();

    // The app notices that its terminal is gone, and waits for the approval.
    wait_for_log(dir.path(), |line| {
        line.contains("quitting") || line.contains("cannot be drawn to")
    })?;
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        session.app.try_wait()?.is_none(),
        "the app ended before the approval was saved"
    );
    lock.unlock()?;
    let Ended { status, .. } = session.end()?;
    assert_eq!(status.code(), Some(0), "{status}");

    // The review records the four hunks approved.
    let counts = recorded_counts(dir.path(), ".github/workflows/ci.yaml")?;
    assert_eq!((counts.approved(), counts.units), (4, 4), "{counts:?}");
    Ok(())
}

/// Closing a detached terminal wakes the idle app even when there is no SIGHUP.
#[test]
fn a_terminal_hangup_without_sighup_ends_the_app() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut session = Session::start_in(
        Command::new("setsid"),
        dir.path(),
        dir.path(),
        &["--demo"],
        &[],
        Outputs::default(),
    )?;
    session.wait_for("20/302");
    session.send(b"?")?;
    session.wait_for_frame_with("Keyboard shortcuts");
    session.hang_up();

    let log = wait_for_log(dir.path(), |line| {
        line == "cr: the terminal's input ended: terminal hung up"
    })?;
    assert!(!log.contains("SIGHUP received"), "{log}");
    let Ended { status, .. } = session.end()?;
    assert_eq!(status.code(), Some(0), "{status}");
    Ok(())
}

/// How long after a second signal the app exits at the latest, however far it got.
const QUIT_DEADLINE: Duration = Duration::from_secs(3);

/// How much later than its deadline a forced exit may come: the half second it gives the
/// terminal and the log, and the time a loaded machine takes to run it.
const EXIT_MARGIN: Duration = Duration::from_secs(2);

/// Fills the pipe `writer` writes to, from a thread that stays blocked writing to it until its
/// reading end goes away; returns once the pipe has no page left free, so that any write of
/// more than what is left of its last page blocks.
fn fill(writer: &PipeWriter) -> eyre::Result<()> {
    let mut filler = writer.try_clone()?;
    std::thread::spawn(move || {
        // A write fails only once the reading end went away, at the test's end.
        while filler.write_all(&[b'.'; 4096]).is_ok() {}
    });
    // A pipe polls as writable while a page of it is free.
    let deadline = Instant::now() + DEADLINE;
    loop {
        let mut fds = [PollFd::new(writer.as_fd(), PollFlags::POLLOUT)];
        if nix::poll::poll(&mut fds, PollTimeout::ZERO)? == 0 {
            return Ok(());
        }
        assert!(Instant::now() < deadline, "the pipe never filled");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Reads `output` on a thread of its own until it holds `text`, and returns it, still open.
fn read_until(mut output: PipeReader, text: &[u8]) -> eyre::Result<PipeReader> {
    let text = text.to_vec();
    let (read, reading) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut seen, mut chunk) = (Vec::new(), [0; 4096]);
        while let Ok(count @ 1..) = output.read(&mut chunk) {
            seen.extend_from_slice(chunk.get(..count).unwrap_or_default());
            if contains(&seen, &text) {
                // Nobody may wait for this any more.
                read.send(output).ok();
                return;
            }
        }
    });
    // The thread ends without sending once the output ends without the text.
    reading
        .recv_timeout(DEADLINE)
        .map_err(|err| eyre::eyre!("the output never held the text: {err}"))
}

/// Sends the app a hang-up and, once it took that in, a termination, as a supervisor that
/// gives up waiting does; returns when the second went out.
fn signal_twice(session: &Session, dir: &Path) -> eyre::Result<Instant> {
    session.signal(Signal::SIGHUP)?;
    wait_for_log(dir, |line| line == "cr: SIGHUP received; quitting")?;
    let signaled = Instant::now();
    session.signal(Signal::SIGTERM)?;
    Ok(signaled)
}

/// A second signal while an approval waits for the review's lock, as from a supervisor that
/// sends a termination after a hang-up, still lets the approval be saved once the lock is free
/// again within the few seconds it allows, and the app then exits as the first signal asked,
/// successfully.
#[test]
fn a_second_signal_still_lets_a_waiting_approval_be_saved() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut session, lock) = approval_waiting(dir.path(), Outputs::default())?;
    signal_twice(&session, dir.path())?;
    wait_for_log(dir.path(), |line| {
        line == "cr: SIGTERM received; exiting in 3 s at the latest"
    })?;
    assert!(
        session.app.try_wait()?.is_none(),
        "the app ended before the approval was saved"
    );

    lock.unlock()?;
    let Ended { status, written } = session.end()?;
    assert_eq!(status.code(), Some(0), "{status}");
    assert!(
        !contains(&written, b"exiting before"),
        "the app was forced to exit"
    );
    assert!(!session.raw()?, "the terminal is left in raw mode");
    let counts = recorded_counts(dir.path(), ".github/workflows/ci.yaml")?;
    assert_eq!((counts.approved(), counts.units), (4, 4), "{counts:?}");
    Ok(())
}

/// A second signal while an approval waits for a lock that is never freed exits at its
/// deadline anyway, with the second signal's status, gives the terminal back, and says that it
/// exited without the approval, which the review then does not record.
#[test]
fn a_second_signal_exits_without_a_save_that_cannot_finish() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut session, lock) = approval_waiting(dir.path(), Outputs::default())?;
    let signaled = signal_twice(&session, dir.path())?;
    let Ended { status, written } = session.end()?;
    let waited = signaled.elapsed();

    // Neither before the deadline nor long after it.
    assert_eq!(status.code(), Some(128 + 15), "{status}");
    assert!(waited >= QUIT_DEADLINE, "{waited:?}");
    assert!(waited < QUIT_DEADLINE + EXIT_MARGIN, "{waited:?}");
    assert!(
        contains(
            &written,
            b"exiting before quitting finished; the marks still waiting are not saved"
        ),
        "the app never said it exited without the approval"
    );
    assert!(!session.raw()?, "the terminal is left in raw mode");

    lock.unlock()?;
    let counts = recorded_counts(dir.path(), ".github/workflows/ci.yaml")?;
    assert_eq!(counts.approved(), 0, "{counts:?}");
    Ok(())
}

/// A third signal exits at once, without waiting out what the second allows, with its own
/// status.
#[test]
fn a_third_signal_exits_at_once() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut session, _lock) = approval_waiting(dir.path(), Outputs::default())?;
    signal_twice(&session, dir.path())?;
    // The termination is taken in before the interrupt, which would otherwise come first:
    // waiting signals are handed over in no particular order.
    wait_for_log(dir.path(), |line| line.starts_with("cr: SIGTERM received"))?;
    let signaled = Instant::now();
    session.signal(Signal::SIGINT)?;
    let Ended { status, written } = session.end()?;
    let waited = signaled.elapsed();

    // The interrupt's status, which the second signal's exit would not have, well before the
    // second signal's deadline.
    assert_eq!(status.code(), Some(128 + 2), "{status}");
    assert!(waited < EXIT_MARGIN, "{waited:?}");
    assert!(contains(&written, b"SIGINT received; exiting now"));
    assert!(!session.raw()?, "the terminal is left in raw mode");
    Ok(())
}

/// Standard error that takes nothing, as a pipe nobody reads, holds the app once it quit, as
/// it replays the log there; a second signal still ends it at its deadline, as one that quit
/// before.
#[test]
fn a_second_signal_ends_an_app_held_by_standard_error() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let (errors, app_errors) = std::io::pipe()?;
    fill(&app_errors)?;
    let mut session = Session::start_with(
        dir.path(),
        dir.path(),
        &["--demo"],
        &[],
        Outputs {
            stdout: None,
            stderr: Some(app_errors.into()),
        },
    )?;
    session.wait_for("20/302");
    session.signal(Signal::SIGHUP)?;
    // The app quit and gave the terminal back, and stays, held by standard error.
    session.wait_for("\x1b[?1049l");
    std::thread::sleep(Duration::from_millis(500));
    assert!(session.app.try_wait()?.is_none(), "the app was not held");

    let signaled = Instant::now();
    session.signal(Signal::SIGTERM)?;
    let Ended { status, .. } = session.end()?;
    let waited = signaled.elapsed();
    assert_eq!(status.code(), Some(128 + 15), "{status}");
    assert!(waited >= QUIT_DEADLINE, "{waited:?}");
    assert!(waited < QUIT_DEADLINE + EXIT_MARGIN, "{waited:?}");
    assert!(!session.raw()?, "the terminal is left in raw mode");
    // Quitting had finished, so the forced exit lost nothing.
    wait_for_log(dir.path(), |line| line.contains("quitting had finished"))?;
    // The pipe is read by nobody, yet open, to the end, so the app's writes wait instead of
    // failing.
    // ast-grep-ignore: no-explicit-drop
    drop(errors);
    Ok(())
}

/// Standard output that takes nothing, as a pipe nobody reads, holds the main loop in a frame;
/// two signals still end the app at the second one's deadline, and the terminal is out of raw
/// mode again, although nothing more could be written to it.
#[test]
fn two_signals_end_an_app_held_by_standard_output() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let (output, app_output) = std::io::pipe()?;
    let probe = app_output.try_clone()?;
    let mut session = Session::start_with(
        dir.path(),
        dir.path(),
        &["--demo"],
        &[],
        Outputs {
            stdout: Some(app_output.into()),
            stderr: None,
        },
    )?;
    // Standard output is read until the review shows, so the app watches its signals, and is
    // then left full.
    let output = read_until(output, b"20/302")?;
    fill(&probe)?;
    // Once the pipe is full, only the app's end writes to it.
    // ast-grep-ignore: no-explicit-drop
    drop(probe);
    assert!(session.raw()?, "the app never took the terminal over");
    // The keys' sheet, opened and closed, gets frames far larger than what is left of the
    // pipe's last page, each in a batch of its own.
    for _ in 0..6 {
        session.send(b"?")?;
        std::thread::sleep(Duration::from_millis(100));
    }

    // The main loop, held in a frame, takes in neither signal, so nothing logs the first; the
    // pause lets the signal thread see it before the second.
    session.signal(Signal::SIGHUP)?;
    std::thread::sleep(Duration::from_millis(200));
    let signaled = Instant::now();
    session.signal(Signal::SIGTERM)?;
    let Ended { status, .. } = session.end()?;
    let waited = signaled.elapsed();
    assert_eq!(status.code(), Some(128 + 15), "{status}");
    assert!(waited >= QUIT_DEADLINE, "{waited:?}");
    assert!(waited < QUIT_DEADLINE + EXIT_MARGIN, "{waited:?}");
    assert!(!session.raw()?, "the terminal is left in raw mode");
    // The pipe is read by nobody, yet open, to the end, so the app's writes wait instead of
    // failing.
    // ast-grep-ignore: no-explicit-drop
    drop(output);
    Ok(())
}

/// A resume after a forced exit claimed the exit, while that exit is held giving the log to
/// standard error that takes nothing, never takes the terminal again: the app ends with the
/// third signal's status and the terminal out of raw mode.
#[test]
fn a_resume_after_a_forced_exit_leaves_the_terminal_given_back() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let (errors, app_errors) = std::io::pipe()?;
    fill(&app_errors)?;
    let (mut session, _lock) = approval_waiting(
        dir.path(),
        Outputs {
            stdout: None,
            stderr: Some(app_errors.into()),
        },
    )?;
    signal_twice(&session, dir.path())?;
    wait_for_log(dir.path(), |line| line.starts_with("cr: SIGTERM received"))?;
    session.signal(Signal::SIGINT)?;
    // The forced exit gives raw mode back first, and then waits half a second on standard
    // error, while the main loop still waits for the approval and takes in the resume.
    wait_for_log(dir.path(), |line| {
        line == "cr: SIGINT received; exiting now"
    })?;
    let deadline = Instant::now() + DEADLINE;
    while session.raw()? {
        assert!(
            Instant::now() < deadline,
            "the forced exit never gave raw mode back"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    session.signal(Signal::SIGCONT)?;
    let Ended { status, .. } = session.end()?;
    assert_eq!(status.code(), Some(128 + 2), "{status}");
    assert!(!session.raw()?, "the resume took the terminal again");
    // The pipe is read by nobody, yet open, to the end, so the app's writes wait instead of
    // failing.
    // ast-grep-ignore: no-explicit-drop
    drop(errors);
    Ok(())
}

/// Standard output going away while the terminal stays, as when the program that read it
/// ended, ends the app as a quit does, and the terminal is out of raw mode again.
#[test]
fn output_that_goes_away_leaves_the_terminal_as_it_was() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let (output, app_output) = std::io::pipe()?;
    let mut session = Session::start_with(
        dir.path(),
        dir.path(),
        &["--demo"],
        &[],
        Outputs {
            stdout: Some(app_output.into()),
            stderr: None,
        },
    )?;
    // Standard output is read until the review shows, and handed back open, so the app keeps
    // the terminal until the test has seen it in raw mode.
    let output = read_until(output, b"20/302")?;
    assert!(session.raw()?, "the app never took the terminal over");

    // Closed, standard output fails the next frame.
    // ast-grep-ignore: no-explicit-drop
    drop(output);
    session.send(b"j")?;
    let Ended { status, .. } = session.end()?;
    assert_eq!(status.code(), Some(0), "{status}");
    assert!(!session.raw()?, "the terminal is left in raw mode");
    Ok(())
}

/// A panic while standard error is gone, so that its report cannot be printed, still ends the
/// app with a panic's status rather than an abort, and gives the terminal back.
#[test]
fn a_panic_with_standard_error_gone_does_not_abort() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let (errors, app_errors) = std::io::pipe()?;
    // Without a reader, standard error is gone.
    // ast-grep-ignore: no-explicit-drop
    drop(errors);
    let mut session = Session::start_with(
        dir.path(),
        dir.path(),
        &["--demo", "--panic-after-first-frame"],
        &[],
        Outputs {
            stdout: None,
            stderr: Some(app_errors.into()),
        },
    )?;
    let Ended { status, .. } = session.end()?;
    assert_eq!(status.signal(), None, "{status}");
    assert_eq!(status.code(), Some(101), "{status}");
    assert!(!session.raw()?, "the terminal is left in raw mode");
    Ok(())
}
