//! The full history of a review: revisions with their analyses and correspondences, and the
//! marks, notes and walkthroughs from the event log.
//!
//! Review state is derived here.
//! Correspondences chain across revisions, so each unit knows its last reviewed predecessor even
//! when intermediate revisions were never reviewed.
//! The log's records apply in log order, and a history read again is the one read before
//! extended by the records appended since, so it costs what they changed, not the whole review.

use std::collections::HashMap;
use std::sync::Arc;

use serde::Serialize;

use crate::analysis::{Analysis, AnalysisDraft, CompletedDiff, Diff, FileChange, Proof};
use crate::correspond::{Link, LinkKind, Reformatting, same_entry};
use crate::error::Error;
use crate::ids::{ObjectId, RevisionNumber, UnitId, UnitIndex};
use crate::standing::ReviewPolicy;
use crate::store::events::{Event, MarkVerdict, NoteEvent, RevisionEvent, WalkthroughEvent};
use crate::store::log::Prefix;
use crate::view::{Changes, RevisionView};

/// A verdict that counts as reviewed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Looked at.
    Seen,
    /// Approved.
    Accepted,
    /// Needs attention.
    Flagged,
}

impl Verdict {
    /// Returns the verdict's name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Seen => "seen",
            Self::Accepted => "accepted",
            Self::Flagged => "flagged",
        }
    }
}

/// The review state of one unit at one revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum UnitState {
    /// No marked predecessor: never reviewed.
    New,
    /// Explicitly marked `unseen` here or on its chain: requires review again.
    Unseen {
        /// The unit the `unseen` mark was made on.
        marked: UnitId,
    },
    /// Reviewed: marked here, or every link back to the mark is unchanged or a piece.
    Reviewed {
        /// The verdict.
        verdict: Verdict,
        /// The unit the mark was made on.
        marked: UnitId,
        /// Whether the mark was made on an earlier revision.
        inherited: bool,
    },
    /// A predecessor was reviewed, but the change differs since, or its identity is uncertain;
    /// or some of its changes since were approved and others were not.
    ChangedSinceReviewed {
        /// The verdict of the last review.
        verdict: Verdict,
        /// The unit that was last reviewed, for the interdiff: the unit a whole mark was made
        /// on, or the one the last partial approval was, whose approved text then stands for
        /// the reviewed change.
        reviewed: UnitId,
        /// What the change since that whole mark is proven to be, where every link back to it
        /// is unchanged, a piece, or reformatted. Where the review's policy accepts that proof,
        /// the unit counts as reviewed with the mark's verdict.
        #[serde(skip)]
        reformatted: Proof,
    },
}

impl UnitState {
    /// Returns whether the unit counts as reviewed.
    #[must_use]
    pub fn is_reviewed(self) -> bool {
        matches!(self, Self::Reviewed { .. })
    }

    /// Returns the state's short name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Unseen { .. } => "unseen",
            Self::Reviewed { verdict, .. } => verdict.name(),
            Self::ChangedSinceReviewed { .. } => "changed",
        }
    }
}

/// A revision as recorded in the log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RevisionRecord {
    /// The revision's number.
    pub number: RevisionNumber,
    /// The base snapshot.
    pub base: ObjectId,
    /// The head snapshot.
    pub head: ObjectId,
    /// The target branch commit, when there is one.
    pub target: Option<ObjectId>,
    /// Every merge base git reported.
    pub merge_bases: Vec<ObjectId>,
    /// Seconds since the Unix epoch.
    pub recorded_at: u64,
    /// The branch checked out when the working tree was captured, if one was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The commit `HEAD` was at when the working tree was captured, if it had one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_commit: Option<ObjectId>,
    /// The number of the branch's pull request when the working tree was captured, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<u64>,
}

impl From<&RevisionEvent> for RevisionRecord {
    fn from(event: &RevisionEvent) -> Self {
        Self {
            number: event.number,
            base: event.base.clone(),
            head: event.head.clone(),
            target: event.target.clone(),
            merge_bases: event.merge_bases.clone(),
            recorded_at: event.recorded_at,
            branch: event.branch.clone(),
            head_commit: event.head_commit.clone(),
            pull_request: event.pull_request,
        }
    }
}

impl From<&RevisionRecord> for RevisionEvent {
    fn from(record: &RevisionRecord) -> Self {
        Self {
            number: record.number,
            base: record.base.clone(),
            head: record.head.clone(),
            target: record.target.clone(),
            merge_bases: record.merge_bases.clone(),
            recorded_at: record.recorded_at,
            branch: record.branch.clone(),
            head_commit: record.head_commit.clone(),
            pull_request: record.pull_request,
        }
    }
}

/// The links between a revision and its predecessor, by unit on either side.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Links {
    /// For each unit of the older revision, its links to the newer one.
    successors: Vec<Vec<Link>>,
    /// For each unit of the newer revision, its links to the older one.
    predecessors: Vec<Vec<Link>>,
}

