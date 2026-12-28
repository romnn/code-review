//! What the model asks of the front end that holds it, the one way a front end changes it, and
//! the one way the outcome of background work lands.
//!
//! The model never runs anything itself: background work, timers, the clipboard, the window
//! title and quitting are [`Effect`]s it queues while it changes.
//! A front end changes the model only through [`Driver::update`], and hands it what its jobs
//! and timers produced through [`Driver::complete`]; both run the model's after-update step and
//! hand back the effects queued meanwhile, so no change can skip it.
//! Once the app closes, only the second changes the model.
//!
//! A job or a timer hands back a [`Completion`]: what it produced, and the subject it was
//! computed for, which every job and timer must name when it starts.
//! [`Model::complete`] checks the subject against what shows, in one place, before the outcome
//! lands, so no handler ever sees an outcome computed for something that no longer shows.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use review_core::ObjectId;

use super::buffer::{Definition, Lookup, Unanswered};
use super::engine::Waiting;
use super::engine::{Guarded, Reading};
use super::live::{self, Captured, Missed, Replaced, WaitedFor};
use super::marks::{Marked, Refreshed, UnitCopied};
use super::pending::{Analyzed, Unverified, Verified};
use super::picker::{Found, PreviewText, Query, Unchanged};
use super::pool::{Lane, POOL, Pool};
use super::pulls::Looked;
use super::remember::ConfigSaved;
use super::sync::Tick;
use super::trust::Decided;
use super::{Model, Opened};
use crate::rows::FullText;
use crate::state::{SideKey, SyntaxKey};
use crate::syntax::{Resolved, SideSyntax};

/// What a background job or a timer hands back to the UI thread: what it produced, and what it
/// was computed for.
///
/// A front end hands it to [`Driver::complete`], which lands it only while its subject still
/// shows.
pub struct Completion {
    pub(super) subject: Subject,
    /// On the heap, so a timer's effect stays as small as the others.
    pub(super) outcome: Box<Outcome>,
}

/// Work the model wants done off the UI thread, such as git, analysis or a language server,
/// which a front end can only start in the background, never run in place:
///
/// ```compile_fail
/// fn run_in_place(job: review_ui::model::Job) -> review_ui::model::Completion {
///     job()
/// }
/// ```
pub struct Job {
    work: Box<dyn FnOnce() -> Completion + Send>,
    /// Where it runs, and how soon.
    lane: Lane,
    /// Whether it waits for something outside the app, which the model's tests run apart.
    #[cfg(test)]
    pub(super) waits: bool,
}

impl Job {
    /// `work`, as a job that runs in `lane`.
    pub(super) fn new(lane: Lane, work: impl FnOnce() -> Completion + Send + 'static) -> Self {
        Self {
            work: Box::new(work),
            lane,
            #[cfg(test)]
            waits: false,
        }
    }

    /// `work`, as a job that waits for something outside the app, such as the working tree
    /// changing, for as long as the app runs, on a thread of its own.
    pub(super) fn waiting(work: impl FnOnce() -> Completion + Send + 'static) -> Self {
        Self {
            work: Box::new(work),
            lane: Lane::Own,
            #[cfg(test)]
            waits: true,
        }
    }

    /// Runs the job in the background, in the app's pool or on a thread of its own as its lane
    /// says, and hands its completion to `deliver` there, which passes it on to
    /// [`Driver::complete`] on the UI thread.
    pub fn start(self, deliver: impl FnOnce(Completion) + Send + 'static) {
        self.start_on(&POOL, deliver);
    }

    /// Runs the job in `pool`, or on a thread of its own as its lane says, as [`Self::start`]
    /// runs it in the app's pool.
    pub(super) fn start_on(self, pool: &Pool, deliver: impl FnOnce(Completion) + Send + 'static) {
        let Self { work, lane, .. } = self;
        pool.start(lane, move || deliver(work()));
    }

    /// Where the job runs.
    #[cfg(test)]
    pub(super) fn lane(&self) -> Lane {
        self.lane
    }

    /// Runs the job in place, as the model's tests do in the order they pick.
    #[cfg(test)]
    pub(super) fn run(self) -> Completion {
        (self.work)()
    }
}

