//! The readability fixtures: one review for each shape of change that has read badly, each
//! stating the rows it shows, unified and side by side.
//!
//! A row reads as its kind's sign, then its code with its marks spelled out: `-` removed, `+`
//! added, `~` changed in place, `=` a line a move kept, `>` and `<` a move's old and new lines,
//! each with the words it marks in `[]` and, on a line shown once, its deleted text in `{}`.
//! Side by side, a row is its left line and its right line on either side of `│`, padding as
//! `·`.
//! A line the proof shows is only reformatted reads `≈`, as it is drawn.
//! A move's note and a copy's read as their text.
//! A unit's header reads as `@`, its state's glyph and [`header_text`], such as
//! `@ ↻ fn apply (changed since revision 1)`, and a gap's or a folded unit's rule as `──` and
//! its label; the layout laws spell them, and [`spelled`] leaves them out.

use std::ops::Range;

use indoc::{formatdoc, indoc};
use review_core::analysis::{Chunk, Edit, EditKind, LineRange};
use review_core::{MoveScript, RevisionView};

use super::{
    Body, Cell, Folds, Layout, Note, OldLines, Presentation, Pusher, Row, RowKind, build, present,
};

pub(crate) mod laws;
mod moves;
mod prose;
use crate::config::{DiffLayout, DiffView};

/// A review changing `base` to `head`, in a temporary directory that lives as long as the
/// directory handle.
fn review(
    base: &[(&str, &str)],
    head: &[(&str, &str)],
) -> (tempfile::TempDir, review_core::Review) {
    let dir = tempfile::tempdir().unwrap();
    let review = crate::testing::review_of(dir.path(), base, head);
    (dir, review)
}

/// The presentation of `layout` that the fixtures read.
fn presentation(layout: DiffLayout) -> Presentation {
    Presentation {
        layout,
        view: DiffView::Hunks,
        ..Presentation::default()
    }
}

/// The rows of `path` in `view`, in `layout`.
fn shown(view: RevisionView<'_>, path: &str, layout: DiffLayout) -> Layout {
    let units = view.units_of_file(path);
    let folds = Folds {
        layout,
        ..Folds::default()
    };
    present(
        build(&crate::rows::Source::Verified(view), &units, &folds),
        presentation(layout),
    )
}

/// The rows of `path` in `view`, in `layout`, spelled out.
fn rows(view: RevisionView<'_>, path: &str, layout: DiffLayout) -> Vec<String> {
    spelled(&shown(view, path, layout))
}

