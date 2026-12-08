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

use review_core::{History, MarkVerdict, Recorded, ReviewTarget, ShownRun, UnitId};

use super::effects::{Because, Outcome, Subject};
use super::pool::Lane;
use super::selected::ApprovalAdvance;
use super::trust::Decision;
use super::{Effect, Mode, Model, Quitting, Replaced, SyncStep, live, overview, plural};
use crate::rows;
use crate::state::{self, Mark, MarkJob};

/// What the save queue holds.
pub(crate) enum Save {
    /// A mark.
    Mark(MarkJob),
    /// A decision on trust.
    Trust(Decision),
}

/// An approval saving now, as much of it as the window needs, without the batch the save job
/// holds.
pub(super) enum Marking {
    /// The approval of one change, which shows approved until saved.
    Run(ShownRun),
    /// The approval of what the checkout's commits hold.
    Committed,
}

/// How many hunks show, as a status line says it: `1 hunk shows` or `3 hunks show`.
fn shows(count: usize) -> String {
    let verb = if count == 1 { "shows" } else { "show" };
    format!("{} {verb}", plural(count, "hunk"))
}

impl Model {
    /// The units the current mode's review keys act on, and what to call them, resolved from
    /// what the screen shows, or why nothing there can be marked. Every mark goes through
    /// here, so a key never acts on something other than what the reviewer sees: the tree's
    /// file must be the file whose diff shows, the diff's rows must be that file's, or in a
    /// folder's diff the selected hunk's file one the tree shows of the folder, and the
    /// buffer must be that file's.
    /// Only a verified review has units to mark: the pending view has none.
    pub(super) fn review_target(&self) -> Result<(Vec<UnitId>, String), String> {
        use super::selected::InstalledTarget;

        let nothing = || "Nothing here to review.".to_owned();
        if self.view().is_none() {
            return Err(self
                .checking
                .as_ref()
                .map_or_else(nothing, super::pending::Pending::refusal));
        }
        let installed = self.installed_view();
        let selected = self.selected.as_deref();
        match self.mode {
            Mode::Tree => self.tree_review_target(installed, selected),
            Mode::Diff if self.folder.is_some() => {
                let Some(InstalledTarget::Folder(folder)) = installed.map(|view| &view.target)
                else {
                    if self.selected_layout.has_active() {
                        return Err("The folder's diff is still loading; wait for it to show \
                                    before marking it."
                            .to_owned());
                    }
                    return Err(nothing());
                };
                if self.shows_data() {
                    return self.data_marks();
                }
                if !self.search_allows_hunk() {
                    return Err(nothing());
                }
                let file = self.hunk_section().ok_or_else(nothing)?;
                if !folder.files.contains(&file.path) {
                    return Err(nothing());
                }
                let units = self.hunk_units();
                if units.is_empty() {
                    return Err(nothing());
                }
                Ok((
                    units,
                    format!("hunk {} of {}", self.hunk + 1, self.rows.hunks.len()),
                ))
            }
            Mode::Diff | Mode::Buffer => {
                let matches_installed = self.folder.is_none()
                    && selected.is_some()
                    && matches!(
                        installed.map(|view| &view.target),
                        Some(InstalledTarget::File(path)) if selected == Some(path.as_str())
                    );
                if !matches_installed {
                    if self.folder.is_none()
                        && selected.is_some()
                        && self.selected_layout.has_active()
                    {
                        return Err(
                            "The file's diff is still loading; wait for it to show before \
                                    marking it."
                                .to_owned(),
                        );
                    }
                    return Err(nothing());
                }
                if self.mode == Mode::Diff && self.shows_data() {
                    return self.data_marks();
                }
                if self.mode == Mode::Diff {
                    let units = self.hunk_units();
                    if units.is_empty() {
                        return Err(nothing());
                    }
                    // A PDF's one unit is the whole PDF, whatever page shows.
                    let what = if self.approves_pdf() {
                        "the PDF".to_owned()
                    } else {
                        format!("hunk {} of {}", self.hunk + 1, self.rows.hunks.len())
                    };
                    return Ok((units, what));
                }
                let hunk = self.buffer_hunk().ok_or_else(nothing)?;
                let units = vec![self.rows.hunks.get(hunk).ok_or_else(nothing)?.unit];
                Ok((
                    units,
                    format!("hunk {} of {}", hunk + 1, self.rows.hunks.len()),
                ))
            }
        }
    }

