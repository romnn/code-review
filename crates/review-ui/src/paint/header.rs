//! The headers over the diff and the buffer, the progress meter, and the diff's loading, empty
//! and error states.

use review_core::UnitId;
use review_core::analysis::FileUnit;

use crate::images::Version;

use super::display::display_width;
use super::{Bar, Palette, Piece, Room, Weight, split_path};
use crate::config::DiffLayout;
use crate::model::buffer::Origin;
use crate::model::{Mode, Model, Phase, Replaced};
use crate::rows::FileSection;
use crate::scroll::float;
use crate::state;

/// The cells of a progress meter's bar.
pub const METER_BAR_CELLS: f32 = 5.0;

/// The rows of the diff's file header: the path on the first, with the file's length, line
/// counts and meter at the right, and what the selected hunk is in on the second. It never
/// takes more or fewer, so the diff under it keeps its place as files and hunks come and go.
pub const FILE_HEADER_ROWS: u16 = 2;

/// A reviewed/total meter: a short bar and the counts, padded to the width of `total/total` so
/// it never shifts as numbers change.
#[derive(Debug, Clone, PartialEq)]
pub struct Meter {
    /// The bar, [`METER_BAR_CELLS`] cells wide.
    pub bar: Bar,
    /// The counts, `reviewed/total`, padded on the left.
    pub counts: Piece,
}

/// The place of a meter of `total` while the review state is checked, when nothing counts: a
/// bar in no color and counts of spaces, as wide as the meter that takes its place, so nothing
/// beside it moves when the review is verified.
fn checking_meter(palette: &Palette, total: usize) -> Meter {
    let none = palette.surface.alpha(0.0);
    Meter {
        bar: Bar {
            fraction: 0.0,
            fill: none,
            auto: 0.0,
            auto_fill: none,
            track: none,
        },
        counts: Piece::new(" ".repeat(format!("{total}/{total}").len()), palette.dim),
    }
}

/// The meter of `reviewed` of `total`.
#[must_use]
pub fn meter(palette: &Palette, reviewed: usize, total: usize) -> Meter {
    let fraction = if total == 0 {
        0.0
    } else {
        float(reviewed) / float(total)
    };
    let counts = format!("{total}/{total}").len();
    let fill = if reviewed == total && total > 0 {
        palette.accepted
    } else {
        palette.accent
    };
    Meter {
        bar: Bar {
            fraction,
            fill,
            auto: 0.0,
            auto_fill: fill,
            track: palette.hairline,
        },
        counts: Piece::new(
            format!("{:>counts$}", format!("{reviewed}/{total}")),
            palette.dim,
        ),
    }
}

/// The width a meter of `total` takes with cells `cell` wide and `gap` between its bar and its
/// counts, in the caller's unit; the bar's width is rounded to whole units.
#[must_use]
pub fn meter_width(total: usize, cell: f32, gap: f32) -> f32 {
    let counts = format!("{total}/{total}").len();
    (cell * METER_BAR_CELLS).round() + gap + float(counts) * cell
}

/// The selected file's header: on its first row its change kind, path, line counts and
/// progress where they fit, and on its second the selected hunk's scopes and the file's
/// details.
#[derive(Debug, Clone, PartialEq)]
pub struct FileHeader {
    /// The change kind's letter, in bold and colored by kind.
    pub kind: Option<Piece>,
    /// The path's directory, with its final `/`; it truncates from its start.
    pub dir: Piece,
    /// The file name, in bold.
    pub name: Piece,
    /// The path whole, which `dir` and `name` stand for together even where the directory
    /// shows shortened; a front end hands it over with the row, so a double click on the path
    /// copies it.
    pub path: String,
    /// On the second row, the scopes around the selected hunk, as the buffer's header names the
    /// scopes around its cursor, the outer ones making way to `… ›` where they do not fit,
    /// and what kind of change it is after ` · `; it truncates from its start, so the
    /// innermost scope and the kind stay.
    pub scope: Option<Piece>,
    /// On the second row after the scopes, a rename, entry changes, what kind of change it is
    /// where the scope's tag does not say it, and why side by side shows unified, joined with
    /// ` · `.
    pub details: Piece,
    /// The file's length, such as `142 lines`, before the line counts, when it fits.
    pub lines: Option<Piece>,
    /// The added and removed line counts, `+12` and `−3`, when they fit.
    pub counts: Option<[Piece; 2]>,
    /// The hunks approved of the file's, when it fits; blank while the review state is
    /// checked, so the parts beside it keep their place once it counts.
    pub meter: Option<Meter>,
}