/// The rows that `push` adds to one hunk, in `layout`, spelled out.
fn pushed(layout: DiffLayout, push: impl FnOnce(&mut Pusher<'_>)) -> Vec<String> {
    let mut rows = Layout::default();
    let mut pusher = Pusher {
        layout: &mut rows,
        file: 0,
        unit: "u1-0".parse().unwrap(),
        hunk: Some(0),
        quiet: false,
        moved: false,
        once: layout == DiffLayout::Unified,
        slots: 0,
    };
    push(&mut pusher);
    spelled(&present(rows, presentation(layout)))
}

/// Two texts made of `steps`, each its kind with its old and its new text, and the edit script
/// between them.
fn script_of(steps: &[(EditKind, &str, &str)]) -> MoveScript {
    let (mut source, mut target, mut edits) = (String::new(), String::new(), Vec::new());
    for &(kind, old, new) in steps {
        edits.push(Edit {
            kind,
            removed: source.len()..source.len() + old.len(),
            added: target.len()..target.len() + new.len(),
        });
        source.push_str(old);
        target.push_str(new);
    }
    MoveScript {
        source,
        target,
        edits,
    }
}

/// The code rows and move notes of `layout`, spelled out.
fn spelled(layout: &Layout) -> Vec<String> {
    layout
        .all_rows()
        .iter()
        .filter(|row| match &row.body {
            Body::Code(_) | Body::Pair(_) => true,
            Body::Note(note) => matches!(note.kind, RowKind::Moved | RowKind::Copied),
        })
        .map(spelled_row)
        .collect()
}

/// A row spelled out: code as the readability fixtures spell it, a header as `@`, its state's
/// glyph and [`header_text`], a gap's or a folded unit's rule as `──` and its label, and any
/// other note as its text.
pub(crate) fn spelled_row(row: &Row<'_>) -> String {
    let note = match &row.body {
        Body::Code(cell) => return cell_text(cell),
        Body::Pair(pair) => {
            return format!(
                "{} │ {}",
                pair.left.as_ref().map_or("·".to_owned(), cell_text),
                pair.right.as_ref().map_or("·".to_owned(), cell_text)
            );
        }
        Body::Note(note) => note,
    };
    match note.kind {
        RowKind::Header => {
            let glyph = note.badge.map_or("", |badge| {
                let (_, glyph) = crate::paint::annotation::badges_glyph(&[badge]);
                glyph
            });
            format!("@ {glyph} {}", header_text(note))
        }
        RowKind::Gap | RowKind::Fold => format!("── {}", note.rule_label(note.badge)),
        _ => note.text.clone(),
    }
}

/// What a unit's header says, as it paints it but for its glyphs: its scopes, its lines only
/// where no scope names it, and its tag.
pub(crate) fn header_text(note: &Note) -> String {
    let lines = note.scope.is_none().then_some(note.text.as_str());
    let tag = note.header_tag(note.badge).map(|tag| format!("({tag})"));
    [note.scope.as_deref(), lines, tag.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
}

/// A line of code, its sign before it and its marks spelled out.
fn cell_text(cell: &Cell) -> String {
    let sign = match cell.kind {
        RowKind::Removed
        | RowKind::NestedOld
        | RowKind::Added
        | RowKind::NestedNew
        | RowKind::Edited
            if cell.quiet =>
        {
            '≈'
        }
        RowKind::Removed => '-',
        RowKind::Added => '+',
        RowKind::Edited => '~',
        RowKind::NestedSame => '=',
        RowKind::NestedOld => '>',
        RowKind::NestedNew => '<',
        _ => ' ',
    };
    let code = cell.code();
    let mut out = String::with_capacity(code.len() + 8);
    out.push(sign);
    out.push(' ');
    for (at, letter) in code.char_indices() {
        if cell.highlights.iter().any(|mark| mark.start == at) {
            out.push('[');
        }
        if cell.deleted.iter().any(|mark| mark.start == at) {
            out.push('{');
        }
        out.push(letter);
        let end = at + letter.len_utf8();
        if cell.deleted.iter().any(|mark| mark.end == end) {
            out.push('}');
        }
        if cell.highlights.iter().any(|mark| mark.end == end) {
            out.push(']');
        }
    }
    out
}

/// Each line of `text` indented by `by`, a blank line left blank.
fn indent(text: &str, by: &str) -> String {
    text.lines()
        .map(|line| {
            if line.is_empty() {
                "\n".to_owned()
            } else {
                format!("{by}{line}\n")
            }
        })
        .collect()
}

/// Checks that the unified rows of `path` in `view`, which shows one move with edits, read back
/// as the move's two runs of lines, byte for byte but for the layout the proof showed means
/// nothing: a line shown once gives the old run all but what it inserted and the new run all
/// but what it deleted, an old line the old run and a new line the new one.
/// Checks too that some line shown once inserts something and some deletes something.
fn read_back_move(view: RevisionView<'_>, path: &str) {
    let moves = view.moves();
    let [found] = moves.as_slice() else {
        panic!("one move: {moves:?}");
    };
    let script = found.script.as_ref().expect("a move with edits");
    let layout = |side: fn(&Edit) -> &Range<usize>| -> Vec<Range<usize>> {
        script
            .edits
            .iter()
            .filter(|edit| edit.kind == EditKind::Layout)
            .map(|edit| side(edit).clone())
            .collect()
    };
    let (old_layout, new_layout) = (layout(|edit| &edit.removed), layout(|edit| &edit.added));
    let in_any =
        |ranges: &[Range<usize>], at: usize| ranges.iter().any(|range| range.contains(&at));
    // The bytes of `text` in `bytes`, but its layout.
    let read = |out: &mut String, text: &str, bytes: Range<usize>, layout: &[Range<usize>]| {
        for (at, letter) in text[bytes.clone()].char_indices() {
            if !in_any(layout, bytes.start + at) {
                out.push(letter);
            }
        }
    };
    // Each line's bytes with its ending, and without.
    let lines = |text: &str| -> Vec<(Range<usize>, Range<usize>)> {
        let mut at = 0;
        text.split_inclusive('\n')
            .map(|line| {
                let content = line
                    .strip_suffix('\n')
                    .map_or(line, |rest| rest.strip_suffix('\r').unwrap_or(rest));
                let whole = at..at + line.len();
                at += line.len();
                (whole.clone(), whole.start..whole.start + content.len())
            })
            .collect()
    };
    let (source_lines, target_lines) = (lines(&script.source), lines(&script.target));
    let (source_first, target_first) = (
        found.source.location.line - 1,
        found.target.location.line - 1,
    );
    let (mut old, mut new) = (String::new(), String::new());
    let (mut inserting, mut deleting) = (0, 0);
    for row in &shown(view, path, DiffLayout::Unified).all_rows() {
        let Body::Code(cell) = &row.body else {
            continue;
        };
        match cell.kind {
            RowKind::NestedOld => {
                let (whole, _) = source_lines[cell.base.unwrap() - source_first].clone();
                read(&mut old, &script.source, whole, &old_layout);
            }
            RowKind::NestedNew => {
                let (whole, _) =
                    target_lines[cell.head.as_ref().unwrap().line - target_first].clone();
                read(&mut new, &script.target, whole, &new_layout);
            }
            RowKind::NestedSame => {
                let (whole, content) =
                    target_lines[cell.head.as_ref().unwrap().line - target_first].clone();
                assert_eq!(cell.own_code(), script.target[content.clone()]);
                inserting += usize::from(!cell.highlights.is_empty());
                deleting += usize::from(!cell.deleted.is_empty());
                // Each byte of the line's code but deleted text is the next byte of the line.
                let mut at = content.start;
                for (shown_at, letter) in cell.code().char_indices() {
                    if in_any(cell.deleted, shown_at) {
                        old.push(letter);
                        continue;
                    }
                    if !in_any(&new_layout, at) {
                        new.push(letter);
                        if !in_any(cell.highlights, shown_at) {
                            old.push(letter);
                        }
                    }
                    at += letter.len_utf8();
                }
                // The line's ending, the same on both sides unless it is layout.
                let ending = content.end..whole.end;
                read(&mut new, &script.target, ending.clone(), &new_layout);
                read(&mut old, &script.target, ending, &new_layout);
            }
            _ => {}
        }
    }
    let mut expected = (String::new(), String::new());
    read(
        &mut expected.0,
        &script.source,
        0..script.source.len(),
        &old_layout,
    );
    read(
        &mut expected.1,
        &script.target,
        0..script.target.len(),
        &new_layout,
    );
    assert_eq!((old, new), expected);
    assert!(inserting > 0 && deleting > 0, "{inserting} {deleting}");
}

/// A function of a Rust file, long enough that two edits seven lines apart leave it one move.
const RUST_FUNCTION: &str = indoc! {"
    fn summarize(values: &[u32]) -> u32 {
        let first = values[0] * 2;
        let second = values[1] + 7;
        let third = values[2] & 0xff;
        let fourth = values[3] * 3;
        let fifth = values[4] - 1;
        let sixth = values[5] / 2;
        let seventh = values[6] % 5;
        let eighth = values[7] + 3;
        let ninth = values[8] * 9;
        let total = first + second + third + fourth + fifth;
        total + sixth + seventh + eighth + ninth
    }
"};

/// A Rust function moved into an `impl` block of another file, re-indented with it, with two
/// words changed: its two files and its edit script, which the move's edits show.
fn rust_move() -> [[(&'static str, String); 2]; 2] {
    let edited = indent(
        &RUST_FUNCTION
            .replace("& 0xff", "& 0x0f")
            .replace("% 5", "% 9"),
        "    ",
    );
    [
        [
            (
                "a.rs",
                formatdoc! {"
                    use std::fmt;
                    {RUST_FUNCTION}fn tail() {{}}
                "},
            ),
            ("b.rs", "struct Holder;\n".to_owned()),
        ],
        [
            (
                "a.rs",
                indoc! {"
                    use std::fmt;
                    fn tail() {}
                "}
                .to_owned(),
            ),
            (
                "b.rs",
                formatdoc! {"
                    struct Holder;

                    impl Holder {{
                    {edited}}}
                "},
            ),
        ],
    ]
}

/// The paths and texts of `files`, borrowed.
fn borrowed<'a>(files: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    files
        .iter()
        .map(|(path, text)| (*path, text.as_str()))
        .collect()
}

/// A Rust block moved into another file, re-indented and with two words changed, shows each
/// line once where it arrived, only those two words marked: the indentation it gained is
/// layout, which Rust ignores.
/// Side by side, each column shows its own side's lines, the kept ones in the move's color and
/// the two edited lines facing each other.
#[test]
fn a_moved_reindented_edited_rust_block_shows_each_line_once() {
    let [base, head] = rust_move();
    let (base, head) = (borrowed(&base), borrowed(&head));
    let (_dir, review) = review(&base, &head);
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        moves::units(&view),
        [
            "u1-0000 a.rs -2,13 +2,0 shown",
            "u1-0001 b.rs -2,0 +2,16 shown"
        ]
    );
    assert_eq!(
        moves::moves(&view),
        ["MovedWithEdits a.rs:2–14 → b.rs:4–16, has edits"]
    );
    assert_eq!(
        rows(view, "b.rs", DiffLayout::Unified),
        [
            "+ ",
            "+ impl Holder {",
            "↙ moved with edits from a.rs:2–14",
            "=     fn summarize(values: &[u32]) -> u32 {",
            "=         let first = values[0] * 2;",
            "=         let second = values[1] + 7;",
            "=         let third = values[2] & {0xff}[0x0f];",
            "=         let fourth = values[3] * 3;",
            "=         let fifth = values[4] - 1;",
            "=         let sixth = values[5] / 2;",
            "=         let seventh = values[6] % {5}[9];",
            "=         let eighth = values[7] + 3;",
            "=         let ninth = values[8] * 9;",
            "=         let total = first + second + third + fourth + fifth;",
            "=         total + sixth + seventh + eighth + ninth",
            "=     }",
            "+ }",
        ]
    );
    assert_eq!(
        rows(view, "b.rs", DiffLayout::SideBySide),
        [
            "· │ + ",
            "· │ + impl Holder {",
            "↙ moved with edits from a.rs:2–14",
            "= fn summarize(values: &[u32]) -> u32 { │ =     fn summarize(values: &[u32]) -> u32 {",
            "=     let first = values[0] * 2; │ =         let first = values[0] * 2;",
            "=     let second = values[1] + 7; │ =         let second = values[1] + 7;",
            ">     let third = values[2] & [0xff]; │ <         let third = values[2] & [0x0f];",
            "=     let fourth = values[3] * 3; │ =         let fourth = values[3] * 3;",
            "=     let fifth = values[4] - 1; │ =         let fifth = values[4] - 1;",
            "=     let sixth = values[5] / 2; │ =         let sixth = values[5] / 2;",
            ">     let seventh = values[6] % [5]; │ <         let seventh = values[6] % [9];",
            "=     let eighth = values[7] + 3; │ =         let eighth = values[7] + 3;",
            "=     let ninth = values[8] * 9; │ =         let ninth = values[8] * 9;",
            "=     let total = first + second + third + fourth + fifth; \
             │ =         let total = first + second + third + fourth + fifth;",
            "=     total + sixth + seventh + eighth + ninth \
             │ =         total + sixth + seventh + eighth + ninth",
            "= } │ =     }",
            "· │ + }",
        ]
    );
    read_back_move(view, "b.rs");
}

/// A Python function moved into a class in another file, with one call renamed, shows each
/// line once with the indentation it gained marked: the proof is gap by gap, and Python reads
/// indentation, so the re-indent stays a change to see beside the rename.
/// Its blank line is kept whole, and side by side each line faces its old version, the
/// indentation marked.
#[test]
fn a_python_function_moved_into_a_class_keeps_its_indentation_visible() {
    let function = indoc! {"
        def summarize(values):
            first = values[0] * 2
            second = values[1] + 7

            third = values[2] & 0xFF
            fourth = compute(values[3])
            fifth = values[4] - 1
            sixth = values[5] // 2
            return first + second + third + fourth + fifth + sixth
    "};
    let method = indent(&function.replace("compute(", "calculate("), "    ");
    let base = [
        (
            "a.py",
            formatdoc! {"
                import os


                {function}

                TAIL = 1
            "},
        ),
        (
            "b.py",
            indoc! {"
                class Holder:
                    pass
            "}
            .to_owned(),
        ),
    ];
    let head = [
        (
            "a.py",
            indoc! {"
                import os


                TAIL = 1
            "}
            .to_owned(),
        ),
        (
            "b.py",
            formatdoc! {"
                class Holder:
                    pass

                {method}"},
        ),
    ];
    let (base, head) = (borrowed(&base), borrowed(&head));
    let (_dir, review) = review(&base, &head);
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        moves::units(&view),
        [
            "u1-0000 a.py -4,11 +4,0 shown",
            "u1-0001 b.py -3,0 +3,10 shown"
        ]
    );
    assert_eq!(
        moves::moves(&view),
        ["MovedWithEdits a.py:4–12 → b.py:4–12, has edits"]
    );
    assert_eq!(
        rows(view, "b.py", DiffLayout::Unified),
        [
            "↙ moved with edits from a.py:4–12 · +1 blank line",
            "= [    ]def summarize(values):",
            "=     [    ]first = values[0] * 2",
            "=     [    ]second = values[1] + 7",
            "= ",
            "=     [    ]third = values[2] & 0xFF",
            "=     [    ]fourth = {compute}[calculate](values[3])",
            "=     [    ]fifth = values[4] - 1",
            "=     [    ]sixth = values[5] // 2",
            "=     [    ]return first + second + third + fourth + fifth + sixth",
        ]
    );
    assert_eq!(
        rows(view, "b.py", DiffLayout::SideBySide),
        [
            "↙ moved with edits from a.py:4–12 · +1 blank line",
            "> def summarize(values): │ < [    ]def summarize(values):",
            ">     first = values[0] * 2 │ <     [    ]first = values[0] * 2",
            ">     second = values[1] + 7 │ <     [    ]second = values[1] + 7",
            "=  │ = ",
            ">     third = values[2] & 0xFF │ <     [    ]third = values[2] & 0xFF",
            ">     fourth = [compute](values[3]) │ <     [    ]fourth = [calculate](values[3])",
            ">     fifth = values[4] - 1 │ <     [    ]fifth = values[4] - 1",
            ">     sixth = values[5] // 2 │ <     [    ]sixth = values[5] // 2",
            ">     return first + second + third + fourth + fifth + sixth \
             │ <     [    ]return first + second + third + fourth + fifth + sixth",
        ]
    );
    read_back_move(view, "b.py");
}

/// A move's lines keep their line endings on its rows in both layouts: each CRLF line marks
/// its carriage return, and the last line, which ends both files without a newline, says so,
/// in each column side by side.
#[test]
fn a_moves_line_endings_show_on_its_rows() {
    let crlf = |text: &str| text.replace('\n', "\r\n");
    let function = RUST_FUNCTION.trim_end();
    let edited = function.replace("& 0xff", "& 0x0f");
    let base = [
        (
            "a.rs",
            crlf(&formatdoc! {"
                use std::fmt;
                {function}"}),
        ),
        ("b.rs", crlf("struct Holder;\n")),
    ];
    let head = [
        ("a.rs", crlf("use std::fmt;\n")),
        (
            "b.rs",
            crlf(&formatdoc! {"
                struct Holder;
                {edited}"}),
        ),
    ];
    let (base, head) = (borrowed(&base), borrowed(&head));
    let (_dir, review) = review(&base, &head);
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    let lines = function.lines().count();
    let moved = |cell: &&Cell| cell.moved;
    for layout in [DiffLayout::Unified, DiffLayout::SideBySide] {
        let shown = shown(view, "b.rs", layout);
        // The move's lines in each column, in order.
        let mut columns: [Vec<&Cell>; 2] = [Vec::new(), Vec::new()];
        let rows = shown.all_rows();
        for row in &rows {
            match &row.body {
                Body::Code(cell) => columns[0].extend(Some(cell).filter(moved)),
                Body::Pair(pair) => {
                    columns[0].extend(pair.left.as_ref().filter(moved));
                    columns[1].extend(pair.right.as_ref().filter(moved));
                }
                Body::Note(_) => {}
            }
        }
        let columns = match layout {
            DiffLayout::Unified => &columns[..1],
            DiffLayout::SideBySide => &columns[..],
        };
        for column in columns {
            assert_eq!(column.len(), lines, "{layout:?}");
            let (last, rest) = column.split_last().unwrap();
            for cell in rest {
                assert!(cell.text.ends_with('␍'), "{layout:?}: {:?}", cell.text);
            }
            assert!(
                last.text.ends_with("⊘ no newline at end of file"),
                "{layout:?}: {:?}",
                last.text
            );
        }
    }
}

/// A group whose lines kept code ties together, where a line inserted at its top used to set
/// every old line against the new line before its own, pairs each edited line with its old
/// version: unified, each marks only what differs from it, so the second line no longer marks
/// the `+` the edit script moved to the inserted line; side by side, the inserted line faces
/// padding and each edited line its old version.
#[test]
fn a_line_inserted_into_a_group_shifts_no_pair() {
    let old = indoc! {"
        fn total(first: u32, second: &Value, third: &Value, fourth: &Value) -> u32 {
            let total = first
                + second.compute(alpha)
                + third.compute(beta)
                + fourth.compute(gamma);
            total
        }
    "};
    let new = indoc! {"
        fn total(first: u32, second: &Value, third: &Value, fourth: &Value) -> u32 {
            let total = first
                + inserted.weight()
                + second.weighted_running_mean_of_all(alpha, 2)
                + third.weighted_running_mean_of_all(beta, 3)
                + fourth.weighted_running_mean_of_all(gamma, 4);
            total
        }
    "};
    let (base, head) = ([("t.rs", old)], [("t.rs", new)]);
    let (_dir, review) = review(&base, &head);
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        rows(view, "t.rs", DiffLayout::Unified),
        [
            "-         + second.[compute](alpha)",
            "-         + third.[compute](beta)",
            "-         + fourth.[compute](gamma);",
            "+         + [inserted.weight()]",
            "+         + second.[weighted_running_mean_of_all](alpha[, 2])",
            "+         + third.[weighted_running_mean_of_all](beta[, 3])",
            "+         + fourth.[weighted_running_mean_of_all](gamma[, 4]);",
        ]
    );
    assert_eq!(
        rows(view, "t.rs", DiffLayout::SideBySide),
        [
            "· │ +         + [inserted.weight()]",
            "-         + second.[compute](alpha) \
             │ +         + second.[weighted_running_mean_of_all](alpha[, 2])",
            "-         + third.[compute](beta) \
             │ +         + third.[weighted_running_mean_of_all](beta[, 3])",
            "-         + fourth.[compute](gamma); \
             │ +         + fourth.[weighted_running_mean_of_all](gamma[, 4]);",
        ]
    );
}

/// ADR 6's edited line, `Ok(Expectation {` become `Self {`, keeps only its brace, which the
/// edit script links: it pairs with its old version all the same, side by side, while the line
/// deleted above it faces padding, and it marks what changed.
#[test]
fn a_line_that_keeps_only_a_brace_stays_paired() {
    let old = indoc! {"
        impl Expectation {
            fn parse(text: &str) -> Result<Expectation, Error> {
                let fields = split(text)?;
                Ok(Expectation {
                    name: fields.name,
                    count: fields.count,
                })
            }
        }
    "};
    let new = indoc! {"
        impl Expectation {
            fn new(fields: Fields) -> Self {
                Self {
                    name: fields.name,
                    count: fields.count,
                }
            }
        }
    "};
    let (base, head) = ([("e.rs", old)], [("e.rs", new)]);
    let (_dir, review) = review(&base, &head);
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        rows(view, "e.rs", DiffLayout::Unified),
        [
            "-     fn [parse]([text]: [&str]) -> [Result<Expectation, Error>] {",
            "-         let fields = split(text)?;",
            "-         [Ok(Expectation] {",
            "+     fn [new]([fields]: [Fields]) -> [Self] {",
            "+         [Self] {",
            "~         }{)}",
        ]
    );
    assert_eq!(
        rows(view, "e.rs", DiffLayout::SideBySide),
        [
            "-     fn [parse]([text]: [&str]) -> [Result<Expectation, Error>] { \
             │ +     fn [new]([fields]: [Fields]) -> [Self] {",
            "-         let fields = split(text)?; │ ·",
            "-         [Ok(Expectation] { │ +         [Self] {",
            "-         }[)] │ +         }",
        ]
    );
}

/// A move of many lines, one word edited among them and every other line kept byte for byte,
/// shows in both layouts in bounded work: unified, each line once where it arrived, the edit
/// marked; side by side, each line beside its own.
#[test]
fn a_large_edited_move_shows_in_both_layouts() {
    use EditKind::{Changed, Same};

    const LINES: usize = 20_000;
    let middle = LINES / 2;
    let kept = |lines: Range<usize>| {
        lines
            .map(|line| format!("    let value_{line} = {line};\n"))
            .collect::<Vec<_>>()
            .concat()
    };
    let before = format!("{}    let value_{middle} = ", kept(0..middle));
    let after = [";\n", &kept(middle + 1..LINES)].concat();
    let script = script_of(&[
        (Same, &before, &before),
        (Changed, &middle.to_string(), &(middle + 1).to_string()),
        (Same, &after, &after),
    ]);
    let unified = pushed(DiffLayout::Unified, |pusher| {
        pusher.move_edits(&script, None, None);
    });
    assert_eq!(unified.len(), LINES);
    assert!(unified.iter().all(|row| row.starts_with('=')));
    assert_eq!(
        unified[middle],
        format!("=     let value_{middle} = {{{middle}}}[{}];", middle + 1)
    );
    let side_by_side = pushed(DiffLayout::SideBySide, |pusher| {
        pusher.move_edits(&script, None, None);
    });
    assert_eq!(side_by_side.len(), LINES);
    assert!(
        side_by_side
            .iter()
            .all(|row| !row.starts_with("· │") && !row.ends_with("│ ·")),
        "every line faces its own"
    );
}

/// An oversized generated block, every line of it changed in one change and one line inserted
/// near its top, is too large to align: its anchors, the lines the edit script keeps whole,
/// still pair, and every other line faces padding, rather than each line after the insertion
/// facing the one before its own.
#[test]
fn an_oversized_block_keeps_its_anchors_and_shifts_nothing() {
    use EditKind::{Changed, Same};

    let entries = |offset: usize| -> String {
        (0..1200)
            .map(|line| {
                format!(
                    "    \"entry_{line}\": \"{:08x}\",\n",
                    (line + offset) * 7919
                )
            })
            .collect::<Vec<_>>()
            .concat()
    };
    let (old_block, new_block) = (entries(0), entries(1));
    let new_block = formatdoc! {r#"
            "inserted": "0",
        {new_block}"#};
    let middle = "    \"middle\": true,\n";
    // One change replaces each block whole, between the lines kept around it.
    let script = script_of(&[
        (Same, "{\n", "{\n"),
        (Changed, &old_block, &new_block),
        (Same, middle, middle),
        (Changed, &old_block, &new_block),
        (Same, "}\n", "}\n"),
    ]);
    let chunk = Chunk {
        old: LineRange {
            start: 0,
            len: script.source.lines().count(),
        },
        new: LineRange {
            start: 0,
            len: script.target.lines().count(),
        },
        removed: script.source,
        added: script.target,
        edits: script.edits,
        whitespace_only: false,
        context: String::new(),
    };
    let rows = pushed(DiffLayout::SideBySide, |pusher| {
        pusher.edited_chunk(&chunk, None, &OldLines::Base);
    });
    // The opening brace, the middle line and the closing brace face each other, and nothing
    // else does.
    let facing: Vec<&str> = rows
        .iter()
        .map(String::as_str)
        .filter(|row| !row.starts_with("· │") && !row.ends_with("│ ·"))
        .collect();
    assert_eq!(
        facing,
        [
            "- { │ + {",
            r#"-     "middle": true, │ +     "middle": true,"#,
            "- } │ + }"
        ]
    );
    assert_eq!(rows.len(), 3 + 1200 * 2 + 1201 * 2);
}

/// A raw string that lost a blank line and a carriage return changed its value in line endings,
/// which no mark on a line holds, so its old lines show above its new ones, the lost blank line
/// among them, and nothing reads as a reformatting.
#[test]
fn a_string_that_lost_line_endings_shows_both_versions() {
    let base = formatdoc! {r#"
        fn main() {{
            const S: &str = r"start

        payload{cr}
        end";
            println!("{{S}}");
        }}
    "#, cr = '\r'};
    let head = indoc! {r#"
        fn main() {
            const S: &str = r"start
        payload
        end";
            println!("{S}");
        }
    "#};
    let (_dir, review) = review(&[("a.rs", &base)], &[("a.rs", head)]);
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    let rows = rows(view, "a.rs", DiffLayout::Unified);
    assert_eq!(rows, ["- ", "- payload", "+ payload"], "{rows:#?}");
}

/// A line comment that lost or gained a carriage return changed only the line's ending, which
/// no mark holds, so both versions show, the carriage return on the version that has it.
#[test]
fn a_line_that_changed_its_carriage_return_shows_both_versions() {
    let lf = indoc! {"
        fn first() {}
        fn ready() {} // ready
        fn last() {}
    "};
    let crlf = lf.replace("// ready\n", "// ready\r\n");
    for (base, head, old_cr) in [(crlf.as_str(), lf, true), (lf, crlf.as_str(), false)] {
        ends_shown(base, head, old_cr);
    }
}

/// Checks that the one line `base` and `head` differ in shows in both versions, the carriage
/// return on the old row when `old_cr` holds and on the new one otherwise.
fn ends_shown(base: &str, head: &str, old_cr: bool) {
    let (_dir, review) = review(&[("a.rs", base)], &[("a.rs", head)]);
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    let shown = shown(view, "a.rs", DiffLayout::Unified);
    let rows = shown.all_rows();
    let cells: Vec<&Cell> = rows
        .iter()
        .filter_map(|row| match &row.body {
            Body::Code(cell) if cell.kind != RowKind::Context => Some(cell),
            _ => None,
        })
        .collect();
    let texts: Vec<String> = cells.iter().map(|cell| cell.text.to_string()).collect();
    assert_eq!(
        cells.iter().map(|cell| cell_text(cell)).collect::<Vec<_>>(),
        ["- fn ready() {} // ready", "+ fn ready() {} // ready"],
        "{texts:?}"
    );
    assert_eq!(texts[0].ends_with('␍'), old_cr, "{texts:?}");
    assert_eq!(texts[1].ends_with('␍'), !old_cr, "{texts:?}");
}

/// A comment inserted before a call, breaking its line, keeps the call shown once: the old
/// line's ending is the new one's, and the line the comment starts shows as added.
#[test]
fn an_inserted_comment_that_breaks_a_line_shows_once() {
    let base = indoc! {"
        fn main() {
            ready();
        }
    "};
    let head = indoc! {"
        fn main() {
            /* Wait until
               ready. */ ready();
        }
    "};
    let (_dir, review) = review(&[("a.rs", base)], &[("a.rs", head)]);
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        rows(view, "a.rs", DiffLayout::Unified),
        ["+     /* Wait until", "~ [       ready. */ ]ready();"]
    );
}

/// A comment at the end of a file without a final newline, replaced by one that breaks a line,
/// shows both versions: the old line ends the file, which the first new line does not.
#[test]
fn a_replacement_that_breaks_the_last_line_shows_both_versions() {
    let base = indoc! {"
        fn first() {}
        fn ready() {} // note"};
    let head = indoc! {"
        fn first() {}
        fn ready() {} /* wait
           for ready */"};
    let (_dir, review) = review(&[("a.rs", base)], &[("a.rs", head)]);
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        rows(view, "a.rs", DiffLayout::Unified),
        [
            "- fn ready() {} /[/ note]",
            "+ fn ready() {} /[* wait]",
            "+    for ready */"
        ]
    );
}