/// What a job or a timer was computed for, which must still show when it ends for its outcome
/// to land.
///
/// Every job and timer names its subject when it starts.
/// One whose outcome lands whatever changed meanwhile says so, and why, as [`Self::Always`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Subject {
    /// Lands whatever changed while the job ran, for the reason given.
    Always(Because),
    /// The open picker's search with this generation, while it is the picker's newest.
    Search(u64),
    /// The open picker with this identity.
    Picker(u64),
    /// A definition lookup from this buffer of this snapshot, while the trust generation it
    /// started in lasts, or for trust it found denied, the one the owner moved on to.
    Lookup(Lookup),
    /// The snapshot with this generation, while it shows; see [`Model::shown`].
    Shown(u64),
    /// The watch on the working tree, a watch that started or a change it saw, while the
    /// review goes on in the window: neither its log nor its checkout replaced, nor the engine
    /// stopping, so a late one arms no wait and no capture.
    Watch,
}

/// Why an outcome lands whatever changed while its job ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Because {
    /// It opens the review, before which nothing showed, or brings what the pending view of
    /// the opened review waits for, which checks for itself that it still shows.
    Opening,
    /// It reports a save, of a mark, a decision on trust, the folded folders or a setting,
    /// which is always recorded: a failure must reach the reviewer, and quitting waits for it.
    Save,
    /// It brings the review's history up to date, which only adds what is newer.
    Refresh,
    /// It fills caches keyed by blob, whose content an object ID never lets go stale.
    Content,
    /// It lays out the selected diff's rows off the UI thread, checking its full request key
    /// before landing and at publication.
    Layout,
    /// It only marks the passing of time, for what shows how long ago something happened or
    /// that something runs.
    Clock,
    /// It follows the working tree: a capture, the time for the next one, a lookup of the
    /// branch's pull request, or the end of the watch; a capture checks for itself which
    /// snapshot it was compared with, and a lookup which branch it asked about.
    Live,
    /// It cleans up reviews other than the one in the window.
    Upkeep,
    /// It stops the engine as the app quits, which quitting waits for.
    Stop,
    /// It reads trust in the engine's language servers' owner, or revokes it there, which
    /// stops the servers whatever shows: what it read lands only in the trust generation it
    /// holds in (see the `trust` module), and the watch on the grant arms its next wake.
    Trust,
}

