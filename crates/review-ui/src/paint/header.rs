//! The headers over the diff and the buffer, the progress meter, and the diff's loading, empty
//! and error states.

use review_core::UnitId;
use review_core::analysis::FileUnit;

use crate::images::Version;

use super::display::display_width;
use super::fit::{Cut, fit};
use super::{Bar, Palette, Piece, Room, Weight, split_path};
use crate::config::DiffLayout;
use crate::model::buffer::Origin;
use crate::model::{Mode, Model, Phase, Replaced};
use crate::rows::{Badge, FileSection};
use crate::scroll::float;
use crate::state;

/// The cells of a progress meter's bar.
pub const METER_BAR_CELLS: f32 = 5.0;

/// The rows of the diff's file header: the path on the first, with the file's length, line
/// counts and meter at the right, and on the second what the selected hunk is in, under the
/// path, and its status at the right. It never takes more or fewer, so the diff under it keeps
/// its place as files and hunks come and go.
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

/// The header of the file at the top of the diff: on its first row its change kind, path, line
/// counts and progress where they fit, and on its second the selected hunk's scopes under the
/// path and the status, what kind of change the hunk is and the file's details, at the right.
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
    /// On the second row from under the path, one piece after another: the scopes around the
    /// selected hunk, as the buffer's header names the scopes around its cursor, the outer
    /// ones faint and the innermost in the text's color, with a faint ` › ` piece between two;
    /// see [`file_header`] for what makes way.
    /// They fit their room as they are, each measured as a front end draws it, so it draws
    /// them, each on its own, without cutting them.
    pub context: Vec<Piece>,
    /// On the second row, one piece after another, ending where the room [`file_header`] fits
    /// it to ends: the selected hunk's review status, then a rename, entry changes, what kind
    /// of change the file is where the hunk's tag does not say it, and why side by side shows
    /// unified, each in italics in the color of what it means, with faint ` · ` pieces between
    /// them.
    /// They fit their room as they are, two gaps apart from the scopes where both show.
    pub status: Vec<Piece>,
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

/// The header of the file whose code is at the top of the diff, with the parts that fit
/// `room`, or `None` with no file selected; [`no_file`] says so in [`Palette::faint`].
///
/// In a folder's diff that is the file of the topmost row in view, whichever pane has the
/// keys, so code whose own file header scrolled off above still says which file it is in.
/// The second row tells of the hunk selected for the reviewer while the diff has the keys,
/// wherever it is: where it is in another file, it names that file's path within the folder
/// before the hunk's status, and that file's details follow, without the hunk's scopes. While
/// the tree has the keys, it tells of the file at the top alone.
///
/// On the first row the path comes first: when the room is narrow, the file's length makes
/// way, then the line counts, then the meter, then the change kind, and only a path too long
/// for its row alone shortens its folders and truncates. `meter_gap` is the gap inside the
/// meter, between its bar and its counts.
///
/// The second row runs from under the path to `reserved` short of the room's end, the width
/// a front end draws there itself, its gap included. It is fitted here once, each of its pieces
/// measured by `width` as the front end draws it, and its pieces come back final:
///
/// Where the row runs short, its pieces make way by one list of ranks ([`Rank`]), the last
/// first, each cut where enough of it stays and dropped otherwise:
///
/// 1. the hunk's file where the header names another, which its status is about;
/// 2. what the hunk's review status asks of the reviewer, such as `shown whole`;
/// 3. what kind of change the hunk is, or why it needs review, such as `no sure match to
///    revision 54`;
/// 4. why side by side shows unified, `unified` before its reason;
/// 5. the scopes, the innermost before the outer ones;
/// 6. the file's other details, in their order.
///
/// The scopes and the status keep two gaps apart where both show.
#[must_use]
pub fn file_header(
    model: &Model,
    palette: &Palette,
    room: Room,
    meter_gap: f32,
    reserved: f32,
    width: impl Fn(&Piece) -> f32,
) -> Option<FileHeader> {
    // While an offloaded layout has not landed yet, the header stays blank rather than
    // reporting zero files or no selection.
    let section = model.rows.files.get(model.top_file()?)?;
    // The second row tells of the hunk selected for the reviewer, while the diff has the
    // keys, wherever the hunk is: where it is not in the file at the top, it names the hunk's
    // file without the scopes, which would read as that file's.
    let selected = model.hunk().filter(|_| model.mode == Mode::Diff);
    let (about, context) = match selected.and(model.hunk_section()) {
        None => (section, Context::default()),
        Some(hunk) if hunk.path == section.path => (section, hunk_context(model)),
        Some(hunk) => {
            let context = Context {
                scopes: "",
                file: Some(in_folder(model, &hunk.path)),
                ..hunk_context(model)
            };
            (hunk, context)
        }
    };
    let said = said(model, palette, section, about, &width);
    let row = path_row(&said, room, meter_gap, model.settings.shorten_chains);
    let second = Room {
        budget: row.under - reserved,
        ..room
    };
    let SecondRow { context, status } = second_row(palette, &said, &context, second, &width);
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
        path: section.path.clone(),
        context,
        status,
        lines: lines
            .filter(|_| row.lines)
            .map(|lines| Piece::new(lines, palette.faint)),
        counts: row.counts.then(|| {
            [
                Piece::new(added, palette.added_sign),
                Piece::new(removed, palette.removed_sign),
            ]
        }),
        meter: row
            .meter
            .then(|| header_meter(model, palette, approved, units)),
    })
}