/// How many of `units` are approved, pending marks included.
fn approved_units(model: &Model, units: &[UnitId]) -> usize {
    model
        .view()
        .map(|view| {
            state::badges(&view, units, &model.pending)
                .into_iter()
                .filter(|&badge| state::is_approved(badge))
                .count()
        })
        .unwrap_or(0)
}

/// The selected file's header, with the parts that fit `room`, or `None` with no file
/// selected; [`no_file`] says so in [`Palette::faint`].
///
/// The path comes first: when the room is narrow, the file's length makes way, then the line
/// counts, then the meter, then the change kind, and only a path too long for its row alone
/// shortens its folders and truncates. `meter_gap` is the gap inside the meter, between its
/// bar and its counts.
#[must_use]
pub fn file_header(
    model: &Model,
    palette: &Palette,
    room: Room,
    meter_gap: f32,
) -> Option<FileHeader> {
    // A folder's diff names the folder while the tree has the keys, and the cursor's file
    // once the diff has them. A folder of one file shows that file's header, as
    // the file's own diff does. While an offloaded layout has not landed yet, keep the header
    // blank rather than reporting zero files or no selection.
    if model.rows.files.is_empty() {
        return None;
    }
    let (shown, context) = match model.folder() {
        Some(folder) if model.rows.files.len() != 1 => {
            match model.hunk_section().filter(|_| model.mode == Mode::Diff) {
                Some(section) => (Shown::File(section), hunk_context(model)),
                None => (Shown::Folder(folder), Context::default()),
            }
        }
        _ => (Shown::File(model.rows.files.first()?), hunk_context(model)),
    };
    let said = said(model, shown);
    let row = path_row(&said, room, meter_gap, model.settings.shorten_chains);
    let scope = scope_row(context, row.under, room);
    let details = said.details(context.tag).collect::<Vec<_>>().join(LABEL);
    let path = match shown {
        Shown::File(section) => section.path.clone(),
        Shown::Folder(_) => format!("{}{}", said.dir, said.name),
    };
    let Said {
        change,
        name,
        lines,
        counts: [added, removed],
        approved,
        units,
        ..
    } = said;
    Some(FileHeader {
        kind: change.filter(|_| row.kind).map(|(letter, tone)| {
            Piece::new(letter.to_string(), palette.tone(tone)).weighted(Weight::Bold)
        }),
        dir: Piece::new(row.dir, palette.dim),
        name: Piece::new(name, palette.text).weighted(Weight::Bold),
        path,
        scope: (!scope.is_empty()).then(|| Piece::new(scope, palette.dim)),
        details: Piece::new(details, palette.faint),
        lines: lines
            .filter(|_| row.lines)
            .map(|lines| Piece::new(lines, palette.faint)),
        counts: row.counts.then(|| {
            [
                Piece::new(added, palette.added_sign),
                Piece::new(removed, palette.removed_sign),
            ]
        }),
        meter: row.meter.then(|| header_meter(model, palette, approved, units)),
    })
}

/// Between scopes.
const SCOPE: &str = " › ";

/// Between the scopes and the tag, and between details.
const LABEL: &str = " · ";

