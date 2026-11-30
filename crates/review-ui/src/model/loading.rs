//! Loading states that show only once their work lasts, so quick work never flickers.
//!
//! A display that waits for work keeps what it showed before until the work has run for
//! [`DELAY`], so work that ends sooner shows nothing of its wait: its result replaces what
//! showed before directly.
//! Work that lasts shows its loading state, which then stays at least [`SHOWN_AT_LEAST`], so it
//! reads as a word rather than a flash; the result, and everything that comes with it, replaces
//! it in one step once that time is over.
//! Each display waits for one subject at a time, such as the file the picker's preview shows;
//! when the subject changes, the wait starts over, so a display never shows another subject's
//! wait.
//!
//! The model follows every loading state at the end of each update, with one sample of the
//! clock, and wakes itself with a timer for the next deadline, so a loading state shows and
//! goes on time without input and without frames drawn while it waits.

use std::time::{Duration, Instant};

use super::compare::Pair;
use super::effects::{Because, Outcome, Subject as Completed};
use super::sync::{SyncStep, Tick};
use super::{Model, Phase, Step, Trust};
use crate::state::Mark;

/// How long work runs before its loading state shows.
///
/// Work that ends within it, such as a search of a few thousand paths or a quick capture,
/// never shows its loading state; work a reviewer waits on noticeably shows it after a pause
/// short enough not to look stuck.
pub(crate) const DELAY: Duration = Duration::from_millis(300);

/// How long a loading state stays once shown, so it reads as a word rather than a flash.
pub(crate) const SHOWN_AT_LEAST: Duration = Duration::from_millis(500);

/// What a display waits for: whether a later report is the same wait or another subject's.
pub(crate) trait Subject: Clone {
    /// Whether `other` continues the wait for `self`.
    fn same(&self, other: &Self) -> bool;
}

/// The picker's search, the trust decision and the pull request lookup: one wait each.
impl Subject for () {
    fn same(&self, (): &Self) -> bool {
        true
    }
}

/// The file the picker's preview shows.
impl Subject for String {
    fn same(&self, other: &Self) -> bool {
        self == other
    }
}

/// The pair of blobs the selected file's comparison shows.
impl Subject for Pair {
    fn same(&self, other: &Self) -> bool {
        self == other
    }
}

/// The bar says what the review does one step after another, all one wait.
impl Subject for Activity {
    fn same(&self, _: &Self) -> bool {
        true
    }
}

/// The status line says what the work the reviewer started does, one piece after another, all
/// one wait.
impl Subject for Progress {
    fn same(&self, _: &Self) -> bool {
        true
    }
}

/// A display's loading state, which shows only once its work lasts.
#[derive(Debug, Clone)]
pub(crate) struct Loading<K> {
    /// What the display waits for, or waited for while its loading state still shows.
    subject: Option<K>,
    /// When the running work started, while it runs.
    started: Option<Instant>,
    /// When the loading state became visible, while it shows.
    since: Option<Instant>,
    /// Whether the loading state still holds the result back, for its minimum time.
    holds: bool,
}

impl<K> Default for Loading<K> {
    fn default() -> Self {
        Self {
            subject: None,
            started: None,
            since: None,
            holds: false,
        }
    }
}

impl<K: Subject> Loading<K> {
    /// What the display shows it waits for, while its loading state shows.
    pub(crate) fn shown(&self) -> Option<&K> {
        self.subject.as_ref().filter(|_| self.since.is_some())
    }

    /// Whether the loading state shows.
    pub(crate) fn shows(&self) -> bool {
        self.since.is_some()
    }

    /// Whether the loading state shows for less than its minimum time, so the result waits.
    pub(crate) fn holds(&self) -> bool {
        self.holds
    }

    /// Follows the work at `now`: `waiting` is what the display waits for while the work runs,
    /// `None` once it ended.
    ///
    /// Returns when the loading state changes next by the clock alone: when it shows, or when
    /// its minimum time is over.
    pub(crate) fn follow(&mut self, waiting: Option<K>, now: Instant) -> Option<Instant> {
        match waiting {
            Some(subject) => {
                if !self.subject.as_ref().is_some_and(|old| old.same(&subject)) {
                    *self = Self::default();
                }
                self.subject = Some(subject);
                let started = *self.started.get_or_insert(now);
                if self.since.is_none() {
                    let due = started + DELAY;
                    if now < due {
                        return Some(due);
                    }
                    self.since = Some(now);
                }
            }
            None => self.started = None,
        }
        let until = self.since? + SHOWN_AT_LEAST;
        self.holds = now < until;
        if self.holds {
            return Some(until);
        }
        if self.started.is_none() {
            *self = Self::default();
        }
        None
    }
}

/// What the bottom bar says the review does, while it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Activity {
    /// The review opens.
    Opening,
    /// The review state is checked, at this step.
    Checking(Step),
    /// A fetch of the latest changes runs, at this step.
    Syncing(SyncStep),
    /// A review that follows the working tree may miss a change until a capture lands.
    Updating,
    /// The branch's pull request, which may move the base, is looked up.
    LookingUp,
}

