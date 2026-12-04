//! Loading states that show only once their work lasts, so quick work never flickers.
//!
//! A display that waits for work keeps what it showed before until the work has run for
//! [`DELAY`], so work that ends sooner shows nothing of its wait. Work that lasts shows its
//! loading state from then on. Either way, the result replaces whatever shows the moment it is
//! ready.
//! Some displays wait for one subject at a time, such as the file the picker's preview shows;
//! when the subject changes, the wait starts over, so a display never shows another subject's
//! wait.
//!
//! The model follows every loading state at the end of each update, with one sample of the
//! clock, and wakes itself with a timer for the next deadline, so a loading state shows on time
//! without input and without frames drawn while it waits.

use std::time::{Duration, Instant};

use super::buffer::Looking;
use super::compare::Pair;
use super::effects::{Because, Outcome, Subject};
use super::sync::{SyncStep, Tick};
use super::{Model, Phase, Quitting, Step, Trust};

/// How long work runs before its loading state shows.
///
/// Work that ends within it, such as a search of a few thousand paths or a quick capture,
/// never shows its loading state; work a reviewer waits on noticeably shows it after a pause
/// short enough not to look stuck.
pub(crate) const DELAY: Duration = Duration::from_millis(300);

/// A display's loading state, which shows only once its work has run for [`DELAY`].
#[derive(Debug, Clone)]
pub(crate) struct Loading<K> {
    /// What the display waits for, while the work runs.
    subject: Option<K>,
    /// When the work for that subject started, while it runs.
    started: Option<Instant>,
    /// Whether the loading state shows.
    shows: bool,
}

impl<K> Default for Loading<K> {
    fn default() -> Self {
        Self {
            subject: None,
            started: None,
            shows: false,
        }
    }
}

impl<K: PartialEq> Loading<K> {
    /// What the display shows it waits for, while its loading state shows.
    pub(crate) fn shown(&self) -> Option<&K> {
        self.subject.as_ref().filter(|_| self.shows)
    }

    /// Whether the loading state shows.
    pub(crate) fn shows(&self) -> bool {
        self.shows
    }

