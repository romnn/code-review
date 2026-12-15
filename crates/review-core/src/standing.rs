//! Where each unit stands with the reviewer: its review state, with proven formatting-only units,
//! and rewraps of comments where the policy opts in, approved automatically when the review's
//! policy says so.
//!
//! Automatic approval never writes a mark.
//! It is derived anew for every revision from that revision's formatting proof, so a unit that
//! stops being formatting-only needs review again, and an explicit mark anywhere on a unit's
//! chain always decides instead: a flag keeps it flagged, an `unseen` mark makes it need review,
//! and a change since a review shows that change. A change since a review that the policy
//! accepts by the same proof counts as reviewed with that review's verdict.

use serde::Serialize;

use crate::analysis::Proof;
use crate::history::{UnitState, Verdict};

/// How a view decides which units still need the reviewer.
///
/// It has no default on purpose: a front end that approves anything automatically states so
/// when it builds a view, with [`History::view_under`](crate::History::view_under), and every
/// other view decides by marks alone, under [`Self::MARKS_ONLY`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ReviewPolicy {
    /// Whether a unit whose change is proven formatting-only, and that no mark on its chain
    /// decides, counts as approved without one.
    pub auto_approve_formatting: bool,
    /// Whether a change that is formatting but for where some comments' lines break counts as
    /// formatting-only too; it counts only with [`Self::auto_approve_formatting`].
    pub auto_approve_comment_rewraps: bool,
}

impl ReviewPolicy {
    /// Only the reviewer's marks decide: nothing is approved automatically.
    pub const MARKS_ONLY: Self = Self {
        auto_approve_formatting: false,
        auto_approve_comment_rewraps: false,
    };

    /// Whether a change proven `proof` needs no reviewer under this policy.
    #[must_use]
    pub fn accepts(self, proof: Proof) -> bool {
        match proof {
            Proof::Unproven => false,
            Proof::Rewrap => self.auto_approve_formatting && self.auto_approve_comment_rewraps,
            Proof::Formatting => self.auto_approve_formatting,
        }
    }
}

/// Where a unit stands with the reviewer at one revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "standing", content = "verdict")]
pub enum Standing {
    /// Needs the reviewer: never reviewed and not approved automatically, or explicitly marked
    /// `unseen` on its chain.
    Open,
    /// Approved without a mark: its change is proven what the policy accepts and no mark on its
    /// chain decides it.
    AutoApproved,
    /// Reviewed with this verdict, here or carried along unchanged links.
    Reviewed(Verdict),
    /// Reviewed before, but the change differs since, or its identity is uncertain.
    Changed,
}

impl Standing {
    /// Where a unit in `state` stands, whose change is proven `proof`, under `policy`.
    ///
    /// Only a unit with no mark on its chain ([`UnitState::New`]) is approved automatically;
    /// any mark decides instead, and a change since a review that the policy accepts counts as
    /// reviewed with that review's verdict.
    #[must_use]
    pub fn of(state: UnitState, proof: Proof, policy: ReviewPolicy) -> Self {
        match state {
            UnitState::New if policy.accepts(proof) => Self::AutoApproved,
            UnitState::New | UnitState::Unseen { .. } => Self::Open,
            UnitState::Reviewed { verdict, .. } => Self::Reviewed(verdict),
            // Only formatting changed since the review, as the policy takes it.
            UnitState::ChangedSinceReviewed {
                verdict,
                reformatted,
                ..
            } if policy.accepts(reformatted) => Self::Reviewed(verdict),
            UnitState::ChangedSinceReviewed { .. } => Self::Changed,
        }
    }

    /// Whether the unit still needs the reviewer: open, or changed since it was reviewed.
    #[must_use]
    pub fn needs_review(self) -> bool {
        matches!(self, Self::Open | Self::Changed)
    }

    /// Whether the unit counts as reviewed: marked with any verdict, flagged included, or
    /// approved automatically.
    #[must_use]
    pub fn is_reviewed(self) -> bool {
        !self.needs_review()
    }

