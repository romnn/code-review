//! The engine handle: the review, the checkout's review that holds the trust in it, the watch
//! on the working tree and the language servers, which only background work can reach.
//!
//! [`Servers`] is the one owner of a language server's whole life: only its transitions start
//! one, hand it to a lookup or stop it, and once it closes, as a job finds the review replaced,
//! the review ends in the window or the engine stops, it starts none again; see the `trust`
//! module.
//!
//! Everything it holds can block: the review runs git and reads the event log, the watch runs
//! git and joins threads as it ends, and the servers are processes.
//! The model holds one [`Engine`], which it can neither look into nor clone: all it can do with
//! it is queue a job that runs with its [`Parts`] in the background ([`Model::spawn_with`]),
//! whose outcome comes back as plain data, and hand it to the job that stops it
//! ([`Model::dispose_engine`]), which quitting waits for.
//! The wait for the working tree to change holds only the watch's [`Waiting`], which the model
//! can only hand on to the next wait ([`Model::wait_for_changes`]).
//! So no code on the UI thread compiles that blocks on the engine.
//!
//! A job holds the parts from when it is queued until it ends, and with them the review, whose
//! lease keeps every snapshot it reads, a capture no longer shown included, from being compacted
//! away; a capture holds the watch too.
//! So the last of them may let go anywhere, on the UI thread too, as when the model is dropped or
//! a job is dropped unrun: each then hands what blocks to a thread of its own.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use review_core::Review;

use super::buffer::Unanswered;
use super::effects::{Because, Completion, Job, Outcome, Subject};
use super::live::WaitedFor;
use super::pool::Lane;
use super::trust::Trust;
use super::{Effect, Model};
use crate::lsp::{self, Client, LanguageServer, Launched};
use crate::watch::{Waiter, Watch};

/// The model's handle on the engine; see the module documentation.
pub(super) struct Engine {
    parts: Arc<Parts>,
}

/// What the engine holds, which only a job reaches.
pub(super) struct Parts {
    /// The review.
    pub(super) review: Review,
    /// The review of the checkout, which holds the trust to run tools in it, bound to the clone
    /// there when the review opened; `None` for a review whose code is not on disk (see
    /// [`Review::checkout_review`]).
    pub(super) checkout: Option<Review>,
    /// The watch on the working tree; a capture holds it too while it walks the tree again.
    pub(super) watch: Mutex<WatchSlot>,
    /// The language servers' owner.
    pub(super) servers: Servers,
}

/// Where the engine's watch on the working tree is.
///
/// The watch starts outside the lock and is installed under it, and it closes under the same
/// lock, for good, as the review ends in the window or the engine stops, so a watch that
/// finishes starting after that is dropped rather than kept.
#[derive(Default)]
pub(super) enum WatchSlot {
    /// No watch started yet, or none can.
    #[default]
    Unstarted,
    /// The watch that started.
    Started(Arc<Watch>),
    /// The review ended in the window or the engine stopped: no watch is ever kept again.
    Closed,
}

impl WatchSlot {
    /// The watch that started, while it is kept.
    pub(super) fn started(&self) -> Option<&Arc<Watch>> {
        match self {
            Self::Started(watch) => Some(watch),
            Self::Unstarted | Self::Closed => None,
        }
    }

    /// Closes the slot for good and returns the watch it kept, for the caller to drop outside
    /// the lock.
    fn close(&mut self) -> Option<Arc<Watch>> {
        match std::mem::replace(self, Self::Closed) {
            Self::Started(watch) => Some(watch),
            Self::Unstarted | Self::Closed => None,
        }
    }
}

/// What waits for the watch to see a change, handed from one wait to the next.
///
/// It holds the watch only weakly, so a wait never keeps the engine alive: once the watch is
/// dropped, the wait ends.
pub(super) struct Waiting(Waiter);

