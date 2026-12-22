//! A data file's changes by path, laid out in place of its text while its data view is on
//! (ADR 17).
//!
//! [`data_entries`] turns the engine's comparison of two versions of a JSON, TOML or YAML
//! document into entries, one per change, each with its path, its kind, its lines in each
//! version and the text of its values; [`section`] lays them out as rows: a header row per entry
//! naming its path, then its values as a chunk in no file, the words that changed marked by the
//! engine's edit script as any changed line is.
//! A TOML or YAML value shows the declarations that spell it, as the file has them, never
//! dedented: a TOML table declared in several places shows each run of its declarations as a
//! snippet of its own, and a YAML value its key, its block sequence entry's `-` or its
//! document's markers with it.
//! A value moved unchanged is one header naming both paths, and the moves between the same
//! two containers are summed up in one more, which folds them until it is expanded.
//!
//! The rows belong to no hunk, so they show no bars, badges or ruler marks: the review keys act
//! on every unit the view shows whole, and the units with a change only the text shows follow
//! the entries, one row each.
//! Key reorders the reviewer hid show no rows, only a line that counts them.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use review_core::analysis::Chunk;
use review_core::structure::{
    DataEdit, DataFormat, DataPath, Holder, Key, Location, LockfileDiff, PathPart, StructuralDiff,
};
use review_core::{LineBytes, Side, UnitId, split_line_ending};

use super::{
    Folds, Layout, Note, OldLines, Pusher, RowKind, StoredCell, note_row, push_plain, with_ending,
};
use crate::config::{DiffLayout, DiffView};

/// What the row of a data file whose versions hold the same data says.
pub const SAME_DATA: &str = "The data is the same. See the text diff for source changes.";

/// What a data file's data view shows, for its rows.
#[derive(Debug, Clone, PartialEq)]
pub struct DataView {
    /// The file's display path.
    pub path: String,
    /// What it shows.
    pub shows: DataShows,
}

/// What a data view shows in its file's section.
#[derive(Debug, Clone, PartialEq)]
pub enum DataShows {
    /// The changes by path, in the new version's document order; none when only the layout
    /// changed.
    Entries {
        /// The entries.
        entries: Arc<Vec<DataEntry>>,
        /// The summaries of moves the reviewer expanded, by entry; the others fold their moves.
        expanded: HashSet<usize>,
        /// The line that says how many key reorders the reviewer hid, while they are hidden;
        /// their entries show no rows.
        hidden: Option<String>,
        /// The units every change of which the view shows, which its review keys act on.
        whole: Vec<UnitId>,
        /// The units with a change only the text shows, which follow the entries.
        text_only: Vec<TextOnly>,
    },
    /// A lockfile's changes by package, in the order of their names, and the units that change
    /// it outside its packages, which follow them.
    Packages {
        /// The lockfile's changes.
        lockfile: Arc<LockfileDiff>,
        /// The units that change it outside its packages, in the file's order.
        outside: Vec<UnitId>,
    },
    /// The file's text, under this line, which says why the data cannot show.
    Fallback(String),
}

/// A unit of a data file with a change only the text shows, listed after its entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextOnly {
    /// The unit.
    pub unit: UnitId,
    /// Its one-based lines, such as `L12–14`, in the new version, or the old one for a unit
    /// that only removes lines.
    pub lines: String,
    /// Whether it still needs the reviewer.
    pub open: bool,
}

/// What the row before a data file's units with a change only the text shows says.
pub const TEXT_ONLY: &str = "Shown only in the text view";

/// What kind of change an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// A value only the new version has.
    Added,
    /// A value only the old version has.
    Removed,
    /// A value replaced whole: a scalar spelled differently, a value of another type, or a
    /// member whose key is spelled with other escapes.
    Changed,
    /// An object whose kept members appear in another order.
    KeyOrder,
    /// A value moved unchanged from one path to another, or the moves between the same two
    /// containers summed up.
    Moved,
    /// An object or array removed from the old version, or added in the new one, that moves
    /// took values out of or brought values into: its other values follow as entries.
    Container {
        /// The version that has it.
        side: Side,
        /// Whether it is an object rather than an array, which its paths alone do not tell,
        /// since a key may be spelled as an index.
        object: bool,
    },
}

impl EntryKind {
    /// The kind as an entry's header says it.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Removed => "removed",
            Self::Changed => "changed",
            Self::KeyOrder => "key order",
            Self::Moved => "moved",
            Self::Container {
                side: Side::Head,
                object: true,
            } => "added object · contains moved entries",
            Self::Container {
                side: Side::Head,
                object: false,
            } => "added array · contains moved entries",
            Self::Container {
                side: Side::Base,
                object: true,
            } => "removed object · contains moved entries",
            Self::Container {
                side: Side::Base,
                object: false,
            } => "removed array · contains moved entries",
        }
    }
}

/// Where an entry is in one version of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spot {
    /// The zero-based lines that hold what the entry shows of that version; for a TOML value
    /// declared in several places, those of its first run, which its header names.
    pub lines: Range<usize>,
    /// The zero-based lines whose change the entry shows, where Enter looks for the text's
    /// hunk: those of the value, moved or not, of the whole member, for one added or removed
    /// whose key is spelled with escapes, or of the key, for a key spelled with other escapes,
    /// and that of a split container's opening bracket; those of each run of a TOML or YAML
    /// value's declarations, in order; none for a key reorder, whose keys say where it is.
    pub changed: Vec<Range<usize>>,
    /// The kept keys of a key reorder whose order changed against another key, each on its
    /// line, where Enter looks first for a hunk that deletes or inserts one: those spelled
    /// alike in both versions, then those respelled with other escapes, each in that version's
    /// order; none for any other entry.
    pub keys: Vec<LineBytes>,
    /// A moved member's key on its line, where Enter looks first for a hunk that deletes or
    /// inserts it, as when only the key changed; none for any other entry.
    pub key: Option<LineBytes>,
    /// The opening and the closing bracket of the object or array a moved value is in, each on
    /// its line, where Enter looks next to last for a hunk that deletes or inserts one: the text
    /// diff may keep a moved value's lines and change only the containers around them. None
    /// for any other entry.
    pub brackets: Option<[LineBytes; 2]>,
    /// The key of the object or array a moved value is in, on its line, where Enter looks last
    /// for a hunk that deletes or inserts it, as when two arrays only swapped names; none for
    /// any other entry, or for a container that is no member.
    pub container_key: Option<LineBytes>,
}

/// What an entry shows under its header.
#[derive(Debug, Clone, PartialEq)]
pub enum EntryShows {
    /// The value in each version, as the chunks between them: each version's text cut from
    /// the file and dedented to its first line, so a value moved deeper reads as it did.
    Value {
        /// The new version's text, whose lines the chunks leave unchanged show between them;
        /// empty for a removal.
        text: String,
        /// The changes from the old version's text to the new one's.
        chunks: Vec<Chunk>,
    },
    /// An object's kept members by key, each a quoted JSON string with its escapes, in each
    /// version's order.
    Order {
        /// The keys in the old order.
        old: Vec<String>,
        /// The keys in the new order.
        new: Vec<String>,
    },
    /// Nothing: a moved value is unchanged, and a split container's values are entries of
    /// their own.
    Nothing,
    /// The moves between the same two containers, summed up: the entries right after it, in
    /// the new version's order, which show only while it is expanded.
    Moves {
        /// What the summary says, such as `10 entries moved from /unreleased to
        /// /releases/0/entries`.
        summary: String,
    },
    /// The runs of declarations of a TOML value that the file spells in several places, each
    /// as its text, in order: the old version's, removed, before the new version's, added.
    Snippets(Vec<Snippet>),
}

/// One run of declarations of a TOML value, as the file spells it.
#[derive(Debug, Clone, PartialEq)]
pub struct Snippet {
    /// The line above it that says where it is, such as `⋯ L12–20`, for each run but the first
    /// of each version, whose lines the entry's header names.
    pub label: Option<String>,
    /// The new version's text, empty for a run of the old version.
    pub text: String,
    /// The run removed whole, or added whole.
    pub chunks: Vec<Chunk>,
}

