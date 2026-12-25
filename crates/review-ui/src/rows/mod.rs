//! Lays a step's units out as single-line rows for the virtualized list, in file sections.
//!
//! Every decision about what a unit shows (collapse, moves, what changed since a review,
//! descriptions, notes) comes from review-core; this module only lays those answers out as
//! lines, and applies the view's folds: collapsed files and hunks, expanded moves, and files
//! shown in full.
//!
//! [`build`] lays out the unified rows; [`present`](fn@present) then projects them for the
//! layout and density the reviewer chose, pairing lines side by side and adding air, without
//! deciding anything new about what shows; [`project`] lays those rows out on the screen rows
//! the list scrolls, wrapping long lines when asked.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use crate::config::{Approved, DiffLayout, DiffView};
use crate::paint::display::display_width;
use crate::syntax::FileSyntax;
use review_core::analysis::{Chunk, FileUnit, NoiseCategory, Proof, UnitKind, kept_code};
use review_core::scope::breadcrumb;
use review_core::{
    Changes, Collapse, Delta, LineEnding, LineRun, MoveScript, MoveView, NoteAttachment, Reopened,
    ResolvedNote, ReviewedBaseline, RevisionView, ShownRun, Side, SinceReviewed, Standing, UnitId,
    UnitState, Verdict, split_line_ending,
};

mod context;
mod data;
mod moves;
mod once;
mod packages;
mod pairs;
mod present;
#[cfg(test)]
pub(crate) mod readability;
mod view;
mod words;
mod wrap;

pub use data::{
    DataEntry, DataRows, DataShows, DataStop, DataView, EntryKind, EntryShows, Snippet, Spot,
    TEXT_ONLY, TextOnly, data_entries,
};
pub use present::{Presentation, present};
pub use view::{Body, Cell, Pair, Row};
pub use wrap::{ScreenRow, WrapRoom, project};

/// What rows are laid out from: a revision of the review's history, or, before the review is
/// verified, the changes of its last recorded revision alone, which stand nowhere: nothing in
/// them shows reviewed, folds by review state, shows what changed since a review or carries a
/// note.
#[derive(Clone, Copy)]
pub enum Source<'h> {
    /// A revision of the review's history.
    Verified(RevisionView<'h>),
    /// The changes alone of a revision whose review state is still being checked.
    Pending(Changes<'h>),
}

impl<'h> std::ops::Deref for Source<'h> {
    type Target = Changes<'h>;

    fn deref(&self) -> &Changes<'h> {
        match self {
            Self::Verified(view) => view,
            Self::Pending(changes) => changes,
        }
    }
}

impl<'h> Source<'h> {
    /// The revision of the review's history, once it is verified.
    #[must_use]
    pub fn review(&self) -> Option<&RevisionView<'h>> {
        match self {
            Self::Verified(view) => Some(view),
            Self::Pending(_) => None,
        }
    }

    /// Where `unit` stands with the reviewer, once that is known.
    fn standing(&self, unit: UnitId) -> Option<Standing> {
        self.review()?.standing(unit).ok()
    }

    /// `unit`'s review state, once it is known.
    fn state(&self, unit: UnitId) -> Option<UnitState> {
        self.review()?.state(unit).ok()
    }

    /// What changed since `unit` was reviewed, once that is known.
    fn since_reviewed(&self, unit: UnitId) -> Option<SinceReviewed<'h>> {
        self.review()?.since_reviewed(unit).ok().flatten()
    }

    /// The notes on the revision, once they are read.
    fn notes(&self) -> Vec<ResolvedNote> {
        self.review().map(RevisionView::notes).unwrap_or_default()
    }
}

/// What a row shows, which decides its color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    /// The start of a file section: path, stats and state, drawn from [`FileSection`].
    FileHeader,
    /// Space between file sections.
    Spacer,
    /// A unit's header: ID, state and lines.
    Header,
    /// A unit's lines hidden in their place: a rule, like a gap's, naming them and what they are,
    /// at the indentation of the first of them, which it alone stands for.
    ///
    /// It is a folded unit's, such as `2 lines reformatted only · auto-approved`, or a noise
    /// file's change the reviewer has not expanded, such as `L14 · snapshot · 1 added line
    /// hidden`.
    Fold,
    /// A removed line.
    Removed,
    /// An added line.
    Added,
    /// An unchanged line of a file shown in full.
    Context,
    /// A line of the head that a hunk changed in place, shown once: the tokens it inserted
    /// marked, and the ones it deleted shown deleted where they stood.
    Edited,
    /// An old line of a move's inner diff.
    NestedOld,
    /// A new line of a move's inner diff.
    NestedNew,
    /// An unchanged line of a move's inner diff.
    NestedSame,
    /// A one-line summary: a file unit's description or a hint.
    Info,
    /// A move: where the code went or came from.
    Moved,
    /// Where added code was copied from in the base: a note that carries no review state.
    Copied,
    /// A note.
    Note,
    /// Unchanged lines left out between hunks, which expand on request.
    Gap,
    /// A base line beside a head line, in the side-by-side layout; see [`Pair`].
    Pair,
    /// The path of a change in a data file's data view, such as `/entries/2/title`, with what
    /// kind of change it is and its lines in its tag.
    DataPath,
    /// A value moved unchanged in a data file's data view: both its paths, such as
    /// `/unreleased/3 → /releases/0/entries/4`, and no value under them.
    DataMoved,
    /// The moves between two containers in a data file's data view summed up, such as
    /// `10 entries moved from /unreleased to /releases/0/entries`, folding them while
    /// [`Note::folded`].
    DataGroup,
    /// A removed or added container in a data file's data view that moves split, quietly: its
    /// other values follow as entries of their own.
    DataContainer,
    /// A package's change in a lockfile's data view, such as `serde 1.0.216 → 1.0.217`, or
    /// how many hunks change the lockfile outside these packages, quietly: Enter shows the text.
    Package,
}

impl RowKind {
    /// Whether the row is an entry's header in a data file's data view.
    #[must_use]
    pub fn is_data_header(self) -> bool {
        matches!(
            self,
            Self::DataPath
                | Self::DataMoved
                | Self::DataGroup
                | Self::DataContainer
                | Self::Package
        )
    }
}

/// What a row folds or unfolds when toggled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Fold {
    /// The code of a noise file's change, shown or hidden behind its rule: the change of the
    /// hunk the row is in.
    Expand,
    /// Unchanged lines left out before the head line `at` of a file section.
    Gap {
        /// The file section, by index into [`Layout::files`].
        file: usize,
        /// The head line the gap ends at.
        at: usize,
    },
}

/// A line of the head file, where go-to-definition can start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeadLine<P = String> {
    /// The repository-relative path in the head snapshot.
    pub path: P,
    /// The zero-based line.
    pub line: usize,
}

/// A line of code: one row of the unified layout, or one side of a [`Pair`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredCell {
    pub kind: RowKind,
    pub text: String,
    pub content_len: usize,
    pub highlights: Vec<Range<usize>>,
    pub deleted: Vec<Range<usize>>,
    pub unmarked: Vec<Range<usize>>,
    pub head: Option<HeadLine>,
    pub base: Option<usize>,
    pub quiet: bool,
    pub moved: bool,
    pub reviewed: Option<ReviewedLine>,
    slot: Option<Slot>,
    pub source: Option<SourceLine>,
}

/// A line of the base version of a file a move leaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLine {
    /// That version.
    pub side: crate::state::SideKey,
    /// The zero-based line there.
    pub line: usize,
}

/// Where a line of a stretch shown in two versions stands side by side, as its edit script
/// pairs its lines by how alike they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slot {
    /// Its row among the lines of its hunk side by side: an old and a new line of one stretch
    /// with the same row face each other, a line whose row no other takes faces padding, and
    /// the rows grow down each side.
    pub row: usize,
    /// Whether it is the old version, in the left column, rather than the new one, in the
    /// right.
    pub old: bool,
}

/// A line of a head file as it was reviewed at an earlier revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewedLine<S = crate::state::SideKey> {
    /// The unit that was reviewed, on a recorded revision, so its ID never names another.
    pub unit: UnitId,
    /// That head file.
    pub side: S,
    /// The zero-based line there.
    pub line: usize,
}

impl StoredCell {
    fn width(&self) -> usize {
        display_width(&self.text)
    }
}

/// Where a move's note leads: the move, and the unit and lines at its other end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// The move, which tells two moves into one unit apart.
    pub id: review_core::MoveId,
    /// The unit at the move's other end.
    pub unit: UnitId,
    /// The lines at the move's other end.
    pub place: review_core::Location,
}

/// One of the tool's own lines: a header, a gap, a note, a move or a description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// What the line is.
    pub kind: RowKind,
    /// Its text.
    pub text: String,
    /// For a header, the review state badge of its first unit.
    pub badge: Option<Badge>,
    /// For a move, the move and its other end.
    pub link: Option<Link>,
    /// What toggling this row folds; for a hunk's header, what Enter on the hunk expands or
    /// folds: a noise file's change, whose rule or code shows.
    pub fold: Option<Fold>,
    /// For a unit header, the named scopes around the unit, such as `impl Ledger › fn apply`.
    pub scope: Option<String>,
    /// For a unit header, a short label of what kind of change it is, such as
    /// "reformatted only", "whitespace changed · not proven equivalent" or "changed since
    /// revision 1"; never its review state, which the frame's badge says when it is drawn
    /// ([`Note::header_tag`]).
    pub tag: Option<String>,
    /// For a hunk's header, whether the hunk is folded, which its row then is, of
    /// [`RowKind::Fold`].
    pub folded: bool,
    /// For a rule standing for a unit's lines, the cells the first line it hides is indented
    /// by, tabs expanded as the code shows them.
    pub indent: usize,
    /// For a folded unit's rule, where the lines it hides are, such as `L27–29`, its text then
    /// saying what they are, such as `1 line → 3 lines`; `None` for a unit without lines, whose
    /// text says what it changes.
    pub lines: Option<String>,
}

impl Note {
    /// The line `kind` showing `text`, and nothing more.
    fn plain(kind: RowKind, text: String) -> Self {
        Self {
            kind,
            text,
            badge: None,
            link: None,
            fold: None,
            scope: None,
            tag: None,
            folded: false,
            indent: 0,
            lines: None,
        }
    }

    /// What Enter does on the row, shown after its text: following a move to its other end,
    /// showing the code a noise file's rule hides or a data entry's text, or showing or folding
    /// the moves a data view's summary holds.
    #[must_use]
    pub fn hint(&self) -> Option<&'static str> {
        match self.kind {
            RowKind::Moved if self.link.is_some() => Some("⏎ follow"),
            RowKind::Fold if self.fold == Some(Fold::Expand) => Some("⏎ shows the code"),
            // An entry's header has a tag; the row that names a list has none.
            RowKind::DataPath | RowKind::DataMoved | RowKind::DataContainer
                if self.tag.is_some() =>
            {
                Some("⏎ text")
            }
            RowKind::Package => Some("⏎ text"),
            RowKind::DataGroup if self.folded => Some("⏎ expands"),
            RowKind::DataGroup => Some("⏎ folds"),
            _ => None,
        }
    }

    /// What a gap's or a fold row's rule says: a gap's count and the scopes of the hunk after
    /// it, or what a unit's rule hides, a folded unit's review state `badge` among it, and
    /// what Enter does on it.
    #[must_use]
    pub fn rule_label(&self, badge: Option<Badge>) -> String {
        let label = match (self.kind, &self.scope) {
            (RowKind::Gap, Some(scope)) => format!("{} · {scope}", self.text),
            (RowKind::Fold, _) if self.folded => self.folded_label(badge),
            _ => self.text.clone(),
        };
        match (self.kind, self.hint()) {
            (RowKind::Fold, Some(hint)) => format!("{label} · {hint}"),
            _ => label,
        }
    }

    /// A folded unit's rule at review state `badge`: where its lines are, what they are, its
    /// kind and its state, and the scopes around it, such as `L27–29 · 1 line → 3 lines
    /// reformatted only · auto-approved · impl Ledger › fn apply`; a unit without lines says
    /// what it changes, then its kind and state.
    ///
    /// Its lines lead, since they tell folds in one scope apart and a narrow pane cuts the end.
    fn folded_label(&self, badge: Option<Badge>) -> String {
        let words = [self.tag.as_deref(), badge.map(Badge::state)]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let text = &self.text;
        let Some(lines) = &self.lines else {
            return if words.is_empty() {
                text.clone()
            } else {
                format!("{text} · {words}")
            };
        };
        let what = if words.is_empty() {
            text.clone()
        } else {
            format!("{text} {words}")
        };
        match &self.scope {
            Some(scope) => format!("{lines} · {what} · {scope}"),
            None => format!("{lines} · {what}"),
        }
    }

    /// A unit header's tag, with `auto-approved` after it when `badge` says the unit was
    /// approved automatically, such as `reformatted only · auto-approved`.
    #[must_use]
    pub fn header_tag(&self, badge: Option<Badge>) -> Option<String> {
        let auto = (badge == Some(Badge::Auto)).then(|| Badge::Auto.state());
        let words: Vec<&str> = [self.tag.as_deref(), auto].into_iter().flatten().collect();
        (!words.is_empty()).then(|| words.join(" · "))
    }

    /// The most cells the note's row draws in from where code starts: a rule's label after at
    /// most six cells of lead and space around it, or else its text, then its tag, innermost
    /// scope and hint, each with at most three cells before it.
    ///
    /// Outer scopes count for nothing in a header, since they are cut first when room runs
    /// out; whatever else a row says, the code pans far enough for its end to show. The state
    /// word is drawn from the review state as it is now, which can change before the rows are
    /// laid out again, so a fold counts its longest, `auto-approved`.
    #[must_use]
    pub fn width(&self) -> usize {
        if matches!(self.kind, RowKind::Gap | RowKind::Fold) {
            return display_width(&self.rule_label(Some(Badge::Auto))) + 6;
        }
        let extra = |text: Option<&str>| text.map_or(0, |text| display_width(text) + 3);
        let inner = self
            .scope
            .as_deref()
            .map(|scope| scope.rsplit(" › ").next().unwrap_or(scope));
        let tag = self.header_tag(self.badge);
        display_width(&self.text) + extra(tag.as_deref()) + extra(inner) + extra(self.hint())
    }
}

/// A base line beside a head line.
///
/// A side without a line is padding, never a blank line: a real empty line is a cell with empty
/// text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredPair {
    pub left: Option<StoredCell>,
    pub right: Option<StoredCell>,
}

/// What a row shows.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Content {
    /// A range whose lines advance together on each side.
    Context(context::Run),
    /// A line of code across the whole width.
    Code(StoredCell),
    /// Two lines of code side by side, apart from the row, so a row of one line takes no room
    /// for two.
    Pair(Box<StoredPair>),
    /// One of the tool's own lines, across the whole width.
    Note(Note),
}

/// A row or a whole context range with the same owners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub file: usize,
    pub unit: UnitId,
    pub hunk: Option<usize>,
    /// Index of the first unified entry this one shows.
    source: usize,
    body: Content,
}

impl Entry {
    /// What the row shows, which decides its color: its cell's kind, [`RowKind::Pair`], or its
    /// note's kind.
    #[must_use]
    pub fn kind(&self) -> RowKind {
        match &self.body {
            Content::Context(_) => RowKind::Context,
            Content::Code(cell) => cell.kind,
            Content::Pair(_) => RowKind::Pair,
            Content::Note(note) => note.kind,
        }
    }

    /// The row's note, when it is one of the tool's own lines.
    #[must_use]
    pub fn note(&self) -> Option<&Note> {
        match &self.body {
            Content::Note(note) => Some(note),
            Content::Context(_) | Content::Code(_) | Content::Pair(_) => None,
        }
    }

    /// The row's lines of code by side, as [`ScreenRow::shown`] names them: the line across
    /// the width or a pair's left line, then a pair's right line.
    #[must_use]
    pub fn sides(&self) -> [Option<&StoredCell>; 2] {
        match &self.body {
            Content::Code(cell) => [Some(cell), None],
            Content::Pair(pair) => [pair.left.as_ref(), pair.right.as_ref()],
            Content::Note(_) | Content::Context(_) => [None, None],
        }
    }
}

/// A unit's review state as its header shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Badge {
    /// Needs review: new, or explicitly unseen.
    Unreviewed,
    /// Seen, possibly carried from an earlier revision.
    Seen,
    /// Accepted, possibly carried.
    Accepted,
    /// Approved automatically as proven formatting-only, without a mark.
    Auto,
    /// Flagged, possibly carried.
    Flagged,
    /// Reviewed in an earlier revision, but changed since.
    Changed,
}

impl Badge {
    /// The badge of a unit that stands at `standing`.
    #[must_use]
    pub fn of(standing: Standing) -> Self {
        match standing {
            Standing::Open => Self::Unreviewed,
            Standing::AutoApproved => Self::Auto,
            Standing::Reviewed(verdict) => match verdict {
                Verdict::Seen => Self::Seen,
                Verdict::Accepted => Self::Accepted,
                Verdict::Flagged => Self::Flagged,
            },
            Standing::Changed => Self::Changed,
        }
    }

    /// What a folded unit's rule says of the state, such as `to review` or `auto-approved`.
    #[must_use]
    pub fn state(self) -> &'static str {
        match self {
            Self::Unreviewed | Self::Changed => "to review",
            Self::Seen => "seen",
            Self::Accepted => "accepted",
            Self::Auto => "auto-approved",
            Self::Flagged => "flagged",
        }
    }

    /// Whether the badge counts as reviewed: marked with any verdict or approved
    /// automatically.
    #[must_use]
    pub fn is_reviewed(self) -> bool {
        matches!(
            self,
            Self::Seen | Self::Accepted | Self::Auto | Self::Flagged
        )
    }
}

/// A file section of the list: what its sticky header shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSection {
    /// The path at the head, or at the base for a deletion.
    pub path: String,
    /// The path at the base, when the file was renamed.
    pub old_path: Option<String>,
    /// Added lines over the section's units.
    pub added: usize,
    /// Removed lines over the section's units.
    pub removed: usize,
    /// Reviewed units of the section.
    pub reviewed: usize,
    /// Units of the section.
    pub total: usize,
    /// Flagged units of the section.
    pub flagged: usize,
    /// Units changed since they were reviewed.
    pub changed: usize,
    /// Whether every chunk of the file is proven formatting-only.
    pub formatting_only: bool,
    /// Whether code moved into or out of the file.
    pub moved: bool,
    /// The noise category, such as "generated" or "lockfile".
    pub noise: Option<&'static str>,
    /// The header's row.
    pub header_row: usize,
    /// Whether the file exists at the head, so it can be shown in full.
    pub has_head: bool,
    /// The head file's line count, once its text has loaded.
    pub lines: Option<usize>,
    /// The section's units, in review order.
    pub units: Vec<UnitId>,
    /// How the file changed, for its kind letter and color.
    pub change: Option<review_core::FileChangeSummary>,
}

/// A file's text, for showing it in full.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FullText {
    /// The head file's lines, without terminators.
    pub lines: Vec<String>,
    /// The index of the longest line, which sets the width a list of the lines scrolls to.
    pub longest: usize,
    widths: Vec<Vec<usize>>,
}

/// The cells a tab takes.
pub const TAB_CELLS: usize = 4;

/// The view's folds, which [`build`] applies.
#[derive(Debug, Clone)]
pub struct Folds {
    /// Unchanged lines shown around each hunk.
    pub context: usize,
    /// Head files' text, by path, for context lines.
    pub texts: HashMap<String, Arc<FullText>>,
    /// Extra unchanged lines revealed in a gap, by path and the head line the gap ends at.
    pub gaps: HashMap<(String, usize), usize>,
    /// Units whose bodies the reviewer folded.
    pub units: HashSet<UnitId>,
    /// Approved units the reviewer unfolded; other approved units show only their header,
    /// unless `approved` shows them all or they are reformatting that reads on between other
    /// code in their display hunk ([`Layout::is_folded`]).
    pub opened: HashSet<UnitId>,
    /// Whether approved units fold by default in the hunks view.
    pub approved: Approved,
    /// How much of a file its section shows: the whole file without hunk headers, or each hunk
    /// with a few lines around it.
    pub view: DiffView,
    /// The layout the rows are presented in: unified shows a changed line once where it can,
    /// side by side always both versions.
    pub layout: DiffLayout,
    /// Whether the layout is one file's diff, without file headers: an empty row stands in for
    /// its header.
    pub single_file: bool,
    /// Marks the reviewer made that are still saving, by unit: an approval folds its hunk the
    /// moment it is made, so the rows change only when the reviewer acts, never later when the
    /// save lands.
    pub pending: HashMap<UnitId, review_core::MarkVerdict>,
    /// Moves and noise files' changes expanded to show their code.
    pub expanded: HashSet<UnitId>,
    /// Both versions' highlights and scopes, by display path, once they are computed.
    pub syntax: HashMap<String, Arc<FileSyntax>>,
    /// What the selected changed PDF's unit shows, once its versions are read.
    pub pdf: Option<PdfRows>,
    /// What the selected data file's data view shows, once its data is read: its file shows
    /// its changes by path in place of its text, or its text under why it cannot.
    pub data: Option<DataView>,
}

/// What a changed PDF's opaque unit shows: its page navigator and the text diff of the page
/// pair it selects, why it shows as a binary file, or that no engine reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct PdfRows {
    /// The PDF's display path.
    pub path: String,
    /// What its unit shows.
    pub shows: PdfShows,
}

/// What the rows of a PDF's page pair show.
#[derive(Debug, Clone, PartialEq)]
pub enum PageRows {
    /// The changes from the base page's text to the head page's, in order.
    Edits(Arc<Vec<Chunk>>),
    /// Passages that only moved, at their places in the head page.
    Moved(Arc<Vec<MovedPassage>>),
}

/// A passage of a PDF page that moved unchanged, as one of [`PageRows::Moved`].
#[derive(Debug, Clone, PartialEq)]
pub struct MovedPassage {
    /// The passage arriving at its place in the head page's rows.
    pub chunk: Chunk,
    /// Its first row in the base page's rows, zero-based.
    pub from: usize,
}

/// What a changed PDF's unit shows.
#[derive(Debug, Clone, PartialEq)]
pub enum PdfShows {
    /// The navigator's line and what the selected page pair's rows show, whose lines are in
    /// no file.
    Page {
        /// The navigator's line, such as `Base 2/8 → Head 4/9 · reordered`.
        navigator: String,
        /// What its rows show.
        rows: PageRows,
    },
    /// Why the PDF shows as a binary file, such as `head is encrypted`.
    Binary(String),
    /// What its unit's header says in place of `binary content changed` where no engine reads
    /// PDFs, such as `PDF preview unavailable in this build`.
    Unavailable(String),
}

