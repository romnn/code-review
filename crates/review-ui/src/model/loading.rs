//! Loading states that show only once their work lasts, so quick work never flickers.
//!
//! A display with a loading state and a done state, such as the picker's `searching…` and its
//! count, shows its loading state only once the work has run for [`DELAY`].
//! Until then it keeps what it showed before, and a result that lands meanwhile replaces that
//! directly, so quick work shows nothing of its loading.
//! Once shown, the loading state stays at least [`SHOWN_AT_LEAST`], so it can be read, even
//! when the result lands sooner; a result after that replaces it as soon as it lands.
//!
//! The model follows every loading state after each update, and again at each deadline a timer
//! wakes it for, so a loading state shows on time without input and without a frame drawn
//! while it waits.

use std::time::{Duration, Instant};

use super::effects::{Because, Outcome, Subject};
use super::sync::{SyncStep, Tick};
use super::{Model, Phase, Step, Trust};

/// How long work runs before its loading state shows.
///
/// Work that ends within it, such as a search of a few thousand paths or a quick capture,
/// never shows its loading state; work a reviewer waits on noticeably shows it after a pause
/// short enough not to look stuck.
pub const DELAY: Duration = Duration::from_millis(300);

/// How long a loading state stays once shown, so it reads as a word rather than a flash.
pub const SHOWN_AT_LEAST: Duration = Duration::from_millis(500);

/// A display's loading state, which shows only once its work lasts.
#[derive(Debug, Clone)]
pub struct Loading<T> {
    /// When the running work started, while it runs.
    started: Option<Instant>,
    /// What the loading state says, while it shows.
    shown: Option<Shown<T>>,
}

/// What a loading state says, and since when it shows.
#[derive(Debug, Clone)]
struct Shown<T> {
    what: T,
    since: Instant,
}

impl<T> Default for Loading<T> {
    fn default() -> Self {
        Self {
            started: None,
            shown: None,
        }
    }
}

impl<T> Loading<T> {
    /// What the loading state says while it shows: what the work said last.
    #[must_use]
    pub fn shown(&self) -> Option<&T> {
        self.shown.as_ref().map(|shown| &shown.what)
    }

    /// Whether the loading state shows.
    #[must_use]
    pub fn shows(&self) -> bool {
        self.shown.is_some()
    }

    /// Whether the loading state still shows for its minimum time after its work ended.
    fn lingers(&self) -> bool {
        self.started.is_none() && self.shown.is_some()
    }

    /// Follows the work at `now`: `running` is what the loading state says while the work
    /// runs, `None` once it ended.
    ///
    /// Returns when the loading state changes next by the clock alone: when it shows, or when
    /// it may go.
    pub(super) fn follow(&mut self, running: Option<T>, now: Instant) -> Option<Instant> {
        let Some(what) = running else {
            self.started = None;
            let until = self.shown.as_ref()?.since + SHOWN_AT_LEAST;
            if now < until {
                return Some(until);
            }
            self.shown = None;
            return None;
        };
        let started = *self.started.get_or_insert(now);
        if let Some(shown) = &mut self.shown {
            shown.what = what;
            return None;
        }
        let due = started + DELAY;
        if now < due {
            return Some(due);
        }
        self.shown = Some(Shown { what, since: now });
        None
    }
}

/// What the bottom bar says the review is doing, while it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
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

/// The loading states of the displays the model shows; the picker keeps its own.
#[derive(Debug, Default)]
pub struct Loadings {
    /// What the bottom bar says the review is doing.
    pub activity: Loading<Activity>,
    /// The check of the review state, for the files pane and its header.
    pub checking: Loading<()>,
    /// The read of whether language servers may run in the checkout.
    pub trust: Loading<()>,
    /// The comparison of the selected file's images.
    pub decoding: Loading<()>,
    /// The lookup of the branch's pull request, for the overview.
    pub lookup: Loading<()>,
    /// What the status line says the work the reviewer started is doing.
    pub progress: Loading<String>,
    /// The deadline the last timer queued wakes the model at.
    wake: Option<Instant>,
}

impl Model {
    /// What the bottom bar says the review is doing, if anything: what git is busy with in a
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

    /// What the bottom bar says the review is doing, once that lasted: what it does now, which
    /// a job may move on between updates, or what it did last while the bar still says so for
    /// its minimum time.
    pub(crate) fn shown_activity(&self) -> Option<Activity> {
        let last = self.loading.activity.shown()?;
        Some(self.activity().unwrap_or(*last))
    }