/// One change in a data file: what its header says and what shows under it.
#[derive(Debug, Clone, PartialEq)]
pub struct DataEntry {
    /// The changed value's path, as a JSON Pointer; empty for the whole document.
    /// A move's is its new path, and a summary's the container the moves went to.
    pub pointer: String,
    /// A move's old path, as a JSON Pointer.
    pub from: Option<String>,
    /// What kind of change it is.
    pub kind: EntryKind,
    /// Where it is in the old version; none for an addition.
    pub old: Option<Spot>,
    /// Where it is in the new version; none for a removal.
    pub new: Option<Spot>,
    /// What shows under its header.
    pub shows: EntryShows,
    /// The summary that folds it, as an entry index, when it is one of several moves between
    /// the same two containers.
    pub within: Option<usize>,
    /// A split container's key as its version spells it, when that has escapes, which the
    /// path, naming the key decoded, does not show.
    pub spelled: Option<String>,
}

impl DataEntry {
    /// The header's text: the path, or what stands for the whole document; both paths of a
    /// move, and what a summary of moves says.
    #[must_use]
    pub fn title(&self) -> String {
        if let EntryShows::Moves { summary, .. } = &self.shows {
            return summary.clone();
        }
        let path = pointer_title(&self.pointer);
        match (&self.from, &self.spelled) {
            (Some(from), _) => format!("{} → {path}", pointer_title(from)),
            (None, Some(key)) => format!("{path} · {key}"),
            (None, None) => path,
        }
    }

    /// Whether it sums up moves, which Enter folds and unfolds.
    #[must_use]
    pub fn summarizes(&self) -> bool {
        matches!(self.shows, EntryShows::Moves { .. })
    }

    /// The header's tag: the kind and the one-based lines in each version that has it, such as
    /// `changed · L41 → L57`; for a TOML value declared in several places, the lines of its
    /// first run, each later run naming its own above it.
    #[must_use]
    pub fn tag(&self) -> String {
        let lines = [&self.old, &self.new]
            .into_iter()
            .flatten()
            .map(|spot| line_label(&spot.lines))
            .collect::<Vec<_>>()
            .join(" → ");
        format!("{} · {lines}", self.kind.label())
    }
}

/// A JSON Pointer as a header says it, the whole document's empty one in words.
fn pointer_title(pointer: &str) -> String {
    if pointer.is_empty() {
        "(the whole document)".to_owned()
    } else {
        pointer.to_owned()
    }
}

/// One-based lines as a header says them: `L41`, or `L41–47` for several.
fn line_label(lines: &Range<usize>) -> String {
    let first = lines.start + 1;
    if lines.len() > 1 {
        format!("L{first}–{}", lines.end)
    } else {
        format!("L{first}")
    }
}

/// Where a data file's entries are among the rows of its data view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DataRows {
    /// The entries that show, in row order: the moves a folded summary holds and the hidden
    /// key reorders show no row; empty when the data is the same.
    /// An entry past the last of the entries is a unit with a change only the text shows:
    /// the first is that of [`Self::text_only`]'s first.
    pub stops: Vec<DataStop>,
    /// The units every change of which the view shows, in the file's order.
    pub whole: Vec<UnitId>,
    /// The units with a change only the text shows, in the file's order.
    pub text_only: Vec<UnitId>,
    /// How many summaries of moves fold their moves, which keeps the review keys from marking.
    pub folded: usize,
    /// The first row of the file's text, where the entries preface it, as a lockfile's
    /// packages preface its text in the file view; none while the entries take its place.
    pub end: Option<usize>,
}

impl DataRows {
    /// Whether the review keys mark anything here: units it shows whole, and no folded summary
    /// hiding where its moves went.
    #[must_use]
    pub fn marks(&self) -> bool {
        self.folded == 0 && !self.whole.is_empty()
    }

    /// Whether the entries take the place of the file's text, rather than preface it.
    #[must_use]
    pub fn replace_text(&self) -> bool {
        self.end.is_none()
    }
}

/// An entry that shows in a data view, where `j` and `k` stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataStop {
    /// The entry, as an index into the entries.
    pub entry: usize,
    /// Its header row.
    pub row: usize,
}

impl DataRows {
    /// The stop of entry `entry`, when it shows.
    fn stop_of(&self, entry: usize) -> Option<usize> {
        self.stops
            .binary_search_by_key(&entry, |stop| stop.entry)
            .ok()
    }
}

impl Layout {
    /// The rows entry `entry` of a data view shows on: its header through its last row
    /// before the air that sets the next one apart; none while a folded summary holds it.
    #[must_use]
    pub fn entry_rows(&self, entry: usize) -> Option<Range<usize>> {
        let data = self.data.as_ref()?;
        let stop = data.stop_of(entry)?;
        let start = data.stops.get(stop)?.row;
        let next = data
            .stops
            .get(stop + 1)
            .map_or(data.end.unwrap_or(self.row_count()), |next| next.row);
        let end = (start + 1..next)
            .rev()
            .find(|&row| {
                self.row(row)
                    .is_some_and(|row| row.kind() != RowKind::Spacer)
            })
            .map_or(start + 1, |last| last + 1);
        Some(start..end)
    }

    /// The screen rows entry `entry` of a data view shows on.
    #[must_use]
    pub fn entry_screen_rows(&self, entry: usize) -> Option<Range<usize>> {
        let rows = self.entry_rows(entry)?;
        Some(self.first_on_screen(rows.start)..self.first_on_screen(rows.end))
    }

    /// The entry of a data view that row `row` belongs to.
    #[must_use]
    pub fn entry_at(&self, row: usize) -> Option<usize> {
        let stops = &self.data.as_ref()?.stops;
        let stop = stops
            .partition_point(|stop| stop.row <= row)
            .checked_sub(1)?;
        let entry = stops.get(stop)?.entry;
        self.entry_rows(entry)?.contains(&row).then_some(entry)
    }
}

/// The entries of the changes `diff` found between `old` and `new`, the two versions it
/// compared.
///
/// Two or more moves between the same two containers, by their typed paths, are summed up in
/// one entry, wherever they are among the other changes: it stands where the first of them is
/// in the new version, with all of them right after it in the new version's order, which it
/// folds; every other entry keeps its place.
/// A TOML or YAML comparison pairs no moves, so each of its edits is one entry, in its order.
#[must_use]
pub fn data_entries(old: &str, new: &str, diff: &StructuralDiff) -> Vec<DataEntry> {
    let lines = Lines {
        old: LineStarts::of(old),
        new: LineStarts::of(new),
    };
    if diff.format != DataFormat::Json {
        return diff
            .edits
            .iter()
            .map(|edit| fragment_entry(old, new, edit, &lines))
            .collect();
    }
    let mut groups: HashMap<Containers<'_>, Vec<(usize, &DataEdit)>> = HashMap::new();
    for (index, edit) in diff.edits.iter().enumerate() {
        if let Some(containers) = Containers::of(edit) {
            groups.entry(containers).or_default().push((index, edit));
        }
    }
    let mut entries = Vec::with_capacity(diff.edits.len() + groups.len());
    for (index, edit) in diff.edits.iter().enumerate() {
        let group = Containers::of(edit)
            .and_then(|containers| groups.get(&containers))
            .filter(|moves| moves.len() >= 2);
        let Some(moves) = group else {
            entries.push(entry(old, new, edit, &lines));
            continue;
        };
        // The group shows where its first move is, and its other moves already show there.
        if moves.first().is_none_or(|&(first, _)| first != index) {
            continue;
        }
        let summary = entries.len();
        let edits: Vec<&DataEdit> = moves.iter().map(|&(_, moved)| moved).collect();
        entries.push(moves_summary(&edits, &lines));
        for &(_, moved) in moves {
            entries.push(DataEntry {
                within: Some(summary),
                ..entry(old, new, moved, &lines)
            });
        }
    }
    entries
}

/// The containers a move went between, as the typed steps of their paths, so a key spelled
/// as a number never stands for an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Containers<'e> {
    old: &'e [PathPart],
    new: &'e [PathPart],
}

impl<'e> Containers<'e> {
    /// The containers of `edit`, when it is a move.
    fn of(edit: &'e DataEdit) -> Option<Self> {
        match edit {
            DataEdit::Move { old, new, .. } => Some(Self {
                old: parent(&old.path),
                new: parent(&new.path),
            }),
            _ => None,
        }
    }
}

/// Where the lines of both versions start.
struct Lines {
    old: LineStarts,
    new: LineStarts,
}

