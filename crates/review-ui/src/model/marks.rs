//! Approving, flagging and resetting, the queue of saves waiting for the engine, and moving to
//! a new revision.
//!
//! A mark resolves its units when the reviewer acts, or leaves finding them in what showed to
//! the engine, as approving what the commits hold does, and keeps the revision they were shown
//! in; the engine refuses it if that revision is no longer current.
//! Marks and decisions on trust are saved one at a time in the order made, and every
//! completion, success or failure, starts the next save, so none is ever left waiting; a mark's
//! completion also derives the view again from the current state.

use std::collections::HashMap;
use std::sync::Arc;

use review_core::{History, MarkVerdict, Recorded, ReviewInfo, ReviewTarget, ShownRun, UnitId};

use super::effects::{Because, Outcome, Subject};
use super::pool::Lane;
use super::selected::ApprovalAdvance;
use super::trust::Decision;
use super::{Effect, Mode, Model, Quitting, Replaced, SyncStep, live, overview, plural};
use crate::rows;
use crate::state::{self, Mark, MarkJob};

/// The refusal of a mark on a revision older than the newest; the notice beside it names the
/// newer revision and the key that switches to it.
const NEWER_FIRST: &str = "Not marked: newer revision (R)";

/// The refusal of a mark on a diff that does not show yet.
const LOADING: &str = "Not marked: still loading";

/// The refusal of a mark on the tree cursor's node while another's diff shows.
const NOT_SHOWN: &str = "Not marked: its diff is not shown";

/// What Space says when it first shows the change it is on, which was folded or shows only in
/// the diff, instead of approving what the reviewer had not seen.
const SHOWN_FIRST: &str = "Not marked yet: press again";

/// Said where every hunk still to review is folded, which no key that goes to one finds.
pub(super) const FOLDED_LEFT: &str = "Folded hunks left to review";

/// What the save queue holds.
pub(crate) enum Save {
    /// A mark.
    Mark(MarkJob),
    /// A decision on trust.
    Trust(Decision),
    /// The capture that the ID of a unit names, to copy the ID once it is recorded.
    Copy(UnitCopy),
}

/// A unit ID to copy once the capture it names is recorded.
pub(crate) struct UnitCopy {
    /// The unit.
    pub(super) unit: UnitId,
    /// The capture it is of.
    pub(super) snapshot: state::Snapshot,
    /// Which copy it is, by [`Model::copies`].
    pub(super) copy: u64,
}

/// A [`UnitCopy`] whose capture was recorded, or why it could not be.
pub(super) struct UnitCopied {
    pub(super) copy: UnitCopy,
    pub(super) recorded: Result<(), review_core::Error>,
}

/// An approval saving now, as much of it as the window needs, without the batch the save job
/// holds.
pub(super) enum Marking {
    /// The approval of one change, which shows approved until saved.
    Run(ShownRun),
    /// The approval of what the checkout's commits hold.
    Committed,
}

impl Model {
    /// The units the current mode's review keys act on, resolved from
    /// what the screen shows, or why nothing there can be marked. Every mark goes through
    /// here, so a key never acts on something other than what the reviewer sees: the tree's
    /// file must be the file whose diff shows, the diff's rows must be that file's, or in a
    /// folder's diff the selected hunk's file one the tree shows of the folder, and the
    /// buffer must be that file's.
    /// Only a verified review has units to mark: the pending view has none.
    pub(super) fn review_target(&self) -> Result<Vec<UnitId>, String> {
        use super::selected::InstalledTarget;

        let nothing = || "Nothing here to review".to_owned();
        if self.view().is_none() {
            return Err(self
                .checking
                .as_ref()
                .map_or_else(nothing, super::pending::Pending::refusal));
        }
        let installed = self.installed_view();
        if self.mode == Mode::Tree {
            return self.tree_review_target(installed, self.selected.as_deref());
        }
        let Some(installed) = installed.filter(|view| view.target.matches_selection(self)) else {
            if self.selected_layout.has_active()
                && (self.folder.is_some() || self.diff_file().is_some())
            {
                return Err(LOADING.to_owned());
            }
            return Err(nothing());
        };
        if self.mode == Mode::Buffer {
            let hunk = self.buffer_hunk().ok_or_else(nothing)?;
            return Ok(vec![self.rows.hunks.get(hunk).ok_or_else(nothing)?.unit]);
        }
        if self.shows_data() {
            return self.data_marks();
        }
        if let InstalledTarget::Folder(folder) = &installed.target
            && folder.only_file().is_none()
        {
            let file = self.hunk_section().ok_or_else(nothing)?;
            if !folder.files.contains(&file.path) {
                return Err(nothing());
            }
        }
        let units = self.hunk_units();
        if units.is_empty() {
            return Err(nothing());
        }
        Ok(units)
    }