/// The detail of a file whose highlighting ran out of [`crate::syntax::BUDGET`] on a version
/// its diff shows, which left the breadcrumbs empty or some of its lines plain.
pub(crate) const HIGHLIGHTING_STOPPED: &str = "highlighting stopped early: CPU budget";

/// What a file header shows: a file or a folder.
#[derive(Clone, Copy)]
enum Shown<'a> {
    File(&'a FileSection),
    Folder(&'a str),
}

/// The selected hunk's context: its scopes, outermost first, joined with [`SCOPE`] as its note
/// says them, and its tag.
#[derive(Debug, Clone, Copy, Default)]
struct Context<'a> {
    scopes: &'a str,
    tag: Option<&'a str>,
}

impl<'a> Context<'a> {
    fn of(note: &'a crate::rows::Note) -> Self {
        Self {
            scopes: note.scope.as_deref().unwrap_or_default(),
            tag: note.tag.as_deref(),
        }
    }

    fn scopes(self) -> impl Iterator<Item = &'a str> {
        self.scopes.split(SCOPE).filter(|scope| !scope.is_empty())
    }
}

/// The selected hunk's context, in either view: a hunk has a header row of its own only while
/// its code shows, tagged and alone in its display hunk, and a folded one only its fold row.
fn hunk_context(model: &Model) -> Context<'_> {
    model
        .hunk()
        .and_then(|hunk| model.rows.hunk_notes.get(hunk))
        .map(Context::of)
        .unwrap_or_default()
}

/// What a header says of a file or a folder, before the selected hunk's context.
struct Said {
    change: Option<(char, review_core::FileTone)>,
    dir: String,
    name: String,
    /// The details, apart.
    details: Vec<String>,
    lines: Option<String>,
    counts: [String; 2],
    /// How many of the units it covers are approved, and how many it covers, for its meter.
    approved: usize,
    units: usize,
}

impl Said {
    /// The details beside a hunk tagged `tag`: in a file all of one kind, such as reformatted
    /// only, the tag names the file's kind too, so the details leave out what it says.
    fn details<'s>(&'s self, tag: Option<&'s str>) -> impl Iterator<Item = &'s str> {
        self.details
            .iter()
            .map(String::as_str)
            .filter(move |detail| {
                !tag.is_some_and(|tag| tag.split(LABEL).any(|named| named == *detail))
            })
    }
}

/// What a header says of `shown`.
fn said(model: &Model, shown: Shown<'_>) -> Said {
    let counts = |added: usize, removed: usize| [format!("+{added}"), format!("−{removed}")];
    let (approved, units) = approval(model, shown);
    match shown {
        Shown::File(section) => {
            let (dir, name) = split_path(&section.path);
            let lines = section.lines.map(|lines| match lines {
                1 => "1 line".to_owned(),
                lines => format!("{lines} lines"),
            });
            let counts = counts(section.added, section.removed);
            Said {
                change: section
                    .change
                    .as_ref()
                    .map(|change| (change.kind.letter(), change.tone())),
                dir: dir.to_owned(),
                name: name.to_owned(),
                details: file_details(model, section),
                lines,
                counts,
                approved,
                units,
            }
        }
        Shown::Folder(folder) => {
            let (dir, name) = split_path(folder.trim_end_matches('/'));
            let sections = &model.rows.files;
            let sum = |count: fn(&FileSection) -> usize| sections.iter().map(count).sum::<usize>();
            let counts = counts(sum(|section| section.added), sum(|section| section.removed));
            Said {
                change: None,
                dir: dir.to_owned(),
                name: format!("{name}/"),
                details: vec![crate::model::plural(sections.len(), "file")],
                lines: None,
                counts,
                approved,
                units,
            }
        }
    }
}

/// How many of the units `shown` covers are approved, and how many it covers.
fn approval(model: &Model, shown: Shown<'_>) -> (usize, usize) {
    match shown {
        Shown::File(section) => (approved_units(model, &section.units), section.units.len()),
        Shown::Folder(_) => {
            let units: Vec<_> = model
                .rows
                .files
                .iter()
                .flat_map(|section| section.units.iter().copied())
                .collect();
            (approved_units(model, &units), units.len())
        }
    }
}