/// The one owner of the language servers running in the checkout, and of whether one may start.
///
/// It holds one set of servers, which outlives the captures that show, so a server indexes the
/// checkout once.
/// Its lock serializes every transition of a server's life: a lookup's admission, which
/// launches a server into the set, and every operation that finds trust denied, closes the set
/// or retires a server, which takes servers out of the set and stops them, their gates closed
/// first and their processes gone by the time it returns.
/// It is held only for those and for the readings of trust they act on, never across a
/// handshake or a request.
pub(super) struct Servers {
    /// The trust generation the window shares, which a lookup or a reading counts in only while
    /// it lasts; see the `trust` module.
    generation: Arc<AtomicU64>,
    set: Mutex<Set>,
}

/// The servers running in the checkout, by program, with what admits a lookup.
#[derive(Default)]
struct Set {
    /// Whether the set closed for good, as the review ended in the window or the engine
    /// stopped, which admits nothing any more.
    closed: bool,
    /// Whether the reviewer revoked trust here, which keeps it denied here, whatever the log
    /// says, until a grant is recorded.
    vetoed: bool,
    running: HashMap<&'static str, Server>,
}

/// A language server in the set: its process, which only the set stops, and the client that
/// lookups lock to ask it.
struct Server {
    process: LanguageServer,
    client: Arc<Mutex<Client>>,
}

/// Trust as the owner found it, in the trust generation it holds in: the one it was read in,
/// or for a denial, the one the owner moved on to as it stopped the servers.
#[derive(Debug, Clone, Copy)]
pub(super) struct Reading {
    pub(super) trust: Trust,
    pub(super) generation: u64,
}

/// What the watch on the grant found.
#[derive(Debug, Clone, Copy)]
pub(super) enum Guarded {
    /// The set is closed for good, so the watch ends.
    Closed,
    /// No server runs, so nothing was read.
    Idle,
    /// The grant as read while a server ran.
    Read(Reading),
}

impl Servers {
    /// The owner of no server yet, sharing the window's trust `generation`.
    pub(super) fn new(generation: Arc<AtomicU64>) -> Self {
        Self {
            generation,
            set: Mutex::default(),
        }
    }

    /// Reads, with `read`, the trust in the checkout, as every snapshot that shows asks, in
    /// trust generation `epoch`; `on_disk` says whether the window shows the code the checkout
    /// holds rather than, say, an older revision.
    ///
    /// Once the set closed, or `epoch` no longer lasts, it reads nothing and returns `None`,
    /// since reading may wait for another writer of the review.
    /// Without the checkout's code on screen, every server stops, as no lookup needs one.
    pub(super) fn check(
        &self,
        epoch: u64,
        on_disk: bool,
        read: impl FnOnce() -> Trust,
    ) -> Option<Reading> {
        let mut set = self.set.lock();
        if set.closed || !self.lasts(epoch) {
            return None;
        }
        if !on_disk {
            set.stop_all();
        }
        Some(self.read(&mut set, read))
    }

    /// Reads, with `read`, the trust in the checkout while any server runs, as the window's
    /// watch on the grant does whatever shows, and a lookup once its server answered, whatever
    /// generation it was asked in.
    pub(super) fn guard(&self, read: impl FnOnce() -> Trust) -> Guarded {
        let mut set = self.set.lock();
        if set.closed {
            Guarded::Closed
        } else if set.running.is_empty() {
            Guarded::Idle
        } else {
            Guarded::Read(self.read(&mut set, read))
        }
    }

    /// Revokes trust here: vetoes it until a grant is recorded and stops every server, at once,
    /// whatever the log says and before the revocation is recorded.
    pub(super) fn revoke(&self) {
        let mut set = self.set.lock();
        set.vetoed = true;
        self.deny(&mut set);
    }

    /// Records a decision on trust with `record`, which returns the trust that applies after it,
    /// granting it when `trusted` says so and revoking it otherwise.
    ///
    /// A revocation took effect before, by [`Self::revoke`], whether or not it can be recorded,
    /// and only a recorded grant ends its veto.
    pub(super) fn decide<E>(
        &self,
        trusted: bool,
        record: impl FnOnce() -> Result<Trust, E>,
    ) -> Result<Trust, E> {
        let mut set = self.set.lock();
        let recorded = record();
        if trusted && recorded.is_ok() {
            set.vetoed = false;
        }
        recorded.map(|trust| {
            if set.closed || set.vetoed {
                Trust::Denied
            } else {
                trust
            }
        })
    }