impl Lines {
    /// Where the lines of the `side` version start.
    fn of(&self, side: Side) -> &LineStarts {
        match side {
            Side::Base => &self.old,
            Side::Head => &self.new,
        }
    }
}

/// The steps of the path to the container of the value at `path`.
fn parent(path: &DataPath) -> &[PathPart] {
    let parts = path.parts();
    parts
        .get(..parts.len().saturating_sub(1))
        .unwrap_or_default()
}

/// The entry that sums up `moves`, the moves between the same two containers.
fn moves_summary(moves: &[&DataEdit], lines: &Lines) -> DataEntry {
    let ends = |side: Side| -> Option<Spot> {
        let bytes = moves.iter().filter_map(|edit| match (edit, side) {
            (DataEdit::Move { old, .. }, Side::Base) => Some(&old.bytes),
            (DataEdit::Move { new, .. }, Side::Head) => Some(&new.bytes),
            _ => None,
        });
        let start = bytes.clone().map(|bytes| bytes.start).min()?;
        let end = bytes.map(|bytes| bytes.end).max()?;
        Some(lines.of(side).spot(&Focus::span(start..end)))
    };
    let (from, to, noun) = match moves.first().copied() {
        Some(DataEdit::Move { old, new, .. }) => {
            let pointer = |path: &DataPath| DataPath::from(parent(path).to_vec()).to_string();
            let indexed = |path: &DataPath| matches!(path.parts().last(), Some(PathPart::Index(_)));
            let noun = if indexed(&old.path) && indexed(&new.path) {
                "entries"
            } else {
                "values"
            };
            (pointer(&old.path), pointer(&new.path), noun)
        }
        _ => (String::new(), String::new(), "values"),
    };
    let summary = format!(
        "{} {noun} moved from {} to {}",
        moves.len(),
        pointer_title(&from),
        pointer_title(&to)
    );
    DataEntry {
        pointer: to,
        from: None,
        kind: EntryKind::Moved,
        old: ends(Side::Base),
        new: ends(Side::Head),
        shows: EntryShows::Moves { summary },
        within: None,
        spelled: None,
    }
}

/// The entry of `edit`, a change between `old` and `new`.
fn entry(old: &str, new: &str, edit: &DataEdit, lines: &Lines) -> DataEntry {
    let (old_lines, new_lines) = (&lines.old, &lines.new);
    match edit {
        DataEdit::Add { new: added } => {
            let focus = Focus::whole(new, added);
            let text = value_text(new, new_lines, &focus.shown);
            DataEntry {
                pointer: added.path.to_string(),
                from: None,
                kind: EntryKind::Added,
                old: None,
                new: Some(new_lines.spot(&focus)),
                shows: EntryShows::Value {
                    chunks: Chunk::between("", &text),
                    text,
                },
                within: None,
                spelled: None,
            }
        }
        DataEdit::Remove { old: removed } => {
            let focus = Focus::whole(old, removed);
            let text = value_text(old, old_lines, &focus.shown);
            DataEntry {
                pointer: removed.path.to_string(),
                from: None,
                kind: EntryKind::Removed,
                old: Some(old_lines.spot(&focus)),
                new: None,
                shows: EntryShows::Value {
                    chunks: Chunk::between(&text, ""),
                    text: String::new(),
                },
                within: None,
                spelled: None,
            }
        }
        DataEdit::Replace {
            old: before,
            new: after,
        } => replaced(old, new, before, after, lines),
        DataEdit::KeyOrder {
            path,
            old: before,
            new: after,
        } => DataEntry {
            pointer: path.to_string(),
            from: None,
            kind: EntryKind::KeyOrder,
            old: order_spot(old_lines, (old, before), (new, after)),
            new: order_spot(new_lines, (new, after), (old, before)),
            shows: EntryShows::Order {
                old: before.iter().map(quoted).collect(),
                new: after.iter().map(quoted).collect(),
            },
            within: None,
            spelled: None,
        },
        DataEdit::Move {
            old: before,
            new: after,
            old_container,
            new_container,
        } => DataEntry {
            pointer: after.path.to_string(),
            from: Some(before.path.to_string()),
            kind: EntryKind::Moved,
            old: Some(old_lines.moved_spot(before, old_container)),
            new: Some(new_lines.moved_spot(after, new_container)),
            shows: EntryShows::Nothing,
            within: None,
            spelled: None,
        },
        DataEdit::Container {
            side,
            path,
            bytes,
            key,
        } => {
            let source = match side {
                Side::Base => old,
                Side::Head => new,
            };
            split(source, *side, path, bytes, key.as_ref(), lines.of(*side))
        }
    }
}

/// The entry of a container split by moves, the whole of it at `bytes` and its key at `key` in
/// `source`, the `side` version.
fn split(
    source: &str,
    side: Side,
    path: &DataPath,
    bytes: &Range<usize>,
    key: Option<&Range<usize>>,
    lines: &LineStarts,
) -> DataEntry {
    let spelled = key
        .and_then(|key| source.get(key.clone()))
        .filter(|key| key.contains('\\'))
        .map(str::to_owned);
    // Where Enter looks is its opening bracket.
    let spot = Some(lines.spot(&Focus::span(bytes.start..bytes.start + 1)));
    let (old, new) = match side {
        Side::Base => (spot, None),
        Side::Head => (None, spot),
    };
    DataEntry {
        pointer: path.to_string(),
        from: None,
        kind: EntryKind::Container {
            side,
            object: source.as_bytes().get(bytes.start) == Some(&b'{'),
        },
        old,
        new,
        shows: EntryShows::Nothing,
        within: None,
        spelled,
    }
}

/// The entry of a value `before` in `old` replaced by `after` in `new`.
fn replaced(old: &str, new: &str, before: &Location, after: &Location, lines: &Lines) -> DataEntry {
    // The engine replaces a member whose key is spelled with other escapes whatever its value,
    // so the key is what changed and shows with it.
    let respelled = before
        .key
        .as_ref()
        .zip(after.key.as_ref())
        .is_some_and(|(old_key, new_key)| old.get(old_key.clone()) != new.get(new_key.clone()));
    let focus = |location| {
        if respelled {
            Focus::member(location)
        } else {
            Focus::value(location)
        }
    };
    let (old_focus, new_focus) = (focus(before), focus(after));
    let before_text = value_text(old, &lines.old, &old_focus.shown);
    let text = value_text(new, &lines.new, &new_focus.shown);
    DataEntry {
        pointer: after.path.to_string(),
        from: None,
        kind: EntryKind::Changed,
        old: Some(lines.old.spot(&old_focus)),
        new: Some(lines.new.spot(&new_focus)),
        shows: EntryShows::Value {
            chunks: Chunk::between(&before_text, &text),
            text,
        },
        within: None,
        spelled: None,
    }
}

/// The entry of `edit`, a change between `old` and `new`, two versions of a TOML or YAML
/// document: each value it changed shows the fragments that declare it, and a key reorder its
/// keys as a JSON one does.
fn fragment_entry(old: &str, new: &str, edit: &DataEdit, lines: &Lines) -> DataEntry {
    let (kind, before, after) = match edit {
        DataEdit::Add { new: added } => (EntryKind::Added, None, Some(added)),
        DataEdit::Remove { old: removed } => (EntryKind::Removed, Some(removed), None),
        DataEdit::Replace {
            old: before,
            new: after,
        } => (EntryKind::Changed, Some(before), Some(after)),
        // A key reorder names its keys alike in every format, and neither TOML nor YAML has
        // moves.
        _ => return entry(old, new, edit, lines),
    };
    // The stretches approving from the view counts as shown, so the rows show exactly those.
    let rendered =
        review_core::structure::rendered((old, &lines.old.0), before, (new, &lines.new.0), after);
    let old_runs = runs(old, &lines.old, before, &rendered.old);
    let new_runs = runs(new, &lines.new, after, &rendered.new);
    let pointer = after.or(before).map(|location| location.path.to_string());
    DataEntry {
        pointer: pointer.unwrap_or_default(),
        from: None,
        kind,
        old: before.map(|_| runs_spot(&old_runs)),
        new: after.map(|_| runs_spot(&new_runs)),
        shows: runs_shown(&old_runs, &new_runs),
        within: None,
        spelled: None,
    }
}

/// One run of declarations of a TOML or YAML value: its zero-based lines and its text as the
/// file has it.
struct Run {
    lines: Range<usize>,
    text: String,
}