/// What a job or a timer produced.
pub(super) enum Outcome {
    /// The review opened, or why it could not.
    Opened(Result<Box<Opened>, String>),
    /// The analysis of the pending view's revision.
    Analyzed(Box<Analyzed>),
    /// The history replayed behind the pending view, or why it could not be read.
    Replayed(Result<(), Unverified>),
    /// The review verified behind the pending view, or why it could not be, by the count of
    /// confirmed captures asked for when it was.
    Verified(Result<Box<Verified>, Unverified>, u64),
    /// File texts read in the background.
    TextsRead(TextsRead),
    /// One file's highlights, made in the background.
    Highlighted(Highlighted),
    /// A large selected file or folder diff laid out in the background.
    LaidOut(Box<super::selected::LaidOut>),
    /// An image comparison, a terminal PDF render failure, or a discarded render.
    Compared(Option<Box<super::compare::CompareResult>>),
    /// A PDF read, including terminal failures for pairs the reviewer moved past.
    PdfRead(Option<Box<super::pages::ReadPdf>>),
    /// A data file's versions, read and compared by path, or nothing once the selected file
    /// showed another pair before the job ended.
    DataRead(Option<Box<super::data::DataRead>>),
    /// A mark saved or refused.
    Marked(Marked),
    /// A decision on trust recorded, or why it could not be.
    Decided(Decided),
    /// The capture of a unit ID to copy recorded, or why it could not be.
    Copied(UnitCopied),
    /// Whether tools may run on the snapshot on screen, read in the background, unless the
    /// reading no longer counted.
    TrustRead(Option<Reading>),
    /// Trust revoked in the engine's language servers' owner, its servers stopped, ahead of
    /// the decision's record, whose outcome says so.
    Revoked,
    /// What the watch on the grant found, whatever shows.
    Guarded(Guarded),
    /// A fetch of the latest changes.
    Refreshed(Refreshed),
    /// The folded folders saved, or why not.
    FoldersSaved(Result<(), review_core::Error>),
    /// An edit of the configuration file saved, or why not.
    ConfigSaved(ConfigSaved),
    /// Whether the disk holds what shows, as an untrusted lookup asks before the trust question.
    OnDisk(Result<(), Unanswered>),
    /// Where a definition is, or why the lookup found none.
    Definition(Result<Definition, Unanswered>),
    /// What a picker's search found.
    Found(Found),
    /// The text of a file that the content search's preview needs.
    PreviewText(PreviewText),
    /// A file the review did not change, read to open as a buffer.
    Unchanged(Unchanged),
    /// Typing paused in the content search, so its search can start.
    Paused(Query),
    /// A tick of the clock, for what shows the time.
    Tick(Tick),
    /// The watch on the working tree started, with what waits on it, or why it could not.
    Watching(Result<Box<Waiting>, String>),
    /// The working tree changed, or the watch ended.
    Waited(Box<WaitedFor>),
    /// A capture of the working tree, or why it shows nothing new.
    Captured(Result<Box<Captured>, Missed>),
    /// The annotation job ended for its prepared diff.
    Moves(Box<super::live::MoveResult>),
    /// A published analysis was offered to the cache.
    MovesCached,
    /// A lookup of the checked-out branch's pull request.
    PullRequest(Box<Looked>),
    /// The watch on the working tree stopped.
    Unwatched,
    /// The reviews nobody has open were cleaned up.
    CleanedUp(review_core::CleanedUp),
    /// The engine stopped, as the app quits.
    Disposed,
}

impl Outcome {
    /// What the job found replaced of what the review was read from, which ends the review:
    /// the job's worker closes the language servers for good as it finds it, and the window
    /// ends the review whatever shows.
    pub(super) fn replaced(&self) -> Option<Replaced> {
        match self {
            Self::Captured(Err(Missed::Replaced(replaced)))
            | Self::Replayed(Err(Unverified::Replaced(replaced)))
            | Self::Verified(Err(Unverified::Replaced(replaced)), _)
            | Self::OnDisk(Err(Unanswered::Replaced(replaced)))
            | Self::Definition(Err(Unanswered::Replaced(replaced))) => Some(*replaced),
            Self::Marked(marked) => marked.replaced(),
            Self::Copied(copied) => copied.recorded.as_ref().err().and_then(live::replaced),
            Self::Refreshed(refreshed) => refreshed.replaced(),
            _ => None,
        }
    }
}

/// File texts read in the background, by blob.
pub(super) struct TextsRead {
    /// The blobs asked for, which are no longer being read.
    pub(super) asked: Vec<ObjectId>,
    pub(super) texts: HashMap<ObjectId, Arc<FullText>>,
    /// Whether it is the urgent read of the selected file's text, which claims nothing,
    /// rather than a read of other files'.
    pub(super) urgent: bool,
}

/// The versions of one file, highlighted in the background.
pub(super) struct Highlighted {
    /// The job that made it, which its landing retires.
    pub(super) job: super::highlights::JobId,
    /// Whether the job was cancelled, which leaves what it made possibly partial.
    pub(super) cancelled: bool,
    /// The syntax each version resolved to, plain for binary and oversized ones.
    pub(super) resolved: HashMap<SideKey, Resolved>,
    /// The highlights made, by blob and syntax; a version that resolved to highlights already
    /// made, or to plain, has none here.
    pub(super) syntax: HashMap<SyntaxKey, Arc<SideSyntax>>,
}

