//! A minimal, synchronous language server client over stdio: `initialize`, `didOpen`,
//! `textDocument/definition` and `didClose`, which is all go-to-definition needs.
//!
//! It is written for this app rather than copied from Zed's `lsp` crate, which is asynchronous,
//! tied to Zed's executor and handles far more of the protocol than the slice uses.
//! Calls block, so front ends run them off the UI thread.
//!
//! A server has two halves: the [`LanguageServer`], its process, which one owner holds and
//! alone stops ([`stop`]), and the [`Client`] that asks it questions, which lookups lock.
//! Both write through one gate on the server's input, which the stop closes before anything
//! else: from then on the stop alone writes, every send of the client fails with
//! [`LspError::Stopped`], and so does a wait whose stream ended.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Value, json};

/// A language server failure.
#[derive(Debug, thiserror::Error)]
pub enum LspError {
    /// The server could not be started.
    #[error("failed to start language server {command}")]
    Spawn {
        /// The command that failed.
        command: String,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// Reading from or writing to the server failed.
    #[error("language server i/o failed")]
    Io(#[from] std::io::Error),
    /// The server sent something that is not a JSON-RPC message.
    #[error("language server sent an invalid message: {0}")]
    Protocol(String),
    /// The server answered a request with an error.
    #[error("language server error {code}: {message}")]
    Response {
        /// The JSON-RPC error code.
        code: i64,
        /// The error message.
        message: String,
    },
    /// The server found no definition before the deadline, for example while still indexing.
    #[error("no definition found")]
    NotFound,
    /// The server did not answer in time.
    #[error("the language server did not answer in time")]
    Timeout,
    /// The server was stopped, as when trust was revoked, while it was waited on.
    #[error("the language server was stopped")]
    Stopped,
}

/// How often a wait for the server looks whether it was stopped meanwhile.
const STOP_POLL: Duration = Duration::from_millis(50);

/// How long a server asked to exit may take to answer `shutdown` and exit before it is killed.
const EXIT_DEADLINE: Duration = Duration::from_secs(2);

/// The id of the `shutdown` request that asks a server to exit, which no other request takes:
/// theirs start at 1.
const SHUTDOWN_ID: i64 = 0;

/// The way into a server's input, which its [`Client`] and its stop share.
#[derive(Default)]
struct Gate {
    /// The writing thread's queue, until the stop takes it: from then on the stop alone
    /// writes, and dropping it ends the server's input.
    input: Option<mpsc::Sender<Vec<u8>>>,
    /// Whether the `initialize` handshake is done, after which the stop asks the server to
    /// shut down; before, `shutdown` would break the protocol.
    initialized: bool,
}

/// A language server's process, which one owner holds and stops with [`stop`]; dropping it
/// stops nothing.
pub struct LanguageServer {
    /// The server's process until it is reaped, which leads a process group of its own on Unix.
    child: Child,
    gate: Arc<Mutex<Gate>>,
    /// The answer to the `shutdown` request, which the reading thread hands here, whoever holds
    /// the client.
    shut_down: mpsc::Receiver<()>,
    /// How long the server may take to exit once asked before it is killed: [`EXIT_DEADLINE`],
    /// or longer where a test lets the server decide when it exits.
    exit_deadline: Duration,
}

/// What asks a [`LanguageServer`] its questions, through the gate its stop closes.
pub struct Client {
    gate: Arc<Mutex<Gate>>,
    /// Messages from the server, read on a thread of their own so every wait is bounded.
    messages: mpsc::Receiver<Result<Value, LspError>>,
    next_id: i64,
    language_id: &'static str,
}

/// A server just started: its process, and the client that asks it.
pub struct Launched {
    /// The process, for its owner to stop.
    pub server: LanguageServer,
    /// The client, for lookups to ask with.
    pub client: Client,
}

/// A server whose gate the stop closed, with what the gate held.
struct Closed {
    server: LanguageServer,
    gate: Gate,
}

/// Stops `servers` and what they started, and reaps them; the system reaps the others, which
/// are not this process's children.
///
/// Every server's gate closes first, so no client's message reaches any of them from then on;
/// then each stops in turn.
/// An initialized server is asked to exit with a `shutdown` request, then once it answered, an
/// `exit` notification and the end of its input; one still in its handshake only by the end
/// of its input.
/// Then the stop waits for the server to exit, so it stops the processes it started outside
/// its process group itself, as rust-analyzer stops the commands it runs in process groups of
/// their own; one deadline covers the answer and the exit.
/// Then it kills the server's process group, whatever is left of it, such as Cargo, build
/// scripts and proc macros a server that ignored the request left running, or that it started
/// and did not stop, at once when the server's input or output broke or the deadline passed.
/// A process the server started outside its group and left running is out of reach.
pub fn stop(servers: impl IntoIterator<Item = LanguageServer>) {
    let closed: Vec<Closed> = servers
        .into_iter()
        .map(|server| {
            let gate = std::mem::take(&mut *server.gate.lock());
            Closed { server, gate }
        })
        .collect();
    for closed in closed {
        closed.end();
    }
}

impl Closed {
    /// Asks the server to exit, waits for it, kills its process group and reaps it; see
    /// [`stop`].
    ///
    /// The server is reaped only after its group is killed, so the group's id stays the
    /// server's until then and no other group is ever signalled.
    fn end(self) {
        let Self {
            server:
                LanguageServer {
                    mut child,
                    shut_down,
                    exit_deadline,
                    ..
                },
            gate: Gate { input, initialized },
        } = self;
        let deadline = Instant::now() + exit_deadline;
        // The input ends as `input` drops, after the messages queued before.
        let asked =
            input.is_some_and(|input| !initialized || ask_to_exit(&input, &shut_down, deadline));
        if asked {
            while !exited(&mut child) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        kill(child);
    }
}

/// Asks an initialized server to exit through its `input`: sends `shutdown`, waits until
/// `deadline` for the reading thread to hand over its answer, then sends `exit`; returns whether
/// all of it went through.
fn ask_to_exit(
    input: &mpsc::Sender<Vec<u8>>,
    shut_down: &mpsc::Receiver<()>,
    deadline: Instant,
) -> bool {
    let send = |message: Value| input.send(frame(&message)).is_ok();
    send(json!({ "jsonrpc": "2.0", "id": SHUTDOWN_ID, "method": "shutdown" }))
        && shut_down
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .is_ok()
        && send(json!({ "jsonrpc": "2.0", "method": "exit" }))
}

/// Kills the server's process group and the server, and reaps the server, in that order.
fn kill(mut child: Child) {
    #[cfg(unix)]
    {
        // The server leads a process group of its own, whose id is the server's.
        let group = rustix::process::Pid::from_child(&child);
        if let Err(err) = rustix::process::kill_process_group(group, rustix::process::Signal::KILL)
        {
            tracing::debug!(%err, "the language server's process group is gone already");
        }
    }
    #[cfg(windows)]
    {
        // A failure leaves the server, which killing it below still stops.
        Command::new("taskkill")
            .args(["/F", "/T", "/PID"])
            .arg(child.id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok();
    }
    // An error says the process is gone already.
    child.kill().ok();
    // An error says it was reaped already.
    child.wait().ok();
}

cfg_select! {
    unix => {
        /// Whether the server's process exited, without reaping it, so its process group's id
        /// stays its own.
        fn exited(child: &mut Child) -> bool {
            use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};

            let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
            // An error says there is no such child to wait for, which has exited too.
            !matches!(
                waitid(WaitId::Pid(Pid::from_child(child)), options),
                Ok(None)
            )
        }
    }
    _ => {
        /// Whether the server's process exited, reaping it if it did; nothing on Windows signals
        /// a process tree by an id that could be handed out again.
        fn exited(child: &mut Child) -> bool {
            !matches!(child.try_wait(), Ok(None))
        }
    }
}

/// How long a server may take to answer the `initialize` handshake.
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(60);

/// The JSON-RPC error code a server uses when a result went stale while it was computed.
const CONTENT_MODIFIED: i64 = -32801;

/// How to start the server for one language.
#[derive(Debug, Clone)]
pub struct ServerCommand {
    /// The program.
    pub program: &'static str,
    /// Its arguments.
    pub args: &'static [&'static str],
    /// The LSP language identifier for `didOpen`.
    pub language_id: &'static str,
}

/// Returns the server for a file, by its extension.
#[must_use]
pub fn server_for(path: &Path) -> Option<ServerCommand> {
    let extension = path.extension()?.to_str()?;
    Some(match extension {
        "rs" => ServerCommand {
            program: "rust-analyzer",
            args: &[],
            language_id: "rust",
        },
        "go" => ServerCommand {
            program: "gopls",
            args: &[],
            language_id: "go",
        },
        "py" => ServerCommand {
            program: "pyright-langserver",
            args: &["--stdio"],
            language_id: "python",
        },
        "ts" | "tsx" | "js" | "jsx" => ServerCommand {
            program: "typescript-language-server",
            args: &["--stdio"],
            language_id: if extension.starts_with('t') {
                "typescript"
            } else {
                "javascript"
            },
        },
        _ => return None,
    })
}

/// A position in a file: a zero-based line and a zero-based column in UTF-16 code units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    /// The line.
    pub line: usize,
    /// The column, in UTF-16 code units as LSP requires.
    pub character: usize,
}

/// A definition's location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    /// The file.
    pub path: PathBuf,
    /// Where the definition starts.
    pub position: Position,
}