impl Links {
    /// Indexes `correspondence`, the links between a revision of `older` units and one of
    /// `newer` units, dropping each end of a link that names a unit out of range.
    pub(crate) fn new(correspondence: &[Link], older: usize, newer: usize) -> Self {
        let mut links = Self {
            successors: vec![Vec::new(); older],
            predecessors: vec![Vec::new(); newer],
        };
        for link in correspondence {
            if let Some(entry) = links.successors.get_mut(link.older.get()) {
                entry.push(*link);
            }
            if let Some(entry) = links.predecessors.get_mut(link.newer.get()) {
                entry.push(*link);
            }
        }
        links
    }
}

/// Precomputed predecessors and upcoming snapshot pairs for a batch of appended revisions.
struct RevisionPlan {
    predecessors: Vec<Option<usize>>,
    analysis_pairs: Vec<(ObjectId, ObjectId)>,
    correspond_pairs: Vec<(ObjectId, ObjectId)>,
}

/// A revision's predecessor and the correspondence into the revision.
#[derive(Debug, Clone, PartialEq)]
struct Predecessor {
    number: RevisionNumber,
    links: Arc<Links>,
}

/// A revision's ordered changes, with move and copy evidence when it is available.
#[derive(Debug, Clone)]
pub enum RevisionAnalysis {
    /// A sealed analysis read or computed synchronously.
    Complete(Arc<Analysis>),
    /// The files and units, ready to verify and display.
    Draft(Arc<AnalysisDraft>),
}

impl PartialEq for RevisionAnalysis {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Complete(left), Self::Complete(right)) => left == right,
            (Self::Draft(left), Self::Draft(right)) => left.key() == right.key(),
            _ => false,
        }
    }
}

impl RevisionAnalysis {
    pub(crate) fn sealed(&self) -> Option<&Arc<Analysis>> {
        match self {
            Self::Complete(analysis) => Some(analysis),
            Self::Draft(_) => None,
        }
    }

    pub(crate) fn diff(&self) -> Diff<'_> {
        match self {
            Self::Complete(analysis) => analysis.diff(),
            Self::Draft(draft) => draft.diff(),
        }
    }

    /// The changed entries, in display order.
    #[must_use]
    pub fn files(&self) -> &[crate::analysis::FileChange] {
        self.diff().files
    }

    fn same_diff(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Complete(left), Self::Complete(right)) => left.digest == right.digest,
            (Self::Draft(left), Self::Draft(right)) => left.key() == right.key(),
            _ => false,
        }
    }

    /// The prepared diff awaiting move and copy detection, if there is one.
    #[must_use]
    pub fn draft(&self) -> Option<&Arc<AnalysisDraft>> {
        match self {
            Self::Draft(draft) => Some(draft),
            Self::Complete(_) => None,
        }
    }

    /// The changes of this revision, with the supplied annotations when they match its draft.
    #[must_use]
    pub fn changes<'a>(
        &'a self,
        number: RevisionNumber,
        completed: Option<&'a CompletedDiff>,
    ) -> Changes<'a> {
        match self {
            Self::Complete(analysis) => Changes::of(analysis, number),
            Self::Draft(draft) => {
                match completed.filter(|completed| completed.key() == draft.key()) {
                    Some(completed) => Changes::of(&completed.analysis, number),
                    None => Changes::draft(draft.diff(), number),
                }
            }
        }
    }
}

/// One revision's data within a [`History`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RevisionData {
    pub record: RevisionRecord,
    pub analysis: RevisionAnalysis,
    predecessor: Option<Predecessor>,
    /// The latest valid review action on each unit that has one: a later mark replaces a
    /// partial approval and the other way around.
    actions: HashMap<UnitIndex, Action>,
    pub states: Vec<UnitState>,
}

/// Everything known about a review, with review state derived for every revision.
///
/// A history read for a live working-tree review may end in a provisional revision: the
/// working tree as captured just now, numbered after the last recorded revision but not
/// recorded, so it takes part in no other history; see [`Self::is_provisional`].
///
/// A history never changes once read.
/// Histories read one after another share whatever the log's records since left as it was,
/// and cloning one copies no text.
#[derive(Debug, Clone, PartialEq)]
pub struct History {
    revisions: Vec<Arc<RevisionData>>,
    order: HistoryOrder,
    notes: Arc<Vec<NoteEvent>>,
    walkthroughs: Arc<Vec<WalkthroughEvent>>,
    warnings: Arc<Vec<String>>,
    /// The part of the log this history was read from.
    prefix: Prefix,
    provisional: bool,
}

/// Which recorded revision a capture continues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryOrder {
    /// Continue the last revision recorded.
    Recorded,
    /// Resume the most recent revision of the captured branch when there is one.
    Checkout,
}

impl HistoryOrder {
    pub(crate) fn same_branch(self, before: Option<&str>, after: Option<&str>) -> bool {
        self == Self::Recorded || before == after
    }

    pub(crate) fn same_revision(self, before: &RevisionRecord, after: &RevisionRecord) -> bool {
        before.number == after.number
            && before.base == after.base
            && before.head == after.head
            && self.same_branch(before.branch.as_deref(), after.branch.as_deref())
    }
}

