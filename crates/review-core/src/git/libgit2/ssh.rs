//! Reaching remotes with the `ssh` program, as git does.
//!
//! What the user set up for it, their keys, agent, known hosts and jump hosts, then holds here too,
//! while libgit2's own ssh knows nothing of `~/.ssh/config`.

use std::cell::RefCell;
use std::io::{Read, Write};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;
use std::thread::JoinHandle;

use git2::transport::{Service, SmartSubtransport, SmartSubtransportStream, Transport};
use git2::{Config, Remote, Repository};

use super::settings::{prepare, variable};
use super::{failed, refused};
use crate::error::Error;
use crate::git::operations::Place;

/// The scheme of the URLs libgit2 reaches through [`Ssh`], one of its own, so that a program that
/// embeds the engine keeps what it uses for `ssh`.
pub(super) const SCHEME: &str = "cr-ssh";

thread_local! {
    /// The command for the remote this thread connects to next: libgit2 gives a transport nothing
    /// but the remote.
    static NEXT: RefCell<Option<Command>> = const { RefCell::new(None) };
}

/// The way to `remote`, whose URL has [`SCHEME`].
pub(super) fn transport<'remote>(
    remote: &'remote Remote<'_>,
) -> Result<Transport<'remote>, git2::Error> {
    let command = NEXT.take();
    let command = command.ok_or_else(|| git2::Error::from_str("no remote to connect to"))?;
    Transport::smart(remote, false, Ssh(Mutex::new(Some(command))))
}

/// The remote at `url`, which this thread connects to next, or `None` when ssh is not the way to
/// it.
pub(super) fn remote<'repo>(
    repo: &'repo Repository,
    config: &Config,
    place: &Place,
    url: &str,
) -> Result<Option<Remote<'repo>>, Error> {
    let Some(to) = Destination::of(url) else {
        return Ok(None);
    };
    // The first two would be taken for options, and an IPv6 address needs more care than this.
    if to.host.starts_with('-') || to.path.starts_with('-') || to.host.contains('[') {
        // It may hold a password, so the address stays out.
        let why = "libgit2 does not know an ssh address with an IPv6 host or a leading dash";
        return Err(refused("reach a remote", why.to_owned()));
    }
    NEXT.set(Some(to.command(config, place)));
    let remote = repo.remote_anonymous(&format!("{SCHEME}://"));
    remote.map(Some).map_err(failed("reach a remote"))
}

/// Where an ssh URL leads.
#[derive(Debug, PartialEq, Eq)]
struct Destination<'url> {
    /// The host, after the user's name and an `@` where the URL has one.
    host: &'url str,
    port: Option<&'url str>,
    path: &'url str,
}