impl LanguageServer {
    /// Starts `command` in `root`, without the `initialize` handshake, which
    /// [`Client::initialize`] completes; starting takes only as long as spawning the process.
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot start.
    pub fn launch(command: &ServerCommand, root: &Path) -> Result<Launched, LspError> {
        Self::spawn(command.program, command.args, root, command.language_id)
    }

    /// Starts `program` in `root` with its reading and writing threads, before any handshake.
    fn spawn(
        program: &str,
        args: &[&str],
        root: &Path,
        language_id: &'static str,
    ) -> Result<Launched, LspError> {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // The server leads a process group of its own, so stopping it stops what it started.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command.spawn().map_err(|source| LspError::Spawn {
            command: program.to_owned(),
            source,
        })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(LspError::Protocol("server has no stdio pipes".to_owned()));
        };
        let (sender, messages) = mpsc::channel();
        let (answered, shut_down) = mpsc::channel();
        std::thread::spawn(move || read_messages(BufReader::new(stdout), &sender, &answered));
        let (input, to_write) = mpsc::channel();
        std::thread::spawn(move || write_messages(stdin, &to_write));
        let gate = Arc::new(Mutex::new(Gate {
            input: Some(input),
            initialized: false,
        }));
        Ok(Launched {
            server: Self {
                child,
                gate: Arc::clone(&gate),
                shut_down,
                exit_deadline: EXIT_DEADLINE,
            },
            client: Client {
                gate,
                messages,
                next_id: 1,
                language_id,
            },
        })
    }
}

