//! The readability fixtures: one review for each shape of change that has read badly, each
//! stating the rows it shows, unified and side by side.
//!
//! A row reads as its kind's sign, then its code with its marks spelled out: `-` removed, `+`
//! added, `~` changed in place, `=` a line a move kept, `>` and `<` a move's old and new lines,
//! each with the words it marks in `[]` and, on a line shown once, its deleted text in `{}`.
//! Side by side, a row is its left line and its right line on either side of `│`, padding as
//! `·`.
//! A move's note reads as its text.

use indoc::{formatdoc, indoc};

use super::once::{self, Script};
use super::{Body, Cell, Folds, Layout, Presentation, RowKind, build, present};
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

/// The rows of `path` in a review changing `base` to `head`, in `layout`, spelled out.
fn rows(
    base: &[(&str, &str)],
    head: &[(&str, &str)],
    path: &str,
    layout: DiffLayout,
) -> Vec<String> {
    let (_dir, review) = review(base, head);
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    let units = view.units_of_file(path);
    let folds = Folds {
        layout,
        ..Folds::default()
    };
    let presentation = Presentation {
        layout,
        view: DiffView::Hunks,
        ..Presentation::default()
    };
    spelled(&present(
        build(&crate::rows::Source::Verified(view), &units, &folds),
        presentation,
    ))
}

/// The code rows and move notes of `layout`, spelled out.
fn spelled(layout: &Layout) -> Vec<String> {
    layout
        .rows
        .iter()
        .filter_map(|row| match &row.body {
            Body::Code(cell) => Some(cell_text(cell)),
            Body::Pair(pair) => Some(format!(
                "{} │ {}",
                pair.left.as_ref().map_or("·".to_owned(), cell_text),
                pair.right.as_ref().map_or("·".to_owned(), cell_text)
            )),
            Body::Note(note) => (note.kind == RowKind::Moved).then(|| note.text.clone()),
        })
        .collect()
}

/// A line of code, its sign before it and its marks spelled out.
fn cell_text(cell: &Cell) -> String {
    let sign = match cell.kind {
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

/// The script of the one move with edits of a review changing `base` to `head`, checked to
/// read back as both its sides, byte for byte, as its unified rows show it.
fn read_back_move(base: &[(&str, &str)], head: &[(&str, &str)]) {
    let (_dir, review) = review(base, head);
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    let moves = view.moves();
    let [found] = moves.as_slice() else {
        panic!("one move: {moves:?}");
    };
    let script = found.script.as_ref().expect("a move with edits");
    let (inserting, deleting) = once::tests::read_back(Script {
        removed: &script.source,
        added: &script.target,
        edits: &script.edits,
    });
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
    assert_eq!(
        rows(&base, &head, "b.rs", DiffLayout::Unified),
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
        rows(&base, &head, "b.rs", DiffLayout::SideBySide),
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
    read_back_move(&base, &head);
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
    assert_eq!(
        rows(&base, &head, "b.py", DiffLayout::Unified),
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
        rows(&base, &head, "b.py", DiffLayout::SideBySide),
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
    read_back_move(&base, &head);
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
    assert_eq!(
        rows(&base, &head, "t.rs", DiffLayout::Unified),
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
        rows(&base, &head, "t.rs", DiffLayout::SideBySide),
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
    assert_eq!(
        rows(&base, &head, "e.rs", DiffLayout::Unified),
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
        rows(&base, &head, "e.rs", DiffLayout::SideBySide),
        [
            "-     fn [parse]([text]: [&str]) -> [Result<Expectation, Error>] { \
             │ +     fn [new]([fields]: [Fields]) -> [Self] {",
            "-         let fields = split(text)?; │ ·",
            "-         [Ok(Expectation] { │ +         [Self] {",
            "-         }[)] │ +         }",
        ]
    );
}

/// A row side by side: the old line on its left and the new line on its right, either missing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Facing {
    old: Option<usize>,
    new: Option<usize>,
}

/// An oversized generated block, every line of it changed in one change and one line inserted
/// near its top, is too large to align: its anchors, the lines the edit script keeps whole,
/// still pair, and every other line faces padding, rather than each line after the insertion
/// facing the one before its own.
#[test]
fn an_oversized_block_keeps_its_anchors_and_shifts_nothing() {
    use review_core::analysis::EditKind::{Changed, Same};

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
    let old = formatdoc! {r#"
        {{
        {old_block}    "middle": true,
        {old_block}}}
    "#};
    let new = formatdoc! {r#"
        {{
        {new_block}    "middle": true,
        {new_block}}}
    "#};
    // One change replaces each block whole, between the lines kept around it.
    let mut edits = Vec::new();
    let (mut old_at, mut new_at) = (0, 0);
    let mut step = |kind, old_len: usize, new_len: usize| {
        edits.push(review_core::analysis::Edit {
            kind,
            removed: old_at..old_at + old_len,
            added: new_at..new_at + new_len,
        });
        (old_at, new_at) = (old_at + old_len, new_at + new_len);
    };
    let middle = "    \"middle\": true,\n".len();
    step(Same, 2, 2);
    step(Changed, old_block.len(), new_block.len());
    step(Same, middle, middle);
    step(Changed, old_block.len(), new_block.len());
    step(Same, 2, 2);
    let shown = once::lines(
        Script {
            removed: &old,
            added: &new,
            edits: &edits,
        },
        false,
    );
    // The rows side by side, each its old line and its new line.
    let mut rows: Vec<Facing> = Vec::new();
    for shown in &shown {
        let (line, paired, old) = match shown {
            once::Shown::Removed { line, paired, .. } => (*line, paired, true),
            once::Shown::Added { line, paired, .. } => (*line, paired, false),
            once::Shown::Once { .. } => panic!("side by side shows nothing once"),
        };
        if rows.len() <= paired.slot {
            rows.resize(paired.slot + 1, Facing::default());
        }
        let row = &mut rows[paired.slot];
        if old {
            row.old = Some(line);
        } else {
            row.new = Some(line);
        }
    }
    let both: Vec<Facing> = rows
        .iter()
        .copied()
        .filter(|row| row.old.is_some() && row.new.is_some())
        .collect();
    let at = |old, new| Facing {
        old: Some(old),
        new: Some(new),
    };
    // The opening brace, the middle line and the closing brace pair, and nothing else.
    assert_eq!(both, [at(0, 0), at(1201, 1202), at(2402, 2404)]);
    assert_eq!(rows.len(), 3 + 1200 * 2 + 1201 * 2);
}
