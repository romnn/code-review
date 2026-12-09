//! Trust: whether tools that run the code under review, such as language servers, may run in
//! the checkout, read and decided in the background.
//!
//! Only a review of the working tree has code on disk to run tools in.
//! The review of its checkout holds the one grant, which covers whatever the checkout holds
//! after later edits and branch switches until it is revoked
//! ([`review_core::Review::checkout_review`]).
//! The window shows one [`Trust`]: [`Trust::Checking`] while a decision is under way, during
//! which nothing starts, then denied or granted; only the decision's outcome ends it.
//! A reading keeps the trust shown until it lands, so the status line never loses it while a
//! snapshot's trust is read again: the owner admits a lookup only while the stored grant
//! still applies, whatever the window shows meanwhile.
//! A decision goes through the save queue the marks use, and quitting waits for it; once the
//! app waits to quit, it takes no new one.
//! One decision at most is under way, since trust is being checked until it is recorded, and
//! the save queue keeps the snapshot on screen meanwhile.
//! A revocation takes effect at the key press all the same: a job of its own revokes trust in
//! the owner, which stops every server, and only then joins the save queue to be recorded.
//! Every snapshot that shows, by a capture or `R`, has its trust read again, and every
//! [`RECONCILE`] while the review is open with a checkout, the owner reads the grant if a
//! server runs, whatever shows, so a revocation in another window or another clone at the
//! checkout's path stops this window's servers within that time.
//!
//! The engine's [`Servers`](super::engine::Servers) own the language servers.
//! Wherever trust is found denied there, by a reading, a lookup, the watch on the grant or a
//! revocation, every server stops and the trust generation moves on in that same operation,
//! before the window hears of it, and every server stops once the window shows code the
//! checkout no longer holds.
//! A revocation in this window keeps trust denied in the owner, whatever the log says, until
//! a grant is recorded.
//!
//! The trust generation is one counter that the window and the owner share.
//! The window moves it on with every decision, every other snapshot that shows, the end of the
//! review in the window and the quit, and the owner with every denial it finds.
//! A reading or a lookup's answer lands only in the generation it holds in: the one it was
//! asked in, or for a denial, the one the owner moved on to as it found it.

use std::sync::atomic::Ordering;

use review_core::{Review, ReviewTarget};

use super::effects::{Because, Outcome, Subject};
use super::engine::{Guarded, Parts, Reading};
use super::live::RECONCILE;
use super::marks::Save;
use super::pool::Lane;
use super::sync::Tick;
use super::{Effect, Model, Overlay};

/// Whether tools may run in the checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// Being decided in the background; nothing starts meanwhile.
    Checking {
        /// Whether the decision grants trust, rather than revoking it.
        granting: bool,
    },
    /// No tool that runs the code may start.
    Denied,
    /// Tools may run in the checkout until the grant is revoked.
    Granted,
}

impl Trust {
    /// Whether tools may run.
    #[must_use]
    pub fn granted(self) -> bool {
        self == Self::Granted
    }

    /// Whether a decision is under way.
    #[must_use]
    pub fn deciding(self) -> bool {
        matches!(self, Self::Checking { .. })
    }
}

/// A decision on trust, queued with the marks.
pub(crate) struct Decision {
    /// Whether it grants trust, rather than revoking it.
    trusted: bool,
}

/// A decision on trust recorded, or why it could not be.
pub(super) struct Decided {
    decision: Decision,
    /// The trust that applies once it is recorded.
    trust: Result<Trust, review_core::Error>,
}

/// Whether tools may run in the checkout whose review is `checkout`; denied without one, or
/// when its log cannot be read.
pub(super) fn trust_of(checkout: Option<&Review>) -> Trust {
    if checkout.is_some_and(|checkout| checkout.trusted().unwrap_or_default()) {
        Trust::Granted
    } else {
        Trust::Denied
    }
}

/// Records `decision` and reads the trust that applies after it, under the servers' lock; a
/// revocation stops every server first, recorded or not (see
/// [`Servers::decide`](super::engine::Servers::decide)); runs in the background.
fn record(parts: &Parts, decision: Decision) -> Decided {
    let checkout = parts.checkout.as_ref();
    let trust = parts.servers.decide(decision.trusted, || {
        let checkout = checkout.ok_or_else(|| {
            review_core::Error::InvalidTarget("this review has no code on disk".to_owned())
        })?;
        checkout.set_trusted(decision.trusted)?;
        Ok(trust_of(Some(checkout)))
    });
    Decided { decision, trust }
}