impl Client {
    /// Completes the `initialize` handshake in `root`, unless it is done.
    ///
    /// # Errors
    ///
    /// Returns [`LspError::Stopped`] when the server is stopped meanwhile, and an error when
    /// the handshake fails.
    pub fn initialize(&mut self, root: &Path) -> Result<(), LspError> {
        if self.gate.lock().initialized {
            return Ok(());
        }
        let root_uri = file_uri(root);
        self.request(
            Instant::now() + HANDSHAKE_DEADLINE,
            "initialize",
            &json!({
                "processId": std::process::id(),
                "rootUri": root_uri,
                "workspaceFolders": [{ "uri": root_uri, "name": "review" }],
                "capabilities": {
                    "textDocument": {
                        "definition": { "linkSupport": true },
                        "synchronization": { "didSave": false },
                    },
                    "workspace": { "workspaceFolders": true, "configuration": true },
                    "window": { "workDoneProgress": true },
                },
            }),
        )?;
        // Queued and noted under one lock, so a stop that closes the gate after `initialized`
        // went asks the server to shut down.
        let mut gate = self.gate.lock();
        queue(
            &gate,
            &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
        )?;
        gate.initialized = true;
        Ok(())
    }

    /// Finds the definition of the symbol at `position` in `path`, whose content is `text`,
    /// retrying while the server is still indexing, until `deadline` passes.
    ///
    /// The server is told the document holds `text` for the request only, and closed after,
    /// so it never holds text of the client's that the file may no longer have: other requests
    /// find every file as it is on disk.
    ///
    /// # Errors
    ///
    /// Returns [`LspError::NotFound`] when the server finds nothing in time, and an error when
    /// the server fails.
    pub fn definition(
        &mut self,
        path: &Path,
        text: &str,
        position: Position,
        deadline: Duration,
    ) -> Result<Definition, LspError> {
        let uri = file_uri(path);
        self.notify(
            "textDocument/didOpen",
            &json!({
                "textDocument": { "uri": uri, "languageId": self.language_id, "version": 1, "text": text },
            }),
        )?;
        let found = self.ask_definition(&uri, position, deadline);
        let closed = self.notify(
            "textDocument/didClose",
            &json!({ "textDocument": { "uri": uri } }),
        );
        let found = found?;
        closed?;
        Ok(found)
    }

