//! The analysis of one revision: its review units, their evidence and classifications, and moves.
//!
//! An analysis is a pure function of its `(base, head)` snapshot pair.
//! It is content-addressed by those IDs, cached on disk, and knows nothing about revision numbers.

mod base_index;
pub(crate) mod build;
mod copies;
mod edits;
mod moves;
mod noise;
mod prose;

use std::cell::Cell;
use std::collections::HashMap;
use std::io::BufWriter;
use std::ops::Range;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

pub use build::{AnalysisDraft, CompletedDiff, DiffKey, analyze};
pub use noise::NoiseCategory;

pub(crate) use build::CONTEXT_LINES;

use crate::error::Error;
use crate::git::{ChangeStatus, FileMode};
use crate::ids::{ObjectId, UnitIndex};
use crate::syntax::Language;
use crate::text::{Matching, align_lines, diff_lines};

fn check_cancelled(cancelled: &dyn Fn() -> bool) -> Result<(), Error> {
    if cancelled() {
        return Err(Error::AnalysisCancelled);
    }
    Ok(())
}

/// Polls for cancellation within a search without calling across threads for every comparison.
struct Checkpoints<'a> {
    cancelled: &'a dyn Fn() -> bool,
    remaining: Cell<usize>,
}

impl<'a> Checkpoints<'a> {
    const INTERVAL: usize = 256;

    fn new(cancelled: &'a dyn Fn() -> bool) -> Self {
        Self {
            cancelled,
            remaining: Cell::new(0),
        }
    }

    fn step(&self) -> Result<(), Error> {
        if let Some(remaining) = self.remaining.get().checked_sub(1) {
            self.remaining.set(remaining);
            return Ok(());
        }
        check_cancelled(self.cancelled)?;
        self.remaining.set(Self::INTERVAL - 1);
        Ok(())
    }
}

/// The version of the analysis format and algorithm; cached analyses of another version are
/// recomputed.
///
/// Version 16 records the [`Alignment`] that cut the chunks, version 17 the edit script of each
/// move with edits ([`Move::edits`]), version 18 the moves chosen together, with the digest of
/// their evidence ([`Move::evidence`]), and the copies ([`Analysis::copies`]). Version 19 requires
/// a witness line for each move. Version 20 selects chains that pair a witness and counts
/// every eligible path when checking whether a copy has one origin. Version 22 records each
/// unit's [`Proof`], a rewrap of comments included. Version 23 proves optional trailing commas
/// formatting.
/// Version 24 compares a paragraph of prose a chunk rewrapped word by word in its edit script,
/// with [`EditKind::Rewrap`] in comments.
/// Version 26 proves a change of a plain string's quotes formatting, and makes it
/// [`EditKind::Layout`] in edit scripts; 25 was written only by development builds.
/// Version 27 keeps the line break after a Markdown line that marks a block, such as
/// `[!WARNING]`.
/// Version 28 splits diffs at the lines and tokens each side has once.
pub const ANALYSIS_FORMAT: u32 = 28;

/// How the lines of a file's two versions are aligned to cut its changes into chunks.
///
/// Marks, notes and partial approvals name the chunks they were made on by their exact lines,
/// so a review keeps the alignment it started with, and a new review takes [`Self::current`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Alignment {
    /// Lines align byte for byte, so a re-indented line is a removed line and an added one.
    Bytes,
    /// Lines align by their code without the whitespace around it, so re-indented code keeps
    /// its place and each run of it is a chunk of its own, which the formatting proof judges.
    Code,
    /// Lines align by their code as in [`Self::Code`], first those each version has once, which
    /// takes time that grows with the file rather than with the file times its edits.
    CodePatience,
}

impl Alignment {
    /// The alignment a new review starts with.
    #[must_use]
    pub const fn current() -> Self {
        Self::CodePatience
    }

    /// The alignment of a review stored before reviews recorded one.
    #[must_use]
    pub const fn stored_before() -> Self {
        Self::Bytes
    }