impl Model {
    /// The trust generation now; see the module documentation.
    pub(super) fn epoch(&self) -> u64 {
        self.trust_epoch.load(Ordering::SeqCst)
    }

    /// Moves the trust generation on, so no lookup or reading asked before counts any more.
    pub(super) fn next_epoch(&mut self) {
        self.trust_epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Whether the review is of a working tree, whose checkout tools can run in.
    #[must_use]
    pub fn has_checkout(&self) -> bool {
        self.meta.as_ref().is_some_and(|meta| {
            matches!(
                meta.target,
                ReviewTarget::Checkout { .. } | ReviewTarget::Worktree { .. }
            )
        })
    }

    /// Why tools cannot run in the checkout for this review, if they cannot: it has no code on
    /// disk, or the checkout is another clone now.
    fn without_checkout(&self) -> Option<&'static str> {
        if !self.has_checkout() {
            return Some(
                "Language servers run only in a checkout, on the code on disk; check out the \
                 branch and review it there with cr.",
            );
        }
        self.replaced.map(super::Replaced::message)
    }

    /// Why go to definition cannot run on what shows, if it cannot: there is no checkout to run
    /// it in, or what shows is a revision older than the code on disk.
    ///
    /// Whether the code on disk is what shows otherwise, the lookup finds out.
    pub(super) fn not_on_disk(&self) -> Option<String> {
        if let Some(why) = self.without_checkout() {
            return Some(format!("Go to definition needs the code on disk. {why}"));
        }
        let newer = self
            .snapshot
            .as_ref()
            .and_then(crate::state::Snapshot::newer)?;
        Some(format!(
            "Go to definition needs the code on disk, which revision {newer} holds; press R to \
             switch to it."
        ))
    }

    /// Whether the window shows the code its checkout holds, as far as it knows: the newest
    /// revision of a review of the working tree, in the clone it opened in.
    #[must_use]
    pub fn shows_checkout(&self) -> bool {
        self.not_on_disk().is_none()
    }

    /// `Ctrl+T`: revokes the grant, stopping the language servers, or asks whether to trust the
    /// checkout.
    pub(super) fn toggle_trust(&mut self) {
        if self.engine.is_none() {
            return;
        }
        if let Some(why) = self.without_checkout() {
            self.set_status(why);
            return;
        }
        match self.trust {
            Trust::Checking { .. } => {
                self.set_status("Trust is being checked; press Ctrl+T again in a moment.");
            }
            Trust::Granted => self.decide(false),
            Trust::Denied => self.set_overlay(Some(Overlay::Trust)),
        }
    }

    /// The trust question's yes: trusts the checkout until revoked.
    pub(super) fn grant_trust(&mut self) {
        if self.overlay != Some(Overlay::Trust) {
            return;
        }
        self.set_overlay(None);
        self.decide(true);
    }

    /// Queues a decision with the marks, granting trust or revoking it: from now on, until it
    /// is recorded, trust is being checked, and no lookup started before goes on.
    ///
    /// A revocation first takes effect in the owner, at once, ahead of the marks queued before
    /// it, and only then is its record queued with them (see [`Self::revoked`]).
    fn decide(&mut self, trusted: bool) {
        if self.quitting.waits() {
            self.set_status(format!(
                "Trust is not changed while quitting. {}",
                self.quitting_status()
            ));
            return;
        }
        self.next_epoch();
        self.trust = Trust::Checking { granting: trusted };
        if trusted {
            self.saves.push_back(Save::Trust(Decision { trusted }));
            self.next_save();
        } else {
            self.revoking = true;
            self.spawn_with(Lane::Own, Subject::Always(Because::Trust), |parts| {
                parts.servers.revoke();
                Outcome::Revoked
            });
        }
    }

    /// Takes in a revocation that took effect in the owner, every server stopped: queues its
    /// record with the marks.
    pub(super) fn revoked(&mut self) {
        self.revoking = false;
        self.saves
            .push_back(Save::Trust(Decision { trusted: false }));
        self.next_save();
    }

    /// Queues `decision`'s job, as the save queue's next save.
    pub(super) fn save_decision(&mut self, decision: Decision) {
        self.spawn_with(Lane::Own, Subject::Always(Because::Save), move |parts| {
            Outcome::Decided(record(parts, decision))
        });
    }