    /// Whether the unit counts as approved: seen, accepted or approved automatically.
    #[must_use]
    pub fn is_approved(self) -> bool {
        matches!(
            self,
            Self::AutoApproved | Self::Reviewed(Verdict::Seen | Verdict::Accepted)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::{RevisionNumber, UnitId, UnitIndex};

    fn unit() -> UnitId {
        UnitId::new(RevisionNumber::FIRST, UnitIndex::new(0))
    }

    /// A proven formatting-only unit without a mark is approved automatically, and only then;
    /// every mark on its chain decides instead, and the policy can turn it off.
    #[test]
    fn only_unmarked_formatting_only_units_are_approved_automatically() {
        let on = ReviewPolicy {
            auto_approve_formatting: true,
            auto_approve_comment_rewraps: false,
        };
        let off = ReviewPolicy::MARKS_ONLY;
        assert_eq!(
            Standing::of(UnitState::New, Proof::Formatting, on),
            Standing::AutoApproved
        );
        assert_eq!(
            Standing::of(UnitState::New, Proof::Unproven, on),
            Standing::Open
        );
        assert_eq!(
            Standing::of(UnitState::New, Proof::Formatting, off),
            Standing::Open
        );
        // An explicit reset makes it need review again.
        let unseen = UnitState::Unseen { marked: unit() };
        assert_eq!(Standing::of(unseen, Proof::Formatting, on), Standing::Open);
        // A flag keeps it flagged.
        let flagged = UnitState::Reviewed {
            verdict: Verdict::Flagged,
            marked: unit(),
            inherited: false,
        };
        assert_eq!(
            Standing::of(flagged, Proof::Formatting, on),
            Standing::Reviewed(Verdict::Flagged)
        );
        // A change since a review shows that change rather than approving it, unless it is
        // only formatting.
        let changed = |reformatted| UnitState::ChangedSinceReviewed {
            verdict: Verdict::Flagged,
            reviewed: unit(),
            reformatted,
        };
        assert_eq!(
            Standing::of(changed(Proof::Unproven), Proof::Formatting, on),
            Standing::Changed
        );
        assert_eq!(
            Standing::of(changed(Proof::Formatting), Proof::Unproven, on),
            Standing::Reviewed(Verdict::Flagged)
        );
        assert_eq!(
            Standing::of(changed(Proof::Formatting), Proof::Unproven, off),
            Standing::Changed
        );
    }

    /// A rewrap of comments counts as formatting only where the policy opts in to both.
    #[test]
    fn a_rewrap_counts_only_with_both_switches_on() {
        let policy = |auto_approve_formatting, auto_approve_comment_rewraps| ReviewPolicy {
            auto_approve_formatting,
            auto_approve_comment_rewraps,
        };
        let rewrapped = UnitState::ChangedSinceReviewed {
            verdict: Verdict::Accepted,
            reviewed: unit(),
            reformatted: Proof::Rewrap,
        };
        for (formatting, rewraps, accepted) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
        ] {
            let policy = policy(formatting, rewraps);
            assert_eq!(policy.accepts(Proof::Rewrap), accepted);
            assert_eq!(
                Standing::of(UnitState::New, Proof::Rewrap, policy) == Standing::AutoApproved,
                accepted
            );
            assert_eq!(
                Standing::of(rewrapped, Proof::Unproven, policy)
                    == Standing::Reviewed(Verdict::Accepted),
                accepted
            );
        }
        assert!(!policy(true, true).accepts(Proof::Unproven));
    }

    /// Whether only formatting changed since a review is derived, so a state serializes as it
    /// did before it.
    #[test]
    fn a_reformatted_state_serializes_as_any_changed_one() {
        let changed = UnitState::ChangedSinceReviewed {
            verdict: Verdict::Accepted,
            reviewed: unit(),
            reformatted: Proof::Formatting,
        };
        let json = serde_json::to_value(changed).unwrap();
        let mut keys: Vec<&str> = json
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["reviewed", "state", "verdict"]);
    }

    /// Automatic approval counts as approved and reviewed; a flag is reviewed but not
    /// approved.
    #[test]
    fn standings_say_what_needs_the_reviewer() {
        assert!(Standing::AutoApproved.is_approved());
        assert!(Standing::AutoApproved.is_reviewed());
        assert!(!Standing::Reviewed(Verdict::Flagged).is_approved());
        assert!(Standing::Reviewed(Verdict::Flagged).is_reviewed());
        assert!(Standing::Open.needs_review());
        assert!(Standing::Changed.needs_review());
    }
}