    /// Resolves the tree cursor's review target strictly from `installed`, never from a blank or
    /// still-loading preview.
    fn tree_review_target(
        &self,
        installed: Option<&super::selected::InstalledView>,
        selected: Option<&str>,
    ) -> Result<Vec<UnitId>, String> {
        use super::selected::InstalledTarget;

        let nothing = || "Nothing here to review".to_owned();
        let index = self.tree_index().ok_or_else(nothing)?;
        let node = self.tree.get(index).ok_or_else(nothing)?;
        if node.kind == review_core::tree::NodeKind::Directory {
            // A filtered folder shows only some of its files; marking it would mark the hidden
            // ones.
            if self.needs_review {
                return Err("Not marked: approved files are hidden (O)".to_owned());
            }
            if self.filter_query().is_some() {
                return Err("Not marked: the filter hides files (Esc)".to_owned());
            }
            // A folder acts only on what the installed folder view actually shows.
            let files = state::folder_files(&self.tree, index);
            if let Some(view) = installed
                && let InstalledTarget::Folder(folder) = &view.target
                && folder.path == node.path
                && folder.files.iter().eq(files.iter())
            {
                if self.shows_data() {
                    return self.data_marks();
                }
                return Ok(view.units.clone());
            }
            if self.folder.as_ref().is_some_and(|folder| {
                folder.path == node.path && folder.files.iter().eq(files.iter())
            }) {
                return Err(LOADING.to_owned());
            }
            return Err(NOT_SHOWN.to_owned());
        }
        if let Some(view) = installed
            && self.folder.is_none()
            && selected == Some(node.path.as_str())
            && let InstalledTarget::File(path) = &view.target
            && path == &node.path
        {
            if self.shows_data() {
                return self.data_marks();
            }
            return Ok(view.units.clone());
        }
        if self.folder.is_none()
            && selected == Some(node.path.as_str())
            && self.selected_layout.has_active()
        {
            return Err(LOADING.to_owned());
        }
        Err(NOT_SHOWN.to_owned())
    }

    /// The units a review key acts on in a data view, those it shows whole, or why there are
    /// none: a folded summary hides where its moves went, so nothing is marked until each is
    /// expanded.
    fn data_marks(&self) -> Result<Vec<UnitId>, String> {
        let data = self
            .rows
            .data
            .as_ref()
            .ok_or_else(|| "Nothing here to review".to_owned())?;
        if data.folded > 0 {
            return Err("Not marked: moves are folded (Enter)".to_owned());
        }
        if data.whole.is_empty() {
            return Err("Not marked: only the text shows it whole (Enter)".to_owned());
        }
        Ok(data.whole.clone())
    }