/// What the work the reviewer started does, as the status line says it while it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Progress {
    /// The review opens.
    Opening,
    /// The review state is checked.
    Checking,
    /// The latest changes are fetched.
    Fetching,
    /// What the commits hold is approved.
    ApprovingCommitted,
    /// Trust is granted, or revoked.
    Deciding {
        /// Whether trust is granted.
        granting: bool,
    },
    /// An untrusted lookup checks that the disk holds what shows.
    CheckingDisk,
    /// A definition is looked up.
    LookingUpDefinition,
    /// The working tree is captured again, as the reviewer asked.
    Capturing,
}

/// The loading states of the displays the model shows; the picker keeps its own.
#[derive(Debug, Default)]
pub(crate) struct Loadings {
    /// What the bottom bar says the review does, and with it the files pane's checking.
    pub(crate) activity: Loading<Activity>,
    /// The decision on trust.
    pub(crate) trust: Loading<()>,
    /// The comparison of the selected file's images.
    pub(crate) decoding: Loading<Pair>,
    /// The first lookup of the branch's pull request, for the overview.
    pub(crate) lookup: Loading<()>,
    /// What the status line says the work the reviewer started does.
    pub(crate) progress: Loading<Progress>,
    /// The failure the status line said when the progress began to show, which the progress
    /// shows over; a failure after that shows over the progress.
    pub(crate) failure_before: Option<Instant>,
    /// Whether any loading state shows, so the front ends wait for it to settle.
    pub(crate) shows: bool,
    /// The deadline the timer queued last wakes the model at, until it fires.
    wake: Option<Instant>,
}

/// One pass over the loading states: the earliest deadline among them, and whether any shows.
struct Pass {
    now: Instant,
    next: Option<Instant>,
    shows: bool,
}

impl Pass {
    /// Follows `loading` with what it waits for.
    fn follow<K: Subject>(&mut self, loading: &mut Loading<K>, waiting: Option<K>) {
        if let Some(due) = loading.follow(waiting, self.now) {
            self.next = Some(self.next.map_or(due, |next| next.min(due)));
        }
        self.shows |= loading.shows();
    }
}

impl Model {
    /// What the bottom bar says the review does, if anything: what git is busy with in a
    /// checkout keeps what shows, and says so instead.
    fn activity(&self) -> Option<Activity> {
        if matches!(self.phase, Phase::Loading) {
            return Some(Activity::Opening);
        }
        if let Some(step) = self.checking().and_then(|checking| checking.step) {
            return Some(Activity::Checking(step));
        }
        if let Some(step) = self.sync.step() {
            return Some(Activity::Syncing(step));
        }
        let live = self.live.as_ref()?;
        if self.replaced.is_some() || live.busy().is_some() {
            return None;
        }
        if live.updating() {
            Some(Activity::Updating)
        } else {
            self.pulls.running().then_some(Activity::LookingUp)
        }
    }

    /// What the bottom bar says the review does, once that lasted: what it does now, which a
    /// job may move on between updates, or what it did last while the bar still says so for
    /// its minimum time.
    pub(crate) fn shown_activity(&self) -> Option<Activity> {
        let last = self.loading.activity.shown()?;
        Some(self.activity().unwrap_or(*last))
    }

    /// What the work the reviewer started does, if anything still runs.
    pub(crate) fn progress(&self) -> Option<Progress> {
        let committed = |mark: &Mark| matches!(mark, Mark::Committed { .. });
        Some(if matches!(self.phase, Phase::Loading) {
            Progress::Opening
        } else if self
            .checking
            .as_ref()
            .is_some_and(super::pending::Pending::verifying)
        {
            Progress::Checking
        } else if self.sync.step().is_some() {
            Progress::Fetching
        } else if self
            .marking
            .iter()
            .chain(self.queued_marks().map(|job| &job.mark))
            .any(committed)
        {
            Progress::ApprovingCommitted
        } else if let Trust::Checking { granting } = self.trust {
            Progress::Deciding { granting }
        } else if self.looking_up && self.trust_resumes.is_some() {
            Progress::CheckingDisk
        } else if self.looking_up {
            Progress::LookingUpDefinition
        } else if self.live.as_ref().is_some_and(super::live::Live::asked) {
            Progress::Capturing
        } else {
            return None;
        })
    }

    /// Takes in the timer for the loading states' deadline `at`: the pass that ends the update
    /// follows them, and queues the next timer.
    pub(super) fn loading_woke(&mut self, at: Instant) {
        if self.loading.wake == Some(at) {
            self.loading.wake = None;
        }
    }

