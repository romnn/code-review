//! Notices a terminal that closed without delivering SIGHUP.

use std::fs::File;
use std::io::{self, IsTerminal};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::Sender;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::Errno;

use crate::app::Message;
use crate::log::Log;

/// Watches the input terminal for the lifetime of the returned stream.
///
/// Crossterm can loop internally on EOF, so it remains the only reader while this reports
/// hang-ups to the same quit path as a read error.
pub(super) fn watch(sender: Sender<Message>, log: Log) -> io::Result<UnixStream> {
    let stdin = io::stdin();
    let tty = if stdin.is_terminal() {
        stdin.as_fd().try_clone_to_owned()?
    } else {
        File::open("/dev/tty")?.into()
    };
    let (lifetime, cancelled) = UnixStream::pair()?;
    std::thread::Builder::new()
        .name("terminal-hangup".into())
        .spawn(move || match wait(&tty, &cancelled) {
            Ok(true) => {
                sender
                    .send(Message::InputEnded("terminal hung up".into()))
                    .ok();
            }
            Ok(false) => {}
            Err(err) => log.write(&format!("cannot watch the terminal for hang-up: {err}")),
        })?;
    Ok(lifetime)
}

/// Waits for the terminal to hang up or the owner to drop its side of `cancelled`.
fn wait(tty: &OwnedFd, cancelled: &UnixStream) -> io::Result<bool> {
    let mut fds = [
        PollFd::new(tty, PollFlags::IN | PollFlags::HUP),
        PollFd::new(cancelled, PollFlags::IN),
    ];
    loop {
        match poll(&mut fds, None) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(err) => return Err(err.into()),
        }
        let [tty, cancelled] = &fds;
        if !cancelled.revents().is_empty() {
            return Ok(false);
        }
        let events = tty.revents();
        if events.contains(PollFlags::NVAL) {
            return Err(Errno::BADF.into());
        }
        if events.intersects(PollFlags::HUP | PollFlags::ERR) {
            return Ok(true);
        }
        // Darwin uses one-shot readiness underneath poll, so ordinary input must wake us
        // to rearm the watch. Give crossterm time to read before polling again.
        std::thread::sleep(Duration::from_millis(10));
    }
}