    pub(super) fn review(&mut self, toward: MarkVerdict) {
        if self.quitting.waits() {
            self.refuse("Not marked: quitting");
            return;
        }
        let frame = self.presented_frame.clone();
        let aim = frame.as_ref().and_then(|frame| frame.aim());
        if let Some(why) = self.held_refusal(aim) {
            self.refuse(why);
            return;
        }
        if let Some(why) = self.refusal() {
            self.revealed();
            self.refuse(why);
            return;
        }
        let Some(frame) = frame else {
            self.refuse("Nothing here to review");
            return;
        };
        let target = match &frame.review {
            Ok(target) => target,
            Err(refusal) => {
                self.revealed();
                if let Some(hunk) = &refusal.reveal
                    && self.shown == frame.shown
                    && self.mode == Mode::Diff
                    && self.rows.hunk_like(hunk).is_some()
                {
                    self.go_to(super::cursor::On::Hunk(hunk.clone()));
                    self.reveal_hunk();
                }
                if refusal.text {
                    self.refused_to_text(&frame);
                }
                self.refuse(&refusal.message);
                return;
            }
        };
        let Some(snapshot) = frame.snapshot.clone() else {
            return;
        };
        let still_selected = frame.mode == self.mode
            && frame.accepts_diff(self)
            && frame.hunk() == self.frame_hunk();
        if toward == MarkVerdict::Accepted {
            match &target.accept {
                super::presented::Accept::Show(hunk) => {
                    // No repeat of the key acts on what the press shows.
                    self.revealed();
                    if frame.accepts_buffer(self) && frame.accepts_diff(self) {
                        self.show_in_diff(hunk);
                    } else if frame.mode == Mode::Diff && frame.shown == self.shown {
                        self.unfold_changes(hunk.unit);
                    }
                    return;
                }
                super::presented::Accept::Run(change) => {
                    self.approve_change(snapshot, change.clone(), frame.mode, still_selected);
                    return;
                }
                super::presented::Accept::Units => {}
            }
        }
        let units = target.units.clone();
        let verdict = match toward {
            MarkVerdict::Accepted => target.approve,
            MarkVerdict::Flagged => target.flag,
            _ => toward,
        };
        let advance = (still_selected
            && frame.mode == Mode::Diff
            && verdict == MarkVerdict::Accepted
            && !target.data)
            .then(|| ApprovalAdvance {
                approved: units.clone(),
                after: self.hunks_after(),
            });
        if !self.queue_mark(snapshot, units, verdict) {
            return;
        }
        if let Some(advance) = advance {
            if self.selected_layout.has_active() {
                self.pending_nav
                    .set_destination(Some(super::selected::Destination::Advance(advance)));
            } else {
                self.after_approval(&advance.after);
            }
        }
        if target.text_only > 0 {
            self.notice(format!(
                "{} left in the text view",
                plural(target.text_only, "hunk")
            ));
        }
    }

    /// The hunk selected in the view being drawn.
    pub(super) fn frame_hunk(&self) -> Option<&rows::Hunk> {
        let hunk = match self.mode {
            Mode::Diff => self.hunk(),
            Mode::Buffer => self.buffer_hunk(),
            Mode::Tree => None,
        }?;
        self.rows.hunks.get(hunk)
    }

    /// Space on a unit the reviewer folded whose changes since review show as hunks of their
    /// own: unfolds it and selects its first change, so Space never approves changes it hides.
    fn unfold_changes(&mut self, unit: UnitId) {
        self.open_unit(unit);
        self.pending_nav
            .set_destination(Some(super::selected::Destination::Unit {
                unit,
                line: None,
            }));
        self.rebuild();
        self.refuse(SHOWN_FIRST);
    }

    /// Space in the buffer on a hunk with lines the buffer does not show: leaves it for the
    /// diff at the hunk, its code showing, where the next press approves it.
    fn show_in_diff(&mut self, hunk: &rows::Hunk) {
        self.enter_mode(Mode::Diff);
        self.go_to(super::cursor::On::Hunk(hunk.clone()));
        // The rows may show the hunk folded or as a generated file's rule, so none shows until
        // its code is laid out.
        self.clear_selected_rows();
        self.show_code(
            hunk.unit,
            super::selected::Destination::AtOnce(hunk.clone()),
        );
        self.refuse(SHOWN_FIRST);
    }

    /// Queues the approval of `change` as the shown revision has it.
    ///
    /// The change shows approved at once, and the diff moves on to the next change that needs
    /// the reviewer, as after approving a hunk; the unit's other changes stay open, so it
    /// never looks approved as a whole. Once saved, the rows show what is left. A press on a
    /// change already on its way waits for it rather than asking again.
    fn approve_change(
        &mut self,
        snapshot: state::Snapshot,
        change: ShownRun,
        mode: Mode,
        still_selected: bool,
    ) {
        if snapshot.newer().is_some() {
            self.refuse(NEWER_FIRST);
            return;
        }
        // True once the approval saved too, as the answer may still stand then.
        if self.approving_change(&change) {
            self.refuse("Already approved");
            return;
        }
        if self.quitting == Quitting::Stopped {
            self.quitting = Quitting::No;
        }
        self.saves.push_back(Save::Mark(MarkJob {
            mark: Mark::Run(change),
            revision: snapshot.revision,
            history: snapshot.history,
        }));
        self.next_save();
        if mode == Mode::Diff && still_selected {
            let after = self.hunks_after();
            self.after_approval(&after);
        }
    }