    /// Resolves the tree cursor's review target strictly from `installed`, never from a blank or
    /// still-loading preview.
    fn tree_review_target(
        &self,
        installed: Option<&super::selected::InstalledView>,
        selected: Option<&str>,
    ) -> Result<(Vec<UnitId>, String), String> {
        use super::selected::InstalledTarget;

        let nothing = || "Nothing here to review.".to_owned();
        let index = self.tree_index().ok_or_else(nothing)?;
        let node = self.tree.get(index).ok_or_else(nothing)?;
        if node.kind == review_core::tree::NodeKind::Directory {
            // A filtered folder shows only some of its files; marking it would mark the hidden
            // ones.
            if self.needs_review {
                return Err("The tree hides approved files: mark files one by one, \
                            or press O to show them and mark the whole folder."
                    .to_owned());
            }
            if self.filter_query().is_some() {
                return Err("The filter hides some of this folder's files: mark files \
                            one by one, or clear the filter with Esc to mark the whole \
                            folder."
                    .to_owned());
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
                return Ok((view.units.clone(), node.path.clone()));
            }
            if self.folder.as_ref().is_some_and(|folder| {
                folder.path == node.path && folder.files.iter().eq(files.iter())
            }) {
                return Err("The folder's diff is still loading; wait for it to show \
                            before marking it."
                    .to_owned());
            }
            return Err(
                "The folder's diff is not the one shown; move the cursor to \
                        show it first."
                    .to_owned(),
            );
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
            return Ok((view.units.clone(), node.path.clone()));
        }
        if self.folder.is_none()
            && selected == Some(node.path.as_str())
            && self.selected_layout.has_active()
        {
            return Err(
                "The file's diff is still loading; wait for it to show before \
                        marking it."
                    .to_owned(),
            );
        }
        Err(
            "The file under the cursor is not the one shown; move the cursor to show it \
             first."
                .to_owned(),
        )
    }

    /// The units a review key acts on in a data view, those it shows whole, or why there are
    /// none: a folded summary hides where its moves went, so nothing is marked until each is
    /// expanded.
    fn data_marks(&self) -> Result<(Vec<UnitId>, String), String> {
        let data = self
            .rows
            .data
            .as_ref()
            .ok_or_else(|| "Nothing here to review.".to_owned())?;
        match data.folded {
            0 => {}
            1 => {
                return Err(
                    "Not marked: a folded summary of moves hides where each value \
                            went; Enter on it shows them."
                        .to_owned(),
                );
            }
            folded => {
                return Err(format!(
                    "Not marked: {folded} folded summaries of moves hide where each value \
                     went; Enter on each shows them."
                ));
            }
        }
        if data.whole.is_empty() {
            return Err(format!(
                "Nothing here shows whole in the data view: {} only in the text view; Enter on \
                 one shows its text.",
                shows(data.text_only.len())
            ));
        }
        Ok((data.whole.clone(), "what the data view shows".to_owned()))
    }

    /// Why no mark is taken now, whatever it would act on; every mark asks here first.
    fn mark_refusal(&self) -> Option<String> {
        self.refusal()
            .map(str::to_owned)
            .or_else(|| self.data_refusal())
    }

