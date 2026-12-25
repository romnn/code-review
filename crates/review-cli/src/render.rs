//! Text and JSON rendering of reviews.

use std::fmt;
use std::ops::Range;

use color_eyre::eyre;
use review_core::analysis::{EntrySide, NoiseCategory, Proof, UnitKind};
use review_core::export::OutdatedNote;
use review_core::walkthrough::{Partition, StepKind};
use review_core::{
    Collapse, Delta, DiffLineKind, Interdiff, LineEnding, Location, NoteAttachment, Recorded,
    Reopened, ReviewKey, ReviewTag, ReviewedBaseline, RevisionNumber, RevisionView, SideDiff,
    SinceReviewed, SplitLine, Standing, Status, Subject, Tagged, UnitId, UnitState, filtered_note,
    split_line_ending,
};
use review_ui::paint::display::display_width;
use serde::Serialize;

use crate::output::{Page, Style};

pub fn open_summary(page: &mut Page, key: &ReviewKey, recorded: &Recorded, status: &Status) {
    let verb = if recorded.created {
        "recorded"
    } else {
        "unchanged at"
    };
    page.line(format_args!(
        "{key}: {verb} revision {} (base {}, head {})",
        tagged(key, recorded.number),
        recorded.base.short(),
        recorded.head.short()
    ));
    capture(page, Some(recorded));
    if recorded.merge_bases.len() > 1 {
        page.line(format_args!(
            "warning: {} merge bases; using the first, {}",
            recorded.merge_bases.len(),
            recorded.base.short()
        ));
    }
    page.line(totals(status));
}

fn totals(status: &Status) -> String {
    let total = &status.total;
    format!(
        "{} units: {} new, {} changed since reviewed, {} reviewed, {} accepted, {} flagged, {} approved automatically; collapsed: {} noise, {} formatting-only, {} moved",
        total.units,
        total.new,
        total.changed,
        total.reviewed,
        total.accepted,
        total.flagged,
        total.auto_approved,
        total.noise,
        total.formatting_only,
        total.moved
    )
}

/// Returns `id` qualified with the tag of the review `key`.
pub fn tagged<T>(key: &ReviewKey, id: T) -> Tagged<T> {
    Tagged { id, tag: key.tag() }
}

/// Says what a recorded capture of a working tree was of, and which files it could not
/// capture; nothing for a revision recorded otherwise.
pub fn capture(page: &mut Page, recorded: Option<&Recorded>) {
    let Some(recorded) = recorded else {
        return;
    };
    if let Some(subject) = &recorded.subject {
        page.line(subject.summary());
    }
    if let Some(note) = filtered_note(recorded.filtered.len()) {
        page.line(note);
    }
}

/// Says why a revision has nothing to review, from what its capture was of when it is one.
fn nothing_to_review(recorded: Option<&Recorded>) -> String {
    match recorded.and_then(|recorded| Some((recorded, recorded.subject.as_deref()?))) {
        Some((recorded, subject)) => subject.nothing_to_review(&recorded.base, &recorded.head),
        None => "Nothing to review.".to_owned(),
    }
}

pub fn status(page: &mut Page, key: &ReviewKey, status: &Status) {
    page.line(format_args!(
        "revision {}: {}",
        tagged(key, status.revision),
        totals(status)
    ));
    let paths = status.files.iter().map(|file| display_width(&file.path));
    let width = paths.max().unwrap_or(4).max(4);
    page.end_line();
    page.line(format_args!(
        "{:<width$}  {:>5} {:>7} {:>8} {:>8} {:>7} {:>4} {:>5}",
        "file", "new", "changed", "reviewed", "accepted", "flagged", "auto", "noise"
    ));
    for file in &status.files {
        let counts = &file.counts;
        page.add(&file.path);
        page.line(format_args!(
            "{:pad$}  {:>5} {:>7} {:>8} {:>8} {:>7} {:>4} {:>5}",
            "",
            counts.new,
            counts.changed,
            counts.reviewed,
            counts.accepted,
            counts.flagged,
            counts.auto_approved,
            counts.noise,
            pad = width - display_width(&file.path),
        ));
    }
}