/// What extends a [`History`]: the records appended to the log since it was read, or a
/// provisional revision, and where to get what each revision among them needs.
pub(crate) struct HistoryInput<'a> {
    /// The records, in log order, followed by the provisional revision's when there is one.
    pub events: Vec<Event>,
    /// The part of the log the history has read once extended.
    pub prefix: Prefix,
    /// Whether the last revision is provisional.
    pub provisional: bool,
    /// Returns the analysis of a revision.
    pub analysis: &'a mut dyn FnMut(&RevisionEvent) -> Result<RevisionAnalysis, Error>,
    /// Returns the links into a revision from its predecessor.
    pub links: &'a LinksInto<'a>,
    /// Returns what each unit is proven to be against the unit its reviewer marked whole.
    pub reformatted: &'a ReformattedSince<'a>,
}

/// Returns the links into a revision given its event and the two analyses, older first.
pub(crate) type LinksInto<'a> =
    dyn Fn(&RevisionEvent, &RevisionAnalysis, &RevisionAnalysis) -> Result<Arc<Links>, Error> + 'a;

/// Returns what each of the units of a revision is proven to be against the unit of an earlier
/// one that its reviewer marked whole, by evidence between the two revisions alone.
pub(crate) type ReformattedSince<'a> =
    dyn Fn(Diff<'_>, &[Reformatting<'_>]) -> Result<Vec<Proof>, Error> + 'a;

impl History {
    /// Returns the history of a review that recorded nothing.
    pub(crate) fn empty(order: HistoryOrder) -> Self {
        Self {
            revisions: Vec::new(),
            order,
            notes: Arc::default(),
            walkthroughs: Arc::default(),
            warnings: Arc::default(),
            prefix: Prefix::empty(),
            provisional: false,
        }
    }

    /// Returns this history extended by `input`: its records applied in log order, then the
    /// states derived again from the earliest revision they add or act on.
    ///
    /// Every revision before that one stays shared with this history, and so do the links
    /// between them; only a history of recorded revisions is extended, since nothing follows a
    /// provisional revision.
    /// Applying a log's records in one input or in several gives the same history, which is
    /// how a history read again equals one read from the start.
    ///
    /// # Errors
    ///
    /// Returns the errors of `input`'s `analysis` and `links`.
    pub(crate) fn extended(&self, input: HistoryInput<'_>) -> Result<Self, Error> {
        self.extend_events(input, None)
    }

    /// Extends this history as [`Self::extended`] does, selecting each new revision's predecessor
    /// once and passing upcoming analysis and correspondence snapshot pairs to `on_plan` only
    /// when `input.events` adds two or more revisions.
    ///
    /// # Errors
    ///
    /// Returns the errors of `input`'s `analysis` and `links`.
    pub(crate) fn extended_with_plan(
        &self,
        input: HistoryInput<'_>,
        on_plan: impl FnOnce(Vec<(ObjectId, ObjectId)>, Vec<(ObjectId, ObjectId)>),
    ) -> Result<Self, Error> {
        let revision_count = input
            .events
            .iter()
            .filter(|event| matches!(event, Event::Revision(_)))
            .count();
        let planned_predecessors = if revision_count >= 2 {
            let plan = self.plan_revisions(&input.events, revision_count);
            on_plan(plan.analysis_pairs, plan.correspond_pairs);
            Some(plan.predecessors.into_iter())
        } else {
            None
        };
        self.extend_events(input, planned_predecessors)
    }

    fn extend_events(
        &self,
        input: HistoryInput<'_>,
        mut planned_predecessors: Option<std::vec::IntoIter<Option<usize>>>,
    ) -> Result<Self, Error> {
        let HistoryInput {
            events,
            prefix,
            provisional,
            analysis,
            links,
            reformatted,
        } = input;

        let mut history = Self {
            prefix,
            provisional,
            ..self.clone()
        };
        let mut from = history.revisions.len();
        for event in events {
            let acted_on = match event {
                Event::Revision(revision) => {
                    let analysis = analysis(&revision)?;
                    let older = match &mut planned_predecessors {
                        Some(predecessors) => predecessors
                            .next()
                            .flatten()
                            .and_then(|index| history.revisions.get(index))
                            .map(AsRef::as_ref),
                        None => history.preceding(&revision),
                    };
                    let predecessor = match older {
                        Some(older) => Some(Predecessor {
                            number: older.record.number,
                            links: links(&revision, &older.analysis, &analysis)?,
                        }),
                        None => None,
                    };
                    history.revisions.push(Arc::new(RevisionData {
                        record: RevisionRecord::from(&revision),
                        analysis,
                        predecessor,
                        actions: HashMap::new(),
                        states: Vec::new(),
                    }));
                    None
                }
                Event::Mark(mark) => history.act(
                    mark.revision,
                    mark.unit,
                    &mark.evidence,
                    Action::Mark(mark.verdict),
                ),
                Event::PartialApproval(approval) => history.act(
                    approval.revision,
                    approval.unit,
                    &approval.evidence,
                    Action::Partial(approval.text),
                ),
                Event::Note(mut note) => {
                    if let Some(unit) =
                        history.check_evidence(note.revision, note.unit, &note.evidence, "note")
                    {
                        note.unit = unit;
                        Arc::make_mut(&mut history.notes).push(note);
                    }
                    None
                }
                Event::Walkthrough(walkthrough) => {
                    Arc::make_mut(&mut history.walkthroughs).push(walkthrough);
                    None
                }
                // Trust gates tools in the front ends, and the alignment how analyses cut chunks;
                // neither changes review state.
                Event::Trust(_) | Event::Aligned(_) => None,
            };
            if let Some(index) = acted_on {
                from = from.min(index);
            }
        }
        history.derive_states(from, reformatted)?;
        Ok(history)
    }