/// `path` within the folder whose diff shows, which tells apart files of one name in its
/// subfolders.
fn in_folder<'a>(model: &Model, path: &'a str) -> &'a str {
    model
        .folder()
        .and_then(|folder| path.strip_prefix(folder)?.strip_prefix('/'))
        .unwrap_or(path)
}

/// Between scopes.
const SCOPE: &str = " › ";

/// Between the scopes and the tag, and between details.
const LABEL: &str = " · ";

/// The detail of a file whose highlighting ran out of [`crate::syntax::BUDGET`] on a version
/// its diff shows, which left the breadcrumbs empty or some of its lines plain.
pub(crate) const HIGHLIGHTING_STOPPED: &str = "highlighting stopped early: CPU budget";

/// The selected hunk's context: its scopes, outermost first, joined with [`SCOPE`] as its note
/// says them, its tag, and its review state's badge; and its file's path within the folder,
/// where the header names another file.
#[derive(Debug, Clone, Default)]
struct Context<'a> {
    scopes: &'a str,
    tag: Option<String>,
    badge: Option<Badge>,
    file: Option<&'a str>,
}

impl<'a> Context<'a> {
    /// The context of a hunk whose header says `note`, at review state `badge`.
    fn of(note: &'a crate::rows::Note, badge: Option<Badge>) -> Self {
        Self {
            scopes: note.scope.as_deref().unwrap_or_default(),
            tag: note.header_tag(badge),
            badge,
            file: None,
        }
    }

    fn scopes(&self) -> impl Iterator<Item = &'a str> + use<'a> {
        self.scopes.split(SCOPE).filter(|scope| !scope.is_empty())
    }
}

/// The selected hunk's context, in either view: a hunk has a header row of its own only while
/// its code shows, tagged and alone in its display hunk, and a folded one only its fold row.
fn hunk_context(model: &Model) -> Context<'_> {
    model
        .hunk()
        .and_then(|hunk| {
            let note = model.rows.hunk_notes.get(hunk)?;
            Some(Context::of(note, model.hunk_badge(hunk)))
        })
        .unwrap_or_default()
}

/// What a header says of a file, before the selected hunk's context.
struct Said {
    change: Option<(char, review_core::FileTone)>,
    dir: String,
    name: String,
    /// The details, apart, each in the color of what it means and with its rank.
    details: Vec<Part>,
    lines: Option<String>,
    counts: [String; 2],
    /// How many of the units it covers are approved, and how many it covers, for its meter.
    approved: usize,
    units: usize,
}

