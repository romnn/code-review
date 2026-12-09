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

/// The most cells of a file header's path that count against its room; past that, the path
/// truncates before the meter and counts make way.
const PATH_CELLS: f32 = 16.0;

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

/// The selected file's header: its change kind, path and details, and its line counts and
/// progress where they fit.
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
    /// In the file view, which has no hunk headers, the scopes around the selected hunk and
    /// what kind of change it is, after ` › `, as the buffer's header names the scopes around
    /// its cursor; it truncates from its start, so the innermost scope stays.
    pub scope: Option<Piece>,
    /// A rename, entry changes, what kind of change it is where the scope's tag does not say
    /// it, and why side by side shows unified, joined with ` · `.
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
/// When the room is narrow, the file's length makes way first, then the line counts, then the
/// meter; the path keeps some room and truncates from its start.
/// `meter_gap` is the gap inside the meter, between its bar and its counts.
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
    let section = match model.folder() {
        Some(folder) if model.rows.files.len() != 1 => {
            match model.hunk_section().filter(|_| model.mode == Mode::Diff) {
                Some(section) => section,
                None => return Some(folder_header(model, palette, folder, room, meter_gap)),
            }
        }
        _ => model.rows.files.first()?,
    };
    let (dir, name) = split_path(&section.path);
    let change = section.change.as_ref();
    // The meter counts units, so neither approving one change of a unit nor folding a unit
    // changes what it counts.
    let units = &section.units;
    let approved = approved_units(model, units);
    let Room { budget, cell, gap } = room;
    let text = |text: &str| float(display_width(text)) * cell;
    let added = format!("+{}", section.added);
    let removed = format!("−{}", section.removed);
    let (mut scopes, tag) = hunk_scope(model);
    let scope_text = |scopes: &[String], dropped: bool| {
        let mut parts: Vec<String> = Vec::new();
        if dropped {
            parts.push("…".to_owned());
        }
        parts.extend(scopes.iter().cloned());
        let mut said = if parts.is_empty() {
            String::new()
        } else {
            format!(" › {}", parts.join(" › "))
        };
        if let Some(tag) = &tag {
            said.push_str(if said.is_empty() { " › " } else { " · " });
            said.push_str(tag);
        }
        said
    };
    // The innermost scope keeps its room before the file's length, the line counts and the
    // meter, which make way for it.
    let innermost = scope_text(
        scopes.last().map_or(&[][..], std::slice::from_ref),
        scopes.len() > 1,
    );
    let lead = change.map_or(0.0, |_| cell + gap)
        + text(&section.path).min(cell * PATH_CELLS)
        + text(&innermost);
    let meter_room = meter_room(units.len(), room, meter_gap);
    let counts_room = gap + text(&added) + gap + text(&removed);
    let show_meter = lead + meter_room <= budget;
    let show_counts = show_meter && lead + meter_room + counts_room <= budget;
    let lines = section.lines.map(|lines| match lines {
        1 => "1 line".to_owned(),
        lines => format!("{lines} lines"),
    });
    // The file's length shows only beside the whole scope.
    let whole = lead - text(&innermost) + text(&scope_text(&scopes, false));
    let lines = lines.filter(|lines| {
        show_counts && whole + meter_room + counts_room + gap + text(lines) <= budget
    });
    // The path and the scope fit what the right side leaves: the directory's middle folders
    // shorten first, then the outer scopes make way, the innermost last; what still does not
    // fit, the front end truncates.
    let right = if show_meter { meter_room } else { 0.0 }
        + if show_counts { counts_room } else { 0.0 }
        + lines.as_ref().map_or(0.0, |lines| gap + text(lines));
    let left = budget - right - change.map_or(0.0, |_| cell + gap);
    let mut dir = dir.to_owned();
    let mut dropped = false;
    let needs = |dir: &str, scopes: &[String], dropped: bool| {
        text(dir) + text(name) + text(&scope_text(scopes, dropped))
    };
    if model.settings.shorten_chains && needs(&dir, &scopes, dropped) > left {
        dir = super::shorten_middle(&dir);
    }
    while scopes.len() > 1 && needs(&dir, &scopes, dropped) > left {
        scopes.remove(0);
        dropped = true;
    }
    let scope = scope_text(&scopes, dropped);
    // In a file all of one kind, such as reformatted only, the selected hunk's tag names the
    // file's kind too, so the details leave out what the tag already says.
    let tagged: Vec<&str> = tag.iter().flat_map(|tag| tag.split(" · ")).collect();
    let mut details = file_details(model, section);
    details.retain(|detail| !tagged.contains(&detail.as_str()));
    Some(FileHeader {
        kind: change.map(|change| {
            Piece::new(
                change.kind.letter().to_string(),
                palette.tone(change.tone()),
            )
            .weighted(Weight::Bold)
        }),
        dir: Piece::new(dir, palette.dim),
        name: Piece::new(name, palette.text).weighted(Weight::Bold),
        path: section.path.clone(),
        scope: (!scope.is_empty()).then(|| Piece::new(scope, palette.dim)),
        details: Piece::new(details.join(" · "), palette.faint),
        lines: lines.map(|lines| Piece::new(lines, palette.faint)),
        counts: show_counts.then(|| {
            [
                Piece::new(added, palette.added_sign),
                Piece::new(removed, palette.removed_sign),
            ]
        }),
        meter: show_meter.then(|| header_meter(model, palette, approved, units.len())),
    })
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