    /// Selects each appended revision's predecessor once and collects the upcoming analysis and
    /// correspondence snapshot pairs.
    fn plan_revisions(&self, events: &[Event], revision_count: usize) -> RevisionPlan {
        let base_len = self.revisions.len();
        let mut new_branches: Vec<Option<&str>> = Vec::with_capacity(revision_count);
        let mut new_snapshots: Vec<(&ObjectId, &ObjectId)> = Vec::with_capacity(revision_count);
        let mut predecessors = Vec::with_capacity(revision_count);
        let mut analysis_pairs = Vec::with_capacity(revision_count);
        let mut correspond_pairs = Vec::with_capacity(revision_count);
        for event in events {
            let Event::Revision(revision) = event else {
                continue;
            };
            let pred = self.preceding_in(&new_branches, revision.branch.as_deref());
            analysis_pairs.push((revision.base.clone(), revision.head.clone()));
            if let Some(older_index) = pred {
                let older = self
                    .revisions
                    .get(older_index)
                    .map(|older| (&older.record.base, &older.record.head))
                    .or_else(|| {
                        older_index
                            .checked_sub(base_len)
                            .and_then(|offset| new_snapshots.get(offset).copied())
                    });
                if let Some((older_base, older_head)) = older {
                    if older_head != &revision.head {
                        correspond_pairs.push((older_head.clone(), revision.head.clone()));
                    }
                    if older_base != &revision.base {
                        correspond_pairs.push((older_base.clone(), revision.base.clone()));
                    }
                }
            }
            predecessors.push(pred);
            new_branches.push(revision.branch.as_deref());
            new_snapshots.push((&revision.base, &revision.head));
        }
        RevisionPlan {
            predecessors,
            analysis_pairs,
            correspond_pairs,
        }
    }

    fn preceding_in(
        &self,
        appended_branches: &[Option<&str>],
        branch: Option<&str>,
    ) -> Option<usize> {
        let base_len = self.revisions.len();
        let same_branch = match (self.order, branch) {
            (HistoryOrder::Checkout, Some(branch)) => appended_branches
                .iter()
                .rposition(|older| *older == Some(branch))
                .map(|offset| base_len + offset)
                .or_else(|| {
                    self.revisions
                        .iter()
                        .rposition(|older| older.record.branch.as_deref() == Some(branch))
                }),
            _ => None,
        };
        same_branch.or_else(|| (base_len + appended_branches.len()).checked_sub(1))
    }

    fn preceding(&self, revision: &RevisionEvent) -> Option<&RevisionData> {
        let index = self.preceding_in(&[], revision.branch.as_deref())?;
        self.revisions.get(index).map(AsRef::as_ref)
    }

    /// Applies a review action recorded in the log to unit `unit` of revision `revision`, once
    /// its evidence is checked, and returns the revision's index when it applied.
    fn act(
        &mut self,
        revision: RevisionNumber,
        unit: UnitIndex,
        evidence: &str,
        action: Action,
    ) -> Option<usize> {
        let what = match action {
            Action::Mark(_) => "mark",
            Action::Partial(_) => "partial approval",
        };
        let unit = self.check_evidence(revision, unit, evidence, what)?;
        let data = self.revisions.get_mut(revision.index())?;
        Arc::make_mut(data).actions.insert(unit, action);
        Some(revision.index())
    }

    /// Resolves a recorded unit reference, verifying its evidence digest.
    ///
    /// When the unit at the recorded index has different evidence (an analysis recomputed with a
    /// different numbering), the unit with that exact evidence is used instead; when there is
    /// none, or the revision is not recorded before the reference, it is dropped with a warning.
    fn check_evidence(
        &mut self,
        revision: RevisionNumber,
        unit: UnitIndex,
        evidence: &str,
        what: &str,
    ) -> Option<UnitIndex> {
        let Some(data) = self.revisions.get(revision.index()) else {
            Arc::make_mut(&mut self.warnings).push(format!(
                "ignored a {what} on {}: its revision is not recorded before it",
                UnitId::new(revision, unit)
            ));
            return None;
        };
        if data.analysis.diff().evidence_digest(unit).as_deref() == Some(evidence) {
            return Some(unit);
        }
        let found = data.analysis.diff().find_by_digest(evidence);
        if found.is_none() {
            Arc::make_mut(&mut self.warnings).push(format!(
                "ignored a {what} on {}: the unit's evidence no longer matches",
                UnitId::new(revision, unit)
            ));
        }
        found
    }

