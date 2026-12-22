//! The layout laws of PLAN.md's visual grammar, checked on the rows of one file's diff.
//!
//! A block is the rows between two rules that leave file lines out, a gap's or a unit's, folded
//! or a hidden noise change, or the layout's edges; air between rows ends none, and so does a
//! gap of no line.
//!
//! - L1: no header row splits code whose lines are adjacent in one version of one file: its
//!   base, its head or a head as it was reviewed; a line a move leaves counts in the base of the
//!   file it leaves, whether that is the row's file or another.
//! - L2: no header's text appears twice in one block, whatever state its glyph shows.
//! - L3: the nearest header above every row of code in its block, context included, belongs to
//!   that row's own unit.

use std::collections::{HashMap, HashSet};

use super::{Body, Cell, Layout, Note, RowKind, header_text, spelled_row};
use crate::config::DiffLayout;
use crate::state::SideKey;

/// A version of a file whose lines the rows show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Version<'a> {
    /// The base of the file at this path there.
    Base(&'a str),
    /// The head of the file section, by index.
    Head(usize),
    /// A head as it was reviewed at an earlier revision.
    Reviewed(&'a SideKey),
}

/// Each break of a layout law in the unified `layout`, naming the law and the rows.
pub(crate) fn broken_laws(layout: &Layout) -> Vec<String> {
    assert_eq!(
        layout.presentation.layout,
        DiffLayout::Unified,
        "the laws read the unified layout"
    );
    let rows = layout.all_rows();
    let mut broken = Vec::new();
    // The block so far: its headers' texts, its nearest header, and the row and line of each
    // version's last line it showed.
    let mut texts = HashSet::new();
    let mut nearest: Option<usize> = None;
    let mut last: HashMap<Version, (usize, usize)> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        match &row.body {
            Body::Note(note) if ends_block(note) => {
                texts.clear();
                nearest = None;
                last.clear();
            }
            Body::Note(note) if note.kind == RowKind::Header => {
                let text = header_text(note);
                if !texts.insert(text.clone()) {
                    broken.push(format!("L2 row {index}: `{text}` again in its block"));
                }
                nearest = Some(index);
            }
            Body::Code(cell) => {
                let mut split = None;
                let section = &layout.files[row.file];
                let base = section.old_path.as_deref().unwrap_or(&section.path);
                for (version, line) in lines(row.file, base, cell) {
                    if let (Some(&(before, before_line)), Some(header)) =
                        (last.get(&version), nearest)
                        && header > before
                        && line == before_line + 1
                    {
                        split.get_or_insert((header, before));
                    }
                    last.insert(version, (index, line));
                }
                if let Some((header, before)) = split {
                    broken.push(format!(
                        "L1 row {header}: `{}` splits rows {before} and {index}, adjacent in the \
                         file: `{}` and `{}`",
                        spelled_row(&rows[header]),
                        spelled_row(&rows[before]),
                        spelled_row(row),
                    ));
                }
                if let Some(header) = nearest
                    && rows[header].unit != row.unit
                {
                    broken.push(format!(
                        "L3 row {index}: `{}` under `{}` (row {header}), another unit's header",
                        spelled_row(row),
                        spelled_row(&rows[header]),
                    ));
                }
            }
            Body::Note(_) | Body::Pair(_) => {}
        }
    }
    broken
}

/// Whether `note`'s row ends a block: a file's header, a unit's rule, folded or a hidden noise
/// change, or a gap's that leaves out a line, whose count only its text carries, such as
/// `12 unchanged lines`.
fn ends_block(note: &Note) -> bool {
    match note.kind {
        RowKind::FileHeader | RowKind::Fold => true,
        RowKind::Gap => note.text.split(' ').next() != Some("0"),
        _ => false,
    }
}