/// One thing the model asks of its front end.
pub enum Effect {
    /// Runs the job in the background and hands its completion to [`Driver::complete`] on the
    /// UI thread; see [`Job::start`].
    Spawn(Job),
    /// Hands the completion to [`Driver::complete`] after the delay, as a timer: the tree
    /// cursor's rest before a previewed diff is built, the content search's pause for typing,
    /// or a tick of the clock for what shows the time.
    After(Duration, Completion),
    /// Puts the text on the clipboard.
    Copy(String),
    /// Puts the text in the primary selection, which the middle button pastes on Linux.
    CopyPrimary(String),
    /// Sets the window title.
    Title(String),
    /// Scrolls the cheat sheet or the overview, which the front end lays out and scrolls
    /// itself.
    ScrollSheet(SheetStep),
    /// Toggles full screen.
    Fullscreen,
    /// Quits the app; the model queues it once everything the reviewer did is saved.
    Quit,
    /// A diagnostic for the developer, such as why the review could not be opened.
    Log(String),
}

impl std::fmt::Debug for Effect {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(_) => formatter.write_str("Spawn"),
            Self::After(delay, _) => formatter.debug_tuple("After").field(delay).finish(),
            Self::Copy(text) => formatter.debug_tuple("Copy").field(text).finish(),
            Self::CopyPrimary(text) => formatter.debug_tuple("CopyPrimary").field(text).finish(),
            Self::Title(title) => formatter.debug_tuple("Title").field(title).finish(),
            Self::ScrollSheet(step) => formatter.debug_tuple("ScrollSheet").field(step).finish(),
            Self::Fullscreen => formatter.write_str("Fullscreen"),
            Self::Quit => formatter.write_str("Quit"),
            Self::Log(message) => formatter.debug_tuple("Log").field(message).finish(),
        }
    }
}

/// How far the cheat sheet or the overview scrolls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SheetStep {
    /// By lines of its text, down when positive.
    Lines(i32),
    /// By half its height, down when positive.
    HalfPages(i32),
}

/// What one update returned, and the effects it queued, which the front end must run.
#[must_use = "the effects must run, or background work and timers are lost"]
pub struct Updated<R> {
    /// What the change returned, or `None` once the app closes, when it did not run.
    pub value: Option<R>,
    /// The effects queued by the change and the after-update step, in order.
    pub effects: Vec<Effect>,
}

/// The model as a front end holds it: read freely, changed by the reviewer only through
/// [`Self::update`], which takes nothing once the app closes, and by its background work and
/// timers through [`Self::complete`].
pub struct Driver {
    model: Model,
}

impl Driver {
    /// Holds `model` for a front end.
    #[must_use]
    pub fn new(model: Model) -> Self {
        Self { model }
    }

    /// The model, to read and draw.
    #[must_use]
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// Publishes the input targets that the front end has shown.
    pub fn present(&mut self, frame: super::PresentedFrame) {
        if !self.model.quitting.over() {
            self.model.present(frame);
        }
    }

    /// Changes the model with `change`, then runs its after-update step (which saves the
    /// folded folders when they changed), and returns what `change` returned with every effect
    /// queued since the last update.
    ///
    /// Once everything is saved for quitting and the engine stops, `change` does not run and
    /// nothing is returned: no key, click or anything else the reviewer does acts any more,
    /// since nothing it changes would be saved.
    pub fn update<R>(&mut self, change: impl FnOnce(&mut Model) -> R) -> Updated<R> {
        self.update_at(Instant::now(), change)
    }

    /// [`Self::update`], with the clock reading `now` for the loading states, as the model's
    /// tests hand the time in.
    pub(super) fn update_at<R>(
        &mut self,
        now: Instant,
        change: impl FnOnce(&mut Model) -> R,
    ) -> Updated<R> {
        if self.model.quitting.over() {
            return Updated {
                value: None,
                effects: Vec::new(),
            };
        }
        let value = change(&mut self.model);
        let effects = self.model.after_update(now);
        Updated {
            value: Some(value),
            effects,
        }
    }

    /// Hands the model what a job or a timer handed back, which lands only while what it was
    /// computed for still shows, even once the app closes, since quitting waits for the engine's
    /// job to stop it; returns every effect queued since the last update.
    pub fn complete(&mut self, completion: Completion) -> Vec<Effect> {
        self.complete_at(Instant::now(), completion)
    }