    /// The hunks this alignment cuts between the lines of two versions of a file.
    pub(crate) fn hunks(self, before: &[&str], after: &[&str]) -> Vec<crate::text::Hunk> {
        match self {
            Self::Bytes => diff_lines(before, after, Matching::Histogram),
            Self::Code => align_lines(before, after, Matching::Histogram),
            Self::CodePatience => align_lines(before, after, Matching::Patience),
        }
    }
}

/// Units within this many lines of each other are shown together as one hunk.
pub const HUNK_MERGE_DISTANCE: usize = 3;

/// The analysis of one `(base, head)` snapshot pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Analysis {
    /// The [`ANALYSIS_FORMAT`] this analysis was computed with.
    pub format: u32,
    /// The base snapshot: the merge base of the target and the head.
    pub base: ObjectId,
    /// The head snapshot.
    pub head: ObjectId,
    /// How the chunks were cut.
    pub alignment: Alignment,
    /// Every changed tree entry, sorted by path.
    pub files: Vec<FileChange>,
    /// Every review unit, grouped by file in file order and by position within a file.
    pub units: Vec<Unit>,
    /// Detected moves, as a presentation over the units.
    pub moves: Vec<Move>,
    /// Added code the base holds once, as notes over the units that carry no review state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copies: Vec<Copied>,
    /// A digest of the rest of the analysis, which a correspondence records of the analyses
    /// whose units it links, so it never links the units of another analysis of the same
    /// snapshots; see [`Analysis::sealed`].
    #[serde(default)]
    pub digest: String,
}

/// The ordered changes of a snapshot pair, with any available annotations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Diff<'a> {
    /// The base snapshot.
    pub base: &'a ObjectId,
    /// The head snapshot.
    pub head: &'a ObjectId,
    /// How the chunks were cut.
    pub alignment: Alignment,
    /// The changed entries in display order.
    pub files: &'a [FileChange],
    /// The review units in file and line order.
    pub units: &'a [Unit],
    /// Detected moves.
    pub moves: &'a [Move],
    /// Detected copies.
    pub copies: &'a [Copied],
}

/// One side of a changed tree entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntrySide {
    /// The repository-relative path.
    pub path: String,
    /// The tree entry mode.
    pub mode: FileMode,
    /// The blob, symlink or submodule commit ID.
    pub oid: ObjectId,
    /// The target of a symlink, escaped losslessly: `\\`, `"`, control bytes and bytes that are not
    /// UTF-8 appear as `\\`, `\"` and `\xNN`.
    /// The object ID is the evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
}

/// One changed tree entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    /// The entry at the base, absent for an addition.
    pub old: Option<EntrySide>,
    /// The entry at the head, absent for a deletion.
    pub new: Option<EntrySide>,
    /// Git's classification of the change.
    pub status: ChangeStatus,
    /// The language, when it is supported for the formatting proof.
    pub language: Option<Language>,
    /// The noise category, when the file is generated, vendored or a lockfile.
    pub noise: Option<NoiseCategory>,
    /// Whether every chunk of this file is proven formatting-only.
    pub formatting_only: bool,
    /// This file's units, in position order.
    pub units: Vec<UnitIndex>,
}

impl FileChange {
    /// Returns the path to show for this file: the new path, or the old one for a deletion.
    #[must_use]
    pub fn display_path(&self) -> &str {
        self.new
            .as_ref()
            .or(self.old.as_ref())
            .map_or("", |side| side.path.as_str())
    }
}

/// A half-open range of zero-based line numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LineRange {
    /// The first line, or the insertion point for an empty range.
    pub start: usize,
    /// The number of lines.
    pub len: usize,
}

impl LineRange {
    /// Returns the range as `start..start + len`.
    #[must_use]
    pub fn range(self) -> Range<usize> {
        self.start..self.start + self.len
    }

    /// Returns the end, one past the last line.
    #[must_use]
    pub fn end(self) -> usize {
        self.start + self.len
    }

    /// Whether this side of a chunk changes any of `lines`, a range of the same version.
    ///
    /// An empty range changes something there only when its insertion point lies between two of
    /// `lines`; at either edge it sits beside them.
    #[must_use]
    pub fn changes_within(self, lines: Range<usize>) -> bool {
        if self.len == 0 {
            lines.start < self.start && self.start < lines.end
        } else {
            self.start < lines.end && lines.start < self.end()
        }
    }
}

