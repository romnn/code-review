//! The layout laws of PLAN.md's visual grammar, checked on the rows of one file's diff.
//!
//! A block is the rows between two rules that leave file lines out, a gap's or a folded unit's,
//! or the layout's edges; air between rows ends none.
//!
//! - L1: no header row splits code whose lines are adjacent in a version of the file, the base,
//!   the head or the head as it was reviewed.
//! - L2: no header's text appears twice in one block, whatever state its glyph shows.
//! - L3: the nearest header above every row of code in its block, context included, belongs to
//!   that row's own unit.

use std::collections::{HashMap, HashSet};

use super::{Body, Layout, RowKind, header_text, spelled_row};
use crate::config::DiffLayout;
use crate::state::SideKey;

/// A version of a file whose lines the rows show.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Version {
    Base,
    Head,
    /// The head as it was reviewed at an earlier revision.
    Reviewed(SideKey),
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
    // The block so far: its headers' texts, its nearest header, and the last line of each
    // version its code showed.
    let mut texts = HashSet::new();
    let mut nearest: Option<usize> = None;
    let mut last: HashMap<Version, usize> = HashMap::new();
    // For each version, the first header after its last line, and that line.
    let mut split: HashMap<Version, (usize, usize)> = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        match (row.kind(), &row.body) {
            (RowKind::FileHeader | RowKind::Gap | RowKind::Fold, _) => {
                texts.clear();
                nearest = None;
                last.clear();
                split.clear();
            }
            (RowKind::Header, Body::Note(note)) => {
                let text = header_text(note);
                if !texts.insert(text.clone()) {
                    broken.push(format!("L2 row {index}: `{text}` again in its block"));
                }
                nearest = Some(index);
                for (version, &line) in &last {
                    split.entry(version.clone()).or_insert((index, line));
                }
            }
            (_, Body::Code(cell)) => {
                let lines = [
                    cell.base.map(|line| (Version::Base, line)),
                    cell.head.map(|head| (Version::Head, head.line)),
                    cell.reviewed
                        .map(|reviewed| (Version::Reviewed(reviewed.side.clone()), reviewed.line)),
                ];
                for (version, line) in lines.into_iter().flatten() {
                    if let Some((header, before)) = split.remove(&version)
                        && line == before + 1
                    {
                        broken.push(format!(
                            "L1 row {header}: `{}` splits {version:?} lines {before} and {line} \
                             (row {index}: `{}`)",
                            spelled_row(&rows[header]),
                            spelled_row(row),
                        ));
                    }
                    last.insert(version, line);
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
            _ => {}
        }
    }
    broken
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rows::{Badge, Entry, HeadLine, Note, code_row, note_row, plain_cell};
    use review_core::UnitId;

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

    /// The laws `rows` break, by law.
    fn broken(rows: Vec<Entry>) -> Vec<String> {
        broken_laws(&Layout::from_rows(rows))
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
}