    /// `gA`: queues the approval of every unit of the capture on screen that the checkout's
    /// commits hold and the working tree leaves as committed, as the engine finds them
    /// ([`review_core::Review::approve_committed`]); once saved, the status line says how many.
    ///
    /// It names the capture the last frame showed and what that capture was taken of, so one
    /// that landed since changes nothing; the two keys are its confirmation.
    pub(super) fn approve_committed(&mut self) {
        if self.quitting.waits() {
            self.refuse("Not marked: quitting");
            return;
        }
        // The batch acts on every file at once, so it takes a fresh press each time: no repeat
        // of its key acts, whatever it shows. It reads the held flag alone, since resolving
        // what the selection marks can scan a large folder.
        if self.input.is_some_and(|input| input.held) {
            self.refuse("Not marked: key held down");
            return;
        }
        if let Some(why) = self.refusal() {
            self.refuse(why);
            return;
        }
        let Some(frame) = self.presented_frame.clone() else {
            self.refuse("Nothing here to review");
            return;
        };
        let mark = match &frame.committed {
            Ok(mark) => mark.clone(),
            Err(why) => {
                self.refuse(why);
                return;
            }
        };
        let Some(snapshot) = frame.snapshot.clone() else {
            return;
        };
        if snapshot.newer().is_some() {
            self.refuse(NEWER_FIRST);
            return;
        }
        if self.quitting == Quitting::Stopped {
            self.quitting = Quitting::No;
        }
        self.saves.push_back(Save::Mark(MarkJob {
            mark,
            revision: snapshot.revision,
            history: snapshot.history,
        }));
        self.next_save();
    }

    pub(super) fn frame_committed(&self) -> Result<Mark, String> {
        if self.overlay.is_some() {
            return Err("Nothing here to review".to_owned());
        }
        if let Some(why) = self.data_refusal().or_else(|| self.committed_refusal()) {
            return Err(why);
        }
        if self.snapshot.is_none() {
            return Err(self.checking.as_ref().map_or_else(
                || "Nothing here to review".to_owned(),
                super::pending::Pending::refusal,
            ));
        }
        if !self
            .meta
            .as_ref()
            .is_some_and(|meta| matches!(meta.target, ReviewTarget::Checkout { .. }))
        {
            return Err("Not marked: only a checkout's review knows its commits".to_owned());
        }
        let Some(live) = &self.live else {
            return Err("Nothing here to review".to_owned());
        };
        let Some(subject) = live.subject() else {
            return Err("Not marked: the checkout is still being read".to_owned());
        };
        Ok(Mark::Committed {
            subject: Box::new(subject.clone()),
            filtered: Arc::clone(&live.filtered),
        })
    }

    /// Whether the approval of `change` is saving or waiting to.
    pub(super) fn approving_change(&self, change: &ShownRun) -> bool {
        self.approving_runs().any(|run| run == change)
    }

    /// The changes whose approvals are saving or waiting to.
    pub(super) fn approving_runs(&self) -> impl Iterator<Item = &ShownRun> {
        let saving = match &self.marking {
            Some(Marking::Run(run)) => Some(run),
            Some(Marking::Committed) | None => None,
        };
        saving.into_iter().chain(
            self.queued_marks()
                .filter(|job| self.shows_mark_snapshot(job))
                .filter_map(|job| match &job.mark {
                    Mark::Run(run) => Some(run),
                    Mark::Units { .. } | Mark::Committed { .. } => None,
                }),
        )
    }

    /// Whether the approval of what the commits hold is saving or waiting to.
    pub(super) fn approving_committed(&self) -> bool {
        matches!(self.marking, Some(Marking::Committed))
            || self
                .queued_marks()
                .any(|job| matches!(job.mark, Mark::Committed { .. }))
    }

    /// The marks waiting in the save queue.
    pub(super) fn queued_marks(&self) -> impl Iterator<Item = &MarkJob> {
        self.saves.iter().filter_map(|save| match save {
            Save::Mark(job) => Some(job),
            Save::Trust(_) | Save::Copy(_) => None,
        })
    }