    /// Asks for the definition of the symbol at `position` in the open document `uri`,
    /// retrying while the server is still indexing, until `deadline` passes.
    fn ask_definition(
        &mut self,
        uri: &str,
        position: Position,
        deadline: Duration,
    ) -> Result<Definition, LspError> {
        let started = Instant::now();
        let until = started + deadline;
        loop {
            let response = self.request(
                until,
                "textDocument/definition",
                &json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": position.line, "character": position.character },
                }),
            );
            match response {
                Ok(result) => {
                    if let Some(found) = parse_definition(&result) {
                        return Ok(found);
                    }
                }
                Err(LspError::Response { code, .. }) if code == CONTENT_MODIFIED => {}
                Err(LspError::Timeout) => return Err(LspError::NotFound),
                Err(err) => return Err(err),
            }
            if started.elapsed() >= deadline {
                return Err(LspError::NotFound);
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// Queues a message for the writing thread through the gate; it never waits for the
    /// server.
    fn send(&self, message: &Value) -> Result<(), LspError> {
        queue(&self.gate.lock(), message)
    }

    fn notify(&self, method: &str, params: &Value) -> Result<(), LspError> {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    /// Sends a request and reads messages until its response arrives, answering the server's own
    /// requests with an empty result and ignoring notifications.
    fn request(
        &mut self,
        deadline: Instant,
        method: &str,
        params: &Value,
    ) -> Result<Value, LspError> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        loop {
            let message = self.read_message(deadline)?;
            let is_request = message.get("method").is_some();
            match (message.get("id"), is_request) {
                (Some(request_id), true) => {
                    // The server asks something (configuration, progress tokens): answer with
                    // nothing, which every server treats as "use defaults".
                    let reply =
                        json!({ "jsonrpc": "2.0", "id": request_id, "result": Value::Null });
                    self.send(&reply)?;
                }
                (Some(response_id), false) if response_id.as_i64() == Some(id) => {
                    if let Some(error) = message.get("error") {
                        return Err(LspError::Response {
                            code: error
                                .get("code")
                                .and_then(Value::as_i64)
                                .unwrap_or_default(),
                            message: error
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                        });
                    }
                    return Ok(message.get("result").cloned().unwrap_or(Value::Null));
                }
                _ => {}
            }
        }
    }

    /// The next message from the server, waiting at most until `deadline`.
    fn read_message(&mut self, deadline: Instant) -> Result<Value, LspError> {
        let stopped = || self.gate.lock().input.is_none();
        loop {
            if stopped() {
                return Err(LspError::Stopped);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(LspError::Timeout);
            }
            let received = self.messages.recv_timeout(left.min(STOP_POLL));
            // A stopped server's output ends however it ends, which says nothing more.
            if stopped() {
                return Err(LspError::Stopped);
            }
            match received {
                Ok(message) => return message,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(LspError::Protocol("server closed its output".to_owned()));
                }
            }
        }
    }
}

/// Queues `message` for the writing thread while `gate` is open.
fn queue(gate: &Gate, message: &Value) -> Result<(), LspError> {
    let input = gate.input.as_ref().ok_or(LspError::Stopped)?;
    input
        .send(frame(message))
        .map_err(|_| LspError::Protocol("server closed its input".to_owned()))
}

/// `message` framed with its `Content-Length` header.
fn frame(message: &Value) -> Vec<u8> {
    let body = message.to_string();
    format!("Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
}

/// Writes queued messages to the server until the queue closes, as the stop drops it, or a
/// write fails, when the server is gone; killing the server ends a write it never reads.
fn write_messages(mut stdin: ChildStdin, to_write: &mpsc::Receiver<Vec<u8>>) {
    for bytes in to_write {
        if stdin
            .write_all(&bytes)
            .and_then(|()| stdin.flush())
            .is_err()
        {
            break;
        }
    }
}

/// Reads messages from the server's output until it closes, which it does when the server
/// exits, so the reading thread always ends: the answer to `shutdown` goes to `answered`, for
/// the stop, and every other message to `messages`, for the client.
///
/// Reading goes on once no client listens, since the stop may still wait for the answer.
fn read_messages(
    mut stdout: BufReader<ChildStdout>,
    messages: &mpsc::Sender<Result<Value, LspError>>,
    answered: &mpsc::Sender<()>,
) {
    loop {
        let message = read_one(&mut stdout);
        let closed = message.is_err();
        let answers_shutdown = message.as_ref().is_ok_and(|message| {
            message.get("method").is_none()
                && message.get("id").and_then(Value::as_i64) == Some(SHUTDOWN_ID)
        });
        // Once the stop or the client is gone, nobody waits for what it would get.
        if answers_shutdown {
            answered.send(()).ok();
        } else {
            messages.send(message).ok();
        }
        if closed {
            return;
        }
    }
}

/// Reads one `Content-Length`-framed JSON-RPC message.
fn read_one(stdout: &mut BufReader<ChildStdout>) -> Result<Value, LspError> {
    let mut length: Option<usize> = None;
    loop {
        let mut header = String::new();
        if stdout.read_line(&mut header)? == 0 {
            return Err(LspError::Protocol("server closed its output".to_owned()));
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("Content-Length:") {
            length = value.trim().parse().ok();
        }
    }
    let length = length.ok_or_else(|| LspError::Protocol("missing Content-Length".to_owned()))?;
    let mut body = vec![0; length];
    stdout.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|err| LspError::Protocol(err.to_string()))
}

#[cfg(all(test, target_os = "linux"))]
impl LanguageServer {
    /// `program` started with `args` in `root` as a server without a handshake, standing in for a real
    /// one where a test needs only a process that runs until it is stopped.
    pub(crate) fn stand_in(
        program: &str,
        args: &[&str],
        root: &Path,
    ) -> Result<Launched, LspError> {
        Self::spawn(program, args, root, "rust")
    }

    /// The process's identifier.
    pub(crate) fn process_id(&self) -> u32 {
        self.child.id()
    }
}

/// Parses a definition result: a `Location`, a list of them, or a list of `LocationLink`s.
fn parse_definition(result: &Value) -> Option<Definition> {
    let first = match result {
        Value::Array(items) => items.first()?,
        Value::Object(_) => result,
        _ => return None,
    };
    let uri = first
        .get("targetUri")
        .or_else(|| first.get("uri"))?
        .as_str()?;
    let range = first
        .get("targetSelectionRange")
        .or_else(|| first.get("range"))?;
    let start = range.get("start")?;
    Some(Definition {
        path: path_from_uri(uri)?,
        position: Position {
            line: usize::try_from(start.get("line")?.as_u64()?).ok()?,
            character: usize::try_from(start.get("character")?.as_u64()?).ok()?,
        },
    })
}

/// Encodes an absolute path as a `file://` URI, percent-encoding everything but unreserved
/// characters, `/` and `:`. A Windows path such as `C:\x` becomes `file:///C:/x`.
fn file_uri(path: &Path) -> String {
    use std::fmt::Write as _;

    let mut uri = String::from("file://");
    for byte in uri_path(path).bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'-' | b'_' | b'.' | b'~') {
            uri.push(char::from(byte));
        } else {
            // Writing to a `String` cannot fail.
            write!(uri, "%{byte:02X}").ok();
        }
    }
    uri
}