impl Folds {
    /// Where `unit` stands as the reviewer last left it: its mark still saving, else the
    /// engine's standing.
    fn standing(&self, view: &Source<'_>, unit: UnitId) -> Option<Standing> {
        match self.pending.get(&unit) {
            Some(&verdict) => Some(crate::state::pending_standing(verdict)),
            None => view.standing(unit),
        }
    }

    /// Whether `unit` folds as approved: in the hunks view, while approved units fold, when it
    /// is approved (seen, accepted or approved automatically, and unchanged since, or by a mark
    /// still saving) and the reviewer has not unfolded it. Flagged and unreviewed units always
    /// show.
    fn folds_approved(&self, view: &Source<'_>, unit: UnitId) -> bool {
        if self.view == DiffView::File || self.approved == Approved::Shown {
            return false;
        }
        self.standing(view, unit).is_some_and(Standing::is_approved) && !self.opened.contains(&unit)
    }
}

/// What a unit of a file section shows in its place.
enum UnitShows<'h> {
    /// Its fold row alone ([`Layout::is_folded`]).
    Folded,
    /// Its body as its plan lays it out: its code, or the rows that stand for it, such as a
    /// move's note or a hidden noise change's rule.
    Body(BodyPlan<'h>),
}

/// A unit of a display hunk while its section decides what it shows.
enum Candidate<'h> {
    /// It folds whatever else shows: the reviewer folded it, or it folds as approved and is no
    /// reformatting whose own body draws code.
    Folded,
    /// Reformatting that folds as approved, unless it stands between code that shows for its own
    /// sake: its body, the plan, draws code.
    Approved(BodyPlan<'h>),
    /// It shows its body, `plan`, for its own sake; nothing of it shows where the view does not
    /// know it.
    Open(Option<BodyPlan<'h>>),
}

/// How the units of one file section show, decided once for the section from its display
/// hunks.
#[derive(Default)]
struct SectionShows<'h> {
    /// What each unit the view knows shows.
    units: HashMap<UnitId, UnitShows<'h>>,
    /// Units that share their display hunk with another unit, which no header row of their own
    /// cuts apart.
    grouped: HashSet<UnitId>,
}

impl<'h> SectionShows<'h> {
    /// Decides how the units of `group`, one file's, show under `folds`.
    ///
    /// A unit the reviewer folded shows its fold row alone, and so does one that
    /// [folds as approved](Folds::folds_approved), unless it is reformatting whose own body
    /// holds a line of code in a display hunk whose code shows for its own sake: its rows then
    /// read on between that code as one diff, where folding them would cut the code apart.
    /// Code shows for its own sake when its unit is neither folded by the reviewer nor folded as
    /// approved, and its body, as [`unit_body`] lays it out, holds a line of code, which a
    /// move's note or a hidden noise change's rule does not.
    fn of(view: &Source<'h>, group: &[UnitId], folds: &Folds) -> Self {
        let mut ordered = group.to_vec();
        // Unit IDs of one revision are in file and position order, as display hunks need.
        ordered.sort_unstable();
        let mut shows = Self::default();
        let reformatting = |unit| {
            view.unit(unit)
                .is_ok_and(|record| record.proof != Proof::Unproven)
        };
        for hunk in view.display_hunks(&ordered) {
            // Only a unit whose body can show has its plan made.
            let candidates: Vec<(UnitId, Candidate<'h>)> = hunk
                .iter()
                .map(|&unit| {
                    let candidate = if folds.units.contains(&unit) {
                        Candidate::Folded
                    } else if !folds.folds_approved(view, unit) {
                        Candidate::Open(BodyPlan::of(view, unit, folds))
                    } else if reformatting(unit)
                        && let Some(plan) = BodyPlan::of(view, unit, folds)
                        && draws_code(view, unit, &plan, folds)
                    {
                        Candidate::Approved(plan)
                    } else {
                        Candidate::Folded
                    };
                    (unit, candidate)
                })
                .collect();
            // Only reformatting folded as approved can read on, so whether the hunk's other
            // units draw code is asked only where there is some.
            let reads_on = candidates
                .iter()
                .any(|(_, candidate)| matches!(candidate, Candidate::Approved(_)))
                && candidates.iter().any(|(unit, candidate)| {
                    matches!(candidate, Candidate::Open(Some(plan))
                        if draws_code(view, *unit, plan, folds))
                });
            for (unit, candidate) in candidates {
                let outcome = match candidate {
                    Candidate::Open(Some(plan)) => UnitShows::Body(plan),
                    Candidate::Approved(plan) if reads_on => UnitShows::Body(plan),
                    Candidate::Folded | Candidate::Approved(_) => UnitShows::Folded,
                    Candidate::Open(None) => continue,
                };
                shows.units.insert(unit, outcome);
            }
            if hunk.len() > 1 {
                shows.grouped.extend(hunk);
            }
        }
        shows
    }

    /// The plan of `unit`'s body, unless it shows its fold row alone or the view does not know
    /// it, when nothing of its body shows.
    fn plan(&self, unit: UnitId) -> Option<&BodyPlan<'h>> {
        match self.units.get(&unit)? {
            UnitShows::Body(plan) => Some(plan),
            UnitShows::Folded => None,
        }
    }

    /// Whether `unit` shows a rule standing for its lines alone, its fold row or a hidden noise
    /// change's rule, which claims no unchanged line around it.
    fn ruled(&self, unit: UnitId) -> bool {
        matches!(
            self.units.get(&unit),
            Some(UnitShows::Folded | UnitShows::Body(BodyPlan::Hidden(..)))
        )
    }

    /// Whether Enter on `unit`'s hunk shows or hides its code: it is a noise file's change that
    /// shows its body.
    fn expands(&self, unit: UnitId) -> bool {
        matches!(
            self.plan(unit),
            Some(BodyPlan::Hidden(..) | BodyPlan::Expanded(_))
        )
    }

    /// Whether `unit` shows its fold row alone.
    fn is_folded(&self, unit: UnitId) -> bool {
        matches!(self.units.get(&unit), Some(UnitShows::Folded))
    }

    /// The units that show their fold row alone.
    fn folded(&self) -> impl Iterator<Item = UnitId> {
        self.units
            .keys()
            .copied()
            .filter(|&unit| self.is_folded(unit))
    }
}

impl Default for Folds {
    fn default() -> Self {
        Self {
            context: 3,
            texts: HashMap::new(),
            gaps: HashMap::new(),
            units: HashSet::new(),
            opened: HashSet::new(),
            approved: Approved::Folded,
            view: DiffView::Hunks,
            layout: DiffLayout::Unified,
            single_file: false,
            pending: HashMap::new(),
            expanded: HashSet::new(),
            syntax: HashMap::new(),
            pdf: None,
            data: None,
        }
    }
}

/// A display hunk: what one stop of `j` and `k` selects and one press of Space marks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    /// The unit it marks.
    pub unit: UnitId,
    /// For one change of a unit that shows what changed since it was reviewed, that change as
    /// the engine made it, which Space approves alone; the unit's other changes are hunks of
    /// their own.
    pub change: Option<ShownRun>,
}

impl Hunk {
    /// The head lines of its change, for one change of a unit; `None` for a whole unit. The
    /// range is empty for a change that only removes lines, at the line after them.
    #[must_use]
    pub fn lines(&self) -> Option<Range<usize>> {
        self.change.as_ref().map(|change| change.new.range())
    }

    /// The head line its change starts at, for one change of a unit; `None` for a whole unit.
    #[must_use]
    pub fn at(&self) -> Option<usize> {
        self.change.as_ref().map(|change| change.new.start)
    }

    /// Whether it removes or replaces lines, which the new version does not show.
    pub(crate) fn removes_lines(&self, view: &Changes<'_>) -> bool {
        match &self.change {
            Some(change) => !change.removed.is_empty(),
            None => view
                .unit(self.unit)
                .ok()
                .and_then(|unit| unit.chunk())
                .is_some_and(|chunk| !chunk.removed.is_empty()),
        }
    }
}

/// The rows of one or more steps.
#[derive(Debug, Clone, Default)]
pub struct Layout {
    /// One entry per unchanged run, and one per other row.
    rows: Vec<Entry>,
    /// Logical starts of the entries in display order, followed by the end.
    starts: Vec<usize>,
    /// Logical starts in unified order, before pairing and spacing.
    unified: Vec<usize>,
    /// The display hunks, in row order.
    pub hunks: Vec<Hunk>,
    /// The header row of each unit: the first row of its first hunk.
    pub unit_rows: HashMap<UnitId, usize>,
    /// The file sections in display order.
    pub files: Vec<FileSection>,
    /// The widest full-width code line, in cells.
    ///
    /// Code and annotations render at different font sizes and indents, so the view compares
    /// the two in pixels and measures the wider one to set how far it scrolls sideways.
    pub widest_code: Option<usize>,
    /// The annotation row that takes the most cells, as (row, cells).
    pub widest_annotation: Option<(usize, usize)>,
    /// The most cells a side of a pair takes, which sets how far the side-by-side halves scroll.
    pub widest_half: usize,
    /// How the rows are presented.
    pub presentation: Presentation,
    /// Which displayed entry shows each unified entry.
    projected: Vec<usize>,
    /// What each display hunk's header says, by index into [`Self::hunks`], whether or not
    /// the hunk has a header row: the file view shows the selected hunk's in the file header.
    pub hunk_notes: Vec<Note>,
    /// Only lines taking more than one screen row need a record.
    wraps: Vec<wrap::Wrapped>,
    /// The room long lines wrapped at, `None` while they do not wrap.
    pub wrapped: Option<WrapRoom>,
    /// While a data file shows its changes by path, or a lockfile its packages, in place of its
    /// text, where its entries are; `None` for rows of text, which hold the hunks.
    pub data: Option<DataRows>,
    /// Units that show their fold row alone; see [`Self::is_folded`].
    folded: HashSet<UnitId>,
}

impl Layout {
    /// Whether `unit` shows its fold row alone: folded by the reviewer, or approved in the hunks
    /// view while approved units fold, the reviewer has not unfolded it, and it is not
    /// reformatting that reads on between other code that shows in its display hunk.
    ///
    /// The layout decides it once, so what shows and what the keys fold and unfold agree.
    #[must_use]
    pub fn is_folded(&self, unit: UnitId) -> bool {
        self.folded.contains(&unit)
    }

    #[cfg(test)]
    pub(crate) fn from_rows(rows: Vec<Entry>) -> Self {
        present(
            Self {
                rows,
                ..Self::default()
            },
            Presentation::default(),
        )
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The hunk that is exactly `hunk`, the same unit and the same change, or else where the
    /// reviewer was: [`Self::hunk_of`] its unit at its change's line.
    ///
    /// Only the first is the same review target; the second is a place to read on from.
    #[must_use]
    pub fn hunk_like(&self, hunk: &Hunk) -> Option<usize> {
        self.hunks
            .iter()
            .position(|own| own == hunk)
            .or_else(|| self.hunk_of(hunk.unit, hunk.at()))
    }

    /// The hunk of `unit`: its first, or with `at`, its change that holds that head line, else
    /// its first change after it, else its last hunk, as when that change was approved or
    /// folded.
    #[must_use]
    pub fn hunk_of(&self, unit: UnitId, at: Option<usize>) -> Option<usize> {
        let mut own = self
            .hunks
            .iter()
            .enumerate()
            .filter(|(_, hunk)| hunk.unit == unit);
        let Some(line) = at else {
            return own.next().map(|(index, _)| index);
        };
        let mut last = None;
        for (index, hunk) in own {
            let lines = hunk.lines();
            if lines.as_ref().is_some_and(|lines| lines.contains(&line))
                || lines.is_some_and(|lines| lines.start >= line)
            {
                return Some(index);
            }
            last = Some(index);
        }
        last
    }

    /// The row that shows zero-based `line` of `side`, with the half of the row it shows in: 0
    /// for the whole width or the left half, 1 for the right.
    #[must_use]
    pub fn row_of_line(&self, side: Side, line: usize) -> Option<(usize, usize)> {
        self.entries().find_map(|(rows, row)| {
            row.sides()
                .into_iter()
                .enumerate()
                .find_map(|(half, cell)| {
                    let first = match side {
                        Side::Head => cell?.head.as_ref()?.line,
                        Side::Base => cell?.base?,
                    };
                    let offset = line.checked_sub(first)?;
                    (offset < rows.len()).then_some((rows.start + offset, half))
                })
        })
    }
}

/// Lays out `units` (in review order) of `view` as unified rows, applying `folds`.
///
/// The rows' sources, indices and widths are final once [`present`](fn@present) has projected
/// them for a presentation, which the unified, compact one leaves as they are.
#[must_use]
#[tracing::instrument(skip_all, fields(units = units.len()))]
pub fn build(view: &Source<'_>, units: &[UnitId], folds: &Folds) -> Layout {
    build_until(view, units, folds, &|| false).unwrap_or_default()
}

/// Like [`build`], stopping before the next file section and returning `None` once `cancelled`
/// reports that a newer layout request superseded this one.
#[tracing::instrument(skip_all, fields(units = units.len()))]
pub(crate) fn build_until(
    view: &Source<'_>,
    units: &[UnitId],
    folds: &Folds,
    cancelled: &impl Fn() -> bool,
) -> Option<Layout> {
    let mut layout = Layout::default();
    let notes = view.notes();
    let groups = file_groups(view, units);
    let file_units = file_units(view, &groups);
    for group in groups {
        if cancelled() {
            return None;
        }
        let file_index = layout.files.len();
        let Some(&first) = group.first() else {
            continue;
        };
        let mut section = file_section(view, &group, folds);
        if file_index > 0 {
            push_plain(
                &mut layout,
                file_index,
                first,
                RowKind::Spacer,
                String::new(),
            );
        }
        let header_row = layout.rows.len();
        section.header_row = header_row;
        let path = section.path.clone();
        // Reserve the header row beneath a single file's title to keep its code aligned.
        let (kind, label) = if folds.single_file {
            (RowKind::Spacer, String::new())
        } else {
            (RowKind::FileHeader, path.clone())
        };
        push_plain(&mut layout, file_index, first, kind, label);
        let outdated: Vec<&ResolvedNote> = notes
            .iter()
            .filter(|note| match &note.attached {
                NoteAttachment::File { path: lost } => {
                    path == *lost || section.old_path.as_ref() == Some(lost)
                }
                NoteAttachment::Unit { .. } => false,
            })
            .collect();
        layout.files.push(section);
        let shows = SectionShows::of(view, &group, folds);
        layout.folded.extend(shows.folded());
        if !folds.single_file
            && folds.view == DiffView::Hunks
            && group.iter().all(|&unit| shows.is_folded(unit))
        {
            for unit in group {
                layout.unit_rows.entry(unit).or_insert(header_row);
            }
            continue;
        }
        for note in outdated {
            let tag = format!("outdated note · {}", note.written_on);
            push_review_note(&mut layout, file_index, first, tag, &note.text);
        }
        if data::lay_out(&mut layout, file_index, first, &path, folds) {
            continue;
        }
        section_rows(
            &mut layout,
            view,
            file_index,
            &group,
            file_units.get(&path).map_or(&[][..], Vec::as_slice),
            &shows,
            folds.texts.get(&path),
            folds,
            &notes,
        );
    }
    Some(layout)
}

/// Every unit of the files `groups` lay out, by display path, from one pass over the
/// revision's files: a section's context leaves out the file's changes in other groups, and a
/// folder's diff has many sections.
fn file_units(view: &Source<'_>, groups: &[Vec<UnitId>]) -> HashMap<String, Vec<UnitId>> {
    let paths: HashSet<&str> = groups
        .iter()
        .filter_map(|group| view.file(*group.first()?).ok())
        .map(review_core::analysis::FileChange::display_path)
        .collect();
    let mut units: HashMap<String, Vec<UnitId>> = HashMap::new();
    for file in view.diff().files {
        let path = file.display_path();
        if paths.contains(path) {
            units
                .entry(path.to_owned())
                .or_default()
                .extend(file.units.iter().map(|&index| view.id(index)));
        }
    }
    units
}

/// Splits `units` into runs of consecutive units of one file.
fn file_groups(view: &Source<'_>, units: &[UnitId]) -> Vec<Vec<UnitId>> {
    let mut groups: Vec<Vec<UnitId>> = Vec::new();
    let mut current = None;
    for &unit in units {
        let file = view.unit(unit).ok().map(|unit| unit.file);
        match groups.last_mut() {
            Some(group) if file == current => group.push(unit),
            _ => {
                groups.push(vec![unit]);
                current = file;
            }
        }
    }
    groups
}

/// Summarizes the file of `group` for its header.
fn file_section(view: &Source<'_>, group: &[UnitId], folds: &Folds) -> FileSection {
    let file = group.first().and_then(|&unit| view.file(unit).ok());
    let path = file.map_or_else(String::new, |file| file.display_path().to_owned());
    let old_path = file.and_then(|file| match (&file.old, &file.new) {
        (Some(old), Some(new)) if old.path != new.path => Some(old.path.clone()),
        _ => None,
    });
    let (mut added, mut removed, mut reviewed, mut flagged, mut changed) = (0, 0, 0, 0, 0);
    let mut moved = false;
    for &unit in group {
        if let Ok(record) = view.unit(unit) {
            moved |= record.moved;
            if let Some(chunk) = record.chunk() {
                added += chunk.added.lines().count();
                removed += chunk.removed.lines().count();
            }
        }
        match view.standing(unit).map(Badge::of) {
            Some(Badge::Flagged) => {
                reviewed += 1;
                flagged += 1;
            }
            Some(badge) if badge.is_reviewed() => reviewed += 1,
            Some(Badge::Changed) => changed += 1,
            _ => {}
        }
    }
    let total = group.len();
    FileSection {
        has_head: file.is_some_and(|file| file.new.is_some()),
        lines: folds.texts.get(&path).map(|text| text.lines.len()),
        formatting_only: file.is_some_and(|file| file.formatting_only),
        noise: file
            .and_then(|file| file.noise)
            .map(review_core::analysis::NoiseCategory::name),
        path,
        old_path,
        added,
        removed,
        reviewed,
        total,
        flagged,
        changed,
        moved,
        header_row: 0,
        units: group.to_vec(),
        change: group.first().and_then(|&unit| view.file_change(unit).ok()),
    }
}

/// A row showing `note`; its source is set when the rows are presented.
fn note_row(file: usize, unit: UnitId, hunk: Option<usize>, note: Note) -> Entry {
    Entry {
        file,
        unit,
        hunk,
        source: 0,
        body: Content::Note(note),
    }
}

/// A row showing `cell` across the width.
pub(crate) fn code_row(file: usize, unit: UnitId, hunk: Option<usize>, cell: StoredCell) -> Entry {
    Entry {
        file,
        unit,
        hunk,
        source: 0,
        body: Content::Code(cell),
    }
}

/// A line of code `kind` with no position, highlights or line-ending marker yet.
pub(crate) fn plain_cell(kind: RowKind, text: String) -> StoredCell {
    StoredCell {
        kind,
        content_len: text.len(),
        text,
        highlights: Vec::new(),
        deleted: Vec::new(),
        unmarked: Vec::new(),
        head: None,
        base: None,
        quiet: false,
        moved: false,
        reviewed: None,
        slot: None,
        source: None,
    }
}

fn push_plain(layout: &mut Layout, file: usize, unit: UnitId, kind: RowKind, text: String) {
    layout
        .rows
        .push(note_row(file, unit, None, Note::plain(kind, text)));
}

/// Pushes one row of a unit body.
struct Pusher<'a> {
    layout: &'a mut Layout,
    file: usize,
    unit: UnitId,
    /// The display hunk the rows belong to; none for rows no hunk owns, such as a data
    /// file's entries, which nothing marks.
    hunk: Option<usize>,
    /// Whether the unit's code draws without emphasis, as a formatting-only change does.
    quiet: bool,
    /// Whether the lines pushed now are moved code.
    moved: bool,
    /// Whether a changed line may show once, as the unified layout shows it.
    once: bool,
    /// The first row side by side the next script's lines take, so the lines of two scripts
    /// in one hunk never share a row.
    slots: usize,
}