impl Said {
    /// The details beside a hunk tagged `tag`: in a file all of one kind, such as reformatted
    /// only, the tag names the file's kind too, so the details leave out what it says.
    fn details<'s>(&'s self, tag: Option<&'s str>) -> impl Iterator<Item = &'s Part> {
        self.details.iter().filter(move |detail| {
            !tag.is_some_and(|tag| tag.split(LABEL).any(|named| named == detail.piece.text))
        })
    }
}

/// What a header says of `section`, with the details of `about`, the file its second row tells
/// of, measured by `width`.
fn said(
    model: &Model,
    palette: &Palette,
    section: &FileSection,
    about: &FileSection,
    width: &dyn Fn(&Piece) -> f32,
) -> Said {
    let (dir, name) = split_path(&section.path);
    let FileSection { added, removed, .. } = section;
    Said {
        change: section
            .change
            .as_ref()
            .map(|change| (change.kind.letter(), change.tone())),
        dir: dir.to_owned(),
        name: name.to_owned(),
        details: file_details(model, palette, about, width),
        lines: section.lines.map(|lines| match lines {
            1 => "1 line".to_owned(),
            lines => format!("{lines} lines"),
        }),
        counts: [format!("+{added}"), format!("−{removed}")],
        approved: approved_units(model, &section.units),
        units: section.units.len(),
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

/// A file header's second row, fitted: see [`FileHeader::context`] and
/// [`FileHeader::status`].
struct SecondRow {
    context: Vec<Piece>,
    status: Vec<Piece>,
}

/// A piece of the second row, and its rank.
type Part = super::fit::Part<Rank>;

/// Where a piece of the second row stands in keeping its place: where the row runs short, the
/// piece of the last rank makes way first, and of pieces of one rank the last to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    /// The hunk's file, where the header names another, which its status is about, so the
    /// status never shows without it.
    File,
    /// What the hunk's review status asks of the reviewer, such as `shown whole`.
    Qualifier,
    /// What kind of change the hunk is, or why it needs review, such as `no sure match to
    /// revision 54`.
    Kind,
    /// That highlighting stopped early for lack of CPU budget, so plain code is not plain.
    Notice,
    /// Why side by side shows unified: `unified`, then its reason.
    View,
    /// A scope around the hunk, counted outward from the innermost, `0`.
    Scope(usize),
    /// Any other detail of the file.
    Detail,
}

impl Part {
    /// Whether it is one of the scopes, which show under the path rather than in the status.
    fn scope(&self) -> bool {
        matches!(self.rank, Rank::Scope(_))
    }
}

/// Fits the second row of a header saying `said` about the hunk in `context` to `room`, its
/// text measured by `width`.
///
/// Its parts are the scopes, outermost first, then the hunk's tag, what kind of change it is
/// and its qualifiers, then the file's details the tag does not name. While they overflow, the
/// part of the last [`Rank`] makes way: it is cut, an innermost scope at its start and any
/// other part at its end, where the cut leaves it two cells or more, and dropped otherwise.
fn second_row(
    palette: &Palette,
    said: &Said,
    context: &Context<'_>,
    room: Room,
    width: &dyn Fn(&Piece) -> f32,
) -> SecondRow {
    let tone = if context.badge == Some(Badge::Changed) {
        palette.badge(Badge::Changed)
    } else {
        palette.text
    };
    let scopes: Vec<&str> = context.scopes().collect();
    let scope_parts = scopes.iter().enumerate().map(|(index, &scope)| {
        let rank = Rank::Scope(scopes.len() - 1 - index);
        Part::new(Piece::new(scope, palette.faint), rank, width)
    });
    let tag_parts = context
        .tag
        .as_deref()
        .into_iter()
        .flat_map(|tag| tag.split(LABEL))
        .enumerate()
        .map(|(index, part)| {
            let (color, rank) = if index == 0 {
                (tone, Rank::Kind)
            } else {
                (palette.faint, Rank::Qualifier)
            };
            Part::new(Piece::new(part, color).italicized(), rank, width)
        });
    let file_part = context
        .file
        .map(|path| Part::new(Piece::new(path, palette.text), Rank::File, width));
    let mut parts: Vec<Part> = scope_parts
        .chain(file_part)
        .chain(tag_parts)
        .chain(said.details(context.tag.as_deref()).cloned())
        .collect();
    let separators = Separators::of(palette);
    let (scope, label) = (width(&separators.scope), width(&separators.label));
    // A path keeps its file name, and the innermost scope its end.
    fit(
        &mut parts,
        width,
        |rank| match rank {
            Rank::File | Rank::Scope(0) => Cut::Start,
            _ => Cut::End,
        },
        |parts| row_width(parts, room.gap, scope, label) - room.budget,
    );
    shown_row(palette, &separators, parts)
}

/// The second row's separators, faint, each a piece of its own: [`SCOPE`] between scopes, and
/// [`LABEL`] between the status's parts.
#[derive(Debug)]
struct Separators {
    scope: Piece,
    label: Piece,
}

impl Separators {
    fn of(palette: &Palette) -> Self {
        Self {
            scope: Piece::new(SCOPE, palette.faint),
            label: Piece::new(LABEL, palette.faint),
        }
    }
}

/// The width the second row of `parts` takes with their separators, `scope` wide between
/// scopes and `label` wide between the status's parts, and two gaps of `gap` between the sides
/// where both show.
fn row_width(parts: &[Part], gap: f32, scope: f32, label: f32) -> f32 {
    let side = |scopes: bool, separator: f32| {
        let mut shown = parts.iter().filter(|part| part.scope() == scopes);
        let first = shown.next()?.width;
        Some(shown.fold(first, |width, part| width + separator + part.width))
    };
    match (side(true, scope), side(false, label)) {
        (Some(left), Some(right)) => left + 2.0 * gap + right,
        (left, right) => left.or(right).unwrap_or(0.0),
    }
}

/// The pieces the second row of `parts` draws, as they were measured: the scopes faint but the
/// innermost in the text's color, and the status's parts, each with its separator before it
/// but the first.
fn shown_row(palette: &Palette, separators: &Separators, parts: Vec<Part>) -> SecondRow {
    let (left, right): (Vec<Part>, Vec<Part>) = parts.into_iter().partition(Part::scope);
    let mut context = Vec::new();
    for part in left {
        if !context.is_empty() {
            context.push(separators.scope.clone());
        }
        context.push(match part.rank {
            Rank::Scope(0) => Piece::new(part.piece.text, palette.text),
            _ => part.piece,
        });
    }
    let mut status = Vec::new();
    for part in right {
        if !status.is_empty() {
            status.push(separators.label.clone());
        }
        status.push(part.piece);
    }
    SecondRow { context, status }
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

/// What the file header says about `section` in its status, each in the italic color of what
/// it means and with its [`Rank`], measured by `width`: a rename, entry changes, what kind of
/// change it is, why side by side shows unified, and that highlighting stopped early.
fn file_details(
    model: &Model,
    palette: &Palette,
    section: &FileSection,
    width: &dyn Fn(&Piece) -> f32,
) -> Vec<Part> {
    let part =
        |text: String, color, rank| Part::new(Piece::new(text, color).italicized(), rank, width);
    let mut details = Vec::new();
    if let Some(old) = &section.old_path {
        let renamed = format!("renamed from {old}");
        details.push(part(renamed, palette.kind_renamed, Rank::Detail));
    }
    if let Some(change) = &section.change {
        // A PDF whose pages were read is a PDF, and an image its comparison decoded is its
        // format, whatever unit its bytes made it.
        let format = image_format(model);
        details.extend(change.entry_changes.iter().map(|unit| {
            let entry = match unit {
                FileUnit::Binary | FileUnit::NotUtf8 | FileUnit::Oversized if model.shows_pdf() => {
                    "PDF".to_owned()
                }
                FileUnit::Binary | FileUnit::NotUtf8 | FileUnit::Oversized if format.is_some() => {
                    format.clone().unwrap_or_default()
                }
                unit => format!("{unit:?}").to_lowercase(),
            };
            part(entry, palette.dim, Rank::Detail)
        }));
        if change.formatting_only {
            details.push(part(
                "reformatted only".to_owned(),
                palette.dim,
                Rank::Detail,
            ));
        }
        if let Some(noise) = change.noise {
            details.push(part(noise.name().to_owned(), palette.dim, Rank::Detail));
        }
        if change.moves {
            details.push(part("moved code".to_owned(), palette.moved, Rank::Detail));
        }
    }
    // How the diff shows is about the view, not the change, so it reads quietest.
    if model.look().layout == DiffLayout::SideBySide && !model.side_by_side() {
        details.push(part("unified".to_owned(), palette.faint, Rank::View));
        let why = "too narrow for side by side".to_owned();
        details.push(part(why, palette.faint, Rank::View));
    }
    if model.rows.data.is_some() {
        details.push(part("data view".to_owned(), palette.faint, Rank::Detail));
    } else if let Some(why) = model.data_fallback() {
        details.push(part(
            format!("no data view: {why}"),
            palette.faint,
            Rank::Detail,
        ));
    }
    if model
        .folds
        .syntax
        .get(&section.path)
        .is_some_and(|syntax| syntax.out_of_time())
    {
        let stopped = HIGHLIGHTING_STOPPED.to_owned();
        details.push(part(stopped, palette.faint, Rank::Notice));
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
    use crate::paint::display::cells;

    /// The meter's counts are padded to the widest they get, so its width never changes as
    /// hunks are approved.
    #[test]
    fn meters_keep_their_width() {
        assert_eq!(meter_width(12, 10.0, 8.0), 50.0 + 8.0 + 50.0);
        assert_eq!(meter_width(12, 1.0, 1.0), 5.0 + 1.0 + 5.0);
    }

    /// A header of a 30-cell path with a kind, and at its right, in cells of one and with gaps
    /// of one, a 9-cell length, 9 cells of counts and a 10-cell meter, gaps included.
    fn said() -> Said {
        Said {
            change: Some(('M', review_core::FileTone::Modified)),
            dir: "packages/runtime/src/".to_owned(),
            name: "fields.rs".to_owned(),
            details: Vec::new(),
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
        let said = said();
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

    /// The second row of a header with the hunk tagged `tag` in `scopes` and the file's
    /// `details`, with why side by side shows unified after them where `unified`, fitted to
    /// `width` cells, as text with the status pushed to the row's end.
    fn shown(
        tag: Option<&str>,
        scopes: &str,
        details: &[&str],
        unified: bool,
        width: usize,
    ) -> String {
        let mut parts: Vec<(&str, Rank)> = details
            .iter()
            .map(|&detail| (detail, Rank::Detail))
            .collect();
        if unified {
            parts.push(("unified", Rank::View));
            parts.push(("too narrow for side by side", Rank::View));
        }
        ranked(tag, scopes, &parts, width)
    }

    /// The second row of a header for a hunk tagged `tag` under `scopes`, with the status
    /// `parts` of their ranks, fitted to `width` cells, as the row draws it.
    fn ranked(tag: Option<&str>, scopes: &str, parts: &[(&str, Rank)], width: usize) -> String {
        let context = Context {
            scopes,
            tag: tag.map(str::to_owned),
            badge: Some(Badge::Changed),
            file: None,
        };
        fitted(&context, parts, width)
    }

    /// The second row of a header for the hunk of `context`, with the status `parts` of their
    /// ranks, fitted to `width` cells, as the row draws it.
    fn fitted(context: &Context<'_>, parts: &[(&str, Rank)], width: usize) -> String {
        let (themes, _) = crate::theme::all(None);
        let Some(theme) = themes.first() else {
            panic!("built-in themes");
        };
        let palette = Palette::new(theme, None, None, crate::config::Background::Bold);
        let parts = parts
            .iter()
            .map(|&(text, rank)| Part::new(Piece::new(text, palette.dim), rank, &cells))
            .collect();
        let said = Said {
            details: parts,
            ..said()
        };
        let SecondRow { context, status } =
            second_row(&palette, &said, context, room(float(width)), &cells);
        let text = |pieces: &[Piece]| {
            pieces
                .iter()
                .map(|piece| piece.text.as_str())
                .collect::<String>()
        };
        let (left, right) = (text(&context), text(&status));
        let (left_cells, right_cells) = (display_width(&left), display_width(&right));
        let gap = if left.is_empty() || right.is_empty() {
            0
        } else {
            2
        };
        assert!(
            left_cells + gap + right_cells <= width,
            "{left:?} and {right:?} overflow {width} cells"
        );
        format!(
            "{left}{}{right}",
            " ".repeat(width - left_cells - right_cells)
        )
    }

    /// Where the row runs short, its pieces make way by rank: the file's details first, then
    /// the scopes, outermost first, then what kind of change the hunk is, and last what the
    /// hunk's review status asks of the reviewer, which stays whole wherever it fits alone.
    #[test]
    fn the_review_status_makes_way_last() {
        let tag = Some("no sure match to revision 54 · shown whole");
        let row = |width| {
            shown(
                tag,
                "impl Renewals › fn renew",
                &["moved code"],
                false,
                width,
            )
        };
        assert_eq!(
            row(81),
            "impl Renewals › fn renew  no sure match to revision 54 · shown whole · moved code"
        );
        assert_eq!(
            row(80),
            "impl Renewals › fn renew  no sure match to revision 54 · shown whole · moved co…"
        );
        assert_eq!(
            row(69),
            "impl Renewals › fn renew   no sure match to revision 54 · shown whole"
        );
        assert_eq!(
            row(60),
            "impl… › fn renew  no sure match to revision 54 · shown whole"
        );
        assert_eq!(
            row(56),
            "fn renew      no sure match to revision 54 · shown whole"
        );
        assert_eq!(
            row(50),
            "…renew  no sure match to revision 54 · shown whole"
        );
        // A scope cut to less than two cells goes, and the status has the row to itself.
        assert_eq!(row(45), "   no sure match to revision 54 · shown whole");
        assert_eq!(row(42), "no sure match to revision 54 · shown whole");
        assert_eq!(row(30), "no sure match t… · shown whole");
        assert_eq!(row(20), "no su… · shown whole");
        assert_eq!(row(14), "   shown whole");
        assert_eq!(row(10), "shown who…");
        let reopened = Some("same as revision 54 · reopened in between");
        let row = |width| shown(reopened, "", &[], false, width);
        assert_eq!(row(41), "same as revision 54 · reopened in between");
        assert_eq!(row(30), "same as… · reopened in between");
        assert_eq!(row(20), " reopened in between");
    }

    /// A hunk in another file than the header's names its file's path within the folder
    /// before its status, and the path outlasts the status, cut at its start, so the status
    /// never shows without the file it is about.
    #[test]
    fn a_hunk_elsewhere_names_its_file_before_its_status() {
        let context = Context {
            tag: Some("changed since revision 1 · shown whole".to_owned()),
            badge: Some(Badge::Changed),
            file: Some("server/mod.rs"),
            ..Context::default()
        };
        let row = |width| fitted(&context, &[("moved code", Rank::Detail)], width);
        assert_eq!(
            row(67),
            "server/mod.rs · changed since revision 1 · shown whole · moved code"
        );
        assert_eq!(
            row(54),
            "server/mod.rs · changed since revision 1 · shown whole"
        );
        assert_eq!(row(40), "server/mod.rs · changed s… · shown whole");
        assert_eq!(row(27), "server/mod.rs · shown whole");
        assert_eq!(row(20), "server/mod.rs · sho…");
        assert_eq!(row(14), " server/mod.rs");
        assert_eq!(row(10), "…er/mod.rs");
        assert_eq!(row(3), "…rs");
    }

    /// Why side by side shows unified is said as long as `unified` fits, before the scopes and
    /// the file's other details, its reason cut at its end.
    #[test]
    fn the_unified_fallback_is_announced() {
        let row = |width| shown(None, "fn renew", &["moved code"], true, width);
        assert_eq!(
            row(60),
            "fn renew  moved code · unified · too narrow for side by side"
        );
        assert_eq!(row(37), "unified · too narrow for side by side");
        assert_eq!(row(34), "unified · too narrow for side by …");
        assert_eq!(row(10), "   unified");
    }

    /// The notice that highlighting stopped early keeps its place right after the review
    /// status, so a narrow row drops the file's other details and the scopes first.
    #[test]
    fn the_cpu_budget_notice_outlasts_other_details() {
        let tag = "changed since revision 1";
        let parts = [
            ("renamed from old/a.rs", Rank::Detail),
            (HIGHLIGHTING_STOPPED, Rank::Notice),
        ];
        let row = |width| ranked(Some(tag), "fn renew", &parts, width);
        let kept = format!("{tag} · {HIGHLIGHTING_STOPPED}");
        assert_eq!(row(display_width(&kept)), kept);
        let wide = row(120);
        assert!(wide.starts_with("fn renew"), "{wide}");
        assert!(
            wide.ends_with(&format!(
                "{tag} · renamed from old/a.rs · {HIGHLIGHTING_STOPPED}"
            )),
            "{wide}"
        );
    }

    /// Either side has the row to itself when the other is empty, without a gap for it, and
    /// the row ends where it should.
    #[test]
    fn an_empty_side_leaves_the_row_to_the_other() {
        let details = ["renamed from a.rs", "moved code"];
        assert_eq!(
            shown(None, "", &details, false, 30),
            "renamed from a.rs · moved code"
        );
        assert_eq!(
            shown(None, "", &details, false, 29),
            "renamed from a.rs · moved co…"
        );
        let scopes = "impl Renewals › fn renew";
        assert_eq!(shown(None, scopes, &[], false, 24), scopes);
        assert_eq!(
            shown(None, scopes, &[], false, 23),
            "impl Renewa… › fn renew"
        );
        assert_eq!(shown(None, "", &[], false, 10), "          ");
    }

    /// A cut keeps only whole glyphs, at the start of the innermost scope and at the end of a
    /// status's part: a wide character the cut would split leaves its cell empty.
    #[test]
    fn a_cut_keeps_whole_wide_characters() {
        let left = shown(Some("changed since revision 1"), "fn 計算", &[], false, 30);
        assert_eq!(left, "…算   changed since revision 1");
        let right = shown(None, "", &["renamed from 文書/設計.md"], false, 20);
        assert_eq!(right, " renamed from 文書/…");
        assert_eq!(display_width(&left), 30);
        assert_eq!(display_width(&right), 20);
    }

    /// The path counts the cells it shows in: a wide character takes two.
    #[test]
    fn a_wide_path_counts_its_cells() {
        let said = Said {
            dir: "文書/".to_owned(),
            name: "設計.md".to_owned(),
            ..said()
        };
        let kind = |budget: f32| path_row(&said, room(budget), 1.0, true).kind;
        assert!(
            kind(44.0),
            "the kind, the 12-cell path and the 28 at the right fit 44 cells"
        );
        assert!(!kind(13.0), "13 cells hold the path without the kind");
    }
}