/// The path part of a file URI: the path itself on Unix; on Windows without the `\\?\` prefix
/// that canonical paths carry, with `/` separators and a leading `/` before the drive.
fn uri_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        let text = text
            .strip_prefix(r"\\?\")
            .unwrap_or(&text)
            .replace('\\', "/");
        if text.starts_with('/') {
            text
        } else {
            format!("/{text}")
        }
    } else {
        text.into_owned()
    }
}

/// Decodes a `file://` URI into a path; on Windows, `/C:/x` becomes `C:/x`.
fn path_from_uri(uri: &str) -> Option<PathBuf> {
    let encoded = uri.strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut rest = encoded.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'%' {
            let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            rest = tail.get(2..)?;
        } else {
            bytes.push(byte);
            rest = tail;
        }
    }
    let path = String::from_utf8(bytes).ok()?;
    if cfg!(windows)
        && let Some(drive) = path.strip_prefix('/')
        && drive.as_bytes().get(1) == Some(&b':')
    {
        return Some(PathBuf::from(drive));
    }
    Some(PathBuf::from(path))
}

/// Converts a character index within `line` into a UTF-16 column.
#[must_use]
pub fn utf16_column(line: &str, byte_offset: usize) -> usize {
    line.get(..byte_offset)
        .map_or(0, |prefix| prefix.encode_utf16().count())
}

/// Converts a UTF-16 column within `line` into a byte offset, clamped to the line.
#[must_use]
pub fn byte_column(line: &str, utf16: usize) -> usize {
    let mut units = 0;
    for (offset, character) in line.char_indices() {
        if units >= utf16 {
            return offset;
        }
        units += character.len_utf16();
    }
    line.len()
}

/// Whether a working rust-analyzer is on the path. rustup installs a `rust-analyzer` proxy even
/// without the component, which runs and fails, so only a successful `--version` counts.
#[cfg(test)]
pub(crate) fn rust_analyzer_installed() -> bool {
    Command::new("rust-analyzer")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// A fresh directory under the project's own `target/tmp`, for a test crate that rust-analyzer
/// builds in: its build output must never land in the system's temporary directory, which may
/// be a small RAM disk.
#[cfg(test)]
pub(crate) fn scratch_dir() -> tempfile::TempDir {
    let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp");
    std::fs::create_dir_all(&parent).expect("the project's target directory is writable");
    tempfile::tempdir_in(parent).expect("the project's target directory is writable")
}

/// A shell script standing in for a language server, speaking just enough of the protocol, with
/// its records and cues in the directory `$1`, or its working directory without one.
///
/// It notes its process in `started` as it starts and the method of every message in
/// `received`, and answers the handshake, the request to shut down, and `exit` by exiting.
/// It answers a definition request with line `<line>` of the file `<path>` that `answer`
/// holds as `<path> <line>`, once `go` exists, after it made `asked`; or with `dies` there, it
/// exits instead.
#[cfg(all(test, target_os = "linux"))]
pub(crate) const FAKE_SERVER: &str = indoc::indoc! {r#"
    cues=${1:-.}
    reply() {
        printf 'Content-Length: %s\r\n\r\n%s' "$(printf %s "$1" | wc -c | tr -d ' ')" "$1"
    }
    echo $$ >>"$cues/started"
    while :; do
        length=
        while IFS= read -r header; do
            header=$(printf %s "$header" | tr -d '\r')
            [ -z "$header" ] && break
            case $header in Content-Length:*) length=${header#Content-Length: } ;; esac
        done
        [ -n "$length" ] || exit 0
        body=$(dd bs=1 count="$length" 2>/dev/null)
        id=$(printf %s "$body" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
        method=$(printf %s "$body" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p')
        echo "$method" >>"$cues/received"
        case $method in
            initialize)
                reply "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{}}}" ;;
            textDocument/definition)
                [ -e "$cues/dies" ] && exit 1
                : >"$cues/asked"
                waited=0
                while [ ! -e "$cues/go" ] && [ "$waited" -lt 6000 ]; do
                    sleep 0.01
                    waited=$((waited + 1))
                done
                read -r target line <"$cues/answer"
                at="{\"line\":$line,\"character\":0}"
                reply "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"uri\":\"file://$target\",\"range\":{\"start\":$at,\"end\":$at}}}" ;;
            shutdown)
                reply "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":null}" ;;
            exit) exit 0 ;;
        esac
    done