pub fn partition(page: &mut Page, view: &RevisionView<'_>, parts: &Partition) {
    if let (Some(title), Some(written_for)) = (&parts.title, parts.written_for) {
        page.line(format_args!("{title} (written for revision {written_for})"));
    } else {
        page.line("default order (no walkthrough imported)");
    }
    for (index, step) in parts.steps.iter().enumerate() {
        let reviewed = step
            .units
            .iter()
            .filter(|&&unit| view.standing(unit).is_ok_and(Standing::is_reviewed))
            .count();
        page.line(format_args!(
            "{:>3}. {} [{reviewed}/{}]",
            index + 1,
            step.title,
            step.units.len()
        ));
        for line in step.why.lines() {
            page.line(format_args!("     {line}"));
        }
    }
    for warning in &parts.warnings {
        page.line(format_args!("warning: {warning}"));
    }
}

/// A unit's standing as its line shows it: its review state, or that it was approved
/// automatically, which no mark records.
fn standing_label(view: &RevisionView<'_>, unit: UnitId) -> eyre::Result<String> {
    Ok(match (view.standing(unit)?, view.state(unit)?) {
        (Standing::AutoApproved, _) if view.unit(unit)?.proof == Proof::Rewrap => {
            "approved automatically · comments rewrapped".to_owned()
        }
        (Standing::AutoApproved, _) => "approved automatically · reformatted only".to_owned(),
        (
            Standing::Reviewed(verdict),
            UnitState::ChangedSinceReviewed {
                reviewed,
                reformatted: Proof::Rewrap,
                ..
            },
        ) => format!("{} · comments rewrapped since {reviewed}", verdict.name()),
        (Standing::Reviewed(verdict), UnitState::ChangedSinceReviewed { reviewed, .. }) => {
            format!("{} · reformatted since {reviewed}", verdict.name())
        }
        _ => match view.since_reviewed(unit)? {
            Some(SinceReviewed::Delta(Delta {
                reviewed,
                baseline: ReviewedBaseline::Partial,
                ..
            })) => format!("partly approved at {reviewed}"),
            _ => state_label(view.state(unit)?),
        },
    })
}

fn state_label(state: UnitState) -> String {
    match state {
        UnitState::New => "new".to_owned(),
        UnitState::Unseen { .. } => "unseen".to_owned(),
        UnitState::Reviewed {
            verdict, inherited, ..
        } => {
            if inherited {
                format!("{} (carried)", verdict.name())
            } else {
                verdict.name().to_owned()
            }
        }
        UnitState::ChangedSinceReviewed { reviewed, .. } => format!("changed since {reviewed}"),
    }
}

fn location_text(location: &Location) -> String {
    format!("{}:{}-{}", location.path, location.line, location.end_line)
}

/// What `cr show` shows.
pub struct Shown<'a> {
    /// The review's key.
    pub key: &'a ReviewKey,
    /// The revision shown.
    pub view: &'a RevisionView<'a>,
    /// Its units in steps, as far as the options keep them.
    pub parts: &'a Partition,
    /// The notes that lost their unit, as far as the options keep them.
    pub outdated_notes: &'a [OutdatedNote],
    /// What the command recorded of the checkout before showing it, if it did.
    pub recorded: Option<&'a Recorded>,
}