/// The path's row of a header: what shows there with the path, and the room around it.
struct PathRow {
    /// Whether the change kind shows before the path.
    kind: bool,
    /// The path's directory, its middle folders shortened where the path is too long for the
    /// row.
    dir: String,
    /// Whether the file's length shows.
    lines: bool,
    /// Whether the counts show.
    counts: bool,
    /// Whether the meter shows.
    meter: bool,
    /// The width of the second row, which starts where the path does.
    under: f32,
}

/// Lays out the path's row of `said` in `room`, with `meter_gap` inside the meter: the file's
/// length makes way for the path first, then the counts, then the meter; then the kind, where
/// the path fits without it.
fn path_row(said: &Said, room: Room, meter_gap: f32, shorten: bool) -> PathRow {
    let Room { budget, cell, gap } = room;
    let text = |text: &str| float(display_width(text)) * cell;
    let kind_room = if said.change.is_some() {
        cell + gap
    } else {
        0.0
    };
    let path = text(&said.dir) + text(&said.name);
    // Each part at the right with the gap before it.
    let [added, removed] = &said.counts;
    let length = said.lines.as_deref().map_or(0.0, |lines| gap + text(lines));
    let counts = gap + text(added) + gap + text(removed);
    let meter = meter_room(said.units, room, meter_gap);
    let fits = |right: f32| kind_room + path + right <= budget;
    let lines = said.lines.is_some() && fits(length + counts + meter);
    let (counts_shown, meter_shown) = (fits(counts + meter), fits(meter));
    let width = |shown: bool, width: f32| if shown { width } else { 0.0 };
    let right = width(lines, length) + width(counts_shown, counts) + width(meter_shown, meter);
    let kind =
        said.change.is_some() && (kind_room + path + right <= budget || path + right > budget);
    let kind_room = if kind { kind_room } else { 0.0 };
    let left = budget - right - kind_room;
    let dir = if shorten && path > left {
        super::shorten_middle(&said.dir)
    } else {
        said.dir.clone()
    };
    PathRow {
        kind,
        dir,
        lines,
        counts: counts_shown,
        meter: meter_shown,
        under: budget - kind_room,
    }
}

/// The selected hunk's scopes and tag as the second row says them in `width`: the outer scopes
/// make way to `… ›`, outermost first, while the rest and the tag do not fit, and `… ›` too
/// where they fit only without it; empty with neither.
fn scope_row(context: Context<'_>, width: f32, room: Room) -> String {
    let scopes: Vec<&str> = context.scopes().collect();
    let said = |dropped: usize, prefixed: bool| {
        let joined = prefixed
            .then_some("…")
            .into_iter()
            .chain(scopes.iter().skip(dropped).copied())
            .collect::<Vec<_>>()
            .join(SCOPE);
        match context.tag {
            Some(tag) if joined.is_empty() => tag.to_owned(),
            Some(tag) => format!("{joined}{LABEL}{tag}"),
            None => joined,
        }
    };
    let fits = |said: &str| float(display_width(said)) * room.cell <= width;
    let mut dropped = 0;
    while dropped + 1 < scopes.len() && !fits(&said(dropped, dropped > 0)) {
        dropped += 1;
    }
    let prefixed = dropped > 0 && (fits(&said(dropped, true)) || !fits(&said(dropped, false)));
    said(dropped, prefixed)
}

/// The meter of a header over `units` units, `approved` of them approved, or its place while
/// the review state is checked.
fn header_meter(model: &Model, palette: &Palette, approved: usize, units: usize) -> Meter {
    if model.view().is_some() {
        meter(palette, approved, units)
    } else {
        checking_meter(palette, units)
    }
}

