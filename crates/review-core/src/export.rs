//! Export of accepted, flagged and annotated units as a numbered list for an agent.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::history::Verdict;
use crate::ids::{ReviewKey, ReviewTag, RevisionNumber, Tagged, UnitId};
use crate::standing::Standing;
use crate::view::{Location, NoteAttachment, RevisionView};

/// Excerpts in exports are cut to this many characters.
const EXCERPT_CHARS: usize = 120;

/// One exported unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExportItem {
    /// The item's one-based number.
    pub number: usize,
    /// The unit, qualified with the review's tag so that it names its review on its own.
    pub unit: Tagged<UnitId>,
    /// Where it is.
    pub location: Location,
    /// The verdict the unit counts as reviewed with, as [`RevisionView::standing`] has it.
    pub verdict: Option<Verdict>,
    /// The notes attached to the unit.
    pub notes: Vec<String>,
    /// A one-line excerpt of the change.
    pub excerpt: String,
}

/// A note that lost its unit and fell back to its file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutdatedNote {
    /// The file the note fell back to.
    pub path: String,
    /// The unit the note was written on, qualified with the review's tag.
    pub written_on: Tagged<UnitId>,
    /// The note text.
    pub text: String,
}

/// The export of one revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Export {
    /// The review key.
    pub review: String,
    /// The revision exported.
    pub revision: RevisionNumber,
    /// Flagged, accepted and annotated units, flagged first.
    pub items: Vec<ExportItem>,
    /// Notes whose units are gone.
    pub outdated_notes: Vec<OutdatedNote>,
}

/// The notes of `view` that lost their unit, in the review tagged `tag`.
#[must_use]
pub fn outdated_notes(view: &RevisionView<'_>, tag: ReviewTag) -> Vec<OutdatedNote> {
    view.notes()
        .into_iter()
        .filter_map(|note| match note.attached {
            NoteAttachment::File { path } => Some(OutdatedNote {
                path,
                written_on: Tagged {
                    id: note.written_on,
                    tag,
                },
                text: note.text,
            }),
            NoteAttachment::Unit { .. } => None,
        })
        .collect()
}

/// Collects the flagged, accepted and annotated units of `view`.
#[must_use]
pub fn export(view: &RevisionView<'_>, review: &ReviewKey) -> Export {
    let tag = review.tag();
    let mut notes: BTreeMap<UnitId, Vec<String>> = BTreeMap::new();
    for note in view.notes() {
        if let NoteAttachment::Unit { unit } = note.attached {
            notes.entry(unit).or_default().push(note.text);
        }
    }
    let mut items: Vec<ExportItem> = view
        .unit_ids()
        .into_iter()
        .filter_map(|id| {
            let verdict = match view.standing(id).ok()? {
                Standing::Reviewed(verdict) => Some(verdict),
                _ => None,
            };
            let unit_notes = notes.remove(&id).unwrap_or_default();
            let wanted = matches!(verdict, Some(Verdict::Accepted | Verdict::Flagged))
                || !unit_notes.is_empty();
            wanted.then(|| -> Option<ExportItem> {
                Some(ExportItem {
                    number: 0,
                    unit: Tagged { id, tag },
                    location: view.location(id).ok()?,
                    verdict,
                    notes: unit_notes,
                    excerpt: view.excerpt(id, EXCERPT_CHARS).ok()?,
                })
            })?
        })
        .collect();
    items.sort_by_key(|item| (item.verdict != Some(Verdict::Flagged), item.unit.id));
    for (index, item) in items.iter_mut().enumerate() {
        item.number = index + 1;
    }
    Export {
        review: review.as_str().to_owned(),
        revision: view.number(),
        items,
        outdated_notes: outdated_notes(view, tag),
    }
}

impl Export {
    /// Renders the export as the lines of a numbered Markdown list.
    ///
    /// A line break in a path stays inside its line, for the caller to show; a note's own lines
    /// are lines of its list item.
    #[must_use]
    pub fn to_markdown(&self) -> Vec<String> {
        let mut lines = vec![
            format!("# Review of {} (revision {})", self.review, self.revision),
            String::new(),
        ];
        if self.items.is_empty() && self.outdated_notes.is_empty() {
            lines.push("Nothing flagged, accepted or annotated.".to_owned());
        }
        for item in &self.items {
            let verdict = item.verdict.map_or("note", Verdict::name);
            let Location {
                path,
                line,
                end_line,
            } = &item.location;
            lines.push(format!(
                "{}. **{verdict}** `{path}:{line}-{end_line}` ({})",
                item.number, item.unit
            ));
            lines.push(format!("   `{}`", item.excerpt.replace('`', "'")));
            for note in &item.notes {
                push_note(&mut lines, "   ", "", note);
            }
        }
        if !self.outdated_notes.is_empty() {
            lines.extend(["", "## Outdated notes", ""].map(str::to_owned));
            for note in &self.outdated_notes {
                let origin = format!("`{}` (written on {}): ", note.path, note.written_on);
                push_note(&mut lines, "", &origin, &note.text);
            }
        }
        lines
    }
}

/// Adds `note` as a list item that starts with `origin`, its later lines indented below it.
fn push_note(lines: &mut Vec<String>, indent: &str, origin: &str, note: &str) {
    let mut text = note.lines();
    let first = text.next().unwrap_or_default();
    lines.push(format!("{indent}- {origin}{first}"));
    lines.extend(text.map(|line| format!("{indent}  {line}")));
}