impl Pusher<'_> {
    /// A line of the current unit's code, to adjust before adding it.
    fn cell(&self, kind: RowKind, text: String) -> StoredCell {
        StoredCell {
            quiet: self.quiet,
            moved: self.moved,
            ..plain_cell(kind, text)
        }
    }

    /// Adds a line of code of the current unit's hunk.
    fn add_cell(&mut self, cell: StoredCell) {
        self.layout
            .rows
            .push(code_row(self.file, self.unit, self.hunk, cell));
    }

    /// Adds one of the tool's own lines to the current unit's hunk.
    fn add_note(&mut self, note: Note) {
        self.layout
            .rows
            .push(note_row(self.file, self.unit, self.hunk, note));
    }

    fn push(&mut self, kind: RowKind, text: String) {
        self.add_note(Note::plain(kind, text));
    }

    /// Pushes the lines of one chunk side, with their highlights and line-ending markers;
    /// added lines carry their head-file position.
    /// Lines inside each of `moved`, which do not overlap, show as one linked move row instead,
    /// unless the move is expanded.
    fn side(&mut self, side: &ChunkSide<'_>, moved: &[MovedSpan<'_>]) {
        let ChunkSide {
            text,
            highlights,
            unmarked,
            kind,
            head,
            base,
            slots,
        } = *side;
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let folded = fold_moved(&lines, moved);
        let mut offset = 0;
        for (index, line) in lines.iter().copied().enumerate() {
            let within = folded.iter().find(|(_, range, _)| range.contains(&index));
            if let Some((span, range, blanks)) = within {
                if index == range.start {
                    let unit = self.unit;
                    let mut description = move_text(span.found, span.source);
                    if *blanks > 0 {
                        description = format!("{description} · +{}", plural(*blanks, "blank line"));
                    }
                    self.add_note(Note {
                        link: Some(link(span.found, unit)),
                        ..Note::plain(RowKind::Moved, description)
                    });
                    if span.expanded
                        && !span.source
                        && let Some(script) = &span.found.script
                    {
                        // The move's edits say more than the moved lines themselves; their new
                        // side is this side's moved lines, and their old side the source's.
                        let start = head.map(|head| HeadLine {
                            path: head.path.clone(),
                            line: head.line + span.lines.start,
                        });
                        let source = span.found.source.location.line.saturating_sub(1);
                        let old = span.from.as_ref().map(|side| SourceLine {
                            side: side.clone(),
                            line: source,
                        });
                        self.move_edits(script, start.as_ref(), old.as_ref());
                    }
                }
                let shows_inner = !span.source && span.found.script.is_some();
                if !span.expanded || shows_inner {
                    offset += line.len();
                    continue;
                }
            }
            let split = split_line_ending(line);
            let mut line_highlights: Vec<Range<usize>> = highlights
                .iter()
                .filter(|range| range.end > offset && range.start < offset + split.content.len())
                .map(|range| {
                    range.start.saturating_sub(offset)
                        ..(range.end - offset).min(split.content.len())
                })
                .collect();
            let text = with_ending(split.content, split.ending);
            // A line that keeps no code is new or gone whole, as its color says, so it marks
            // nothing.
            let line_unmarked = if kept_code(split.content, &line_highlights) == 0 {
                line_highlights.clear();
                Vec::new()
            } else {
                let whole = offset..offset + line.len();
                let changed = unmarked.on(kind == RowKind::Removed, whole, split.content.len());
                shown_changes(&changed, split.content.len(), &text)
            };
            let position = head.map(|head| HeadLine {
                path: head.path.clone(),
                line: head.line + index,
            });
            self.add_cell(StoredCell {
                content_len: split.content.len(),
                highlights: line_highlights,
                unmarked: line_unmarked,
                head: position,
                base: base.map(|start| start + index),
                moved: within.is_some(),
                slot: slots.get(index).map(|&row| Slot {
                    row,
                    old: kind == RowKind::Removed,
                }),
                ..self.cell(kind, text)
            });
            offset += line.len();
        }
    }

    /// Pushes the lines of `chunk` as its edit script shows them: each new line once where the
    /// layout allows it and nothing that changed would hide, and otherwise its old lines above
    /// its new ones, the words that changed marked, each in its row side by side.
    /// `old` says where its old lines are.
    fn edited_chunk(&mut self, chunk: &Chunk, head_path: Option<&str>, old: &OldLines) {
        let old_lines: Vec<&str> = chunk.removed.split_inclusive('\n').collect();
        let new: Vec<&str> = chunk.added.split_inclusive('\n').collect();
        let head = |line: usize| {
            head_path.map(|path| HeadLine {
                path: path.to_owned(),
                line: chunk.new.start + line,
            })
        };
        let first = self.slots;
        for shown in once::lines(once::Script::of(chunk), self.once) {
            let cell = match shown {
                once::Shown::Removed {
                    line,
                    words,
                    unmarked,
                    paired,
                } => {
                    let split = split_line_ending(old_lines.get(line).copied().unwrap_or_default());
                    let text = with_ending(split.content, split.ending);
                    let at = chunk.old.start + line;
                    StoredCell {
                        content_len: split.content.len(),
                        highlights: words,
                        unmarked: shown_changes(&unmarked, split.content.len(), &text),
                        base: matches!(old, OldLines::Base).then_some(at),
                        reviewed: match old {
                            OldLines::Reviewed(first) => Some(ReviewedLine {
                                line: first.line + at,
                                ..first.clone()
                            }),
                            OldLines::Base | OldLines::Nowhere => None,
                        },
                        slot: self.slot(first, paired.slot, true),
                        ..self.cell(RowKind::Removed, text)
                    }
                }
                once::Shown::Added {
                    line,
                    words,
                    unmarked,
                    paired,
                } => {
                    let split = split_line_ending(new.get(line).copied().unwrap_or_default());
                    let text = with_ending(split.content, split.ending);
                    StoredCell {
                        content_len: split.content.len(),
                        highlights: words,
                        unmarked: shown_changes(&unmarked, split.content.len(), &text),
                        head: head(line),
                        slot: self.slot(first, paired.slot, false),
                        ..self.cell(RowKind::Added, text)
                    }
                }
                once::Shown::Once {
                    line,
                    text,
                    inserted,
                    deleted,
                    unchanged,
                    ..
                } => {
                    let split = split_line_ending(new.get(line).copied().unwrap_or_default());
                    let cell = self.cell(RowKind::Edited, with_ending(&text, split.ending));
                    StoredCell {
                        content_len: text.len(),
                        highlights: inserted,
                        deleted,
                        head: head(line),
                        // A line whose group changed only its layout reads as a reformatting.
                        quiet: cell.quiet || unchanged,
                        ..cell
                    }
                }
            };
            self.add_cell(cell);
        }
    }

    /// The place side by side of row `row` of a script whose rows start at `first`, of its old
    /// side or its new one, which takes the rows up to it; none unified, where lines have no
    /// place side by side.
    fn slot(&mut self, first: usize, row: usize, old: bool) -> Option<Slot> {
        if self.once {
            return None;
        }
        let row = first + row;
        self.slots = self.slots.max(row + 1);
        Some(Slot { row, old })
    }

    /// The row side by side of each line of `chunk`, of its old side and of its new side, as
    /// its edit script pairs them.
    fn chunk_slots(&mut self, chunk: &Chunk) -> ChunkSlots {
        let first = self.slots;
        let count = |text: &str| text.split_inclusive('\n').count();
        let mut slots = ChunkSlots {
            old: vec![first; count(&chunk.removed)],
            new: vec![first; count(&chunk.added)],
        };
        for shown in once::lines(once::Script::of(chunk), false) {
            let (side, line, row) = match shown {
                once::Shown::Removed { line, paired, .. } => (&mut slots.old, line, paired.slot),
                once::Shown::Added { line, paired, .. } => (&mut slots.new, line, paired.slot),
                once::Shown::Once { .. } => continue,
            };
            if let Some(slot) = side.get_mut(line) {
                *slot = first + row;
            }
            self.slots = self.slots.max(first + row + 1);
        }
        slots
    }

    /// Pushes the head lines of `chunk`, only reformatted, each once and quietly, numbered in the
    /// head file.
    fn reformatted(&mut self, chunk: &Chunk, head_path: Option<&str>) {
        for (line, text) in chunk.added.split_inclusive('\n').enumerate() {
            let split = split_line_ending(text);
            let cell = StoredCell {
                content_len: split.content.len(),
                head: head_path.map(|path| HeadLine {
                    path: path.to_owned(),
                    line: chunk.new.start + line,
                }),
                ..self.cell(RowKind::Edited, with_ending(split.content, split.ending))
            };
            self.add_cell(cell);
        }
    }

    /// Pushes a move's edits as its edit script shows them, as moved code: each line once where
    /// the layout allows it and nothing that changed would hide, in the move's color, the words
    /// it inserted marked and the ones it deleted shown deleted where they stood, and otherwise
    /// its old lines above its new ones, marked with the words they changed.
    /// Side by side, each column shows its own side's lines, the source's numbered from `old` in
    /// the base and the target's from `head`, each line beside the one it pairs with, the lines
    /// the move kept in its color.
    fn move_edits(
        &mut self,
        script: &MoveScript,
        head: Option<&HeadLine>,
        old: Option<&SourceLine>,
    ) {
        let ends = MoveEnds {
            source: script.source.split_inclusive('\n').collect(),
            target: script.target.split_inclusive('\n').collect(),
            head,
            old,
        };
        let shown = once::lines(
            once::Script {
                removed: &script.source,
                added: &script.target,
                edits: &script.edits,
            },
            self.once,
        );
        let first = self.slots;
        for shown in shown {
            let cell = match shown {
                once::Shown::Removed {
                    line,
                    words,
                    unmarked,
                    paired,
                } => {
                    let split =
                        split_line_ending(ends.source.get(line).copied().unwrap_or_default());
                    let text = with_ending(split.content, split.ending);
                    let kind = if paired.unchanged {
                        RowKind::NestedSame
                    } else {
                        RowKind::NestedOld
                    };
                    // Its colors are those of the line it is in the file it leaves.
                    StoredCell {
                        content_len: split.content.len(),
                        highlights: words,
                        unmarked: shown_changes(&unmarked, split.content.len(), &text),
                        base: ends.base(Some(line)),
                        source: ends.source(line),
                        slot: self.slot(first, paired.slot, true),
                        ..self.cell(kind, text)
                    }
                }
                once::Shown::Added {
                    line,
                    words,
                    unmarked,
                    paired,
                } => {
                    let split = ends.target_line(line);
                    let text = with_ending(split.content, split.ending);
                    let kind = if paired.unchanged {
                        RowKind::NestedSame
                    } else {
                        RowKind::NestedNew
                    };
                    StoredCell {
                        content_len: split.content.len(),
                        highlights: words,
                        unmarked: shown_changes(&unmarked, split.content.len(), &text),
                        head: ends.head(line),
                        slot: self.slot(first, paired.slot, false),
                        ..self.cell(kind, text)
                    }
                }
                once::Shown::Once {
                    line,
                    old,
                    text,
                    inserted,
                    deleted,
                    ..
                } => StoredCell {
                    content_len: text.len(),
                    highlights: inserted,
                    deleted,
                    head: ends.head(line),
                    base: ends.base(old),
                    source: old.and_then(|old| ends.source(old)),
                    ..self.cell(
                        RowKind::NestedSame,
                        with_ending(&text, ends.target_line(line).ending),
                    )
                },
            };
            self.add_cell(StoredCell {
                moved: true,
                ..cell
            });
        }
    }

    fn chunk(&mut self, chunk: &Chunk, head_path: Option<&str>) {
        self.chunk_with_moves(chunk, head_path, &[], &[]);
    }

    fn chunk_with_moves(
        &mut self,
        chunk: &Chunk,
        head_path: Option<&str>,
        removed: &[MovedSpan<'_>],
        added: &[MovedSpan<'_>],
    ) {
        if removed.is_empty() && added.is_empty() && !self.moved {
            if !self.quiet {
                self.edited_chunk(chunk, head_path, &OldLines::Base);
                return;
            }
            // Code the proof shows is only reformatted reads once, in its new layout, where the
            // layout shows one copy; side by side keeps both versions, and a unit that only
            // removes lines shows them, quietly, as it has no new layout.
            if self.once && !chunk.added.is_empty() {
                self.reformatted(chunk, head_path);
                return;
            }
        }
        // Moved code shows its own way, line for line, each line side by side beside the one
        // its script pairs it with; unified, no line has a row side by side.
        let slots = if self.once {
            ChunkSlots::default()
        } else {
            self.chunk_slots(chunk)
        };
        let unmarked = once::UnmarkedSteps::of(once::Script::of(chunk));
        let old = ChunkSide {
            text: &chunk.removed,
            highlights: &chunk.removed_highlights(),
            unmarked: &unmarked,
            kind: RowKind::Removed,
            head: None,
            base: Some(chunk.old.start),
            slots: &slots.old,
        };
        self.side(&old, removed);
        let head = head_path.map(|path| HeadLine {
            path: path.to_owned(),
            line: chunk.new.start,
        });
        let new = ChunkSide {
            text: &chunk.added,
            highlights: &chunk.added_highlights(),
            unmarked: &unmarked,
            kind: RowKind::Added,
            head: head.as_ref(),
            base: None,
            slots: &slots.new,
        };
        self.side(&new, added);
    }
}

/// The lines of one side of a chunk, `lines`, that each of `moved` folds into its note, in
/// order, with how many of them are blank lines beside its own: blank lines right beside a
/// moved block fold into it rather than standing alone, unless another moved block takes them
/// first.
fn fold_moved<'s, 'm>(
    lines: &[&str],
    moved: &'s [MovedSpan<'m>],
) -> Vec<(&'s MovedSpan<'m>, Range<usize>, usize)> {
    let blank = |index: usize| lines.get(index).is_some_and(|line| line.trim().is_empty());
    let mut order: Vec<&MovedSpan<'_>> = moved.iter().collect();
    order.sort_by_key(|span| span.lines.start);
    let mut folded: Vec<(&MovedSpan<'_>, Range<usize>, usize)> = Vec::new();
    for (at, span) in order.iter().enumerate() {
        let floor = folded.last().map_or(0, |(_, range, _)| range.end);
        let ceiling = order
            .get(at + 1)
            .map_or(lines.len(), |next| next.lines.start);
        let (mut start, mut end) = (span.lines.start, span.lines.end);
        while start > floor && blank(start - 1) {
            start -= 1;
        }
        while end < ceiling && blank(end) {
            end += 1;
        }
        let blanks = (span.lines.start - start) + (end - span.lines.end);
        folded.push((span, start..end, blanks));
    }
    folded
}

/// Whether one side of a chunk, its lines `text`, draws a line of code beside the lines
/// `moved` takes or brings, as [`Pusher::side`] lays it out: a line no move folds, or one of a
/// move the reviewer opened, which shows its lines or its edits.
fn side_draws_code(text: &str, moved: &[MovedSpan<'_>]) -> bool {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let folded = fold_moved(&lines, moved);
    (0..lines.len()).any(|index| {
        folded
            .iter()
            .find(|(_, range, _)| range.contains(&index))
            .is_none_or(|(span, ..)| span.expanded)
    })
}

/// One side of a chunk as its lines show one by one.
#[derive(Clone, Copy)]
struct ChunkSide<'a> {
    /// Its lines, each with its line ending.
    text: &'a str,
    /// The words its lines changed, in `text`'s bytes.
    highlights: &'a [Range<usize>],
    /// The steps of its chunk's script that its lines' marks may leave unshown.
    unmarked: &'a once::UnmarkedSteps,
    /// Removed or added.
    kind: RowKind,
    /// Where its first line is in the head file, for an added side.
    head: Option<&'a HeadLine>,
    /// Where its first line is in the base file, for a removed side.
    base: Option<usize>,
    /// The row side by side of each of its lines.
    slots: &'a [usize],
}

/// A move's two runs of lines as its edits show them, and where each starts: the target's in
/// the head, the source's in the base of the file it leaves.
struct MoveEnds<'a> {
    /// The source lines, each with its line ending.
    source: Vec<&'a str>,
    /// The target lines, each with its line ending.
    target: Vec<&'a str>,
    head: Option<&'a HeadLine>,
    old: Option<&'a SourceLine>,
}

impl MoveEnds<'_> {
    /// Target line `line` in the head.
    fn head(&self, line: usize) -> Option<HeadLine> {
        self.head.map(|head| HeadLine {
            path: head.path.clone(),
            line: head.line + line,
        })
    }

    /// Source line `line` in the base, where there is one.
    fn base(&self, line: Option<usize>) -> Option<usize> {
        Some(self.old?.line + line?)
    }

    /// Source line `line` in the base of the file the move leaves.
    fn source(&self, line: usize) -> Option<SourceLine> {
        self.old.map(|old| SourceLine {
            side: old.side.clone(),
            line: old.line + line,
        })
    }

    /// Target line `line` split from its ending.
    fn target_line(&self, line: usize) -> review_core::SplitLine<'_> {
        split_line_ending(self.target.get(line).copied().unwrap_or_default())
    }
}

/// The row side by side of each line of a chunk, of its old side and of its new side.
#[derive(Default)]
struct ChunkSlots {
    old: Vec<usize>,
    new: Vec<usize>,
}

/// Pushes the header row of display hunk `hunk`, as its note says: where it is, what kind of
/// change it is, and the scopes around it.
/// It is the header row of its unit when the unit has none yet.
fn hunk_header(layout: &mut Layout, file: usize, hunk: usize) {
    let (Some(unit), Some(note)) = (
        layout.hunks.get(hunk).map(|hunk| hunk.unit),
        layout.hunk_notes.get(hunk).cloned(),
    ) else {
        return;
    };
    layout.unit_rows.entry(unit).or_insert(layout.rows.len());
    layout.rows.push(note_row(file, unit, Some(hunk), note));
}

/// The row of folded unit `unit`, whose hunk's header says `header`: a rule like a gap's at the
/// indentation of the first line it hides, naming how many lines it hides, what they are and
/// where they are, the scopes around them and their lines, so it claims nothing about the code
/// after it, as a header would. Its review state is the frame's, which [`Note::rule_label`]
/// puts among them when it is drawn.
///
/// Its lines are all the unit replaces, such as `40 lines → 1 line`, or the new ones it adds
/// or the removed ones of a unit that only removes, named as [`rule_lines`] does; a unit without
/// lines, such as a rename, says what it changes.
fn fold_note(view: &Source<'_>, unit: UnitId, header: &Note) -> Note {
    let chunk = view.unit(unit).ok().and_then(|record| record.chunk());
    let (what, indent) = match chunk {
        Some(chunk) if chunk.added.is_empty() => (
            plural(chunk.old.len, "removed line"),
            indentation(&chunk.removed),
        ),
        Some(chunk) if chunk.old.len == 0 || chunk.old.len == chunk.new.len => {
            (plural(chunk.new.len, "line"), indentation(&chunk.added))
        }
        Some(chunk) => (
            format!(
                "{} → {}",
                plural(chunk.old.len, "line"),
                plural(chunk.new.len, "line")
            ),
            indentation(&chunk.added),
        ),
        None => (header.text.clone(), 0),
    };
    Note {
        kind: RowKind::Fold,
        text: what,
        indent,
        folded: true,
        lines: chunk.map(rule_lines),
        ..header.clone()
    }
}

/// The rule standing for `chunk`, a change in a `category` noise file, until the reviewer
/// expands it: where its lines are, what they are and how many it hides, such as
/// `L14 · snapshot · 1 added line hidden`, at the indentation of the first of them, as a
/// folded unit's rule.
///
/// It names the lines it hides as [`rule_lines`] does, and counts both sides of a change that
/// replaces some lines with fewer or more.
fn noise_rule(category: NoiseCategory, chunk: &Chunk) -> Note {
    let (hidden, first) = match (chunk.old.len, chunk.new.len) {
        (old, 0) => (plural(old, "removed line"), &chunk.removed),
        (0, new) => (plural(new, "added line"), &chunk.added),
        (old, new) if old == new => (plural(new, "changed line"), &chunk.added),
        (old, new) => (
            format!("{} → {}", plural(old, "line"), plural(new, "line")),
            &chunk.added,
        ),
    };
    let text = format!(
        "{} · {} · {hidden} hidden",
        rule_lines(chunk),
        category.name()
    );
    Note {
        fold: Some(Fold::Expand),
        indent: indentation(first),
        ..Note::plain(RowKind::Fold, text)
    }
}

/// Where the lines a rule standing for `chunk` hides are, by their own numbers: its head lines,
/// such as `L27–29`, or for a change that only removes lines, theirs in the base, such as
/// `base L21–22`.
fn rule_lines(chunk: &Chunk) -> String {
    if chunk.added.is_empty() {
        format!("base {}", line_span(&chunk.old.range()))
    } else {
        line_span(&chunk.new.range())
    }
}

/// Lines `lines`, zero-based and not empty, as a header names them, such as `L27` or `L27–29`.
fn line_span(lines: &Range<usize>) -> String {
    if lines.len() == 1 {
        format!("L{}", lines.start + 1)
    } else {
        format!("L{}–{}", lines.start + 1, lines.end)
    }
}

/// The cells the first line of `lines` is indented by, tabs expanded as the code shows them.
fn indentation(lines: &str) -> usize {
    let first = lines.lines().next().unwrap_or_default();
    let code = first.trim_start();
    display_width(first.strip_suffix(code).unwrap_or_default())
}

/// What the header of display hunk `hunk` says: where it is, what kind of change it is, and
/// the scopes around it; when Enter shows or hides its code, as `shows` says, that it does,
/// whether or not a header row shows.
fn hunk_note(
    layout: &Layout,
    view: &Source<'_>,
    file: usize,
    hunk: &Hunk,
    shows: &SectionShows<'_>,
    folds: &Folds,
) -> Note {
    let unit = hunk.unit;
    let scope = layout.files.get(file).and_then(|section| match hunk.at() {
        Some(line) => head_scope(&section.path, line, folds),
        None => unit_scope(view, &section.path, unit, folds),
    });
    let mut text = header(view, unit, hunk.lines().as_ref());
    let mut tag = header_tag(view, unit, folds);
    match pdf_of(view, unit, folds) {
        Some(PdfShows::Page { .. }) => "PDF".clone_into(&mut text),
        Some(PdfShows::Unavailable(why)) => why.clone_into(&mut text),
        Some(PdfShows::Binary(why)) => {
            tag = Some(tag.map_or_else(|| why.clone(), |tag| format!("{why} · {tag}")));
        }
        None => {}
    }
    Note {
        badge: folds.standing(view, unit).map(Badge::of),
        tag,
        scope,
        folded: layout.is_folded(unit),
        fold: shows.expands(unit).then_some(Fold::Expand),
        ..Note::plain(RowKind::Header, text)
    }
}

/// What `unit` shows as a changed PDF's opaque unit, when it is one whose versions were read.
fn pdf_of<'f>(view: &Source<'_>, unit: UnitId, folds: &'f Folds) -> Option<&'f PdfShows> {
    let pdf = folds.pdf.as_ref()?;
    let opaque = matches!(
        view.unit(unit).map(|record| &record.kind),
        Ok(UnitKind::File(
            FileUnit::Binary | FileUnit::NotUtf8 | FileUnit::Oversized
        ))
    );
    let path = view.file(unit).ok()?.display_path();
    (opaque && path == pdf.path).then_some(&pdf.shows)
}

/// The scopes around head line `line` of the file at `path`, once its syntax is known.
fn head_scope(path: &str, line: usize, folds: &Folds) -> Option<String> {
    let side = folds.syntax.get(path)?.head.as_ref()?;
    let enclosing = side.scopes.enclosing(line);
    (!enclosing.is_empty()).then(|| breadcrumb(&enclosing))
}

/// The scopes around `unit` of the file at `path`, such as `impl Ledger › fn apply`, once its
/// syntax is known.
fn unit_scope(view: &Source<'_>, path: &str, unit: UnitId, folds: &Folds) -> Option<String> {
    let anchor = view.scope_anchor(unit).ok().flatten()?;
    let syntax = folds.syntax.get(path)?;
    let side = match anchor.side {
        Side::Head => syntax.head.as_ref(),
        Side::Base => syntax.base.as_ref(),
    }?;
    let enclosing = side.scopes.enclosing(anchor.line);
    (!enclosing.is_empty()).then(|| breadcrumb(&enclosing))
}

/// A note's lines, one per row; an empty note still takes one.
fn note_lines(text: &str) -> Vec<&str> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() { vec![""] } else { lines }
}