    /// Toggles the current target toward `toward`: everything at `toward` goes back to
    /// unreviewed, anything else takes `toward`.
    pub(super) fn review(&mut self, toward: MarkVerdict) {
        // A mark made while the app waits to quit would be one more to wait for.
        if self.quitting.waits() {
            self.set_status(format!(
                "Not marked while quitting. {}",
                self.quitting_status()
            ));
            return;
        }
        if let Some(why) = self.held_refusal() {
            self.set_status(why);
            return;
        }
        // The selected hunk must be on screen; one scrolled away is shown first, not marked.
        // A diff without rows yet has no hunk to show.
        if self.mode == Mode::Diff
            && !self.rows.hunks.is_empty()
            && self.search_allows_hunk()
            && !self.hunk_in_view()
        {
            self.reveal_hunk();
            self.revealed();
            self.set_status(format!(
                "Hunk {} of {} was off screen; it shows now. Press again to mark it.",
                self.hunk + 1,
                self.rows.hunks.len()
            ));
            return;
        }
        if let Some(why) = self.mark_refusal() {
            // A refused press acts on nothing, so no repeat acts on what shows next, though it
            // resolves to the same units, as a folder of the one file a data view shows does.
            self.revealed();
            self.set_status(why);
            return;
        }
        let (units, what) = match self.review_target() {
            Ok(target) => target,
            Err(why) => {
                self.set_status(why);
                return;
            }
        };
        // One change of a unit that shows what changed since it was reviewed is approved on
        // its own, and Space never approves such a unit whole; flags and resets act on the
        // whole unit.
        if toward == MarkVerdict::Accepted
            && let Some(hunk) = self.target_hunk().cloned()
        {
            match hunk.change {
                Some(change) => {
                    self.approve_change(change, &what);
                    return;
                }
                None if self
                    .view()
                    .is_some_and(|view| rows::shows_changes_apart(&view, hunk.unit)) =>
                {
                    self.unfold_changes(hunk.unit);
                    return;
                }
                None => {}
            }
        }
        let Some(view) = self.view() else {
            return;
        };
        let badges = state::badges(&view, &units, &self.pending);
        let verdict = if toward == MarkVerdict::Unseen {
            MarkVerdict::Unseen
        } else {
            state::toggled(&badges, toward)
        };
        let data = self.shows_data();
        let advance =
            (self.mode == Mode::Diff && verdict == MarkVerdict::Accepted && !data).then(|| {
                ApprovalAdvance {
                    approved: units.clone(),
                    after: self.hunks_after(),
                }
            });
        if !self.queue_mark(units, verdict, &what) {
            return;
        }
        if let Some(advance) = advance {
            if self.selected_layout.has_active() {
                self.pending_nav.set_after_approval(advance);
            } else {
                self.after_approval(&advance.after);
            }
        }
        // What the data view leaves to the text is said too, so the file is not taken for done.
        let text_only = self
            .rows
            .data
            .as_ref()
            .map_or(0, |rows| rows.text_only.len());
        if data && text_only > 0 {
            let status = format!(
                "{}; {} only in the text view.",
                self.status.trim_end_matches('.'),
                shows(text_only)
            );
            self.set_status(status);
        }
    }

    /// The display hunk the review keys act on: the selected hunk in the diff, the one under the
    /// cursor in a review buffer, and none in the tree, whose keys act on files and folders.
    pub(super) fn target_hunk(&self) -> Option<&rows::Hunk> {
        let hunk = match self.mode {
            Mode::Diff => Some(self.hunk),
            Mode::Buffer => self.buffer_hunk(),
            Mode::Tree => None,
        }?;
        self.rows.hunks.get(hunk)
    }

    /// Space on a unit the reviewer folded whose changes since review show as hunks of their
    /// own: unfolds it and selects its first change, so Space never approves changes it hides.
    fn unfold_changes(&mut self, unit: UnitId) {
        self.revealed();
        self.folds.units.remove(&unit);
        self.folds.opened.insert(unit);
        self.pending_nav
            .set_landing(super::selected::ViewLanding::SelectUnit(unit));
        self.rebuild();
        self.set_status("Unfolded: press Space to approve this change.");
    }

