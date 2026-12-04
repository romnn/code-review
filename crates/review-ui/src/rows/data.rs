//! A data file's changes by path, laid out in place of its text while its data view is on
//! (ADR 17).
//!
//! [`data_entries`] turns the engine's comparison of two versions of a JSON document into
//! entries, one per change, each with its path, its kind, its lines in each version and the
//! text of its values; [`section`] lays them out as rows: a header row per entry naming its
//! path, then its values as a chunk in no file, the words that changed marked by the engine's
//! edit script as any changed line is.
//!
//! The rows belong to no hunk: nothing in a data view is marked, so it shows no bars, badges
//! or ruler marks, and the review keys refuse there.

use std::ops::Range;
use std::sync::Arc;

use review_core::UnitId;
use review_core::analysis::Chunk;
use review_core::split_line_ending;
use review_core::structure::{DataEdit, Location, PathPart, StructuralDiff};

use super::{
    Cell, Folds, Layout, Note, OldLines, Pusher, RowKind, note_row, push_plain, with_ending,
};
use crate::config::DiffLayout;

/// What the row of a data file whose versions hold the same data says.
pub const SAME_DATA: &str = "The data is the same: only its layout changed.";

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
    Entries(Arc<Vec<DataEntry>>),
    /// The file's text, under this line, which says why the data cannot show.
    Fallback(String),
}

/// What kind of change an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// A value only the new version has.
    Added,
    /// A value only the old version has.
    Removed,
    /// A value replaced whole: a scalar spelled differently, or a value of another type.
    Changed,
    /// An object whose kept members appear in another order.
    KeyOrder,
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
        }
    }
}

/// Where an entry is in one version of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spot {
    /// Its bytes in that version.
    pub bytes: Range<usize>,
    /// The zero-based lines that hold them.
    pub lines: Range<usize>,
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
    /// An object's kept members by key, in each version's order.
    Order {
        /// The keys in the old order.
        old: Vec<String>,
        /// The keys in the new order.
        new: Vec<String>,
    },
}

/// One change in a data file: what its header says and what shows under it.
#[derive(Debug, Clone, PartialEq)]
pub struct DataEntry {
    /// The changed value's path, as a JSON Pointer; empty for the whole document.
    pub pointer: String,
    /// What kind of change it is.
    pub kind: EntryKind,
    /// Where it is in the old version; none for an addition.
    pub old: Option<Spot>,
    /// Where it is in the new version; none for a removal.
    pub new: Option<Spot>,
    /// What shows under its header.
    pub shows: EntryShows,
}

impl DataEntry {
    /// The header's text: the path, or what stands for the whole document.
    #[must_use]
    pub fn title(&self) -> String {
        if self.pointer.is_empty() {
            "(the whole document)".to_owned()
        } else {
            self.pointer.clone()
        }
    }

    /// The header's tag: the kind and the one-based lines in each version that has it, such as
    /// `changed · L41 → L57`.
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