/// The label of a proven formatting-only unit.
const REFORMATTED: &str = "reformatted only";

/// The label of a unit proven formatting but for where its comments' lines break.
const REWRAPPED: &str = "comments rewrapped";

/// Pushes the rows of display hunk `index`, `hunk`: the fold row of a folded unit, or else the
/// unit's body, or the one change of it the hunk is, and after the unit's last rows its notes.
/// Its first row is its unit's row when the unit has none yet.
fn hunk_rows(
    layout: &mut Layout,
    view: &Source<'_>,
    file: usize,
    index: usize,
    hunk: &Hunk,
    folds: &Folds,
    extras: &Extras<'_, '_>,
) {
    let unit = hunk.unit;
    layout.unit_rows.entry(unit).or_insert(layout.rows.len());
    if extras.shows.is_folded(unit) {
        if let Some(header) = layout.hunk_notes.get(index) {
            let note = fold_note(view, unit, header);
            layout.rows.push(note_row(file, unit, Some(index), note));
        }
        return;
    }
    let mut pusher = body_pusher(layout, view, file, Some(index), unit, folds);
    let shown = hunk
        .at()
        .and_then(|at| Some((at, extras.deltas.get(&unit)?)));
    if let Some((at, shown)) = shown {
        // What changed since the review is no reformatting, even where the whole change is.
        pusher.quiet = false;
        shown.push_run(&mut pusher, view, at);
        if shown.runs.last().is_some_and(|last| last.new.start != at) {
            return;
        }
        move_notes(&mut pusher, &view.moves_touching(unit), &[]);
    } else if let Some(plan) = extras.shows.plan(unit) {
        unit_body(&mut pusher, view, unit, plan, folds);
    }
    for note in extras.notes {
        if note.attached == (NoteAttachment::Unit { unit }) {
            let tag = format!("note · revision {}", note.written_on.revision());
            push_review_note(pusher.layout, file, unit, tag, &note.text);
        }
    }
}

/// Pushes the rows of a reviewer's note at `unit`: rows have one height, so each line of its
/// `text` is a row of its own, and the first carries `tag`, which says where the note comes from.
fn push_review_note(layout: &mut Layout, file: usize, unit: UnitId, tag: String, text: &str) {
    let mut tag = Some(tag);
    for line in note_lines(text) {
        let note = Note {
            tag: tag.take(),
            ..Note::plain(RowKind::Note, line.to_owned())
        };
        layout.rows.push(note_row(file, unit, None, note));
    }
}

/// What lays out the rows of `unit`'s body into `layout`, for hunk `hunk` of file section
/// `file`: quietly when it is proven formatting-only.
fn body_pusher<'l>(
    layout: &'l mut Layout,
    view: &Source<'_>,
    file: usize,
    hunk: Option<usize>,
    unit: UnitId,
    folds: &Folds,
) -> Pusher<'l> {
    Pusher {
        layout,
        file,
        unit,
        hunk,
        quiet: matches!(view.collapse(unit), Ok(Some(Collapse::FormattingOnly))),
        moved: false,
        once: folds.layout == DiffLayout::Unified,
        slots: 0,
    }
}

/// The header's label for a change that is not an ordinary edit, as `unit` stands with the
/// reviewer's marks still saving.
fn header_tag(view: &Source<'_>, unit: UnitId, folds: &Folds) -> Option<String> {
    let standing = folds.standing(view, unit);
    if let Some(UnitState::ChangedSinceReviewed {
        reviewed,
        reformatted,
        ..
    }) = view.state(unit)
    {
        let since = reviewed.revision();
        if standing.is_some_and(Standing::is_reviewed) {
            return Some(match reformatted {
                Proof::Rewrap => format!("comments rewrapped since revision {since}"),
                Proof::Unproven | Proof::Formatting => {
                    format!("reformatted since revision {since}")
                }
            });
        }
        return Some(match view.since_reviewed(unit) {
            Some(SinceReviewed::Delta(Delta {
                baseline: ReviewedBaseline::Partial,
                ..
            })) => format!("partly approved in revision {since}"),
            Some(SinceReviewed::Whole(Reopened::TargetMoved)) => {
                format!("target branch moved since revision {since} · shown whole")
            }
            Some(SinceReviewed::Whole(Reopened::OtherBaseLines)) => {
                format!("changes other lines since revision {since} · shown whole")
            }
            Some(SinceReviewed::Whole(Reopened::Uncertain)) => {
                format!("no sure match to revision {since} · shown whole")
            }
            Some(SinceReviewed::Whole(Reopened::Flagged)) => {
                format!("changed since flagged in revision {since} · shown whole")
            }
            Some(SinceReviewed::Whole(Reopened::SameCode)) => {
                format!("same as revision {since} · reopened in between")
            }
            Some(SinceReviewed::Whole(Reopened::NewPath(path))) => {
                format!("same as revision {since}'s {path} · new path")
            }
            _ => format!("changed since revision {since}"),
        });
    }
    match view.collapse(unit) {
        Ok(Some(Collapse::FormattingOnly)) => return Some(REFORMATTED.to_owned()),
        Ok(Some(Collapse::Noise(category))) => return Some(category.name().to_owned()),
        _ => {}
    }
    let record = view.unit(unit).ok()?;
    if record.proof == Proof::Rewrap {
        return Some(REWRAPPED.to_owned());
    }
    let chunk = record.chunk()?;
    (chunk.whitespace_only && !record.formatting_only())
        .then(|| "whitespace changed · not proven equivalent".to_owned())
}

/// A unit's header line: where it is, such as "L27–29", or what a file unit changes; for one
/// change of a unit that shows what changed since it was reviewed, where that change is.
fn header(view: &Source<'_>, unit: UnitId, run: Option<&Range<usize>>) -> String {
    if let Some(lines) = run {
        return if lines.is_empty() {
            format!("removed at L{}", lines.start + 1)
        } else {
            line_span(lines)
        };
    }
    match view.unit(unit).ok().and_then(|record| record.chunk()) {
        Some(chunk) if chunk.added.is_empty() => format!("removed at L{}", chunk.new.start + 1),
        Some(chunk) => line_span(&chunk.new.range()),
        None => {
            let described = view
                .describe(unit)
                .ok()
                .flatten()
                .unwrap_or_else(|| "file".to_owned());
            // Object IDs say nothing at a glance; the file header has the entry details.
            let terse = matches!(
                view.unit(unit).map(|record| &record.kind),
                Ok(UnitKind::File(
                    FileUnit::Binary
                        | FileUnit::Oversized
                        | FileUnit::NotUtf8
                        | FileUnit::Type
                        | FileUnit::Other
                ))
            );
            match described.split_once(": ") {
                Some((label, _)) if terse => label.to_owned(),
                _ => described,
            }
        }
    }
}

/// The lines of one chunk side that a move takes away or brings in.
struct MovedSpan<'a> {
    found: &'a MoveView,
    /// The base version of the file the move leaves, for the syntax of its lines.
    from: Option<crate::state::SideKey>,
    /// Whether these are the lines the move takes away, rather than the ones it brings in; a
    /// move within one changed stretch has both ends in one unit.
    source: bool,
    /// Line indices within the side's text.
    lines: Range<usize>,
    expanded: bool,
}

/// The lines of `chunk`, unit `unit`'s, that each of `moves` takes away at its `source` end or
/// brings in at its target, and whether each shows open.
fn moved_spans<'a>(
    view: &Source<'_>,
    unit: UnitId,
    chunk: &Chunk,
    moves: &'a [MoveView],
    source: bool,
    folds: &Folds,
) -> Vec<MovedSpan<'a>> {
    let expanded = folds.expanded.contains(&unit);
    moves
        .iter()
        .filter_map(|found| {
            let ours = if source {
                found.source.unit
            } else {
                found.target.unit
            };
            (ours == unit).then_some(())?;
            // A move with edits shows its edits where the code arrives unless the reviewer
            // folds them: they are changes to review like any other. The file view shows every
            // line, so there the moved lines show too, under their note.
            let edits = !source && found.script.is_some();
            let open = edits || folds.view == DiffView::File;
            let from = view
                .file(found.source.unit)
                .ok()
                .and_then(|file| file.old.as_ref())
                .map(|side| crate::state::SideKey {
                    oid: side.oid.clone(),
                    path: side.path.clone(),
                });
            Some(MovedSpan {
                found,
                from,
                source,
                lines: moved_lines(found, source, chunk)?,
                expanded: expanded != open,
            })
        })
        .collect()
}

/// The lines of `chunk` that `found` covers at its `source` end or its target, as indices within
/// that side.
fn moved_lines(found: &MoveView, source: bool, chunk: &Chunk) -> Option<Range<usize>> {
    let (location, range, text) = if source {
        (&found.source.location, chunk.old, &chunk.removed)
    } else {
        (&found.target.location, chunk.new, &chunk.added)
    };
    let count = text.lines().count();
    let start = location
        .line
        .saturating_sub(1)
        .saturating_sub(range.start)
        .min(count);
    let end = location.end_line.saturating_sub(range.start).min(count);
    (start < end).then_some(start..end)
}

/// `count` followed by `noun`, pluralized, such as "1 blank line" or "3 removed lines".
fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// The arrowed one-line description of a move from its `source` end or its target, such as "↗ moved to
/// src/hash.rs:1–9", or for a move within one file "↗ moved to lines 40–48 of this file"; the
/// move's ID stays out of the reviewer's way.
fn move_text(found: &MoveView, source: bool) -> String {
    let (arrow, direction, other) = if source {
        ("↗", "to", &found.target.location)
    } else {
        ("↙", "from", &found.source.location)
    };
    // A move that only re-indented its code says how far, after where it went.
    let shift = found
        .script
        .as_ref()
        .and_then(|script| moves::reindent(&script.source, &script.target));
    let (edits, shifted) = match (found.kind, shift) {
        (review_core::analysis::MoveKind::Moved, _) => ("", String::new()),
        (review_core::analysis::MoveKind::MovedWithEdits, Some(shift)) => {
            let way = if shift > 0 { "deeper" } else { "shallower" };
            ("", format!(", re-indented {} {way}", shift.unsigned_abs()))
        }
        (review_core::analysis::MoveKind::MovedWithEdits, None) => (" with edits", String::new()),
    };
    if found.source.location.path == found.target.location.path {
        let lines = if other.line == other.end_line {
            format!("line {}", other.line)
        } else {
            format!("lines {}–{}", other.line, other.end_line)
        };
        return format!("{arrow} moved{edits} {direction} {lines} of this file{shifted}");
    }
    format!(
        "{arrow} moved{edits} {direction} {}:{}–{}{shifted}",
        other.path, other.line, other.end_line
    )
}

/// The unit at the other end of `found` from `unit`.
/// Where the note of `found` at `unit` leads: the move's other end.
fn link(found: &MoveView, unit: UnitId) -> Link {
    let other = if found.target.unit == unit {
        &found.source
    } else {
        &found.target
    };
    Link {
        id: found.id,
        unit: other.unit,
        place: other.location.clone(),
    }
}

/// What [`unit_body`] lays out for a unit, decided before any of its rows is, so whether it
/// draws code is known without laying it out.
enum BodyPlan<'h> {
    /// Its whole change, plainly, with what it copies and the moves touching it: it changed
    /// since it was reviewed.
    Changed(&'h Chunk),
    /// Its change, quietly: it is proven formatting-only.
    Reformatting(&'h Chunk),
    /// The rule standing for its change in a noise file, naming the lines it hides: the
    /// reviewer has not expanded it.
    Hidden(NoiseCategory, &'h Chunk),
    /// Its change in a noise file, plainly: the reviewer expanded it.
    Expanded(&'h Chunk),
    /// The note of the move it is, then its code while open.
    Moved(Box<MoveView>, Option<&'h Chunk>),
    /// Its chunk, the lines moves take or bring folded into their notes, then the notes of the
    /// moves that touch it.
    Chunk(&'h Chunk),
    /// A change without lines: its entries before and after, and a PDF's page.
    File,
}

impl<'h> BodyPlan<'h> {
    fn of(view: &Source<'h>, unit: UnitId, folds: &Folds) -> Option<Self> {
        let record = view.unit(unit).ok()?;
        let chunk = record.chunk();
        // A chunk that changed since it was reviewed shows here when it shows its whole
        // change, never folded into a move or shown quietly; its changes since the review show
        // as hunks of their own (`Shown::push_run`). Noise stays folded.
        let collapse = view.collapse(unit);
        let since = match collapse {
            Ok(Some(Collapse::Noise(_))) => None,
            _ => view.since_reviewed(unit),
        };
        if let (Some(_), Some(chunk)) = (since, chunk) {
            return Some(Self::Changed(chunk));
        }
        let expanded = folds.expanded.contains(&unit);
        Some(match (collapse, chunk) {
            (Ok(Some(Collapse::FormattingOnly)), _) => Self::Reformatting(chunk?),
            (Ok(Some(Collapse::Noise(_))), Some(chunk)) if expanded => Self::Expanded(chunk),
            (Ok(Some(Collapse::Noise(category))), Some(chunk)) => Self::Hidden(category, chunk),
            // The file view shows every line, a moved one too, under its note, unless the
            // reviewer folds it; the hunks view folds it into the note unless they open it.
            (Ok(Some(Collapse::Moved(found))), _) => {
                let open = expanded != (folds.view == DiffView::File);
                Self::Moved(found, chunk.filter(|_| open))
            }
            // A change without lines in a noise file, such as a rename, hides no code.
            (Ok(Some(Collapse::Noise(_)) | None) | Err(_), _) => match &record.kind {
                UnitKind::Chunk(chunk) => Self::Chunk(chunk),
                UnitKind::File(_) => Self::File,
            },
        })
    }
}

/// Whether `unit`'s body, as [`unit_body`] lays it out by `plan`, holds a line of code rather
/// than only the rows that stand for it, such as a move's.
fn draws_code(view: &Source<'_>, unit: UnitId, plan: &BodyPlan<'_>, folds: &Folds) -> bool {
    match plan {
        BodyPlan::Changed(_) | BodyPlan::Reformatting(_) | BodyPlan::Expanded(_) => true,
        BodyPlan::Moved(_, chunk) => chunk.is_some(),
        BodyPlan::Hidden(..) => false,
        BodyPlan::Chunk(chunk) => {
            let moves = view.moves_touching(unit);
            let spans = |source: bool| moved_spans(view, unit, chunk, &moves, source, folds);
            side_draws_code(&chunk.removed, &spans(true))
                || side_draws_code(&chunk.added, &spans(false))
        }
        BodyPlan::File => pdf_of(view, unit, folds).is_some_and(|shows| match shows {
            PdfShows::Page { rows, .. } => match rows {
                PageRows::Edits(chunks) => !chunks.is_empty(),
                PageRows::Moved(passages) => !passages.is_empty(),
            },
            PdfShows::Binary(_) | PdfShows::Unavailable(_) => false,
        }),
    }
}

/// Pushes `unit`'s body as `plan` lays it out.
fn unit_body(
    pusher: &mut Pusher<'_>,
    view: &Source<'_>,
    unit: UnitId,
    plan: &BodyPlan<'_>,
    folds: &Folds,
) {
    let Ok(file) = view.file(unit) else {
        return;
    };
    let head_path = file.new.as_ref().map(|side| side.path.as_str());
    match plan {
        BodyPlan::Changed(chunk) => {
            // What changed since the review is no reformatting, even where the whole change is.
            pusher.quiet = false;
            copy_notes(pusher, view, unit, chunk);
            pusher.chunk(chunk, head_path);
            move_notes(pusher, &view.moves_touching(unit), &[]);
        }
        // Reformatting shows its code without emphasis, its signs saying what it is, and an
        // expanded noise change plainly, Enter on its hunk hiding it again.
        BodyPlan::Reformatting(chunk) | BodyPlan::Expanded(chunk) => {
            pusher.chunk(chunk, head_path);
        }
        BodyPlan::Hidden(category, chunk) => pusher.add_note(noise_rule(*category, chunk)),
        BodyPlan::Moved(found, chunk) => {
            pusher.add_note(Note {
                link: Some(link(found, unit)),
                ..Note::plain(RowKind::Moved, move_text(found, found.target.unit != unit))
            });
            if let Some(chunk) = chunk {
                pusher.moved = true;
                pusher.chunk(chunk, head_path);
                pusher.moved = false;
            }
        }
        BodyPlan::Chunk(chunk) => {
            // Moved lines fold into one linked row for each move on each side, in place.
            let moves = view.moves_touching(unit);
            let spans = |source: bool| moved_spans(view, unit, chunk, &moves, source, folds);
            let (removed, added) = (spans(true), spans(false));
            let described: Vec<_> = removed
                .iter()
                .chain(&added)
                .map(|shown| shown.found.id)
                .collect();
            copy_notes(pusher, view, unit, chunk);
            pusher.chunk_with_moves(chunk, head_path, &removed, &added);
            move_notes(pusher, &moves, &described);
        }
        // A change without lines shows what it is, as its hunk's header says, then its evidence
        // in full: the entries before and after, with every value, such as a symlink's target.
        BodyPlan::File => {
            let title = pusher
                .hunk
                .and_then(|hunk| pusher.layout.hunk_notes.get(hunk))
                .map(|note| {
                    [Some(note.text.as_str()), note.tag.as_deref()]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · ")
                });
            if let Some(title) = title {
                pusher.push(RowKind::Info, title);
            }
            if let Ok(Some((old, new))) = view.entries(unit) {
                pusher.push(RowKind::Info, format!("before  {old}"));
                pusher.push(RowKind::Info, format!("after   {new}"));
            }
            // A PDF's page text is in no file, so its lines have no numbers.
            if let Some(PdfShows::Page { navigator, rows }) = pdf_of(view, unit, folds) {
                pdf_page(pusher, navigator, rows);
            }
            move_notes(pusher, &view.moves_touching(unit), &[]);
        }
    }
}

/// Pushes a PDF page pair's navigator line and its rows, whose lines are in no file: its changes
/// in order, or each passage that moved where it is now, under a note of where it was.
fn pdf_page(pusher: &mut Pusher<'_>, navigator: &str, rows: &PageRows) {
    pusher.push(RowKind::Info, navigator.to_owned());
    match rows {
        PageRows::Edits(chunks) => {
            for chunk in chunks.iter() {
                pusher.edited_chunk(chunk, None, &OldLines::Nowhere);
            }
        }
        PageRows::Moved(passages) => {
            for passage in passages.iter() {
                pusher.add_note(Note::plain(
                    RowKind::Moved,
                    format!("↙ moved from row {} of the base page", passage.from + 1),
                ));
                pusher.moved = true;
                pusher.edited_chunk(&passage.chunk, None, &OldLines::Nowhere);
                pusher.moved = false;
            }
        }
    }
}

/// Pushes a note for each copy whose lines `unit`, chunk `chunk`, adds: where the base holds
/// them, such as "↙ copied from src/a.rs:3–9", and which of the chunk's lines they are when they
/// are not all of them.
fn copy_notes(pusher: &mut Pusher<'_>, view: &Source<'_>, unit: UnitId, chunk: &Chunk) {
    for copied in view.copies_into(unit) {
        let lines = &copied.location;
        let whole = lines.line == chunk.new.start + 1 && lines.end_line == chunk.new.end();
        let which = if whole {
            String::new()
        } else if lines.line == lines.end_line {
            format!("line {} ", lines.line)
        } else {
            format!("lines {}–{} ", lines.line, lines.end_line)
        };
        let origin = &copied.origin;
        let place = if origin.line == origin.end_line {
            format!("{}:{}", origin.path, origin.line)
        } else {
            format!("{}:{}–{}", origin.path, origin.line, origin.end_line)
        };
        pusher.push(RowKind::Copied, format!("↙ {which}copied from {place}"));
    }
}

/// Pushes a linked note for each of `moves` not among `described`.
fn move_notes(pusher: &mut Pusher<'_>, moves: &[MoveView], described: &[review_core::MoveId]) {
    let unit = pusher.unit;
    for found in moves.iter().filter(|found| !described.contains(&found.id)) {
        pusher.add_note(Note {
            link: Some(link(found, unit)),
            ..Note::plain(RowKind::Moved, move_text(found, found.target.unit != unit))
        });
    }
}

/// Lays out a file section: file units first, then each chunk with `folds.context` unchanged
/// lines around it from `text`, and gap rows for the unchanged lines left out.
/// Without `text`, chunks show without context.
/// With `folds.context` at `usize::MAX`, the whole file shows.
///
/// A chunk that shows what changed since it was reviewed is a hunk for each of those changes,
/// and its lines the same as reviewed around and between them are context like any unchanged
/// line.
///
/// `all_units` are every unit of the file, those of other groups too, whose lines never show
/// as unchanged context.
/// `section_shows` says what each unit of `group` shows ([`SectionShows`]).
#[expect(
    clippy::too_many_arguments,
    reason = "one layout pass over a file's parts, whose context and gaps depend on each other"
)]
fn section_rows(
    layout: &mut Layout,
    view: &Source<'_>,
    file: usize,
    group: &[UnitId],
    all_units: &[UnitId],
    section_shows: &SectionShows<'_>,
    text: Option<&Arc<FullText>>,
    folds: &Folds,
    notes: &[review_core::ResolvedNote],
) {
    let mut hunks: Vec<Hunk> = Vec::new();
    let mut file_units = Vec::new();
    // What changed since review, aligned once for each unit that shows it, and the lines such
    // units have the same as reviewed.
    let mut deltas = Deltas::new();
    let mut reviewed = Vec::new();
    for &unit in group {
        if view
            .unit(unit)
            .ok()
            .and_then(|record| record.chunk())
            .is_none()
        {
            file_units.push(unit);
            continue;
        }
        // A unit the reviewer folded is one hunk, its fold row alone.
        let shown = shown_delta(view, unit)
            .filter(|_| !layout.is_folded(unit))
            .map(|delta| Shown {
                runs: delta.runs(),
                delta,
            })
            .filter(|shown| !shown.runs.is_empty());
        let Some(shown) = shown else {
            hunks.push(Hunk { unit, change: None });
            continue;
        };
        hunks.extend(shown.runs.iter().map(|run| Hunk {
            unit,
            change: Some(run.shown()),
        }));
        reviewed.extend(shown.reviewed_spans());
        deltas.insert(unit, shown);
    }
    let extras = Extras {
        notes,
        deltas: &deltas,
        shows: section_shows,
    };
    // Changes without lines, such as a rename and a mode change, lead the section, a hunk
    // each, as every change is.
    let file_hunks: Vec<Hunk> = file_units
        .into_iter()
        .map(|unit| Hunk { unit, change: None })
        .collect();
    let mut pieces: Vec<Piece<'_>> = file_hunks
        .iter()
        .map(|hunk| {
            let index = push_hunk(layout, view, file, hunk.clone(), section_shows, folds);
            hunk_piece(index, hunk, section_shows)
        })
        .collect();
    let Some(text) = text else {
        // Without the file's text no context shows, so lines are left out before every hunk
        // and each one is a block of its own.
        for hunk in &hunks {
            let index = push_hunk(layout, view, file, hunk.clone(), section_shows, folds);
            pieces.extend([Piece::Skip, hunk_piece(index, hunk, section_shows)]);
        }
        place_pieces(layout, view, file, None, &pieces, folds, &extras);
        return;
    };
    hunks.sort_by_key(|hunk| head_span(view, hunk).start);
    reviewed.sort_by_key(|span| span.head.start);
    let others = other_steps(view, group, all_units);
    let mut emitter = Context {
        file,
        text,
        others: &others,
        bases: BaseLines::of(view, all_units),
        reviewed,
    };
    if folds.view == DiffView::File {
        place_pieces(layout, view, file, None, &pieces, folds, &extras);
        whole_file_rows(layout, view, &mut emitter, &hunks, folds, &extras);
        return;
    }
    let lines = text.lines.len();
    pieces.extend(plan_hunks(
        layout,
        view,
        file,
        group,
        &hunks,
        lines,
        folds,
        section_shows,
    ));
    place_pieces(
        layout,
        view,
        file,
        Some(&mut emitter),
        &pieces,
        folds,
        &extras,
    );
}

/// The head lines that units of `all_units`, every unit of a file, change in steps other than
/// `group`'s, which never show as unchanged context: where each starts and ends, a line at
/// least, and its unit, in head order.
fn other_steps(
    view: &Source<'_>,
    group: &[UnitId],
    all_units: &[UnitId],
) -> Vec<(usize, usize, UnitId)> {
    let in_group: HashSet<UnitId> = group.iter().copied().collect();
    let mut others: Vec<(usize, usize, UnitId)> = all_units
        .iter()
        .copied()
        .filter(|unit| !in_group.contains(unit))
        .filter_map(|unit| {
            let chunk = view.unit(unit).ok()?.chunk()?;
            Some((
                chunk.new.start,
                chunk.new.end().max(chunk.new.start + 1),
                unit,
            ))
        })
        .collect();
    others.sort_by_key(|&(start, ..)| start);
    others
}

/// The piece of display hunk `index`, `hunk`: its rule, or its body, as `shows` says.
fn hunk_piece<'a>(index: usize, hunk: &'a Hunk, shows: &SectionShows<'_>) -> Piece<'a> {
    if shows.ruled(hunk.unit) {
        Piece::Rule { index, hunk }
    } else {
        Piece::Code { index, hunk }
    }
}

/// A part of a file section's rows in the hunks view, planned before any header row is placed.
enum Piece<'a> {
    /// Unchanged head lines `lines`, as `owner`'s context.
    Lines { owner: UnitId, lines: Range<usize> },
    /// A gap leaving out the unchanged head lines `lines`, which the reveals of the gap before
    /// head line `at` show, naming `scope`, the scopes of the hunk after it.
    Gap {
        owner: UnitId,
        lines: Range<usize>,
        at: usize,
        scope: Option<String>,
    },
    /// Display hunk `index`, `hunk`, whose body shows.
    Code { index: usize, hunk: &'a Hunk },
    /// Display hunk `index`, `hunk`, as a rule standing for its lines alone.
    Rule { index: usize, hunk: &'a Hunk },
    /// Lines left out without a row, as the file's text is not there to show them.
    Skip,
}

impl Piece<'_> {
    /// Whether the piece leaves file lines out, so a block of rows ends at it: a gap, a rule,
    /// or lines left out without the file's text.
    fn ends_block(&self) -> bool {
        matches!(self, Self::Gap { .. } | Self::Rule { .. } | Self::Skip)
    }
}

/// What follows a stretch of unchanged lines.
#[derive(Clone, Copy)]
enum After {
    /// A hunk whose code shows, which claims some of them as its context.
    Code(UnitId),
    /// A hunk's rule, which claims none of them.
    Rule(UnitId),
    /// The file's end.
    End,
}

/// Plans the hunks view of `hunks`, the hunks of a file section's `group` in head order, in a
/// file of `lines` lines: each hunk where its lines stand, registered as a display hunk, and
/// the unchanged lines between them, each stretch laid out by [`stretch`] from the hunks on
/// either side of it.
///
/// A hunk whose code shows claims `folds.context` lines after it as context, up to the next
/// change; a rule claims none.
#[expect(
    clippy::too_many_arguments,
    reason = "one pass over a file section's hunks, reading the parts of the section it lays out"
)]
fn plan_hunks<'a>(
    layout: &mut Layout,
    view: &Source<'_>,
    file: usize,
    group: &[UnitId],
    hunks: &'a [Hunk],
    lines: usize,
    folds: &Folds,
    shows: &SectionShows<'_>,
) -> Vec<Piece<'a>> {
    let path = layout
        .files
        .get(file)
        .map(|section| section.path.clone())
        .unwrap_or_default();
    let revealed = |at: usize| folds.gaps.get(&(path.clone(), at)).copied().unwrap_or(0);
    let mut pieces = Vec::new();
    let mut line = 0;
    // The hunk whose code shows and whose context reaches `line`; none at the file's start or
    // after a rule.
    let mut before = None;
    for (position, hunk) in hunks.iter().enumerate() {
        let unit = hunk.unit;
        let Range { start, end } = head_span(view, hunk);
        let index = push_hunk(layout, view, file, hunk.clone(), shows, folds);
        let piece = hunk_piece(index, hunk, shows);
        let after = match piece {
            Piece::Rule { .. } => After::Rule(unit),
            _ => After::Code(unit),
        };
        // A gap breaks the code's flow already, so it names the scopes of the hunk after it.
        let gap = Gap {
            at: start,
            revealed: revealed(start),
            scope: layout
                .hunk_notes
                .get(index)
                .and_then(|note| note.scope.as_deref()),
        };
        stretch(&mut pieces, line..start, before, after, folds.context, gap);
        let ruled = matches!(piece, Piece::Rule { .. });
        pieces.push(piece);
        if ruled {
            line = end.max(start);
            before = None;
            continue;
        }
        let next_start = hunks
            .get(position + 1)
            .map_or(lines, |next| head_span(view, next).start);
        let until = end
            .saturating_add(folds.context)
            .min(lines)
            .min(next_start.max(end));
        push_lines(&mut pieces, unit, end..until.max(end));
        line = until.max(end).max(start);
        before = Some(unit);
    }
    // A file whose changes have no lines, such as a rename, shows its lines after them.
    let before = if hunks.is_empty() {
        group.first().copied()
    } else {
        before
    };
    let gap = Gap {
        at: lines,
        revealed: revealed(lines),
        scope: None,
    };
    stretch(&mut pieces, line..lines, before, After::End, 0, gap);
    pieces
}