    /// How many saves are queued or saving, a revocation whose record joins them once it took
    /// effect included, as the QA mode's state reports them.
    #[must_use]
    pub(crate) fn saves_waiting(&self) -> usize {
        self.saves.len() + usize::from(self.saving) + usize::from(self.revoking)
    }

    /// The hunks after the selected one, coming around to it, as their units and the lines
    /// of their changes.
    /// An approval uses these to advance after the rows lay out again.
    fn hunks_after(&self) -> Vec<(UnitId, Option<usize>)> {
        let hunks = &self.rows.hunks;
        let next = self.hunk().map_or(0, |hunk| hunk + 1).min(hunks.len());
        let (before, after) = hunks.split_at(next);
        after
            .iter()
            .chain(before)
            .map(|hunk| (hunk.unit, hunk.at()))
            .collect()
    }

    /// After approving a hunk, selects the next hunk that needs the reviewer, from the first
    /// hunk of `after`, the hunks that came after it, still there, as lazygit moves on after
    /// staging a hunk, coming around from the start of the file, or of the folder in a
    /// folder's diff; or, when it has nothing left to review, keeps the hunk. It never leaves the diff by itself, so a held Space never approves code of a file
    /// the reviewer has not seen.
    pub(super) fn after_approval(&mut self, after: &[(UnitId, Option<usize>)]) {
        // Each unit's hunks, found as [`rows::Layout::hunk_of`] finds them, in one pass.
        let mut own: HashMap<UnitId, Vec<(Option<usize>, usize)>> = HashMap::new();
        for (index, hunk) in self.rows.hunks.iter().enumerate() {
            own.entry(hunk.unit).or_default().push((hunk.at(), index));
        }
        let found = |&(unit, at): &(UnitId, Option<usize>)| {
            let hunks = own.get(&unit)?;
            let hunk = match at {
                Some(line) => hunks
                    .iter()
                    .find(|(start, _)| start.is_some_and(|start| start >= line))
                    .or(hunks.last()),
                None => hunks.first(),
            };
            hunk.map(|&(_, index)| index)
        };
        let count = self.rows.hunks.len();
        let next = after.iter().find_map(found).and_then(|start| {
            (0..count)
                .map(|step| (start + step) % count)
                .find(|&hunk| self.hunk_open(hunk))
        });
        if let Some(next) = next {
            self.select_hunk(next);
            return;
        }
        // The approved hunk may have folded under the view; it stays in sight.
        self.reveal_hunk();
        if self.folded_open_file().is_some() {
            self.stands(FOLDED_LEFT);
        }
    }

    /// Queues `verdict` for exactly `units` of the shown revision and shows it at once; returns
    /// whether it was queued. Marking waits while a newer revision is available, because the
    /// engine records marks only against the current one.
    fn queue_mark(
        &mut self,
        snapshot: state::Snapshot,
        units: Vec<UnitId>,
        verdict: MarkVerdict,
    ) -> bool {
        if units.is_empty() {
            self.refuse("Nothing here to review");
            return false;
        }
        if snapshot.newer().is_some() {
            self.refuse(NEWER_FIRST);
            return false;
        }
        let job = MarkJob {
            mark: Mark::Units { units, verdict },
            revision: snapshot.revision,
            history: snapshot.history,
        };
        let shows = self.shows_mark_snapshot(&job);
        if shows && let Mark::Units { units, .. } = &job.mark {
            if units
                .iter()
                .all(|unit| self.pending.get(unit) == Some(&verdict))
            {
                self.refuse("Already marked");
                return false;
            }
            if verdict != MarkVerdict::Accepted {
                self.pending_nav.supersede_approval(units);
            }
            for &unit in units {
                self.pending.insert(unit, verdict);
            }
        }
        // A new mark is the reviewer reviewing again, so the next quit is an ordinary one.
        if self.quitting == Quitting::Stopped {
            self.quitting = Quitting::No;
        }
        let revision = job.revision;
        self.saves.push_back(Save::Mark(job));
        if !shows {
            self.notice(format!("Marked in revision {revision}"));
            self.next_save();
            return true;
        }
        self.refresh_tree();
        self.rebuild();
        self.next_save();
        true
    }