    /// Derives the state of every unit of the revisions from index `from` on.
    #[tracing::instrument(name = "standings", skip_all, fields(from))]
    fn derive_states(
        &mut self,
        from: usize,
        reformatted: &ReformattedSince<'_>,
    ) -> Result<(), Error> {
        for index in from..self.revisions.len() {
            let Some(number) = RevisionNumber::from_index(index) else {
                continue;
            };
            let (earlier, later) = self.revisions.split_at_mut(index);
            let Some(revision) = later.first_mut() else {
                continue;
            };
            let revision = Arc::make_mut(revision);
            let links = revision
                .predecessor
                .as_ref()
                .map(|previous| &previous.links);
            let before = revision
                .predecessor
                .as_ref()
                .and_then(|previous| earlier.get(previous.number.index()));
            let previous = before.map_or(&[][..], |previous| previous.states.as_slice());
            let diff = revision.analysis.diff();
            let predecessors = |unit: UnitIndex| {
                links
                    .and_then(|links| links.predecessors.get(unit.get()))
                    .map_or(&[][..], Vec::as_slice)
            };
            let mut states: Vec<UnitState> = (0..diff.units.len())
                .map(|unit| {
                    let unit = UnitIndex::new(unit);
                    let id = UnitId::new(number, unit);
                    state_of(
                        id,
                        revision.actions.get(&unit),
                        predecessors(unit),
                        previous,
                    )
                })
                .collect();
            // A unit only reformatted since its whole mark across a link that kept its file
            // whole keeps the last revision's proof, of the same two heads; every other such
            // unit is proven against the revision its reviewer marked.
            let kept = |unit: UnitIndex| {
                let ([link], Some(before)) = (predecessors(unit), before) else {
                    return false;
                };
                let files = (
                    file_of(before.analysis.diff(), link.older),
                    file_of(diff, unit),
                );
                let (Some(older), Some(newer)) = files else {
                    return false;
                };
                same_entry(older.old.as_ref(), newer.old.as_ref())
                    && same_entry(older.new.as_ref(), newer.new.as_ref())
            };
            // Each unit to prove, by its index, and what to prove it against; a unit whose
            // marked revision is gone is not proven.
            let mut proven = Vec::new();
            let mut proofs = Vec::new();
            for (index, state) in states.iter_mut().enumerate() {
                let unit = UnitIndex::new(index);
                let UnitState::ChangedSinceReviewed {
                    reviewed,
                    reformatted,
                    ..
                } = state
                else {
                    continue;
                };
                if *reformatted == Proof::Unproven {
                    continue;
                }
                if kept(unit) {
                    continue;
                }
                match earlier.get(reviewed.revision().index()) {
                    Some(marked) => {
                        proven.push(index);
                        proofs.push(Reformatting {
                            marked: marked.analysis.diff(),
                            marked_unit: reviewed.index(),
                            unit,
                        });
                    }
                    None => *reformatted = Proof::Unproven,
                }
            }
            if !proofs.is_empty() {
                for (index, result) in proven.into_iter().zip(reformatted(diff, &proofs)?) {
                    if let Some(UnitState::ChangedSinceReviewed { reformatted, .. }) =
                        states.get_mut(index)
                    {
                        *reformatted = result;
                    }
                }
            }
            revision.states = states;
        }
        Ok(())
    }

    /// Returns every recorded revision, oldest first.
    #[must_use]
    pub fn revisions(&self) -> Vec<&RevisionRecord> {
        self.revisions
            .iter()
            .map(|revision| &revision.record)
            .collect()
    }

    /// Returns the current revision: the last one recorded, which is what the target pointed at
    /// when it was last observed.
    ///
    /// Only the current revision accepts marks, and review state always flows forward in time.
    #[must_use]
    pub fn current(&self) -> Option<RevisionNumber> {
        RevisionNumber::from_index(self.revisions.len().checked_sub(1)?)
    }

    /// Returns whether `revision` identifies the same capture in two readings of this review.
    ///
    /// Provisional captures of a checkout can have the same number and snapshots on different
    /// branches.
    #[must_use]
    pub fn same_revision(&self, other: &Self, revision: RevisionNumber) -> bool {
        self.order == other.order
            && self
                .revision(revision)
                .zip(other.revision(revision))
                .is_some_and(|(before, after)| {
                    self.order.same_revision(&before.record, &after.record)
                })
    }

    /// Returns how much of the review's log this history was read from: the log's length in
    /// bytes.
    ///
    /// The log only grows, so of two histories of one review, the one with the larger version
    /// knows every mark and revision the other knows; one with an equal version knows the same,
    /// apart from a provisional revision.
    #[must_use]
    pub fn version(&self) -> u64 {
        self.prefix.length()
    }

    /// Returns the part of the log this history was read from, which a writer acting on it
    /// checks the log still starts with.
    pub(crate) fn prefix(&self) -> &Prefix {
        &self.prefix
    }

    /// Returns whether revision `number` is provisional: the working tree as captured for a live
    /// review, shown but not recorded.
    ///
    /// Only the [current](Self::current) revision can be provisional.
    /// [`Review::mark`](crate::Review::mark) records it before its marks, provided the log
    /// still ends at the revision before it, so a provisional revision is never marked unless
    /// it is recorded exactly as shown.
    #[must_use]
    pub fn is_provisional(&self, number: RevisionNumber) -> bool {
        self.provisional && self.current() == Some(number)
    }