/// The gap a stretch of unchanged lines may leave: the head line `at` it opens before, which
/// keys its reveals, how many lines those reveal, and the scopes it names.
#[derive(Clone, Copy)]
struct Gap<'s> {
    at: usize,
    revealed: usize,
    scope: Option<&'s str>,
}

/// Plans the unchanged head lines `lines` between `before`, the hunk whose code shows and whose
/// context reaches them, if any, and `after`.
///
/// A hunk after them whose code shows claims `context` of them, and the reviewer's reveals of
/// `gap` claim more: next to the hunk after them, or at the file's end next to the hunk before
/// them.
/// The lines left are a gap, unless a gap would hide only a few, which then show whole.
/// Every line that shows is context of the hunk beside it whose code shows, the one after them
/// where both do; with neither hunk's code beside them, nothing shows, not even a gap.
fn stretch(
    pieces: &mut Vec<Piece<'_>>,
    lines: Range<usize>,
    before: Option<UnitId>,
    after: After,
    context: usize,
    gap: Gap<'_>,
) {
    let Range { start, end } = lines;
    let (code_after, hunk_after) = match after {
        After::Code(unit) => (Some(unit), Some(unit)),
        After::Rule(unit) => (None, Some(unit)),
        After::End => (None, None),
    };
    let Some(owner) = code_after.or(before) else {
        return;
    };
    let (top, bottom) = match after {
        After::Code(_) => (
            start,
            end.saturating_sub(context.saturating_add(gap.revealed)),
        ),
        After::Rule(_) => (start, end.saturating_sub(gap.revealed)),
        After::End => (start.saturating_add(gap.revealed).min(end), end),
    };
    let bottom = bottom.max(top);
    if bottom - top < SHOWN_UNCHANGED {
        push_lines(pieces, owner, start..end);
        return;
    }
    push_lines(pieces, owner, start..top);
    pieces.push(Piece::Gap {
        owner: hunk_after.unwrap_or(owner),
        lines: top..bottom,
        at: gap.at,
        scope: gap.scope.map(str::to_owned),
    });
    push_lines(pieces, owner, bottom..end);
}

/// Plans unchanged head lines `lines`, if any, as `owner`'s context.
fn push_lines(pieces: &mut Vec<Piece<'_>>, owner: UnitId, lines: Range<usize>) {
    if !lines.is_empty() {
        pieces.push(Piece::Lines { owner, lines });
    }
}

/// Lays out `pieces`, the planned rows of file section `file`, with a header row where a block
/// starts whose rows are all one hunk's: a block being the pieces between two that leave lines
/// out, a gap, a rule or lines left out without the file's text, or the section's edges, as
/// laid out.
/// It is the one place a hunk's header row is laid out.
///
/// The hunk then has a header if [`headed`] says it may.
/// Where short stretches of unchanged lines join several units' rows into one block, their bars
/// say whose each row is, and no header shows.
/// `emitter` lays out unchanged lines from the file's text, which a section laid out without it
/// plans none of.
fn place_pieces(
    layout: &mut Layout,
    view: &Source<'_>,
    file: usize,
    mut emitter: Option<&mut Context<'_>>,
    pieces: &[Piece<'_>],
    folds: &Folds,
    extras: &Extras<'_, '_>,
) {
    let mut block_starts = true;
    for (position, piece) in pieces.iter().enumerate() {
        if block_starts
            && !piece.ends_block()
            && let Some((index, hunk)) = sole_hunk(pieces.get(position..).unwrap_or_default())
            && headed(view, hunk, extras.shows, folds)
        {
            hunk_header(layout, file, index);
        }
        block_starts = piece.ends_block();
        match (piece, emitter.as_deref_mut()) {
            (Piece::Lines { owner, lines }, Some(emitter)) => {
                emitter.lines(layout, *owner, lines.clone());
            }
            (
                Piece::Gap {
                    owner,
                    lines,
                    at,
                    scope,
                },
                Some(emitter),
            ) => emitter.gap(layout, *owner, lines.clone(), *at, scope.clone()),
            (Piece::Code { index, hunk } | Piece::Rule { index, hunk }, _) => {
                hunk_rows(layout, view, file, *index, hunk, folds, extras);
            }
            (Piece::Lines { .. } | Piece::Gap { .. }, None) | (Piece::Skip, _) => {}
        }
    }
}

/// The one display hunk of the block `pieces` start with, when every row of the block is its
/// unit's.
fn sole_hunk<'a>(pieces: &[Piece<'a>]) -> Option<(usize, &'a Hunk)> {
    let block = pieces.iter().take_while(|piece| !piece.ends_block());
    let mut hunks = block.clone().filter_map(|piece| match piece {
        Piece::Code { index, hunk } => Some((*index, *hunk)),
        _ => None,
    });
    let (Some((index, hunk)), None) = (hunks.next(), hunks.next()) else {
        return None;
    };
    block
        .clone()
        .all(|piece| match piece {
            Piece::Lines { owner, .. } => *owner == hunk.unit,
            Piece::Code { hunk: other, .. } => other.unit == hunk.unit,
            Piece::Gap { .. } | Piece::Rule { .. } | Piece::Skip => false,
        })
        .then_some((index, hunk))
}

/// Whether display hunk `hunk` may have a header row where a block of rows all its own starts:
/// its unit shows its lines, not a rule or a change without lines, whose title leads its own
/// rows, as `shows` says, and its unit's tag says what kind of change it is while no other unit
/// shares its display hunk.
///
/// Within a display hunk a header would cut one diff apart: the code reads on from the code
/// around it, as in the file view, its bar and gutter signs say what its lines are, and the
/// file's header names the selected hunk's scopes and kind.
/// One change since review reads on from the lines the same as reviewed around it, as the
/// unit's other changes do, so its bar runs along that change alone.
fn headed(view: &Source<'_>, hunk: &Hunk, shows: &SectionShows<'_>, folds: &Folds) -> bool {
    shows
        .plan(hunk.unit)
        .is_some_and(|plan| !matches!(plan, BodyPlan::Hidden(..) | BodyPlan::File))
        && hunk.change.is_none()
        && !shows.grouped.contains(&hunk.unit)
        && header_tag(view, hunk.unit, folds).is_some()
}

/// The head lines a chunk's display hunk stands at: its change's, or its unit's.
fn head_span(view: &Source<'_>, hunk: &Hunk) -> Range<usize> {
    if let Some(lines) = hunk.lines() {
        return lines;
    }
    view.unit(hunk.unit)
        .ok()
        .and_then(|record| record.chunk())
        .map_or(0..0, |chunk| {
            chunk.new.start..chunk.new.end().max(chunk.new.start)
        })
}

/// Head lines the same as reviewed, and where the first is in the head it was reviewed in,
/// unless partial approvals left them, in no file.
struct ReviewedSpan {
    head: Range<usize>,
    first: Option<ReviewedLine>,
}

/// What a unit that shows what changed since it was reviewed shows.
struct Shown<'h> {
    delta: Delta<'h>,
    /// The delta's runs, aligned once.
    runs: Vec<LineRun<'h>>,
}

impl Shown<'_> {
    /// Where a line of the reviewed text is, counting from its first line; `None` when that
    /// text is in no file.
    fn reviewed_line(&self, line: usize) -> Option<ReviewedLine> {
        let ReviewedBaseline::Head(head) = self.delta.baseline else {
            return None;
        };
        Some(ReviewedLine {
            unit: self.delta.reviewed,
            side: crate::state::SideKey {
                oid: head.entry.oid.clone(),
                path: head.entry.path.clone(),
            },
            line: head.start + line,
        })
    }

    /// The unit's head lines the same as reviewed: those before, between and after its runs.
    fn reviewed_spans(&self) -> Vec<ReviewedSpan> {
        let current = self.delta.after.new;
        let mut spans = Vec::new();
        let (mut head, mut old) = (current.start, 0);
        for run in &self.runs {
            spans.push(ReviewedSpan {
                head: head..run.new.start,
                first: self.reviewed_line(old),
            });
            (head, old) = (run.new.end(), run.old.end());
        }
        spans.push(ReviewedSpan {
            head: head..current.end(),
            first: self.reviewed_line(old),
        });
        spans.retain(|span| !span.head.is_empty());
        spans
    }

    /// Pushes the run at head line `at` as a chunk's lines show, its old lines the reviewed
    /// ones.
    fn push_run(&self, pusher: &mut Pusher<'_>, view: &Source<'_>, at: usize) {
        let Some(run) = self.runs.iter().find(|run| run.new.start == at) else {
            return;
        };
        let head_path = view
            .file(pusher.unit)
            .ok()
            .and_then(|file| file.new.as_ref())
            .map(|side| side.path.as_str());
        let old = self
            .reviewed_line(0)
            .map_or(OldLines::Nowhere, OldLines::Reviewed);
        pusher.edited_chunk(&run.to_chunk(), head_path, &old);
    }
}

/// Where the old lines of a chunk are, for their numbers and syntax.
enum OldLines {
    /// In the base file, at the chunk's old lines.
    Base,
    /// In the head a change was reviewed in, its lines counted from this one.
    Reviewed(ReviewedLine),
    /// In no file: the text partial approvals left.
    Nowhere,
}

/// What changed since review, by unit, of the units of a file section that show only that.
type Deltas<'h> = HashMap<UnitId, Shown<'h>>;

/// What the rows of a file section's units are laid out from besides the view.
struct Extras<'a, 'h> {
    /// Every note, which shows under the unit it is attached to.
    notes: &'a [review_core::ResolvedNote],
    /// What changed since review; see [`Deltas`].
    deltas: &'a Deltas<'h>,
    /// What each unit shows.
    shows: &'a SectionShows<'h>,
}

/// Registers display hunk `hunk`, with what its header says, and returns its index.
fn push_hunk(
    layout: &mut Layout,
    view: &Source<'_>,
    file: usize,
    hunk: Hunk,
    shows: &SectionShows<'_>,
    folds: &Folds,
) -> usize {
    let note = hunk_note(layout, view, file, &hunk, shows, folds);
    layout.hunk_notes.push(note);
    layout.hunks.push(hunk);
    layout.hunks.len() - 1
}

/// Whether `unit` shows its changes since it was reviewed as hunks of their own, as it does
/// unless the reviewer folds it.
#[must_use]
pub fn shows_changes_apart(view: &RevisionView<'_>, unit: UnitId) -> bool {
    shown_delta(&Source::Verified(*view), unit).is_some_and(|delta| !delta.runs().is_empty())
}

/// What changed since `unit` was reviewed, when it shows only that: a noise unit stays folded
/// as noise, and a unit that counts as reviewed, as one only reformatted since may, shows whole
/// as reviewed units do, so its changes are no hunks to review.
fn shown_delta<'h>(view: &Source<'h>, unit: UnitId) -> Option<Delta<'h>> {
    if let Ok(Some(Collapse::Noise(_))) = view.collapse(unit) {
        return None;
    }
    if view.standing(unit).is_some_and(Standing::is_reviewed) {
        return None;
    }
    match view.since_reviewed(unit) {
        Some(SinceReviewed::Delta(delta)) => Some(delta),
        _ => None,
    }
}

/// The fewest unchanged lines the hunks view folds into a gap row, between two hunks' context or
/// between one and the file's start or end; fewer show whole, since a gap row would hide hardly
/// more than it takes.
const SHOWN_UNCHANGED: usize = 10;

/// Lays out the chunks of a file section in the file view: every head line of the file in
/// order, each display hunk's changes in place, or its rule, without header rows or gaps.
///
/// Each unit's row in [`Layout::unit_rows`] is the first row of its hunk.
fn whole_file_rows(
    layout: &mut Layout,
    view: &Source<'_>,
    emitter: &mut Context<'_>,
    hunks: &[Hunk],
    folds: &Folds,
    extras: &Extras<'_, '_>,
) {
    let file = emitter.file;
    let lines = emitter.text.lines.len();
    let mut line = 0;
    for hunk in hunks {
        let unit = hunk.unit;
        let Range { start, end } = head_span(view, hunk);
        emitter.lines(layout, unit, line..start.max(line));
        let index = push_hunk(layout, view, file, hunk.clone(), extras.shows, folds);
        hunk_rows(layout, view, file, index, hunk, folds, extras);
        line = end.max(start).max(line);
    }
    let owner = hunks.last().map(|hunk| hunk.unit);
    if let Some(owner) = owner.or_else(|| layout.files.get(file)?.units.first().copied()) {
        emitter.lines(layout, owner, line..lines);
    }
}

/// Where unchanged head lines are in the base file, from every chunk of the file: those of
/// other steps and folded hunks count too, so the numbers never depend on what shows.
struct BaseLines {
    /// Each chunk's end in the head and in the base, in head order.
    ends: Vec<ChunkEnd>,
}

/// Where a chunk ends on each side, one past its last line.
struct ChunkEnd {
    head: usize,
    base: usize,
}

impl BaseLines {
    /// The chunks of a file in `view`, whose units are `units`.
    fn of(view: &Source<'_>, units: &[UnitId]) -> Self {
        let mut ends: Vec<ChunkEnd> = units
            .iter()
            .copied()
            .filter_map(|unit| {
                let chunk = view.unit(unit).ok()?.chunk()?;
                Some(ChunkEnd {
                    head: chunk.new.end(),
                    base: chunk.old.end(),
                })
            })
            .collect();
        ends.sort_by_key(|end| end.head);
        Self { ends }
    }

    /// The base line of head line `head`, which no chunk changes: as far past the last chunk
    /// before it in the base as it is in the head.
    fn base_of(&self, head: usize) -> usize {
        let before = self.ends.partition_point(|end| end.head <= head);
        match before.checked_sub(1).and_then(|last| self.ends.get(last)) {
            Some(end) => end.base + (head - end.head),
            None => head,
        }
    }
}

/// Emits unchanged head lines of one file section.
struct Context<'a> {
    file: usize,
    text: &'a Arc<FullText>,
    others: &'a [(usize, usize, UnitId)],
    bases: BaseLines,
    /// Head lines a unit changed that are the same as when it was reviewed, which have no base
    /// line but may have one in the head they were reviewed in; disjoint, in order.
    reviewed: Vec<ReviewedSpan>,
}

impl Context<'_> {
    /// Pushes head lines `range` as context rows owned by `owner`, replacing lines that another
    /// step changes with one note each.
    fn lines(&mut self, layout: &mut Layout, owner: UnitId, range: Range<usize>) {
        let mut index = range.start;
        let end = range.end.min(self.text.lines.len());
        while index < end {
            let other = self
                .others
                .get(self.others.partition_point(|&(_, stop, _)| stop <= index));
            if let Some(&(start, stop, unit)) = other
                && start <= index
            {
                layout.rows.push(note_row(
                    self.file,
                    owner,
                    None,
                    Note::plain(
                        RowKind::Info,
                        format!("⋯ lines changed by {unit}, in another step"),
                    ),
                ));
                index = stop;
                continue;
            }
            let next = self
                .reviewed
                .get(self.reviewed.partition_point(|span| span.head.end <= index));
            let span = next.filter(|span| span.head.contains(&index));
            let mut until = other.map_or(end, |&(start, ..)| start.min(end));
            if let Some(next) = next {
                until = until.min(if span.is_some() {
                    next.head.end
                } else {
                    next.head.start
                });
            }
            let reviewed = span.and_then(|span| {
                let first = span.first.as_ref()?;
                Some(ReviewedLine {
                    line: first.line + (index - span.head.start),
                    ..first.clone()
                })
            });
            layout.rows.push(Entry {
                file: self.file,
                unit: owner,
                hunk: None,
                source: 0,
                body: Content::Context(context::Run {
                    text: Arc::clone(self.text),
                    lines: index..until,
                    base: span.is_none().then(|| self.bases.base_of(index)),
                    reviewed,
                }),
            });
            index = until;
        }
    }

    /// Pushes a gap row for the unchanged lines `range`, which ends at head line `at`, naming
    /// `scope`, the scopes of the hunk after it.
    fn gap(
        &mut self,
        layout: &mut Layout,
        owner: UnitId,
        range: Range<usize>,
        at: usize,
        scope: Option<String>,
    ) {
        let count = range.len();
        let text = format!(
            "{count} unchanged line{}",
            if count == 1 { "" } else { "s" }
        );
        let note = Note {
            fold: Some(Fold::Gap {
                file: self.file,
                at,
            }),
            scope,
            ..Note::plain(RowKind::Gap, text)
        };
        layout.rows.push(note_row(self.file, owner, None, note));
    }
}