/// The room the meter of `units` takes, its place while the review state is checked included.
fn meter_room(units: usize, room: Room, meter_gap: f32) -> f32 {
    room.gap + meter_width(units, room.cell, meter_gap)
}

/// What the file header says with no file selected: that no file is, once the review shows;
/// nothing before, while the changes of the last recorded revision are read, or while a selected
/// file or folder waits for its offloaded layout.
#[must_use]
pub fn no_file(model: &Model) -> &'static str {
    let reading = model.checking().is_some_and(|checking| !checking.changes);
    let waiting = model.selected.is_some() || model.folder().is_some();
    if matches!(model.phase, Phase::Ready) && !reading && !waiting {
        "No file selected"
    } else {
        ""
    }
}

/// The format of the selected file's versions as images, such as `PNG`, once its comparison
/// decoded or sized one, the head's before the base's; `None` for a PDF's pages.
fn image_format(model: &Model) -> Option<String> {
    let compared = model
        .comparison()
        .filter(|compared| compared.pair.page.is_none())?;
    let comparison = &compared.comparison;
    [&comparison.head, &comparison.base]
        .into_iter()
        .find_map(|version| match version {
            Version::Image(picture) => Some(picture.size.format.clone()),
            Version::TooManyPixels(size) => Some(size.format.clone()),
            _ => None,
        })
}

/// What the file header says about `section` after its path: a rename, entry changes, what
/// kind of change it is, and why side by side shows unified.
fn file_details(model: &Model, section: &FileSection) -> Vec<String> {
    let mut details: Vec<String> = Vec::new();
    if let Some(old) = &section.old_path {
        details.push(format!("renamed from {old}"));
    }
    if let Some(change) = &section.change {
        // A PDF whose pages were read is a PDF, and an image its comparison decoded is its
        // format, whatever unit its bytes made it.
        let format = image_format(model);
        details.extend(change.entry_changes.iter().map(|unit| match unit {
            FileUnit::Binary | FileUnit::NotUtf8 | FileUnit::Oversized if model.shows_pdf() => {
                "PDF".to_owned()
            }
            FileUnit::Binary | FileUnit::NotUtf8 | FileUnit::Oversized if format.is_some() => {
                format.clone().unwrap_or_default()
            }
            unit => format!("{unit:?}").to_lowercase(),
        }));
        if change.formatting_only {
            details.push("reformatted only".to_owned());
        }
        if let Some(noise) = change.noise {
            details.push(noise.name().to_owned());
        }
        if change.moves {
            details.push("moved code".to_owned());
        }
    }
    if model.look().layout == DiffLayout::SideBySide && !model.side_by_side() {
        details.push("unified · too narrow for side by side".to_owned());
    }
    if model.shows_data() {
        details.push("data view".to_owned());
    } else if let Some(why) = model.data_fallback() {
        details.push(format!("no data view: {why}"));
    }
    if model
        .folds
        .syntax
        .get(&section.path)
        .is_some_and(|syntax| syntax.out_of_time())
    {
        details.push(HIGHLIGHTING_STOPPED.to_owned());
    }
    details
}

/// The buffer's header: the file and the scopes around the cursor, where the text comes from,
/// and the cursor's place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferHeader {
    /// The file's path, in bold.
    pub title: Piece,
    /// The scopes around the cursor, after ` › `, so they stay in view as the buffer scrolls.
    pub scope: Option<Piece>,
    /// Where the text comes from, such as `whole file, read-only`.
    pub origin: Piece,
    /// The cursor's line and column, such as `12:5`.
    pub cursor: Piece,
}