    fn shows_mark_snapshot(&self, job: &MarkJob) -> bool {
        self.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.revision == job.revision
                && snapshot.history.same_revision(&job.history, job.revision)
        })
    }

    /// Saves the next queued mark or decision on trust in the background, unless one is being
    /// saved.
    pub(super) fn next_save(&mut self) {
        if self.saving || self.engine.is_none() {
            return;
        }
        let Some(save) = self.saves.pop_front() else {
            return;
        };
        self.saving = true;
        match save {
            Save::Mark(job) => {
                self.marking = match &job.mark {
                    Mark::Run(run) if self.shows_mark_snapshot(&job) => {
                        Some(Marking::Run(run.clone()))
                    }
                    Mark::Units { .. } | Mark::Run(_) => None,
                    Mark::Committed { .. } => Some(Marking::Committed),
                };
                self.spawn_with(Lane::Own, Subject::Always(Because::Save), move |parts| {
                    let saved = job.save(&parts.review);
                    let history = parts.review.history_for_display(&|_| {});
                    Outcome::Marked(Marked {
                        job,
                        saved,
                        history,
                    })
                });
            }
            Save::Trust(decision) => self.save_decision(decision),
            Save::Copy(copy) => {
                self.spawn_with(Lane::Own, Subject::Always(Because::Save), move |parts| {
                    let view = copy.snapshot.history.view(copy.snapshot.revision);
                    let recorded = view.and_then(|view| parts.review.record_shown(&view));
                    Outcome::Copied(UnitCopied { copy, recorded })
                });
            }
        }
    }

    /// Takes in a saved (or refused) mark and starts the next save.
    pub(super) fn marked(&mut self, marked: Marked) {
        self.saved(marked);
        self.next_save();
    }

    /// Takes in a saved (or refused) mark: the new history, the remaining pending verdicts,
    /// and the view derived again from the current selection.
    fn saved(&mut self, marked: Marked) {
        self.marking = None;
        if let Some(replaced) = marked.replaced() {
            if let Err(err) = &marked.saved {
                let what = what(&marked.job.mark);
                self.effect(Effect::Log(format!("could not record {what}: {err:#}")));
            }
            self.stop(replaced, marked.saved.is_err());
            return;
        }
        let Marked {
            job,
            saved,
            history,
        } = marked;
        // Pending verdicts are exactly those of the marks still queued.
        self.pending.clear();
        for save in &self.saves {
            if let Save::Mark(job) = save
                && self.shows_mark_snapshot(job)
                && let Mark::Units { units, verdict } = &job.mark
            {
                for &unit in units {
                    self.pending.insert(unit, *verdict);
                }
            }
        }
        let mut failures = Vec::new();
        let mut committed = None;
        let unsaved = match (saved, &job.mark) {
            (Ok(count), _) => {
                committed = count;
                false
            }
            // The rows are read again below, so the reviewer sees what the change is now; the
            // message says where it is, since Space has moved on from it.
            (Err(err @ review_core::Error::ChangedSinceShown { .. }), Mark::Run(run)) => {
                self.effect(Effect::Log(format!("did not approve a change: {err:#}")));
                let path = self
                    .view()
                    .and_then(|view| Some(view.file(run.unit).ok()?.display_path().to_owned()))
                    .unwrap_or_else(|| run.unit.to_string());
                failures.push(format!(
                    "Not marked: {path}:{} changed since it showed",
                    run.new.start + 1
                ));
                true
            }
            (Err(err), mark) => {
                let what = what(mark);
                // The log keeps it for when the app quits before anyone reads the status line.
                self.effect(Effect::Log(format!("could not record {what}: {err:#}")));
                failures.push(format!("Not saved: {what}: {err}"));
                true
            }
        };
        match history {
            Ok(history) => self.take_history(history),
            Err(err) => failures.push(format!("Review not reread: {err}")),
        }
        match committed {
            Some(0) => {
                self.refuse("Nothing committed left to approve");
            }
            Some(count) => {
                self.notice(format!("{} approved", plural(count, "unit")));
            }
            None => {}
        }
        // Failures go last, so a newer revision's notice never hides them.
        if unsaved && let Some(hint) = self.stop_quitting() {
            failures.push(hint.to_owned());
        }
        if !failures.is_empty() {
            self.fail(failures.join(". "));
        }
        self.refresh_tree();
        self.rebuild_in_place();
    }

    /// Installs a freshly read history that has the revision on screen.
    /// Announces a newer revision or, for a live review, captures and shows it with the
    /// reviewer's place kept.
    ///
    ///
    /// A history read before the one installed knows less, such as a mark saved since, and one
    /// without the snapshot on screen would change what its rows mean, so neither is installed.
    pub(super) fn take_history(&mut self, history: History) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        if history.version() < self.version {
            return;
        }
        let shown = snapshot.history.same_revision(&history, snapshot.revision);
        if !shown {
            if self.following() {
                self.capture(false);
            }
            return;
        }
        self.version = history.version();
        let Some(snapshot) = &mut self.snapshot else {
            return;
        };
        snapshot.history = Arc::new(history);
        self.revisions = overview::summarize(&snapshot.history, snapshot.policy);
        let newer = snapshot.newer();
        match newer {
            Some(_) if self.following() => self.capture(false),
            Some(_) => {
                // What shows is older than the code on disk now, which no lookup runs on, so
                // the language servers stop as trust is read again.
                if self.has_checkout() {
                    self.next_epoch();
                    self.read_trust();
                }
            }
            None => {}
        }
    }

    /// `R`: switches to a newer revision when there is one, otherwise fetches and records the
    /// target's latest state in the background; nothing before the review is verified, since
    /// a review of the checkout records its capture only once it follows the working tree.
    pub(super) fn refresh(&mut self, frame: &super::PresentedFrame) {
        if frame.shown != self.shown {
            return;
        }
        let retrying = self.retry_moves();
        if let Some(checking) = &self.checking {
            if !retrying {
                self.notice(checking.refusal());
            }
            return;
        }
        // A live review shows the newest snapshot as it captures it, keeping the place, and
        // records nothing until something is marked.
        if frame.following {
            self.recapture();
            return;
        }
        if let Some(shown) = &frame.snapshot
            && let Some(newer) = shown.newer()
        {
            if self
                .snapshot
                .as_ref()
                .is_some_and(|current| current.history.same_revision(&shown.history, newer))
            {
                self.switch_revision(newer);
            }
            return;
        }
        self.fetch_review();
    }

    pub(super) fn fetch_review(&mut self) {
        if self.sync.step().is_some() || self.engine.is_none() {
            return;
        }
        if self.saving || !self.saves.is_empty() {
            self.notice("Still saving marks");
            return;
        }
        self.sync.failed_at = None;
        let step = self.sync.step.clone();
        step.set(Some(SyncStep::Refresh(review_core::RefreshStep::Fetching)));
        self.spawn_with(
            Lane::Background,
            Subject::Always(Because::Refresh),
            move |parts| {
                let review = &parts.review;
                let recorded =
                    review.refresh_for_display(&mut |done| step.set(Some(SyncStep::Refresh(done))));
                step.set(Some(SyncStep::Carrying));
                let history = review.history_for_display(&|_| {});
                let synced = review.synced();
                let info = review.info();
                Outcome::Refreshed(Refreshed {
                    recorded,
                    history,
                    synced,
                    info,
                })
            },
        );
        self.spin();
    }

    /// Takes in a fetch of the latest changes: the history it read, and whether it recorded a
    /// new revision.
    pub(super) fn refreshed(&mut self, refreshed: Refreshed) {
        let replaced = refreshed.replaced();
        match refreshed.synced {
            Ok(Some(synced)) => self.sync.synced = Some(synced),
            Ok(None) => {}
            Err(err) => self.effect(Effect::Log(format!(
                "could not read when the review synced: {err:#}"
            ))),
        }
        match refreshed.info {
            // A checkout's commits come with its captures.
            Ok(Some(info)) if !self.is_checkout() => {
                self.info = Some(info);
                self.effect(Effect::Title(self.title()));
            }
            Ok(_) => {}
            Err(err) => self.effect(Effect::Log(format!(
                "could not read what the review is about: {err:#}"
            ))),
        }
        if let Some(replaced) = replaced {
            self.stop(replaced, false);
            return;
        }
        match (refreshed.recorded, refreshed.history) {
            (Ok(recorded), Ok(history)) => {
                self.take_history(history);
                // The history may carry marks saved elsewhere since, which what shows derives
                // from.
                self.refresh_tree();
                self.rebuild();
                if let Some(err) = &recorded.sync_error {
                    self.effect(Effect::Log(format!(
                        "could not store when the review synced: {err}"
                    )));
                }
                if !recorded.created
                    && self
                        .snapshot
                        .as_ref()
                        .and_then(state::Snapshot::newer)
                        .is_none()
                {
                    self.notice("Up to date");
                }
            }
            (Err(err), _) | (_, Err(err)) => {
                self.fail(format!("Not refreshed: {err}"));
                self.sync_failed();
            }
        }
    }

    /// Shows `revision` instead of the current one, once no mark is waiting for the old one.
    ///
    /// One transition: everything derived from the old revision (rows, hunks, folds, places,
    /// the buffer and its search) goes first, then the selection is chosen again in the new
    /// revision, and a mode whose subject is gone falls back to one that has it.
    fn switch_revision(&mut self, revision: review_core::RevisionNumber) {
        if self.saving || !self.saves.is_empty() {
            self.notice("Still saving marks");
            return;
        }
        let Some(snapshot) = &mut self.snapshot else {
            return;
        };
        snapshot.revision = revision;
        self.shown += 1;
        if let Some(view) = snapshot.view() {
            self.blobs.retain_for(&rows::Source::Verified(view));
        }
        // Unit IDs and hunks belong to a revision; the reviewer's folds and places do not
        // carry over.
        self.folds.units.clear();
        self.folds.opened.clear();
        self.folds.expanded.clear();
        self.folds.gaps.clear();
        self.places.clear();
        self.set_buffer(None);
        self.clear_selected_rows();
        self.cursor.on = super::cursor::On::Nothing;
        self.scrolled_from = None;
        self.selected = None;
        self.folder = None;
        self.refresh_tree();
        // The cursor stays on its node, or goes to the nearest file left: its file shows, or
        // its folder's diff, which the update's end lays out.
        let on_folder = match self.tree_node().map(|node| (node.kind, node.path.clone())) {
            Some((review_core::tree::NodeKind::File, path)) => {
                self.show_file(&path);
                false
            }
            Some(_) => true,
            None => {
                self.select_first_file();
                false
            }
        };
        let mode = match self.mode {
            _ if self.selected.is_none() && !on_folder => Mode::Tree,
            Mode::Buffer => Mode::Diff,
            mode => mode,
        };
        self.enter_mode(mode);
        self.request_syntax();
        // Lookups of the revision before end, and trust is read for the one that shows.
        self.next_epoch();
        self.read_trust();
    }
}