/// Renders the steps of a partition with each unit's change, and the notes that lost theirs.
pub fn show(page: &mut Page, shown: &Shown<'_>, expand: bool) -> eyre::Result<()> {
    let Shown {
        key,
        view,
        parts,
        outdated_notes,
        recorded,
    } = *shown;
    capture(page, recorded);
    let record = view.record();
    page.line(format_args!(
        "revision {} (base {}, head {})",
        tagged(key, view.number()),
        record.map_or("?", |record| record.base.short()),
        record.map_or("?", |record| record.head.short())
    ));
    if view.unit_ids().is_empty() {
        page.line(nothing_to_review(recorded));
    }
    for (index, step) in parts.steps.iter().enumerate() {
        page.end_line();
        page.styled(
            &[Style::Bold],
            format_args!("== {}. {} ==", index + 1, step.title),
        );
        page.end_line();
        for line in step.why.lines() {
            page.styled(&[Style::Dim], line);
            page.end_line();
        }
        let mut hidden_formatting = 0;
        let mut hidden_approved = 0;
        let mut hidden_noise: Vec<NoiseCategory> = Vec::new();
        for &unit in &step.units {
            // What changed since a review shows even where the whole change is reformatting or
            // a move.
            let since = view.since_reviewed(unit)?;
            match view.collapse(unit)? {
                Some(Collapse::Noise(category)) if !expand => hidden_noise.push(category),
                _ if since.is_some() => render_unit(page, view, tagged(key, unit), since)?,
                Some(Collapse::FormattingOnly) if !expand => {
                    hidden_formatting += 1;
                    hidden_approved += usize::from(view.standing(unit)? == Standing::AutoApproved);
                }
                Some(Collapse::Moved(_)) if !expand => {
                    render_move_line(page, view, tagged(key, unit))?;
                }
                _ => render_unit(page, view, tagged(key, unit), since)?,
            }
        }
        if hidden_formatting > 0 {
            let approved = match hidden_approved {
                0 => String::new(),
                all if all == hidden_formatting => ", approved automatically".to_owned(),
                some => format!(", {some} approved automatically"),
            };
            dim_line(
                page,
                "  ",
                format_args!("{hidden_formatting} formatting-only units hidden{approved}"),
            );
        }
        hidden_noise.sort();
        let mut categories = hidden_noise.clone();
        categories.dedup();
        for category in categories {
            let count = hidden_noise
                .iter()
                .filter(|&&noise| noise == category)
                .count();
            dim_line(
                page,
                "  ",
                format_args!("{count} {} units collapsed", category.name()),
            );
        }
    }
    if !outdated_notes.is_empty() {
        page.end_line();
        page.styled(&[Style::Bold], "== Outdated notes ==");
        page.end_line();
    }
    for note in outdated_notes {
        let about = format_args!("  {} (written on {})", note.path, note.written_on);
        note_lines(page, about, &note.text);
    }
    for warning in &parts.warnings {
        page.line(format_args!("warning: {warning}"));
    }
    Ok(())
}

/// Writes `text`, dim, on a line of its own after `indent`.
fn dim_line(page: &mut Page, indent: &str, text: impl fmt::Display) {
    page.add(indent);
    page.styled(&[Style::Dim], text);
    page.end_line();
}

fn render_move_line(
    page: &mut Page,
    view: &RevisionView<'_>,
    tagged: Tagged<UnitId>,
) -> eyre::Result<()> {
    let unit = tagged.id;
    let state = standing_label(view, unit)?;
    let description = match view.collapse(unit)? {
        Some(Collapse::Moved(found)) => found.describe_for(unit),
        _ => None,
    }
    .unwrap_or_else(|| "collapsed".to_owned());
    let location = location_text(&view.location(unit)?);
    dim_line(
        page,
        &format!("  {tagged} [{state}] {location} "),
        description,
    );
    Ok(())
}