/// The open buffer's header.
#[must_use]
pub fn buffer_header(model: &Model, palette: &Palette) -> Option<BufferHeader> {
    let buffer = model.buffer.as_ref()?;
    let origin = match &buffer.origin {
        Origin::Review(_) => "whole file, read-only",
        Origin::Definition(_) if buffer.previous.is_some() => "definition, read-only · Ctrl+O back",
        Origin::Definition(_) => "definition, read-only",
        Origin::Head(_) => "not changed in this review, read-only",
    };
    Some(BufferHeader {
        title: Piece::new(buffer.title(), palette.text).weighted(Weight::Bold),
        scope: buffer
            .scope()
            .map(|scope| Piece::new(format!(" › {scope}"), palette.dim)),
        origin: Piece::new(origin, palette.faint),
        cursor: Piece::new(
            format!("{}:{}", buffer.cursor.row + 1, buffer.cursor.col + 1),
            palette.dim,
        ),
    })
}

/// A card in the middle of the diff for its loading, empty and error states.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateCard {
    /// What is going on, semibold.
    pub title: Piece,
    /// More about it.
    pub detail: Piece,
}

/// The diff's error or empty state, when it is in one.
///
/// Nothing shows while the review opens or the last recorded revision's changes are read: the
/// panes stay empty until what they show lands, and the status line says what goes on.
#[must_use]
pub fn diff_state(model: &Model, palette: &Palette) -> Option<StateCard> {
    match &model.phase {
        Phase::Failed(err) => Some(StateCard {
            title: Piece::new("Couldn't open this review", palette.text).weighted(Weight::Semibold),
            detail: Piece::new(err.clone(), palette.error),
        }),
        Phase::Ready if model.rows.is_empty() => empty_card(model, palette),
        Phase::Loading | Phase::Ready => None,
    }
}