    /// Takes in a decision on trust recorded, or one that could not be, with the trust that
    /// applies after it, and starts the next save; a grant goes on to the definition that asked
    /// for it.
    pub(super) fn decided(&mut self, decided: Decided) {
        let Decided { decision, trust } = decided;
        match (&trust, decision.trusted) {
            (Ok(Trust::Granted), true) => self.set_status(
                "Trusted this checkout: language servers may run and build in it until Ctrl+T \
                 revokes it.",
            ),
            (Ok(_), true) => self.fail("The grant was recorded but does not apply."),
            (Ok(_), false) => self.set_status(format!(
                "Trust in this checkout revoked; its language servers stopped. {}",
                self.summary()
            )),
            (Err(err), true) => self.fail(format!("Cannot record trust: {err}")),
            (Err(err), false) => {
                self.effect(Effect::Log(format!(
                    "could not record a revocation of trust: {err:#}"
                )));
                let mut failure = format!(
                    "Could not revoke trust: {err}. The language servers stopped, but the stored \
                     grant may still apply when the review opens again."
                );
                if let Some(hint) = self.stop_quitting() {
                    failure = format!("{failure} {hint}");
                }
                self.fail(failure);
            }
        }
        self.take_trust(trust.unwrap_or(Trust::Denied));
        let resume = self.trust_resumes.take().filter(|_| decision.trusted);
        let here = self.buffer.as_ref().map(|buffer| (buffer.id, self.shown));
        if self.trust.granted()
            && let Some(resume) = resume
            && Some((resume.buffer, resume.shown)) == here
        {
            self.definition_at(resume.cursor);
        }
        self.next_save();
    }

    /// Asks the engine's servers in the background whether tools may run in the checkout,
    /// keeping the trust shown until the reading lands; see
    /// [`Servers::check`](super::engine::Servers::check).
    pub(super) fn read_trust(&mut self) {
        // Once the engine stopped, as the app quits, nothing is trusted any more.
        if self.engine.is_none() {
            self.take_trust(Trust::Denied);
            return;
        }
        self.trust_rereading = true;
        let epoch = self.epoch();
        let on_disk = self.shows_checkout();
        self.spawn_with(Lane::Shown, Subject::Always(Because::Trust), move |parts| {
            Outcome::TrustRead(
                parts
                    .servers
                    .check(epoch, on_disk, || trust_of(parts.checkout.as_ref())),
            )
        });
    }

    /// Arms the watch on the grant's next wake, in [`RECONCILE`], unless the engine stopped;
    /// see the module documentation.
    pub(super) fn watch_grant(&mut self) {
        if self.engine.is_none() {
            return;
        }
        self.after(
            RECONCILE,
            Subject::Always(Because::Clock),
            Outcome::Tick(Tick::Guard),
        );
    }

    /// Asks the owner in the background to read the grant, as the watch on it wakes, if a
    /// language server runs; see [`Servers::guard`](super::engine::Servers::guard).
    ///
    /// While the app waits to quit, it starts no read and only arms the next wake, which a quit
    /// that a failure stops goes on with; a read that started before may still finish before
    /// the engine's stop takes the owner's lock to close it.
    pub(super) fn guard_due(&mut self) {
        if self.quitting.waits() {
            self.watch_grant();
            return;
        }
        // Apart from the pool, so no slow lookup it runs delays a revocation's taking effect.
        self.spawn_with(Lane::Own, Subject::Always(Because::Trust), |parts| {
            Outcome::Guarded(parts.servers.guard(|| trust_of(parts.checkout.as_ref())))
        });
    }

    /// Takes in what the watch on the grant found: shows trust found denied, whose servers
    /// stopped, while that holds, and arms the next wake unless the owner closed for good.
    pub(super) fn guarded(&mut self, guarded: Guarded) {
        match guarded {
            Guarded::Closed => return,
            Guarded::Read(reading) if !reading.trust.granted() && self.take_reading(reading) => {
                self.fail(
                    "Trust in this checkout no longer applies, as when another window revoked it \
                     or another clone took its place, so its language servers stopped.",
                );
            }
            Guarded::Idle | Guarded::Read(_) => {}
        }
        self.watch_grant();
    }

    /// Takes in `trust` as what applies.
    pub(super) fn take_trust(&mut self, trust: Trust) {
        self.trust = trust;
        self.trust_rereading = false;
    }

    /// Takes in `reading`, which the owner found, while it holds: in its trust generation, and
    /// with no decision under way, whose own outcome alone ends [`Trust::Checking`]; returns
    /// whether it did.
    pub(super) fn take_reading(&mut self, reading: Reading) -> bool {
        let holds = reading.generation == self.epoch() && !self.trust.deciding();
        if holds {
            self.take_trust(reading.trust);
        }
        holds
    }
}