/// Writes a unit; `since` is what it shows when it changed since it was reviewed.
fn render_unit(
    page: &mut Page,
    view: &RevisionView<'_>,
    tagged: Tagged<UnitId>,
    since: Option<SinceReviewed<'_>>,
) -> eyre::Result<()> {
    let unit = tagged.id;
    let record = view.unit(unit)?;
    let reviewed = view.standing(unit)?.is_reviewed();
    page.add("  ");
    page.styled(&[Style::Bold], tagged);
    page.add(" [");
    let tone = if reviewed { Style::Dim } else { Style::Yellow };
    page.styled(&[tone], standing_label(view, unit)?);
    page.line(format_args!("] {}", location_text(&view.location(unit)?)));
    match (&record.kind, since) {
        (UnitKind::Chunk(_), Some(SinceReviewed::Delta(delta))) => render_delta(page, &delta),
        (UnitKind::Chunk(chunk), since) => {
            // A unit that counts as reviewed, as one only reformatted since may, needs no reason
            // for showing whole.
            if let Some(SinceReviewed::Whole(reopened)) = since.filter(|_| !reviewed) {
                let why = match reopened {
                    Reopened::TargetMoved => "the target branch moved since it was reviewed",
                    Reopened::OtherBaseLines => "it changes other lines than when it was reviewed",
                    Reopened::Uncertain => "it no longer surely matches the reviewed change",
                    Reopened::SameCode => "the same as reviewed, but reopened in between",
                    Reopened::NewPath(path) => {
                        &format!("the same contents as reviewed at {path}, at a new path")
                    }
                    Reopened::Flagged => "changed since it was flagged",
                };
                dim_line(page, "    ", format_args!("{why}; the whole change:"));
            }
            render_lines(page, &chunk.removed, &chunk.removed_highlights(), '-');
            render_lines(page, &chunk.added, &chunk.added_highlights(), '+');
            if chunk.whitespace_only && !record.formatting_only() {
                dim_line(page, "    ", "(whitespace only; not proven equivalent)");
            }
        }
        (UnitKind::File(_), _) => {
            page.line(format_args!(
                "    {}",
                view.describe(unit)?.unwrap_or_default()
            ));
        }
    }
    for found in &view.moves_touching(unit) {
        let description = found.describe_for(unit).unwrap_or_default();
        if found.target.unit == unit {
            dim_line(page, "    ", format_args!("{description}; edits:"));
            if let Some(inner) = found.inner() {
                render_diff_lines(page, &inner);
            }
        } else {
            dim_line(page, "    ", description);
        }
    }
    for copied in view.copies_into(unit) {
        let (lines, origin) = (&copied.location, &copied.origin);
        dim_line(
            page,
            "    ",
            format_args!(
                "lines {}-{} copied from {}:{}-{}",
                lines.line, lines.end_line, origin.path, origin.line, origin.end_line
            ),
        );
    }
    for note in view.notes() {
        if note.attached == (NoteAttachment::Unit { unit }) {
            note_lines(
                page,
                format_args!("    note ({})", note.written_on),
                &note.text,
            );
        }
    }
    Ok(())
}

/// Writes a note after what it is `about`, its later lines indented below it.
fn note_lines(page: &mut Page, about: fmt::Arguments<'_>, text: &str) {
    let mut lines = text.lines();
    page.line(format_args!(
        "{about}: {}",
        lines.next().unwrap_or_default()
    ));
    for line in lines {
        page.line(format_args!("      {line}"));
    }
}

/// Writes a chunk that changed since it was reviewed as what changed on top of the reviewed
/// change: each changed run's reviewed and current lines, with up to [`DELTA_CONTEXT`] of the
/// lines the same as reviewed around it, and a count of the others.
fn render_delta(page: &mut Page, delta: &Delta<'_>) {
    let current = delta.after;
    let lines: Vec<&str> = current.added.split_inclusive('\n').collect();
    let start = current.new.start;
    let mut line = start;
    let runs = delta.runs();
    for (index, run) in runs.iter().map(Some).chain([None]).enumerate() {
        let until = run.map_or(start + lines.len(), |run| run.new.start);
        let kept = lines.get(line - start..until - start).unwrap_or_default();
        let head = if index == 0 { 0 } else { DELTA_CONTEXT };
        let tail = if run.is_some() { DELTA_CONTEXT } else { 0 };
        if kept.len() > head + tail + 1 {
            let before = kept.get(..head).unwrap_or_default().concat();
            render_lines(page, &before, &[], ' ');
            let hidden = kept.len() - head - tail;
            dim_line(page, "    ", format_args!("⋯ {hidden} lines as reviewed"));
            let after = kept.get(kept.len() - tail..).unwrap_or_default().concat();
            render_lines(page, &after, &[], ' ');
        } else {
            render_lines(page, &kept.concat(), &[], ' ');
        }
        if let Some(run) = run {
            let run = run.to_chunk();
            render_lines(page, &run.removed, &run.removed_highlights(), '-');
            render_lines(page, &run.added, &run.added_highlights(), '+');
            line = run.new.end();
        }
    }
}

/// The lines the same as reviewed that `cr show` prints before and after each change since a
/// review.
const DELTA_CONTEXT: usize = 3;