/// What a change is proven to be, weakest first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Proof {
    /// Nothing: an ordinary change.
    #[default]
    Unproven,
    /// Formatting but for where some comments' lines break: their words stay in order, and
    /// only comments that read as prose rewrap. A policy counts it as formatting only by opting
    /// in, since a line break can change what a reader takes from a comment.
    Rewrap,
    /// Formatting only, by the syntax trees.
    Formatting,
}

/// A review unit: the atomic unit of review state within one revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unit {
    /// The index of the file this unit belongs to in [`Analysis::files`].
    pub file: usize,
    /// What changed.
    pub kind: UnitKind,
    /// What the change is proven to be: formatting-only, by its file's whole-file proof or, for
    /// a chunk, by its own, or failing that only a rewrap of comments.
    pub proof: Proof,
    /// Whether one plain move covers every changed line of this unit, so acknowledging that move
    /// marks it.
    pub moved: bool,
}

impl Unit {
    /// Whether the change is proven formatting-only, not only a rewrap of comments.
    #[must_use]
    pub fn formatting_only(&self) -> bool {
        self.proof == Proof::Formatting
    }

    /// Returns the chunk, if this unit is one.
    #[must_use]
    pub fn chunk(&self) -> Option<&Chunk> {
        match &self.kind {
            UnitKind::Chunk(chunk) => Some(chunk),
            UnitKind::File(_) => None,
        }
    }
}

/// The two kinds of review unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum UnitKind {
    /// A maximal run of changed lines with zero context.
    Chunk(Chunk),
    /// A change that is not a line change.
    File(FileUnit),
}

/// A maximal run of changed lines in one file, with zero context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk {
    /// The removed lines in the base file, or the insertion point when none were removed.
    pub old: LineRange,
    /// The added lines in the head file, or the deletion point when none were added.
    pub new: LineRange,
    /// The removed lines, each with its line terminator.
    pub removed: String,
    /// The added lines, each with its line terminator.
    pub added: String,
    /// The edit script from `removed` to `added`: a token diff that ignores whitespace, with
    /// each changed gap between tokens judged by the language's formatting proof.
    pub edits: Vec<Edit>,
    /// Whether both sides have equal tokens, so only whitespace differs.
    /// This is a display hint, never a reason to hide or skip the chunk.
    pub whitespace_only: bool,
    /// A digest of the context lines around the chunk on both sides, used to tell apart
    /// identical changes in one file.
    pub context: String,
}

impl Chunk {
    /// The chunks that turn `old` into `new`, two texts in no file, diffed line by line as a
    /// file's text is, each with its edit script over plain words and punctuation.
    #[must_use]
    pub fn between(old: &str, new: &str) -> Vec<Self> {
        let (old_lines, new_lines) = (crate::text::split_lines(old), crate::text::split_lines(new));
        let join =
            |lines: &[&str], range: Range<usize>| lines.get(range).unwrap_or_default().concat();
        diff_lines(&old_lines, &new_lines, Matching::Patience)
            .into_iter()
            .map(|hunk| {
                Self::of_lines(
                    LineRange {
                        start: hunk.before.start,
                        len: hunk.before.len(),
                    },
                    LineRange {
                        start: hunk.after.start,
                        len: hunk.after.len(),
                    },
                    join(&old_lines, hunk.before),
                    join(&new_lines, hunk.after),
                )
            })
            .collect()
    }