    /// Follows every loading state at `now`, commits a result its loading state no longer
    /// holds back, and wakes the model with a timer when the next one changes by the clock
    /// alone.
    pub(super) fn follow_loading(&mut self, now: Instant) {
        let mut pass = Pass {
            now,
            next: None,
            shows: false,
        };
        if let Some(picker) = &mut self.picker {
            let searching = picker.searching && picker.landed.is_none();
            pass.follow(&mut picker.search, searching.then_some(()));
        }
        // A search's result replaces its count once its loading state is gone.
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.landed.is_some() && !picker.search.shows())
        {
            self.picker_landed();
        }
        if let Some(picker) = &mut self.picker {
            let reading = picker.reading_selected();
            pass.follow(&mut picker.preview, reading);
        }
        let activity = self.activity();
        let deciding = self.trust.deciding().then_some(());
        let awaited = self.awaited_pair().cloned();
        // A pull request found once keeps showing while it is looked up again.
        let lookup = (self.pulls.running() && self.pulls.current().is_none()).then_some(());
        let progress = self.progress();
        let loading = &mut self.loading;
        pass.follow(&mut loading.activity, activity);
        pass.follow(&mut loading.trust, deciding);
        pass.follow(&mut loading.decoding, awaited);
        pass.follow(&mut loading.lookup, lookup);
        pass.follow(&mut loading.progress, progress);
        if !loading.progress.shows() {
            loading.failure_before = self.failed_at;
        }
        loading.shows = pass.shows;
        // A timer already queued for an earlier deadline wakes the next pass in time.
        let Some(next) = pass.next else {
            return;
        };
        if loading.wake.is_some_and(|wake| wake <= next) {
            return;
        }
        loading.wake = Some(next);
        self.after(
            next.saturating_duration_since(now),
            Completed::Always(Because::Clock),
            Outcome::Tick(Tick::Loading(next)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Work that ends within the delay never shows its loading state, and asks for no wake
    /// once it ended.
    #[test]
    fn quick_work_never_shows() {
        let start = Instant::now();
        let mut loading = Loading::default();
        assert_eq!(loading.follow(Some(()), start), Some(start + DELAY));
        assert!(!loading.shows());

        // The work ends within the delay.
        assert_eq!(loading.follow(None, start + DELAY / 2), None);
        assert!(!loading.shows());
        // The timer queued for the delay finds nothing to show.
        assert_eq!(loading.follow(None, start + DELAY), None);
        assert!(!loading.shows());
    }

    /// Work that lasts shows its loading state from the moment it is followed past the delay,
    /// which a late timer makes later, and holds the result back for the minimum time after
    /// that moment.
    #[test]
    fn slow_work_shows_after_the_delay_and_for_the_minimum() {
        let start = Instant::now();
        let mut loading = Loading::default();
        loading.follow(Some(()), start);

        // The timer for the delay runs late: the loading state shows from then on.
        let shown = start + DELAY + Duration::from_millis(400);
        assert_eq!(
            loading.follow(Some(()), shown),
            Some(shown + SHOWN_AT_LEAST)
        );
        assert!(loading.holds());

        // The work ends at once after: the result waits until the minimum is over.
        let ended = shown + Duration::from_millis(50);
        assert_eq!(loading.follow(None, ended), Some(shown + SHOWN_AT_LEAST));
        assert!(loading.shows() && loading.holds());
        assert_eq!(loading.follow(None, shown + SHOWN_AT_LEAST), None);
        assert!(!loading.shows() && !loading.holds());
    }

    /// Work that ends long after its loading state showed is replaced at once.
    #[test]
    fn long_work_ends_at_once() {
        let start = Instant::now();
        let mut loading = Loading::default();
        loading.follow(Some(()), start);
        loading.follow(Some(()), start + DELAY);
        assert_eq!(loading.follow(None, start + Duration::from_secs(5)), None);
        assert!(!loading.shows());
    }

    /// Another subject starts the wait over, shown or not: the second file never inherits the
    /// first one's time, nor its loading state.
    #[test]
    fn another_subject_starts_over() {
        let start = Instant::now();
        let mut loading = Loading::default();
        loading.follow(Some("a.png".to_owned()), start);
        let other = start + DELAY / 2;
        assert_eq!(
            loading.follow(Some("b.png".to_owned()), other),
            Some(other + DELAY)
        );
        loading.follow(Some("b.png".to_owned()), other + DELAY);
        assert_eq!(loading.shown().map(String::as_str), Some("b.png"));

        let third = other + DELAY + Duration::from_millis(10);
        loading.follow(Some("c.png".to_owned()), third);
        assert!(!loading.shows(), "c.png waits its own delay");
    }

    /// The same subject keeps its wait: work that ends and runs again keeps the loading state
    /// shown, and a delay counts from the work that runs now.
    #[test]
    fn the_same_subject_keeps_its_wait() {
        let start = Instant::now();
        let mut loading = Loading::default();
        loading.follow(Some(()), start);
        loading.follow(None, start + DELAY / 2);
        let again = start + DELAY;
        assert_eq!(loading.follow(Some(()), again), Some(again + DELAY));

        loading.follow(Some(()), again + DELAY);
        loading.follow(None, again + DELAY + Duration::from_millis(10));
        loading.follow(Some(()), again + DELAY + Duration::from_millis(20));
        assert!(loading.shows(), "running again keeps it shown");
    }
}