/// Writes the lines of a move's inner diff.
fn render_diff_lines(page: &mut Page, diff: &SideDiff) {
    for line in &diff.lines {
        let (styles, sign): (&[Style], _) = match line.kind {
            DiffLineKind::Same => (&[], ' '),
            DiffLineKind::Old => (&[Style::Red], '-'),
            DiffLineKind::New => (&[Style::Green], '+'),
        };
        page.styled(
            styles,
            format_args!("     {sign} {}{}", line.text, crlf_marker(line.ending)),
        );
        page.end_line();
        if line.ending == LineEnding::Missing {
            dim_line(page, "       ", NO_FINAL_NEWLINE);
        }
    }
}

/// Shown after a line that has no terminator, as `git diff` does.
const NO_FINAL_NEWLINE: &str = r"\ No newline at end of file";

/// Returns the visible marker for a CRLF terminator, so CRLF and LF lines never look alike.
fn crlf_marker(ending: LineEnding) -> &'static str {
    if ending == LineEnding::CrLf {
        "␍"
    } else {
        ""
    }
}

/// Writes the lines of one chunk side with `sign`, highlights, and line-ending markers.
fn render_lines(page: &mut Page, text: &str, highlights: &[Range<usize>], sign: char) {
    let (plain, highlighted): (&[Style], &[Style]) = match sign {
        '-' => (&[Style::Red], &[Style::Red, Style::Inverse]),
        '+' => (&[Style::Green], &[Style::Green, Style::Inverse]),
        _ => (&[], &[Style::Inverse]),
    };
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let SplitLine { content, ending } = split_line_ending(line);
        page.add("    ");
        page.styled(plain, sign);
        let mut position = 0;
        for range in highlights {
            let start = range.start.saturating_sub(offset).min(content.len());
            let end = range.end.saturating_sub(offset).min(content.len());
            if range.end <= offset || start >= end || start < position {
                continue;
            }
            let (Some(before), Some(changed)) =
                (content.get(position..start), content.get(start..end))
            else {
                continue;
            };
            page.styled(plain, before);
            page.styled(highlighted, changed);
            position = end;
        }
        let rest = content.get(position..).unwrap_or_default();
        page.styled(plain, format_args!("{rest}{}", crlf_marker(ending)));
        page.end_line();
        if ending == LineEnding::Missing {
            dim_line(page, "    ", NO_FINAL_NEWLINE);
        }
        offset += line.len();
    }
}

/// One unit in `cr show --json`.
#[derive(Serialize)]
pub struct UnitJson {
    /// The unit, qualified with the review's tag.
    id: Tagged<UnitId>,
    state: UnitState,
    /// Where the unit stands under the policy: its state, or approved automatically.
    standing: Standing,
    location: Location,
    /// `chunk`, or the file unit's kind such as `symlink` or `type`.
    kind: String,
    /// A file unit's full description; chunks carry their lines instead.
    description: Option<String>,
    /// The entry at the base: path, mode, object ID and symlink target.
    old: Option<EntrySide>,
    /// The entry at the head.
    new: Option<EntrySide>,
    removed: Option<String>,
    added: Option<String>,
    formatting_only: bool,
    moved: bool,
    noise: Option<NoiseCategory>,
    interdiff: Option<Interdiff>,
    notes: Vec<String>,
}

/// One step in `cr show --json`.
#[derive(Serialize)]
pub struct StepJson {
    title: String,
    why: String,
    kind: StepKind,
    units: Vec<UnitJson>,
}

/// The document `cr show --json` prints.
#[derive(Serialize)]
pub struct ShowJson<'a> {
    /// The review's key.
    review: &'a str,
    /// The review's tag, which qualifies the unit IDs.
    tag: ReviewTag,
    revision: u32,
    /// What the capture of the checkout this command recorded was of.
    #[serde(skip_serializing_if = "Option::is_none")]
    subject: Option<&'a Subject>,
    /// The paths that capture kept at their staged version, because a filter would have to run
    /// on them.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    filtered: &'a [String],
    title: Option<String>,
    steps: Vec<StepJson>,
    /// The notes that lost their unit, which no step has.
    outdated_notes: &'a [OutdatedNote],
    warnings: Vec<String>,
}

