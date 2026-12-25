//! Move detection.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use color_eyre::eyre::{self, OptionExt as _};
use googletest::prelude::*;
use indoc::{formatdoc, indoc};
use review_core::analysis::{EditKind, MoveKind, Unit};
use review_core::git::MAX_TEXT_BLOB_BYTES;
use review_core::{MoveId, UnitState};

use crate::common::{GIT_ENV, TestRepo, indent, refresh, summaries};

const FUNCTION: &str = indoc! {"
    fn moved_function(input: u32) -> u32 {
        let doubled = input * 2;
        let shifted = doubled + 7;
        let masked = shifted & 0xff;
        let scaled = masked * 3;
        scaled - 1
    }
"};

/// Commits `files` on `main` and `changed` on `feature` (an empty text deletes the file).
fn setup(
    files: &[(&str, &str)],
    changed: &[(&str, &str)],
) -> eyre::Result<(TestRepo, review_core::Review)> {
    let repo = TestRepo::new()?;
    for (path, text) in files {
        repo.write(path, text)?;
    }
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    for (path, text) in changed {
        repo.write(path, text)?;
    }
    repo.commit("change")?;
    let review = repo.review()?;
    refresh(&review)?;
    Ok((repo, review))
}

/// A function moved to another file is one move, and both its units are covered.
#[test]
fn function_moved_to_another_file_is_one_move() -> eyre::Result<()> {
    let (_repo, review) = setup(
        &[
            (
                "a.rs",
                &formatdoc!(
                    "
                        fn keep() {{}}
                        {FUNCTION}fn tail() {{}}
                    "
                ),
            ),
            ("b.rs", "fn other() {}\n"),
        ],
        &[
            (
                "a.rs",
                indoc! {"
                    fn keep() {}
                    fn tail() {}
                "},
            ),
            (
                "b.rs",
                &formatdoc!(
                    "
                        fn other() {{}}
                        {FUNCTION}"
                ),
            ),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let moves = view.moves();
    assert_that!(moves, len(eq(1)));
    assert_that!(moves[0].kind, eq(MoveKind::Moved));
    assert_that!(moves[0].source.location.path.as_str(), eq("a.rs"));
    assert_that!(moves[0].target.location.path.as_str(), eq("b.rs"));
    let analysis = view
        .analysis()
        .ok_or_else(|| eyre::eyre!("missing sealed analysis"))?;
    assert!(analysis.units.iter().all(|unit| unit.moved));

    // Acknowledging the move marks both units, and nothing else.
    let marked = review.acknowledge_move(&view, moves[0].id)?;
    assert_that!(marked, len(eq(2)));
    let history = review.history()?;
    let view = history.current_view()?;
    assert!(
        view.unit_ids()
            .iter()
            .all(|&id| view.state(id).is_ok_and(UnitState::is_reviewed))
    );
    Ok(())
}

/// A block removed from one file and added to two others has two destinations as well
/// supported: neither is a move, the removal and both additions show in full, and each addition
/// notes where the base held the code, which carries no review state.
#[test]
fn a_block_copied_to_two_places_is_no_move() -> eyre::Result<()> {
    let (_repo, review) = setup(
        &[
            (
                "a.rs",
                &formatdoc!(
                    "
                        fn keep() {{}}
                        {FUNCTION}fn tail() {{}}
                    "
                ),
            ),
            ("b.rs", "fn b() {}\n"),
            ("c.rs", "fn c() {}\n"),
        ],
        &[
            (
                "a.rs",
                indoc! {"
                    fn keep() {}
                    fn tail() {}
                "},
            ),
            (
                "b.rs",
                &formatdoc!(
                    "
                        fn b() {{}}
                        {FUNCTION}"
                ),
            ),
            (
                "c.rs",
                &formatdoc!(
                    "
                        fn c() {{}}
                        {FUNCTION}"
                ),
            ),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(view.moves(), is_empty());
    let analysis = view
        .analysis()
        .ok_or_else(|| eyre::eyre!("missing sealed analysis"))?;
    assert_that!(analysis.units, len(eq(3)));
    for unit in view.unit_ids() {
        assert!(!view.unit(unit)?.moved);
        assert_that!(view.collapse(unit)?, none());
    }
    let copies: Vec<String> = view
        .unit_ids()
        .into_iter()
        .flat_map(|unit| view.copies_into(unit))
        .map(|copied| {
            let (lines, origin) = (&copied.location, &copied.origin);
            format!(
                "{}:{}–{} ← {}:{}–{}",
                lines.path, lines.line, lines.end_line, origin.path, origin.line, origin.end_line
            )
        })
        .collect();
    assert_that!(
        copies,
        elements_are![eq("b.rs:2–8 ← a.rs:2–8"), eq("c.rs:2–8 ← a.rs:2–8")]
    );
    Ok(())
}

/// A moved block with a one-line edit is a move with edits: expanded, not collapsed.
#[test]
fn moved_block_with_edit_is_expanded() -> eyre::Result<()> {
    let edited = FUNCTION.replace(
        "let masked = shifted & 0xff;",
        "let masked = shifted & 0x0f;",
    );
    let (_repo, review) = setup(
        &[
            (
                "a.rs",
                &formatdoc!(
                    "
                        fn keep() {{}}
                        {FUNCTION}fn tail() {{}}
                    "
                ),
            ),
            ("b.rs", "fn other() {}\n"),
        ],
        &[
            (
                "a.rs",
                indoc! {"
                    fn keep() {}
                    fn tail() {}
                "},
            ),
            (
                "b.rs",
                &formatdoc!(
                    "
                        fn other() {{}}
                        {edited}"
                ),
            ),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let moves = view.moves();
    assert_that!(moves, len(eq(1)));
    assert_that!(moves[0].kind, eq(MoveKind::MovedWithEdits));
    assert_that!(
        moves[0].source.location.end_line - moves[0].source.location.line,
        eq(6)
    );
    let analysis = view
        .analysis()
        .ok_or_else(|| eyre::eyre!("missing sealed analysis"))?;
    assert!(analysis.units.iter().all(|unit| !unit.moved));
    assert!(matches!(
        review.acknowledge_move(&view, moves[0].id),
        Err(review_core::Error::MoveHasEdits(_))
    ));
    Ok(())
}

/// A YAML block re-nested under the key that moves above it stays where it is, its new
/// indentation a change to review: YAML reads indentation, so it is never a plain move nor only
/// reformatted.
#[test]
fn renested_yaml_block_is_not_a_plain_move() -> eyre::Result<()> {
    let block = indoc! {"
        server:
          host: example.com
          port: 8080
          timeout: 30
          retries: 5
          backoff: exponential
          protocol: https
    "};
    let nested = block
        .lines()
        .map(|line| format!("  {line}\n"))
        .collect::<Vec<_>>()
        .concat();
    let (_repo, review) = setup(
        &[(
            "config.yaml",
            &formatdoc!(
                "
                    {block}top:
                      a: 1
                "
            ),
        )],
        &[(
            "config.yaml",
            &formatdoc!(
                "
                    top:
                      a: 1
                    {nested}"
            ),
        )],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(view.moves(), is_empty());
    let analysis = view
        .analysis()
        .ok_or_else(|| eyre::eyre!("missing sealed analysis"))?;
    assert!(
        analysis
            .units
            .iter()
            .all(|unit| !unit.moved && !unit.formatting_only())
    );
    // The block's lines are a chunk of their own that changes only their whitespace.
    assert!(analysis.units.iter().any(|unit| {
        unit.chunk()
            .is_some_and(|chunk| chunk.whitespace_only && chunk.removed.contains("server:"))
    }));
    Ok(())
}

/// A Rust function moved into a module, re-indented with it and with one of its lines wrapped
/// anew as a formatter does at the deeper indent, differs only in formatting: a plain move.
#[test]
fn reformatted_rust_move_is_a_plain_move() -> eyre::Result<()> {
    let wrapped = indoc! {"
        mod inner {
            fn moved_function(input: u32) -> u32 {
                let doubled = input * 2;
                let shifted = doubled + 7;
                let masked =
                    shifted & 0xff;
                let scaled = masked * 3;
                scaled - 1
            }
        }
    "};
    let (_repo, review) = setup(
        &[
            (
                "a.rs",
                &formatdoc!(
                    "
                        fn keep() {{}}
                        {FUNCTION}fn tail() {{}}
                    "
                ),
            ),
            ("b.rs", "fn other() {}\n"),
        ],
        &[
            (
                "a.rs",
                indoc! {"
                    fn keep() {}
                    fn tail() {}
                "},
            ),
            (
                "b.rs",
                &formatdoc!(
                    "
                        fn other() {{}}
                        {wrapped}"
                ),
            ),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let moves = view.moves();
    assert_that!(moves, len(eq(1)));
    assert_that!(moves[0].kind, eq(MoveKind::Moved));
    assert!(moves[0].inner().is_none());
    Ok(())
}

/// A Python function that a class moving above it takes in as a method stays where it is,
/// re-indented: its syntax tree changes, so the re-indent is a change to review, never only
/// reformatted.
#[test]
fn python_moved_into_a_class_keeps_its_edits() -> eyre::Result<()> {
    let function = indoc! {"
        def moved_function(value):
            doubled = value * 2
            shifted = doubled + 7
            masked = shifted & 0xFF
            scaled = masked * 3
            return scaled - 1
    "};
    let method = function
        .lines()
        .map(|line| format!("    {line}\n"))
        .collect::<Vec<_>>()
        .concat();
    let (_repo, review) = setup(
        &[(
            "a.py",
            &formatdoc!(
                "
                    {function}

                    class Holder:
                        pass
                "
            ),
        )],
        &[(
            "a.py",
            &formatdoc!(
                "
                    class Holder:
                        pass

                    {method}"
            ),
        )],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(view.moves(), is_empty());
    let analysis = view
        .analysis()
        .ok_or_else(|| eyre::eyre!("missing sealed analysis"))?;
    let reindented = analysis.units.iter().find(|unit| {
        unit.chunk()
            .is_some_and(|chunk| chunk.removed.starts_with("def moved_function"))
    });
    assert!(reindented.is_some_and(|unit| {
        !unit.formatting_only() && unit.chunk().is_some_and(|chunk| chunk.whitespace_only)
    }));
    Ok(())
}

/// Code a new call wraps where it stands is re-indented in place, not moved: its chunk keeps it
/// where it was, so no move claims it.
#[test]
fn code_reindented_in_place_is_no_move() -> eyre::Result<()> {
    let (_repo, review) = setup(
        &[(
            "a.rs",
            indoc! {"
                fn reasoning(id: &str, summary: &[&str]) -> Item {
                    Item::Reasoning(Box::new(ReasoningItem {
                        content: Some(Vec::new()),
                        id: id.to_owned(),
                        summary: Some(summary.iter().map(|&line| line.to_owned()).collect()),
                    }))
                }
            "},
        )],
        &[(
            "a.rs",
            indoc! {"
                fn reasoning(id: &str, summary: &[&str]) -> Item {
                    item(ItemVariant::Reasoning(Box::new(
                        ReasoningItem {
                            content: Some(Vec::new()),
                            id: id.to_owned(),
                            summary: Some(summary.iter().map(|&line| line.to_owned()).collect()),
                        },
                    )))
                }
            "},
        )],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(view.moves(), is_empty());
    Ok(())
}

/// A function that leaves a block as the block's closing line moves above it crosses only that
/// line and a blank one: aligned by code, the function stays where it is, re-indented, and the
/// closing line moves, so there is no move, only the closing line removed and added and the
/// re-indent between them, which is only reformatted.
#[test]
fn code_crossing_only_a_closing_line_is_no_move() -> eyre::Result<()> {
    let (_repo, review) = setup(
        &[(
            "a.js",
            indoc! {r#"
                describe("ledger", () => {
                  it("applies", () => {});
                  function helper(input) {
                    const doubled = input * 2;
                    const shifted = doubled + 7;
                    return doubled + shifted;
                  }
                });

                run();
            "#},
        )],
        &[(
            "a.js",
            indoc! {r#"
                describe("ledger", () => {
                  it("applies", () => {});
                });

                function helper(input) {
                  const doubled = input * 2;
                  const shifted = doubled + 7;
                  return doubled + shifted;
                }

                run();
            "#},
        )],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let analysis = view
        .analysis()
        .ok_or_else(|| eyre::eyre!("missing sealed analysis"))?;
    let chunks: Vec<bool> = analysis
        .units
        .iter()
        .filter(|unit| unit.chunk().is_some())
        .map(Unit::formatting_only)
        .collect();
    assert_that!(chunks, elements_are![eq(&false), eq(&true), eq(&false)]);
    assert_that!(view.moves(), is_empty());
    Ok(())
}

/// Code wrapped in place may also be copied elsewhere, verbatim as it was, into an existing
/// function: the copy is longer than any run left in place, but the code stayed, so the copy is
/// an addition, not a move that could fold it.
#[test]
fn a_copy_of_code_that_stayed_is_no_move() -> eyre::Result<()> {
    let expression = indoc! {"
        Item::Reasoning(Box::new(ReasoningItem {
            content: Some(Vec::new()),
            id: id.to_owned(),
            summary: Some(summary.iter().map(|&line| line.to_owned()).collect()),
        }))
    "};
    let in_function = |body: &str| {
        formatdoc!(
            "
                fn reasoning(id: &str, summary: &[&str]) -> Item {{
                {body}}}
            ",
            body = indent(body, "    "),
        )
    };
    let (_repo, review) = setup(
        &[
            ("a.rs", &in_function(expression)),
            ("b.rs", &in_function("log(id);\n")),
        ],
        &[
            (
                "a.rs",
                &in_function(indoc! {"
                    item(ItemVariant::Reasoning(Box::new(
                        ReasoningItem {
                            content: Some(Vec::new()),
                            id: id.to_owned(),
                            summary: Some(summary.iter().map(|&line| line.to_owned()).collect()),
                        },
                    )))
                "}),
            ),
            ("b.rs", &in_function(&["log(id);\n", expression].concat())),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(view.moves(), is_empty());
    Ok(())
}

/// Extracts the code around an `audit` call that stays where it was into an existing function of
/// b.rs, with `between` written between the two extracted runs there.
fn extract_around_a_call(between: &str) -> eyre::Result<(TestRepo, review_core::Review)> {
    let before = indoc! {"
        let total = entries.len();
        let valid = entries.iter().filter(|entry| entry.valid).count();
        let ratio = valid as f64 / total.max(1) as f64;
    "};
    let after = indoc! {r#"
        let skipped = total - valid;
        let message = format!("{valid} of {total} valid, {skipped} skipped");
        println!("{message} at {ratio}");
    "#};
    let audit = "audit(\"process\", entries.len());\n";
    let function = |name: &str, body: &str| {
        formatdoc!(
            "
                fn {name}(entries: &[Entry]) {{
                {body}}}
            ",
            body = indent(body, "    "),
        )
    };
    setup(
        &[
            (
                "a.rs",
                &function("process", &[before, audit, after].concat()),
            ),
            ("b.rs", &function("summary", "log(entries);\n")),
        ],
        &[
            (
                "a.rs",
                &function(
                    "process",
                    &formatdoc!(
                        "
                            if !entries.is_empty() {{
                            {audit}}}
                        ",
                        audit = indent(audit, "    "),
                    ),
                ),
            ),
            (
                "b.rs",
                &function(
                    "summary",
                    &["log(entries);\n", before, between, after].concat(),
                ),
            ),
        ],
    )
}

/// Code extracted from around a call that stays where it was moves as two runs, never merged
/// across that call, so a copy of the call between them at the destination stays an addition.
#[test]
fn a_move_never_merges_across_code_that_stayed() -> eyre::Result<()> {
    let (_repo, review) = extract_around_a_call("audit(\"process\", entries.len());\n")?;
    let history = review.history()?;
    let view = history.current_view()?;
    let targets: Vec<(usize, usize)> = view
        .moves()
        .iter()
        .filter(|found| found.target.location.path == "b.rs")
        .map(|found| (found.target.location.line, found.target.location.end_line))
        .collect();
    // b.rs holds the first run on lines 3–5, the call on line 6 and the second run on 7–9.
    assert_that!(targets, unordered_elements_are![eq(&(3, 5)), eq(&(7, 9))]);
    Ok(())
}

/// Two plain moves that land side by side make up one added chunk between them, but neither
/// covers it, and acknowledging either marks nothing there: the chunk is not folded as moved.
#[test]
fn a_chunk_two_moves_cover_together_is_not_folded() -> eyre::Result<()> {
    let (_repo, review) = extract_around_a_call("")?;
    let history = review.history()?;
    let view = history.current_view()?;
    let moves = view.moves();
    assert_that!(moves, len(eq(2)));
    assert!(moves.iter().all(|found| found.kind == MoveKind::Moved));
    let analysis = view
        .analysis()
        .ok_or_else(|| eyre::eyre!("missing sealed analysis"))?;
    let destination = view
        .units_of_file("b.rs")
        .into_iter()
        .find(|unit| {
            analysis
                .unit(unit.index())
                .is_some_and(|unit| unit.chunk().is_some())
        })
        .ok_or_else(|| eyre::eyre!("no chunk in b.rs"))?;
    // Together the moves cover the whole chunk, lines 3–8 of b.rs.
    let targets: Vec<(usize, usize)> = moves
        .iter()
        .map(|found| (found.target.location.line, found.target.location.end_line))
        .collect();
    assert_that!(targets, unordered_elements_are![eq(&(3, 5)), eq(&(6, 8))]);
    let chunk = analysis
        .unit(destination.index())
        .and_then(|unit| unit.chunk())
        .ok_or_else(|| eyre::eyre!("no chunk"))?;
    assert_that!((chunk.new.start, chunk.new.len), eq((2, 6)));
    assert!(
        analysis
            .unit(destination.index())
            .is_some_and(|unit| !unit.moved)
    );
    assert_that!(view.collapse(destination)?, none());
    for found in &moves {
        assert!(!view.units_covered_by_move(found.id)?.contains(&destination));
    }
    Ok(())
}

/// A chunk the syntax proof shows only reformatted kept all of its code, rewrapped lines too, so
/// none of it pairs with a copy of the old code elsewhere.
#[test]
fn a_copy_of_reformatted_code_is_no_move() -> eyre::Result<()> {
    let statements = indoc! {"
        let total = input.iter().copied().map(u64::from).sum::<u64>();
        let largest = input.iter().copied().max().unwrap_or_default();
        let smallest = input.iter().copied().min().unwrap_or_default();
    "};
    let rest = indoc! {"
        let spread = u64::from(largest - smallest);
        let doubled = spread * 2;
        let halved = total / 2;
        let sum = doubled + halved;
        sum.max(1)
    "};
    let wrapped = indoc! {"
        let total = input
            .iter()
            .copied()
            .map(u64::from)
            .sum::<u64>();
        let largest = input
            .iter()
            .copied()
            .max()
            .unwrap_or_default();
        let smallest = input
            .iter()
            .copied()
            .min()
            .unwrap_or_default();
    "};
    let function = |name: &str, body: &str| {
        formatdoc!(
            "
                fn {name}(input: &[u32]) -> u64 {{
                {body}}}
            ",
            body = indent(body, "    "),
        )
    };
    let first_of_rest = indent(rest.lines().next().unwrap_or_default(), "  ");
    let (_repo, review) = setup(
        &[
            (
                "a.rs",
                &function("compute", &[statements, &indent(rest, "  ")].concat()),
            ),
            ("b.rs", &function("other", "log(input);\n")),
        ],
        &[
            ("a.rs", &function("compute", &[wrapped, rest].concat())),
            (
                "b.rs",
                &function(
                    "other",
                    &["log(input);\n", statements, &first_of_rest].concat(),
                ),
            ),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let analysis = view
        .analysis()
        .ok_or_else(|| eyre::eyre!("missing sealed analysis"))?;
    assert!(
        view.units_of_file("a.rs").iter().all(|unit| analysis
            .unit(unit.index())
            .is_some_and(Unit::formatting_only)),
        "a.rs is only reformatted"
    );
    assert_that!(view.moves(), is_empty());
    Ok(())
}

/// A blank line inside moved code never splits the move, even where a blank line of different
/// whitespace replaces the code where it left.
#[test]
fn a_blank_line_in_moved_code_never_splits_the_move() -> eyre::Result<()> {
    let commands = formatdoc! {"
        cp build/output.tar.gz /srv/releases/current.tar.gz
        tar -xzf /srv/releases/current.tar.gz -C /srv/app
        {spaces}
        systemctl restart app.service --no-block
        curl --fail http://localhost:8080/health
    ", spaces = "  "};
    let (_repo, review) = setup(
        &[
            (
                "a.sh",
                &formatdoc!(
                    "
                        echo start
                        {commands}echo done
                    "
                ),
            ),
            ("b.sh", "echo other\n"),
        ],
        &[
            (
                "a.sh",
                indoc! {"
                    echo start
                    make clean all
                    make install

                    make test
                    make package
                    echo done
                "},
            ),
            (
                "b.sh",
                &formatdoc!(
                    "
                        echo other
                        {commands}"
                ),
            ),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let moves = view.moves();
    assert_that!(moves, len(eq(1)));
    assert_that!(moves[0].kind, eq(MoveKind::Moved));
    assert_that!(
        (
            moves[0].target.location.line,
            moves[0].target.location.end_line
        ),
        eq((2, 6))
    );
    Ok(())
}

/// Acknowledging a move that only partly covers a chunk leaves that chunk unreviewed.
#[test]
fn partial_move_acknowledgement_leaves_chunk_unreviewed() -> eyre::Result<()> {
    let (_repo, review) = setup(
        &[
            (
                "a.rs",
                &formatdoc!(
                    "
                        fn keep() {{}}
                        {FUNCTION}fn tail() {{}}
                    "
                ),
            ),
            ("b.rs", "fn other() {}\n"),
        ],
        &[
            (
                "a.rs",
                indoc! {"
                    fn keep() {}
                    fn tail_renamed() {}
                "},
            ),
            (
                "b.rs",
                &formatdoc!(
                    "
                        fn other() {{}}
                        {FUNCTION}"
                ),
            ),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let moves = view.moves();
    assert_that!(moves, len(eq(1)));
    let marked = review.acknowledge_move(&view, moves[0].id)?;
    assert_that!(marked, elements_are![eq(&moves[0].target.unit)]);

    let history = review.history()?;
    let units = summaries(&history, view.number())?;
    let source = units
        .iter()
        .find(|unit| unit.path == "a.rs")
        .ok_or_else(|| eyre::eyre!("no source unit"))?;
    assert_that!(source.state, eq(UnitState::New));
    // An ID whose evidence no move of the revision has names nothing.
    let unknown: MoveId = format!("m{}.000000000000", view.number()).parse()?;
    assert!(matches!(
        review.acknowledge_move(&history.current_view()?, unknown),
        Err(review_core::Error::UnknownMove(_))
    ));
    Ok(())
}

/// After a rename, a move's source names the old path its base-side line numbers refer to.
#[test]
fn move_source_uses_old_path_after_rename() -> eyre::Result<()> {
    let filler = crate::common::rust_functions(12);
    let (repo, _) = setup(
        &[
            ("old.rs", &format!("{filler}{FUNCTION}")),
            ("b.rs", "fn other() {}\n"),
        ],
        &[(
            "b.rs",
            &formatdoc!(
                "
                    fn other() {{}}
                    {FUNCTION}"
            ),
        )],
    )?;
    repo.git(&["mv", "old.rs", "new.rs"])?;
    repo.write("new.rs", &filler)?;
    repo.commit("rename and move out")?;
    let review = repo.review()?;
    refresh(&review)?;
    let history = review.history()?;
    let view = history.current_view()?;
    let analysis = view
        .analysis()
        .ok_or_else(|| eyre::eyre!("missing sealed analysis"))?;
    assert!(
        analysis
            .files
            .iter()
            .any(|file| matches!(file.status, review_core::git::ChangeStatus::Renamed { .. }))
    );
    let moves = view.moves();
    assert_that!(moves, len(eq(1)));
    assert_that!(moves[0].source.location.path.as_str(), eq("old.rs"));
    assert_that!(moves[0].target.location.path.as_str(), eq("b.rs"));
    Ok(())
}

/// The engine says how each unit is collapsed, so front ends do not decide it themselves: plain
/// moves name their move, noise names its category, and nearby units share a display hunk.
#[test]
fn collapse_reasons_and_display_hunks() -> eyre::Result<()> {
    use review_core::Collapse;

    let (_repo, review) = setup(
        &[
            (
                "a.rs",
                &formatdoc!(
                    "
                        fn keep() {{}}
                        {FUNCTION}fn tail() {{}}
                    "
                ),
            ),
            ("b.rs", "fn other() {}\n"),
            ("Cargo.lock", "version = 3\n"),
            (
                "c.rs",
                indoc! {"
                    fn c1() {}
                    fn c2() {}
                    fn c3() {}
                    fn c4() {}
                "},
            ),
        ],
        &[
            (
                "a.rs",
                indoc! {"
                    fn keep() {}
                    fn tail() {}
                "},
            ),
            (
                "b.rs",
                &formatdoc!(
                    "
                        fn other() {{}}
                        {FUNCTION}"
                ),
            ),
            ("Cargo.lock", "version = 4\n"),
            (
                "c.rs",
                indoc! {"
                    fn c1() { 1 }
                    fn c2() {}
                    fn c3() { 3 }
                    fn c4() {}
                "},
            ),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let by_path = |path: &str| -> Vec<review_core::UnitId> {
        view.unit_ids()
            .into_iter()
            .filter(|&id| view.file(id).is_ok_and(|file| file.display_path() == path))
            .collect()
    };
    let moved = by_path("b.rs")[0];
    match view.collapse(moved)? {
        Some(Collapse::Moved(found)) => assert_that!(found.target.unit, eq(moved)),
        other => return Err(eyre::eyre!("expected a moved collapse, got {other:?}")),
    }
    assert!(matches!(
        view.collapse(by_path("Cargo.lock")[0])?,
        Some(Collapse::Noise(_))
    ));
    let edits = by_path("c.rs");
    assert_that!(edits, len(eq(2)));
    assert_that!(view.collapse(edits[0])?, none());
    assert_that!(view.display_hunks(&edits), elements_are![eq(&edits)]);
    Ok(())
}

/// The steps of a move's edit script, each its kind with its source and its target text,
/// checked to cover both sides in order, byte for byte.
fn script_steps(found: &review_core::MoveView) -> eyre::Result<Vec<(EditKind, String, String)>> {
    let script = found
        .script
        .as_ref()
        .ok_or_else(|| eyre::eyre!("a move with edits has a script: {found:?}"))?;
    let (mut source_at, mut target_at) = (0, 0);
    let mut steps = Vec::new();
    for edit in &script.edits {
        assert_eq!(
            (edit.removed.start, edit.added.start),
            (source_at, target_at)
        );
        (source_at, target_at) = (edit.removed.end, edit.added.end);
        steps.push((
            edit.kind,
            script.source[edit.removed.clone()].to_owned(),
            script.target[edit.added.clone()].to_owned(),
        ));
    }
    assert_eq!(
        (source_at, target_at),
        (script.source.len(), script.target.len())
    );
    Ok(steps)
}

/// The changed tokens of `steps`, each with its source and target text.
fn changed(steps: &[(EditKind, String, String)]) -> Vec<(&str, &str)> {
    steps
        .iter()
        .filter(|(kind, ..)| *kind == EditKind::Changed)
        .map(|(_, old, new)| (old.as_str(), new.as_str()))
        .collect()
}

/// A function long enough that two edits seven lines apart leave it one move: runs of three
/// equal lines and more on either side of each edit.
const LONG_FUNCTION: &str = indoc! {"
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
        first + second + third + fourth + fifth + sixth + seventh + eighth + ninth
    }
"};

/// A Rust function moved into an `impl` block of another file, re-indented with it and with
/// two words changed, keeps its edits, and its edit script changes only those words: Rust's
/// indentation is layout in both files, the first line's too, though the code before it differs
/// on each side.
#[test]
fn a_moves_script_changes_only_the_words_it_edited() -> eyre::Result<()> {
    let edited = indent(
        &LONG_FUNCTION
            .replace("& 0xff", "& 0x0f")
            .replace("% 5", "% 9"),
        "    ",
    );
    let (_repo, review) = setup(
        &[
            (
                "a.rs",
                &formatdoc! {"
                    use std::fmt;
                    {LONG_FUNCTION}fn tail() {{}}
                "},
            ),
            ("b.rs", "struct Holder;\n"),
        ],
        &[
            (
                "a.rs",
                indoc! {"
                    use std::fmt;
                    fn tail() {}
                "},
            ),
            (
                "b.rs",
                &formatdoc! {"
                    struct Holder;

                    impl Holder {{
                    {edited}}}
                "},
            ),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let moves = view.moves();
    assert_that!(moves, len(eq(1)));
    assert_that!(moves[0].kind, eq(MoveKind::MovedWithEdits));
    let steps = script_steps(&moves[0])?;
    assert_that!(changed(&steps), eq(&vec![("0xff", "0x0f"), ("5", "9")]));
    // Every changed gap, each line's new indentation among them, is layout.
    assert!(
        steps.iter().all(|(kind, ..)| *kind != EditKind::Whitespace),
        "{steps:#?}"
    );
    assert!(
        steps
            .iter()
            .any(|(kind, old, new)| *kind == EditKind::Layout && old.is_empty() && new == "    "),
        "the first line's indentation is layout: {steps:#?}"
    );
    Ok(())
}

/// A Python function moved into a class in another file, with one call renamed, keeps its new
/// indentation as changes of its own: Python reads indentation, so the gap before each
/// statement records it, and its change stays visible beside the rename.
#[test]
fn a_python_moves_script_keeps_its_indentation_changes() -> eyre::Result<()> {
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
    let (_repo, review) = setup(
        &[
            (
                "a.py",
                &formatdoc! {"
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
                "},
            ),
        ],
        &[
            (
                "a.py",
                indoc! {"
                    import os


                    TAIL = 1
                "},
            ),
            (
                "b.py",
                &formatdoc! {"
                    class Holder:
                        pass

                    {method}"},
            ),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let moves = view.moves();
    assert_that!(moves, len(eq(1)));
    let steps = script_steps(&moves[0])?;
    assert_that!(changed(&steps), eq(&vec![("compute", "calculate")]));
    // Each of the eight lines gained four spaces of indentation, a change of its own.
    let indented: Vec<(&str, &str)> = steps
        .iter()
        .filter(|(kind, ..)| *kind == EditKind::Whitespace)
        .map(|(_, old, new)| (old.trim_start_matches('\n'), new.trim_start_matches('\n')))
        .collect();
    assert_that!(indented, len(eq(8)), "{steps:#?}");
    assert!(
        indented
            .iter()
            .all(|(old, new)| new.strip_prefix(old) == Some("    ")),
        "{indented:?}"
    );
    assert!(steps.iter().all(|(kind, ..)| *kind != EditKind::Layout));
    Ok(())
}

/// Python lines moved out of a list into statements of their own lose an indentation that
/// meant nothing inside the brackets and now start statements at column zero, which means
/// something: the first line's dedent shows like the others', though neither of its gaps
/// records any indentation bytes.
#[test]
fn a_python_moves_first_dedent_out_of_brackets_shows() -> eyre::Result<()> {
    let calls = indoc! {"
        report_alpha(project),
        report_beta(project),
        report_gamma(project),
        report_delta(project),
        report_epsilon(project),
        report_zeta(project),
        report_eta(project),
        report_theta(project),
    "};
    let listed = indent(calls, "    ");
    let statements = calls.replace("report_delta(", "report_renamed(");
    let (_repo, review) = setup(
        &[
            (
                "a.py",
                &formatdoc! {"
                    import os

                    CHECKS = [
                    {listed}]

                    TAIL = 1
                "},
            ),
            ("b.py", "prepare()\n"),
        ],
        &[
            (
                "a.py",
                indoc! {"
                    import os

                    CHECKS = []

                    TAIL = 1
                "},
            ),
            (
                "b.py",
                &formatdoc! {"
                    prepare()
                    {statements}"},
            ),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let moves = view.moves();
    assert_that!(moves, len(eq(1)));
    let steps = script_steps(&moves[0])?;
    assert_that!(
        changed(&steps),
        eq(&vec![("report_delta", "report_renamed")])
    );
    assert_that!(
        steps.first(),
        some(eq(&(
            EditKind::Whitespace,
            "    ".to_owned(),
            String::new()
        ))),
        "{steps:#?}"
    );
    assert!(steps.iter().all(|(kind, ..)| *kind != EditKind::Layout));
    Ok(())
}

/// A move out of a file renamed from `.txt` to `.json` judges its source by the path it had:
/// as text no gap is layout, so its new indentation stays a change, though both its files are
/// JSON at the head.
#[test]
fn a_moves_source_is_judged_in_the_language_of_its_own_path() -> eyre::Result<()> {
    let block = indoc! {r#"
        "moved": {
          "alpha": 1,
          "beta": 2,
          "gamma": 3,
          "delta": 4,
          "epsilon": 5,
          "zeta": 6,
          "eta": 7
        },
    "#};
    let filler = (0..12)
        .map(|index| format!("  \"key_{index}\": {index},\n"))
        .collect::<Vec<_>>()
        .concat();
    let source = indent(block, "  ");
    let target = indent(&block.replace(r#""delta": 4"#, r#""delta": 40"#), "    ");
    let (repo, _) = setup(
        &[
            (
                "data.txt",
                &formatdoc! {r#"
                    {{
                    {source}{filler}  "end": 0
                    }}
                "#},
            ),
            (
                "b.json",
                indoc! {r#"
                    {
                      "other": 0
                    }
                "#},
            ),
        ],
        &[(
            "b.json",
            &formatdoc! {r#"
                {{
                  "wrapper": {{
                {target}    "last": 0
                  }},
                  "other": 0
                }}
            "#},
        )],
    )?;
    repo.git(&["mv", "data.txt", "data.json"])?;
    repo.write(
        "data.json",
        &formatdoc! {r#"
            {{
            {filler}  "end": 0
            }}
        "#},
    )?;
    repo.commit("rename and move out")?;
    let review = repo.review()?;
    refresh(&review)?;
    let history = review.history()?;
    let view = history.current_view()?;
    let moves = view.moves();
    assert_that!(moves, len(eq(1)));
    assert_that!(moves[0].source.location.path.as_str(), eq("data.txt"));
    let steps = script_steps(&moves[0])?;
    assert_that!(changed(&steps), eq(&vec![("4", "40")]));
    assert!(
        steps.iter().any(|(kind, ..)| *kind == EditKind::Whitespace),
        "{steps:#?}"
    );
    assert!(steps.iter().all(|(kind, ..)| *kind != EditKind::Layout));
    Ok(())
}

/// An analysis cached before moves kept their edit scripts, in format 16, is computed again
/// rather than trusted, so no move with edits is shown without its script.
#[test]
fn an_analysis_cached_without_move_scripts_is_recomputed() -> eyre::Result<()> {
    let edited = FUNCTION.replace("& 0xff", "& 0x0f");
    let repo = TestRepo::new()?;
    repo.write(
        "a.rs",
        &formatdoc! {"
            fn keep() {{}}
            {FUNCTION}fn tail() {{}}
        "},
    )?;
    repo.write("b.rs", "fn other() {}\n")?;
    let base = repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(
        "a.rs",
        indoc! {"
            fn keep() {}
            fn tail() {}
        "},
    )?;
    repo.write(
        "b.rs",
        &formatdoc! {"
            fn other() {{}}
            {edited}"},
    )?;
    let head = repo.commit("change")?;
    let review = repo.review()?;
    refresh(&review)?;
    let path = review.dir().analysis(
        &review_core::ObjectId::parse(&base)?,
        &review_core::ObjectId::parse(&head)?,
    );
    let mut cached: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    cached["format"] = 16.into();
    for found in cached["moves"]
        .as_array_mut()
        .ok_or_else(|| eyre::eyre!("no moves"))?
    {
        found
            .as_object_mut()
            .ok_or_else(|| eyre::eyre!("a move is an object"))?
            .remove("edits");
    }
    std::fs::write(&path, serde_json::to_vec(&cached)?)?;

    let history = review.history()?;
    let view = history.current_view()?;
    let moves = view.moves();
    assert_that!(moves, len(eq(1)));
    assert_that!(
        changed(&script_steps(&moves[0])?),
        eq(&vec![("0xff", "0x0f")])
    );
    let rewritten: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_that!(
        rewritten["format"],
        eq(&serde_json::json!(review_core::analysis::ANALYSIS_FORMAT))
    );
    Ok(())
}

/// Each move: its kind and its two ends, as `Moved a.rs:2–8 → b.rs:2–8`.
fn endpoints(view: &review_core::RevisionView<'_>) -> Vec<String> {
    view.moves()
        .into_iter()
        .map(|found| {
            let (source, target) = (&found.source.location, &found.target.location);
            format!(
                "{:?} {}:{}–{} → {}:{}–{}",
                found.kind,
                source.path,
                source.line,
                source.end_line,
                target.path,
                target.line,
                target.end_line
            )
        })
        .collect()
}

/// A block removed from one file and added to another, while a third file the change leaves
/// alone holds the same lines, may as well be a copy of that file's code: no move shows, and
/// the base holds the lines twice, so no copy is noted either.
#[test]
fn a_copy_surviving_elsewhere_is_evidence_against_a_move() -> eyre::Result<()> {
    let (_repo, review) = setup(
        &[
            (
                "a.rs",
                &formatdoc!(
                    "
                        fn keep() {{}}
                        {FUNCTION}fn tail() {{}}
                    "
                ),
            ),
            ("b.rs", "fn b() {}\n"),
            (
                "c.rs",
                &formatdoc! {"
                fn c() {{}}
                {FUNCTION}"},
            ),
        ],
        &[
            (
                "a.rs",
                indoc! {"
                    fn keep() {}
                    fn tail() {}
                "},
            ),
            (
                "b.rs",
                &formatdoc! {"
                fn b() {{}}
                {FUNCTION}"},
            ),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(view.moves(), is_empty());
    for unit in view.unit_ids() {
        assert_that!(view.copies_into(unit), is_empty());
    }
    Ok(())
}

/// Six lines of code of `name`, distinct from every other name's.
fn six_lines(name: &str) -> String {
    (0..6).fold(String::new(), |mut text, index| {
        // Writing to a `String` cannot fail.
        writeln!(
            text,
            "let {name}_{index} = compute_{name}({index}, &inputs, &mut state);"
        )
        .ok();
        text
    })
}

/// Two adjacent blocks leave one file for two others, while a third takes the end of the first
/// and the start of the second, and a file the change leaves alone holds the first block too:
/// the first block has no line of its own, so it is no move; the second has two lines no other
/// place holds, so it folds; the straddling destination pairs no line of its own and stays
/// added code to review.
#[test]
fn only_the_block_with_lines_of_its_own_folds() -> eyre::Result<()> {
    let (first, second) = (six_lines("first"), six_lines("second"));
    let first_lines: Vec<&str> = first.split_inclusive('\n').collect();
    let second_lines: Vec<&str> = second.split_inclusive('\n').collect();
    let straddling = [&first_lines[4..], &second_lines[..4]].concat().concat();
    let (_repo, review) = setup(
        &[
            ("a.rs", &[first.as_str(), &second].concat()),
            ("kept.rs", &first),
            ("b.rs", "fn b() {}\n"),
            ("c.rs", "fn c() {}\n"),
            ("d.rs", "fn d() {}\n"),
        ],
        &[
            ("a.rs", "fn a() {}\n"),
            ("b.rs", &["fn b() {}\n", &first].concat()),
            ("c.rs", &["fn c() {}\n", &second].concat()),
            ("d.rs", &["fn d() {}\n", &straddling].concat()),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(
        endpoints(&view),
        elements_are![eq("Moved a.rs:7–12 → c.rs:2–7")]
    );
    for path in ["b.rs", "d.rs"] {
        for unit in view.units_of_file(path) {
            assert_that!(view.collapse(unit)?, none());
        }
    }
    Ok(())
}

/// `count` lines of code of `name`, distinct from every other name's.
fn numbered(name: &str, count: usize) -> String {
    (0..count).fold(String::new(), |mut text, index| {
        // Writing to a `String` cannot fail.
        writeln!(
            text,
            "let {name}_{index} = compute_{name}({index}, &inputs);"
        )
        .ok();
        text
    })
}

/// Commits `base` on `main` and `head` on `feature`, each a list of paths and contents as bytes,
/// an empty content deleting the file, and opens the review.
///
/// The commits are built in the index and never written to disk, so a path the host's file
/// system refuses, such as one that is not UTF-8 on macOS, can still be committed.
fn setup_bytes(
    base: &[(&Path, &[u8])],
    head: &[(&Path, &[u8])],
) -> eyre::Result<(TestRepo, review_core::Review)> {
    let repo = TestRepo::new()?;
    stage(&repo, base)?;
    repo.commit_staged("base")?;
    repo.git(&["branch", "feature"])?;
    repo.git(&["symbolic-ref", "HEAD", "refs/heads/feature"])?;
    stage(&repo, head)?;
    repo.commit_staged("change")?;
    let review = repo.review()?;
    refresh(&review)?;
    Ok((repo, review))
}

/// Stages each file's bytes in the index without touching the working tree, an empty content
/// removing the file.
fn stage(repo: &TestRepo, files: &[(&Path, &[u8])]) -> eyre::Result<()> {
    let git = || {
        let mut git = Command::new("git");
        git.arg("-C").arg(repo.path()).envs(GIT_ENV);
        git
    };
    for &(path, bytes) in files {
        let mut update = git();
        if bytes.is_empty() {
            update
                .args(["update-index", "--force-remove", "--"])
                .arg(path);
        } else {
            let mut hash = git()
                .args(["hash-object", "-w", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            hash.stdin
                .take()
                .ok_or_eyre("hash-object has no stdin")?
                .write_all(bytes)?;
            let output = hash.wait_with_output()?;
            assert!(output.status.success(), "git hash-object failed");
            let oid = String::from_utf8(output.stdout)?;
            update
                .args(["update-index", "--add", "--cacheinfo", "100644", oid.trim()])
                .arg(path);
        }
        assert!(
            update.status()?.success(),
            "git update-index failed for {}",
            path.display()
        );
    }
    Ok(())
}

/// A function whose body ends in `Ok(())`, a line many files hold, still folds when it moves:
/// its other lines are its own, and the common line rides with them.
#[test]
fn a_function_with_a_common_line_still_folds() -> eyre::Result<()> {
    let function = indoc! {"
        fn load_settings(path: &Path) -> Result<(), Error> {
            let text = std::fs::read_to_string(path)?;
            apply_settings(toml::from_str(&text)?);
            Ok(())
        }
    "};
    let elsewhere = indoc! {"
        fn other() -> Result<(), Error> {
            Ok(())
        }
    "};
    let (_repo, review) = setup(
        &[
            ("a.rs", &["fn keep() {}\n", function].concat()),
            ("b.rs", "fn b() {}\n"),
            ("other.rs", elsewhere),
        ],
        &[
            ("a.rs", "fn keep() {}\n"),
            ("b.rs", &["fn b() {}\n", function].concat()),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(
        endpoints(&view),
        elements_are![eq("Moved a.rs:2–6 → b.rs:2–6")]
    );
    Ok(())
}

/// A block removed from two files and added to one has two sources: no line of it is its own,
/// so it is no move, and the code shows removed twice and added once.
#[test]
fn a_block_from_two_places_is_no_move() -> eyre::Result<()> {
    let (_repo, review) = setup(
        &[
            ("a.rs", &["fn a() {}\n", FUNCTION].concat()),
            ("b.rs", &["fn b() {}\n", FUNCTION].concat()),
            ("c.rs", "fn c() {}\n"),
        ],
        &[
            ("a.rs", "fn a() {}\n"),
            ("b.rs", "fn b() {}\n"),
            ("c.rs", &["fn c() {}\n", FUNCTION].concat()),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(endpoints(&view), is_empty());
    Ok(())
}

/// Moves `FUNCTION` between two files while a file at `path`, which the change leaves alone,
/// holds `survivor`, and returns the moves.
fn moves_beside(path: &Path, survivor: &[u8]) -> eyre::Result<Vec<String>> {
    let moved = [b"fn keep() {}\n".as_slice(), FUNCTION.as_bytes()].concat();
    let arrived = [b"fn b() {}\n".as_slice(), FUNCTION.as_bytes()].concat();
    let (_repo, review) = setup_bytes(
        &[
            (Path::new("a.rs"), &moved),
            (Path::new("b.rs"), b"fn b() {}\n"),
            (path, survivor),
        ],
        &[
            (Path::new("a.rs"), b"fn keep() {}\n"),
            (Path::new("b.rs"), &arrived),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    Ok(endpoints(&view))
}

/// A block a file the change leaves alone also holds, however it holds it, has a second source,
/// so moving it is no move: indented there, or there followed by a line that is not UTF-8.
#[test]
fn a_block_that_survives_in_any_form_is_no_move() -> eyre::Result<()> {
    let indented = indent(FUNCTION, "    ");
    let with_latin1 = [FUNCTION.as_bytes(), b"na\xefve\n"].concat();
    for (path, survivor) in [("kept.rs", indented.as_bytes()), ("kept.txt", &with_latin1)] {
        assert_that!(
            moves_beside(Path::new(path), survivor)?,
            is_empty(),
            "{path}"
        );
    }
    Ok(())
}

#[test]
fn witnesses_count_only_within_the_text_blob_domain() -> eyre::Result<()> {
    let path = Path::new("kept.dat");
    let outside_size_cap = [
        vec![b'x'; usize::try_from(MAX_TEXT_BLOB_BYTES)?].as_slice(),
        b"\n",
        FUNCTION.as_bytes(),
    ]
    .concat();
    assert_that!(moves_beside(path, &outside_size_cap)?, len(eq(1)));

    let mut with_nul = [vec![b'x'; 8_000].as_slice(), b"\0\n", FUNCTION.as_bytes()].concat();
    assert_that!(moves_beside(path, &with_nul)?, is_empty());
    with_nul.swap(7_999, 8_000);
    assert_that!(moves_beside(path, &with_nul)?, len(eq(1)));
    Ok(())
}

/// A block a file whose path is not UTF-8 also holds has a second source too, though no copy
/// note could name that file.
#[cfg(unix)]
#[test]
fn a_block_a_file_with_a_path_not_utf8_holds_is_no_move() -> eyre::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = Path::new(std::ffi::OsStr::from_bytes(b"kept\xff.rs"));
    assert_that!(moves_beside(path, FUNCTION.as_bytes())?, is_empty());
    Ok(())
}

/// Added code is a copy of a block that one file of the base holds, whatever that file is called;
/// a second file with the block leaves its origin open.
#[cfg(unix)]
#[test]
fn a_copy_origin_must_be_unique_among_all_paths() -> eyre::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;

    let kept = Path::new(std::ffi::OsStr::from_bytes(b"kept\xff.rs"));
    let second = (Path::new("named.rs"), FUNCTION.as_bytes());
    for (second, origins) in [(None, vec![r"kept\xff.rs"]), (Some(second), vec![])] {
        let base: Vec<_> = [(kept, FUNCTION.as_bytes())]
            .into_iter()
            .chain(second)
            .collect();
        let (_repo, review) = setup_bytes(&base, &[(Path::new("added.rs"), FUNCTION.as_bytes())])?;
        let history = review.history()?;
        let view = history.current_view()?;
        let [unit] = view.unit_ids()[..] else {
            eyre::bail!("one added unit: {:?}", view.unit_ids());
        };
        let copies = view.copies_into(unit);
        let found: Vec<&str> = copies
            .iter()
            .map(|copy| copy.origin.path.as_str())
            .collect();
        assert_that!(found, eq(&origins));
    }
    Ok(())
}

/// A block a file holds after the change, as text where it was binary before, has a second
/// destination, so moving it is no move.
#[test]
fn a_block_a_binary_file_turns_into_is_no_move() -> eyre::Result<()> {
    let (_repo, review) = setup(
        &[
            ("a.rs", &["fn keep() {}\n", FUNCTION].concat()),
            ("b.rs", "fn b() {}\n"),
            ("c.dat", "binary\0content"),
        ],
        &[
            ("a.rs", "fn keep() {}\n"),
            ("b.rs", &["fn b() {}\n", FUNCTION].concat()),
            ("c.dat", FUNCTION),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(endpoints(&view), is_empty());
    Ok(())
}

/// A block whose last run gives up its first line and adds only a line of punctuation, while a
/// file the change leaves alone holds the block without it: its lines are not its own, so it
/// is no move.
#[test]
fn a_block_with_a_punctuation_tail_that_survives_is_no_move() -> eyre::Result<()> {
    let block = numbered("held", 4);
    let last = block.lines().last().unwrap_or_default();
    let (_repo, review) = setup(
        &[
            ("a.rs", &[block.as_str(), ";\n"].concat()),
            ("b.rs", "fn b() {}\n"),
            ("kept.rs", &block),
        ],
        &[
            ("a.rs", "fn a() {}\n"),
            ("b.rs", &["fn b() {}\n", &block, last, "\n;\n"].concat()),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(endpoints(&view), is_empty());
    Ok(())
}

/// Astra's first fixture: a block moves with an entry `X` that arrives twice, while a
/// parenthesized statement `P` from its middle moves on its own. `P` has a line of its own and
/// folds; the block's two parts around it move apart, the first with `X` as a move with edits,
/// which marks nothing, and the second copy of `X` shows as added.
#[test]
fn a_block_with_a_twice_arrived_entry_and_a_statement_moved_alone() -> eyre::Result<()> {
    let (head, entry, tail) = (numbered("a", 6), numbered("x", 1), numbered("z", 9));
    let statement = indoc! {"
        (
        let parenthesized = compute(first, second, third, fourth, fifth, sixth, &mut state);
        )
    "};
    let (dropped, first, second) = (numbered("u", 1), numbered("q", 1), numbered("r", 1));
    let (_repo, review) = setup(
        &[
            (
                "a.rs",
                &[head.as_str(), &dropped, &entry, statement, &tail].concat(),
            ),
            ("b.rs", "fn b() {}\n"),
            ("c.rs", "fn c() {}\n"),
        ],
        &[
            ("a.rs", "fn a() {}\n"),
            (
                "b.rs",
                &["fn b() {}\n", &head, &entry, &first, &entry, &second, &tail].concat(),
            ),
            ("c.rs", &["fn c() {}\n", statement].concat()),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(
        endpoints(&view),
        elements_are![
            eq("MovedWithEdits a.rs:1–8 → b.rs:2–8"),
            eq("Moved a.rs:9–11 → c.rs:2–4"),
            eq("Moved a.rs:12–20 → b.rs:12–20")
        ]
    );
    Ok(())
}

/// Astra's second fixture: an entry `X` that arrives twice in a block moved whole: one move with
/// edits, which acknowledging cannot mark, and both copies of `X` stay code to review.
#[test]
fn a_block_with_a_duplicated_entry_marks_nothing() -> eyre::Result<()> {
    let (abc, x, def) = (numbered("abc", 3), numbered("x", 1), numbered("def", 3));
    let (_repo, review) = setup(
        &[
            ("a.rs", &[abc.as_str(), &x, &def].concat()),
            ("b.rs", "fn b() {}\n"),
        ],
        &[
            ("a.rs", "fn a() {}\n"),
            ("b.rs", &["fn b() {}\n", &abc, &x, &x, &def].concat()),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    let moves = view.moves();
    assert_that!(moves, len(eq(1)));
    assert_that!(moves[0].kind, eq(MoveKind::MovedWithEdits));
    assert!(matches!(
        view.units_covered_by_move(moves[0].id),
        Err(review_core::Error::MoveHasEdits(_))
    ));
    for unit in view.unit_ids() {
        assert_that!(view.collapse(unit)?, none());
    }
    Ok(())
}

/// Astra's third fixture: two blocks that meet at a shared line `X` arrive as one. The left
/// block's lines are its own, so it folds with `X` riding along; the right block loses `X` to it
/// and shows in full.
#[test]
fn two_blocks_meeting_at_a_shared_line_fold_one() -> eyre::Result<()> {
    let (left, x, right) = (numbered("left", 5), numbered("x", 1), numbered("right", 3));
    let (_repo, review) = setup(
        &[
            ("left.rs", &["fn l() {}\n", &left, &x].concat()),
            ("right.rs", &["fn r() {}\n", &x, &right].concat()),
            ("out.rs", "fn o() {}\n"),
        ],
        &[
            ("left.rs", "fn l() {}\n"),
            ("right.rs", "fn r() {}\n"),
            ("out.rs", &["fn o() {}\n", &left, &x, &right].concat()),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(
        endpoints(&view),
        elements_are![eq("Moved left.rs:2–7 → out.rs:2–7")]
    );
    for unit in view.units_of_file("right.rs") {
        assert_that!(view.collapse(unit)?, none());
    }
    Ok(())
}

/// Astra's fourth fixture: a block whose first line is its own moves to one file, and the rest of
/// it is also added to eight others: the block folds, and the eight additions show with notes of
/// where the base held them.
#[test]
fn a_block_with_a_line_of_its_own_folds_beside_copies_of_the_rest() -> eyre::Result<()> {
    let (u, abc) = (numbered("u", 1), numbered("abc", 3));
    let others: Vec<String> = (0..8).map(|index| format!("other{index}.rs")).collect();
    let mut base = vec![
        ("old.rs".to_owned(), [u.as_str(), &abc].concat()),
        ("first.rs".to_owned(), "fn first() {}\n".to_owned()),
    ];
    let mut head = vec![
        ("old.rs".to_owned(), "fn old() {}\n".to_owned()),
        (
            "first.rs".to_owned(),
            ["fn first() {}\n", &u, &abc].concat(),
        ),
    ];
    for path in &others {
        base.push((path.clone(), "fn other() {}\n".to_owned()));
        head.push((path.clone(), ["fn other() {}\n", &abc].concat()));
    }
    let borrow = |files: &[(String, String)]| -> Vec<(String, String)> { files.to_vec() };
    let (base, head) = (borrow(&base), borrow(&head));
    let base: Vec<(&str, &str)> = base.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    let head: Vec<(&str, &str)> = head.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    let (_repo, review) = setup(&base, &head)?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(
        endpoints(&view),
        elements_are![eq("Moved old.rs:1–4 → first.rs:2–5")]
    );
    for path in &others {
        for unit in view.units_of_file(path) {
            assert_that!(view.collapse(unit)?, none());
            assert_that!(view.copies_into(unit), len(eq(1)));
        }
    }
    Ok(())
}

/// Two blocks leave one hunk with a blank line between them, each arriving with that blank line
/// at its edge, while a file the change leaves alone holds the second block without it: the
/// second block's lines are not its own, so it is no move however its edges fall, and the first
/// still moves.
#[test]
fn a_block_that_survives_without_its_blank_edge_is_no_move() -> eyre::Result<()> {
    let (first, second) = (six_lines("first"), six_lines("second"));
    let (_repo, review) = setup(
        &[
            ("a.rs", &[first.as_str(), "\n", &second].concat()),
            ("kept.rs", &second),
            ("b.rs", "fn b() {}\n"),
            ("c.rs", "fn c() {}\n"),
        ],
        &[
            ("a.rs", "fn a() {}\n"),
            ("b.rs", &["fn b() {}\n", &first, "\n"].concat()),
            ("c.rs", &["fn c() {}\n", "\n", &second].concat()),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(
        endpoints(&view),
        elements_are![eq("Moved a.rs:1–7 → b.rs:2–8")]
    );
    Ok(())
}

/// The whole base tree is the evidence, however much of it there is: a copy of a moved block in
/// a file the change leaves alone, listed after 35 MiB of other text, still shows that the
/// block may be a copy of that file's code, so no move shows.
#[test]
fn a_copy_behind_much_unchanged_text_is_still_evidence() -> eyre::Result<()> {
    let line = format!("{}\n", "unchanged text ".repeat(60));
    let filler = line.repeat((7 << 20) / line.len());
    let mut base: Vec<(String, String)> = (0..5)
        .map(|index| (format!("a/filler{index}.txt"), filler.clone()))
        .collect();
    base.extend([
        (
            "m.rs".to_owned(),
            ["fn keep() {}\n", FUNCTION, "fn tail() {}\n"].concat(),
        ),
        ("n.rs".to_owned(), "fn n() {}\n".to_owned()),
        ("z/kept.rs".to_owned(), FUNCTION.to_owned()),
    ]);
    let base: Vec<(&str, &str)> = base
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let (_repo, review) = setup(
        &base,
        &[
            ("m.rs", &["fn keep() {}\n", "fn tail() {}\n"].concat()),
            ("n.rs", &["fn n() {}\n", FUNCTION].concat()),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(endpoints(&view), is_empty());
    Ok(())
}

/// A block of text whose line endings turn from CRLF to LF where it stands is no copy of
/// itself: copies compare lines byte for byte, line endings included.
#[test]
fn code_whose_line_endings_change_in_place_is_no_copy() -> eyre::Result<()> {
    let lines = [
        "The first line of the note names the reader and the date it was written.",
        "The second line says what changed in the release and why it matters now.",
        "The third line thanks everyone who reported the problem and tested the fix.",
    ];
    let (_repo, review) = setup(
        &[("notes.txt", &format!("{}\r\n", lines.join("\r\n")))],
        &[("notes.txt", &format!("{}\n", lines.join("\n")))],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    for unit in view.unit_ids() {
        assert_that!(view.copies_into(unit), is_empty());
    }
    Ok(())
}

/// A block that a file replaced by binary content also held has two sources in the base, so
/// no line of it is its own and moving it between two other files is no move.
#[test]
fn a_block_a_file_replaced_by_binary_also_held_is_no_move() -> eyre::Result<()> {
    let (_repo, review) = setup(
        &[
            (
                "a.rs",
                &["fn keep() {}\n", FUNCTION, "fn tail() {}\n"].concat(),
            ),
            ("b.rs", "fn b() {}\n"),
            ("c.txt", FUNCTION),
        ],
        &[
            ("a.rs", &["fn keep() {}\n", "fn tail() {}\n"].concat()),
            ("b.rs", &["fn b() {}\n", FUNCTION].concat()),
            ("c.txt", "binary\0content"),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(endpoints(&view), is_empty());
    Ok(())
}

/// Code added as a copy of a file the change leaves alone notes where it was copied from, and
/// stays code to review: the note carries no review state.
#[test]
fn a_copy_from_an_unchanged_file_is_noted() -> eyre::Result<()> {
    let (_repo, review) = setup(
        &[
            ("b.rs", "fn b() {}\n"),
            (
                "c.rs",
                &formatdoc! {"
                    fn c() {{}}
                    {FUNCTION}fn tail() {{}}
                "},
            ),
        ],
        &[(
            "b.rs",
            &formatdoc! {"
                fn b() {{}}
                {FUNCTION}"},
        )],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(view.moves(), is_empty());
    let [unit] = view.unit_ids()[..] else {
        eyre::bail!("one unit: {:?}", view.unit_ids());
    };
    let copies = view.copies_into(unit);
    assert_that!(copies, len(eq(1)));
    assert_that!(
        (
            copies[0].location.path.as_str(),
            copies[0].location.line,
            copies[0].location.end_line,
            copies[0].origin.path.as_str(),
            copies[0].origin.line,
            copies[0].origin.end_line
        ),
        eq(("b.rs", 2, 8, "c.rs", 2, 8))
    );
    assert_that!(view.collapse(unit)?, none());
    assert_that!(view.state(unit)?, eq(UnitState::New));
    Ok(())
}

/// A move ID of the form earlier versions printed, `m1-0000`, numbered moves in order, so after
/// the analysis is computed again it may name another move: it no longer parses, and an ID whose
/// evidence no move has acknowledges nothing.
#[test]
fn an_old_move_ordinal_is_refused_after_the_cache_is_rebuilt() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write(
        "a.rs",
        &formatdoc! {"
            fn keep() {{}}
            {FUNCTION}fn tail() {{}}
        "},
    )?;
    repo.write("b.rs", "fn other() {}\n")?;
    let base = repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(
        "a.rs",
        indoc! {"
            fn keep() {}
            fn tail() {}
        "},
    )?;
    repo.write(
        "b.rs",
        &formatdoc! {"
            fn other() {{}}
            {FUNCTION}"},
    )?;
    let head = repo.commit("change")?;
    let review = repo.review()?;
    refresh(&review)?;
    // The cache as format 17 wrote it, whose moves had no evidence.
    let path = review.dir().analysis(
        &review_core::ObjectId::parse(&base)?,
        &review_core::ObjectId::parse(&head)?,
    );
    let mut cached: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    cached["format"] = 17.into();
    for found in cached["moves"]
        .as_array_mut()
        .ok_or_else(|| eyre::eyre!("no moves"))?
    {
        found
            .as_object_mut()
            .ok_or_else(|| eyre::eyre!("a move is an object"))?
            .remove("evidence");
    }
    std::fs::write(&path, serde_json::to_vec(&cached)?)?;

    let review = repo.review()?;
    let history = review.history()?;
    let view = history.current_view()?;
    let rewritten: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_that!(
        rewritten["format"],
        eq(&serde_json::json!(review_core::analysis::ANALYSIS_FORMAT))
    );
    let moves = view.moves();
    assert_that!(moves, len(eq(1)));
    assert!(moves[0].id.to_string().starts_with("m1."));
    assert!(matches!(
        "m1-0000".parse::<MoveId>(),
        Err(review_core::ParseIdError::LegacyMove(_))
    ));
    let elsewhere: MoveId = "m1.000000000000".parse()?;
    assert!(matches!(
        review.acknowledge_move(&view, elsewhere),
        Err(review_core::Error::UnknownMove(_))
    ));
    let history = review.history()?;
    for unit in summaries(&history, view.number())? {
        assert_that!(unit.state, eq(UnitState::New));
    }
    Ok(())
}

/// A file of five thousand lines moved whole into another is one plain move, found in time:
/// each run is walked once, however many of its lines are anchors.
#[test]
fn a_large_file_moved_whole_is_one_move() -> eyre::Result<()> {
    let body = (0..5_000)
        .map(|index| format!("const VALUE_{index}: u64 = {index} * 7919;\n"))
        .collect::<Vec<_>>()
        .concat();
    let (_repo, review) = setup(
        &[
            (
                "a.rs",
                &formatdoc! {"
                fn keep() {{}}
                {body}"},
            ),
            ("b.rs", "fn b() {}\n"),
        ],
        &[
            ("a.rs", "fn keep() {}\n"),
            (
                "b.rs",
                &formatdoc! {"
                fn b() {{}}
                {body}"},
            ),
        ],
    )?;
    let history = review.history()?;
    let view = history.current_view()?;
    assert_that!(
        endpoints(&view),
        elements_are![eq("Moved a.rs:2–5001 → b.rs:2–5001")]
    );
    Ok(())
}
