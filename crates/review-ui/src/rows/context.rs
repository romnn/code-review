//! A context entry stands for consecutive lines whose positions advance together.
//! Pairing and spacing move the entry as a whole, so the offset within it is also the
//! offset in the unified rows and in each file.

use std::ops::Range;
use std::sync::Arc;

use super::{Content, Entry, FullText, Layout, Note, ReviewedLine, Row};
use crate::paint::display::display_width;

/// Starts in the head at `lines.start`, and in the base or reviewed snapshot where known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Run {
    pub(super) lines: Range<usize>,
    pub(super) text: Arc<FullText>,
    pub(super) base: Option<usize>,
    pub(super) reviewed: Option<ReviewedLine>,
}

impl Entry {
    pub(super) fn len(&self) -> usize {
        match &self.body {
            Content::Context(run) => run.lines.len(),
            _ => 1,
        }
    }

    pub(crate) fn context(&self) -> Option<&[String]> {
        let Content::Context(run) = &self.body else {
            return None;
        };
        run.text.lines.get(run.lines.clone())
    }
}

impl Layout {
    #[cfg(test)]
    pub(crate) fn all_rows(&self) -> Vec<Row<'_>> {
        (0..self.row_count())
            .map(|index| self.row(index).unwrap())
            .collect()
    }

    pub(crate) fn row_count(&self) -> usize {
        self.starts.last().copied().unwrap_or_default()
    }

    pub(crate) fn stored(&self) -> impl Iterator<Item = (Range<usize>, &Entry)> {
        self.starts
            .array_windows::<2>()
            .zip(&self.rows)
            .map(|(&[first, end], entry)| (first..end, entry))
    }

    /// A note takes one logical row, so only entries starting in `rows` can contribute.
    pub(crate) fn notes_in(&self, rows: Range<usize>) -> impl Iterator<Item = &Note> {
        let first = self.starts.partition_point(|&start| start < rows.start);
        let end = self.starts.partition_point(|&start| start < rows.end);
        self.rows
            .get(first..end)
            .unwrap_or_default()
            .iter()
            .filter_map(Entry::note)
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = (Range<usize>, Row<'_>)> {
        self.stored().filter_map(|(range, entry)| {
            let row = entry.resolve(self, range.start, 0)?;
            Some((range, row))
        })
    }

    pub(crate) fn row(&self, index: usize) -> Option<Row<'_>> {
        let at = self
            .starts
            .partition_point(|&start| start <= index)
            .checked_sub(1)?;
        let offset = index - self.starts.get(at)?;
        self.rows.get(at)?.resolve(self, index, offset)
    }

    /// The presented row of a unified source line, including lines inside a run.
    pub(crate) fn projected_row(&self, source: usize) -> Option<usize> {
        let at = self
            .unified
            .partition_point(|&start| start <= source)
            .checked_sub(1)?;
        let offset = source - self.unified.get(at)?;
        Some(self.starts.get(*self.projected.get(at)?)? + offset)
    }
}

/// Each level holds maxima for complete blocks twice as large as the level below.
const BLOCK: usize = 32;

impl FullText {
    /// Splits `text` into lines and measures them once for the buffer and the diff.
    #[must_use]
    pub fn new(text: &str) -> Self {
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let mut longest = 0;
        let mut widest = 0;
        let mut level = Vec::with_capacity(lines.len() / BLOCK);
        let mut block = 0;
        for (index, line) in lines.iter().enumerate() {
            let cells = display_width(line);
            if cells >= widest {
                longest = index;
                widest = cells;
            }
            block = block.max(cells);
            if (index + 1).is_multiple_of(BLOCK) {
                level.push(block);
                block = 0;
            }
        }
        let mut widths = Vec::new();
        while !level.is_empty() {
            let (pairs, _) = level.as_chunks::<2>();
            let next = pairs.iter().map(|&[left, right]| left.max(right)).collect();
            widths.push(level);
            level = next;
        }
        Self {
            lines,
            longest,
            widths,
        }
    }