    /// Whether a loading state still shows for its minimum time after its work ended.
    pub(super) fn loading_lingers(&self) -> bool {
        let Loadings {
            activity,
            checking,
            trust,
            decoding,
            lookup,
            progress,
            wake: _,
        } = &self.loading;
        activity.lingers()
            || checking.lingers()
            || trust.lingers()
            || decoding.lingers()
            || lookup.lingers()
            || progress.lingers()
            || self
                .picker
                .as_ref()
                .is_some_and(|picker| picker.search.lingers() || picker.preview.lingers())
    }

    /// Follows every loading state at `now`, and wakes the model with a timer when the next
    /// one changes by the clock alone.
    pub(super) fn follow_loading(&mut self, now: Instant) {
        let activity = self.activity();
        let checking = self.checking.is_some().then_some(());
        let trust = (self.trust == Trust::Checking).then_some(());
        let decoding = self.waits_for_comparison().then_some(());
        let lookup = self.pulls.running().then_some(());
        let progress = self.progress.clone();
        let loading = &mut self.loading;
        let mut next = [
            loading.activity.follow(activity, now),
            loading.checking.follow(checking, now),
            loading.trust.follow(trust, now),
            loading.decoding.follow(decoding, now),
            loading.lookup.follow(lookup, now),
            loading.progress.follow(progress, now),
        ]
        .into_iter()
        .flatten()
        .min();
        if let Some(picker) = &mut self.picker {
            let search = picker.search.follow(picker.searching.then_some(()), now);
            let preview = picker.preview.follow(picker.reads().then_some(()), now);
            next = next.into_iter().chain(search).chain(preview).min();
        }
        if let Some(next) = next.filter(|next| self.loading.wake != Some(*next)) {
            self.loading.wake = Some(next);
            self.after(
                next.saturating_duration_since(now),
                Subject::Always(Because::Clock),
                Outcome::Tick(Tick::Loading(next)),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Work that ends within the delay never shows its loading state, and asks for no frame
    /// once it ended.
    #[test]
    fn quick_work_never_shows() {
        let start = Instant::now();
        let mut loading = Loading::default();
        assert_eq!(loading.follow(Some(()), start), Some(start + DELAY));
        assert!(!loading.shows());

        // The work ends within the delay.
        let ended = start + DELAY / 2;
        assert_eq!(loading.follow(None, ended), None);
        assert!(!loading.shows());
        // The timer queued for the delay finds nothing to show.
        assert_eq!(loading.follow(None, start + DELAY), None);
        assert!(!loading.shows());
    }

    /// Work that lasts shows its loading state from the delay on, with what it says last, and
    /// keeps showing it for the minimum time after it ended.
    #[test]
    fn slow_work_shows_after_the_delay_and_for_the_minimum() {
        let start = Instant::now();
        let mut loading = Loading::default();
        loading.follow(Some(1), start);

        // The work runs past the delay: it shows, and says what the work says now.
        let shown = start + DELAY;
        assert_eq!(loading.follow(Some(2), shown), None);
        assert_eq!(loading.shown(), Some(&2));
        loading.follow(Some(3), shown + Duration::from_millis(10));
        assert_eq!(loading.shown(), Some(&3));

        // It ends at once after: what it said last stays until the minimum has passed.
        let ended = shown + Duration::from_millis(50);
        assert_eq!(loading.follow(None, ended), Some(shown + SHOWN_AT_LEAST));
        assert_eq!(loading.shown(), Some(&3));
        assert!(loading.lingers());
        assert_eq!(loading.follow(None, shown + SHOWN_AT_LEAST), None);
        assert_eq!(loading.shown(), None);
    }

    /// Work that ends long after its loading state showed replaces it at once.
    #[test]
    fn long_work_ends_at_once() {
        let start = Instant::now();
        let mut loading = Loading::default();
        loading.follow(Some(()), start);
        loading.follow(Some(()), start + DELAY);
        assert_eq!(loading.follow(None, start + Duration::from_secs(5)), None);
        assert!(!loading.shows());
    }

    /// The delay counts from the start of the work that runs now, not of work that ended
    /// before it; work that starts again while its loading state still shows keeps it shown.
    #[test]
    fn the_delay_counts_from_the_work_running_now() {
        let start = Instant::now();
        let mut loading = Loading::default();
        loading.follow(Some(()), start);
        loading.follow(None, start + Duration::from_millis(200));
        let again = start + Duration::from_millis(250);
        assert_eq!(loading.follow(Some(()), again), Some(again + DELAY));
        assert!(!loading.shows(), "nothing has run for the delay yet");

        loading.follow(Some(()), again + DELAY);
        loading.follow(None, again + DELAY + Duration::from_millis(10));
        loading.follow(Some(()), again + DELAY + Duration::from_millis(20));
        assert!(loading.shows(), "running again keeps it shown");
        assert!(!loading.lingers());
    }
}