    /// Hands a lookup of trust generation `epoch` the client of the server `program`, launching
    /// it with `launch` when none runs, while the trust that `read` reads applies.
    ///
    /// All under the lock, so whatever closes the set, finds trust denied or revokes it either
    /// comes first and is seen here, or waits for the launch, which only spawns the process, and
    /// stops what it launched.
    /// A closed set, or a lookup whose epoch no longer lasts, is refused before trust is read,
    /// which may wait for another writer of the review, and the epoch is asked for again after,
    /// since the window may move it on meanwhile.
    /// Trust found denied, as when vetoed here or the stored grant is gone or in another clone,
    /// refuses it as denied, in the generation the denial moved on to.
    /// The server is in the set before the lock is released, so whatever stops the servers
    /// finds it.
    pub(super) fn admit(
        &self,
        epoch: u64,
        program: &'static str,
        read: impl FnOnce() -> Trust,
        launch: impl FnOnce() -> Result<Launched, String>,
    ) -> Result<Arc<Mutex<Client>>, Unanswered> {
        let mut set = self.set.lock();
        if set.closed || !self.lasts(epoch) {
            return Err(Unanswered::Stale);
        }
        let reading = self.read(&mut set, read);
        if !reading.trust.granted() {
            return Err(Unanswered::Denied(reading.generation));
        }
        if !self.lasts(epoch) {
            return Err(Unanswered::Stale);
        }
        if let Some(server) = set.running.get(program) {
            return Ok(Arc::clone(&server.client));
        }
        let Launched { server, client } = launch().map_err(Unanswered::Failed)?;
        let client = Arc::new(Mutex::new(client));
        set.running.insert(
            program,
            Server {
                process: server,
                client: Arc::clone(&client),
            },
        );
        Ok(client)
    }

    /// Stops the server `program` whose client is `client`, unless another took its place, as
    /// once it can answer nothing more, so the next lookup launches another.
    pub(super) fn retire(&self, program: &'static str, client: &Arc<Mutex<Client>>) {
        let mut set = self.set.lock();
        if set
            .running
            .get(program)
            .is_some_and(|server| Arc::ptr_eq(&server.client, client))
            && let Some(server) = set.running.remove(program)
        {
            lsp::stop([server.process]);
        }
    }

    /// Closes the set for good, moves the trust generation on and stops every server, as the
    /// review ends in the window, what it was read from turns out replaced or the engine stops:
    /// nothing is admitted any more, whatever trust generation a lookup carries, and no answer
    /// from before lands.
    pub(super) fn close(&self) {
        let mut set = self.set.lock();
        set.closed = true;
        self.generation.fetch_add(1, Ordering::SeqCst);
        set.stop_all();
    }

    /// Whether trust generation `epoch` still lasts.
    fn lasts(&self, epoch: u64) -> bool {
        self.generation.load(Ordering::SeqCst) == epoch
    }

    /// Reads trust in `set` with `read`, unless it is vetoed there, and acts on a denial; a
    /// grant holds in the generation from before the read, which the window may move on
    /// meanwhile.
    fn read(&self, set: &mut Set, read: impl FnOnce() -> Trust) -> Reading {
        let before = self.generation.load(Ordering::SeqCst);
        let trust = if set.vetoed { Trust::Denied } else { read() };
        let generation = if trust.granted() {
            before
        } else {
            self.deny(set)
        };
        Reading { trust, generation }
    }

    /// Moves the trust generation on, so every lookup and reading asked before counts for
    /// nothing, then stops every server in `set`; returns the generation the denial holds in.
    fn deny(&self, set: &mut Set) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        set.stop_all();
        generation
    }
}

impl Set {
    /// Takes every server out of the set and stops it.
    fn stop_all(&mut self) {
        let running = std::mem::take(&mut self.running);
        lsp::stop(running.into_values().map(|server| server.process));
    }
}