    /// Queues the approval of `change` as the shown revision has it, or in a review buffer,
    /// shows a change that only removes lines in the diff first.
    ///
    /// The change shows approved at once, and the diff moves on to the next change that needs
    /// the reviewer, as after approving a hunk; the unit's other changes stay open, so it
    /// never looks approved as a whole. Once saved, the rows show what is left. A press on a
    /// change already on its way waits for it rather than asking again.
    fn approve_change(&mut self, change: ShownRun, what: &str) {
        if self.mode == Mode::Buffer && change.new.range().is_empty() {
            self.revealed();
            self.leave_buffer();
            self.set_status(
                "This change only removes lines, which only the diff shows; press Space to \
                 approve it.",
            );
            return;
        }
        let Some(snapshot) = self.snapshot.clone() else {
            return;
        };
        if let Some(newer) = snapshot.newer() {
            self.fail(format!(
                "Revision {newer} is available; press R to switch to it before reviewing."
            ));
            return;
        }
        // A refusal, as the press it answers: true once the approval saved too.
        if self.approving_change(&change) {
            self.set_status(format!("Already approved: {what}."));
            return;
        }
        if self.quitting == Quitting::Stopped {
            self.quitting = Quitting::No;
        }
        let unit = change.unit;
        self.saves.push_back(Save::Mark(MarkJob {
            mark: Mark::Run(change),
            revision: snapshot.revision,
            history: snapshot.history,
        }));
        let left = self
            .rows
            .hunks
            .iter()
            .filter_map(|hunk| hunk.change.as_ref())
            .filter(|change| change.unit == unit && !self.approving_change(change))
            .count();
        self.set_status(match left {
            0 => "Approved the last change of this unit.".to_owned(),
            left => format!(
                "Approved the change; {} of this unit left.",
                plural(left, "change")
            ),
        });
        self.next_save();
        if self.mode == Mode::Diff {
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
            self.set_status(format!(
                "Not marked while quitting. {}",
                self.quitting_status()
            ));
            return;
        }
        // The batch acts on every file at once, so it takes a fresh press each time: no repeat
        // of its key acts, whatever it shows. It reads the held flag alone, since resolving
        // what the selection marks can scan a large folder.
        if self.input.is_some_and(|input| input.held) {
            self.set_status("Not marked: the key is held down; press it again.");
            return;
        }
        if let Some(why) = self.mark_refusal().or_else(|| self.committed_refusal()) {
            self.set_status(why);
            return;
        }
        let Some(snapshot) = self.snapshot.clone() else {
            let why = self.checking.as_ref().map_or_else(
                || "Nothing here to review.".to_owned(),
                super::pending::Pending::refusal,
            );
            self.set_status(why);
            return;
        };
        let checkout = self
            .meta
            .as_ref()
            .is_some_and(|meta| matches!(meta.target, ReviewTarget::Checkout { .. }));
        if !checkout {
            self.set_status(
                "Nothing approved: only the review of the checkout, which cr opens without a \
                 target, knows what is committed.",
            );
            return;
        }
        // Only a capture tells what its `HEAD` was; the last recorded revision shows without
        // one while git is busy or cr's data is full.
        let Some((subject, filtered)) = self
            .live
            .as_ref()
            .and_then(|live| Some((Box::new(live.subject()?.clone()), live.filtered().to_vec())))
        else {
            self.set_status(
                "Nothing approved: the last recorded revision shows until the checkout is \
                 captured; press gA again once it is.",
            );
            return;
        };
        if let Some(newer) = snapshot.newer() {
            self.fail(format!(
                "Revision {newer} is available; press R to switch to it before reviewing."
            ));
            return;
        }
        if self.quitting == Quitting::Stopped {
            self.quitting = Quitting::No;
        }
        self.saves.push_back(Save::Mark(MarkJob {
            mark: Mark::Committed { subject, filtered },
            revision: snapshot.revision,
            history: snapshot.history,
        }));
        self.next_save();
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
        saving
            .into_iter()
            .chain(self.queued_marks().filter_map(|job| match &job.mark {
                Mark::Run(run) => Some(run),
                Mark::Units { .. } | Mark::Committed { .. } => None,
            }))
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
            Save::Trust(_) => None,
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
        let next = (self.hunk + 1).min(hunks.len());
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
    /// folder's diff; or, when it has nothing left to review, keeps the hunk and says what is
    /// next. It never leaves the diff by itself, so a held Space never approves code of a file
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
        let status = match (self.folded_open_file(), self.next_open_file()) {
            (Some(path), _) => format!("{path} still needs review; its hunks are folded."),
            (None, Some(path)) if self.look().cross_files && self.folder.is_none() => {
                format!("This file is done; ] goes on to {path}.")
            }
            (None, Some(path)) => {
                format!("This {} is done; {path} is next to review.", self.whole())
            }
            (None, None) => format!("This {} is done, and so is every other file.", self.whole()),
        };
        self.set_view_status(status);
    }