/// The header of a folder's diff of several files: the folder's path, how many files it shows,
/// and the line counts and the meter over all of their units, where they fit.
fn folder_header(
    model: &Model,
    palette: &Palette,
    folder: &str,
    room: Room,
    meter_gap: f32,
) -> FileHeader {
    let (dir, name) = split_path(folder.trim_end_matches('/'));
    let name = format!("{name}/");
    let sections = &model.rows.files;
    let units: Vec<_> = sections
        .iter()
        .flat_map(|section| section.units.iter().copied())
        .collect();
    let approved = model
        .view()
        .map(|view| {
            state::badges(&view, &units, &model.pending)
                .into_iter()
                .filter(|&badge| state::is_approved(badge))
                .count()
        })
        .unwrap_or(0);
    let added = format!(
        "+{}",
        sections.iter().map(|section| section.added).sum::<usize>()
    );
    let removed = format!(
        "−{}",
        sections
            .iter()
            .map(|section| section.removed)
            .sum::<usize>()
    );
    let Room { budget, cell, gap } = room;
    let text = |text: &str| float(display_width(text)) * cell;
    let lead = text(folder).min(cell * PATH_CELLS);
    let meter_room = meter_room(units.len(), room, meter_gap);
    let counts_room = gap + text(&added) + gap + text(&removed);
    let show_meter = lead + meter_room <= budget;
    let show_counts = show_meter && lead + meter_room + counts_room <= budget;
    let path = format!("{dir}{name}");
    let mut dir = dir.to_owned();
    let right =
        if show_meter { meter_room } else { 0.0 } + if show_counts { counts_room } else { 0.0 };
    if model.settings.shorten_chains && text(&dir) + text(&name) > budget - right {
        dir = super::shorten_middle(&dir);
    }
    FileHeader {
        kind: None,
        dir: Piece::new(dir, palette.dim),
        name: Piece::new(name, palette.text).weighted(Weight::Bold),
        path,
        scope: None,
        details: Piece::new(crate::model::plural(sections.len(), "file"), palette.faint),
        lines: None,
        counts: show_counts.then(|| {
            [
                Piece::new(added, palette.added_sign),
                Piece::new(removed, palette.removed_sign),
            ]
        }),
        meter: show_meter.then(|| header_meter(model, palette, approved, units.len())),
    }
}

/// The selected hunk's scopes, outermost first, and label for the file header, in either view:
/// a hunk has a header row of its own only while folded or tagged.
fn hunk_scope(model: &Model) -> (Vec<String>, Option<String>) {
    let Some(note) = model
        .hunk()
        .and_then(|hunk| model.rows.hunk_notes.get(hunk))
    else {
        return (Vec::new(), None);
    };
    let scopes = note
        .scope
        .as_deref()
        .map(|scope| scope.split(" › ").map(str::to_owned).collect())
        .unwrap_or_default();
    (scopes, note.tag.clone())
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
        Phase::Ready if model.rows.rows.is_empty() => empty_card(model, palette),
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
}