impl Engine {
    /// The handle on `review`, with the review of its `checkout`, if it has code on disk, and
    /// the window's trust `generation`; made by the job that opens the review.
    pub(super) fn new(
        review: Review,
        checkout: Option<Review>,
        generation: Arc<AtomicU64>,
    ) -> Self {
        Self {
            parts: Arc::new(Parts {
                review,
                checkout,
                watch: Mutex::default(),
                servers: Servers::new(generation),
            }),
        }
    }
}

impl Drop for Parts {
    fn drop(&mut self) {
        let servers = std::mem::take(&mut self.servers.set.get_mut().running);
        let watch = self.watch.get_mut().close();
        // Stopping a server waits for its process and the watch for its thread, and the last
        // holder of the parts may be the UI thread; a job that stopped the engine left neither.
        if !servers.is_empty() || watch.is_some() {
            std::thread::spawn(move || {
                lsp::stop(servers.into_values().map(|server| server.process));
                // Moves the watch into the thread, which ends it after the servers.
                // ast-grep-ignore: no-explicit-drop
                drop(watch);
            });
        }
    }
}

impl Model {
    /// Queues `job` to run in the background in `lane` with the engine's parts, for `subject`,
    /// as [`Self::spawn`] does; nothing runs before the review opens or once the engine stopped.
    ///
    /// A job that finds what the review was read from replaced closes the language servers'
    /// owner for good before its outcome lands, so no lookup starts a server for the review in
    /// the meantime.
    pub(super) fn spawn_with(
        &mut self,
        lane: Lane,
        subject: Subject,
        job: impl FnOnce(&Parts) -> Outcome + Send + 'static,
    ) {
        let Some(engine) = &self.engine else {
            return;
        };
        let parts = Arc::clone(&engine.parts);
        self.spawn(lane, subject, move || {
            let outcome = job(&parts);
            if outcome.replaced().is_some() {
                parts.servers.close();
            }
            outcome
        });
    }

    /// Waits in the background for the working tree to change, with `waiting` alone, and hands
    /// it back with what it saw for the next wait.
    pub(super) fn wait_for_changes(&mut self, waiting: Waiting) {
        let Waiting(mut waiter) = waiting;
        self.effect(Effect::Spawn(Job::waiting(move || {
            let seen = waiter.wait();
            Completion {
                subject: Subject::Watch,
                outcome: Box::new(Outcome::Waited(Box::new(WaitedFor {
                    waited: seen,
                    problem: waiter.take_problem(),
                    waiting: Waiting(waiter),
                }))),
            }
        })));
    }

    /// Queues the job that closes the language servers' set for good, stopping them, and then
    /// stops watching the working tree, which ends the wait on it, as the review ends in this
    /// window.
    pub(super) fn unwatch(&mut self) {
        self.spawn_with(Lane::Own, Subject::Always(Because::Live), |parts| {
            parts.servers.close();
            parts.close_watch();
            Outcome::Unwatched
        });
    }

    /// Takes the engine and queues the job that stops it, closing the language servers' set
    /// for good and the watch, as the app quits; returns whether there was one to stop.
    ///
    /// The trust generation moves on, so no lookup queued before starts a server, even before
    /// the job closes the set; a job still running keeps the review, and a capture the watch,
    /// until it ends.
    pub(super) fn dispose_engine(&mut self) -> bool {
        self.moves.cancel();
        let Some(Engine { parts }) = self.engine.take() else {
            return false;
        };
        self.next_epoch();
        self.spawn(Lane::Own, Subject::Always(Because::Stop), move || {
            parts.servers.close();
            parts.close_watch();
            Outcome::Disposed
        });
        true
    }
}

impl Parts {
    /// Starts watching the working tree, keeping the watch unless the slot closed meanwhile,
    /// and returns what waits on it, which sees the watch closed if it was not kept, or why
    /// the tree cannot be watched.
    pub(super) fn watch(&self) -> Result<Waiting, crate::watch::WatchError> {
        let (watch, waiter) = Watch::start(self.review.ignore_rules())?;
        self.install(watch);
        Ok(Waiting(waiter))
    }

