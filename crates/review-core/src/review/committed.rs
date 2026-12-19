//! Approving in one step what the checkout's commits already hold.
//!
//! A unit of a capture comes from committed history when the comparison of the capture's base
//! with its `HEAD` has the very same unit: the correspondence from that comparison to the
//! capture links the two unchanged, at the same head path.
//! Whole units decide it, never display hunks, so a unit that touches an uncommitted line stays
//! open.

use super::{BaseRef, Publish, Review, ReviewTarget, Subject};
use crate::analysis::Diff;
use crate::correspond::LinkKind;
use crate::error::Error;
use crate::history::{History, UnitState};
use crate::ids::{UnitId, UnitIndex};
use crate::store;
use crate::store::events::{Event, MarkEvent, MarkVerdict};
use crate::store::log::{LockGuard, LogWriter};
use crate::view::RevisionView;

impl Review {
    /// Approves every unit of `view`'s revision that comes whole from the checkout's commits
    /// and that nothing has marked yet, and returns them.
    ///
    /// `subject` and `filtered` are what the capture `view` shows was taken of and kept at its
    /// staged version (see [`crate::LiveCapture`]), and the revision's head must be that
    /// capture: its `HEAD` itself, or a snapshot whose only parent is that `HEAD`.
    /// A unit qualifies when the correspondence from the revision's base against `HEAD` to the
    /// revision links a unit there to it unchanged, at the same head path or deleted on both:
    /// the same change, byte for byte, at a trusted position.
    /// So a unit that touches an uncommitted line, a staged one included, or that the working
    /// tree merged, split, renamed or deleted, stays open, and so does a unit of a path the
    /// capture kept at its staged version, which the disk may not hold.
    /// Before the first commit, nothing is committed.
    ///
    /// Under the lock, the units' states are derived again from the log as it is then, and only
    /// those still new are approved: a mark, an approval of a change or a reset, whoever made
    /// it, stays as it is.
    /// Each approval is an ordinary accepted mark, recorded after the capture as [`Self::mark`]
    /// records it; when none is left, nothing is recorded, not even the capture.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CommittedUnknown`] for a review that is not of a checkout, a shallow
    /// clone whose history does not reach the base, or a revision that is not a capture of
    /// `subject`'s `HEAD`, the errors of [`Self::mark`] for a revision that is not current, and
    /// an error when git or the append fails.
    pub fn approve_committed(
        &self,
        view: &RevisionView<'_>,
        subject: &Subject,
        filtered: &[String],
    ) -> Result<Vec<UnitId>, Error> {
        let candidates = self.committed_units(view, subject, filtered)?;
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let lock = LockGuard::acquire(&self.dir.lock())?;
        let (mut log, opened) = self
            .guard_log(|path| LogWriter::open_with_prefix(path, &lock, view.history().prefix()))?;
        // The states come from the log as it is now and, for a capture not recorded yet, the
        // capture itself, so a mark saved since the view was read stays.
        let capture = self.unsettled(&log, view, true)?;
        let history = self.extend_history(
            &History::empty(self.history_order()),
            log.events().to_vec(),
            opened,
            capture.clone(),
            &|_| {},
            super::Preparation::Display,
        )?;
        let now = history.view(view.number())?;
        let at = store::now_seconds();
        let mut marks = Vec::new();
        for unit in candidates {
            let evidence = view.evidence_digest(unit)?;
            if now.state(unit)? == UnitState::New && now.evidence_digest(unit)? == evidence {
                marks.push(MarkEvent {
                    revision: view.number(),
                    unit: unit.index(),
                    evidence,
                    verdict: MarkVerdict::Accepted,
                    at,
                });
            }
        }
        if marks.is_empty() {
            return Ok(Vec::new());
        }
        let recorded = capture.is_some();
        if let Some(capture) = capture {
            self.append_revision(&mut log, capture)?;
        }
        let approved = marks.iter().map(|mark| view.id(mark.unit)).collect();
        for mark in marks {
            log.append(Event::Mark(mark))?;
        }
        // The log closes and the review's lock goes before the analysis is published, which
        // needs neither.
        // ast-grep-ignore: no-explicit-drop
        drop(log);
        // ast-grep-ignore: no-explicit-drop
        drop(lock);
        self.published(view, recorded);
        Ok(approved)
    }

    /// The units of `view`'s revision that come whole from the commits of the capture of
    /// `subject`, which kept `filtered` at their staged version, whatever their state; see
    /// [`Self::approve_committed`].
    ///
    /// It reads only snapshots, which never change, so it takes no lock.
    fn committed_units(
        &self,
        view: &RevisionView<'_>,
        subject: &Subject,
        filtered: &[String],
    ) -> Result<Vec<UnitId>, Error> {
        if !matches!(self.meta.target, ReviewTarget::Checkout { .. }) {
            return Err(Error::CommittedUnknown(
                "only the review of the checkout follows its commits",
            ));
        }
        // The comparison with the empty tree would take every file `HEAD` has for its work.
        if matches!(subject.base, BaseRef::Shallow { .. }) {
            return Err(Error::CommittedUnknown(
                "the clone is shallow and its history does not reach the base; fetch more of it",
            ));
        }
        let Some(head) = &subject.head else {
            return Ok(Vec::new());
        };
        let record = view.record().ok_or(Error::UnknownRevision(view.number()))?;
        let units: Vec<UnitId> = if &record.head == head {
            view.unit_ids()
        } else {
            if self.archive.repo().parents(&record.head)? != std::slice::from_ref(head) {
                return Err(Error::CommittedUnknown(
                    "the revision shown is not a capture of the checkout's HEAD",
                ));
            }
            let mut git = self.git_session();
            let committed = self.revision_analysis(
                &mut git,
                &record.base,
                head,
                Publish::Recorded,
                &mut |_| {},
                super::Preparation::Display,
            )?;
            let committed = committed.changes(view.number(), None);
            self.correspond_changes(committed, **view)?
                .iter()
                .filter(|link| {
                    link.kind == LinkKind::Unchanged
                        && same_head_path(committed.diff(), link.older, view.diff(), link.newer)
                })
                .map(|link| view.id(link.newer))
                .collect()
        };
        let filtered = |unit: UnitId| {
            view.file(unit).is_ok_and(|file| {
                [&file.old, &file.new]
                    .into_iter()
                    .flatten()
                    .any(|side| filtered.contains(&side.path))
            })
        };
        Ok(units.into_iter().filter(|&unit| !filtered(unit)).collect())
    }
}

/// Whether the files of `older`'s unit `older_unit` and `newer`'s unit `newer_unit` have the
/// same head path, or are both deleted.
///
/// An unchanged link carries a chunk into a file the newer revision renames, whose rename unit
/// reviews the path; here the working tree made that rename, so the chunk is not the commits'.
fn same_head_path(
    older: Diff<'_>,
    older_unit: UnitIndex,
    newer: Diff<'_>,
    newer_unit: UnitIndex,
) -> bool {
    let older_file = older.unit(older_unit).and_then(|unit| older.file_of(unit));
    let newer_file = newer.unit(newer_unit).and_then(|unit| newer.file_of(unit));
    match (older_file, newer_file) {
        (Some(older_file), Some(newer_file)) => {
            older_file.new.as_ref().map(|side| &side.path)
                == newer_file.new.as_ref().map(|side| &side.path)
        }
        _ => false,
    }
}
