//! The engine's error type.

use std::path::PathBuf;

use crate::ids::{MoveId, ObjectId, ParseIdError, RevisionNumber, UnitId};
use crate::walkthrough::WalkthroughError;

/// Errors returned by the review engine.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A `git` or `gh` process could not be started.
    #[error("failed to run {program} {args}")]
    Spawn {
        /// The program, `git` or `gh`.
        program: &'static str,
        /// The arguments, joined by spaces.
        args: String,
        /// The underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The installed git lacks options the engine needs.
    #[error("git {installed} is too old: install git {oldest} or newer")]
    GitTooOld {
        /// The installed git's version.
        installed: String,
        /// The oldest version that works.
        oldest: String,
    },
    /// A `git` or `gh` process exited unsuccessfully.
    #[error("{program} {args} failed: {stderr}")]
    CommandFailed {
        /// The program, `git` or `gh`.
        program: &'static str,
        /// The arguments, joined by spaces.
        args: String,
        /// The trimmed standard error output.
        stderr: String,
    },
    /// A `gh` process ran longer than it was given, and was stopped.
    #[error("{program} {args} took longer than {} s and was stopped", after.as_secs())]
    TimedOut {
        /// The program, `gh`.
        program: &'static str,
        /// The arguments, joined by spaces.
        args: String,
        /// How long it was given.
        after: std::time::Duration,
    },
    /// A `git` or `gh` process produced output the engine does not understand.
    #[error("unexpected output from {program} {command}: {detail}")]
    UnexpectedOutput {
        /// The program, `git` or `gh`.
        program: &'static str,
        /// The command that produced the output.
        command: String,
        /// What was wrong with it.
        detail: String,
    },
    /// The caller stopped move and copy detection before the analysis could complete.
    #[error("analysis cancelled")]
    AnalysisCancelled,
    /// Objects a snapshot needs are not in the repository: all of them that are known, at least
    /// one.
    #[error("{} missing from the repository", missing(.0))]
    MissingObjects(Vec<ObjectId>),
    /// The remote of a partial clone did not give objects the clone lacks.
    #[error("this partial clone lacks files the review needs, and cannot get them from {remote}")]
    PartialClone {
        /// The remote's name.
        remote: String,
        /// Why not.
        #[source]
        source: Box<Error>,
    },
    /// The two snapshots share no history, or the shallow clone could not be deepened to find it.
    #[error("no merge base between {target} and {head}")]
    NoMergeBase {
        /// The target branch commit.
        target: ObjectId,
        /// The head commit.
        head: ObjectId,
    },
    /// A file system operation failed.
    #[error("failed to {action} {path}")]
    Io {
        /// What was being done, such as "read" or "write".
        action: &'static str,
        /// The path involved.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// A stored JSON file could not be decoded.
    #[error("failed to decode {path}")]
    Decode {
        /// The file.
        path: PathBuf,
        /// The decoding error.
        #[source]
        source: serde_json::Error,
    },
    /// A JSON value could not be encoded.
    #[error("failed to encode {what}")]
    Encode {
        /// What was being encoded.
        what: &'static str,
        /// The encoding error.
        #[source]
        source: serde_json::Error,
    },
    /// A complete record in the interior of the event log is corrupt.
    #[error("corrupt event at line {line} of {path}")]
    CorruptLog {
        /// The log file.
        path: PathBuf,
        /// The one-based line number of the corrupt record.
        line: usize,
        /// The decoding error.
        #[source]
        source: serde_json::Error,
    },
    /// The event log is not the one a review read: it is gone or shorter, another file took its
    /// place, or it no longer holds what was read.
    ///
    /// The log only grows, so this is another log, such as a backup restored, and the review
    /// must be opened again.
    #[error("event log {path} was replaced since it was read")]
    LogReplaced {
        /// The log file.
        path: PathBuf,
    },
    /// The event log is inconsistent, for example with revision numbers out of sequence.
    #[error("inconsistent event log {path}: {detail}")]
    InconsistentLog {
        /// The log file.
        path: PathBuf,
        /// What is inconsistent.
        detail: String,
    },
    /// An identifier failed to parse.
    #[error(transparent)]
    ParseId(#[from] ParseIdError),
    /// No review is stored under the given key.
    #[error("no review {0}")]
    UnknownReview(String),
    /// A review to drop is open: in a window, a command or a background job.
    #[error("review {0} is in use; close what has it open and try again")]
    ReviewInUse(String),
    /// cr's data directory retains more than its limit, so nothing more is added; every
    /// recorded revision stays readable.
    #[error(
        "cr's data holds {} MiB, more than its limit of {} MiB; close every window of a review \
         with space to reclaim and open it again, or drop a review you are done with with \
         `cr drop <review>`",
        used >> 20,
        limit >> 20
    )]
    StorageFull {
        /// How many bytes the data directory retains, its analysis caches aside.
        used: u64,
        /// How many it may retain.
        limit: u64,
    },
    /// The review has not recorded any revision yet.
    #[error("the review has no revisions yet")]
    NoRevisions,
    /// The requested revision does not exist.
    #[error("revision {0} does not exist")]
    UnknownRevision(RevisionNumber),
    /// A unit ID names a unit of a different revision than the one being addressed.
    #[error("unit {unit} belongs to revision {}, not to revision {expected}", unit.revision())]
    WrongRevision {
        /// The unit that was given.
        unit: UnitId,
        /// The revision being addressed.
        expected: RevisionNumber,
    },
    /// A verdict was given on a revision that is no longer the current one.
    #[error("revision {revision} is not current; marks go on the current revision{}", current.map(|current| format!(" ({current})")).unwrap_or_default())]
    NotCurrentRevision {
        /// The revision the mark was for.
        revision: RevisionNumber,
        /// The current revision.
        current: Option<RevisionNumber>,
    },
    /// One change of a unit was to be approved, but the unit no longer shows that change as
    /// the review's log has it now: it was approved, or the unit changed, since it was shown.
    #[error("the review changed since {unit} was shown; nothing was approved")]
    ChangedSinceShown {
        /// The unit whose change was to be approved.
        unit: UnitId,
    },
    /// What the checkout's commits hold cannot be told in the revision shown, so nothing was
    /// approved as committed; see [`crate::Review::approve_committed`].
    #[error("cannot tell what is committed: {0}")]
    CommittedUnknown(&'static str),
    /// A unit ID is out of range for its revision.
    #[error("unit {0} does not exist")]
    UnknownUnit(UnitId),
    /// A move ID names no move of its revision, or belongs to another revision.
    #[error("move {0} does not exist in this revision")]
    UnknownMove(MoveId),
    /// A move that is not a plain move was acknowledged.
    #[error("move {0} has edits; review its units instead")]
    MoveHasEdits(MoveId),
    /// A review target could not be parsed or resolved.
    #[error("invalid review target {0:?}")]
    InvalidTarget(String),
    /// A review key is already stored for a different target, so opening it would review
    /// something else under the same marks.
    #[error("review {0} is already stored for a different target")]
    KeyConflict(String),
    /// Git is in the middle of an operation in the working tree, so a capture would record a
    /// state nobody meant to show.
    #[error("git is busy: {0}")]
    GitBusy(crate::git::Busy),
    /// The repository or the review changed while a revision was being read for recording, so
    /// it was not recorded; reading it again records what is there now.
    #[error("the {0} changed while it was read; try again")]
    Raced(&'static str),
    /// A directory cr would write in is inside the reviewed repository's working tree or git
    /// directories, which cr never writes to.
    #[error("{path} is inside the reviewed repository at {repo}; keep cr's data outside it")]
    InsideRepository {
        /// The directory cr would write in.
        path: PathBuf,
        /// The reviewed repository's directory it is in.
        repo: PathBuf,
    },
    /// The archive a review stored by an earlier version was moved into does not derive the
    /// same history as the reviewed repository does, so the review was left as it was.
    #[error("the archive of the review in {path} derives another history than its repository")]
    ArchiveMismatch {
        /// The review's directory.
        path: PathBuf,
    },
    /// The checkout of a review of a checkout is now another clone, which the review's history
    /// does not belong to.
    #[error("this checkout was replaced by another clone; reopen the review")]
    CloneReplaced,
    /// A walkthrough failed validation.
    #[error(transparent)]
    Walkthrough(#[from] WalkthroughError),
    /// The demo fixture is malformed.
    #[error("demo: {0}")]
    Demo(String),
    /// The demo fixture has fewer revisions than the one asked for.
    #[error("demo: the demo has {revisions} revisions, not {wanted}")]
    NoDemoRevision {
        /// How many revisions the fixture has.
        revisions: usize,
        /// The revision asked for.
        wanted: RevisionNumber,
    },
    /// A note was empty.
    #[error("a note must not be empty")]
    EmptyNote,
    /// No unit of the revision is in the given files or directories.
    #[error("no changed file at or below {}", .0.join(", "))]
    NoChangedFiles(Vec<String>),
    /// A front end's name for its view state is not a plain lowercase name.
    #[error("invalid front-end name {0:?}; use lowercase letters, digits, `-` and `_`")]
    InvalidFrontEnd(String),
}

/// The first of `objects`, and how many others there are.
fn missing(objects: &[ObjectId]) -> String {
    match objects {
        [] => "an object is".to_owned(),
        [one] => format!("object {one} is"),
        [first, others @ ..] => format!("object {first} and {} more are", others.len()),
    }
}

impl Error {
    /// Builds an [`Error::Io`] from an action, a path and the I/O error.
    pub(crate) fn io(
        action: &'static str,
        path: impl Into<PathBuf>,
        source: std::io::Error,
    ) -> Self {
        Self::Io {
            action,
            path: path.into(),
            source,
        }
    }
}