    /// Where the entry is in the version its text jumps to: the new one, or the old one for a
    /// removal; `true` with the new one.
    #[must_use]
    pub fn jump(&self) -> Option<(bool, &Spot)> {
        match (&self.new, &self.old) {
            (Some(new), _) => Some((true, new)),
            (None, Some(old)) => Some((false, old)),
            (None, None) => None,
        }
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
    /// The header row of each entry, in row order; empty when the data is the same.
    pub entries: Vec<usize>,
}

impl Layout {
    /// The rows entry `entry` of a data view shows on: its header through its last row
    /// before the air that sets the next one apart.
    #[must_use]
    pub fn entry_rows(&self, entry: usize) -> Option<Range<usize>> {
        let headers = &self.data.as_ref()?.entries;
        let start = *headers.get(entry)?;
        let next = headers.get(entry + 1).copied().unwrap_or(self.rows.len());
        let end = (start + 1..next)
            .rev()
            .find(|&row| {
                self.rows
                    .get(row)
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
        let headers = &self.data.as_ref()?.entries;
        let entry = headers
            .partition_point(|&header| header <= row)
            .checked_sub(1)?;
        self.entry_rows(entry)?.contains(&row).then_some(entry)
    }
}

/// The entries of the changes `diff` found between `old` and `new`, the two versions it
/// compared.
#[must_use]
pub fn data_entries(old: &str, new: &str, diff: &StructuralDiff) -> Vec<DataEntry> {
    let (old_lines, new_lines) = (LineStarts::of(old), LineStarts::of(new));
    let spot = |starts: &LineStarts, bytes: Range<usize>| Spot {
        lines: starts.spanned(&bytes),
        bytes,
    };
    diff.edits
        .iter()
        .map(|edit| match edit {
            DataEdit::Add { new: added } => {
                let text = value_text(new, &new_lines, &added.bytes);
                DataEntry {
                    pointer: added.path.to_string(),
                    kind: EntryKind::Added,
                    old: None,
                    new: Some(spot(&new_lines, added.bytes.clone())),
                    shows: EntryShows::Value {
                        chunks: Chunk::between("", &text),
                        text,
                    },
                }
            }
            DataEdit::Remove { old: removed } => {
                let text = value_text(old, &old_lines, &removed.bytes);
                DataEntry {
                    pointer: removed.path.to_string(),
                    kind: EntryKind::Removed,
                    old: Some(spot(&old_lines, removed.bytes.clone())),
                    new: None,
                    shows: EntryShows::Value {
                        chunks: Chunk::between(&text, ""),
                        text: String::new(),
                    },
                }
            }
            DataEdit::Replace {
                old: before,
                new: after,
            } => {
                let before_text = value_text(old, &old_lines, &before.bytes);
                let text = value_text(new, &new_lines, &after.bytes);
                DataEntry {
                    pointer: after.path.to_string(),
                    kind: EntryKind::Changed,
                    old: Some(spot(&old_lines, before.bytes.clone())),
                    new: Some(spot(&new_lines, after.bytes.clone())),
                    shows: EntryShows::Value {
                        chunks: Chunk::between(&before_text, &text),
                        text,
                    },
                }
            }
            DataEdit::KeyOrder {
                path,
                old: before,
                new: after,
            } => DataEntry {
                pointer: path.to_string(),
                kind: EntryKind::KeyOrder,
                old: members(before).map(|bytes| spot(&old_lines, bytes)),
                new: members(after).map(|bytes| spot(&new_lines, bytes)),
                shows: EntryShows::Order {
                    old: before.iter().map(key_name).collect(),
                    new: after.iter().map(key_name).collect(),
                },
            },
        })
        .collect()
}

/// The bytes from the first of `members`' keys to the end of the last of their values.
fn members(members: &[Location]) -> Option<Range<usize>> {
    let start = members
        .iter()
        .map(|member| {
            member
                .key
                .as_ref()
                .map_or(member.bytes.start, |key| key.start)
        })
        .min()?;
    let end = members.iter().map(|member| member.bytes.end).max()?;
    Some(start..end)
}

/// The key of an object member, as its path's last step names it.
fn key_name(member: &Location) -> String {
    match member.path.parts().last() {
        Some(PathPart::Key(key)) => key.clone(),
        Some(PathPart::Index(index)) => index.to_string(),
        None => String::new(),
    }
}

/// Where each line of a text starts, to find the lines of a byte range in one search.
struct LineStarts(Vec<usize>);

impl LineStarts {
    fn of(text: &str) -> Self {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(at, _)| at + 1));
        Self(starts)
    }

    /// The zero-based line that holds byte `byte`.
    fn line(&self, byte: usize) -> usize {
        self.0
            .partition_point(|&start| start <= byte)
            .saturating_sub(1)
    }