    /// [`Self::complete`], with the clock reading `now` for the loading states, as the model's
    /// tests hand the time in.
    pub(super) fn complete_at(&mut self, now: Instant, completion: Completion) -> Vec<Effect> {
        self.model.complete(completion);
        self.model.after_update(now)
    }
}

impl Model {
    /// Queues `job` to run in the background in `lane`, for `subject`; its outcome lands on
    /// the UI thread while `subject` still shows.
    pub(super) fn spawn(
        &mut self,
        lane: Lane,
        subject: Subject,
        job: impl FnOnce() -> Outcome + Send + 'static,
    ) {
        // From the moment the job is queued, so the trace shows its wait for a worker too.
        let span = tracing::info_span!("job", ?lane, ?subject);
        self.effects
            .push(Effect::Spawn(Job::new(lane, move || Completion {
                subject,
                outcome: Box::new(span.in_scope(job)),
            })));
    }

    /// Queues `outcome` to land on the UI thread after `delay`, while `subject` still shows.
    pub(super) fn after(&mut self, delay: Duration, subject: Subject, outcome: Outcome) {
        self.effects.push(Effect::After(
            delay,
            Completion {
                subject,
                outcome: Box::new(outcome),
            },
        ));
    }

    /// Queues `effect`.
    pub(super) fn effect(&mut self, effect: Effect) {
        self.effects.push(effect);
    }

    /// Takes in what a job or a timer handed back: its end stops what marks it as running,
    /// and its outcome lands only while the subject it was computed for still shows.
    #[tracing::instrument(skip_all, fields(subject = ?completion.subject))]
    pub(super) fn complete(&mut self, completion: Completion) {
        let Completion { subject, outcome } = completion;
        self.ended(&outcome);
        if self.still_shows(subject, &outcome) {
            self.land(*outcome);
        }
    }

    /// Stops what marks the job of `outcome` as running, whether or not its outcome lands.
    fn ended(&mut self, outcome: &Outcome) {
        match outcome {
            Outcome::TextsRead(read) => {
                self.highlighting = self.highlighting.saturating_sub(1);
                if read.urgent {
                    self.urgent_text.reading = false;
                } else {
                    self.requested.finish(&read.asked);
                    self.reading_texts = false;
                }
            }
            Outcome::Unchanged(unchanged) => {
                self.highlighting = self.highlighting.saturating_sub(1);
                // Only the newest open's own read ends its wait.
                if self
                    .opening_unchanged
                    .as_ref()
                    .is_some_and(|opening| opening.buffer == unchanged.buffer)
                {
                    self.opening_unchanged = None;
                }
            }
            Outcome::Compared(_) => self.images.ended(),
            Outcome::PdfRead(_) => self.pdfs.ended(),
            Outcome::DataRead(_) => self.data.ended(),
            Outcome::Marked(_) | Outcome::Decided(_) | Outcome::Copied(_) => {
                self.saving = false;
            }
            Outcome::Refreshed(_) => self.sync.step.set(None),
            Outcome::FoldersSaved(_) => self.folders.saving = false,
            Outcome::ConfigSaved(_) => self.config_saving = false,
            Outcome::OnDisk(_) | Outcome::Definition(_) => self.looking_up = None,
            // The opening ends when the review shows; a picker searches until its newest search
            // lands, and reads a preview until that picker takes the text in; every highlight job
            // lands, and its landing retires it; a reading of trust that no longer counts leaves
            // the trust to whatever moved the trust generation on.
            Outcome::Opened(_)
            | Outcome::Analyzed(_)
            | Outcome::Replayed(_)
            | Outcome::Verified(..)
            | Outcome::Highlighted(_)
            | Outcome::LaidOut(_)
            | Outcome::TrustRead(_)
            | Outcome::Revoked
            | Outcome::Guarded(_)
            | Outcome::Found(_)
            | Outcome::PreviewText(_)
            | Outcome::Paused(_)
            | Outcome::Tick(_)
            | Outcome::Watching(_)
            | Outcome::Waited(_)
            | Outcome::Captured(_)
            | Outcome::Moves(_)
            | Outcome::MovesCached
            | Outcome::CleanedUp(_)
            | Outcome::PullRequest(_)
            | Outcome::Unwatched
            | Outcome::Disposed => {}
        }
    }