/// The runs of declarations that spell the TOML or YAML value at `location` of `text`, if it
/// is there, whose lines start at `starts`: each of its fragments with its lines and the text
/// of its stretch of `rendered`, the stretches its row renders.
fn runs(
    text: &str,
    starts: &LineStarts,
    location: Option<&Location>,
    rendered: &[Range<usize>],
) -> Vec<Run> {
    location.map_or_else(Vec::new, |location| {
        location
            .fragments
            .iter()
            .zip(rendered)
            .map(|(fragment, stretch)| Run {
                lines: starts.spanned(fragment),
                text: rendered_text(text, stretch),
            })
            .collect()
    })
}

/// Where `runs` are: the first one's lines, which the header names, and each run's lines,
/// where Enter looks for the declarations' hunk.
fn runs_spot(runs: &[Run]) -> Spot {
    let changed: Vec<Range<usize>> = runs.iter().map(|run| run.lines.clone()).collect();
    Spot {
        lines: changed.first().cloned().unwrap_or(0..1),
        changed,
        keys: Vec::new(),
        key: None,
        brackets: None,
        container_key: None,
    }
}

/// What a TOML or YAML entry shows of the runs of declarations of its value in each version:
/// one run against one as any changed value is, and otherwise each run whole, the old version's
/// before the new version's.
fn runs_shown(old: &[Run], new: &[Run]) -> EntryShows {
    if old.len() <= 1 && new.len() <= 1 {
        let before = old.first().map_or("", |run| run.text.as_str());
        let text = new.first().map_or("", |run| run.text.as_str());
        return EntryShows::Value {
            chunks: Chunk::between(before, text),
            text: text.to_owned(),
        };
    }
    let removed = old
        .iter()
        .enumerate()
        .map(|(index, run)| (index, run, Side::Base));
    let added = new
        .iter()
        .enumerate()
        .map(|(index, run)| (index, run, Side::Head));
    let snippets = removed
        .chain(added)
        .map(|(index, run, side)| {
            let (before, text) = match side {
                Side::Base => (run.text.as_str(), ""),
                Side::Head => ("", run.text.as_str()),
            };
            Snippet {
                label: (index > 0).then(|| format!("⋯ {}", line_label(&run.lines))),
                text: text.to_owned(),
                chunks: Chunk::between(before, text),
            }
        })
        .collect();
    EntryShows::Snippets(snippets)
}