    /// The change from lines `removed` at `old` of one text to lines `added` at `new` of
    /// another, each line with its terminator, with an edit script over plain words and
    /// punctuation: no language proves a whitespace change means nothing, so every one shows.
    #[must_use]
    pub(crate) fn of_lines(old: LineRange, new: LineRange, removed: String, added: String) -> Self {
        let removed_tokens = edits::plain_tokens(&removed);
        let added_tokens = edits::plain_tokens(&added);
        let whitespace_only = !removed.is_empty()
            && !added.is_empty()
            && removed_tokens
                .iter()
                .map(|token| removed.get(token.bytes.clone()))
                .eq(added_tokens
                    .iter()
                    .map(|token| added.get(token.bytes.clone())));
        let edits = edits::edit_script(
            &edits::ScriptSide {
                text: &removed,
                tokens: &removed_tokens,
            },
            &edits::ScriptSide {
                text: &added,
                tokens: &added_tokens,
            },
            edits::FirstGap::Keys,
        );
        Self {
            old,
            new,
            removed,
            added,
            edits,
            whitespace_only,
            context: String::new(),
        }
    }

    /// The stretches of `removed` that changed, each within one line and without the whitespace
    /// around it: the words a removed line marks. None when nothing was added in their place.
    #[must_use]
    pub fn removed_highlights(&self) -> Vec<Range<usize>> {
        if self.added.is_empty() {
            return Vec::new();
        }
        changed_words(
            &self.removed,
            self.edits.iter().map(|edit| (edit.kind, &edit.removed)),
        )
    }

    /// The stretches of `added` that changed, each within one line and without the whitespace
    /// around it: the words an added line marks. None when nothing was removed in their place.
    #[must_use]
    pub fn added_highlights(&self) -> Vec<Range<usize>> {
        if self.removed.is_empty() {
            return Vec::new();
        }
        changed_words(
            &self.added,
            self.edits.iter().map(|edit| (edit.kind, &edit.added)),
        )
    }
}

/// The parts of `text` that `stretches` changed, split at line breaks and trimmed of whitespace.
fn changed_words<'a>(
    text: &str,
    stretches: impl Iterator<Item = (EditKind, &'a Range<usize>)>,
) -> Vec<Range<usize>> {
    let mut words = Vec::new();
    for (_, stretch) in stretches.filter(|(kind, _)| *kind == EditKind::Changed) {
        let Some(changed) = text.get(stretch.clone()) else {
            continue;
        };
        let mut start = stretch.start;
        for line in changed.split_inclusive('\n') {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                let at = start + (line.len() - line.trim_start().len());
                words.push(at..at + trimmed.len());
            }
            start += line.len();
        }
    }
    words
}

/// Returns how many characters of code `line` keeps outside its `changed` stretches: all but
/// its whitespace and the code they cover.
///
/// A removed or an added line marks the words it changed only when it keeps some code, where
/// the marks point out what changed among what stayed; on a line that keeps none, new or gone
/// whole, its color already says that all of it changed.
/// Count after narrowing the stretches to the words that differ: a comment is one token, which
/// one changed word changes whole, but it keeps its other words.
/// The stretches are bytes of `line` and do not overlap.
#[must_use]
pub fn kept_code(line: &str, changed: &[Range<usize>]) -> usize {
    let code = |text: &str| {
        text.chars()
            .filter(|letter| !letter.is_whitespace())
            .count()
    };
    let marked: usize = changed
        .iter()
        .map(|stretch| code(line.get(stretch.clone()).unwrap_or_default()))
        .sum();
    code(line).saturating_sub(marked)
}

/// One step of a chunk's edit script: a stretch of its removed text and the stretch of its added
/// text that stands in its place. The steps cover both texts in order, byte for byte.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edit {
    /// How the two stretches differ.
    pub kind: EditKind,
    /// The stretch of [`Chunk::removed`].
    pub removed: Range<usize>,
    /// The stretch of [`Chunk::added`].
    pub added: Range<usize>,
}

/// How the two stretches of an [`Edit`] differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditKind {
    /// They are the same text.
    Same,
    /// They are whitespace that the language's formatting proof shows equivalent, such as a line
    /// broken anew inside brackets, or a space and a soft line break put for each other between
    /// two words of a Markdown paragraph, or code it compares alike, such as a string whose
    /// quotes changed, so changing one into the other changes nothing.
    Layout,
    /// Tokens that changed, with the whitespace between them; either side may be empty, for an
    /// insertion or a deletion.
    Changed,
    /// Whitespace that changed where the proof cannot show it means nothing: indentation that
    /// Python reads, a line broken or joined where the language minds, or among new or deleted
    /// words of a comment, its margin with it, a changed line ending, or any whitespace in a
    /// language the proof does not support.
    Whitespace,
    /// A space and a line break put for each other between two words of a comment that reads as
    /// prose, the comment's marker and margin with the line break: the comment rewrapped, its
    /// words kept but not its lines, which is no proven formatting, since a tool may read them.
    Rewrap,
}