/// A mark saved or refused, with the review's history read after it.
pub(super) struct Marked {
    /// The mark.
    pub(super) job: MarkJob,
    /// Whether the engine recorded it, with how many units the approval of what the commits
    /// hold approved.
    pub(super) saved: Result<Option<usize>, review_core::Error>,
    /// The history read after it.
    pub(super) history: Result<History, review_core::Error>,
}

impl Marked {
    /// What the mark found replaced, which ends the review; see [`Outcome::replaced`].
    pub(super) fn replaced(&self) -> Option<Replaced> {
        (self.saved.as_ref().err().and_then(live::replaced))
            .or_else(|| self.history.as_ref().err().and_then(live::replaced))
    }
}

/// A fetch of the latest changes, with the review's history read after it.
pub(super) struct Refreshed {
    /// The revision the fetch recorded or found current.
    pub(super) recorded: Result<Recorded, review_core::Error>,
    /// The history read after it.
    pub(super) history: Result<History, review_core::Error>,
    /// When the review last synced, read after it.
    pub(super) synced: Result<Option<review_core::Synced>, review_core::Error>,
    /// What the review is about, as the fetch stored it.
    pub(super) info: Result<Option<ReviewInfo>, review_core::Error>,
}

impl Refreshed {
    /// What the fetch found replaced, which ends the review; see [`Outcome::replaced`].
    pub(super) fn replaced(&self) -> Option<Replaced> {
        (self.recorded.as_ref().err().and_then(live::replaced))
            .or_else(|| self.history.as_ref().err().and_then(live::replaced))
    }
}

/// What `mark` records, as a failure to record it names it.
fn what(mark: &Mark) -> String {
    match mark {
        Mark::Units { units, .. } => format!("the mark of {}", plural(units.len(), "unit")),
        Mark::Run(run) => format!("the approval of a change of {}", run.unit),
        Mark::Committed { .. } => "the approval of what the commits hold".to_owned(),
    }
}