    /// Each block that fits yields its width once. Only individual lines can exceed
    /// `room`, in which case wrapping needs the line at the returned index.
    pub(super) fn widths(
        &self,
        mut lines: Range<usize>,
        room: usize,
    ) -> impl Iterator<Item = (usize, usize)> {
        std::iter::from_fn(move || {
            if lines.is_empty() {
                return None;
            }
            let mut best = None;
            let mut step = 1;
            let mut block = BLOCK;
            for level in &self.widths {
                if block > lines.len() || !lines.start.is_multiple_of(block) {
                    break;
                }
                let widest = *level.get(lines.start / block)?;
                if widest > room {
                    break;
                }
                best = Some(widest);
                step = block;
                block *= 2;
            }
            let line = lines.start;
            lines.start += step;
            let cells = match best {
                Some(cells) => cells,
                None => display_width(self.lines.get(line)?),
            };
            Some((line, cells))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use super::*;
    use crate::config::{DiffLayout, DiffView};
    use crate::rows::{Folds, Presentation, Source, WrapRoom, build, present, project};
    use crate::testing::review_of;

    /// A single insertion shifts the base numbers of the entire tail. Only its one
    /// long line needs screen rows of its own when wrapping is on.
    #[test]
    fn unchanged_lines_take_one_entry_per_run() {
        let dir = tempfile::tempdir().unwrap();
        let mut base = String::new();
        let mut head = String::new();
        for index in 0..19_999 {
            if index == 10_000 {
                writeln!(head, "inserted").unwrap();
            }
            let line = if index == 15_000 {
                "x".repeat(90)
            } else {
                format!("line {index}")
            };
            writeln!(base, "{line}").unwrap();
            writeln!(head, "{line}").unwrap();
        }
        let review = review_of(dir.path(), &[("large.txt", &base)], &[("large.txt", &head)]);
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let units = view.units_of_file("large.txt");
        let source = Source::Verified(view);
        let mut folds = Folds {
            view: DiffView::File,
            single_file: true,
            ..Folds::default()
        };
        folds
            .texts
            .insert("large.txt".into(), Arc::new(FullText::new(&head)));
        for layout in [DiffLayout::Unified, DiffLayout::SideBySide] {
            folds.layout = layout;
            let mut shown = present(
                build(&source, &units, &folds),
                Presentation {
                    layout,
                    view: folds.view,
                    ..Presentation::default()
                },
            );
            assert_eq!(shown.rows.len(), 4);
            assert_eq!(shown.projected.len(), 4);
            assert_eq!(
                shown
                    .rows
                    .iter()
                    .filter(|entry| entry.context().is_some())
                    .count(),
                2
            );
            assert_eq!(shown.row_count(), 20_001);
            project(
                &mut shown,
                Some(WrapRoom {
                    whole: 40,
                    half: 40,
                }),
            );
            assert_eq!(shown.wraps.len(), 1);
            assert_eq!(shown.screen_rows(15_002), 15_002..15_005);
            let row = shown.row_on_screen(15_005).unwrap();
            assert_eq!(row.source, 15_003);
            assert_eq!(shown.projected_row(row.source), Some(15_003));
            let [first, second] = row.sides();
            assert_eq!(second.is_some(), layout == DiffLayout::SideBySide);
            let base = first.unwrap();
            let head = second.unwrap_or(base);
            assert_eq!(base.text, "line 15001");
            assert_eq!(head.text, base.text);
            assert_eq!(base.base, Some(15_001));
            assert_eq!(head.head.as_ref().unwrap().line, 15_002);
            project(&mut shown, None);
            assert!(shown.wraps.is_empty());
            assert_eq!(shown.screen_len(), 20_001);
        }
    }

    /// The second file follows the air between sections. Its replacement brings two
    /// unified lines onto one row, and its wrapped tail shifts the last screen row.
    #[test]
    fn paired_pieces_borrow_both_sides_through_the_last_line() {
        use crate::config::Density;
        let dir = tempfile::tempdir().unwrap();
        let base = indoc::indoc! {"
            first
            second
            value = old
            abcdefghijklmnop
            last
        "};
        let head = base.replace("old", "new");
        let review = review_of(
            dir.path(),
            &[("a.txt", "a"), ("b.txt", base)],
            &[("a.txt", "b"), ("b.txt", &head)],
        );
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        let mut units = view.units_of_file("a.txt");
        units.extend(view.units_of_file("b.txt"));
        let text = Arc::new(FullText::new(&head));
        assert_eq!(text.widths.len(), 0);
        let mut folds = Folds {
            view: DiffView::File,
            layout: DiffLayout::SideBySide,
            ..Folds::default()
        };
        folds.texts.insert("b.txt".into(), Arc::clone(&text));
        let mut shown = present(
            build(&Source::Verified(view), &units, &folds),
            Presentation {
                layout: folds.layout,
                view: folds.view,
                density: Density::Comfortable,
            },
        );
        project(
            &mut shown,
            Some(WrapRoom {
                whole: 24,
                half: 12,
            }),
        );
        let first = shown.first_on_screen(shown.files[1].header_row + 1);
        let pieces = [
            ("first", "first", 0),
            ("second", "second", 1),
            ("value = old", "value = new", 2),
            ("abcdefghijkl", "abcdefghijkl", 3),
            ("mnop", "mnop", 3),
            ("last", "last", 4),
        ];
        assert_eq!(first + pieces.len(), shown.screen_len());
        for (index, (left, right, line)) in (first..).zip(pieces) {
            let row = shown.row_on_screen(index).unwrap();
            let [Some(base), Some(head)] = row.sides() else {
                panic!("missing side at {index}")
            };
            assert_eq!(base.base, Some(line));
            assert_eq!(head.head.as_ref().unwrap().line, line);
            assert_eq!(
                base.text.get(row.piece.shown[0].clone().unwrap()),
                Some(left)
            );
            assert_eq!(
                head.text.get(row.piece.shown[1].clone().unwrap()),
                Some(right)
            );
            assert_eq!(shown.projected_row(row.source), Some(row.piece.row));
            if line != 2 {
                assert!(std::ptr::eq(head.text, text.lines[line].as_str()));
                assert!(std::ptr::eq(head.text, base.text));
            }
        }
    }
}