/// The diff's card while it shows no rows: why there is nothing to review in a view without
/// files, else that a file is to be picked; none while the selected file's changes or text
/// are read.
fn empty_card(model: &Model, palette: &Palette) -> Option<StateCard> {
    let card = |title: &str, detail: String| {
        Some(StateCard {
            title: Piece::new(title, palette.text).weighted(Weight::Semibold),
            detail: Piece::new(detail, palette.dim),
        })
    };
    match model.replaced() {
        Some(Replaced::Clone) => {
            return card(
                "This checkout was replaced",
                "Another clone is at this path now; reopen cr to review it.".to_owned(),
            );
        }
        Some(Replaced::Log) => {
            return card(
                "This review's event log was replaced",
                "Another log took its place; reopen cr to review it.".to_owned(),
            );
        }
        None => {}
    }
    // Until the review state is checked, nothing says there is nothing to review.
    if model.checking().is_some() {
        return None;
    }
    let live = model.live_state();
    let files = model
        .tree
        .iter()
        .any(|node| node.kind == review_core::tree::NodeKind::File);
    if files {
        // A selected file or folder without rows waits for its changes, text or background
        // layout, which show once they land.
        if model.selected.is_some() || model.folder().is_some() {
            return None;
        }
        // The filters may leave no file to show.
        let (title, detail) = match (model.filter_query(), model.needs_review()) {
            _ if !model.visible_tree().is_empty() => {
                ("Nothing to show", "Pick a file on the left.")
            }
            (Some(_), true) => (
                "No files match the filters",
                "Esc clears the / filter, and O shows every file.",
            ),
            (Some(_), false) => ("No files match the filter", "Esc clears it."),
            (None, true) => (
                "No files need review",
                "Every file is approved; O shows them all.",
            ),
            (None, false) => ("Nothing to show", "Pick a file on the left."),
        };
        return card(title, detail.to_owned());
    }
    let record = model.view().and_then(|view| view.record().cloned());
    let detail = match (live.and_then(|live| live.subject), record) {
        (Some(subject), Some(record)) => subject.nothing_to_review(&record.base, &record.head),
        _ => "Nothing to review.".to_owned(),
    };
    card("Nothing to review", detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The meter's counts are padded to the widest they get, so its width never changes as
    /// hunks are approved.
    #[test]
    fn meters_keep_their_width() {
        assert_eq!(meter_width(12, 10.0, 8.0), 50.0 + 8.0 + 50.0);
        assert_eq!(meter_width(12, 1.0, 1.0), 5.0 + 1.0 + 5.0);
    }

    /// A header of a 30-cell path with a kind and `details`, and at its right, in cells of one
    /// and with gaps of one, a 9-cell length, 9 cells of counts and a 10-cell meter, gaps
    /// included.
    fn said(details: &[&str]) -> Said {
        Said {
            change: Some(('M', review_core::FileTone::Modified)),
            dir: "packages/runtime/src/".to_owned(),
            name: "fields.rs".to_owned(),
            details: details.iter().map(|&detail| detail.to_owned()).collect(),
            lines: Some("56 lines".to_owned()),
            counts: ["+11".to_owned(), "-999".to_owned()],
            approved: 0,
            units: 5,
        }
    }


    fn room(budget: f32) -> Room {
        Room {
            budget,
            cell: 1.0,
            gap: 1.0,
        }
    }

    /// The parts at the right make way for the path in order, the file's length, the counts,
    /// then the meter; then the kind, and only a path too long for its row alone shortens.
    #[test]
    fn the_path_keeps_its_row_before_anything_else() {
        let said = said(&[]);
        let shown = |budget: f32| {
            let row = path_row(&said, room(budget), 1.0, true);
            (row.lines, row.counts, row.meter, row.kind, row.dir)
        };
        let whole = || "packages/runtime/src/".to_owned();
        // The kind takes 2 cells, the path 30.
        assert_eq!(shown(60.0), (true, true, true, true, whole()));
        assert_eq!(shown(59.0), (false, true, true, true, whole()));
        assert_eq!(shown(51.0), (false, true, true, true, whole()));
        assert_eq!(shown(50.0), (false, false, true, true, whole()));
        assert_eq!(shown(42.0), (false, false, true, true, whole()));
        assert_eq!(shown(41.0), (false, false, false, true, whole()));
        assert_eq!(shown(32.0), (false, false, false, true, whole()));
        assert_eq!(shown(31.0), (false, false, false, false, whole()));
        assert_eq!(shown(30.0), (false, false, false, false, whole()));
        let short = (false, false, false, true, "packages/r/src/".to_owned());
        assert_eq!(shown(29.0), short);
    }

    /// The second row names the selected hunk's scopes and tag: the outer scopes make way to
    /// `… ›` where they do not fit with the rest, and `… ›` too where the innermost fits only
    /// without it.
    #[test]
    fn the_second_row_keeps_the_innermost_scope_and_the_tag() {
        let context = |scopes, tag| Context { scopes, tag };
        let row = |context, width: f32| scope_row(context, width, room(0.0));
        let scoped = context("impl Search › fn wider_search", None);
        assert_eq!(row(scoped, 29.0), "impl Search › fn wider_search");
        assert_eq!(row(scoped, 28.0), "… › fn wider_search");
        assert_eq!(row(scoped, 18.0), "fn wider_search");
        let tagged = context("impl Search › fn wider_search", Some("auto-approved"));
        assert_eq!(
            row(tagged, 45.0),
            "impl Search › fn wider_search · auto-approved"
        );
        assert_eq!(row(tagged, 44.0), "… › fn wider_search · auto-approved");
        assert_eq!(row(context("", Some("changed")), 1.0), "changed");
        assert_eq!(row(Context::default(), 10.0), "");
    }

    /// The path counts the cells it shows in: a wide character takes two.
    #[test]
    fn a_wide_path_counts_its_cells() {
        let said = Said {
            dir: "文書/".to_owned(),
            name: "設計.md".to_owned(),
            ..said(&[])
        };
        let kind = |budget: f32| path_row(&said, room(budget), 1.0, true).kind;
        assert!(
            kind(44.0),
            "the kind, the 12-cell path and the 28 at the right fit 44 cells"
        );
        assert!(!kind(13.0), "13 cells hold the path without the kind");
    }
}