    /// Keeps `watch`, which started outside the lock, unless the slot closed meanwhile, when
    /// it is dropped here, on the job's thread.
    pub(super) fn install(&self, watch: Watch) {
        let mut slot = self.watch.lock();
        if !matches!(*slot, WatchSlot::Closed) {
            *slot = WatchSlot::Started(Arc::new(watch));
        }
        // A watch the closed slot refused drops on return, after the lock: parameters drop
        // after locals.
    }

    /// Closes the watch slot for good, as the review ends in the window or the engine stops,
    /// and drops the watch it kept outside the lock, on the job's thread.
    fn close_watch(&self) {
        let watch = self.watch.lock().close();
        // The watch waits for its thread as it drops, which the statement above left to happen
        // after the lock.
        // ast-grep-ignore: no-explicit-drop
        drop(watch);
    }
}

#[cfg(test)]
impl Model {
    /// The engine's parts, for a test to look into or to stand in for a language server.
    pub(super) fn parts(&self) -> &Parts {
        &self.engine.as_ref().expect("the review is open").parts
    }

    /// The engine's parts, held weakly, so a test can tell when the last holder let go of them
    /// and of the review they hold.
    #[cfg(target_os = "linux")]
    pub(super) fn weak_parts(&self) -> std::sync::Weak<Parts> {
        self.engine.as_ref().expect("the review is open").weak()
    }
}

#[cfg(test)]
impl Engine {
    /// The parts, held weakly; see [`Model::weak_parts`].
    #[cfg(target_os = "linux")]
    pub(super) fn weak(&self) -> std::sync::Weak<Parts> {
        Arc::downgrade(&self.parts)
    }
}

#[cfg(test)]
impl Servers {
    /// Puts the server `launched` in the set as `program`, as a lookup that launched it does,
    /// and returns its client as that lookup holds it.
    #[cfg(target_os = "linux")]
    pub(super) fn insert(&self, program: &'static str, launched: Launched) -> Arc<Mutex<Client>> {
        let Launched { server, client } = launched;
        let client = Arc::new(Mutex::new(client));
        let server = Server {
            process: server,
            client: Arc::clone(&client),
        };
        self.set.lock().running.insert(program, server);
        client
    }

    /// How many servers run.
    pub(super) fn len(&self) -> usize {
        self.set.lock().running.len()
    }
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use std::path::Path;

    use super::*;

    /// A process standing in for a language server in `dir`, which runs until it is stopped.
    fn stand_in(dir: &Path) -> Launched {
        LanguageServer::stand_in("cat", &[], dir).unwrap()
    }

    /// Whether the process `id` is gone, reaped.
    fn gone(id: u32) -> bool {
        !Path::new(&format!("/proc/{id}")).exists()
    }

    /// The owner of no server yet, in trust generation 0.
    fn servers() -> Servers {
        Servers::new(Arc::default())
    }

    /// Admits a lookup of trust generation `epoch` for `rust`, the stored grant applying as
    /// `trusted` says, launching a stand-in in `dir` unless one runs; returns the process it
    /// launched, if it did.
    fn admit(
        servers: &Servers,
        epoch: u64,
        trusted: bool,
        dir: &Path,
    ) -> Result<Option<u32>, Unanswered> {
        let mut launched = None;
        let launch = || {
            let server = stand_in(dir);
            launched = Some(server.server.process_id());
            Ok(server)
        };
        let read = || {
            if trusted {
                Trust::Granted
            } else {
                Trust::Denied
            }
        };
        servers.admit(epoch, "rust", read, launch)?;
        Ok(launched)
    }