    /// Returns this history up to its last recorded revision, without a provisional one.
    pub(crate) fn recorded(&self) -> Self {
        let mut recorded = self.clone();
        if recorded.provisional {
            recorded.revisions.pop();
            recorded.provisional = false;
        }
        recorded
    }

    /// Returns warnings about marks, notes or walkthroughs that could not be applied.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Returns a view of revision `number` that decides by marks alone, under
    /// [`ReviewPolicy::MARKS_ONLY`].
    ///
    /// A front end that approves anything automatically builds its views with
    /// [`Self::view_under`] instead, so no embedder approves units it never asked to.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnknownRevision`] when the revision does not exist.
    pub fn view(&self, number: RevisionNumber) -> Result<RevisionView<'_>, Error> {
        self.view_under(number, ReviewPolicy::MARKS_ONLY)
    }

    /// Returns a view of revision `number` that decides under `policy` which units still need
    /// the reviewer.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnknownRevision`] when the revision does not exist.
    pub fn view_under(
        &self,
        number: RevisionNumber,
        policy: ReviewPolicy,
    ) -> Result<RevisionView<'_>, Error> {
        self.view_under_with(number, policy, None)
    }

    /// Views a revision under `policy`, using matching annotations supplied by the caller.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnknownRevision`] when the revision does not exist.
    pub fn view_under_with<'a>(
        &'a self,
        number: RevisionNumber,
        policy: ReviewPolicy,
        completed: Option<&'a CompletedDiff>,
    ) -> Result<RevisionView<'a>, Error> {
        let data = self
            .revision(number)
            .ok_or(Error::UnknownRevision(number))?;
        Ok(RevisionView::new(
            self,
            data.analysis.changes(number, completed),
            policy,
        ))
    }

    /// Returns a view of the [current](Self::current) revision that decides by marks alone, as
    /// [`Self::view`] does.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoRevisions`] when nothing was recorded yet.
    pub fn current_view(&self) -> Result<RevisionView<'_>, Error> {
        self.current_view_under(ReviewPolicy::MARKS_ONLY)
    }

    /// Returns a view of the [current](Self::current) revision that decides under `policy`, as
    /// [`Self::view_under`] does.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoRevisions`] when nothing was recorded yet.
    pub fn current_view_under(&self, policy: ReviewPolicy) -> Result<RevisionView<'_>, Error> {
        self.view_under(self.current().ok_or(Error::NoRevisions)?, policy)
    }

    pub(crate) fn revision(&self, number: RevisionNumber) -> Option<&RevisionData> {
        self.revisions.get(number.index()).map(AsRef::as_ref)
    }

    pub(crate) fn notes(&self) -> &[NoteEvent] {
        &self.notes
    }

    pub(crate) fn walkthroughs(&self) -> &[WalkthroughEvent] {
        &self.walkthroughs
    }

    /// Returns the reviewed text a partial approval left on unit `unit`, when that is the
    /// unit's latest review action.
    pub(crate) fn approved_text(&self, unit: UnitId) -> Option<&str> {
        match self.revision(unit.revision())?.actions.get(&unit.index())? {
            Action::Partial(text) => Some(text),
            Action::Mark(_) => None,
        }
    }

    /// Returns the revision whose correspondence leads to `number`.
    pub(crate) fn predecessor(&self, number: RevisionNumber) -> Option<RevisionNumber> {
        Some(self.revision(number)?.predecessor.as_ref()?.number)
    }

    /// Returns the successive revisions after `from` through `to` on their chain, if any.
    pub(crate) fn path(
        &self,
        from: RevisionNumber,
        to: RevisionNumber,
    ) -> Option<Vec<RevisionNumber>> {
        let mut path = Vec::new();
        for number in std::iter::successors(Some(to), |&number| self.predecessor(number)) {
            if number == from {
                path.reverse();
                return Some(path);
            }
            if number < from {
                break;
            }
            path.push(number);
        }
        None
    }

    /// Returns the predecessor links of a unit.
    pub(crate) fn predecessors(&self, unit: UnitId) -> &[Link] {
        self.revision(unit.revision())
            .and_then(|revision| revision.predecessor.as_ref())
            .and_then(|previous| previous.links.predecessors.get(unit.index().get()))
            .map_or(&[], Vec::as_slice)
    }

    /// Returns the successor links of a unit into `next` on its chain.
    pub(crate) fn successors(&self, unit: UnitId, next: RevisionNumber) -> &[Link] {
        self.revision(next)
            .and_then(|revision| revision.predecessor.as_ref())
            .filter(|previous| previous.number == unit.revision())
            .and_then(|previous| previous.links.successors.get(unit.index().get()))
            .map_or(&[], Vec::as_slice)
    }

    /// Returns the analysis of a revision of `base` against `head`, if the history has one.
    pub(crate) fn analysis_of(&self, base: &ObjectId, head: &ObjectId) -> Option<&Arc<Analysis>> {
        self.revisions
            .iter()
            .filter_map(|revision| revision.analysis.sealed())
            .find(|analysis| &analysis.base == base && &analysis.head == head)
    }

    pub(crate) fn prepared_of(
        &self,
        base: &ObjectId,
        head: &ObjectId,
    ) -> Option<&Arc<AnalysisDraft>> {
        self.revisions.iter().find_map(|revision| {
            let draft = revision.analysis.draft()?;
            let diff = draft.diff();
            (diff.base == base && diff.head == head).then_some(draft)
        })
    }

    /// The exact pending diff of a revision, if it is awaiting move and copy analysis.
    #[must_use]
    pub fn draft(&self, number: RevisionNumber) -> Option<&Arc<AnalysisDraft>> {
        self.revision(number)?.analysis.draft()
    }

    pub(crate) fn has_drafts(&self) -> bool {
        self.revisions
            .iter()
            .any(|revision| revision.analysis.draft().is_some())
    }

    /// Materializes a synchronous read result without updating the display history.
    pub(crate) fn completed(
        &self,
        mut complete: impl FnMut(&AnalysisDraft, bool) -> Result<Arc<Analysis>, Error>,
    ) -> Result<Self, Error> {
        let revisions = self
            .revisions
            .iter()
            .map(|revision| {
                let Some(draft) = revision.analysis.draft() else {
                    return Ok(Arc::clone(revision));
                };
                let analysis = complete(draft, self.is_provisional(revision.record.number))?;
                Ok(Arc::new(RevisionData {
                    analysis: RevisionAnalysis::Complete(analysis),
                    ..RevisionData::clone(revision)
                }))
            })
            .collect::<Result<_, Error>>()?;
        Ok(Self {
            revisions,
            ..self.clone()
        })
    }

    /// Returns the links between the two analyses if the history links them.
    pub(crate) fn links_between(
        &self,
        older: &RevisionAnalysis,
        newer: &RevisionAnalysis,
    ) -> Option<&Arc<Links>> {
        self.revisions
            .iter()
            .filter(|after| after.analysis.same_diff(newer))
            .find_map(|after| {
                let previous = after.predecessor.as_ref()?;
                let before = self.revision(previous.number)?;
                before.analysis.same_diff(older).then_some(&previous.links)
            })
    }
}