/// A change that is not a line change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileUnit {
    /// The path changed.
    Rename,
    /// The executable bit changed.
    Mode,
    /// The entry type changed, for example from a file to a symlink.
    Type,
    /// A submodule was added, removed or moved to another commit.
    Submodule,
    /// A symlink target was added, removed or changed.
    Symlink,
    /// Binary content was added, removed or changed.
    Binary,
    /// Content too large to diff was added, removed or changed.
    Oversized,
    /// Content that is not UTF-8 text was added, removed or changed.
    NotUtf8,
    /// An empty file was added.
    EmptyAdded,
    /// An empty file was deleted.
    EmptyDeleted,
    /// The entry changed in a way no other unit describes.
    Other,
}

/// Whether a move is exact or carries edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveKind {
    /// Both sides are byte-for-byte equal; shown as one collapsed line.
    Moved,
    /// Most lines are equal; shown expanded with the inner diff, never as noise.
    MovedWithEdits,
}

/// One side of a move: a run of lines within one chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveSide {
    /// The chunk unit holding the lines.
    pub unit: UnitIndex,
    /// The first line, as an offset into the chunk's removed or added lines.
    pub offset: usize,
    /// The number of lines.
    pub len: usize,
}

/// A run of removed lines matched to a run of added lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Move {
    /// Whether the move is exact.
    pub kind: MoveKind,
    /// The removed lines.
    pub source: MoveSide,
    /// The added lines.
    pub target: MoveSide,
    /// For a move with edits, the edit script from its source lines to its target lines, each
    /// with its line ending, as a chunk's [`Chunk::edits`] are from its removed lines to its
    /// added ones: its byte ranges count from the first byte of each side's lines.
    ///
    /// Tokens and the formatting proof's gap keys come from the base file the lines leave and
    /// the head file they enter, each in the language of its own path, so a gap is layout only
    /// where both files' rules show it means nothing.
    /// It is empty for a plain move, whose sides need no script.
    /// It is a display hint only: it never makes a move plain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<Edit>,
    /// A digest of the move's evidence, which its ID carries ([`crate::MoveId`]): the snapshot
    /// pair, the full evidence of the units at its two ends, in that order, the lines it takes
    /// of each, and its kind.
    pub evidence: String,
}

impl Move {
    /// Whether this move covers every changed line of `chunk`, unit `unit`, on both sides: the
    /// one rule for collapsing a unit as moved and for marking it when the move is acknowledged.
    pub(crate) fn covers(&self, unit: UnitIndex, chunk: &Chunk) -> bool {
        let side_covered = |lines: usize, side: MoveSide| {
            lines == 0 || (side.unit == unit && side.offset == 0 && side.len == lines)
        };
        side_covered(chunk.old.len, self.source) && side_covered(chunk.new.len, self.target)
    }
}

/// A run of added lines whose exact text the base tree holds once, and no move brings in: a
/// note at its destination that says where it was copied from.
///
/// A copy carries no review state and has no ID: its lines stay code to review like any other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Copied {
    /// The added lines.
    pub target: MoveSide,
    /// Where the base holds the same lines.
    pub origin: Origin,
}

/// Lines of a file of the base tree, which need not belong to any review unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    /// The file's path in the base.
    pub path: String,
    /// The lines.
    pub lines: LineRange,
}

/// The full evidence of a unit, as recorded with a mark: both sides of the change, paths,
/// modes and object IDs, and nothing derived such as highlights.
#[derive(Debug, Serialize)]
struct Evidence<'a> {
    old: Option<&'a EntrySide>,
    new: Option<&'a EntrySide>,
    change: EvidenceChange<'a>,
}