    /// The zero-based lines that hold a byte of `bytes`, the line of its start when it is
    /// empty.
    fn spanned(&self, bytes: &Range<usize>) -> Range<usize> {
        let first = self.line(bytes.start);
        let last = self.line(bytes.end.saturating_sub(1).max(bytes.start));
        first..last + 1
    }

    /// Where the line that holds byte `byte` starts.
    fn start_of(&self, byte: usize) -> usize {
        self.0.get(self.line(byte)).copied().unwrap_or(0)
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
/// rows of `unit`, its first: its entries, which take the place of its text, or the line that
/// says why its text shows instead, before that text.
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
            shows: DataShows::Entries(entries),
            ..
        }) => {
            section(
                layout,
                file,
                unit,
                entries,
                folds.layout == DiffLayout::Unified,
            );
            true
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

/// Pushes a data file's `entries` as its section's rows, each header naming its path and its
/// values in no file under it; `once` says whether a changed line may show once, as the
/// unified layout shows it.
///
/// Every row belongs to `unit`, the file's first, as its file header does, and to no hunk.
pub(super) fn section(
    layout: &mut Layout,
    file: usize,
    unit: UnitId,
    entries: &[DataEntry],
    once: bool,
) {
    let mut headers = Vec::with_capacity(entries.len());
    if entries.is_empty() {
        push_plain(layout, file, unit, RowKind::Info, SAME_DATA.to_owned());
    }
    for entry in entries {
        headers.push(layout.rows.len());
        layout.rows.push(note_row(
            file,
            unit,
            None,
            Note {
                tag: Some(entry.tag()),
                ..Note::plain(RowKind::DataPath, entry.title())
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
        };
        match &entry.shows {
            EntryShows::Value { text, chunks } => value_rows(&mut pusher, text, chunks),
            EntryShows::Order { old, new } => pusher.push(
                RowKind::Info,
                format!("{} → {}", old.join(", "), new.join(", ")),
            ),
        }
    }
    layout.data = Some(DataRows { entries: headers });
}

/// Pushes a value's `chunks` in no file, with the lines of the new version's `text` they
/// leave unchanged between them.
fn value_rows(pusher: &mut Pusher<'_>, text: &str, chunks: &[Chunk]) {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let unchanged = |pusher: &mut Pusher<'_>, range: Range<usize>| {
        for line in lines.get(range).unwrap_or_default() {
            let split = split_line_ending(line);
            pusher.add_cell(Cell {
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
    use review_core::structure::diff_json;

    use super::super::{Body, Row};
    use super::*;

    /// The rows of the data view of `old` changed to `new`, unified.
    fn rows_of(old: &str, new: &str) -> eyre::Result<Layout> {
        let diff = diff_json(old, new)?;
        let entries = data_entries(old, new, &diff);
        let mut layout = Layout::default();
        let unit: UnitId = "u1-0".parse()?;
        section(&mut layout, 0, unit, &entries, true);
        Ok(layout)
    }

    /// Each row as its kind and its text.
    fn shown(layout: &Layout) -> Vec<(RowKind, String)> {
        layout
            .rows
            .iter()
            .map(|row| (row.kind(), row_text(row)))
            .collect()
    }

    fn row_text(row: &Row) -> String {
        match &row.body {
            Body::Code(cell) => cell.code().to_owned(),
            Body::Note(note) => match &note.tag {
                Some(tag) => format!("{} [{tag}]", note.text),
                None => note.text.clone(),
            },
            Body::Pair(_) => String::new(),
        }
    }

    /// A short reword shows once, its inserted word marked and its deleted word struck out.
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
        assert_eq!(layout.data, Some(DataRows { entries: vec![0] }));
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
        let kinds: Vec<RowKind> = layout.rows.iter().map(Row::kind).collect();
        assert_eq!(kinds, [RowKind::DataPath, RowKind::Removed, RowKind::Added]);
        let Some(Body::Code(added)) = layout.rows.get(2).map(|row| &row.body) else {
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
                (RowKind::Info, "a, b, c → b, a, c".to_owned()),
            ]
        );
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
}