/// Appends a visible marker for CRLF and for a missing final newline.
fn with_ending(content: &str, ending: LineEnding) -> String {
    match ending {
        LineEnding::Lf => content.to_owned(),
        LineEnding::CrLf => format!("{content}␍"),
        LineEnding::Missing => format!("{content}  ⊘ no newline at end of file"),
    }
}

/// Where `unmarked`, what a line changed that its marks may leave unshown, stands in `text`,
/// the line as it shows: its first `content_len` bytes of code, then the marker [`with_ending`]
/// gives its ending. A change of its code stands on its bytes, and a place where it changed on
/// the character after it, or before it at the code's end. A changed ending stands on the
/// ending's marker, or on the code's last character where the ending shows none. They come out
/// in order, joined where they touch.
fn shown_changes(unmarked: &once::Unmarked, content_len: usize, text: &str) -> Vec<Range<usize>> {
    let code = text.get(..content_len).unwrap_or_default();
    let last = || {
        let letter = code.chars().next_back()?;
        Some(content_len - letter.len_utf8()..content_len)
    };
    let place = |at: usize| match code.get(at..)?.chars().next() {
        Some(letter) => Some(at..at + letter.len_utf8()),
        None => last(),
    };
    let ending = if !unmarked.ending {
        None
    } else if text.len() > content_len {
        Some(content_len..text.len())
    } else {
        last()
    };
    let changes = unmarked
        .code
        .iter()
        .filter_map(|change| {
            if change.is_empty() {
                place(change.start)
            } else {
                Some(change.clone())
            }
        })
        .chain(ending);
    let mut shown: Vec<Range<usize>> = Vec::new();
    for range in changes {
        match shown.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => shown.push(range),
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use indoc::{formatdoc, indoc};

    use super::readability::laws::broken_laws;
    use super::*;

    /// A move to another file names the file; a move within one file names only its lines.
    #[test]
    fn a_move_within_a_file_names_only_its_lines() {
        let end = |unit: &str, path: &str, line, end_line| review_core::MoveEnd {
            unit: unit.parse().unwrap(),
            location: review_core::Location {
                path: path.to_owned(),
                line,
                end_line,
            },
        };
        let found = |target: &str| MoveView {
            id: "m1.4f9a2c1b7e0d".parse().unwrap(),
            kind: review_core::analysis::MoveKind::MovedWithEdits,
            source: end("u1-0001", "a.rs", 10, 12),
            target: end("u1-0002", target, 40, 48),
            script: None,
        };
        assert_eq!(
            move_text(&found("a.rs"), true),
            "↗ moved with edits to lines 40–48 of this file"
        );
        assert_eq!(
            move_text(&found("a.rs"), false),
            "↙ moved with edits from lines 10–12 of this file"
        );
        assert_eq!(
            move_text(&found("b.rs"), true),
            "↗ moved with edits to b.rs:40–48"
        );
    }

    #[test]
    fn line_endings_are_marked() {
        assert_eq!(with_ending("a", LineEnding::Lf), "a");
        assert_eq!(with_ending("a", LineEnding::CrLf), "a␍");
        assert!(with_ending("a", LineEnding::Missing).contains("no newline"));
    }

    /// The demo review up to `revision`, in a temporary directory that lives as long as the
    /// directory handle.
    pub(super) fn demo_review(revision: u32) -> (tempfile::TempDir, review_core::Review) {
        let dir = tempfile::tempdir().unwrap();
        let request = match revision {
            1 => review_core::demo::DemoRequest::Fresh,
            later => review_core::demo::DemoRequest::UpTo(
                review_core::RevisionNumber::new(later).unwrap(),
            ),
        };
        let review = review_core::demo::prepare(
            &review_core::demo::DemoPaths::under(dir.path()),
            &review_core::demo::fixture_dir(),
            request,
        )
        .unwrap();
        (dir, review)
    }

    /// Builds the demo's layout with `folds`, with formatting-only hunks needing review like
    /// any other, so these tests see every hunk the demo's marks leave open.
    fn demo_layout(folds: &Folds) -> (tempfile::TempDir, Layout) {
        demo_layout_under(folds, review_core::ReviewPolicy::MARKS_ONLY)
    }

    /// The apps' default policy: proven formatting-only units are approved automatically.
    const AUTO_APPROVE: review_core::ReviewPolicy = review_core::ReviewPolicy {
        auto_approve_formatting: true,
        auto_approve_comment_rewraps: false,
    };

    /// Builds the demo's layout with `folds`, deciding under `policy` which units need review.
    fn demo_layout_under(
        folds: &Folds,
        policy: review_core::ReviewPolicy,
    ) -> (tempfile::TempDir, Layout) {
        let (dir, review) = demo_review(1);
        let history = review.history().unwrap();
        let view = history.current_view_under(policy).unwrap();
        let order = review_core::walkthrough::partition(&view).order();
        let layout = present(
            build(&crate::rows::Source::Verified(view), &order, folds),
            Presentation::default(),
        );
        (dir, layout)
    }

    /// Under the apps' default policy, the engine's proven brace reflow is approved automatically: it
    /// folds to its header like an approved hunk, says so in its label, and shows its code
    /// again when approved hunks show; nothing else in the file changes. Alone in its display
    /// hunk, it keeps its header while it needs review too.
    #[test]
    fn formatting_only_hunks_fold_as_approved_automatically() {
        let hunk_of = |layout: &Layout| {
            layout
                .hunk_notes
                .iter()
                .find(|note| note.text == "L27–29")
                .cloned()
                .unwrap()
        };
        // The row that stands for the reflow, of the kind and saying the text given.
        let row_of = |layout: &Layout, kind: RowKind| {
            layout
                .rows
                .iter()
                .filter(|row| row.kind() == kind)
                .filter_map(|row| row.note())
                .find(|note| {
                    note.tag
                        .as_deref()
                        .is_some_and(|tag| tag.starts_with(REFORMATTED))
                })
                .map(|note| note.rule_label(note.badge))
        };
        let folds = Folds::default();
        let (_dir, automatic) = demo_layout_under(&folds, AUTO_APPROVE);
        let header = hunk_of(&automatic);
        assert!(header.folded, "approved automatically, it folds");
        assert_eq!(header.badge, Some(Badge::Auto));
        assert_eq!(header.tag.as_deref(), Some(REFORMATTED));
        assert_eq!(
            header.header_tag(header.badge).as_deref(),
            Some("reformatted only · auto-approved")
        );
        // Folded, it is a rule standing for its lines, not a header over what follows.
        assert_eq!(
            row_of(&automatic, RowKind::Fold).as_deref(),
            Some("L27–29 · 1 line → 3 lines reformatted only · auto-approved")
        );
        assert_eq!(row_of(&automatic, RowKind::Header), None);

        let (_dir, manual) = demo_layout(&folds);
        let header = hunk_of(&manual);
        assert!(!header.folded, "needing review, it shows");
        assert_eq!(header.badge, Some(Badge::Unreviewed));
        assert_eq!(header.tag.as_deref(), Some(REFORMATTED));
        // Alone in its display hunk and open, its header says what kind of change it is.
        assert_eq!(row_of(&manual, RowKind::Header).as_deref(), Some("L27–29"));

        let shown = Folds {
            approved: Approved::Shown,
            ..Folds::default()
        };
        let (_dir, unfolded) = demo_layout_under(&shown, AUTO_APPROVE);
        assert!(
            !hunk_of(&unfolded).folded,
            "approved hunks shown show it too"
        );
    }

    /// Which units a hunk holds never depends on whether the file's text has arrived, nor on
    /// how much context shows, so a key acts on the same units before and after.
    #[test]
    fn hunks_do_not_depend_on_cached_text() {
        let (_dir, bare) = demo_layout(&Folds::default());
        let texts: HashMap<String, Arc<FullText>> = bare
            .files
            .iter()
            .filter_map(|section| {
                let path = review_core::demo::fixture_dir()
                    .join("trees/head-1")
                    .join(&section.path);
                let text = std::fs::read_to_string(path).ok()?;
                Some((section.path.clone(), Arc::new(FullText::new(&text))))
            })
            .collect();
        assert!(texts.contains_key("src/engine.rs"));
        for context in [0, 3, 10, 50] {
            let folds = Folds {
                texts: texts.clone(),
                context,
                ..Folds::default()
            };
            let (_dir, with_text) = demo_layout(&folds);
            assert_eq!(with_text.hunks, bare.hunks, "context {context}");
        }
    }

    /// Files start with a header, are separated by a spacer, and every unit has a header row.
    #[test]
    fn rows_form_file_sections() {
        let (_dir, layout) = demo_layout(&Folds::default());
        let first = layout.files.first().unwrap();
        assert_eq!(
            layout.row(first.header_row).unwrap().kind(),
            RowKind::FileHeader
        );
        for section in layout.files.iter().skip(1) {
            assert_eq!(
                layout.row(section.header_row - 1).unwrap().kind(),
                RowKind::Spacer
            );
        }
        assert!(
            layout
                .files
                .iter()
                .any(|section| section.old_path.is_some())
        );
        for section in &layout.files {
            for unit in &section.units {
                assert!(layout.unit_rows.contains_key(unit), "{unit} has no row");
            }
        }
    }

    /// Code and annotation rows compete separately for the widest row, by cells including an
    /// annotation's tag, innermost scope and hint.
    #[test]
    fn code_and_annotations_have_their_own_widest_row() {
        let (_dir, layout) = demo_layout(&Folds::default());
        let code_cells = layout.widest_code.unwrap();
        let (note, note_cells) = layout.widest_annotation.unwrap();
        assert_eq!(
            layout
                .all_rows()
                .iter()
                .flat_map(Row::cells)
                .map(Cell::width)
                .max(),
            Some(code_cells)
        );
        assert!(!layout.row(note).unwrap().is_code());
        for row in &layout.all_rows() {
            let cells = match &row.body {
                Body::Code(cell) => cell.width(),
                Body::Note(note) => note.width(),
                Body::Pair(_) => panic!("the unified layout has no pairs"),
            };
            let limit = if row.is_code() {
                code_cells
            } else {
                note_cells
            };
            assert!(cells <= limit);
        }
    }

    /// The widest line sets the scroll width, not the longest in bytes.
    #[test]
    fn the_widest_line_wins_over_the_longest_in_bytes() {
        let accents = "é".repeat(200);
        let ascii = "x".repeat(300);
        let text = FullText::new(&formatdoc!(
            "
                {accents}
                {ascii}
            "
        ));
        assert!(accents.len() > ascii.len());
        assert_eq!(text.longest, 1);
        assert_eq!(display_width("中文"), 4);
        assert_eq!(display_width("\tx"), 5);
    }

    /// A note of several lines takes one row per line, so fixed-height rows never clip it.
    #[test]
    fn multi_line_notes_take_a_row_per_line() {
        assert_eq!(note_lines(""), [""]);
    }

    /// A change without lines shows the full entries before and after, such as a symlink's
    /// old and new targets.
    #[test]
    fn file_units_show_their_entries_in_full() {
        let (_dir, layout) = demo_layout(&Folds::default());
        let info: Vec<&str> = layout
            .all_rows()
            .iter()
            .filter(|row| row.kind() == RowKind::Info)
            .map(Row::text)
            .collect();
        assert!(
            info.contains(&r#"before  docs/current symlink (120000) to "v1.md""#),
            "{info:?}"
        );
        assert!(info.contains(&r#"after   docs/current symlink (120000) to "v2.md""#));
    }

    /// A move with edits shows one linked row at each end, and its edits where the code
    /// arrives, which the reviewer can fold away.
    #[test]
    fn moves_show_as_linked_rows_with_their_edits() {
        let (_dir, layout) = demo_layout(&Folds::default());
        let all = layout.all_rows();
        let moved: Vec<&Row> = all
            .iter()
            .filter(|row| row.kind() == RowKind::Moved && row.text().contains("with edits"))
            .collect();
        assert_eq!(moved.len(), 2, "both ends of the move with edits");
        let target = moved
            .iter()
            .find(|row| row.text().starts_with('↙'))
            .unwrap();
        let source = moved
            .iter()
            .find(|row| row.text().starts_with('↗'))
            .unwrap();
        let linked = |row: &Row| {
            row.note()
                .and_then(|note| note.link.as_ref())
                .map(|link| link.unit)
        };
        assert_eq!(linked(target), Some(source.unit));
        assert_eq!(linked(source), Some(target.unit));
        assert!(
            !target.text().contains("m1-"),
            "the move's ID stays out of the text: {}",
            target.text()
        );
        // The edited line shows once where the code arrived, what it inserted marked and what
        // it deleted shown deleted.
        let edits = |layout: &Layout| {
            layout.all_rows().iter().any(|row| {
                row.unit == target.unit
                    && row.cells().any(|cell| {
                        cell.kind == RowKind::NestedSame
                            && !cell.highlights.is_empty()
                            && !cell.deleted.is_empty()
                    })
            })
        };
        assert!(edits(&layout), "the edits show by default");
        let added = layout
            .rows
            .iter()
            .filter(|row| row.unit == target.unit && row.kind() == RowKind::Added)
            .count();
        assert!(
            added <= 2,
            "only the lines outside the move are plain additions"
        );
        // Unified, no line takes a row side by side, a moved chunk's lines among them.
        assert!(
            layout
                .rows
                .iter()
                .flat_map(Entry::sides)
                .flatten()
                .all(|cell| cell.slot.is_none()),
            "unified rows have no place side by side"
        );

        let folds = Folds {
            expanded: HashSet::from([target.unit]),
            ..Folds::default()
        };
        let (_dir, folded) = demo_layout(&folds);
        assert!(!edits(&folded), "folding hides the edits");
    }

    /// Only a hunk's own header and body name it: file headers, gaps, unchanged context and
    /// notes belong to no hunk, so a hunk command can never reach another file's hunk through
    /// them, folded files included.
    #[test]
    fn rows_own_hunks_explicitly() {
        let engine = std::fs::read_to_string(
            review_core::demo::fixture_dir().join("trees/head-1/src/engine.rs"),
        )
        .unwrap();
        let folds = Folds {
            texts: HashMap::from([("src/engine.rs".to_owned(), Arc::new(FullText::new(&engine)))]),
            ..Folds::default()
        };
        let (_dir, layout) = demo_layout(&folds);
        for row in &layout.all_rows() {
            let owned = matches!(
                row.kind(),
                RowKind::FileHeader
                    | RowKind::Spacer
                    | RowKind::Gap
                    | RowKind::Context
                    | RowKind::Note
            );
            assert_eq!(
                row.hunk.is_none(),
                owned,
                "{:?} {:?}",
                row.kind(),
                row.text()
            );
            if let Some(hunk) = row.hunk {
                // The row's unit is its hunk's unit.
                assert_eq!(layout.hunks[hunk].unit, row.unit, "{row:?}");
            }
        }
        // Each hunk's rows start where its unit's place is: its header, when it has one, or
        // else its first changed line.
        for (hunk, Hunk { unit, .. }) in layout.hunks.iter().enumerate() {
            let rows: Vec<usize> = (0..layout.row_count())
                .filter(|&index| layout.row(index).unwrap().hunk == Some(hunk))
                .collect();
            assert_eq!(layout.unit_rows[unit], rows[0]);
        }
    }

    /// Hunks show three unchanged lines around them, the rest of the file folds into gap rows,
    /// and expanding a gap reveals more lines above the next hunk.
    #[test]
    fn hunks_show_context_and_gaps() {
        let engine = std::fs::read_to_string(
            review_core::demo::fixture_dir().join("trees/head-1/src/engine.rs"),
        )
        .unwrap();
        let text = Arc::new(FullText::new(&engine));
        let folds = Folds {
            texts: HashMap::from([("src/engine.rs".to_owned(), Arc::clone(&text))]),
            ..Folds::default()
        };
        let (_dir, layout) = demo_layout(&folds);
        let index = layout
            .files
            .iter()
            .position(|section| section.path == "src/engine.rs")
            .unwrap();
        let all = layout.all_rows();
        let rows: Vec<&Row> = all.iter().filter(|row| row.file == index).collect();
        let context: Vec<usize> = rows
            .iter()
            .filter(|row| row.kind() == RowKind::Context)
            .flat_map(|row| row.cells())
            .filter_map(|cell| cell.head.as_ref().map(|head| head.line))
            .collect();
        // The unreviewed hunk at line 27 (index 26) shows the three lines above it as context;
        // line 0 is far from every hunk.
        assert!(context.contains(&23) && context.contains(&25) && !context.contains(&0));
        let gaps: Vec<&&Row> = rows
            .iter()
            .filter(|row| row.kind() == RowKind::Gap)
            .collect();
        assert_ne!(
            gaps.len(),
            0,
            "the file has unchanged lines between its hunks"
        );
        let Some(Fold::Gap { at, .. }) = gaps[0].note().and_then(|note| note.fold) else {
            panic!("a gap row folds a gap");
        };

        let mut wider = folds.clone();
        wider.gaps.insert(("src/engine.rs".to_owned(), at), 20);
        let (_dir, expanded) = demo_layout(&wider);
        let shown = expanded
            .all_rows()
            .iter()
            .filter(|row| row.file == index && row.kind() == RowKind::Context)
            .count();
        assert!(shown > context.len(), "{shown} > {}", context.len());
    }

    /// The demo's `src/engine.rs` in the file view: every head line shows once, in order, with
    /// no gaps and no hunk headers, each hunk's rows are contiguous and its units point at its
    /// first row, and every hunk has what its header would say.
    #[test]
    fn the_file_view_shows_every_line_without_headers() {
        let engine = std::fs::read_to_string(
            review_core::demo::fixture_dir().join("trees/head-1/src/engine.rs"),
        )
        .unwrap();
        let text = Arc::new(FullText::new(&engine));
        let folds = Folds {
            texts: HashMap::from([("src/engine.rs".to_owned(), Arc::clone(&text))]),
            view: DiffView::File,
            ..Folds::default()
        };
        let (_dir, layout) = demo_layout(&folds);
        let index = layout
            .files
            .iter()
            .position(|section| section.path == "src/engine.rs")
            .unwrap();
        let all = layout.all_rows();
        let rows: Vec<&Row> = all.iter().filter(|row| row.file == index).collect();
        assert!(
            rows.iter()
                .all(|row| !matches!(row.kind(), RowKind::Gap | RowKind::Header)),
            "no gaps and no hunk headers"
        );
        // Unchanged, edited and added lines are the head file, each line once and in order.
        let head: Vec<usize> = rows
            .iter()
            .flat_map(|row| row.cells())
            .filter(|cell| {
                matches!(
                    cell.kind,
                    RowKind::Context | RowKind::Edited | RowKind::Added
                )
            })
            .filter_map(|cell| cell.head.as_ref().map(|head| head.line))
            .collect();
        assert_eq!(head, (0..text.lines.len()).collect::<Vec<_>>());
        for (hunk, Hunk { unit, .. }) in layout.hunks.iter().enumerate() {
            if !rows.iter().any(|row| row.unit == *unit) {
                continue;
            }
            let owned: Vec<usize> = (0..layout.row_count())
                .filter(|&row| layout.row(row).unwrap().hunk == Some(hunk))
                .collect();
            let first = owned[0];
            assert_eq!(layout.unit_rows[unit], first);
            assert!(all[first].is_code() || all[first].note().is_some());
            assert_eq!(owned.len(), owned.last().unwrap() - first + 1, "contiguous");
            assert_eq!(layout.hunk_notes[hunk].kind, RowKind::Header);
        }
        assert_eq!(layout.hunk_notes.len(), layout.hunks.len());
    }

    /// Each change is a hunk of its own in either view, as git's hunks are, never joined with
    /// changes a few lines apart, as the demo's `scripts/install.sh` has.
    #[test]
    fn each_change_is_a_hunk() {
        // Reviewed files open, so both views lay out every unit.
        let (_dir, hunks) = demo_layout(&Folds {
            approved: Approved::Shown,
            ..Folds::default()
        });
        let (_dir, file) = demo_layout(&Folds {
            view: DiffView::File,
            ..Folds::default()
        });
        let units = |layout: &Layout| {
            layout
                .hunks
                .iter()
                .map(|hunk| hunk.unit)
                .collect::<Vec<_>>()
        };
        assert_eq!(units(&file), units(&hunks), "the same hunks in either view");
        let distinct: HashSet<UnitId> = units(&hunks).into_iter().collect();
        assert_eq!(distinct.len(), hunks.hunks.len(), "a hunk for each unit");
    }

    /// The snapshot the noise tests change, which review-core counts as noise.
    const SNAPSHOT: &str = "tests/snapshots/a.snap";

    /// A snapshot of the 60 lines `row 0` to `row 59`, each line `edits` names replaced by its
    /// text there: other lines, or none.
    fn snapshot(edits: &[(usize, &str)]) -> String {
        (0..60)
            .map(|line| match edits.iter().find(|&&(at, _)| at == line) {
                Some(&(_, text)) => text.to_owned(),
                None => format!("row {line}\n"),
            })
            .collect()
    }

    /// The units of the snapshot `review` changes to `head`, and its rows under the folds
    /// `folds` makes of them, as a single file's diff with its text.
    fn noise_layout(
        review: &review_core::Review,
        head: &str,
        folds: impl FnOnce(&[UnitId]) -> Folds,
    ) -> (Vec<UnitId>, Layout) {
        let mut units = Vec::new();
        let layout = lay_out_review(review, |view| {
            units = view.unit_ids();
            Folds {
                texts: texts(&[(SNAPSHOT, head)]),
                single_file: true,
                ..folds(&units)
            }
        });
        (units, layout)
    }

    /// What the rules of `layout` say, in order.
    fn rules(layout: &Layout) -> Vec<String> {
        layout
            .all_rows()
            .iter()
            .filter_map(Row::note)
            .filter(|note| note.kind == RowKind::Fold)
            .map(|note| note.rule_label(note.badge))
            .collect()
    }

    /// Each row's kind and its unit's index in `units`, after the empty row a single file's
    /// diff starts with.
    fn owners(layout: &Layout, units: &[UnitId]) -> Vec<(RowKind, Option<usize>)> {
        layout
            .all_rows()
            .iter()
            .skip(1)
            .map(|row| {
                let owner = units.iter().position(|&unit| unit == row.unit);
                (row.kind(), owner)
            })
            .collect()
    }

    /// Three changes of a snapshot, the middle one expanded: the others are a rule each, with
    /// nothing of the file around them, and the middle one shows its code under its header with
    /// its context, a gap between it and either rule; Enter on any of them shows or hides its
    /// code.
    #[test]
    fn hidden_noise_changes_are_rules_around_an_expanded_one() {
        let dir = tempfile::tempdir().unwrap();
        let head = snapshot(&[
            (10, "row 10 new\n"),
            (30, "row 30 new\n"),
            (50, "row 50 new\n"),
        ]);
        let review = crate::testing::review_of(
            dir.path(),
            &[(SNAPSHOT, snapshot(&[]))],
            &[(SNAPSHOT, head.clone())],
        );
        let (units, layout) = noise_layout(&review, &head, |units| Folds {
            expanded: HashSet::from([units[1]]),
            ..Folds::default()
        });
        assert_eq!(units.len(), 3);
        assert_eq!(broken_laws(&layout), [] as [String; 0]);
        assert_eq!(
            rules(&layout),
            [
                "L11 · snapshot · 1 changed line hidden · ⏎ shows the code",
                "L51 · snapshot · 1 changed line hidden · ⏎ shows the code",
            ]
        );
        let context = [(RowKind::Context, Some(1)); 3];
        let expected: Vec<(RowKind, Option<usize>)> = [
            &[
                (RowKind::Fold, Some(0)),
                (RowKind::Gap, Some(1)),
                (RowKind::Header, Some(1)),
            ][..],
            &context,
            &[(RowKind::Edited, Some(1))],
            &context,
            &[(RowKind::Gap, Some(2)), (RowKind::Fold, Some(2))],
        ]
        .concat();
        assert_eq!(owners(&layout, &units), expected);
        let expands: Vec<Option<Fold>> = layout.hunk_notes.iter().map(|note| note.fold).collect();
        assert_eq!(expands, [Some(Fold::Expand); 3]);
        assert!(units.iter().all(|&unit| !layout.is_folded(unit)));
    }

    /// A rule between two expanded changes a few lines from it claims none of the lines around
    /// it: the change before it takes those up to it as context, the change after it those
    /// from it, under a header of its own, and no gap hides only a few.
    /// Once the rule's change is expanded too, the three changes and the few lines between them
    /// are one block of several hunks' rows, whose bars say whose each is, under no header.
    #[test]
    fn short_gaps_beside_a_rule_show_as_its_neighbours_context() {
        let dir = tempfile::tempdir().unwrap();
        let head = snapshot(&[
            (10, "row 10 new\n"),
            (18, "row 18 new\n"),
            (26, "row 26 new\n"),
        ]);
        let review = crate::testing::review_of(
            dir.path(),
            &[(SNAPSHOT, snapshot(&[]))],
            &[(SNAPSHOT, head.clone())],
        );
        let (units, layout) = noise_layout(&review, &head, |units| Folds {
            expanded: HashSet::from([units[0], units[2]]),
            ..Folds::default()
        });
        assert_eq!(broken_laws(&layout), [] as [String; 0]);
        assert_eq!(
            rules(&layout),
            ["L19 · snapshot · 1 changed line hidden · ⏎ shows the code"]
        );
        let context = |unit, count| vec![(RowKind::Context, Some(unit)); count];
        let expected: Vec<(RowKind, Option<usize>)> = [
            vec![(RowKind::Header, Some(0))],
            context(0, 10),
            vec![(RowKind::Edited, Some(0))],
            context(0, 7),
            vec![(RowKind::Fold, Some(1)), (RowKind::Header, Some(2))],
            context(2, 7),
            vec![(RowKind::Edited, Some(2))],
            context(2, 3),
            vec![(RowKind::Gap, Some(2))],
        ]
        .concat();
        assert_eq!(owners(&layout, &units), expected);

        let (_, open) = noise_layout(&review, &head, |units| Folds {
            expanded: units.iter().copied().collect(),
            ..Folds::default()
        });
        assert_eq!(broken_laws(&open), [] as [String; 0]);
        let expected: Vec<(RowKind, Option<usize>)> = [
            context(0, 10),
            vec![(RowKind::Edited, Some(0))],
            context(0, 3),
            context(1, 4),
            vec![(RowKind::Edited, Some(1))],
            context(1, 3),
            context(2, 4),
            vec![(RowKind::Edited, Some(2))],
            context(2, 3),
            vec![(RowKind::Gap, Some(2))],
        ]
        .concat();
        assert_eq!(owners(&open, &units), expected);
    }

    /// Three changes a few lines apart in an ordinary file, each still to review and alone in
    /// its display hunk, so its tag would head it: their code and the lines between them are one
    /// block of several hunks' rows, under no header.
    #[test]
    fn changes_joined_by_short_stretches_have_no_header() {
        let dir = tempfile::tempdir().unwrap();
        let function = |reindented: &[usize]| -> String {
            let statements: Vec<String> = (1..59)
                .map(|line| {
                    let indent = if reindented.contains(&line) { 8 } else { 4 };
                    format!("{:indent$}let v{line} = {line};\n", "")
                })
                .collect();
            ["fn a() {\n", &statements.concat(), "}\n"].concat()
        };
        let head = function(&[10, 18, 26]);
        let review = crate::testing::review_of(
            dir.path(),
            &[("a.rs", function(&[]))],
            &[("a.rs", head.clone())],
        );
        let mut units = Vec::new();
        let layout = lay_out_review_under(&review, review_core::ReviewPolicy::MARKS_ONLY, |view| {
            units = reformatted(view);
            Folds {
                texts: texts(&[("a.rs", &head)]),
                single_file: true,
                ..Folds::default()
            }
        });
        assert_eq!(units.len(), 3);
        assert_eq!(layout.hunks.len(), 3);
        assert_eq!(broken_laws(&layout), [] as [String; 0]);
        assert_eq!(headers(&layout), 0);
    }

    /// The lines the reviewer revealed in a gap before a change show next to that change,
    /// whether it is a rule, folded or a hidden noise change, or shows its code: as the context
    /// of the change before them while the change after them is a rule, and as the context of
    /// that change once it shows its code, the same lines and the few it claims of its own.
    #[test]
    fn a_gap_reveals_its_lines_next_to_the_change_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let head = snapshot(&[(10, "row 10 new\n"), (50, "row 50 new\n")]);
        let review = crate::testing::review_of(
            dir.path(),
            &[(SNAPSHOT, snapshot(&[]))],
            &[(SNAPSHOT, head.clone())],
        );
        // The head lines of the context after the gap, each with its unit, by index.
        let revealed = |folds: &dyn Fn(&[UnitId]) -> Folds| {
            let (units, layout) = noise_layout(&review, &head, |units| Folds {
                gaps: HashMap::from([((SNAPSHOT.to_owned(), 50), 20)]),
                ..folds(units)
            });
            assert_eq!(broken_laws(&layout), [] as [String; 0]);
            let rows = layout.all_rows();
            let gap = rows
                .iter()
                .position(|row| row.kind() == RowKind::Gap)
                .unwrap();
            rows[gap..]
                .iter()
                .filter(|row| row.kind() == RowKind::Context)
                .filter_map(|row| {
                    let line = row.cells().next()?.head.as_ref()?.line;
                    Some((line, units.iter().position(|&unit| unit == row.unit)?))
                })
                .collect::<Vec<_>>()
        };
        let before_rule: Vec<(usize, usize)> = (30..50).map(|line| (line, 0)).collect();
        assert_eq!(
            revealed(&|units| Folds {
                expanded: HashSet::from([units[0]]),
                ..Folds::default()
            }),
            before_rule,
            "before a hidden noise change"
        );
        assert_eq!(
            revealed(&|units| Folds {
                expanded: HashSet::from([units[0]]),
                units: HashSet::from([units[1]]),
                ..Folds::default()
            }),
            before_rule,
            "before a folded change"
        );
        let before_code: Vec<(usize, usize)> = (27..50)
            .map(|line| (line, 1))
            .chain((51..60).map(|line| (line, 1)))
            .collect();
        assert_eq!(
            revealed(&|units| Folds {
                expanded: units.iter().copied().collect(),
                ..Folds::default()
            }),
            before_code,
            "before a change whose code shows"
        );
    }

    /// In a generated file, reformatting approved automatically beside an edit stays folded
    /// though the edit's code shows once expanded: its own lines are a noise change's, which
    /// show no code, so it has none to read on between that code; expanded too, it reads on.
    #[test]
    fn approved_noise_reformatting_folds_beside_expanded_code() {
        let dir = tempfile::tempdir().unwrap();
        let file = |reindented: bool, value: usize| -> String {
            let statements: String = (0..30)
                .map(|line| match line {
                    10 if reindented => "        let v10 = 10;\n".to_owned(),
                    12 => format!("    let v12 = {value};\n"),
                    _ => format!("    let v{line} = {line};\n"),
                })
                .collect();
            [
                "// @generated by schema-gen. DO NOT EDIT.\n",
                "fn a() {\n",
                &statements,
                "}\n",
            ]
            .concat()
        };
        let head = file(true, 120);
        let review = crate::testing::review_of(
            dir.path(),
            &[("src/schema.rs", file(false, 12))],
            &[("src/schema.rs", head.clone())],
        );
        let expanding = |expanded: &dyn Fn(&[UnitId]) -> HashSet<UnitId>| {
            let mut units = Vec::new();
            let layout = lay_out_review(&review, |view| {
                units = view.unit_ids();
                Folds {
                    texts: texts(&[("src/schema.rs", &head)]),
                    single_file: true,
                    expanded: expanded(&units),
                    ..Folds::default()
                }
            });
            (units, layout)
        };
        let (units, layout) = expanding(&|units| HashSet::from([units[1]]));
        assert_eq!(units.len(), 2, "the re-indented line and the edit");
        assert_eq!(broken_laws(&layout), [] as [String; 0]);
        assert!(layout.is_folded(units[0]), "approved, it folds");
        assert_eq!(rules(&layout), ["L13 · 1 line generated · auto-approved"]);
        assert!(count(&layout, RowKind::Edited) > 0, "the edit's code shows");

        let (_, both) = expanding(&|units| units.iter().copied().collect());
        assert_eq!(broken_laws(&both), [] as [String; 0]);
        assert!(!both.is_folded(units[0]), "expanded, it reads on");
        assert_eq!(rules(&both), [] as [String; 0]);
    }

    /// A generated script made executable, with two edits a few lines apart both expanded:
    /// the change without lines leads with its title as a row of its own, above its entries,
    /// and the edits' code and the lines between them join its rows into one block, so no
    /// header stands above another unit's code.
    #[test]
    fn a_mode_change_beside_joined_edits_heads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = "scripts/generate.sh";
        let script = |edited: &[usize]| -> String {
            let lines: Vec<String> = (1..40)
                .map(|line| {
                    let value = if edited.contains(&line) { "new" } else { "old" };
                    format!("echo {line} {value}\n")
                })
                .collect();
            [
                "# Code generated by mkscript. DO NOT EDIT.\n",
                &lines.concat(),
            ]
            .concat()
        };
        let head = script(&[10, 18]);
        let review = crate::testing::review_with_executables(
            dir.path(),
            &[(path, script(&[]))],
            &[(path, head.clone())],
            &[path],
        );
        let layout = lay_out_review(&review, |view| Folds {
            texts: texts(&[(path, &head)]),
            single_file: true,
            expanded: view
                .unit_ids()
                .into_iter()
                .filter(|&unit| view.unit(unit).unwrap().chunk().is_some())
                .collect(),
            ..Folds::default()
        });
        assert_eq!(layout.hunks.len(), 3, "the mode change and the two edits");
        assert_eq!(broken_laws(&layout), [] as [String; 0]);
        assert_eq!(headers(&layout), 0);
        let title = layout.all_rows()[1].note().map(|note| note.text.clone());
        assert!(
            title
                .as_deref()
                .is_some_and(|title| title.contains("100644")),
            "{title:?}"
        );
        assert_eq!(count(&layout, RowKind::Edited), 2);
    }

    /// A noise change that only removes lines is a rule naming them by their base lines, said
    /// to be the base's, as ten lines added above them move the head's numbers: in the hunks
    /// view alone, in the file view between the lines around it, and as the fold row of the
    /// approved change; expanded, it shows them.
    #[test]
    fn a_hidden_deletion_names_its_base_lines() {
        let dir = tempfile::tempdir().unwrap();
        let added: Vec<String> = (0..10).map(|line| format!("new {line}\n")).collect();
        let head = snapshot(&[
            (2, &[&added.concat(), "row 2\n"].concat()),
            (20, ""),
            (21, ""),
        ]);
        let review = crate::testing::review_of(
            dir.path(),
            &[(SNAPSHOT, snapshot(&[]))],
            &[(SNAPSHOT, head.clone())],
        );
        let rules_said = [
            "L3–12 · snapshot · 10 added lines hidden · ⏎ shows the code",
            "base L21–22 · snapshot · 2 removed lines hidden · ⏎ shows the code",
        ];
        let (units, hunks) = noise_layout(&review, &head, |_| Folds::default());
        assert_eq!(broken_laws(&hunks), [] as [String; 0]);
        assert_eq!(kinds(&hunks), [RowKind::Fold; 2]);
        assert_eq!(rules(&hunks), rules_said);

        let (_, file) = noise_layout(&review, &head, |_| Folds {
            view: DiffView::File,
            ..Folds::default()
        });
        assert_eq!(rules(&file), rules_said);
        let rows = file.all_rows();
        let at = rows
            .iter()
            .rposition(|row| row.kind() == RowKind::Fold)
            .unwrap();
        assert_eq!(rows[at - 1].text(), "row 19");
        assert_eq!(rows[at + 1].text(), "row 22");

        let (_, expanded) = noise_layout(&review, &head, |units| Folds {
            expanded: HashSet::from([units[1]]),
            ..Folds::default()
        });
        assert_eq!(broken_laws(&expanded), [] as [String; 0]);
        assert_eq!(count(&expanded, RowKind::Removed), 2);

        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        review
            .mark(&view, &[units[1]], review_core::MarkVerdict::Accepted)
            .unwrap();
        let (_, approved) = noise_layout(&review, &head, |_| Folds::default());
        assert_eq!(broken_laws(&approved), [] as [String; 0]);
        let folded = rules(&approved);
        assert!(
            folded[1].starts_with("base L21–22 · 2 removed lines"),
            "{folded:?}"
        );
    }

    /// An approved noise change folds as approved hunks do, its review fold winning over its
    /// expansion, which governs again once the reviewer opens it; the open change beside it is
    /// its rule, and the file keeps both hunks.
    #[test]
    fn approved_noise_folds_beside_open_noise() {
        let dir = tempfile::tempdir().unwrap();
        let head = snapshot(&[(10, "row 10 new\n"), (40, "row 40 new\n")]);
        let review = crate::testing::review_of(
            dir.path(),
            &[(SNAPSHOT, snapshot(&[]))],
            &[(SNAPSHOT, head.clone())],
        );
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let approved = view.unit_ids()[0];
        review
            .mark(&view, &[approved], review_core::MarkVerdict::Accepted)
            .unwrap();
        let open_rule = "L41 · snapshot · 1 changed line hidden · ⏎ shows the code";

        let (units, folded) = noise_layout(&review, &head, |units| Folds {
            expanded: HashSet::from([units[0]]),
            ..Folds::default()
        });
        assert_eq!(broken_laws(&folded), [] as [String; 0]);
        assert_eq!(folded.hunks.len(), 2, "the file keeps its hunks");
        assert!(
            folded.is_folded(units[0]),
            "approved, it folds, expanded or not"
        );
        assert!(!folded.is_folded(units[1]));
        assert_eq!(
            rules(&folded),
            ["L11 · 1 line snapshot · accepted", open_rule]
        );
        let expands: Vec<Option<Fold>> = folded.hunk_notes.iter().map(|note| note.fold).collect();
        assert_eq!(expands, [None, Some(Fold::Expand)]);

        let (_, opened) = noise_layout(&review, &head, |units| Folds {
            opened: HashSet::from([units[0]]),
            ..Folds::default()
        });
        assert_eq!(broken_laws(&opened), [] as [String; 0]);
        assert!(!opened.is_folded(units[0]));
        assert_eq!(
            rules(&opened),
            [
                "L11 · snapshot · 1 changed line hidden · ⏎ shows the code",
                open_rule,
            ]
        );
    }

    /// A file of noise lists the same hunks in either view, its approved ones shown, and in the
    /// hunks view each open change is a rule, so the file never folds away to its header.
    #[test]
    fn a_noise_file_lists_its_hunks_in_either_view() {
        let dir = tempfile::tempdir().unwrap();
        let replaced = indoc! {"
            row 40 new
            row 40b
        "};
        let head = snapshot(&[(10, "row 10 new\n"), (12, ""), (40, replaced)]);
        let review = crate::testing::review_of(
            dir.path(),
            &[(SNAPSHOT, snapshot(&[]))],
            &[(SNAPSHOT, head.clone())],
        );
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let approved = view.unit_ids()[0];
        review
            .mark(&view, &[approved], review_core::MarkVerdict::Accepted)
            .unwrap();
        let (units, hunks) = noise_layout(&review, &head, |_| Folds {
            approved: Approved::Shown,
            ..Folds::default()
        });
        let (_, file) = noise_layout(&review, &head, |_| Folds {
            view: DiffView::File,
            ..Folds::default()
        });
        let listed = |layout: &Layout| {
            layout
                .hunks
                .iter()
                .map(|hunk| hunk.unit)
                .collect::<Vec<_>>()
        };
        assert_eq!(listed(&hunks), units);
        assert_eq!(listed(&file), units);
        assert_eq!(broken_laws(&hunks), [] as [String; 0]);
        assert_eq!(rules(&hunks).len(), units.len(), "{:?}", rules(&hunks));

        let (_, folded) = noise_layout(&review, &head, |_| Folds::default());
        assert_eq!(listed(&folded), units);
        assert_eq!(broken_laws(&folded), [] as [String; 0]);
    }

    /// The file view shows approved hunks' code, and a hunk the reviewer folded keeps its
    /// fold row alone, so it can still be selected and unfolded.
    #[test]
    fn the_file_view_shows_approved_code_and_marks_folded_hunks() {
        let view_file = |folds: Folds| {
            approved_engine(Folds {
                view: DiffView::File,
                ..folds
            })
        };
        let (_dir, layout) = view_file(Folds::default());
        assert!(
            layout
                .all_rows()
                .iter()
                .any(|row| matches!(row.kind(), RowKind::Added | RowKind::Removed)),
            "approved code shows"
        );
        assert!(
            layout
                .all_rows()
                .iter()
                .all(|row| row.kind() != RowKind::Header)
        );

        let folded = layout.hunks[0].unit;
        let (_dir, layout) = view_file(Folds {
            units: HashSet::from([folded]),
            ..Folds::default()
        });
        let row = layout.unit_rows[&folded];
        assert_eq!(layout.row(row).unwrap().kind(), RowKind::Fold);
        assert_eq!(layout.row(row).unwrap().hunk, Some(0));
        assert!(layout.row(row).unwrap().note().unwrap().folded);
    }

    /// The demo's `src/engine.rs` with its text, every hunk approved, laid out with `folds`
    /// in the normal density.
    fn approved_engine(folds: Folds) -> (tempfile::TempDir, Layout) {
        let (dir, review) = demo_review(1);
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let units = view.units_of_file("src/engine.rs");
        review
            .mark(&view, &units, review_core::MarkVerdict::Accepted)
            .unwrap();
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let engine = std::fs::read_to_string(
            review_core::demo::fixture_dir().join("trees/head-1/src/engine.rs"),
        )
        .unwrap();
        let folds = Folds {
            texts: HashMap::from([("src/engine.rs".to_owned(), Arc::new(FullText::new(&engine)))]),
            ..folds
        };
        let presentation = Presentation {
            density: crate::config::Density::Normal,
            ..Presentation::default()
        };
        let layout = present(
            build(&crate::rows::Source::Verified(view), &units, &folds),
            presentation,
        );
        (dir, layout)
    }

    fn kinds(layout: &Layout) -> Vec<RowKind> {
        let mut kinds: Vec<RowKind> = layout.all_rows().iter().map(Row::kind).collect();
        // The empty row a single file's diff starts with, where a folder's diff names it.
        if kinds.first() == Some(&RowKind::Spacer) {
            kinds.remove(0);
        }
        kinds
    }

    /// A single file's diff starts with an empty row where a folder's diff names the file, so
    /// its code shows on the same rows either way.
    #[test]
    fn a_single_files_diff_starts_with_an_empty_row() {
        let (_dir, layout) = approved_engine(Folds {
            single_file: true,
            ..Folds::default()
        });
        assert_eq!(layout.row(0).as_ref().map(Row::kind), Some(RowKind::Spacer));
        assert_eq!(
            layout.row(1).as_ref().map(Row::kind),
            Some(RowKind::Fold),
            "its first hunk follows"
        );
    }

    /// Approved hunks fold to their fold rows, and with every hunk folded no unchanged line
    /// shows: no context, no gap and no spacer, only a list of fold rows.
    #[test]
    fn folded_hunks_show_no_context_without_a_change() {
        let (_dir, layout) = approved_engine(Folds {
            single_file: true,
            ..Folds::default()
        });
        assert_eq!(layout.hunks.len(), 3);
        assert_eq!(kinds(&layout), [RowKind::Fold; 3]);
        // After the empty row the diff starts with, only the fold rows.
        assert!(
            layout
                .all_rows()
                .iter()
                .skip(1)
                .all(|row| row.note().is_some_and(|note| note.folded))
        );
        for (hunk, Hunk { unit, .. }) in layout.hunks.iter().enumerate() {
            assert_eq!(layout.unit_rows[unit], hunk + 1);
            assert_eq!(layout.row(hunk + 1).unwrap().hunk, Some(hunk));
        }
    }

    /// An unfolded hunk between folded ones keeps the gaps that lead to and from it, each with
    /// air above and below, while the file's leading and trailing lines beside folded hunks
    /// stay out.
    #[test]
    fn context_beside_an_unfolded_hunk_stays() {
        let (_dir, folded) = approved_engine(Folds {
            single_file: true,
            ..Folds::default()
        });
        let middle = [folded.hunks[1].unit];
        let (_dir, layout) = approved_engine(Folds {
            single_file: true,
            opened: middle.iter().copied().collect(),
            ..Folds::default()
        });
        let kinds = kinds(&layout);
        assert_eq!(kinds.first(), Some(&RowKind::Fold), "{kinds:?}");
        assert_eq!(kinds.last(), Some(&RowKind::Fold), "{kinds:?}");
        assert_eq!(
            kinds.iter().filter(|&&kind| kind == RowKind::Gap).count(),
            2,
            "{kinds:?}"
        );
        assert_eq!(
            kinds[1..4],
            [RowKind::Spacer, RowKind::Gap, RowKind::Spacer]
        );
        let header = layout.unit_rows[&middle[0]];
        assert!(!layout.row(header).unwrap().note().unwrap().folded);
        assert_eq!(layout.row(header + 1).unwrap().kind(), RowKind::Context);
        let last = layout.row(layout.row_count() - 1).unwrap();
        assert!(last.note().unwrap().folded);
        let before_last: Vec<RowKind> = (layout.row_count() - 4..layout.row_count() - 1)
            .map(|index| layout.row(index).unwrap().kind())
            .collect();
        assert_eq!(
            before_last,
            [RowKind::Spacer, RowKind::Gap, RowKind::Spacer]
        );
        // Lines keep their base numbers whatever folds around them.
        let unfolded = layout
            .all_rows()
            .iter()
            .filter(|row| row.kind() == RowKind::Context)
            .filter_map(|row| row.cells().next())
            .all(|cell| cell.base.is_some() && cell.head.is_some());
        assert!(unfolded);
    }

    /// Showing approved hunks includes their context and gaps.
    /// The reviewer's folds still apply.
    #[test]
    fn approved_hunks_show_on_request() {
        let (_dir, shown) = approved_engine(Folds {
            single_file: true,
            approved: Approved::Shown,
            ..Folds::default()
        });
        let kinds = kinds(&shown);
        // The engine's first change is within its first ten lines and its last within its
        // last ten, so its start and end show whole; longer stretches between hunks fold, and
        // an open hunk without a tag has no header.
        assert_eq!(kinds.first(), Some(&RowKind::Context), "{kinds:?}");
        assert_eq!(kinds.last(), Some(&RowKind::Context), "{kinds:?}");
        assert!(kinds.contains(&RowKind::Gap), "{kinds:?}");
        assert!(kinds.contains(&RowKind::Added) || kinds.contains(&RowKind::Removed));
        assert!(
            shown
                .rows
                .iter()
                .filter_map(Entry::note)
                .all(|note| !note.folded)
        );

        let first = [shown.hunks[0].unit];
        let (_dir, refolded) = approved_engine(Folds {
            single_file: true,
            approved: Approved::Shown,
            units: first.iter().copied().collect(),
            ..Folds::default()
        });
        let header = refolded.unit_rows[&first[0]];
        assert_eq!(
            header, 1,
            "no context leads to a folded first hunk, after the empty row"
        );
        assert!(refolded.row(header).unwrap().note().unwrap().folded);
    }

    /// Lays out every unit of `review` under the apps' default policy, with the folds `folds`
    /// makes for its current revision.
    fn lay_out_review(
        review: &review_core::Review,
        folds: impl FnOnce(&RevisionView<'_>) -> Folds,
    ) -> Layout {
        lay_out_review_under(review, AUTO_APPROVE, folds)
    }

    /// Lays out every unit of `review`, deciding under `policy` which units need review, with
    /// the folds `folds` makes for its current revision.
    fn lay_out_review_under(
        review: &review_core::Review,
        policy: review_core::ReviewPolicy,
        folds: impl FnOnce(&RevisionView<'_>) -> Folds,
    ) -> Layout {
        let history = review.history().unwrap();
        let view = history.current_view_under(policy).unwrap();
        let folds = folds(&view);
        present(
            build(&Source::Verified(view), &view.unit_ids(), &folds),
            Presentation::default(),
        )
    }

    /// The head files' text of `files`, by path, as the view loads it for context.
    fn texts(files: &[(&str, &str)]) -> HashMap<String, Arc<FullText>> {
        files
            .iter()
            .map(|&(path, text)| (path.to_owned(), Arc::new(FullText::new(text))))
            .collect()
    }

    /// The units of `view` proven formatting-only, in position order.
    fn reformatted(view: &RevisionView<'_>) -> Vec<UnitId> {
        view.unit_ids()
            .into_iter()
            .filter(|&unit| view.unit(unit).unwrap().formatting_only())
            .collect()
    }

    /// The rows of `layout` of kind `kind`.
    fn count(layout: &Layout, kind: RowKind) -> usize {
        layout
            .all_rows()
            .iter()
            .filter(|row| row.kind() == kind)
            .count()
    }

    /// The header rows and fold rows of `layout`, the rows that stand for a hunk.
    fn headers(layout: &Layout) -> usize {
        count(layout, RowKind::Header) + count(layout, RowKind::Fold)
    }

    /// Three lines only re-indented, one unchanged line apart, approved automatically: alone they
    /// fold to a list of fold rows, as approved hunks do, but once the reviewer opens the first
    /// and the third, the second reads on between their code, without a row of its own.
    #[test]
    fn reformatting_can_read_on_reformatting_the_reviewer_opened() {
        let dir = tempfile::tempdir().unwrap();
        let base = indoc! {"
            fn a() {
                let x0 = 0;
                let x1 = 1;
                let x2 = 2;
                let x3 = 3;
                let x4 = 4;
            }
        "};
        let head = indoc! {"
            fn a() {
                    let x0 = 0;
                let x1 = 1;
                    let x2 = 2;
                let x3 = 3;
                    let x4 = 4;
            }
        "};
        let review = crate::testing::review_of(dir.path(), &[("a.rs", base)], &[("a.rs", head)]);
        let mut units = Vec::new();
        let folded = lay_out_review(&review, |view| {
            units = reformatted(view);
            Folds {
                texts: texts(&[("a.rs", head)]),
                single_file: true,
                ..Folds::default()
            }
        });
        assert_eq!(units.len(), 3);
        assert!(units.iter().all(|&unit| folded.is_folded(unit)));
        assert_eq!(count(&folded, RowKind::Fold), 3);

        let opened = lay_out_review(&review, |_| Folds {
            texts: texts(&[("a.rs", head)]),
            single_file: true,
            opened: HashSet::from([units[0], units[2]]),
            ..Folds::default()
        });
        assert!(!opened.is_folded(units[1]), "the second reads on");
        assert_eq!(headers(&opened), 0);
    }

    /// A move folded into its one row draws no code, so reformatting beside it still folds as
    /// approved: no code of its own shows around it to read on with.
    #[test]
    fn reformatting_beside_a_folded_move_folds() {
        let dir = tempfile::tempdir().unwrap();
        let block = indoc! {"
                let value_0 = compute_value(0, &inputs, &mut state);
                let value_1 = compute_value(1, &inputs, &mut state);
                let value_2 = compute_value(2, &inputs, &mut state);
                let value_3 = compute_value(3, &inputs, &mut state);
                let value_4 = compute_value(4, &inputs, &mut state);
                let value_5 = compute_value(5, &inputs, &mut state);
        "};
        let keep = indoc! {"
            fn keep() {
                let a = 1;
                let b = 2;
            }
        "};
        let reindented = indoc! {"
            fn keep() {
                    let a = 1;
                let b = 2;
        "};
        let head_keep = [reindented, block, "}\n"].concat();
        let review = crate::testing::review_of(
            dir.path(),
            &[
                ("a.rs", keep.to_owned()),
                ("b.rs", ["fn other() {\n", block, "}\n"].concat()),
            ],
            &[
                ("a.rs", head_keep.clone()),
                ("b.rs", ["fn other() {\n", "}\n"].concat()),
            ],
        );
        let mut units = Vec::new();
        let mut moved = false;
        let layout = lay_out_review(&review, |view| {
            units = reformatted(view);
            moved = view.unit_ids().iter().any(|&unit| {
                view.file(unit).unwrap().display_path() == "a.rs"
                    && matches!(view.collapse(unit), Ok(Some(Collapse::Moved(_))))
            });
            Folds {
                texts: texts(&[("a.rs", &head_keep)]),
                ..Folds::default()
            }
        });
        assert!(moved, "the block arrives in a.rs as a move");
        assert_eq!(units.len(), 1);
        assert!(layout.is_folded(units[0]));
        assert!(
            layout
                .all_rows()
                .iter()
                .any(|row| row.unit == units[0] && row.kind() == RowKind::Fold),
            "its fold row shows"
        );
    }

    /// A folder's diff lays a file out before its text arrives, without context: a rewritten
    /// statement reads as one diff there too, with no header row between its units, and so
    /// does it once the text is there.
    #[test]
    fn a_rewritten_statement_has_no_headers_before_its_text_arrives() {
        use crate::testing::{REWRITTEN_AFTER, REWRITTEN_BEFORE};
        let dir = tempfile::tempdir().unwrap();
        let review = crate::testing::review_of(
            dir.path(),
            &[("a.rs", REWRITTEN_BEFORE)],
            &[("a.rs", REWRITTEN_AFTER)],
        );
        let bare = lay_out_review(&review, |_| Folds::default());
        assert!(bare.hunks.len() > 4, "{:?}", bare.hunks);
        assert_eq!(headers(&bare), 0);
        let with_text = lay_out_review(&review, |_| Folds {
            texts: texts(&[("a.rs", REWRITTEN_AFTER)]),
            ..Folds::default()
        });
        assert_eq!(with_text.hunks, bare.hunks);
        assert_eq!(headers(&with_text), 0);
    }

    /// A block that two moves take out of a function shows as their two move rows, no code, so
    /// reformatting beside it still folds as approved: the body that would show around it is
    /// the move rows the layout draws, whatever the engine says of the block as one unit.
    #[test]
    fn reformatting_beside_a_block_two_moves_take_folds() {
        let dir = tempfile::tempdir().unwrap();
        let widths = indoc! {"
                let width_0 = measure_width(0, &panel, &mut layout);
                let width_1 = measure_width(1, &panel, &mut layout);
                let width_2 = measure_width(2, &panel, &mut layout);
                let width_3 = measure_width(3, &panel, &mut layout);
                let width_4 = measure_width(4, &panel, &mut layout);
                let width_5 = measure_width(5, &panel, &mut layout);
        "};
        let heights = indoc! {"
                let height_0 = measure_height(0, &panel, &mut layout);
                let height_1 = measure_height(1, &panel, &mut layout);
                let height_2 = measure_height(2, &panel, &mut layout);
                let height_3 = measure_height(3, &panel, &mut layout);
                let height_4 = measure_height(4, &panel, &mut layout);
                let height_5 = measure_height(5, &panel, &mut layout);
        "};
        let keep = indoc! {"
            fn keep() {
                let a = 1;
                let b = 2;
        "};
        let reindented = indoc! {"
            fn keep() {
                    let a = 1;
                let b = 2;
            }
        "};
        let review = crate::testing::review_of(
            dir.path(),
            &[
                ("a.rs", [keep, widths, heights, "}\n"].concat()),
                ("b.rs", ["fn other() {\n", "}\n"].concat()),
                ("c.rs", ["fn third() {\n", "}\n"].concat()),
            ],
            &[
                ("a.rs", reindented.to_owned()),
                ("b.rs", ["fn other() {\n", widths, "}\n"].concat()),
                ("c.rs", ["fn third() {\n", heights, "}\n"].concat()),
            ],
        );
        let mut units = Vec::new();
        let layout = lay_out_review(&review, |view| {
            units = reformatted(view);
            Folds {
                texts: texts(&[("a.rs", reindented)]),
                ..Folds::default()
            }
        });
        // The block leaves a.rs as two moves, which the layout draws as their two rows.
        let in_a = |row: &Row<'_>| {
            layout
                .files
                .get(row.file)
                .is_some_and(|file| file.path == "a.rs")
        };
        let moves = layout
            .all_rows()
            .iter()
            .filter(|row| in_a(row) && row.kind() == RowKind::Moved)
            .count();
        assert_eq!(
            moves,
            2,
            "{:?}",
            layout.all_rows().iter().map(Row::kind).collect::<Vec<_>>()
        );
        assert_eq!(units.len(), 1);
        assert!(layout.is_folded(units[0]), "nothing around it draws code");
    }

    /// A unit proven formatting-only that only removes a line, beside a re-indented one, keeps
    /// a row of its own, its removed line signed as reformatting, so it is a target the keys
    /// can reach, before the file's text arrives and after.
    #[test]
    fn reformatting_that_only_removes_keeps_its_line() {
        let dir = tempfile::tempdir().unwrap();
        let base = indoc! {"
            fn a() {
                let x = 1;
                let y = 2;

                let z = 3;
            }
        "};
        let head = indoc! {"
            fn a() {
                    let x = 1;
                let y = 2;
                let z = 3;
            }
        "};
        let review = crate::testing::review_of(dir.path(), &[("a.rs", base)], &[("a.rs", head)]);
        for text in [false, true] {
            let mut removes = None;
            let layout =
                lay_out_review_under(&review, review_core::ReviewPolicy::MARKS_ONLY, |view| {
                    removes = view.unit_ids().into_iter().find(|&unit| {
                        let record = view.unit(unit).unwrap();
                        record.formatting_only()
                            && record.chunk().is_some_and(|chunk| chunk.added.is_empty())
                    });
                    Folds {
                        texts: if text {
                            texts(&[("a.rs", head)])
                        } else {
                            HashMap::new()
                        },
                        ..Folds::default()
                    }
                });
            let removes = removes.expect("the engine proves the removed line formatting-only");
            let rows: Vec<(RowKind, bool)> = layout
                .all_rows()
                .iter()
                .filter(|row| row.unit == removes && row.hunk.is_some())
                .filter_map(|row| row.cells().next().map(|cell| (cell.kind, cell.quiet)))
                .collect();
            // Its one removed line, quiet, which draws signed as reformatting.
            assert_eq!(rows, [(RowKind::Removed, true)], "text {text}");
        }
    }

    /// A folded approved unit among edits in other functions stands where its lines would, at
    /// their indentation, between the line before them and the line after them, so it names
    /// only them and no edit reads as part of it.
    #[test]
    fn a_fold_row_stands_where_its_lines_are() {
        let dir = tempfile::tempdir().unwrap();
        let base = indoc! {"
            pub fn total(items: &[u32]) -> u32 {
                let mut sum = 0;
                for item in items {
                    sum += item;
                }
                sum
            }

            pub fn report(lines: &[Line]) -> Vec<String> {
                if lines.is_empty() {
                    return Vec::new();
                }
                lines.iter().map(|line| line.text.clone()).collect()
            }

            pub fn average(items: &[u32]) -> u32 {
                let count = items.len() as u32;
                total(items) / count
            }
        "};
        let head = indoc! {"
            pub fn total(items: &[u32]) -> u32 {
                let mut sum = 1;
                for item in items {
                    sum += item;
                }
                sum
            }

            pub fn report(lines: &[Line]) -> Vec<String> {
                if lines.is_empty() {
                    return Vec::new();
                }
                lines
                    .iter()
                    .map(|line| line.text.clone())
                    .collect()
            }

            pub fn average(items: &[u32]) -> u32 {
                let count = items.len() as u32;
                total(items) / count.max(1)
            }
        "};
        let review = crate::testing::review_of(dir.path(), &[("a.rs", base)], &[("a.rs", head)]);
        let layout = lay_out_review(&review, |_| Folds {
            texts: texts(&[("a.rs", head)]),
            single_file: true,
            ..Folds::default()
        });
        let rows = layout.all_rows();
        let at = rows
            .iter()
            .position(|row| row.kind() == RowKind::Fold)
            .unwrap();
        let fold = rows[at].note().unwrap();
        assert_eq!(
            fold.rule_label(fold.badge),
            "L13–16 · 1 line → 4 lines reformatted only · auto-approved"
        );
        assert_eq!(fold.indent, 4);
        // The nearest lines of code around it, by their zero-based head line.
        let head_line = |row: &Row<'_>| row.cells().next()?.head.map(|head| head.line);
        let before = rows[..at].iter().rev().find_map(head_line);
        let after = rows[at + 1..].iter().find_map(head_line);
        assert_eq!(
            (before, after),
            (Some(11), Some(16)),
            "lines 13–16 fold between 12 and 17"
        );
        assert_eq!(count(&layout, RowKind::Header), 0);
    }

    /// A folded unit that replaces many lines with few names both, so its row never claims
    /// less than Space marks; one that only adds or keeps its line count names its lines once.
    #[test]
    fn a_fold_row_names_all_its_unit_replaces() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let base = (1..=40).fold(String::new(), |mut base, line| {
            writeln!(base, "let a{line} = {line};").unwrap();
            base
        });
        let head = "let all = 40;\n";
        let review =
            crate::testing::review_of(dir.path(), &[("a.rs", base.as_str())], &[("a.rs", head)]);
        let layout = lay_out_review(&review, |view| Folds {
            units: view.unit_ids().into_iter().collect(),
            single_file: true,
            ..Folds::default()
        });
        let folds: Vec<String> = layout
            .all_rows()
            .iter()
            .filter_map(Row::note)
            .filter(|note| note.kind == RowKind::Fold)
            .map(|note| note.rule_label(note.badge))
            .collect();
        assert_eq!(folds, ["L1 · 40 lines → 1 line to review"]);
    }

    /// A unit approved automatically that the reviewer folds and marks reads as the mark still
    /// saving says throughout, its tag included, never as approved automatically and to review
    /// at once.
    #[test]
    fn a_fold_row_reads_as_the_mark_still_saving() {
        let (_dir, review) = demo_review(1);
        let history = review.history().unwrap();
        let view = history.current_view_under(AUTO_APPROVE).unwrap();
        let auto = view
            .unit_ids()
            .into_iter()
            .find(|&unit| view.standing(unit).ok() == Some(Standing::AutoApproved))
            .expect("the demo approves reformatting automatically");
        let fold_of = |pending: HashMap<UnitId, review_core::MarkVerdict>| {
            let folds = Folds {
                units: HashSet::from([auto]),
                pending,
                single_file: true,
                ..Folds::default()
            };
            let layout = present(
                build(&Source::Verified(view), &view.unit_ids(), &folds),
                Presentation::default(),
            );
            layout
                .all_rows()
                .iter()
                .filter(|row| row.unit == auto && row.kind() == RowKind::Fold)
                .find_map(|row| row.note().map(|note| note.rule_label(note.badge)))
                .unwrap()
        };
        assert!(fold_of(HashMap::new()).contains("reformatted only · auto-approved"));
        let unseen = fold_of(HashMap::from([(auto, review_core::MarkVerdict::Unseen)]));
        assert!(unseen.contains("reformatted only · to review"), "{unseen}");
        let seen = fold_of(HashMap::from([(auto, review_core::MarkVerdict::Seen)]));
        assert!(seen.contains("reformatted only · seen"), "{seen}");
    }

    /// A fold row starts at the indentation of the first line it hides, tabs expanded as the
    /// code shows them.
    #[test]
    fn a_fold_row_takes_its_lines_indentation() {
        // Only the first line counts.
        let lines = ["        let a = 1;\n", "    let b = 2;\n"].concat();
        assert_eq!(indentation(&lines), 8);
        assert_eq!(indentation("\t\tlet a = 1;\n"), 2 * TAB_CELLS);
        assert_eq!(indentation("let a = 1;\n"), 0);
        assert_eq!(indentation(""), 0);
    }

    /// A generated file re-indented throughout is one display hunk of thousands of units, which
    /// the layout groups in one pass, never a pass over the hunk for each of its units, and
    /// never laying out a unit's body to learn whether it draws code: half of them approved by
    /// marks still saving read on between the other half.
    #[test]
    fn thousands_of_reformatted_units_in_one_hunk_lay_out_quickly() {
        const UNITS: usize = 20_000;
        // The engine would take minutes to prove so many chunks in a test build, so they stand in
        // for the units of a small review's analysis: every other line of a file re-indented, so
        // each is a chunk of its own, one unchanged line from the next, proven formatting-only.
        let dir = tempfile::tempdir().unwrap();
        let review = crate::testing::review_of(
            dir.path(),
            &[("a.rs", "    let v = 0;\n")],
            &[("a.rs", "        let v = 0;\n")],
        );
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let mut analysis = view.analysis().unwrap().clone();
        let [reindent] =
            <[Chunk; 1]>::try_from(Chunk::between("    let v = 0;\n", "        let v = 0;\n"))
                .unwrap();
        analysis.units = (0..UNITS)
            .map(|unit| {
                let mut chunk = reindent.clone();
                chunk.old.start = 2 * unit;
                chunk.new.start = 2 * unit;
                review_core::analysis::Unit {
                    file: 0,
                    kind: UnitKind::Chunk(chunk),
                    proof: Proof::Formatting,
                    moved: false,
                }
            })
            .collect();
        let new = ["        let v = 0;\n", "    let v = 0;\n"]
            .concat()
            .repeat(UNITS);
        let changes = Changes::of(&analysis, view.number());
        let units = changes.unit_ids();
        assert_eq!(units.len(), UNITS);
        let folds = Folds {
            texts: texts(&[("a.rs", &new)]),
            pending: units
                .iter()
                .step_by(2)
                .map(|&unit| (unit, review_core::MarkVerdict::Seen))
                .collect(),
            ..Folds::default()
        };
        let started = std::time::Instant::now();
        let layout = present(
            build(&Source::Pending(changes), &units, &folds),
            Presentation::default(),
        );
        let took = started.elapsed();
        assert_eq!(layout.hunks.len(), UNITS);
        assert_eq!(headers(&layout), 0, "one display hunk has no header rows");
        assert_eq!(
            count(&layout, RowKind::Fold),
            0,
            "the approved half reads on"
        );
        assert!(
            took < std::time::Duration::from_secs(10),
            "laying out took {took:?}"
        );
    }
}