/// What a move's ID is bound to: the snapshot pair, the full evidence of the units at its two
/// ends, the lines it takes of each, and its kind.
#[derive(Debug, Serialize)]
struct MoveEvidence<'a> {
    base: &'a ObjectId,
    head: &'a ObjectId,
    /// The evidence digests of the source unit and the target unit, in that order.
    units: [String; 2],
    source: RelativeLines,
    target: RelativeLines,
    kind: MoveKind,
}

/// The lines a move takes of one of its units, counted from the first line of that side.
#[derive(Debug, Serialize)]
struct RelativeLines {
    offset: usize,
    len: usize,
}

impl From<MoveSide> for RelativeLines {
    fn from(side: MoveSide) -> Self {
        Self {
            offset: side.offset,
            len: side.len,
        }
    }
}

/// The change part of a unit's evidence.
#[derive(Debug, Serialize)]
enum EvidenceChange<'a> {
    Chunk {
        old: LineRange,
        new: LineRange,
        removed: &'a str,
        added: &'a str,
    },
    File(FileUnit),
}

impl Analysis {
    /// Returns the analysis with its [`digest`](Self::digest) of everything else in it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Encode`] when the analysis cannot be encoded.
    pub fn sealed(mut self) -> Result<Self, Error> {
        self.digest = self.compute_digest()?;
        Ok(self)
    }

    /// Returns whether [`Self::digest`] is non-empty and matches the canonical encoding of every
    /// other field in `self`.
    #[must_use]
    pub(crate) fn has_valid_digest(&self) -> bool {
        !self.digest.is_empty()
            && self
                .compute_digest()
                .is_ok_and(|digest| digest == self.digest)
    }

    /// Computes the canonical SHA-256 digest of every field of `self` except [`Self::digest`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::Encode`] when the analysis cannot be encoded.
    fn compute_digest(&self) -> Result<String, Error> {
        #[derive(Serialize)]
        struct Unsealed<'a> {
            format: u32,
            base: &'a ObjectId,
            head: &'a ObjectId,
            alignment: Alignment,
            files: &'a [FileChange],
            units: &'a [Unit],
            moves: &'a [Move],
            copies: &'a [Copied],
            digest: &'a str,
        }

        let Self {
            format,
            base,
            head,
            alignment,
            files,
            units,
            moves,
            copies,
            digest: _,
        } = self;
        json_digest(&Unsealed {
            format: *format,
            base,
            head,
            alignment: *alignment,
            files,
            units,
            moves,
            copies,
            digest: "",
        })
        .map_err(|source| Error::Encode {
            what: "analysis",
            source,
        })
    }

    /// Borrows the ordered changes and annotations of this analysis.
    #[must_use]
    pub fn diff(&self) -> Diff<'_> {
        Diff {
            base: &self.base,
            head: &self.head,
            alignment: self.alignment,
            files: &self.files,
            units: &self.units,
            moves: &self.moves,
            copies: &self.copies,
        }
    }

    /// Returns the unit at `index`, if it exists.
    #[must_use]
    pub fn unit(&self, index: UnitIndex) -> Option<&Unit> {
        self.diff().unit(index)
    }

    /// Returns the file a unit belongs to.
    #[must_use]
    pub fn file_of(&self, unit: &Unit) -> Option<&FileChange> {
        self.diff().file_of(unit)
    }

    /// Returns a digest of a unit's full evidence.
    #[must_use]
    pub fn evidence_digest(&self, index: UnitIndex) -> Option<String> {
        self.diff().evidence_digest(index)
    }

    /// Returns the digest of the evidence of `found`, a move of this analysis, which its ID
    /// carries: see [`Move::evidence`].
    ///
    /// `digests` holds the evidence digests of units computed before, so a unit that many moves
    /// share is digested once.
    #[must_use]
    pub(crate) fn move_evidence(
        &self,
        found: &Move,
        digests: &mut HashMap<UnitIndex, Option<String>>,
    ) -> Option<String> {
        let mut digest = |unit: UnitIndex| {
            digests
                .entry(unit)
                .or_insert_with(|| self.evidence_digest(unit))
                .clone()
        };
        let evidence = MoveEvidence {
            base: &self.base,
            head: &self.head,
            units: [digest(found.source.unit)?, digest(found.target.unit)?],
            source: found.source.into(),
            target: found.target.into(),
            kind: found.kind,
        };
        let bytes = serde_json::to_vec(&evidence).ok()?;
        Some(hex_digest(&bytes))
    }

    /// Finds the unit whose evidence has `digest`, if exactly one has.
    #[must_use]
    pub fn find_by_digest(&self, digest: &str) -> Option<UnitIndex> {
        self.diff().find_by_digest(digest)
    }

    /// Groups the units of each file into display hunks: units within
    /// [`HUNK_MERGE_DISTANCE`] lines of each other share a hunk.
    #[must_use]
    pub fn hunks(&self) -> Vec<Vec<UnitIndex>> {
        let mut hunks = Vec::new();
        for file in &self.files {
            let mut current: Vec<UnitIndex> = Vec::new();
            let mut current_end: Option<usize> = None;
            for &index in &file.units {
                let Some(unit) = self.unit(index) else {
                    continue;
                };
                let Some(chunk) = unit.chunk() else {
                    hunks.push(vec![index]);
                    continue;
                };
                let joins =
                    current_end.is_some_and(|end| chunk.new.start <= end + HUNK_MERGE_DISTANCE);
                if !joins && !current.is_empty() {
                    hunks.push(std::mem::take(&mut current));
                }
                current.push(index);
                current_end = Some(chunk.new.end());
            }
            if !current.is_empty() {
                hunks.push(current);
            }
        }
        hunks
    }
}