    /// A revocation while a lookup launches a server, under the servers' lock, waits for the
    /// launch and stops the server it launched; the lookup refuses from then on.
    #[test]
    fn a_revocation_waits_for_a_server_starting_and_stops_it() {
        let dir = tempfile::tempdir().unwrap();
        let servers = Arc::new(servers());
        let (launching, launch_begun) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn({
            let servers = Arc::clone(&servers);
            let root = dir.path().to_owned();
            move || {
                let mut launched = None;
                let launch = || {
                    launching.send(()).unwrap();
                    released.recv().unwrap();
                    let server = stand_in(&root);
                    launched = Some(server.server.process_id());
                    Ok(server)
                };
                servers.admit(0, "rust", || Trust::Granted, launch).unwrap();
                launched.unwrap()
            }
        });

        // The revocation starts while the launch holds the lock, and cannot end before it.
        launch_begun.recv().unwrap();
        assert!(servers.set.try_lock().is_none(), "the launch holds no lock");
        let revoking = std::thread::spawn({
            let servers = Arc::clone(&servers);
            move || servers.revoke()
        });
        assert!(!revoking.is_finished(), "the revocation did not wait");
        release.send(()).unwrap();
        let process = worker.join().unwrap();
        revoking.join().unwrap();
        assert!(gone(process), "the server launched still runs");
        assert_eq!(servers.len(), 0);
        assert!(matches!(
            admit(&servers, 1, true, dir.path()),
            Err(Unanswered::Denied(2))
        ));
    }

    /// What the handshake test hears first: the server saying it got the handshake, or the
    /// handshake's end.
    enum Handshake {
        Heard,
        Ended(Result<(), String>),
    }

    /// A revocation while a server is in its handshake, which runs outside the servers' lock,
    /// stops it without waiting for the handshake, once the server, which ignores the end of
    /// its input, is killed after the exit deadline, and the handshake fails.
    ///
    /// The server says it got the handshake, then neither answers nor ends until it is killed,
    /// within ten minutes at the latest, so the handshake fails as stopped only when the
    /// revocation stops it while it waits.
    #[test]
    fn a_revocation_during_a_slow_handshake_waits_only_for_the_exit_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let heard = dir.path().join("heard");
        let made = std::process::Command::new("mkfifo").arg(&heard).status();
        assert!(made.unwrap().success());
        let servers = Arc::new(servers());
        let (event, events) = std::sync::mpsc::channel();
        std::thread::spawn({
            let servers = Arc::clone(&servers);
            let root = dir.path().to_owned();
            let heard = heard.to_str().unwrap().to_owned();
            let event = event.clone();
            move || {
                let script = r#"head -c 1 >/dev/null; : >"$1"; exec sleep 600"#;
                let launch = || {
                    LanguageServer::stand_in(
                        "timeout",
                        &["600", "sh", "-c", script, "sh", &heard],
                        &root,
                    )
                    .map_err(|err| err.to_string())
                };
                let shaken = servers
                    .admit(0, "rust", || Trust::Granted, launch)
                    .map_err(|err| format!("{err:?}"))
                    .and_then(|client| {
                        client
                            .lock()
                            .initialize(&root)
                            .map_err(|err| err.to_string())
                    });
                event.send(Handshake::Ended(shaken)).ok();
            }
        });
        std::thread::spawn(move || {
            // The server opens `heard` once it read the start of the handshake, and closes it.
            let mut heard = std::fs::File::open(heard).unwrap();
            std::io::Read::read_to_end(&mut heard, &mut Vec::new()).unwrap();
            event.send(Handshake::Heard).ok();
        });
        if let Handshake::Ended(shaken) = events.recv().unwrap() {
            panic!("the handshake ended before the server got it: {shaken:?}");
        }

