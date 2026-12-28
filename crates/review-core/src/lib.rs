//! Review engine shared by the `cr` CLI and the desktop front ends.
//!
//! The engine remembers what a reviewer has seen down to the review unit, across pushes, rebases
//! and force-pushes.
//! Its overriding rule: it never makes a reviewer believe they reviewed code they did not.
//! Whenever identity, equivalence or a move is ambiguous, it reopens the code instead of guessing.
//!
//! The API is synchronous; front ends call it from their own background threads.
//!
//! - [`Review`] opens a review, records revisions, and performs every state transition (marks,
//!   notes, walkthrough imports) under the review's lock.
//! - [`Review::open_checkout`] opens the review of a checkout, which follows whatever its working
//!   tree holds; [`Review::live_history`] shows a capture of it as a provisional revision, with
//!   the [`Subject`] it was taken of.
//! - [`Review::history`] loads a [`History`]: every revision with its [`analysis`], the
//!   [`correspond`]ences between revisions and their predecessors, and derived unit states.
//! - [`History::view`] gives a [`RevisionView`] with unit states, interdiffs, notes, moves and
//!   progress counts; under its [`ReviewPolicy`], a unit's [`Standing`] says whether it still
//!   needs the reviewer.
//!   It decides by marks alone; a front end that approves proven formatting-only units
//!   automatically passes its policy to [`History::view_under`].
//! - [`walkthrough::partition`] orders a revision's units into steps, and [`export::export`]
//!   collects flagged, accepted and annotated units for an agent.
//!
//! # Examples
//!
//! ```no_run
//! # // Uses `no_run` because it needs a git repository with a `main` and a `feature` branch.
//! # fn main() -> Result<(), review_core::Error> {
//! use std::path::Path;
//!
//! use review_core::{MarkVerdict, Repo, Review, ReviewTarget};
//!
//! let repo = Repo::discover(Path::new("."))?;
//! let target = ReviewTarget::parse("main..feature", &repo)?;
//! let review = Review::open(Path::new("/var/lib/code-review"), repo, target)?;
//! review.refresh()?;
//! let history = review.history()?;
//! let view = history.current_view()?;
//! let unreviewed: Vec<_> = view
//!     .unit_ids()
//!     .into_iter()
//!     .filter(|&unit| view.standing(unit).is_ok_and(|standing| standing.needs_review()))
//!     .collect();
//! review.mark(&view, &unreviewed, MarkVerdict::Seen)?;
//! # Ok(())
//! # }
//! ```

pub mod analysis;
pub mod correspond;
pub mod demo;
mod error;
pub mod export;
pub mod git;
mod history;
mod ids;
mod markdown;
mod random;
mod review;
pub mod scope;
mod standing;
pub mod store;
pub mod structure;
pub mod syntax;
#[cfg(test)]
mod testing;
mod text;
pub mod tree;
mod view;
pub mod walkthrough;

pub use error::Error;
pub use git::{BranchIdentity, Busy, Head, LeftOut, Repo, WorktreeCapture};
pub use history::{History, RevisionAnalysis, RevisionRecord, UnitState, Verdict};
pub use ids::{
    MoveId, ObjectId, ParseIdError, ReviewKey, ReviewTag, RevisionNumber, Tagged, UnitId, UnitIndex,
};
pub use review::{
    Ancestry, BaseRef, Capture, CleanedUp, Commit, LiveCapture, PullRequest, Recorded, RefreshStep,
    Replay, Review, ReviewInfo, ReviewMeta, ReviewTarget, RevisionInput, Subject, Synced, github,
};
pub use standing::{ReviewPolicy, Standing};
pub use store::events::MarkVerdict;
pub use view::{
    ChangeKind, Changes, Collapse, CopyView, Counts, Delta, DiffLine, DiffLineKind,
    FileChangeSummary, FileStatus, FileTone, Interdiff, LineBytes, LineEnding, LineRun, Location,
    MoveEnd, MoveScript, MoveView, NoteAttachment, Reopened, ResolvedNote, ReviewedBaseline,
    ReviewedHead, RevisionView, ScopeAnchor, ShownRun, Side, SideDiff, SinceReviewed, SplitLine,
    Status, UnitsShown, split_line_ending,
};