/// The text of `stretch`, a stretch of `text` a row renders, ending with a line break, which a
/// stretch that ends its version without one lacks.
fn rendered_text(text: &str, stretch: &Range<usize>) -> String {
    let mut out = text.get(stretch.clone()).unwrap_or_default().to_owned();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// What an entry shows of a value in one version, and the bytes of its change there.
struct Focus {
    shown: Range<usize>,
    changed: Range<usize>,
}

impl Focus {
    /// The value at `location`, which is what changed.
    fn value(location: &Location) -> Self {
        Self {
            shown: location.bytes.clone(),
            changed: location.bytes.clone(),
        }
    }

    /// The bytes `bytes`, which are both what shows and what changed.
    fn span(bytes: Range<usize>) -> Self {
        Self {
            shown: bytes.clone(),
            changed: bytes,
        }
    }

    /// The value at `location` of `text`, added or removed whole: with its key when that is
    /// spelled with escapes, which its path, naming the key decoded, would not show.
    fn whole(text: &str, location: &Location) -> Self {
        match &location.key {
            Some(key) if text.get(key.clone()).is_some_and(|key| key.contains('\\')) => {
                Self::span(key.start..location.bytes.end)
            }
            _ => Self::value(location),
        }
    }

    /// The member at `location`, key and value, whose key is what changed; the value alone
    /// when it is no member.
    fn member(location: &Location) -> Self {
        match &location.key {
            Some(key) => Self {
                shown: key.start..location.bytes.end,
                changed: key.clone(),
            },
            None => Self::value(location),
        }
    }
}

/// Where the reordered `keys`, of `source`, are in one version, against the `other` version's
/// keys, of its source: their lines, and on its line each key whose order changed against
/// another key, which Enter looks for.
/// Those spelled alike in both versions come first: their text changes only where it moved,
/// while a key respelled with other escapes changes where it stayed too, in a hunk that shows
/// no reorder.
fn order_spot(
    starts: &LineStarts,
    (source, keys): (&str, &[Key]),
    (other_source, other): (&str, &[Key]),
) -> Option<Spot> {
    let start = keys.iter().map(|key| key.bytes.start).min()?;
    let end = keys.iter().map(|key| key.bytes.end).max()?;
    let spelling: HashMap<&str, &str> = other
        .iter()
        .map(|key| {
            let spelled = other_source.get(key.bytes.clone()).unwrap_or_default();
            (key.name.as_str(), spelled)
        })
        .collect();
    let respelled =
        |key: &Key| spelling.get(key.name.as_str()).copied() != source.get(key.bytes.clone());
    let (alike, respelled): (Vec<&Key>, Vec<&Key>) = keys
        .iter()
        .zip(swapped(keys, other))
        .filter(|(_, swapped)| *swapped)
        .map(|(key, _)| key)
        .partition(|key| !respelled(key));
    Some(Spot {
        lines: starts.spanned(&(start..end)),
        changed: Vec::new(),
        keys: alike
            .into_iter()
            .chain(respelled)
            .map(|key| starts.on_line(&key.bytes))
            .collect(),
        key: None,
        brackets: None,
        container_key: None,
    })
}

/// For each of `keys`, whether `other`, the same keys in the other version, has it in another
/// order against some other key: a key before it there that comes after it here, or one after
/// it that comes before.
fn swapped(keys: &[Key], other: &[Key]) -> Vec<bool> {
    let place: HashMap<&str, usize> = other
        .iter()
        .enumerate()
        .map(|(index, key)| (key.name.as_str(), index))
        .collect();
    let places: Vec<usize> = keys
        .iter()
        .filter_map(|key| place.get(key.name.as_str()).copied())
        .collect();
    // The latest place before each key and the earliest after it.
    let latest_before = places.iter().scan(None, |latest: &mut Option<usize>, &at| {
        let before = *latest;
        *latest = (*latest).max(Some(at));
        Some(before)
    });
    let mut earliest_after: Vec<Option<usize>> = places
        .iter()
        .rev()
        .scan(None, |earliest: &mut Option<usize>, &at| {
            let after = *earliest;
            *earliest = Some(earliest.map_or(at, |earliest| earliest.min(at)));
            Some(after)
        })
        .collect();
    earliest_after.reverse();
    places
        .iter()
        .zip(latest_before)
        .zip(earliest_after)
        .map(|((&at, before), after)| {
            before.is_some_and(|before| before > at) || after.is_some_and(|after| after < at)
        })
        .collect()
}

/// `key` as a quoted JSON string with its escapes, so keys that differ never read alike and
/// a key holding `, ` reads as one key.
fn quoted(key: &Key) -> String {
    serde_json::Value::from(key.name.as_str()).to_string()
}

/// Where each line of a text starts, to find the lines of a byte range in one search.
struct LineStarts(review_core::structure::LineStarts);

impl LineStarts {
    fn of(text: &str) -> Self {
        Self(review_core::structure::LineStarts::of(text))
    }

    /// The zero-based line that holds byte `byte`.
    fn line(&self, byte: usize) -> usize {
        self.0.line(byte)
    }

    /// The zero-based lines that hold a byte of `bytes`, the line of its start when it is
    /// empty.
    fn spanned(&self, bytes: &Range<usize>) -> Range<usize> {
        let first = self.line(bytes.start);
        let last = self.line(bytes.end.saturating_sub(1).max(bytes.start));
        first..last + 1
    }

    /// `bytes`, which a line holds, by that line and their place in it.
    fn on_line(&self, bytes: &Range<usize>) -> LineBytes {
        let start = self.start_of(bytes.start);
        LineBytes {
            line: self.line(bytes.start),
            bytes: bytes.start - start..bytes.end - start,
        }
    }

    /// Where `focus` is in this text.
    fn spot(&self, focus: &Focus) -> Spot {
        Spot {
            lines: self.spanned(&focus.shown),
            changed: vec![self.spanned(&focus.changed)],
            keys: Vec::new(),
            key: None,
            brackets: None,
            container_key: None,
        }
    }

    /// Where a value moved from or to `location` is, in `container`.
    fn moved_spot(&self, location: &Location, container: &Holder) -> Spot {
        let bytes = &container.bytes;
        let close = bytes.end.saturating_sub(1).max(bytes.start);
        Spot {
            key: location.key.as_ref().map(|key| self.on_line(key)),
            brackets: Some([
                self.on_line(&(bytes.start..bytes.start + 1)),
                self.on_line(&(close..close + 1)),
            ]),
            container_key: container.key.as_ref().map(|key| self.on_line(key)),
            ..self.spot(&Focus::value(location))
        }
    }

    /// Where the line that holds byte `byte` starts.
    fn start_of(&self, byte: usize) -> usize {
        self.0.start_of(byte)
    }
}

/// The value at `bytes` of `text`, its lines after the first dedented by the indent of the
/// line it starts on, ending with a line break.
fn value_text(text: &str, starts: &LineStarts, bytes: &Range<usize>) -> String {
    let value = text.get(bytes.clone()).unwrap_or_default();
    let line = text
        .get(starts.start_of(bytes.start)..bytes.start)
        .unwrap_or_default();
    let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
    let mut out = String::with_capacity(value.len() + 1);
    for (index, line) in value.split_inclusive('\n').enumerate() {
        if index == 0 {
            out.push_str(line);
            continue;
        }
        let blank = line.len() - line.trim_start_matches([' ', '\t']).len();
        out.push_str(line.get(blank.min(indent)..).unwrap_or(line));
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Lays out what `folds` says the data view of the file at `path` shows, as section `file`'s
/// rows of `unit`, its first: its entries, which take the place of its text, a lockfile's
/// packages, which preface its text in the file view, or the line that says why its text shows
/// instead, before that text.
///
/// Returns whether the entries took the text's place.
pub(super) fn lay_out(
    layout: &mut Layout,
    file: usize,
    unit: UnitId,
    path: &str,
    folds: &Folds,
) -> bool {
    match folds.data.as_ref().filter(|data| data.path == path) {
        Some(DataView {
            shows:
                DataShows::Entries {
                    entries,
                    expanded,
                    hidden,
                    whole,
                    text_only,
                },
            ..
        }) => {
            section(
                layout,
                Section {
                    file,
                    unit,
                    entries,
                    expanded,
                    hidden: hidden.as_deref(),
                    whole,
                    text_only,
                    once: folds.layout == DiffLayout::Unified,
                },
            );
            true
        }
        // The file view keeps the text after the packages, in file order.
        Some(DataView {
            shows: DataShows::Packages { lockfile, outside },
            ..
        }) => {
            let text_follows = folds.view == DiffView::File;
            super::packages::lay_out(
                layout,
                super::packages::Preface {
                    file,
                    unit,
                    changes: &lockfile.packages,
                    outside,
                    text_follows,
                },
            );
            !text_follows
        }
        // The text stays reviewable, under why it shows instead of the data.
        Some(DataView {
            shows: DataShows::Fallback(note),
            ..
        }) => {
            push_plain(layout, file, unit, RowKind::Info, note.clone());
            false
        }
        None => false,
    }
}

/// What a data file's section shows, for [`section`].
#[derive(Clone, Copy)]
pub(super) struct Section<'s> {
    /// The file's section.
    pub file: usize,
    /// The file's first unit, which every row belongs to, as its file header does.
    pub unit: UnitId,
    /// The entries.
    pub entries: &'s [DataEntry],
    /// The summaries of moves that show their moves.
    pub expanded: &'s HashSet<usize>,
    /// The line saying how many key reorders are hidden, while they are.
    pub hidden: Option<&'s str>,
    /// The units every change of which the view shows.
    pub whole: &'s [UnitId],
    /// The units with a change only the text shows.
    pub text_only: &'s [TextOnly],
    /// Whether a changed line may show once, as the unified layout shows it.
    pub once: bool,
}

/// Pushes a data file's entries as its section's rows, each header naming its path and its
/// values in no file under it, but the moves a folded summary holds.
///
/// Every row belongs to the file's first unit, as its file header does, and to no hunk.
pub(super) fn section(layout: &mut Layout, section: Section<'_>) {
    let Section {
        file,
        unit,
        entries,
        expanded,
        hidden,
        whole,
        text_only,
        once,
    } = section;
    let mut stops = Vec::with_capacity(entries.len() + text_only.len());
    match hidden {
        Some(hidden) => push_plain(layout, file, unit, RowKind::Info, hidden.to_owned()),
        None if entries.is_empty() => {
            push_plain(layout, file, unit, RowKind::Info, SAME_DATA.to_owned());
        }
        None => {}
    }
    for (index, entry) in entries.iter().enumerate() {
        let folded = entry
            .within
            .is_some_and(|summary| !expanded.contains(&summary));
        if folded || (hidden.is_some() && entry.kind == EntryKind::KeyOrder) {
            continue;
        }
        stops.push(DataStop {
            entry: index,
            row: layout.rows.len(),
        });
        let folded = entry.summarizes() && !expanded.contains(&index);
        let (kind, title) = match (&entry.shows, entry.kind) {
            (EntryShows::Moves { .. }, _) => (
                RowKind::DataGroup,
                format!("{} {}", if folded { "▸" } else { "▾" }, entry.title()),
            ),
            (_, EntryKind::Container { .. }) => (RowKind::DataContainer, entry.title()),
            // A summary's moves sit under it, indented as its rows.
            (_, EntryKind::Moved) if entry.within.is_some() => {
                (RowKind::DataMoved, format!("  {}", entry.title()))
            }
            (_, EntryKind::Moved) => (RowKind::DataMoved, entry.title()),
            _ => (RowKind::DataPath, entry.title()),
        };
        layout.rows.push(note_row(
            file,
            unit,
            None,
            Note {
                tag: Some(entry.tag()),
                folded,
                ..Note::plain(kind, title)
            },
        ));
        let mut pusher = Pusher {
            layout,
            file,
            unit,
            hunk: None,
            quiet: false,
            moved: false,
            once,
            slots: 0,
        };
        match &entry.shows {
            EntryShows::Value { text, chunks } => value_rows(&mut pusher, text, chunks),
            EntryShows::Snippets(snippets) => {
                for snippet in snippets {
                    if let Some(label) = &snippet.label {
                        pusher.push(RowKind::Info, label.clone());
                    }
                    value_rows(&mut pusher, &snippet.text, &snippet.chunks);
                }
            }
            EntryShows::Order { old, new } => pusher.push(
                RowKind::Info,
                format!("{} → {}", old.join(", "), new.join(", ")),
            ),
            EntryShows::Nothing | EntryShows::Moves { .. } => {}
        }
    }
    push_text_only(layout, file, unit, entries.len(), text_only, &mut stops);
    let folded = entries
        .iter()
        .enumerate()
        .filter(|&(index, entry)| entry.summarizes() && !expanded.contains(&index))
        .count();
    layout.data = Some(DataRows {
        stops,
        whole: whole.to_vec(),
        text_only: text_only.iter().map(|shown| shown.unit).collect(),
        folded,
        end: None,
    });
}

/// Pushes the rows of `text_only`, the units with a change only the text shows, after a data
/// view's entries, of which there are `first`, each a stop of `stops`.
fn push_text_only(
    layout: &mut Layout,
    file: usize,
    unit: UnitId,
    first: usize,
    text_only: &[TextOnly],
    stops: &mut Vec<DataStop>,
) {
    for (index, shown) in text_only.iter().enumerate() {
        stops.push(DataStop {
            entry: first + index,
            row: layout.rows.len(),
        });
        // The line that names the list belongs to its first unit, so no entry before it
        // takes it in.
        // It reads as a quiet header, set apart from the entry above as a header is.
        if index == 0 {
            push_plain(
                layout,
                file,
                unit,
                RowKind::DataContainer,
                TEXT_ONLY.to_owned(),
            );
        }
        let tag = if shown.open { "open" } else { "reviewed" };
        layout.rows.push(note_row(
            file,
            unit,
            None,
            Note {
                tag: Some(format!("text only · {tag}")),
                ..Note::plain(RowKind::DataPath, format!("hunk at {}", shown.lines))
            },
        ));
    }
}

/// Pushes a value's `chunks` in no file, with the lines of the new version's `text` they
/// leave unchanged between them.
fn value_rows(pusher: &mut Pusher<'_>, text: &str, chunks: &[Chunk]) {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let unchanged = |pusher: &mut Pusher<'_>, range: Range<usize>| {
        for line in lines.get(range).unwrap_or_default() {
            let split = split_line_ending(line);
            pusher.add_cell(StoredCell {
                content_len: split.content.len(),
                ..pusher.cell(RowKind::Context, with_ending(split.content, split.ending))
            });
        }
    };
    let mut at = 0;
    for chunk in chunks {
        unchanged(pusher, at..chunk.new.start.max(at));
        pusher.edited_chunk(chunk, None, &OldLines::Nowhere);
        at = chunk.new.end();
    }
    unchanged(pusher, at..lines.len().max(at));
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;
    use indoc::indoc;
    use review_core::structure::{diff_json, diff_toml, diff_yaml};

    use super::super::{Content, Entry};
    use super::*;

    /// The rows of the data view of `old` changed to `new`, unified.
    fn rows_of(old: &str, new: &str) -> eyre::Result<Layout> {
        rows_expanded(old, new, &HashSet::new())
    }

    /// The rows of the data view of `old` changed to `new`, unified, the summaries of moves
    /// `expanded` showing their moves.
    fn rows_expanded(old: &str, new: &str, expanded: &HashSet<usize>) -> eyre::Result<Layout> {
        laid_out(old, new, &diff_json(old, new)?, expanded)
    }

    /// The rows of the data view of TOML `old` changed to `new`, unified.
    fn toml_rows(old: &str, new: &str) -> eyre::Result<Layout> {
        laid_out(old, new, &diff_toml(old, new)?, &HashSet::new())
    }

    /// The rows of the data view of YAML `old` changed to `new`, unified.
    fn yaml_rows(old: &str, new: &str) -> eyre::Result<Layout> {
        laid_out(old, new, &diff_yaml(old, new)?, &HashSet::new())
    }

    /// The rows of the data view of `diff`, between `old` and `new`, unified, the summaries of
    /// moves `expanded` showing their moves.
    fn laid_out(
        old: &str,
        new: &str,
        diff: &StructuralDiff,
        expanded: &HashSet<usize>,
    ) -> eyre::Result<Layout> {
        let entries = data_entries(old, new, diff);
        let mut layout = Layout::default();
        section(
            &mut layout,
            Section {
                file: 0,
                unit: "u1-0".parse()?,
                entries: &entries,
                expanded,
                hidden: None,
                whole: &[],
                text_only: &[],
                once: true,
            },
        );
        Ok(crate::rows::present(
            layout,
            crate::rows::Presentation::default(),
        ))
    }

    /// Each row as its kind and its text.
    fn shown(layout: &Layout) -> Vec<(RowKind, String)> {
        layout
            .rows
            .iter()
            .map(|row| (row.kind(), row_text(row)))
            .collect()
    }

    fn row_text(row: &Entry) -> String {
        match &row.body {
            Content::Code(cell) => cell.borrow().code().to_owned(),
            Content::Note(note) => match &note.tag {
                Some(tag) => format!("{} [{tag}]", note.text),
                None => note.text.clone(),
            },
            Content::Context(_) | Content::Pair(_) => String::new(),
        }
    }

    /// A short reword shows once, its inserted word marked and its deleted word shown deleted.
    #[test]
    fn a_short_reword_shows_once() -> eyre::Result<()> {
        let layout = rows_of(
            r#"{"title": "Fix the parser"}"#,
            r#"{"title": "Fix the lexer"}"#,
        )?;
        assert_eq!(
            shown(&layout),
            [
                (RowKind::DataPath, "/title [changed · L1 → L1]".to_owned()),
                (RowKind::Edited, r#""Fix the parserlexer""#.to_owned()),
            ]
        );
        assert!(layout.rows.iter().all(|row| row.hunk.is_none()), "no hunk");
        assert_eq!(
            layout.data,
            Some(DataRows {
                stops: vec![DataStop { entry: 0, row: 0 }],
                whole: Vec::new(),
                text_only: Vec::new(),
                folded: 0,
                end: None,
            })
        );
        Ok(())
    }

    /// A long reword shows its old value above its new one, the words that changed marked.
    #[test]
    fn a_long_reword_shows_old_above_new() -> eyre::Result<()> {
        let old = indoc! {r#"
            {
              "note": "The parser reads every token of the file once and keeps its place in a stack of open scopes"
            }
        "#};
        let new = indoc! {r#"
            {
              "note": "The lexer splits the whole file into tokens before a parser builds the tree from them"
            }
        "#};
        let layout = rows_of(old, new)?;
        let kinds: Vec<RowKind> = layout.rows.iter().map(Entry::kind).collect();
        assert_eq!(kinds, [RowKind::DataPath, RowKind::Removed, RowKind::Added]);
        let Some(Content::Code(added)) = layout.rows.get(2).map(|row| &row.body) else {
            panic!("an added line");
        };
        assert!(!added.highlights.is_empty(), "the changed words are marked");
        assert_eq!(added.head, None, "a value's lines are in no file");
        Ok(())
    }

    /// A multi-line object added deeper in the document shows whole, dedented to its first
    /// line, without word marks.
    #[test]
    fn an_added_object_shows_whole_and_dedented() -> eyre::Result<()> {
        let old = indoc! {r#"
            {
              "entries": []
            }
        "#};
        let new = indoc! {r#"
            {
              "entries": [
                {
                  "title": "New",
                  "tags": ["a"]
                }
              ]
            }
        "#};
        let layout = rows_of(old, new)?;
        assert_eq!(
            shown(&layout),
            [
                (RowKind::DataPath, "/entries/0 [added · L3–6]".to_owned()),
                (RowKind::Added, "{".to_owned()),
                (RowKind::Added, r#"  "title": "New","#.to_owned()),
                (RowKind::Added, r#"  "tags": ["a"]"#.to_owned()),
                (RowKind::Added, "}".to_owned()),
            ]
        );
        Ok(())
    }

    /// A key reorder names the keys in both orders.
    #[test]
    fn a_key_reorder_names_both_orders() -> eyre::Result<()> {
        let layout = rows_of(r#"{"a": 1, "b": 2, "c": 3}"#, r#"{"b": 2, "a": 1, "c": 3}"#)?;
        assert_eq!(
            shown(&layout),
            [
                (
                    RowKind::DataPath,
                    "(the whole document) [key order · L1 → L1]".to_owned()
                ),
                (RowKind::Info, r#""a", "b", "c" → "b", "a", "c""#.to_owned()),
            ]
        );
        Ok(())
    }

    /// Keys show as quoted JSON strings, so a key that holds a comma reads as one key and a
    /// swap never reads as the same order.
    #[test]
    fn a_key_reorder_quotes_its_keys() -> eyre::Result<()> {
        let layout = rows_of(r#"{"a": 1, "a, a": 2}"#, r#"{"a, a": 2, "a": 1}"#)?;
        let order = layout.rows.get(1).map(row_text);
        assert_eq!(order.as_deref(), Some(r#""a", "a, a" → "a, a", "a""#));
        Ok(())
    }

    /// A key spelled with other escapes shows its whole member in each version, and its key is
    /// what changed; the value alone, unchanged, would show nothing.
    #[test]
    fn a_respelled_key_shows_its_member() -> eyre::Result<()> {
        let old = r#"{"a": 1}"#;
        let escaped = format!(r#""{}u0061""#, '\\');
        let new = old.replace(r#""a""#, &escaped);
        let diff = diff_json(old, &new)?;
        let entries = data_entries(old, &new, &diff);
        let [entry] = entries.as_slice() else {
            eyre::bail!("expected one entry, got {entries:?}");
        };
        let EntryShows::Value { text, chunks } = &entry.shows else {
            eyre::bail!("expected a value, got {:?}", entry.shows);
        };
        assert_eq!(text, &format!("{escaped}: 1\n"));
        assert!(!chunks.is_empty(), "the member changed");
        let changed = |spot: &Option<Spot>| {
            spot.as_ref()
                .map(|spot| spot.changed.clone())
                .unwrap_or_default()
        };
        // Both keys are on the first line.
        let first = std::slice::from_ref(&(0..1));
        assert_eq!(changed(&entry.old), first);
        assert_eq!(changed(&entry.new), first);
        Ok(())
    }

    /// Versions with the same data in another layout show one row that says so, and no entry.
    #[test]
    fn the_same_data_says_so() -> eyre::Result<()> {
        let layout = rows_of(
            r#"{"a":[1,2],"b":{"c":true}}"#,
            indoc! {r#"
                {
                  "a": [1, 2],
                  "b": { "c": true }
                }
            "#},
        )?;
        assert_eq!(shown(&layout), [(RowKind::Info, SAME_DATA.to_owned())]);
        assert_eq!(layout.data, Some(DataRows::default()));
        Ok(())
    }

    /// An entry's rows run from its header to its last row, and every row finds its entry.
    #[test]
    fn entries_own_their_rows() -> eyre::Result<()> {
        let layout = rows_of(r#"{"a": 1, "b": 2}"#, r#"{"a": 3, "b": 4}"#)?;
        // A scalar that keeps nothing shows its old line above its new one.
        assert_eq!(layout.entry_rows(0), Some(0..3));
        assert_eq!(layout.entry_rows(1), Some(3..6));
        assert_eq!(layout.entry_at(4), Some(1));
        assert_eq!(layout.entry_rows(2), None);
        Ok(())
    }

    /// Unreleased entries released together, one reworded and one new among them.
    const UNRELEASED: &str = indoc! {r#"
        {
          "unreleased": [
            {"title": "first"},
            {"title": "second"},
            {"title": "third"},
            {"title": "fourth"}
          ]
        }
    "#};

    /// The release of [`UNRELEASED`].
    const RELEASED: &str = indoc! {r#"
        {
          "unreleased": [],
          "releases": [
            {
              "version": "v1",
              "entries": [
                {"title": "first"},
                {"title": "second, reworded"},
                {"title": "new"},
                {"title": "third"},
                {"title": "fourth"}
              ]
            }
          ]
        }
    "#};

    /// The moves between the same two arrays show as one summary, folded, where the first of
    /// them stands in the new version, though values added among them split their run; and
    /// each container and remaining value shows once, in its place.
    #[test]
    fn moves_fold_under_one_summary() -> eyre::Result<()> {
        let layout = rows_of(UNRELEASED, RELEASED)?;
        let headers: Vec<(RowKind, String)> = shown(&layout)
            .into_iter()
            .filter(|(kind, _)| kind.is_data_header())
            .collect();
        assert_eq!(
            headers,
            [
                (RowKind::DataPath, "/unreleased/1 [removed · L4]".to_owned()),
                (
                    RowKind::DataContainer,
                    "/releases [added array · contains moved entries · L3]".to_owned()
                ),
                (
                    RowKind::DataContainer,
                    "/releases/0 [added object · contains moved entries · L4]".to_owned()
                ),
                (
                    RowKind::DataPath,
                    "/releases/0/version [added · L5]".to_owned()
                ),
                (
                    RowKind::DataContainer,
                    "/releases/0/entries [added array · contains moved entries · L6]".to_owned()
                ),
                (
                    RowKind::DataGroup,
                    "▸ 3 entries moved from /unreleased to /releases/0/entries \
                     [moved · L3–6 → L7–11]"
                        .to_owned()
                ),
                (
                    RowKind::DataPath,
                    "/releases/0/entries/1 [added · L8]".to_owned()
                ),
                (
                    RowKind::DataPath,
                    "/releases/0/entries/2 [added · L9]".to_owned()
                ),
            ]
        );
        let stops = layout.data.as_ref().map_or(0, |data| data.stops.len());
        assert_eq!(
            stops,
            headers.len(),
            "a folded summary stands for its moves"
        );
        let group = layout
            .rows
            .iter()
            .filter_map(Entry::note)
            .find(|note| note.kind == RowKind::DataGroup);
        assert_eq!(group.map(Note::hint), Some(Some("⏎ expands")));
        Ok(())
    }

    /// An expanded summary shows all its moves under it in the new version's order, each
    /// naming both paths, before the values added among them.
    #[test]
    fn an_expanded_summary_shows_its_moves() -> eyre::Result<()> {
        let entries = data_entries(UNRELEASED, RELEASED, &diff_json(UNRELEASED, RELEASED)?);
        let summary = entries
            .iter()
            .position(DataEntry::summarizes)
            .unwrap_or_default();
        let layout = rows_expanded(UNRELEASED, RELEASED, &HashSet::from([summary]))?;
        let tail: Vec<String> = shown(&layout)
            .into_iter()
            .filter(|(kind, _)| kind.is_data_header())
            .skip(5)
            .map(|(_, text)| text)
            .collect();
        assert_eq!(
            tail,
            [
                "▾ 3 entries moved from /unreleased to /releases/0/entries \
                 [moved · L3–6 → L7–11]",
                "  /unreleased/0 → /releases/0/entries/0 [moved · L3 → L7]",
                "  /unreleased/2 → /releases/0/entries/3 [moved · L5 → L10]",
                "  /unreleased/3 → /releases/0/entries/4 [moved · L6 → L11]",
                "/releases/0/entries/1 [added · L8]",
                "/releases/0/entries/2 [added · L9]",
            ]
        );
        assert_eq!(
            layout.data.as_ref().map(|data| data.stops.len()),
            Some(entries.len())
        );
        assert_eq!(
            layout.entry_at(layout.row_count() - 1),
            Some(entries.len() - 1)
        );
        Ok(())
    }

    /// A value removed and added at one index, as the values around it moved, shows as removed
    /// and added, its value under each; and a member whose key is respelled where it went shows
    /// inside the addition that holds it, its new key spelled as it is.
    #[test]
    fn what_never_moves_shows_its_text() -> eyre::Result<()> {
        let layout = rows_of("[10, 20, 99, 30, 40]", "[30, 40, 99, 10, 20]")?;
        assert_eq!(
            shown(&layout).get(..4),
            Some(
                [
                    (RowKind::DataPath, "/2 [removed · L1]".to_owned()),
                    (RowKind::Removed, "99".to_owned()),
                    (RowKind::DataPath, "/2 [added · L1]".to_owned()),
                    (RowKind::Added, "99".to_owned()),
                ]
                .as_slice()
            )
        );

        let old = r#"{"draft": {"title": {"id": 17}}, "done": []}"#;
        // The escape is written out here, so the source holds the six characters it is.
        let respelled = format!(r#"{{"t{}u0069tle": {{"id": 17}}}}"#, '\\');
        let new = format!(r#"{{"draft": {{}}, "done": [{respelled}]}}"#);
        let layout = rows_of(old, &new)?;
        assert!(
            shown(&layout)
                .iter()
                .any(|(kind, text)| *kind == RowKind::Added && *text == respelled),
            "{:?}",
            shown(&layout)
        );
        Ok(())
    }

    /// An added member whose key is spelled with escapes shows key and value, since its path
    /// names the key decoded: here the one left beside a move that split the object holding
    /// both; a plainly spelled one shows its value alone.
    #[test]
    fn an_added_member_shows_its_escaped_key() -> eyre::Result<()> {
        let old = r#"{"draft": {"title": 17, "keep": 42}, "done": []}"#;
        // The escape is written out here, so the source holds the six characters it is.
        let key = format!(r#""t{}u0069tle""#, '\\');
        let new = format!(r#"{{"draft": {{}}, "done": [{{{key}: 17, "keep": 42}}]}}"#);
        let layout = rows_of(old, &new)?;
        let rows = shown(&layout);
        let at = rows
            .iter()
            .position(|(_, text)| text.starts_with("/done/0/title "))
            .ok_or_else(|| eyre::eyre!("no entry for the member: {rows:?}"))?;
        assert_eq!(
            rows.get(at + 1),
            Some(&(RowKind::Added, format!("{key}: 17"))),
            "{rows:?}"
        );
        let layout = rows_of(r#"{"a": 1}"#, r#"{"a": 1, "b": 2}"#)?;
        assert_eq!(
            shown(&layout).get(1),
            Some(&(RowKind::Added, "2".to_owned()))
        );
        Ok(())
    }

    /// A container a move split shows its key on its header as its version spells it, when
    /// that has escapes, which its path, naming the key decoded, would not show; a plainly
    /// spelled one shows its path alone.
    #[test]
    fn a_split_container_shows_its_escaped_key() -> eyre::Result<()> {
        let old = r#"{"draft": {"entries": [42]}, "done": []}"#;
        // The escape is written out here, so the source holds the six characters it is.
        let key = format!(r#""entr{}u0069es""#, '\\');
        let new = format!(r#"{{"draft": {{"entries": []}}, "done": [{{{key}: [42, 43]}}]}}"#);
        let containers = |layout: &Layout| -> Vec<String> {
            shown(layout)
                .into_iter()
                .filter(|(kind, _)| *kind == RowKind::DataContainer)
                .map(|(_, text)| text)
                .collect()
        };
        assert_eq!(
            containers(&rows_of(old, &new)?),
            [
                "/done/0 [added object · contains moved entries · L1]".to_owned(),
                format!("/done/0/entries · {key} [added array · contains moved entries · L1]"),
            ]
        );
        let plain = new.replace(&key, r#""entries""#);
        assert_eq!(
            containers(&rows_of(old, &plain)?),
            [
                "/done/0 [added object · contains moved entries · L1]",
                "/done/0/entries [added array · contains moved entries · L1]",
            ]
        );
        Ok(())
    }

    /// Moves group by the two containers they went between, wherever they stand among one
    /// another: entries from two lists interleaved in one release show as two summaries, each
    /// where its first move stands, and a lone move shows as itself.
    #[test]
    fn moves_group_by_their_containers() -> eyre::Result<()> {
        let old = indoc! {r#"
            {
              "todo": [{"t": "a1"}, {"t": "a2"}],
              "later": [{"t": "b1"}, {"t": "b2"}],
              "lone": {"t": "c"}
            }
        "#};
        let new = indoc! {r#"
            {
              "todo": [],
              "later": [],
              "done": [{"t": "a1"}, {"t": "b1"}, {"t": "a2"}, {"t": "b2"}, {"t": "c"}]
            }
        "#};
        let headers = |layout: &Layout| -> Vec<String> {
            shown(layout)
                .into_iter()
                .filter(|(kind, _)| kind.is_data_header())
                .map(|(_, text)| text)
                .collect()
        };
        assert_eq!(
            headers(&rows_of(old, new)?),
            [
                "/done [added array · contains moved entries · L4]",
                "▸ 2 entries moved from /todo to /done [moved · L2 → L4]",
                "▸ 2 entries moved from /later to /done [moved · L3 → L4]",
                "/lone → /done/4 [moved · L4 → L4]",
            ]
        );
        let entries = data_entries(old, new, &diff_json(old, new)?);
        let summaries: HashSet<usize> = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| entry.summarizes().then_some(index))
            .collect();
        assert_eq!(
            headers(&rows_expanded(old, new, &summaries)?),
            [
                "/done [added array · contains moved entries · L4]",
                "▾ 2 entries moved from /todo to /done [moved · L2 → L4]",
                "  /todo/0 → /done/0 [moved · L2 → L4]",
                "  /todo/1 → /done/2 [moved · L2 → L4]",
                "▾ 2 entries moved from /later to /done [moved · L3 → L4]",
                "  /later/0 → /done/1 [moved · L3 → L4]",
                "  /later/1 → /done/3 [moved · L3 → L4]",
                "/lone → /done/4 [moved · L4 → L4]",
            ]
        );
        Ok(())
    }

    /// A changed TOML value shows its declaration with its real lines, its changed words
    /// marked as any short reword's are.
    #[test]
    fn a_toml_value_shows_its_declaration() -> eyre::Result<()> {
        let old = indoc! {r#"
            [package]
            name = "demo"
            version = "0.1.0"
        "#};
        let new = old.replace("0.1.0", "0.1.1");
        assert_eq!(
            shown(&toml_rows(old, &new)?),
            [
                (
                    RowKind::DataPath,
                    "/package/version [changed · L3 → L3]".to_owned()
                ),
                (RowKind::Edited, r#"version = "0.1.01""#.to_owned()),
            ]
        );
        Ok(())
    }

    /// A TOML multi-line string's lines keep their indentation, which is its content: a line
    /// indented one space more shows changed, though the key above it is indented further.
    #[test]
    fn a_toml_string_keeps_its_indentation() -> eyre::Result<()> {
        let old = indoc! {r#"
            [package]
              description = """
             second
            """
        "#};
        let new = old.replace(" second", "  second");
        assert_eq!(
            shown(&toml_rows(old, &new)?),
            [
                (
                    RowKind::DataPath,
                    "/package/description [changed · L2–4 → L2–4]".to_owned()
                ),
                (RowKind::Context, r#"  description = """"#.to_owned()),
                (RowKind::Edited, "  second".to_owned()),
                (RowKind::Context, r#"""""#.to_owned()),
            ]
        );
        Ok(())
    }

    /// A TOML table declared in two places shows each run of its declarations, the header
    /// naming the first's lines and a line above the second naming its own, so no lines show
    /// twice.
    #[test]
    fn a_split_toml_table_shows_each_run() -> eyre::Result<()> {
        let old = indoc! {"
            [patch.x]
            y = 1
        "};
        let new = indoc! {r#"
            [workspace]
            members = ["a"]

            [patch.x]
            y = 1

            [workspace.dependencies]
            serde = "1"
        "#};
        assert_eq!(
            shown(&toml_rows(old, new)?),
            [
                (RowKind::DataPath, "/workspace [added · L1–2]".to_owned()),
                (RowKind::Added, "[workspace]".to_owned()),
                (RowKind::Added, r#"members = ["a"]"#.to_owned()),
                (RowKind::Info, "⋯ L7–8".to_owned()),
                (RowKind::Added, "[workspace.dependencies]".to_owned()),
                (RowKind::Added, r#"serde = "1""#.to_owned()),
            ]
        );
        Ok(())
    }

    /// A changed YAML value shows its member as the file spells it, from the start of its line
    /// with its indentation, under its path in the first document.
    #[test]
    fn a_yaml_value_shows_its_member() -> eyre::Result<()> {
        let old = indoc! {"
            spec:
              replicas: 2
              paused: false
        "};
        let new = old.replace("replicas: 2", "replicas: 3");
        assert_eq!(
            shown(&yaml_rows(old, &new)?),
            [
                (
                    RowKind::DataPath,
                    "/0/spec/replicas [changed · L2 → L2]".to_owned()
                ),
                (RowKind::Edited, "  replicas: 23".to_owned()),
            ]
        );
        Ok(())
    }

    /// A YAML block scalar shows its header and its lines as the file has them, never dedented:
    /// a line indented one space more shows changed, and an added block sequence element shows
    /// with its `-`.
    #[test]
    fn a_yaml_block_scalar_keeps_its_indentation() -> eyre::Result<()> {
        let old = indoc! {"
            steps:
              - run: |
                  cargo build
                  cargo test
        "};
        let new = old.replace("    cargo test", "     cargo test");
        assert_eq!(
            shown(&yaml_rows(old, &new)?),
            [
                (
                    RowKind::DataPath,
                    "/0/steps/0/run [changed · L2–4 → L2–4]".to_owned()
                ),
                (RowKind::Context, "run: |".to_owned()),
                (RowKind::Context, "      cargo build".to_owned()),
                (RowKind::Edited, "       cargo test".to_owned()),
            ]
        );

        let added = format!("{old}  - run: cargo doc\n");
        assert_eq!(
            shown(&yaml_rows(old, &added)?),
            [
                (RowKind::DataPath, "/0/steps/1 [added · L5]".to_owned()),
                (RowKind::Added, "  - run: cargo doc".to_owned()),
            ]
        );
        Ok(())
    }

    /// A block scalar whose `- run: |2-` line moved deeper, its lines unchanged, decodes
    /// otherwise; its member reads alike from `run:` in both versions, so it shows from the
    /// start of its line, where the indentation that changed its value shows.
    #[test]
    fn a_yaml_value_changed_by_its_line_shows_that_line() -> eyre::Result<()> {
        let old = indoc! {"
            steps:
              - run: |2-
                    body
        "};
        let new = indoc! {"
            steps:
                - run: |2-
                    body
        "};
        assert_eq!(
            shown(&yaml_rows(old, new)?),
            [
                (
                    RowKind::DataPath,
                    "/0/steps/0/run [changed · L2–3 → L2–3]".to_owned()
                ),
                (RowKind::Edited, "    - run: |2-".to_owned()),
                (RowKind::Context, "        body".to_owned()),
            ]
        );
        Ok(())
    }
}