/// Writes bytes directly into a SHA-256 hasher without buffering the whole payload in memory.
struct Sha256Writer(Sha256);

impl std::io::Write for Sha256Writer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Returns the lowercase hex SHA-256 of `value`'s JSON encoding.
pub(super) fn json_digest<T: Serialize>(value: &T) -> Result<String, serde_json::Error> {
    let mut writer = BufWriter::with_capacity(8192, Sha256Writer(Sha256::new()));
    serde_json::to_writer(&mut writer, value)?;
    let Sha256Writer(hasher) = writer
        .into_inner()
        .map_err(|err| serde_json::Error::io(err.into_error()))?;
    Ok(format_digest(&hasher.finalize()))
}

/// Returns the lowercase hex SHA-256 of `bytes`.
pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    format_digest(&Sha256::digest(bytes))
}

/// Formats raw SHA-256 digest bytes as lowercase hex.
fn format_digest(digest: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        // Writing to a `String` cannot fail.
        write!(hex, "{byte:02x}").ok();
    }
    hex
}

impl<'a> Diff<'a> {
    /// Returns the unit at `index`, if it exists.
    #[must_use]
    pub fn unit(&self, index: UnitIndex) -> Option<&'a Unit> {
        self.units.get(index.get())
    }

    /// Returns the file a unit belongs to.
    #[must_use]
    pub fn file_of(&self, unit: &Unit) -> Option<&'a FileChange> {
        self.files.get(unit.file)
    }

    /// Returns a digest of the unit's full evidence.
    ///
    /// Marks and notes store it, so a recomputed analysis that numbers units differently can
    /// never attach a mark to the wrong code.
    #[must_use]
    pub fn evidence_digest(&self, index: UnitIndex) -> Option<String> {
        let unit = self.unit(index)?;
        let file = self.file_of(unit)?;
        let change = match &unit.kind {
            UnitKind::Chunk(chunk) => EvidenceChange::Chunk {
                old: chunk.old,
                new: chunk.new,
                removed: &chunk.removed,
                added: &chunk.added,
            },
            UnitKind::File(kind) => EvidenceChange::File(*kind),
        };
        let evidence = Evidence {
            old: file.old.as_ref(),
            new: file.new.as_ref(),
            change,
        };
        json_digest(&evidence).ok()
    }

    /// Finds the unit whose evidence has `digest`, if exactly one has.
    #[must_use]
    pub fn find_by_digest(&self, digest: &str) -> Option<UnitIndex> {
        let mut found = (0..self.units.len())
            .map(UnitIndex::new)
            .filter(|&index| self.evidence_digest(index).as_deref() == Some(digest));
        let first = found.next()?;
        found.next().is_none().then_some(first)
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use color_eyre::eyre;
    use indoc::indoc;

    use super::{Chunk, LineRange, kept_code};

    /// The bytes of each of `words` in `line`, where it first occurs.
    fn stretches(line: &str, words: &[&str]) -> Vec<Range<usize>> {
        words
            .iter()
            .filter_map(|word| line.find(word).map(|at| at..at + word.len()))
            .collect()
    }

    /// A line whose changes leave none of its code, or only whitespace, keeps nothing to mark
    /// its changes against; one that keeps any code, if only a bracket, does.
    #[test]
    fn a_line_keeps_the_code_outside_its_changes() {
        // A new line, changed whole.
        let new = "    let verdict = check(&request);";
        assert_eq!(
            kept_code(new, &stretches(new, &["let verdict = check(&request);"])),
            0
        );
        // Changes with only whitespace around and between them.
        let spaced = "    impl Expectation {  ";
        assert_eq!(
            kept_code(spaced, &stretches(spaced, &["impl", "Expectation {"])),
            0
        );
        // `Ok(Expectation` became `Self`, and the bracket stayed.
        let edited = "        Self {";
        assert_eq!(kept_code(edited, &stretches(edited, &["Self"])), 1);
        // One argument inserted into a call that stayed: `call(first,` and `second);`.
        let inserted = "call(first, third, second);";
        assert_eq!(kept_code(inserted, &stretches(inserted, &[" third,"])), 19);
    }

    /// A comment is one token, which a changed word changes whole; narrowed to the words that
    /// differ, it keeps the rest, so it marks those words.
    #[test]
    fn a_reworded_comment_keeps_its_other_words() {
        let comment = "/// Returns the accounts that differ.";
        assert_eq!(kept_code(comment, &stretches(comment, &[comment])), 0);
        assert_eq!(
            kept_code(
                comment,
                &stretches(comment, &["Returns", "accounts that differ"])
            ),
            7
        );
    }

    /// A line split in two keeps code on both halves, so each marks the word it changed.
    #[test]
    fn both_halves_of_a_split_line_keep_code() -> eyre::Result<()> {
        let new = indoc! {"
            call(primary,
                secondary);
        "};
        let chunks = Chunk::between("call(first, second);\n", new);
        let [chunk] = chunks.as_slice() else {
            eyre::bail!("one chunk: {chunks:?}");
        };
        let highlights = chunk.added_highlights();
        let mut halves = Vec::new();
        let mut start = 0;
        for line in chunk.added.split_inclusive('\n') {
            let content = line.trim_end_matches('\n');
            let changed: Vec<Range<usize>> = highlights
                .iter()
                .filter(|word| start <= word.start && word.end <= start + content.len())
                .map(|word| word.start - start..word.end - start)
                .collect();
            let words: Vec<&str> = changed
                .iter()
                .filter_map(|word| content.get(word.clone()))
                .collect();
            halves.push((words, kept_code(content, &changed)));
            start += line.len();
        }
        assert_eq!(halves, [(vec!["primary"], 6), (vec!["secondary"], 2)]);
        Ok(())
    }

    /// A chunk side changes lines it overlaps, and an insertion changes them only between two
    /// of them, never beside them.
    #[test]
    fn a_chunk_side_changes_the_lines_it_overlaps() {
        let lines = 3..6;
        let side = |start: usize, len: usize| LineRange { start, len };
        assert!(side(5, 2).changes_within(lines.clone()));
        assert!(side(0, 4).changes_within(lines.clone()));
        assert!(!side(6, 1).changes_within(lines.clone()));
        assert!(!side(0, 3).changes_within(lines.clone()));
        assert!(side(4, 0).changes_within(lines.clone()));
        assert!(!side(3, 0).changes_within(lines.clone()));
        assert!(!side(6, 0).changes_within(lines));
    }
}