    /// Whether `subject` still shows for `outcome`; an outcome that ends the review lands
    /// whatever shows.
    fn still_shows(&self, subject: Subject, outcome: &Outcome) -> bool {
        if outcome.replaced().is_some() {
            return true;
        }
        match subject {
            Subject::Always(_) => true,
            Subject::Search(generation) => self.picker_generation() == Some(generation),
            Subject::Picker(id) => self.picker.as_ref().is_some_and(|picker| picker.id == id),
            Subject::Lookup(lookup) => {
                let shown = self.buffer.as_ref().map(|buffer| (buffer.id, self.shown));
                if shown != Some((lookup.buffer, lookup.shown)) {
                    return false;
                }
                // Trust was decided or denied during the lookup, even if granted again since:
                // its answer says nothing, unless it is the denial the lookup found itself,
                // which lands only in the generation the owner moved on to as it found it.
                self.epoch() == lookup.epoch
                    || matches!(outcome, Outcome::Definition(Err(Unanswered::Denied(_))))
            }
            Subject::Shown(generation) => self.snapshot.is_some() && self.shown == generation,
            Subject::Watch => self.replaced.is_none() && !self.quitting.over(),
        }
    }

    /// Lands `outcome`, whose subject still shows.
    fn land(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Opened(opened) => self.offer_opened(opened),
            Outcome::Analyzed(analyzed) => self.analyzed(*analyzed),
            Outcome::Replayed(replayed) => self.replayed(replayed),
            Outcome::Verified(verified, request) => self.verified(verified, request),
            Outcome::TextsRead(read) => self.texts_read(read),
            Outcome::Highlighted(highlighted) => self.highlighted(highlighted),
            Outcome::LaidOut(laid_out) => self.laid_out_selected(*laid_out),
            Outcome::Compared(compared) => self.compared(compared.map(|compared| *compared)),
            Outcome::PdfRead(read) => self.pdf_read(read.map(|read| *read)),
            Outcome::DataRead(read) => self.data_read(read.map(|read| *read)),
            Outcome::Marked(marked) => self.marked(marked),
            Outcome::Decided(decided) => self.decided(decided),
            Outcome::Copied(copied) => self.unit_copied(copied),
            Outcome::TrustRead(reading) => {
                if let Some(reading) = reading {
                    self.take_reading(reading);
                }
            }
            Outcome::Guarded(guarded) => self.guarded(guarded),
            Outcome::Refreshed(refreshed) => self.refreshed(refreshed),
            Outcome::FoldersSaved(saved) => self.folders_saved(saved),
            Outcome::ConfigSaved(saved) => self.config_saved(saved),
            Outcome::OnDisk(checked) => self.checked_on_disk(checked),
            Outcome::Definition(found) => self.definition_found(found),
            Outcome::Found(found) => self.picker_found(found),
            Outcome::PreviewText(text) => self.preview_read(text),
            Outcome::Unchanged(unchanged) => self.unchanged_read(unchanged),
            Outcome::Paused(query) => self.search_picker(query),
            Outcome::Tick(tick) => self.ticked(tick),
            Outcome::Watching(started) => self.watching(started),
            Outcome::Waited(waited) => self.waited(*waited),
            Outcome::Captured(captured) => self.captured(captured),
            Outcome::Moves(result) => self.moves_finished(*result),
            Outcome::PullRequest(looked) => self.looked_up(*looked),
            Outcome::Revoked => self.revoked(),
            Outcome::MovesCached | Outcome::Unwatched => {}
            Outcome::CleanedUp(cleaned) => {
                for review in cleaned.expired {
                    self.effect(Effect::Log(format!(
                        "removed the review {review}, which nobody opened for as long as reviews \
                         are kept"
                    )));
                }
                for problem in cleaned.problems {
                    self.effect(Effect::Log(format!(
                        "could not clean up a saved review: {}",
                        super::live::causes(&problem)
                    )));
                }
            }
            Outcome::Disposed => self.closed(),
        }
    }
}