/// The lines `cell`, a row of file section `file` whose base is at path `base`, shows, each in
/// its version: a base line of a move's source in the base of the file the move leaves.
fn lines<'a>(
    file: usize,
    base: &'a str,
    cell: &Cell<'a>,
) -> impl Iterator<Item = (Version<'a>, usize)> {
    let base = cell.source.map_or(base, |source| source.side.path.as_str());
    [
        cell.base.map(|line| (Version::Base(base), line)),
        cell.head.map(|head| (Version::Head(file), head.line)),
        cell.reviewed
            .map(|reviewed| (Version::Reviewed(reviewed.side), reviewed.line)),
    ]
    .into_iter()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rows::{
        Badge, Content, Entry, FileSection, HeadLine, ReviewedLine, SourceLine, code_row, note_row,
        plain_cell,
    };
    use review_core::{ObjectId, UnitId};

    /// Unit `index` of revision 1.
    fn unit(index: usize) -> UnitId {
        format!("u1-{index}").parse().unwrap()
    }

    /// The header of `unit`, saying `fn apply (changed since revision 1)` with `badge`'s glyph.
    fn header(unit: UnitId, badge: Badge) -> Entry {
        let note = Note {
            scope: Some("fn apply".to_owned()),
            tag: Some("changed since revision 1".to_owned()),
            badge: Some(badge),
            ..Note::plain(RowKind::Header, "L20–21".to_owned())
        };
        note_row(0, unit, Some(0), note)
    }

    /// A row of `unit`'s code, `kind`, at `base` and `head`, zero-based.
    fn code(unit: UnitId, kind: RowKind, base: Option<usize>, head: Option<usize>) -> Entry {
        let mut cell = plain_cell(kind, "let total = 0;".to_owned());
        cell.base = base;
        cell.head = head.map(|line| HeadLine {
            path: "src/apply.rs".to_owned(),
            line,
        });
        code_row(0, unit, Some(0), cell)
    }

    /// The version of `path` whose blob is all `digit`.
    fn side(path: &str, digit: char) -> SideKey {
        SideKey {
            oid: ObjectId::parse(&digit.to_string().repeat(40)).unwrap(),
            path: path.to_owned(),
        }
    }

    /// A gap's rule leaving out `count` lines.
    fn gap(count: usize) -> Entry {
        let text = format!("{count} unchanged lines");
        note_row(0, unit(0), None, Note::plain(RowKind::Gap, text))
    }

    /// The laws `rows`, all of `src/apply.rs`, break, by law.
    fn broken(rows: Vec<Entry>) -> Vec<String> {
        let mut layout = Layout::from_rows(rows);
        layout.files = vec![FileSection {
            path: "src/apply.rs".to_owned(),
            old_path: None,
            added: 0,
            removed: 0,
            reviewed: 0,
            total: 0,
            flagged: 0,
            changed: 0,
            formatting_only: false,
            moved: false,
            noise: None,
            header_row: 0,
            has_head: true,
            lines: None,
            units: vec![unit(0), unit(1)],
            change: None,
        }];
        broken_laws(&layout)
            .into_iter()
            .map(|violation| violation.chars().take(2).collect())
            .collect()
    }

    /// Air between two headers of one block leaves them in it, so the second repeats the
    /// first.
    #[test]
    fn a_spacer_does_not_end_a_block() {
        let spacer = note_row(
            0,
            unit(0),
            None,
            Note::plain(RowKind::Spacer, String::new()),
        );
        let rows = vec![
            header(unit(0), Badge::Changed),
            code(unit(0), RowKind::Added, None, Some(4)),
            spacer,
            header(unit(0), Badge::Changed),
            code(unit(0), RowKind::Added, None, Some(9)),
        ];
        assert_eq!(broken(rows), ["L2"]);
    }

    /// A header between base lines 20 and 21 splits them though an added line stands between
    /// it and the second.
    #[test]
    fn adjacency_is_per_version() {
        let rows = vec![
            code(unit(0), RowKind::Removed, Some(20), None),
            header(unit(0), Badge::Changed),
            code(unit(0), RowKind::Added, None, Some(30)),
            code(unit(0), RowKind::Removed, Some(21), None),
        ];
        assert_eq!(broken(rows), ["L1"]);
    }

    /// Two headers saying the same repeat whatever their glyphs show.
    #[test]
    fn a_repeat_is_by_text_not_glyph() {
        let rows = vec![
            header(unit(0), Badge::Changed),
            code(unit(0), RowKind::Added, None, Some(4)),
            header(unit(0), Badge::Accepted),
            code(unit(0), RowKind::Added, None, Some(9)),
        ];
        assert_eq!(broken(rows), ["L2"]);
    }

    /// Unchanged context of the next unit under the previous unit's header sits under another
    /// unit's header.
    #[test]
    fn context_belongs_under_its_own_header() {
        let mut context = code(unit(1), RowKind::Context, Some(5), Some(5));
        context.hunk = None;
        let rows = vec![
            header(unit(0), Badge::Changed),
            code(unit(0), RowKind::Added, None, Some(4)),
            context,
        ];
        assert_eq!(broken(rows), ["L3"]);
    }

    /// A header between lines 20 and 21 of a head as it was reviewed splits them, though the
    /// rows show neither a base nor a current head line.
    #[test]
    fn reviewed_lines_are_a_version_of_their_own() {
        let reviewed = |line| {
            let mut row = code(unit(0), RowKind::Removed, None, None);
            if let Content::Code(cell) = &mut row.body {
                cell.reviewed = Some(ReviewedLine {
                    unit: unit(0),
                    side: side("src/apply.rs", 'a'),
                    line,
                });
            }
            row
        };
        let rows = vec![reviewed(20), header(unit(0), Badge::Changed), reviewed(21)];
        assert_eq!(broken(rows), ["L1"]);
    }

    /// A move's source line 21 in another file's base is not next to base line 20 of the
    /// file the rows show.
    #[test]
    fn a_moves_source_is_another_files_base() {
        let mut moved = code(unit(0), RowKind::NestedOld, Some(21), None);
        if let Content::Code(cell) = &mut moved.body {
            cell.source = Some(SourceLine {
                side: side("src/ledger.rs", 'b'),
                line: 21,
            });
        }
        let rows = vec![
            code(unit(0), RowKind::Removed, Some(20), None),
            header(unit(0), Badge::Changed),
            moved,
        ];
        assert_eq!(broken(rows), [] as [&str; 0]);
    }

    /// A gap of no line leaves the block whole, so a header after it repeats one before; a gap
    /// of some lines ends it.
    #[test]
    fn only_a_gap_of_some_lines_ends_a_block() {
        let around = |gap| {
            vec![
                header(unit(0), Badge::Changed),
                code(unit(0), RowKind::Added, None, Some(4)),
                gap,
                header(unit(0), Badge::Changed),
                code(unit(0), RowKind::Added, None, Some(20)),
            ]
        };
        assert_eq!(broken(around(gap(0))), ["L2"]);
        assert_eq!(broken(around(gap(12))), [] as [&str; 0]);
    }

    /// A line a move within the file leaves is a line of the file's own base, so a header
    /// between its base line 21 and an ordinary base line 20 splits them.
    #[test]
    fn a_moves_lines_within_the_file_are_its_base() {
        let mut moved = code(unit(0), RowKind::NestedOld, Some(21), None);
        if let Content::Code(cell) = &mut moved.body {
            cell.source = Some(SourceLine {
                side: side("src/apply.rs", 'a'),
                line: 21,
            });
        }
        let rows = vec![
            code(unit(0), RowKind::Removed, Some(20), None),
            header(unit(0), Badge::Changed),
            moved,
        ];
        assert_eq!(broken(rows), ["L1"]);
    }
}