"#};

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    /// A server that never reads its input blocks neither a message nor its stop.
    ///
    /// The server never reads, and ends only after ten minutes, so a message or a stop that
    /// waited for it would not return before the test profile's bound in
    /// `.config/nextest.toml` fails the test.
    #[test]
    fn a_server_that_stops_reading_never_blocks() {
        let root = std::env::temp_dir();
        let Launched { server, client } =
            LanguageServer::spawn("sleep", &["600"], &root, "rust").unwrap();
        // Far more than a pipe holds: a blocking write would hang here.
        let text = "x".repeat(8 << 20);
        client
            .notify("textDocument/didOpen", &json!({ "text": text }))
            .unwrap();
        stop([server]);
    }

    /// A canonical Windows path loses its `\\?\` prefix and gets `/` separators and a slash
    /// before the drive; decoding gives back the drive path.
    #[cfg(windows)]
    #[test]
    fn windows_paths_become_file_uris() {
        let uri = file_uri(Path::new(r"\\?\C:\a b\x.rs"));
        assert_eq!(uri, "file:///C:/a%20b/x.rs");
        assert_eq!(path_from_uri(&uri), Some(PathBuf::from("C:/a b/x.rs")));
    }

    #[test]
    fn uris_round_trip_and_definitions_parse() {
        let path = Path::new("/tmp/a b/ü.rs");
        let uri = file_uri(path);
        assert_eq!(uri, "file:///tmp/a%20b/%C3%BC.rs");
        assert_eq!(path_from_uri(&uri).as_deref(), Some(path));

        let location = json!({ "uri": uri, "range": { "start": { "line": 3, "character": 7 }, "end": { "line": 3, "character": 9 } } });
        let link = json!([{ "targetUri": "file:///x.rs", "targetRange": {}, "targetSelectionRange": { "start": { "line": 1, "character": 2 } } }]);
        assert_eq!(
            parse_definition(&location).map(|found| found.position),
            Some(Position {
                line: 3,
                character: 7
            })
        );
        assert_eq!(
            parse_definition(&link).map(|found| found.path),
            Some(PathBuf::from("/x.rs"))
        );
        assert_eq!(parse_definition(&json!([])), None);
        assert_eq!(utf16_column("aü𝄞b", "aü𝄞".len()), 4);
    }

    /// A named pipe `name` in `dir`.
    #[cfg(target_os = "linux")]
    fn fifo(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        let made = Command::new("mkfifo").arg(&path).status().unwrap();
        assert!(made.success());
        path
    }

    /// The named pipe `fifo` opened for writing when `write`, else for reading, once a process
    /// opens its other end, or `None` when the server, process `server`, ends first, so a
    /// script that fails before it opens the pipe fails the test instead of leaving it waiting.
    #[cfg(target_os = "linux")]
    fn open_unless_ended(fifo: &Path, write: bool, server: u32) -> Option<std::fs::File> {
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};

        let (event, events) = mpsc::channel();
        std::thread::spawn({
            let event = event.clone();
            let fifo = fifo.to_owned();
            move || {
                let opened = std::fs::OpenOptions::new()
                    .read(!write)
                    .write(write)
                    .open(fifo);
                event.send(Some(opened.unwrap())).ok();
            }
        });
        let server = Pid::from_raw(server.cast_signed()).unwrap();
        std::thread::spawn(move || {
            // An error says the server was reaped, which it was only once it ended.
            let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
            waitid(WaitId::Pid(server), options).ok();
            event.send(None).ok();
        });
        events.recv().unwrap()
    }

    /// A server asked to exit stops what it started outside its process group itself, as
    /// rust-analyzer stops the commands it runs in groups of their own, and stopping it waits
    /// for it to exit, and no longer.
    ///
    /// The server decides when it exits, once the test lets it, well within its exit deadline
    /// of a minute.
    /// The server, which leads a process group of its own, and its child, in a session of its
    /// own, are out of reach of the profile's kill of the test's group, so they end on their
    /// own within ten minutes.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_server_that_exits_on_request_stops_what_it_started_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let (held, go) = (fifo(dir.path(), "held"), fifo(dir.path(), "go"));
        // A child in a session of its own holds `held`; once the server's input ends, the
        // server waits for a line on `go`, then kills the child and exits.
        let script = indoc::indoc! {r#"
            setsid sleep 600 3>"$1" & child=$!
            cat >/dev/null
            read -r _ <"$2"
            kill "$child"
        "#};
        let paths = [held.to_str().unwrap(), go.to_str().unwrap()];
        let Launched { mut server, .. } = LanguageServer::stand_in(
            "timeout",
            &["600", "sh", "-c", script, "sh", paths[0], paths[1]],
            dir.path(),
        )
        .unwrap();
        server.exit_deadline = Duration::from_secs(60);
        let process = server.process_id();
        let mut left = open_unless_ended(&held, false, process).expect("the server ended");

        let stopping = std::thread::spawn(move || stop([server]));
        {
            // `go` opens once the stop ended the server's input, and the server waits on it.
            let mut go = open_unless_ended(&go, true, process).expect("the stop killed the server");
            assert!(
                !stopping.is_finished(),
                "the stop did not wait for the exit"
            );
            go.write_all(b"\n").unwrap();
        }
        stopping.join().unwrap();
        // The pipe ends once the child is gone.
        let mut written = String::new();
        left.read_to_string(&mut written).unwrap();
        assert_eq!(written, "");
    }

    /// A server that ignores the request to exit is killed with its process group once the
    /// deadline passes, the children it started there, as Cargo and the build scripts a
    /// language server runs, included.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_server_that_ignores_the_request_to_exit_is_killed_with_its_group() {
        let dir = tempfile::tempdir().unwrap();
        let held = fifo(dir.path(), "held");
        // A child in the server's group holds `held`, and writes to it only if it outlives the
        // `sleep`; the server waits for it.
        let script = r#"{ sleep 30; echo survived >&3; } 3>"$1" & wait"#;
        let path = held.to_str().unwrap();
        let Launched { server, .. } =
            LanguageServer::stand_in("sh", &["-c", script, "sh", path], dir.path()).unwrap();
        let process = server.process_id();
        let mut left = open_unless_ended(&held, false, process).expect("the server ended");

        stop([server]);
        // The pipe ends once the child is gone, without its having written.
        let mut written = String::new();
        left.read_to_string(&mut written).unwrap();
        assert_eq!(written, "", "the server's child outlived the stop");
    }

    /// The stop of an initialized server sends `shutdown`, waits for its answer, and only then
    /// sends `exit` and ends the server's input; from its start, nothing a client sends reaches
    /// the server.
    ///
    /// The test stands in for the writing and reading threads: it holds the queue the stop
    /// writes to and hands over the answer itself. A stop it never answers sends only
    /// `shutdown` before its deadline ends it; a stop it answers sends `exit` after that.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_stop_waits_for_the_answer_to_shutdown_before_exit() {
        let root = std::env::temp_dir();
        // An initialized server whose queue and answer the test holds, given `exit_deadline`.
        let held = |exit_deadline| {
            let Launched { mut server, client } =
                LanguageServer::spawn("cat", &[], &root, "rust").unwrap();
            let (input, frames) = mpsc::channel();
            *server.gate.lock() = Gate {
                input: Some(input),
                initialized: true,
            };
            let (answer, shut_down) = mpsc::channel();
            server.shut_down = shut_down;
            server.exit_deadline = exit_deadline;
            (server, client, frames, answer)
        };
        let method = |frame: Vec<u8>| {
            let frame = String::from_utf8(frame).unwrap();
            let (_, body) = frame.split_once("\r\n\r\n").unwrap();
            let message: Value = serde_json::from_str(body).unwrap();
            message["method"].as_str().unwrap().to_owned()
        };

        let (server, _client, frames, _answer) = held(Duration::from_millis(200));
        stop([server]);
        assert_eq!(
            frames.try_iter().map(method).collect::<Vec<_>>(),
            ["shutdown"],
            "a message went before the answer"
        );

        let (server, client, frames, answer) = held(Duration::from_secs(60));
        let stopping = std::thread::spawn(move || stop([server]));
        assert_eq!(method(frames.recv().unwrap()), "shutdown");
        assert!(matches!(
            client.notify("textDocument/didClose", &json!({})),
            Err(LspError::Stopped)
        ));
        assert!(
            !stopping.is_finished(),
            "the stop did not wait for the answer"
        );
        answer.send(()).unwrap();
        assert_eq!(method(frames.recv().unwrap()), "exit");
        assert!(frames.recv().is_err(), "the server's input stays open");
        stopping.join().unwrap();
    }

    /// The stop of a server still in its handshake sends no `shutdown`, which would break the
    /// protocol before `initialize` is answered: it ends the server's input, and the handshake
    /// fails as stopped.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_stop_during_the_handshake_sends_no_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let heard = fifo(dir.path(), "heard");
        let log = dir.path().join("log");
        // The server keeps what it reads, says so once its first byte came, and never answers.
        let script = r#"{ head -c 1; : >"$1"; cat; } >"$2""#;
        let args = [
            "-c",
            script,
            "sh",
            heard.to_str().unwrap(),
            log.to_str().unwrap(),
        ];
        let Launched { server, mut client } =
            LanguageServer::stand_in("sh", &args, dir.path()).unwrap();
        let process = server.process_id();
        let root = dir.path().to_owned();
        let handshake = std::thread::spawn(move || client.initialize(&root));
        let mut said = open_unless_ended(&heard, false, process).expect("the server ended");
        said.read_to_end(&mut Vec::new()).unwrap();

        stop([server]);
        assert!(matches!(handshake.join().unwrap(), Err(LspError::Stopped)));
        let received = std::fs::read_to_string(log).unwrap();
        assert!(received.contains(r#""method":"initialize""#), "{received}");
        assert!(!received.contains("shutdown"), "{received}");
    }

    /// Writes a crate to `root` whose `src/main.rs`, which it returns, calls `helper` of
    /// `src/util.rs`, defined on its first line, beside `other` on its fifth; a workspace of its
    /// own, which the project's workspace around `target/` does not claim.
    fn probe_crate(root: &Path) -> &'static str {
        std::fs::write(
            root.join("Cargo.toml"),
            indoc! {r#"
                [package]
                name = "probe"
                version = "0.1.0"
                edition = "2024"

                [workspace]
            "#},
        )
        .unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/util.rs"),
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
        let main = indoc! {"
            mod util;

            fn main() {
                let _ = util::helper();
            }
        "};
        std::fs::write(root.join("src/main.rs"), main).unwrap();
        main
    }

    /// Runs rust-analyzer against a two-file crate, and again once the file asked about changed,
    /// and once a file asked about before changed, which the server must answer about as it is
    /// on disk rather than as it was first told; skipped where rust-analyzer is not installed.
    #[test]
    fn rust_analyzer_answers_about_the_files_as_edited() {
        if !rust_analyzer_installed() {
            eprintln!("skipped: rust-analyzer is not installed");
            return;
        }
        let dir = scratch_dir();
        let root = dir.path();
        let main = probe_crate(root);
        let main_path = root.join("src/main.rs");

        let command = server_for(&main_path).unwrap();
        let Launched {
            server,
            client: mut asking,
        } = LanguageServer::launch(&command, root).unwrap();
        asking.initialize(root).unwrap();
        let line = "    let _ = util::helper();";
        let position = Position {
            line: 3,
            character: utf16_column(line, line.find("helper").unwrap()),
        };
        let found = asking
            .definition(&main_path, main, position, Duration::from_secs(120))
            .unwrap();
        // Canonical on both sides, as the server answers with canonical paths, which on
        // Windows carry a `\\?\` prefix.
        assert_eq!(
            found.path.canonicalize().unwrap(),
            root.join("src/util.rs").canonicalize().unwrap()
        );
        assert_eq!(
            found.position,
            Position {
                line: 0,
                character: 7
            }
        );

        // The call now names `other`, which starts where `helper` did.
        let edited = main.replace("helper", "other");
        std::fs::write(&main_path, &edited).unwrap();
        let found = asking
            .definition(&main_path, &edited, position, Duration::from_secs(120))
            .unwrap();
        assert_eq!(
            found.position,
            Position {
                line: 4,
                character: 7
            },
            "the answer is about the text before the edit"
        );

        // A question about `util.rs` itself, which the server then reads from disk again, so
        // two lines added above `other` there move the answer about its caller to them.
        let util_path = root.join("src/util.rs");
        let util = std::fs::read_to_string(&util_path).unwrap();
        let other = Position {
            line: 4,
            character: 7,
        };
        asking
            .definition(&util_path, &util, other, Duration::from_secs(120))
            .unwrap();
        let above = indoc! {"
            // one
            // two
            pub fn other"};
        std::fs::write(&util_path, util.replace("pub fn other", above)).unwrap();
        // The server reads the edit through its own watch on the files, so it may answer about
        // the old text a moment longer; a file it still held open would keep it for good.
        let asked = Instant::now();
        let moved = Position {
            line: 6,
            character: 7,
        };
        loop {
            let found = asking
                .definition(&main_path, &edited, position, Duration::from_secs(120))
                .unwrap();
            if found.position == moved {
                break;
            }
            assert!(
                asked.elapsed() < Duration::from_secs(60),
                "the answer stays at {:?}, before the edit of util.rs",
                found.position
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        stop([server]);
    }
}