pub fn show_json<'a>(shown: &Shown<'a>) -> eyre::Result<ShowJson<'a>> {
    let Shown {
        key,
        view,
        parts,
        outdated_notes,
        recorded,
    } = *shown;
    let notes = view.notes();
    let steps = parts
        .steps
        .iter()
        .map(|step| {
            let units = step
                .units
                .iter()
                .map(|&unit| {
                    let record = view.unit(unit)?;
                    let file = view.file(unit)?;
                    let chunk = record.chunk();
                    let kind = match &record.kind {
                        UnitKind::Chunk(_) => "chunk".to_owned(),
                        UnitKind::File(kind) => serde_json::to_value(kind)?
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    };
                    Ok(UnitJson {
                        id: tagged(key, unit),
                        state: view.state(unit)?,
                        standing: view.standing(unit)?,
                        location: view.location(unit)?,
                        kind,
                        description: view.describe(unit)?,
                        old: file.old.clone(),
                        new: file.new.clone(),
                        removed: chunk.map(|chunk| chunk.removed.clone()),
                        added: chunk.map(|chunk| chunk.added.clone()),
                        formatting_only: record.formatting_only(),
                        moved: record.moved,
                        noise: view.noise(unit)?,
                        interdiff: view.interdiff(unit)?,
                        notes: notes
                            .iter()
                            .filter(|note| note.attached == NoteAttachment::Unit { unit })
                            .map(|note| note.text.clone())
                            .collect(),
                    })
                })
                .collect::<eyre::Result<Vec<_>>>()?;
            Ok(StepJson {
                title: step.title.clone(),
                why: step.why.clone(),
                kind: step.kind,
                units,
            })
        })
        .collect::<eyre::Result<Vec<_>>>()?;
    Ok(ShowJson {
        review: key.as_str(),
        tag: key.tag(),
        revision: view.number().get(),
        subject: recorded.and_then(|recorded| recorded.subject.as_deref()),
        filtered: recorded.map_or(&[], |recorded| recorded.filtered.as_slice()),
        title: parts.title.clone(),
        steps,
        outdated_notes,
        warnings: parts.warnings.clone(),
    })
}

/// The document `cr walkthrough show --json` prints: the partition, with unit IDs qualified
/// with the review's tag.
#[derive(Serialize)]
pub struct PartitionJson<'a> {
    review: &'a str,
    tag: ReviewTag,
    revision: RevisionNumber,
    title: Option<&'a str>,
    written_for: Option<RevisionNumber>,
    steps: Vec<PartitionStepJson<'a>>,
    warnings: &'a [String],
}

/// One step in `cr walkthrough show --json`.
#[derive(Serialize)]
pub struct PartitionStepJson<'a> {
    title: &'a str,
    why: &'a str,
    kind: StepKind,
    units: Vec<Tagged<UnitId>>,
}

pub fn partition_json<'a>(key: &'a ReviewKey, parts: &'a Partition) -> PartitionJson<'a> {
    PartitionJson {
        review: key.as_str(),
        tag: key.tag(),
        revision: parts.revision,
        title: parts.title.as_deref(),
        written_for: parts.written_for,
        steps: parts
            .steps
            .iter()
            .map(|step| PartitionStepJson {
                title: &step.title,
                why: &step.why,
                kind: step.kind,
                units: step.units.iter().map(|&unit| tagged(key, unit)).collect(),
            })
            .collect(),
        warnings: &parts.warnings,
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    fn rendered(text: &str, sign: char) -> String {
        let mut page = Page::new(false);
        render_lines(&mut page, text, &[], sign);
        page.text().to_owned()
    }

    /// A missing final newline and CRLF terminators get explicit markers, so changing only the
    /// line ending never renders as two identical lines, and lone carriage returns show.
    #[test]
    fn line_endings_are_visible() {
        assert_eq!(rendered("value\n", '-'), "    -value\n");
        assert_eq!(
            rendered("value", '+'),
            indoc! {"
                \x20   +value
                    \\ No newline at end of file
            "}
        );
        assert_eq!(rendered("value\r\n", '+'), "    +value␍\n");
        assert_eq!(rendered("value\r\r\n", '+'), "    +value^M␍\n");
    }
}