    /// Follows the work at `now`: `waiting` is what the display waits for while the work runs,
    /// `None` once it ended.
    ///
    /// Returns when the loading state shows, while that is still to come.
    pub(crate) fn follow(&mut self, waiting: Option<K>, now: Instant) -> Option<Instant> {
        let Some(subject) = waiting else {
            *self = Self::default();
            return None;
        };
        if self.subject.as_ref() != Some(&subject) {
            *self = Self {
                subject: Some(subject),
                started: Some(now),
                shows: false,
            };
        }
        let due = self.started? + DELAY;
        self.shows = now >= due;
        (!self.shows).then_some(due)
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
    /// A file the review did not change, opened from the picker, is read and highlighted, for
    /// the buffer with this id.
    OpeningFile(u64),
    /// The working tree is captured again, as the reviewer asked.
    Capturing,
    /// The selected file's versions are read and compared by path, for its data view.
    ReadingData,
}

/// The loading states of the displays the model shows; the picker keeps its own.
#[derive(Debug, Default)]
pub(crate) struct Loadings {
    /// What the bottom bar says the review does, and with it the files pane's checking.
    pub(crate) activity: Loading<()>,
    /// The decision on trust.
    pub(crate) trust: Loading<()>,
    /// The comparison of the selected file's images.
    pub(crate) decoding: Loading<Pair>,
    /// The first lookup of the branch's pull request, for the overview.
    pub(crate) lookup: Loading<()>,
    /// The work the reviewer started that runs, each piece waiting from its own start,
    /// whichever of them the status line says.
    pub(crate) progress: Vec<Loading<Progress>>,
    /// Whether a failure came since that work started, which the status line then shows
    /// instead.
    pub(crate) failed: bool,
    /// The deadline of the timer queued last, until it fires: every deadline is its work's
    /// start plus [`DELAY`], so a later wait never needs an earlier one.
    wake: Option<Instant>,
}

/// One pass over the loading states: the earliest deadline among them.
struct Pass {
    now: Instant,
    next: Option<Instant>,
}

impl Pass {
    /// Follows `loading` with what it waits for.
    fn follow<K: PartialEq>(&mut self, loading: &mut Loading<K>, waiting: Option<K>) {
        if let Some(due) = loading.follow(waiting, self.now) {
            self.next = Some(self.next.map_or(due, |next| next.min(due)));
        }
    }
}

impl Model {
    /// What the bottom bar says the review does, if anything: what git is busy with in a
    /// checkout keeps what shows, and says so instead.
    fn activity(&self) -> Option<Activity> {
        if matches!(self.phase, Phase::Loading) {
            return Some(Activity::Opening);
        }
        if let Some(step) = self.verification_step() {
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

    /// What the bottom bar says the review does, once that lasted.
    pub(crate) fn shown_activity(&self) -> Option<Activity> {
        self.activity().filter(|_| self.loading.activity.shows())
    }

    /// Every piece of the work the reviewer started that still runs, the one the status line
    /// says first ahead of the others.
    pub(super) fn running_work(&self) -> Vec<Progress> {
        let looking = self.looking_up.map(|looking| match looking {
            Looking::OnDisk => Progress::CheckingDisk,
            Looking::Definition => Progress::LookingUpDefinition,
        });
        let deciding = match self.trust {
            Trust::Checking { granting } => Some(Progress::Deciding { granting }),
            Trust::Granted | Trust::Denied => None,
        };
        [
            matches!(self.phase, Phase::Loading).then_some(Progress::Opening),
            self.verification_step().map(|_| Progress::Checking),
            self.sync.step().map(|_| Progress::Fetching),
            self.approving_committed()
                .then_some(Progress::ApprovingCommitted),
            deciding,
            looking,
            self.opening_unchanged
                .as_ref()
                .map(|opening| Progress::OpeningFile(opening.buffer)),
            self.live
                .as_ref()
                .is_some_and(super::live::Live::asked)
                .then_some(Progress::Capturing),
            self.reading_data().then_some(Progress::ReadingData),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// The file the status line says is opened, while it is.
    pub(crate) fn opening_path(&self) -> Option<&str> {
        self.opening_unchanged
            .as_ref()
            .map(|opening| opening.path.as_str())
    }

    /// The progress the status line shows: the first piece of running work that lasted,
    /// unless the app waits to quit or a failure came since the work started, which the status
    /// line says instead.
    pub(crate) fn shown_progress(&self) -> Option<Progress> {
        if self.loading.failed || self.quitting != Quitting::No {
            return None;
        }
        self.running_work().into_iter().find(|progress| {
            self.loading
                .progress
                .iter()
                .any(|work| work.shown() == Some(progress))
        })
    }

    /// Takes in the timer for the loading states' deadline `at`: the pass that ends the update
    /// follows them, and queues the next timer.
    pub(super) fn loading_woke(&mut self, at: Instant) {
        if self.loading.wake == Some(at) {
            self.loading.wake = None;
        }
    }

    /// Follows every loading state at `now`, and wakes the model with a timer when the next one
    /// shows by the clock alone.
    pub(super) fn follow_loading(&mut self, now: Instant) {
        let mut pass = Pass { now, next: None };
        if let Some(picker) = &mut self.picker {
            pass.follow(&mut picker.search, picker.searching.then_some(()));
            let reading = picker.reading_selected();
            pass.follow(&mut picker.preview, reading);
        }
        let activity = self.activity().map(drop);
        let deciding = self.trust.deciding().then_some(());
        let awaited = self.awaited_pair().cloned();
        // A pull request found once keeps showing while it is looked up again.
        let lookup = (self.pulls.running() && self.pulls.current().is_none()).then_some(());
        let running = self.running_work();
        let loading = &mut self.loading;
        pass.follow(&mut loading.activity, activity);
        pass.follow(&mut loading.trust, deciding);
        pass.follow(&mut loading.decoding, awaited);
        pass.follow(&mut loading.lookup, lookup);
        if running.is_empty() {
            loading.failed = false;
        }
        // Each piece of work waits from its own start, whichever the status line says; work
        // that ended drops out.
        let mut waits = std::mem::take(&mut loading.progress);
        for progress in running {
            let mut work = waits
                .iter()
                .position(|work| work.subject == Some(progress))
                .map(|found| waits.swap_remove(found))
                .unwrap_or_default();
            pass.follow(&mut work, Some(progress));
            loading.progress.push(work);
        }
        // A timer queued for that deadline or before it wakes the next pass in time.
        let Some(next) = pass.next else {
            return;
        };
        if loading.wake.is_some_and(|wake| wake <= next) {
            return;
        }
        loading.wake = Some(next);
        self.after(
            next.saturating_duration_since(now),
            Subject::Always(Because::Clock),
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

    /// Work that lasts shows its loading state once followed past the delay, and the moment it
    /// ends, the loading state goes.
    #[test]
    fn slow_work_shows_until_it_ends() {
        let start = Instant::now();
        let mut loading = Loading::default();
        loading.follow(Some(()), start);
        assert_eq!(loading.follow(Some(()), start + DELAY), None);
        assert!(loading.shows());
        assert_eq!(
            loading.follow(None, start + DELAY + Duration::from_millis(1)),
            None
        );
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

    /// Work that ends and runs again waits the delay again, counted from the new work.
    #[test]
    fn work_that_runs_again_waits_again() {
        let start = Instant::now();
        let mut loading = Loading::default();
        loading.follow(Some(()), start + DELAY);
        loading.follow(None, start + DELAY * 2);
        let again = start + DELAY * 3;
        assert_eq!(loading.follow(Some(()), again), Some(again + DELAY));
        assert!(!loading.shows());
    }
}