#[cfg(test)]
impl History {
    /// Returns the numbers of the revisions whose data this history shares with `other`,
    /// rather than deriving its own.
    pub(crate) fn shared_revisions(&self, other: &Self) -> Vec<usize> {
        shared(&self.revisions, &other.revisions)
            .map(|index| index + 1)
            .collect()
    }

    /// Returns the numbers of the revisions whose predecessor links this history shares with
    /// `other`.
    pub(crate) fn shared_links(&self, other: &Self) -> Vec<usize> {
        self.revisions
            .iter()
            .zip(&other.revisions)
            .filter_map(|(ours, theirs)| {
                let ours_links = &ours.predecessor.as_ref()?.links;
                let theirs_links = &theirs.predecessor.as_ref()?.links;
                Arc::ptr_eq(ours_links, theirs_links).then_some(ours.record.number.index() + 1)
            })
            .collect()
    }

    /// Whether this history holds the very notes, walkthroughs and warnings `other` holds,
    /// rather than copies of them.
    pub(crate) fn shares_text(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.notes, &other.notes)
            && Arc::ptr_eq(&self.walkthroughs, &other.walkthroughs)
            && Arc::ptr_eq(&self.warnings, &other.warnings)
    }
}

/// The indices at which `mine` and `theirs` hold the same allocation.
#[cfg(test)]
fn shared<'a, T>(mine: &'a [Arc<T>], theirs: &'a [Arc<T>]) -> impl Iterator<Item = usize> + 'a {
    mine.iter()
        .zip(theirs)
        .enumerate()
        .filter(|(_, (mine, theirs))| Arc::ptr_eq(mine, theirs))
        .map(|(index, _)| index)
}

/// What a reviewer did to a unit.
#[derive(Debug, Clone, PartialEq)]
enum Action {
    /// Marked it as a whole.
    Mark(MarkVerdict),
    /// Approved one of its changes since it was reviewed, leaving this reviewed text.
    Partial(String),
}

/// The file of unit `unit` of `diff`.
fn file_of(diff: Diff<'_>, unit: UnitIndex) -> Option<&FileChange> {
    diff.file_of(diff.unit(unit)?)
}