    /// Queues `verdict` for exactly `units` of the shown revision and shows it at once; returns
    /// whether it was queued. Marking waits while a newer revision is available, because the
    /// engine records marks only against the current one.
    pub(super) fn queue_mark(
        &mut self,
        units: Vec<UnitId>,
        verdict: MarkVerdict,
        what: &str,
    ) -> bool {
        let Some(snapshot) = self.snapshot.clone() else {
            return false;
        };
        if units.is_empty() {
            self.set_status(format!("{what} has nothing to review."));
            return false;
        }
        if let Some(newer) = snapshot.newer() {
            self.fail(format!(
                "Revision {newer} is available; press R to switch to it before reviewing."
            ));
            return false;
        }
        if verdict != MarkVerdict::Accepted {
            self.pending_nav.supersede_approval(&units);
        }
        for &unit in &units {
            self.pending.insert(unit, verdict);
        }
        // A new mark is the reviewer reviewing again, so the next quit is an ordinary one,
        // which a failure stops.
        if self.quitting == Quitting::Stopped {
            self.quitting = Quitting::No;
        }
        let count = units.len();
        self.saves.push_back(Save::Mark(MarkJob {
            mark: Mark::Units { units, verdict },
            revision: snapshot.revision,
            history: snapshot.history,
        }));
        self.refresh_tree();
        // The mark shows at once: in the hunks view an approved hunk folds now, while the
        // reviewer acts, so the save landing later moves no row.
        self.rebuild();
        let done = match verdict {
            MarkVerdict::Accepted | MarkVerdict::Seen => "Approved",
            MarkVerdict::Flagged => "Flagged",
            MarkVerdict::Unseen => "Reset",
        };
        self.set_status(format!("{done} {what} ({}).", plural(count, "unit")));
        self.next_save();
        true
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
                    Mark::Units { .. } => None,
                    Mark::Run(run) => Some(Marking::Run(run.clone())),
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
            if let Save::Mark(MarkJob {
                mark: Mark::Units { units, verdict },
                ..
            }) = save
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
                    "Nothing approved at {path}:{}: the change was approved or changed since \
                     it showed, and shows as it is now",
                    run.new.start + 1
                ));
                true
            }
            (Err(err), mark) => {
                let what = what(mark);
                // The log keeps it for when the app quits before anyone reads the status line.
                self.effect(Effect::Log(format!("could not record {what}: {err:#}")));
                failures.push(format!("Could not record {what}: {err}"));
                true
            }
        };
        match history {
            Ok(history) => self.take_history(history),
            Err(err) => failures.push(format!("Could not reread the review: {err}")),
        }
        match committed {
            Some(0) => {
                self.set_status(
                    "Nothing to approve: no unit still to review comes whole from the commits.",
                );
            }
            Some(count) => {
                self.set_status(format!(
                    "Approved {} the commits hold.",
                    plural(count, "unit")
                ));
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
            Some(newer) => {
                self.set_status(format!(
                    "Revision {newer} is available; press R to switch to it."
                ));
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
    pub(super) fn refresh(&mut self) {
        let retrying = self.retry_moves();
        if let Some(checking) = &self.checking {
            if !retrying {
                self.set_status(checking.refusal());
            }
            return;
        }
        // A live review shows the newest snapshot as it captures it, keeping the place, and
        // records nothing until something is marked.
        if self.following() {
            self.recapture();
            return;
        }
        if let Some(newer) = self.snapshot.as_ref().and_then(state::Snapshot::newer) {
            self.switch_revision(newer);
            return;
        }
        if self.sync.step().is_some() || self.engine.is_none() {
            return;
        }
        if self.saving || !self.saves.is_empty() {
            self.set_status("Saving marks; press R again in a moment.");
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
                Outcome::Refreshed(Refreshed {
                    recorded,
                    history,
                    synced,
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
                if recorded.created && self.following() {
                    self.set_status(format!("Revision {} recorded.", recorded.number));
                } else if recorded.created {
                    self.set_status(format!(
                        "Revision {} recorded; press R to switch to it.",
                        recorded.number
                    ));
                } else if self
                    .snapshot
                    .as_ref()
                    .and_then(state::Snapshot::newer)
                    .is_none()
                {
                    self.set_status("Up to date; no new revision.");
                }
            }
            (Err(err), _) | (_, Err(err)) => {
                self.fail(format!("Could not refresh: {err}"));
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
            self.set_status("Saving marks; press R again in a moment.");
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
        self.hunk = 0;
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
        self.set_status(format!("Showing revision {revision}. {}", self.summary()));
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