        servers.revoke();
        let Handshake::Ended(shaken) = events.recv().unwrap() else {
            panic!("the server said it got the handshake twice");
        };
        assert!(
            shaken.is_err_and(|err| err.contains("stopped")),
            "the handshake fails"
        );
        assert_eq!(servers.len(), 0);
    }

    /// A revocation here stops every server and keeps trust denied here whatever is stored,
    /// recorded or not, until a grant is recorded; a grant stops none.
    #[test]
    fn a_revocation_vetoes_trust_until_a_grant_is_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let servers = servers();
        let granted = || Ok::<_, ()>(Trust::Granted);

        let first = admit(&servers, 0, true, dir.path()).unwrap().unwrap();
        servers.decide(true, granted).unwrap();
        assert_eq!(servers.len(), 1, "a grant stops none");

        // Another window's grant applies, and a revocation here, recorded or not, outweighs it.
        servers.revoke();
        assert!(gone(first));
        assert_eq!(servers.decide(false, granted), Ok(Trust::Denied));
        assert!(servers.decide(false, || Err::<Trust, _>(())).is_err());
        let current = servers.generation.load(Ordering::SeqCst);
        let read = servers.check(current, true, || Trust::Granted).unwrap();
        assert_eq!(read.trust, Trust::Denied);
        assert!(matches!(
            admit(&servers, read.generation, true, dir.path()),
            Err(Unanswered::Denied(_))
        ));

        // A grant recorded here ends the veto.
        assert_eq!(servers.decide(true, granted), Ok(Trust::Granted));
        let current = servers.generation.load(Ordering::SeqCst);
        let read = servers.check(current, true, || Trust::Granted).unwrap();
        assert_eq!(read.trust, Trust::Granted);
        assert!(
            admit(&servers, current, true, dir.path())
                .unwrap()
                .is_some()
        );
        servers.close();
    }

    /// Trust found denied, as another window revoked it, stops every server and moves the
    /// trust generation on before the reading returns, so a lookup asked before it is refused;
    /// once trust is granted again, a lookup launches a server of its own rather than using one
    /// from before.
    #[test]
    fn a_denial_leaves_no_server_from_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let servers = servers();
        let before = admit(&servers, 0, true, dir.path()).unwrap().unwrap();
        let read = servers.check(0, true, || Trust::Denied).unwrap();
        assert_eq!(read.trust, Trust::Denied);
        assert_eq!(
            read.generation, 1,
            "the denial holds in the next generation"
        );
        assert!(gone(before), "the server from before the denial runs");
        assert!(matches!(
            admit(&servers, 0, true, dir.path()),
            Err(Unanswered::Stale)
        ));

        let after = admit(&servers, 1, true, dir.path()).unwrap().unwrap();
        assert!(!gone(after));
        servers.close();
    }

    /// A lookup whose generation no longer lasts is refused before the stored grant is read,
    /// which may wait for another writer of the review; one whose generation moves on while it
    /// reads is refused after.
    #[test]
    fn admission_reads_the_grant_only_for_a_lookup_that_counts() {
        let servers = servers();
        let unread = || panic!("the stored grant is read");
        let launch = || panic!("a server launches");
        servers.generation.store(1, Ordering::SeqCst);
        let refused = servers.admit(0, "rust", unread, launch);
        assert!(
            matches!(refused, Err(Unanswered::Stale)),
            "an earlier generation"
        );

        let deciding = || {
            servers.generation.fetch_add(1, Ordering::SeqCst);
            Trust::Granted
        };
        let refused = servers.admit(1, "rust", deciding, launch);
        assert!(
            matches!(refused, Err(Unanswered::Stale)),
            "a decision meanwhile"
        );
        assert_eq!(servers.len(), 0);
    }

    /// The servers outlive the snapshots that show while the window shows the checkout's code,
    /// and stop once it shows code the checkout no longer holds; a reading that no longer
    /// counts reads nothing and stops none, and neither does one once the set closed.
    #[test]
    fn servers_run_while_the_checkouts_code_shows() {
        let dir = tempfile::tempdir().unwrap();
        let servers = servers();
        let granted = || Trust::Granted;
        let running = admit(&servers, 0, true, dir.path()).unwrap().unwrap();

        // Another capture of the checkout shows.
        servers.generation.store(1, Ordering::SeqCst);
        let read = servers.check(1, true, granted).unwrap();
        assert_eq!(read.trust, Trust::Granted);
        assert_eq!(read.generation, 1);
        assert!(!gone(running), "a capture stopped the server");

        // A late reading of a snapshot no longer on screen stops nothing.
        servers.generation.store(2, Ordering::SeqCst);
        let late = servers.check(1, false, || panic!("the stored grant is read"));
        assert!(late.is_none());
        assert!(!gone(running), "a late reading stopped the server");

        // An older revision shows: the servers stop, and the grant still applies.
        let read = servers.check(2, false, granted).unwrap();
        assert_eq!(read.trust, Trust::Granted);
        assert!(gone(running), "the server runs for an older revision");
        assert_eq!(servers.len(), 0);

        servers.close();
        assert!(
            servers
                .check(2, true, || panic!("the stored grant is read"))
                .is_none()
        );
    }
}