/// Derives one unit's state from its own latest review action and its predecessors' states.
///
/// A change since a whole mark that only unchanged, piece and reformatted links follow, one of
/// them reformatted at least, is `reformatted` here; whether it is only formatting since the
/// mark takes a proof between the two revisions.
fn state_of(
    unit: UnitId,
    direct: Option<&Action>,
    predecessors: &[Link],
    previous: &[UnitState],
) -> UnitState {
    let verdict = match direct {
        Some(Action::Mark(MarkVerdict::Unseen)) => return UnitState::Unseen { marked: unit },
        Some(Action::Mark(MarkVerdict::Seen)) => Some(Verdict::Seen),
        Some(Action::Mark(MarkVerdict::Accepted)) => Some(Verdict::Accepted),
        Some(Action::Mark(MarkVerdict::Flagged)) => Some(Verdict::Flagged),
        // Part of the unit is approved, so it stays open, with the approved text to compare
        // the rest with.
        Some(Action::Partial(_)) => {
            return UnitState::ChangedSinceReviewed {
                verdict: Verdict::Accepted,
                reviewed: unit,
                reformatted: Proof::Unproven,
            };
        }
        None => None,
    };
    if let Some(verdict) = verdict {
        return UnitState::Reviewed {
            verdict,
            marked: unit,
            inherited: false,
        };
    }
    let state = |link: &Link| {
        previous
            .get(link.older.get())
            .copied()
            .unwrap_or(UnitState::New)
    };
    match predecessors {
        [] => UnitState::New,
        [link] if matches!(link.kind, LinkKind::Unchanged | LinkKind::Piece) => match state(link) {
            UnitState::Reviewed {
                verdict, marked, ..
            } => UnitState::Reviewed {
                verdict,
                marked,
                inherited: true,
            },
            other => other,
        },
        [link] if link.kind == LinkKind::Reformatted => match state(link) {
            UnitState::Reviewed {
                verdict, marked, ..
            } => UnitState::ChangedSinceReviewed {
                verdict,
                reviewed: marked,
                // The most the chain admits; the proof against the mark settles it.
                reformatted: Proof::Formatting,
            },
            other => other,
        },
        links => {
            // A changed, untrusted or ambiguous link never carries a mark; the newest review
            // on any chain only provides the interdiff.
            let states: Vec<UnitState> = links.iter().map(state).collect();
            if let Some(unseen) = states
                .iter()
                .find(|state| matches!(state, UnitState::Unseen { .. }))
            {
                return *unseen;
            }
            states
                .iter()
                .filter_map(|state| match *state {
                    UnitState::Reviewed {
                        verdict, marked, ..
                    } => Some((marked, verdict)),
                    UnitState::ChangedSinceReviewed {
                        verdict, reviewed, ..
                    } => Some((reviewed, verdict)),
                    UnitState::New | UnitState::Unseen { .. } => None,
                })
                .max_by_key(|(reviewed, _)| *reviewed)
                .map_or(UnitState::New, |(reviewed, verdict)| {
                    UnitState::ChangedSinceReviewed {
                        verdict,
                        reviewed,
                        reformatted: Proof::Unproven,
                    }
                })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use color_eyre::eyre;

    use super::*;
    use crate::analysis::{ANALYSIS_FORMAT, Alignment};

    /// The revision numbered `number`, of a head of its own.
    fn revision(number: u32) -> eyre::Result<Event> {
        Ok(Event::Revision(RevisionEvent {
            number: RevisionNumber::new(number).ok_or_else(|| eyre::eyre!("revision 0"))?,
            base: ObjectId::parse(&"0".repeat(40))?,
            head: ObjectId::parse(&format!("{number:040}"))?,
            target: None,
            merge_bases: Vec::new(),
            recorded_at: 0,
            branch: None,
            head_commit: None,
            pull_request: None,
        }))
    }

    /// A request for the links into a revision.
    #[derive(Debug, PartialEq)]
    struct Linked {
        into: u32,
        older: ObjectId,
        newer: ObjectId,
    }

    /// Each revision added gets the analysis of its own record, and links only from the
    /// revision right before it, also when its records come in another input than that one's.
    #[test]
    fn each_revision_gets_its_own_analysis_and_links_from_the_one_before() -> eyre::Result<()> {
        let linked = RefCell::new(Vec::new());
        let mut analysis = |revision: &RevisionEvent| {
            Ok(RevisionAnalysis::Complete(Arc::new(Analysis {
                format: ANALYSIS_FORMAT,
                base: revision.base.clone(),
                head: revision.head.clone(),
                alignment: Alignment::Code,
                files: Vec::new(),
                units: Vec::new(),
                moves: Vec::new(),
                copies: Vec::new(),
                digest: String::new(),
            })))
        };
        let links =
            |revision: &RevisionEvent, older: &RevisionAnalysis, newer: &RevisionAnalysis| {
                linked.borrow_mut().push(Linked {
                    into: revision.number.get(),
                    older: older.diff().head.clone(),
                    newer: newer.diff().head.clone(),
                });
                Ok(Arc::new(Links::default()))
            };
        let mut extend = |history: &History, events| {
            history.extended(HistoryInput {
                events,
                prefix: Prefix::empty(),
                provisional: false,
                analysis: &mut analysis,
                links: &links,
                reformatted: &|_, units| Ok(vec![Proof::Unproven; units.len()]),
            })
        };
        let history = extend(
            &History::empty(HistoryOrder::Recorded),
            vec![revision(1)?, revision(2)?],
        )?;
        let history = extend(&history, vec![revision(3)?])?;

        for record in history.revisions() {
            assert_eq!(history.view(record.number)?.diff().head, &record.head);
        }
        let head = |number: u32| ObjectId::parse(&format!("{number:040}"));
        assert_eq!(
            linked.into_inner(),
            [
                Linked {
                    into: 2,
                    older: head(1)?,
                    newer: head(2)?,
                },
                Linked {
                    into: 3,
                    older: head(2)?,
                    newer: head(3)?,
                },
            ]
        );
        Ok(())
    }
}