impl<'url> Destination<'url> {
    /// Reads `ssh://user@host:port/path` and `user@host:path`.
    fn of(url: &'url str) -> Option<Self> {
        let Some((scheme, rest)) = url.split_once("://") else {
            let (host, path) = url.split_once(':')?;
            return Some(Self {
                host,
                port: None,
                path,
            });
        };
        if !matches!(scheme, "ssh" | "git+ssh" | "ssh+git") {
            return None;
        }
        let (host, path) = rest.split_at(rest.find('/')?);
        let (host, port) = match host.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (host, None),
        };
        Some(Self {
            host,
            port: port.filter(|port| !port.is_empty()),
            // A path below a home directory.
            path: path
                .strip_prefix('/')
                .filter(|path| path.starts_with('~'))
                .unwrap_or(path),
        })
    }

    /// The command that has the host send a pack, by the program the user set for git.
    fn command(&self, config: &Config, place: &Place) -> Command {
        let policy = &place.policy;
        let line = variable(policy, "GIT_SSH_COMMAND");
        let line = line.or_else(|| config.get_string("core.sshcommand").ok());
        let mut command = match (line, variable(policy, "GIT_SSH")) {
            (Some(line), _) => {
                let mut shell = Command::new("sh");
                shell.args(["-c", &format!(r#"{line} "$@""#), &line]);
                shell
            }
            (None, Some(program)) => Command::new(program),
            (None, None) => Command::new("ssh"),
        };
        if let Some(port) = self.port {
            command.args(["-p", port]);
        }
        let quoted = self.path.replace('\'', r"'\''").replace('!', r"'\!'");
        command.args([self.host, &format!("git-upload-pack '{quoted}'")]);
        prepare(&mut command, place);
        command
    }
}

/// The connection of one remote, started by its command.
struct Ssh(Mutex<Option<Command>>);

impl SmartSubtransport for Ssh {
    fn action(
        &self,
        _url: &str,
        service: Service,
    ) -> Result<Box<dyn SmartSubtransportStream>, git2::Error> {
        let command = self.0.lock().ok().and_then(|mut command| command.take());
        match (service, command) {
            (Service::UploadPackLs, Some(command)) => Stream::open(command)
                .map(|stream| Box::new(stream) as Box<dyn SmartSubtransportStream>)
                .map_err(|err| git2::Error::from_str(&format!("could not run ssh: {err}"))),
            _ => Err(git2::Error::from_str("ssh only fetches, once a connection")),
        }
    }

    fn close(&self) -> Result<(), git2::Error> {
        Ok(())
    }
}

/// What the program sends and takes.
struct Stream {
    program: Child,
    /// Closed once the program has nothing more to say, which it may wait for.
    input: Option<ChildStdin>,
    output: ChildStdout,
    /// Reads what the program says about itself.
    said: Option<JoinHandle<String>>,
}

impl Stream {
    fn open(mut command: Command) -> std::io::Result<Self> {
        let mut program = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let pipes = (
            program.stdin.take(),
            program.stdout.take(),
            program.stderr.take(),
        );
        let (Some(input), Some(output), Some(said)) = pipes else {
            return Err(std::io::Error::other("it has no pipes"));
        };
        Ok(Self {
            program,
            input: Some(input),
            output,
            said: Some(std::thread::spawn(|| text(said))),
        })
    }
}

fn text(mut said: ChildStderr) -> String {
    let mut bytes = Vec::new();
    match said.read_to_end(&mut bytes) {
        Ok(_) => String::from_utf8_lossy(&bytes).trim().to_owned(),
        Err(err) => err.to_string(),
    }
}

impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.output.read(buffer)?;
        if read > 0 || buffer.is_empty() {
            return Ok(read);
        }
        self.input = None;
        if self.program.wait()?.success() {
            return Ok(0);
        }
        let said = self.said.take().and_then(|said| said.join().ok());
        Err(std::io::Error::other(said.unwrap_or_default()))
    }
}

impl Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let ended = std::io::ErrorKind::BrokenPipe;
        self.input.as_mut().ok_or(ended)?.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.input.as_mut().map_or(Ok(()), ChildStdin::flush)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // It may be sending still when a fetch fails.
        let ended = self.program.kill().and_then(|()| self.program.wait());
        if let Err(err) = ended {
            tracing::warn!(%err, "could not end ssh");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Destination;

    /// A program that has nothing more to say but waits for its input to end gets that.
    #[cfg(unix)]
    #[test]
    fn a_program_that_waits_for_its_input_to_end_ends() -> std::io::Result<()> {
        use std::io::Read as _;

        let mut command = std::process::Command::new("sh");
        command.args(["-c", "echo said; exec >&-; cat > /dev/null"]);
        let mut said = String::new();
        super::Stream::open(command)?.read_to_string(&mut said)?;
        assert_eq!(said, "said\n");
        Ok(())
    }

    #[test]
    fn an_ssh_address_is_read_as_git_reads_it() {
        let read = |url| Destination::of(url).map(|to| (to.host, to.port, to.path));
        let home = Some(("me@example.com", None, "owner/repo.git"));
        assert_eq!(read("me@example.com:owner/repo.git"), home);
        let port = Some(("me@example.com", Some("2222"), "/owner/repo.git"));
        assert_eq!(read("ssh://me@example.com:2222/owner/repo.git"), port);
        assert_eq!(
            read("ssh://example.com/~me/r"),
            Some(("example.com", None, "~me/r"))
        );
        assert_eq!(read("https://example.com/owner/repo.git"), None);
    }
}
