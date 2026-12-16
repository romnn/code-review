//! Carrying review state across revisions.

use color_eyre::eyre;
use googletest::prelude::*;
use indoc::{formatdoc, indoc};
use review_core::analysis::Proof;
use review_core::{
    DiffLineKind, LineEnding, MarkVerdict, NoteAttachment, Reopened, Repo, Review, ReviewPolicy,
    ReviewTarget, ReviewedBaseline, RevisionNumber, SinceReviewed, Standing, UnitState, Verdict,
};

use crate::common::{TestRepo, find, indent, mark_all, refresh, rust_functions, summaries};

fn is_reviewed(state: UnitState) -> bool {
    state.is_reviewed()
}

/// Marks everything, amends one chunk, rebases onto a newer base that changed another file and
/// force-updates the head: only the amended chunk is unreviewed, and it is changed since reviewed.
#[test]
fn force_push_carry_over() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(10);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let edit = |text: &str, fifth: &str| {
        text.replace("let value = 1;", "let value = 100;")
            .replace("let value = 5;", fifth)
            .replace("let value = 8;", "let value = 800;")
    };
    repo.write("src/lib.rs", &edit(&base, "let value = 500;"))?;
    repo.commit("feature")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    // The target branch moves on in another file, and the head is rebased onto it with one
    // chunk amended.
    repo.switch("main")?;
    repo.write("README.md", "unrelated\n")?;
    repo.commit("newer base")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/lib.rs", &edit(&base, "let value = 555;"))?;
    repo.commit("rebased and amended")?;
    let second = refresh(&review)?;
    assert_that!(second.get(), eq(2));

    let history = review.history()?;
    let units = summaries(&history, second)?;
    assert_that!(units.len(), eq(3));
    assert!(is_reviewed(find(&units, "100")?.state));
    assert!(is_reviewed(find(&units, "800")?.state));
    let amended = find(&units, "555")?;
    let first_units = summaries(&history, first)?;
    let reviewed = find(&first_units, "500")?.id;
    assert_that!(
        amended.state,
        eq(UnitState::ChangedSinceReviewed {
            verdict: Verdict::Seen,
            reviewed,
            reformatted: Proof::Unproven,
        })
    );
    let status = history.view(second)?.status();
    assert_that!(status.total.unreviewed(), eq(1));
    assert_that!(status.total.changed, eq(1));
    Ok(())
}

/// An unrelated edit above a reviewed chunk does not reopen it.
#[test]
fn line_shift_keeps_review() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(10);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let edited = base.replace("let value = 7;", "let value = 70;");
    repo.write("src/lib.rs", &edited)?;
    repo.commit("edit f7")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    repo.write(
        "src/lib.rs",
        &formatdoc!(
            "
                // header
                // more
                {}",
            edited.replace("let value = 0;", "let value = 1000;")
        ),
    )?;
    repo.commit("edit above")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, second)?;
    assert!(is_reviewed(find(&units, "let value = 70;")?.state));
    assert_that!(find(&units, "1000")?.state, eq(UnitState::New));
    assert_that!(find(&units, "// header")?.state, eq(UnitState::New));
    Ok(())
}

fn logging_functions(count: usize) -> String {
    (0..count)
        .map(|index| {
            formatdoc!(
                r#"
                    fn f{index}() -> u32 {{
                        log("enter");
                        let value = {index};
                        value
                    }}

                "#
            )
        })
        .collect::<Vec<_>>()
        .concat()
}

/// An identical edit added earlier in the file is new, and the reviewed one stays reviewed.
#[test]
fn duplicate_edit_is_new() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = logging_functions(10);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let in_f7 = base.replace(
        indoc! {"
            \x20   log(\"enter\");
                let value = 7;"},
        indoc! {"
            \x20   trace(\"enter\");
                let value = 7;"},
    );
    repo.write("src/lib.rs", &in_f7)?;
    repo.commit("edit f7")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    let also_f2 = in_f7.replace(
        indoc! {"
            \x20   log(\"enter\");
                let value = 2;"},
        indoc! {"
            \x20   trace(\"enter\");
                let value = 2;"},
    );
    repo.write("src/lib.rs", &also_f2)?;
    repo.commit("same edit in f2")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let view = history.view(second)?;
    let units = summaries(&history, second)?;
    assert_that!(units.len(), eq(2));
    // Units are in position order: the copy in f2 comes first.
    let [copy, original] = units.as_slice() else {
        return Err(eyre::eyre!("expected two units"));
    };
    assert_that!(
        view.location(copy.id)?.line,
        lt(view.location(original.id)?.line)
    );
    assert_that!(copy.state, eq(UnitState::New));
    assert!(is_reviewed(original.state));
    Ok(())
}

/// Reviewed at revision 1, unreviewed changes at 2, more at 3: revision 3 shows the interdiff
/// against revision 1, and, since the base stayed, only what changed on top of the reviewed
/// change: the reviewed line against the current one, where each is in its head.
#[test]
fn skipped_revision_interdiff() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(6);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let with = |fourth: &str| {
        base.replace("let value = 1;", "let value = 100;")
            .replace("let value = 4;", fourth)
    };
    repo.write("src/lib.rs", &with("let value = 400;"))?;
    repo.commit("one")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;
    repo.write("src/lib.rs", &with("let value = 401;"))?;
    repo.commit("two")?;
    refresh(&review)?;
    repo.write("src/lib.rs", &with("let value = 402;"))?;
    repo.commit("three")?;
    let third = refresh(&review)?;
    assert_that!(third.get(), eq(3));

    let history = review.history()?;
    let units = summaries(&history, third)?;
    assert!(is_reviewed(find(&units, "100")?.state));
    let changed = find(&units, "402")?;
    let UnitState::ChangedSinceReviewed { reviewed, .. } = changed.state else {
        return Err(eyre::eyre!(
            "expected changed since reviewed, got {:?}",
            changed.state
        ));
    };
    assert_that!(reviewed.revision(), eq(first));
    let interdiff = history
        .view(third)?
        .interdiff(changed.id)?
        .ok_or_else(|| eyre::eyre!("no interdiff"))?;
    assert!(!interdiff.base.changed);
    assert!(interdiff.head.changed);
    let lines: Vec<(DiffLineKind, &str)> = interdiff
        .head
        .lines
        .iter()
        .map(|line| (line.kind, line.text.as_str()))
        .collect();
    assert_that!(
        lines,
        unordered_elements_are![
            eq(&(DiffLineKind::Old, "    let value = 400;")),
            eq(&(DiffLineKind::New, "    let value = 402;"))
        ]
    );

    let view = history.view(third)?;
    let Some(SinceReviewed::Delta(delta)) = view.since_reviewed(changed.id)? else {
        return Err(eyre::eyre!("expected a delta"));
    };
    assert_that!(delta.reviewed, eq(reviewed));
    let ReviewedBaseline::Head(reviewed_head) = delta.baseline else {
        return Err(eyre::eyre!(
            "expected the reviewed lines to be in a head file"
        ));
    };
    assert_that!(reviewed_head.entry.path, eq("src/lib.rs"));
    let runs = delta.runs();
    let [run] = runs.as_slice() else {
        return Err(eyre::eyre!("expected one run, got {runs:?}"));
    };
    assert_that!(run.removed, eq("    let value = 400;\n"));
    assert_that!(run.added, eq("    let value = 402;\n"));
    let line = view.location(changed.id)?.line - 1;
    assert_that!(run.new.start, eq(line));
    assert_that!(reviewed_head.start + run.old.start, eq(line));
    Ok(())
}

/// The head stays while the target branch changes the removed side of a reviewed chunk: the
/// chunk is changed since reviewed, and the interdiff shows the removed side.
#[test]
fn base_only_change_reopens() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(4);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(
        "src/lib.rs",
        &base.replace("let value = 2;", "let value = 222;"),
    )?;
    repo.commit("feature")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.switch("main")?;
    let newer_base = base.replace("let value = 2;", "let value = 20;");
    repo.write("src/lib.rs", &newer_base)?;
    repo.commit("target changes the line")?;
    repo.branch_at("feature", "main")?;
    repo.write(
        "src/lib.rs",
        &base.replace("let value = 2;", "let value = 222;"),
    )?;
    repo.commit("rebased, same head content")?;
    let second = refresh(&review)?;

    let history = review.history()?;
    let units = summaries(&history, second)?;
    let unit = find(&units, "222")?;
    assert!(matches!(
        unit.state,
        UnitState::ChangedSinceReviewed {
            verdict: Verdict::Accepted,
            ..
        }
    ));
    let interdiff = history
        .view(second)?
        .interdiff(unit.id)?
        .ok_or_else(|| eyre::eyre!("no interdiff"))?;
    assert!(interdiff.base.changed);
    assert!(!interdiff.head.changed);
    assert!(
        interdiff
            .base
            .lines
            .iter()
            .any(|line| line.kind == DiffLineKind::Old && line.text.contains("value = 2;"))
    );
    assert!(
        interdiff
            .base
            .lines
            .iter()
            .any(|line| line.kind == DiffLineKind::New && line.text.contains("value = 20;"))
    );
    // A change against another base shows whole: no head-to-head delta could show that it now
    // replaces the target's `20`.
    assert_that!(
        history.view(second)?.since_reviewed(unit.id)?,
        some(eq(SinceReviewed::Whole(Reopened::TargetMoved)))
    );
    Ok(())
}

/// Deletion-only chunks carry over, and reopen when the deletion changes.
#[test]
fn deletion_only_chunks_carry_and_reopen() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(8);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let deleted = base.replace(
        indoc! {"
            \x20   let value = 3;
                value
        "},
        "",
    );
    repo.write("src/lib.rs", &deleted)?;
    repo.commit("delete two lines")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    repo.write(
        "src/lib.rs",
        &deleted.replace("let value = 6;", "let value = 60;"),
    )?;
    repo.commit("unrelated edit")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, second)?;
    assert!(is_reviewed(find(&units, "let value = 3;")?.state));

    let changed_deletion = base
        .replace("    let value = 3;\n", "")
        .replace("let value = 6;", "let value = 60;");
    repo.write("src/lib.rs", &changed_deletion)?;
    repo.commit("delete one line only")?;
    let third = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, third)?;
    let deletion = find(&units, "let value = 3;")?;
    assert!(
        matches!(deletion.state, UnitState::ChangedSinceReviewed { .. }),
        "{:?}",
        deletion.state
    );
    Ok(())
}

/// Two identical files with identical edits, renamed in a rebase, reopen.
#[test]
fn ambiguous_renames_reopen() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(3);
    repo.write("x.rs", &base)?;
    repo.write("y.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let edited = base.replace("let value = 1;", "let value = 100;");
    repo.write("x.rs", &edited)?;
    repo.write("y.rs", &edited)?;
    repo.commit("edit both")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    repo.switch("main")?;
    repo.git(&["mv", "x.rs", "x2.rs"])?;
    repo.git(&["mv", "y.rs", "y2.rs"])?;
    repo.commit("rename both")?;
    repo.branch_at("feature", "main")?;
    repo.write("x2.rs", &edited)?;
    repo.write("y2.rs", &edited)?;
    repo.commit("rebased")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, second)?;
    assert_that!(units.len(), eq(2));
    assert!(
        units.iter().all(|unit| !is_reviewed(unit.state)),
        "{units:#?}"
    );
    Ok(())
}

/// One file renamed by the target branch reopens its reviewed chunks even when the rename is
/// unambiguous, and the interdiff says the code around them changed in the base.
#[test]
fn base_rename_reopens() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(3);
    repo.write("x.rs", &base)?;
    repo.write("y.rs", &rust_functions(5))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let edited = base.replace("let value = 1;", "let value = 100;");
    repo.write("x.rs", &edited)?;
    repo.commit("edit")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    repo.switch("main")?;
    repo.git(&["mv", "x.rs", "x2.rs"])?;
    repo.commit("rename")?;
    repo.branch_at("feature", "main")?;
    repo.write("x2.rs", &edited)?;
    repo.commit("rebased")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, second)?;
    assert_that!(units.len(), eq(1));
    assert!(
        matches!(units[0].state, UnitState::ChangedSinceReviewed { .. }),
        "{units:#?}"
    );
    // Both sides of the change are as reviewed; only the base file around it moved.
    let interdiff = history
        .view(second)?
        .interdiff(units[0].id)?
        .ok_or_else(|| eyre::eyre!("no interdiff"))?;
    assert!(!interdiff.base.changed);
    assert!(!interdiff.head.changed);
    assert!(interdiff.base_file_changed);
    Ok(())
}

/// An edit repeated in a file whose context does not distinguish it reopens.
#[test]
fn indistinguishable_repeated_edit_reopens() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let (base, edited) = repeated_edits();
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/lib.rs", &edited)?;
    repo.commit("repeat an edit")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    repo.write(
        "src/lib.rs",
        &edited.replace("fn tail() {}", "fn tail() { x(); }"),
    )?;
    repo.commit("unrelated")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, second)?;
    let repeated: Vec<_> = units
        .iter()
        .filter(|unit| unit.added.contains("c(1);"))
        .collect();
    assert_that!(repeated.len(), eq(2));
    assert!(
        repeated.iter().all(|unit| !is_reviewed(unit.state)),
        "{repeated:#?}"
    );
    Ok(())
}

/// Four copies of one block with the same edit in the first and the third, which no context
/// tells apart, and the unedited text.
fn repeated_edits() -> (String, String) {
    let block = indoc! {"
        fn same() {
            a();
            b();
            c();
            d();
            e();
        }
    "};
    let base = format!("{}fn tail() {{}}\n", block.repeat(4));
    let edited_block = block.replace("c();", "c(1);");
    let edited = format!("{edited_block}{block}{edited_block}{block}fn tail() {{}}\n");
    (base, edited)
}

/// A rebase keeps the mark when the base changed elsewhere in the file and the edit is anchored.
#[test]
fn changed_base_line_far_above_keeps_review() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(10);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let edit = |text: &str| text.replace("let value = 7;", "let value = 70;");
    repo.write("src/lib.rs", &edit(&base))?;
    repo.commit("edit f7")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    // The changed base line is in f1, some 25 lines above the edit in f7.
    repo.switch("main")?;
    let newer_base = base.replace("let value = 1;", "let value = 10;");
    repo.write("src/lib.rs", &newer_base)?;
    repo.commit("target changes f1")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/lib.rs", &edit(&newer_base))?;
    repo.commit("rebased")?;
    let second = refresh(&review)?;

    let units = summaries(&review.history()?, second)?;
    assert_that!(units.len(), eq(1));
    assert!(is_reviewed(find(&units, "let value = 70;")?.state));
    Ok(())
}

/// Upstream moves the unique comments around an approved edit to an identical function below
/// it, and the rebased edit follows them. The diff follows the comments, but they identify no
/// place, since they moved: the edit in the other function stays open, its match shown as
/// uncertain although the target branch moved too.
#[test]
fn an_edit_that_followed_moved_comments_stays_open() -> eyre::Result<()> {
    let body = |call: &str| {
        formatdoc! {"
                a();
                b();
                c();
                {call}
                d();
                e();
                h();
        "}
    };
    let fenced = |call: &str| {
        let body = body(call);
        formatdoc! {"
                // begin setup
            {body}    // end setup
        "}
    };
    let file = |f: &str, g: &str| {
        formatdoc! {"
            fn f() {{
            {f}}}
            fn g() {{
            {g}}}
        "}
    };
    let repo = TestRepo::new()?;
    repo.write("src/lib.rs", &file(&fenced("old();"), &body("old();")))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/lib.rs", &file(&fenced("new();"), &body("old();")))?;
    repo.commit("edit the call in f")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.switch("main")?;
    repo.write("src/lib.rs", &file(&body("old();"), &fenced("old();")))?;
    repo.commit("upstream moves the comments to g")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/lib.rs", &file(&body("old();"), &fenced("new();")))?;
    repo.commit("rebased: the edit is in g now")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, second)?;
    assert_that!(units.len(), eq(1));
    let unit = find(&units, "new();")?;
    assert!(
        matches!(unit.state, UnitState::ChangedSinceReviewed { .. }),
        "{units:#?}"
    );
    assert!(matches!(
        history.view(second)?.since_reviewed(unit.id)?,
        Some(SinceReviewed::Whole(Reopened::Uncertain))
    ));
    Ok(())
}

/// Upstream copies a function's commented body into a new function and leaves the original
/// without its comments, and a clean merge puts the branch's edit into the copy. The comments
/// are still unique and in order, but they travelled with the body, so the edit in the copy
/// stays open.
#[test]
fn an_edit_merged_into_an_upstream_copy_stays_open() -> eyre::Result<()> {
    let body = |call: &str| {
        formatdoc! {"
                a();
                b();
                c();
                {call}
                d();
                e();
                h();
        "}
    };
    let commented = |call: &str| {
        let body = body(call);
        formatdoc! {"
                // begin setup
            {body}    // end setup
        "}
    };
    let only_f = |f: &str| {
        formatdoc! {"
            fn f() {{
            {f}}}
        "}
    };
    let f_and_g = |f: &str, g: &str| {
        formatdoc! {"
            fn f() {{
            {f}}}
            fn g() {{
            {g}}}
        "}
    };
    let repo = TestRepo::new()?;
    repo.write("src/lib.rs", &only_f(&commented("old();")))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/lib.rs", &only_f(&commented("new();")))?;
    repo.commit("edit f")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.switch("main")?;
    repo.write(
        "src/lib.rs",
        &f_and_g(&body("old();"), &commented("old();")),
    )?;
    repo.commit("upstream copies the commented body into g")?;
    repo.branch_at("feature", "main")?;
    repo.write(
        "src/lib.rs",
        &f_and_g(&body("old();"), &commented("new();")),
    )?;
    repo.commit("the merge put the edit into g")?;
    let second = refresh(&review)?;
    let units = summaries(&review.history()?, second)?;
    assert_that!(units.len(), eq(1));
    assert!(!is_reviewed(find(&units, "new();")?.state), "{units:#?}");
    Ok(())
}

/// A branch and its new base prepend entries to the same changelog array.
#[test]
fn changelog_insertion_keeps_review_after_base_prepends_entries() -> eyre::Result<()> {
    let header = indoc! {r#"
        {
          "product": "desktop",
          "unreleased": [
    "#};
    let entry = |tag, name| {
        formatdoc! {r#"
            {{
              "tag": "{tag}",
              "title": {{
                "en": "{name}"
              }}
            }},
        "#}
    };
    let footer = indoc! {r#"
        {
          "tag": "fix",
          "title": {
            "en": "Original"
          }
        }
        ]
        }
    "#};
    let reviewed = entry("feature", "Reviewed entry");
    let upstream = entry("fix", "Upstream entry");
    let repo = TestRepo::new()?;
    let path = "changelog.json";
    repo.write(path, &format!("{header}{footer}"))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &format!("{header}{reviewed}{footer}"))?;
    repo.commit("PR prepends an entry")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.switch("main")?;
    repo.write(path, &format!("{header}{upstream}{footer}"))?;
    repo.commit("upstream prepends an entry")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &format!("{header}{reviewed}{upstream}{footer}"))?;
    repo.commit("rebased PR prepends the same entry")?;
    let second = refresh(&review)?;
    let units = summaries(&review.history()?, second)?;
    assert_that!(units.len(), eq(1));
    assert!(is_reviewed(find(&units, "Reviewed entry")?.state));
    Ok(())
}

/// A Markdown index the branch and its new base both append items to.
fn index(numbers: &[u32]) -> String {
    let header = indoc! {"
        # Records

        Each record has its own file.

    "};
    format!("{header}{}", items(numbers))
}

/// The index's list items linking these records.
fn items(numbers: &[u32]) -> String {
    numbers
        .iter()
        .map(|number| format!("- [ADR-{number:04}]({number:04}-a-decision.md)\n"))
        .collect::<Vec<_>>()
        .concat()
}

/// A rebase keeps the marks of whole list items the branch appended where its new base
/// appended its own, as for elements of a JSON array.
#[test]
fn markdown_items_keep_review_after_base_appends_items() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let path = "docs/README.md";
    repo.write(path, &index(&[1, 2]))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &index(&[1, 2, 5, 6]))?;
    repo.commit("PR appends two records")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.switch("main")?;
    repo.write(path, &index(&[1, 2, 3, 4]))?;
    repo.commit("upstream appends two records")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &index(&[1, 2, 3, 4, 5, 6]))?;
    repo.commit("rebased")?;
    let second = refresh(&review)?;
    let units = summaries(&review.history()?, second)?;
    assert_that!(units.len(), eq(1));
    assert!(is_reviewed(find(&units, "ADR-0005")?.state), "{units:#?}");
    Ok(())
}

/// Upstream renames the heading above the list while appending its own items, so the list now
/// stands under another heading: the branch's items reopen although the list still maps.
#[test]
fn markdown_items_under_a_renamed_heading_reopen() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let path = "docs/README.md";
    let renamed = |text: String| text.replace("# Records", "# Superseded records");
    repo.write(path, &index(&[1, 2]))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &index(&[1, 2, 5, 6]))?;
    repo.commit("PR appends two records")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.switch("main")?;
    repo.write(path, &renamed(index(&[1, 2, 3, 4])))?;
    repo.commit("upstream renames the heading and appends two records")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &renamed(index(&[1, 2, 3, 4, 5, 6])))?;
    repo.commit("rebased")?;
    let second = refresh(&review)?;
    let units = summaries(&review.history()?, second)?;
    assert!(!is_reviewed(find(&units, "ADR-0005")?.state), "{units:#?}");
    Ok(())
}

/// An item whose link names its target by a reference elsewhere reopens, since upstream may
/// have changed what the reference points to.
#[test]
fn markdown_items_with_reference_links_reopen() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let path = "docs/README.md";
    let referenced = "- [ADR-0005][latest]\n";
    repo.write(path, &index(&[1, 2]))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &format!("{}{referenced}", index(&[1, 2])))?;
    repo.commit("PR appends a referenced record")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.switch("main")?;
    repo.write(path, &index(&[1, 2, 3, 4]))?;
    repo.commit("upstream appends two records")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &format!("{}{referenced}", index(&[1, 2, 3, 4])))?;
    repo.commit("rebased")?;
    let second = refresh(&review)?;
    let units = summaries(&review.history()?, second)?;
    assert!(!is_reviewed(find(&units, "ADR-0005")?.state), "{units:#?}");
    Ok(())
}

/// A list under a Setext heading, which stands beside the list's section rather than
/// enclosing it: upstream renames the heading while appending items, so the branch's items
/// reopen.
#[test]
fn markdown_items_under_a_renamed_setext_heading_reopen() -> eyre::Result<()> {
    let document = |title: &str, numbers: &[u32]| {
        let items = items(numbers);
        formatdoc! {"
            # Records

            {title}
            ===========

            {items}"}
    };
    let repo = TestRepo::new()?;
    let path = "docs/README.md";
    repo.write(path, &document("Manual only", &[1, 2]))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &document("Manual only", &[1, 2, 5]))?;
    repo.commit("PR appends a record")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.switch("main")?;
    repo.write(path, &document("Unattended", &[1, 2, 3]))?;
    repo.commit("upstream renames the heading and appends a record")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &document("Unattended", &[1, 2, 3, 5]))?;
    repo.commit("rebased")?;
    let second = refresh(&review)?;
    let units = summaries(&review.history()?, second)?;
    assert!(!is_reviewed(find(&units, "ADR-0005")?.state), "{units:#?}");
    Ok(())
}

/// An item showing an image by reference reopens, since upstream may have retargeted the
/// reference.
#[test]
fn markdown_items_with_reference_images_reopen() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let path = "docs/README.md";
    let pictured = "- ADR-0005 ![diagram][current]\n";
    repo.write(path, &index(&[1, 2]))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &format!("{}{pictured}", index(&[1, 2])))?;
    repo.commit("PR appends a pictured record")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.switch("main")?;
    repo.write(path, &index(&[1, 2, 3, 4]))?;
    repo.commit("upstream appends two records")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &format!("{}{pictured}", index(&[1, 2, 3, 4])))?;
    repo.commit("rebased")?;
    let second = refresh(&review)?;
    let units = summaries(&review.history()?, second)?;
    assert!(!is_reviewed(find(&units, "ADR-0005")?.state), "{units:#?}");
    Ok(())
}

/// Items that upstream separated from the list by a heading belong to another list: their
/// marks do not carry.
#[test]
fn markdown_items_under_an_upstream_heading_reopen() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let path = "docs/README.md";
    repo.write(path, &index(&[1, 2]))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &index(&[1, 2, 5, 6]))?;
    repo.commit("PR appends two records")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    let superseded = indoc! {"

        ## Superseded

        - [ADR-0003](0003-a-decision.md)
    "};
    repo.switch("main")?;
    repo.write(path, &format!("{}{superseded}", index(&[1, 2])))?;
    repo.commit("upstream starts another list")?;
    repo.branch_at("feature", "main")?;
    let rebased = format!("{}{superseded}{}", index(&[1, 2]), items(&[5, 6]));
    repo.write(path, &rebased)?;
    repo.commit("rebased under the new heading")?;
    let second = refresh(&review)?;
    let units = summaries(&review.history()?, second)?;
    assert!(!is_reviewed(find(&units, "ADR-0005")?.state), "{units:#?}");
    Ok(())
}

/// A repeated block introduced upstream can make the position of an identical edit ambiguous.
#[test]
fn duplicated_base_context_reopens() -> eyre::Result<()> {
    let block = indoc! {"
        before one
        before two
        before three
        old value
        after one
        after two
        after three
    "};
    let edited = block.replace("old value", "new value");
    let repo = TestRepo::new()?;
    repo.write("blocks.txt", block)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("blocks.txt", &edited)?;
    repo.commit("edit one block")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.switch("main")?;
    repo.write("blocks.txt", &format!("{block}{block}"))?;
    repo.commit("upstream duplicates the block")?;
    repo.branch_at("feature", "main")?;
    repo.write("blocks.txt", &format!("{edited}{block}"))?;
    repo.commit("rebased PR edits one copy")?;
    let second = refresh(&review)?;
    let units = summaries(&review.history()?, second)?;
    assert_that!(units.len(), eq(1));
    assert!(!is_reviewed(find(&units, "new value")?.state));
    Ok(())
}

/// An upstream test with the same leading attributes can take over a reviewed attribute.
#[test]
fn shared_gap_does_not_move_an_approved_attribute_to_another_test() -> eyre::Result<()> {
    let test = |name| {
        formatdoc! {r#"
            #[test]
            #[serial]
            #[cfg(feature = "io")]
            fn {name}() {{}}
        "#}
    };
    let header = indoc! {"
        use crate::fixtures::setup;
        use serial_test::serial;
        use std::fs;
    "};
    let original = test("original");
    let upstream = test("upstream");
    let ignored = "#[ignore]\n";
    let repo = TestRepo::new()?;
    let path = "tests.rs";
    repo.write(path, &format!("{header}{original}"))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &format!("{header}{ignored}{original}"))?;
    repo.commit("ignore the original test")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.switch("main")?;
    repo.write(path, &format!("{header}{upstream}{original}"))?;
    repo.commit("upstream prepends a test")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, &format!("{header}{ignored}{upstream}{original}"))?;
    repo.commit("rebase attaches the attribute to the upstream test")?;
    let second = refresh(&review)?;
    let units = summaries(&review.history()?, second)?;
    assert_that!(units.len(), eq(1));
    assert!(!is_reviewed(find(&units, "#[ignore]")?.state));
    Ok(())
}

/// A rebase onto a target that changed only another file keeps every mark, even on identical
/// edits that no context tells apart, since the edited file is the same on both revisions.
#[test]
fn base_change_in_another_file_keeps_repeated_edits() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let (base, edited) = repeated_edits();
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/lib.rs", &edited)?;
    repo.commit("repeat an edit")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    repo.switch("main")?;
    repo.write("README.md", "unrelated\n")?;
    repo.commit("target changes another file")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/lib.rs", &edited)?;
    repo.commit("rebased")?;
    let second = refresh(&review)?;
    assert_that!(second.get(), eq(2));

    let history = review.history()?;
    let units = summaries(&history, second)?;
    assert_that!(units.len(), eq(2));
    assert!(
        units
            .iter()
            .all(|unit| unit.added.contains("c(1);") && is_reviewed(unit.state)),
        "{units:#?}"
    );
    Ok(())
}

/// A working-tree review of uncommitted edits, all marked, keeps every mark once exactly that
/// tree is committed, identical repeated edits included.
#[test]
fn committing_the_captured_tree_keeps_everything() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let (base, edited) = repeated_edits();
    repo.write("src/lib.rs", &base)?;
    repo.write("notes.txt", "one\n")?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/lib.rs", &edited)?;
    repo.write("notes.txt", "two\n")?;
    let review = Review::open(
        repo.data_dir(),
        Repo::discover(repo.path())?,
        ReviewTarget::Worktree {
            base: "main".to_owned(),
        },
    )?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    // The commit has the captured tree, but another commit ID than the synthetic capture.
    repo.commit("commit the reviewed edits")?;
    let second = refresh(&review)?;
    assert_that!(second.get(), eq(2));
    let history = review.history()?;
    let records = history.revisions();
    assert_that!(records[1].head, not(eq(&records[0].head)));

    let units = summaries(&history, second)?;
    assert_that!(units.len(), eq(3));
    assert!(
        units.iter().all(|unit| is_reviewed(unit.state)),
        "{units:#?}"
    );
    Ok(())
}

/// Two identical files added independently, one of them renamed on the head side: the renamed
/// one's edit does not carry, while the untouched one keeps its mark.
#[test]
fn head_rename_of_identical_added_files_does_not_carry() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write("README.md", "readme\n")?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let content = rust_functions(3);
    repo.write("a.rs", &content)?;
    repo.write("b.rs", &content)?;
    repo.commit("add two identical files")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    repo.git(&["mv", "a.rs", "c.rs"])?;
    repo.commit("rename one")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, second)?;
    let state_of = |path: &str| -> eyre::Result<UnitState> {
        let mut found = units.iter().filter(|unit| unit.path == path);
        let unit = found
            .next()
            .ok_or_else(|| eyre::eyre!("no unit in {path}"))?;
        eyre::ensure!(found.next().is_none(), "several units in {path}");
        Ok(unit.state)
    };
    assert!(!is_reviewed(state_of("c.rs")?), "{units:#?}");
    assert!(is_reviewed(state_of("b.rs")?), "{units:#?}");
    Ok(())
}

/// A mode-only change carries only while the file's content is the same: once the target branch
/// changes the file's content, the same mode change is reviewed again.
#[test]
fn mode_only_unit_with_another_blob_does_not_carry() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    // Modes live only in the index, so switching branches never finds the file's mode changed.
    repo.git(&["config", "core.fileMode", "false"])?;
    repo.write("run.sh", "echo one\n")?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.git(&["add", "--chmod=+x", "run.sh"])?;
    repo.commit_staged("make it executable")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    repo.switch("main")?;
    repo.write("run.sh", "echo two\n")?;
    repo.commit("target changes the script")?;
    repo.branch_at("feature", "main")?;
    repo.git(&["add", "--chmod=+x", "run.sh"])?;
    repo.commit_staged("make it executable again")?;
    let second = refresh(&review)?;

    let history = review.history()?;
    let units = summaries(&history, second)?;
    assert_that!(units.len(), eq(1));
    assert_that!(
        units[0].unit.kind,
        eq(&review_core::analysis::UnitKind::File(
            review_core::analysis::FileUnit::Mode
        ))
    );
    assert!(
        matches!(units[0].state, UnitState::ChangedSinceReviewed { .. }),
        "{units:#?}"
    );
    Ok(())
}

/// A reviewed mode change stays reviewed when the head edits the file's content, which its
/// chunks review, as long as the base is the same.
#[test]
fn mode_change_carries_across_a_content_edit() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    // Modes live only in the index, so committing never finds the file's mode changed on disk.
    repo.git(&["config", "core.fileMode", "false"])?;
    let base = rust_functions(10);
    repo.write("run.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("run.rs", &base.replace("let value = 1;", "let value = 10;"))?;
    repo.git(&["add", "--chmod=+x", "run.rs"])?;
    repo.commit_staged("make it executable and edit f1")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    repo.write(
        "run.rs",
        &base
            .replace("let value = 1;", "let value = 10;")
            .replace("let value = 8;", "let value = 80;"),
    )?;
    repo.git(&["add", "run.rs"])?;
    repo.commit_staged("edit f8")?;
    let second = refresh(&review)?;

    let history = review.history()?;
    let units = summaries(&history, second)?;
    let mode = units
        .iter()
        .find(|unit| {
            unit.unit.kind
                == review_core::analysis::UnitKind::File(review_core::analysis::FileUnit::Mode)
        })
        .ok_or_else(|| eyre::eyre!("no mode unit"))?;
    assert!(is_reviewed(mode.state), "{units:#?}");
    assert!(is_reviewed(find(&units, "let value = 10;")?.state));
    assert_that!(find(&units, "let value = 80;")?.state, eq(UnitState::New));
    Ok(())
}

/// An explicit `unseen` on an inherited mark keeps the unit unreviewed in later revisions.
#[test]
fn unseen_stops_inheritance() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(6);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let one = base.replace("let value = 1;", "let value = 100;");
    repo.write("src/lib.rs", &one)?;
    repo.commit("one")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    let two = one.replace("let value = 4;", "let value = 400;");
    repo.write("src/lib.rs", &two)?;
    repo.commit("two")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, second)?;
    let inherited = find(&units, "100")?;
    assert!(matches!(
        inherited.state,
        UnitState::Reviewed {
            inherited: true,
            ..
        }
    ));
    review.mark(&history.view(second)?, &[inherited.id], MarkVerdict::Unseen)?;

    repo.write(
        "src/lib.rs",
        &two.replace("let value = 5;", "let value = 500;"),
    )?;
    repo.commit("three")?;
    let third = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, third)?;
    let unit = find(&units, "100")?;
    assert!(
        matches!(unit.state, UnitState::Unseen { .. }),
        "{:?}",
        unit.state
    );
    assert_that!(history.view(third)?.status().total.new, eq(3));
    Ok(())
}

/// Two reviewed chunks that merge into one reopen; the note on one of them falls back to the
/// file and keeps its provenance.
#[test]
fn merged_chunks_reopen_and_notes_keep_provenance() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(4);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let two_chunks = base.replace(
        indoc! {"
                let value = 1;
                value
            }
        "},
        indoc! {"
                let value = 10;
                value
            } // end
        "},
    );
    repo.write("src/lib.rs", &two_chunks)?;
    repo.commit("two chunks")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;
    let history = review.history()?;
    let units = summaries(&history, first)?;
    assert_that!(units.len(), eq(2));
    let noted_unit = find(&units, "let value = 10;")?.id;
    review.note(&history.view(first)?, noted_unit, "why ten?")?;

    repo.write(
        "src/lib.rs",
        &two_chunks.replace(
            indoc! {"
                \x20   let value = 10;
                    value
            "},
            indoc! {"
                \x20   let value = 10;
                    value + 0
            "},
        ),
    )?;
    repo.commit("merge the chunks")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, second)?;
    assert_that!(units.len(), eq(1));
    assert!(!is_reviewed(units[0].state), "{:?}", units[0].state);
    let notes = history.view(second)?.notes();
    assert_that!(notes.len(), eq(1));
    assert_that!(notes[0].written_on, eq(noted_unit));
    assert_that!(notes[0].text.as_str(), eq("why ten?"));
    assert_that!(
        notes[0].attached,
        eq(&NoteAttachment::File {
            path: "src/lib.rs".to_owned()
        })
    );
    Ok(())
}

/// A reviewed chunk that splits in two reopens both parts, and its note falls back to the file.
#[test]
fn split_chunk_reopens() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(4);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let one_chunk = base.replace(
        indoc! {"
                let value = 1;
                value
            }
        "},
        indoc! {"
                let value = 10;
                value + 0
            } // end
        "},
    );
    repo.write("src/lib.rs", &one_chunk)?;
    repo.commit("one chunk")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;
    let history = review.history()?;
    let units = summaries(&history, first)?;
    assert_that!(units.len(), eq(1));
    review.note(&history.view(first)?, units[0].id, "check this")?;

    repo.write(
        "src/lib.rs",
        &one_chunk.replace("    value + 0\n", "    value\n"),
    )?;
    repo.commit("split")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, second)?;
    assert_that!(units.len(), eq(2));
    assert!(
        units.iter().all(|unit| !is_reviewed(unit.state)),
        "{units:#?}"
    );
    let notes = history.view(second)?.notes();
    assert!(notes[0].is_outdated());
    Ok(())
}

/// An insertion beside another unit of its hunk keeps its mark, and so does the neighbor, when
/// the file changes elsewhere: touching the insertion's gap makes no split.
#[test]
fn units_beside_an_insertion_keep_their_marks_when_the_file_changes() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = indoc! {"
        fn build(input: Input) -> Option<Update> {
            let db_status = status(input);
            Some(Update {
                submission_id,
                field_id: input.field_id,
                status: db_status,
            })
        }

        fn tail() {
            let other = 2;
        }
    "};
    repo.write("src/lib.rs", base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let wrapped = base.replace(
        indoc! {"
                Some(Update {
                    submission_id,
                    field_id: input.field_id,
                    status: db_status,
                })
            }
        "},
        indoc! {"
                Some(Wrapped {
                    update: Update {
                        submission_id,
                        field_id: input.field_id,
                        status: db_status,
                    },
                    source,
                })
            }
        "},
    );
    repo.write("src/lib.rs", &wrapped)?;
    repo.commit("wrap")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    let units = summaries(&review.history()?, first)?;
    assert_that!(units.len(), eq(3));
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.write(
        "src/lib.rs",
        &wrapped.replace("let other = 2;", "let other = 3;"),
    )?;
    repo.commit("edit tail")?;
    let second = refresh(&review)?;
    let units = summaries(&review.history()?, second)?;
    assert_that!(units.len(), eq(4));
    assert!(
        units
            .iter()
            .filter(|unit| !unit.added.contains("other = 3"))
            .all(|unit| is_reviewed(unit.state)),
        "{units:#?}"
    );
    Ok(())
}

/// The added text of every unit of `revision` that needs review.
fn open_units(review: &Review, revision: RevisionNumber) -> eyre::Result<Vec<String>> {
    Ok(summaries(&review.history()?, revision)?
        .into_iter()
        .filter(|unit| !is_reviewed(unit.state))
        .map(|unit| unit.added)
        .collect())
}

/// The head of [`approved_reindent`]'s approved revision.
const REINDENTED: &str = indoc! {"
    const mode = 1;
    const speed = 2;

    function main(enabled) {
      a1();
      a2();
      a3();
      a4();
      a5();
      a6();
      run(
        fast
      );
      b1();
      b2();
      b3();
    }
"};

/// A review of a feature that drops a guard around a run of calls, all approved: its one
/// change re-indents the run, below two constants.
fn approved_reindent(repo: &TestRepo) -> eyre::Result<Review> {
    repo.write(
        "app.js",
        indoc! {"
            const mode = 1;
            const speed = 2;

            function main(enabled) {
              if (enabled) {
                a1();
                a2();
                a3();
                a4();
                a5();
                a6();
                run(
                  fast
                );
                b1();
                b2();
                b3();
              }
            }
        "},
    )?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("app.js", REINDENTED)?;
    repo.commit("drop the guard")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;
    Ok(review)
}

/// A formatter's edit inside an approved re-indent splits it: the pieces the same as their part
/// of the approved change keep its mark, beside an edit elsewhere in the file, so only the
/// reformatted statement and that edit need review; the removed guard's lines keep theirs.
#[test]
fn the_unchanged_pieces_of_a_reformatted_split_keep_their_mark() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let review = approved_reindent(&repo)?;
    repo.write(
        "app.js",
        indoc! {"
            const mode = 2;
            const speed = 2;

            function main(enabled) {
              a1();
              a2();
              a3();
              a4();
              a5();
              a6();
              run(fast);
              b1();
              b2();
              b3();
            }
        "},
    )?;
    repo.commit("join a call, and edit elsewhere")?;
    let second = refresh(&review)?;
    assert_that!(
        open_units(&review, second)?,
        unordered_elements_are![eq("  run(fast);\n"), eq("const mode = 2;\n")]
    );
    // The joined call is only reformatted, so it counts as reviewed where formatting-only
    // changes are approved automatically.
    let history = review.history()?;
    let call = find(&summaries(&history, second)?, "run(fast)")?.id;
    let automatic = ReviewPolicy {
        auto_approve_formatting: true,
        auto_approve_comment_rewraps: false,
    };
    assert_that!(
        history.view_under(second, automatic)?.standing(call)?,
        eq(Standing::Reviewed(Verdict::Accepted))
    );
    Ok(())
}

/// A comment rewrapped inside an approved re-indent splits it into parts that carry nothing: a
/// piece keeps its mark whatever the policy, so only strict formatting may make pieces.
#[test]
fn a_rewrap_inside_an_approved_change_makes_no_pieces() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let body = |comment: &str| {
        formatdoc! {"
            function main(enabled) {{
            {comment}  a1();
              a2();
              a3();
              a4();
              b1();
              b2();
              b3();
              b4();
            }}
        "}
    };
    repo.write(
        "app.js",
        indoc! {"
            function main(enabled) {
              if (enabled) {
                // Runs the fast
                // path first.
                a1();
                a2();
                a3();
                a4();
                b1();
                b2();
                b3();
                b4();
              }
            }
        "},
    )?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let wrapped = indoc! {"
          // Runs the fast
          // path first.
    "};
    repo.write("app.js", &body(wrapped))?;
    repo.commit("drop the guard")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;
    repo.write("app.js", &body("  // Runs the fast path first.\n"))?;
    repo.commit("rewrap the comment")?;
    let second = refresh(&review)?;
    let units = summaries(&review.history()?, second)?;
    for part in ["fast path", "a1();"] {
        let state = find(&units, part)?.state;
        assert!(!is_reviewed(state), "{part}: {state:?}");
    }
    Ok(())
}

/// Pieces of an approved re-indent that moved, as into a function extracted from it, need
/// review again though their lines and base lines are as approved: they are no longer where
/// the change was reviewed.
#[test]
fn moved_pieces_of_a_split_need_review() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let review = approved_reindent(&repo)?;
    repo.write(
        "app.js",
        indoc! {"
            const mode = 1;
            const speed = 2;

            function main(enabled) {
              fallback();
            }

            function extracted() {
              a1();
              a2();
              a3();
              a4();
              a5();
              a6();
              run(fast);
              b1();
              b2();
              b3();
            }
        "},
    )?;
    repo.commit("extract the body")?;
    let second = refresh(&review)?;
    let open = open_units(&review, second)?;
    for call in ["a1();", "b1();"] {
        assert!(
            open.iter().any(|added| added.contains(call)),
            "{call} needs review: {open:?}"
        );
    }
    Ok(())
}

/// Approved code that moves into another function together with the three lines of context
/// around it needs review again: every line of it is as approved, but it runs elsewhere.
#[test]
fn approved_code_moved_with_its_context_needs_review() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write(
        "app.js",
        indoc! {"
            function main(enabled) {
              c1();
              c2();
              c3();
              if (enabled) {
                body1();
                body2();
              }
              d1();
              d2();
              d3();
            }
        "},
    )?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let dropped = indoc! {"
        c1();
        c2();
        c3();
        body1();
        body2();
        d1();
        d2();
        d3();
    "};
    let indented = |depth: usize| indent(dropped, &" ".repeat(depth));
    repo.write(
        "app.js",
        &formatdoc! {"
            function main(enabled) {{
            {body}}}
        ", body = indented(2)},
    )?;
    repo.commit("drop the guard")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.write(
        "app.js",
        &formatdoc! {"
            function main(enabled) {{
              fallback();
            }}

            function extracted() {{
            {body}}}
        ", body = indented(2)},
    )?;
    repo.commit("extract the body")?;
    let second = refresh(&review)?;
    let open = open_units(&review, second)?;
    assert!(
        open.iter().any(|added| added.contains("body1();")),
        "the moved body needs review: {open:?}"
    );
    // The guard's removed lines now remove it from `extracted`.
    let units = summaries(&review.history()?, second)?;
    let removals: Vec<_> = units.iter().filter(|unit| unit.added.is_empty()).collect();
    assert_that!(removals.len(), eq(2));
    for unit in removals {
        assert!(
            !is_reviewed(unit.state),
            "{:?}: {:?}",
            unit.removed,
            unit.state
        );
    }
    Ok(())
}

/// Lines that end `main` before the lines after them and open a function `extracted` around
/// those, leaving `fallback();` in `main`.
const EXTRACTED: &str = indoc! {"
      fallback();
    }

    function extracted() {
"};

/// Reviews `path` changed from `base` to `feature`, approves every unit, commits `later` over
/// it and returns the review with the later revision.
fn approved_then(
    repo: &TestRepo,
    path: &str,
    [base, feature, later]: [&str; 3],
) -> eyre::Result<(Review, RevisionNumber)> {
    repo.write(path, base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, feature)?;
    repo.commit("feature")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;
    repo.write(path, later)?;
    repo.commit("later")?;
    let second = refresh(&review)?;
    Ok((review, second))
}

/// The state of the one unit of `revision` that adds `needle`, or else removes it.
fn state_of(review: &Review, revision: RevisionNumber, needle: &str) -> eyre::Result<UnitState> {
    Ok(find(&summaries(&review.history()?, revision)?, needle)?.state)
}

/// A function's header on three lines, its name alone on the second: renaming it and adding
/// a function of the old name below moves the approved line into another function, though every
/// line around it, and the line each enclosing construct starts on, stays.
#[test]
fn approved_code_under_a_renamed_header_needs_review() -> eyre::Result<()> {
    let body = |call: &str, name: &str, below: &str| {
        formatdoc! {"
            function
            {name}()
            {{
              c1();
              c2();
              c3();
            {call}  d1();
              d2();
              d3();
            }}
            {below}"}
    };
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "app.js",
        [
            &body("", "main", ""),
            &body("  reviewed();\n", "main", ""),
            &body(
                "  reviewed();\n",
                "extracted",
                indoc! {"
                    function main() {
                      fallback();
                    }
                "},
            ),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "reviewed")?));
    Ok(())
}

/// An approved line that ends one function and calls code after it: extracting the function's
/// tail above the line's context moves its first call into another function, though the line,
/// its context and the construct the whole line lies in stay.
#[test]
fn an_approved_line_across_a_function_end_needs_review() -> eyre::Result<()> {
    let file = |line: &str, extracted: &str| {
        formatdoc! {"
            function main() {{
            {extracted}  a1();
              a2();
              a3();
            {line}
            x1();
            x2();
            x3();
        "}
    };
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "app.js",
        [
            &file("  old(); } outside();", ""),
            &file("  reviewed(); } outside();", ""),
            &file(
                "  reviewed(); } outside();",
                indoc! {"
                    }
                    function extracted() {
                "},
            ),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "reviewed")?));
    Ok(())
}

/// The standing of the unit of `revision` adding `needle` where formatting-only changes are
/// approved automatically.
fn standing_under_automatic(
    review: &Review,
    revision: RevisionNumber,
    needle: &str,
) -> eyre::Result<Standing> {
    let history = review.history()?;
    let unit = find(&summaries(&history, revision)?, needle)?.id;
    let automatic = ReviewPolicy {
        auto_approve_formatting: true,
        auto_approve_comment_rewraps: false,
    };
    Ok(history.view_under(revision, automatic)?.standing(unit)?)
}

/// A call a formatter joins while it moves with its context into another function needs the
/// reviewer even where formatting-only changes are approved automatically, as a whole unit and
/// as a piece of an approved re-indent: it is no longer where it was reviewed.
#[test]
fn approved_code_moved_and_reformatted_needs_review() -> eyre::Result<()> {
    let file = |call: &str, extracted: &str| {
        formatdoc! {"
            function main() {{
            {extracted}  c1();
              c2();
              c3();
            {call}  d1();
              d2();
              d3();
            }}
        "}
    };
    let wrapped = indoc! {"
          run(
            fast
          );
    "};
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "app.js",
        [
            &file("", ""),
            &file(wrapped, ""),
            &file("  run(fast);\n", EXTRACTED),
        ],
    )?;
    assert_that!(
        standing_under_automatic(&review, second, "run(fast)")?,
        eq(Standing::Changed)
    );

    // The same join inside an approved re-indent that moves with its context: the pieces it
    // leaves as they were need review too.
    let reindent = |guarded: bool, call: &str, extracted: &str| {
        let body = formatdoc! {"
              a1();
              a2();
              a3();
              a4();
            {call}  b1();
              b2();
              b3();
              b4();
        "};
        let body = if guarded {
            let indented = indent(&body, "  ");
            formatdoc! {"
                  if (enabled) {{
                {indented}  }}
            "}
        } else {
            body
        };
        file(&body, extracted)
    };
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "app.js",
        [
            &reindent(true, wrapped, ""),
            &reindent(false, wrapped, ""),
            &reindent(false, "  run(fast);\n", EXTRACTED),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "a1();")?));
    assert_that!(
        standing_under_automatic(&review, second, "run(fast)")?,
        not(eq(Standing::Reviewed(Verdict::Accepted)))
    );
    Ok(())
}

/// An approved deletion whose removed line and its context a rebase moved into another
/// function, the head staying the same, needs review: it now removes code from that function.
#[test]
fn an_approved_deletion_rebased_into_another_function_needs_review() -> eyre::Result<()> {
    let file = |removed: &str, extracted: &str| {
        formatdoc! {"
            function main() {{
            {extracted}  c1();
              c2();
              c3();
            {removed}  d1();
              d2();
              d3();
            }}
        "}
    };
    let repo = TestRepo::new()?;
    repo.write("app.js", &file("  obsolete();\n", ""))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let head = file("", "");
    repo.write("app.js", &head)?;
    repo.commit("drop the call")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    // The target branch extracts the body, and the feature is rebased onto it with its head as
    // it was.
    repo.switch("main")?;
    repo.write("app.js", &file("  obsolete();\n", EXTRACTED))?;
    repo.commit("extract upstream")?;
    repo.branch_at("feature", "main")?;
    repo.write("app.js", &head)?;
    repo.commit("rebased")?;
    let second = refresh(&review)?;
    assert!(!is_reviewed(state_of(&review, second, "obsolete")?));
    Ok(())
}

/// A change left open after an edit since its approval shows that edit on top of what was
/// reviewed while it stays in place, and shows whole once it moves into another function, by
/// a later revision or by the same one.
#[test]
fn a_changed_unit_moved_into_another_function_shows_whole() -> eyre::Result<()> {
    let file = |amount: u32, extracted: &str| {
        formatdoc! {"
            function main() {{
            {extracted}  c1();
              c2();
              c3();
              authorize();
              charge({amount});
              d1();
              d2();
              d3();
            }}
        "}
    };
    let base = indoc! {"
        function main() {
          c1();
          c2();
          c3();
          d1();
          d2();
          d3();
        }
    "};
    // Whether the unit calling `authorize` shows only what changed on top of the reviewed
    // change, or else why it shows whole.
    let shows = |review: &Review, revision| -> eyre::Result<Result<(), Reopened>> {
        let history = review.history()?;
        let unit = find(&summaries(&history, revision)?, "authorize")?.id;
        match history.view(revision)?.since_reviewed(unit)? {
            Some(SinceReviewed::Delta(_)) => Ok(Ok(())),
            Some(SinceReviewed::Whole(reopened)) => Ok(Err(reopened)),
            None => Err(eyre::eyre!("the unit is not changed since reviewed")),
        }
    };

    // Edited in place, then extracted.
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(&repo, "app.js", [base, &file(1, ""), &file(2, "")])?;
    assert_that!(shows(&review, second)?, ok(eq(())));
    repo.write("app.js", &file(2, EXTRACTED))?;
    repo.commit("extract")?;
    let third = refresh(&review)?;
    assert_that!(shows(&review, third)?, err(eq(Reopened::Uncertain)));

    // Edited and extracted in one revision.
    let repo = TestRepo::new()?;
    let (review, second) =
        approved_then(&repo, "app.js", [base, &file(1, ""), &file(2, EXTRACTED)])?;
    assert_that!(shows(&review, second)?, err(eq(Reopened::Uncertain)));
    Ok(())
}

/// Approved code that moves with its context from one `try` block into another needs review,
/// though both blocks open with the same line: the blocks are told apart by what is around
/// the code outside its lines, here their `catch` clauses.
#[test]
fn approved_code_moved_into_another_try_needs_review() -> eyre::Result<()> {
    let file = |first: &str, second: &str| {
        formatdoc! {"
            function main() {{
              try {{
            {first}  }} catch (parse) {{}}
              try {{
            {second}  }} catch (network) {{}}
            }}
        "}
    };
    let body = |call: &str| {
        formatdoc! {"
                c1();
                c2();
                c3();
            {call}    d1();
                d2();
                d3();
        "}
    };
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "app.js",
        [
            &file(&body(""), "    fallback();\n"),
            &file(&body("    reviewed();\n"), "    fallback();\n"),
            &file("    fallback();\n", &body("    reviewed();\n")),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "reviewed")?));
    Ok(())
}

/// Approved code moved with its context out of an `if err != nil` block into another that reads
/// the same needs review: the line map keeps the first block's opening line where it was, as
/// a call that stays in it pins it, so the blocks are told apart by where they start.
#[test]
fn approved_code_moved_between_identical_guards_needs_review() -> eyre::Result<()> {
    let body = |call: &str| {
        formatdoc! {"
            \t\tc1()
            \t\tc2()
            \t\tc3()
            {call}\t\td1()
            \t\td2()
            \t\td3()
        "}
    };
    let file = |first: &str, second: &str| {
        formatdoc! {"
            package main

            func main() {{
            \tif err != nil {{
            \t\tsetup()
            {first}\t}}
            \tif err != nil {{
            {second}\t}}
            }}
        "}
    };
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "main.go",
        [
            &file(&body(""), ""),
            &file(&body("\t\treviewed()\n"), ""),
            &file("", &body("\t\treviewed()\n")),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "reviewed")?));
    Ok(())
}

/// Approved code moved with its context from one bare block into the next needs review: each
/// block binds its own `target`, and the blocks are told apart by where they open.
/// The runs around the call are longer than the opener lines between the blocks, so the diff
/// keeps the code's lines and moves the opener instead.
#[test]
fn approved_code_moved_between_bare_blocks_needs_review() -> eyre::Result<()> {
    let body = |call: &str| {
        formatdoc! {"
                    c1();
                    c2();
                    c3();
                    c4();
                    c5();
            {call}        d1();
                    d2();
                    d3();
                    d4();
                    d5();
        "}
    };
    let file = |first: &str, second: &str| {
        formatdoc! {"
            fn main() {{
                {{
                    let target = first();
            {first}    }}
                {{
                    let target = second();
            {second}    }}
            }}
        "}
    };
    let call = "        reviewed(target);\n";
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "src/main.rs",
        [
            &file(&body(""), ""),
            &file(&body(call), ""),
            &file("", &body(call)),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "reviewed")?));
    Ok(())
}

/// Approved code moved from the first of two `if (ready)` blocks into the second, which a
/// formatter rewrote in one changed region with the first, needs review: the region holds both
/// blocks' first lines, so it cannot tell which one the code is in.
#[test]
fn approved_code_moved_between_blocks_rewritten_together_needs_review() -> eyre::Result<()> {
    let block = |header: &str, body: &str| {
        formatdoc! {"
              {header} {{
            {body}  }}
        "}
    };
    let calls = |call: &str| {
        formatdoc! {"
                c1();
                c2();
                c3();
            {call}    d1();
                d2();
                d3();
        "}
    };
    let fallback = "    fallback();\n";
    let file = |first: &str, second: &str| {
        formatdoc! {"
            function main() {{
            {first}{second}}}
        "}
    };
    let call = "    reviewed();\n";
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "app.js",
        [
            &file(
                &block("if (ready)", &calls("")),
                &block("if (ready)", fallback),
            ),
            &file(
                &block("if (ready)", &calls(call)),
                &block("if (ready)", fallback),
            ),
            &file(
                &block("if ( ready )", fallback),
                &block("if ( ready )", &calls(call)),
            ),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "reviewed")?));
    Ok(())
}

/// Lines around approved code that stay as they are, with a construct around them that a later
/// commit adds, changes or renames more than three lines away: the code now runs under another
/// guard or in another function and needs review.
#[test]
fn approved_code_under_a_new_or_changed_construct_needs_review() -> eyre::Result<()> {
    // Function `name` around the calls, under `guard` when there is one, which leaves the calls
    // at their indentation.
    let file = |name: &str, guard: Option<&str>, call: &str| {
        let body = formatdoc! {"
              c1();
              c2();
              c3();
            {call}  d1();
              d2();
              d3();
        "};
        let body = match guard {
            Some(condition) => formatdoc! {"
                  if ({condition}) {{
                {body}  }}
            "},
            None => body,
        };
        formatdoc! {"
            function {name}() {{
            {body}}}
        "}
    };
    let call = "  reviewed();\n";
    let cases = [
        // Wrapped in a new guard at the same indentation.
        (None, file("main", Some("enabled"), call)),
        // The function renamed in place.
        (None, file("renamed", None, call)),
        // The guard changed in place.
        (Some("enabled"), file("main", Some("disabled"), call)),
    ];
    for (guard, later) in cases {
        let repo = TestRepo::new()?;
        let (review, second) = approved_then(
            &repo,
            "app.js",
            [&file("main", guard, ""), &file("main", guard, call), &later],
        )?;
        assert!(
            !is_reviewed(state_of(&review, second, "reviewed")?),
            "{later}"
        );
    }
    Ok(())
}

/// Edits elsewhere in the function, a formatter's edits to its header, a guard and a statement
/// in it, an edit in the other branch of an `if` or in a `catch`, and a comment in the header
/// leave approved code where it was, so it keeps its mark.
#[test]
fn approved_code_keeps_its_mark_across_edits_around_it() -> eyre::Result<()> {
    /// What surrounds the approved call in `main`.
    #[derive(Clone, Copy)]
    struct Around {
        header: &'static str,
        top: &'static str,
        guard: &'static str,
        other: &'static str,
    }
    const BEFORE: Around = Around {
        header: "main(first, second)",
        top: "start(1);",
        guard: "if (ready)",
        other: "log();",
    };
    let file = |around: Around, call: &str| {
        let Around {
            header,
            top,
            guard,
            other,
        } = around;
        formatdoc! {"
            function {header} {{
              {top}
              try {{
                {guard} {{
                  c1();
                  c2();
                  c3();
            {call}      d1();
                  d2();
                  d3();
                }} else {{
                  {other}
                }}
              }} catch (error) {{
                {other}
              }}
            }}
        "}
    };
    let call = "      reviewed();\n";
    let cases = [
        // Another statement of the function edited.
        Around {
            top: "start(2);",
            ..BEFORE
        },
        // A statement of the function wrapped by a formatter.
        Around {
            top: indoc! {"
                start(
                    1,
                  );"},
            ..BEFORE
        },
        // The header wrapped, with a trailing comma.
        Around {
            header: indoc! {"
                main(
                  first,
                  second,
                )"},
            ..BEFORE
        },
        // The guard's condition wrapped.
        Around {
            guard: indoc! {"
                if (
                      ready
                    )"},
            ..BEFORE
        },
        // The other branch and the `catch` edited.
        Around {
            other: "warn();",
            ..BEFORE
        },
        // A comment in the header.
        Around {
            header: "main(first, /* both */ second)",
            ..BEFORE
        },
    ];
    for around in cases {
        let later = file(around, call);
        let repo = TestRepo::new()?;
        let (review, second) = approved_then(
            &repo,
            "app.js",
            [&file(BEFORE, ""), &file(BEFORE, call), &later],
        )?;
        assert!(
            is_reviewed(state_of(&review, second, "reviewed")?),
            "{later}"
        );
    }
    Ok(())
}

/// Approved settings that move from one `[[job]]` table into another one inserted above them
/// need review again, though both headers read the same: where each table starts tells them
/// apart, as nothing else in the key does.
#[test]
fn approved_settings_moved_into_another_table_of_an_array_need_review() -> eyre::Result<()> {
    let settings = indoc! {"
        s1 = 1
        s2 = 2
        s3 = 3
        s4 = 4
        s5 = 5
        s6 = 6
    "};
    let file = |head: &str, reviewed: &str| {
        formatdoc! {"
            {head}{settings}{reviewed}t1 = 1
            t2 = 2
            t3 = 3
            t4 = 4
            t5 = 5
            t6 = 6
        "}
    };
    let alpha = indoc! {r#"
        [[job]] # retired
        name = "retired"

        [[job]] # alpha
        name = "alpha"
    "#};
    let beta = indoc! {r#"
        [[job]] # alpha
        name = "alpha"

        [[job]] # beta
    "#};
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "jobs.toml",
        [
            &file(alpha, ""),
            &file(alpha, "reviewed = true\n"),
            &file(beta, "reviewed = true\n"),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "reviewed")?));
    Ok(())
}

/// A formatter that rewrites a call and the `if` header after it in one changed region, as
/// rustfmt does, leaves approved code deep in the `if` where it was, so it keeps its mark: the
/// call and the `if` are statements of different shapes, so the region tells them apart.
#[test]
fn approved_code_keeps_its_mark_across_a_formatter_s_header_edits() -> eyre::Result<()> {
    let rust = |prepare: &str, guard: &str, call: &str| {
        formatdoc! {"
            fn main() {{
                {prepare}
                {guard} {{
                    c1();
                    c2();
                    c3();
                    c4();
            {call}        d1();
                    d2();
                    d3();
                    d4();
                }}
                finish();
            }}
        "}
    };
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "src/main.rs",
        [
            &rust("prepare( mode );", "if  ready", ""),
            &rust("prepare( mode );", "if  ready", "        reviewed();\n"),
            &rust("prepare(mode);", "if ready", "        reviewed();\n"),
        ],
    )?;
    assert!(is_reviewed(state_of(&review, second, "reviewed")?));
    Ok(())
}

/// A statement inserted before the first one of a Python function, more than three lines
/// from approved code in it, leaves the code where it was: a block starts where its first
/// statement does, so where it stands is its function's.
#[test]
fn approved_python_keeps_its_mark_across_a_new_first_statement() -> eyre::Result<()> {
    let file = |first: &str, call: &str| {
        formatdoc! {"
            def main():
            {first}    start()
                c1()
                c2()
                c3()
            {call}    d1()
                d2()
                d3()
        "}
    };
    let call = "    reviewed()\n";
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "app.py",
        [
            &file("", ""),
            &file("", call),
            &file("    prepare()\n", call),
        ],
    )?;
    assert!(is_reviewed(state_of(&review, second, "reviewed")?));
    Ok(())
}

/// A language without a syntax tree keeps the rule of the text: approved code moved with its
/// context into another function of a C file keeps its mark, which is the limit of placement.
#[test]
fn approved_code_moved_in_an_unsupported_language_keeps_its_mark() -> eyre::Result<()> {
    let file = |call: &str, extracted: &str| {
        formatdoc! {"
            void main(void) {{
            {extracted}  c1();
              c2();
              c3();
            {call}  d1();
              d2();
              d3();
            }}
        "}
    };
    let extracted = indoc! {"
          fallback();
        }

        void extracted(void) {
    "};
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "main.c",
        [
            &file("", ""),
            &file("  reviewed();\n", ""),
            &file("  reviewed();\n", extracted),
        ],
    )?;
    assert!(is_reviewed(state_of(&review, second, "reviewed")?));
    Ok(())
}

/// A file renamed into another language, edited elsewhere or byte for byte the same, has no
/// placement to compare, as its two heads parse in different grammars, so its approved code
/// needs review again.
#[test]
fn approved_code_in_a_file_renamed_to_another_language_needs_review() -> eyre::Result<()> {
    let file = |first: &str, call: &str| {
        formatdoc! {"
            function main() {{
              {first}
              c1();
              c2();
              c3();
            {call}  d1();
              d2();
              d3();
            }}
        "}
    };
    // The name the file starts under, and its first statement after the rename.
    for (from, first) in [("app.js", "start(2);"), ("app.jsx", "start(1);")] {
        let repo = TestRepo::new()?;
        repo.write(from, &file("start(1);", ""))?;
        repo.commit("base")?;
        repo.branch_at("feature", "main")?;
        repo.write(from, &file("start(1);", "  reviewed();\n"))?;
        repo.commit("feature")?;
        let review = repo.review()?;
        let older = refresh(&review)?;
        mark_all(&review, older, MarkVerdict::Accepted)?;
        repo.git(&["mv", from, "app.ts"])?;
        repo.write("app.ts", &file(first, "  reviewed();\n"))?;
        repo.commit("rename")?;
        let newer = refresh(&review)?;
        assert!(
            !is_reviewed(state_of(&review, newer, "reviewed")?),
            "{from} renamed to app.ts"
        );
    }
    Ok(())
}

/// A Python body moved with its context under another function needs review, and so does an
/// approved deletion at the end of a block moved with the lines above it.
#[test]
fn approved_python_moved_under_another_function_needs_review() -> eyre::Result<()> {
    // The lines of `main`'s body from its first call to `tail`, in `main` or moved into a
    // function `extracted` after what is left of `main`.
    let file = |moved: bool, tail: &str| {
        let head = if moved {
            indoc! {"
                def main():
                    fallback()

                def extracted():
            "}
        } else {
            "def main():\n"
        };
        formatdoc! {"
            {head}    c1()
                c2()
                c3()
            {tail}
            def after():
                pass
        "}
    };
    let body = formatdoc! {"
        {call}    d1()
            d2()
            d3()
    ", call = "    reviewed()\n"};
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "app.py",
        [&file(false, ""), &file(false, &body), &file(true, &body)],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "reviewed")?));

    // An approved deletion at the end of `main`'s block.
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "app.py",
        [
            &file(false, "    obsolete()\n"),
            &file(false, ""),
            &file(true, ""),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "obsolete")?));
    Ok(())
}

/// An approved setting moved with its context into another TOML table, or its table moved
/// under another `[[job]]`, and an approved pair moved into a sibling JSON object need review.
#[test]
fn approved_data_moved_into_another_table_or_object_needs_review() -> eyre::Result<()> {
    let settings = |value: &str| {
        formatdoc! {"
            c1 = 1
            c2 = 2
            c3 = 3
            {value}d1 = 5
            d2 = 6
            d3 = 7
        "}
    };
    let tables = |first: &str, second: &str| {
        formatdoc! {"
            [one]
            {first}
            [two]
            {second}"}
    };
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "config.toml",
        [
            &tables(&settings(""), "other = 8\n"),
            &tables(&settings("reviewed = 4\n"), "other = 8\n"),
            &tables("other = 8\n", &settings("reviewed = 4\n")),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "reviewed")?));

    // The `[[job]]` that owns `[job.config]` changes when another moves above it.
    let jobs = |value: &str, new_first: bool| {
        let old = indoc! {r#"
            [[job]]
            name = "old"
        "#};
        let new = indoc! {r#"
            [[job]]
            name = "new"
        "#};
        let config = formatdoc! {"
            [job.config]
            {settings}", settings = settings(value)};
        if new_first {
            [old, new, &config].join("\n")
        } else {
            [old, &config, new].join("\n")
        }
    };
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "jobs.toml",
        [
            &jobs("", false),
            &jobs("reviewed = 4\n", false),
            &jobs("reviewed = 4\n", true),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "reviewed")?));

    let objects = |first: &str, second: &str| {
        formatdoc! {r#"
            {{
              "one": {{
            {first}  }},
              "two": {{
            {second}  }}
            }}
        "#}
    };
    let pairs = |value: &str| {
        formatdoc! {r#"
                "c1": 1,
                "c2": 2,
                "c3": 3,
            {value}    "d1": 5,
                "d2": 6,
                "d3": 7
        "#}
    };
    let line = |text: &str| format!("    {text}\n");
    let (other, reviewed) = (line(r#""other": 8"#), line(r#""reviewed": 4,"#));
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "data.json",
        [
            &objects(&pairs(""), &other),
            &objects(&pairs(&reviewed), &other),
            &objects(&other, &pairs(&reviewed)),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "reviewed")?));
    Ok(())
}

/// What names or guards approved code more than three lines away needs it reviewed again when
/// it changes: swapped block labels a `break` leaves, a renamed parameter the code calls, and an
/// earlier Python `elif` that wins before the approved branch.
#[test]
fn approved_code_whose_labels_parameters_or_branches_change_needs_review() -> eyre::Result<()> {
    let labels = |outer: &str, inner: &str, call: &str| {
        formatdoc! {"
            fn main() {{
                '{outer}: {{
                    '{inner}: {{
                        c1();
                        c2();
                        c3();
            {call}            d1();
                        d2();
                        d3();
                    }}
                }}
            }}
        "}
    };
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "src/lib.rs",
        [
            &labels("outer", "inner", ""),
            &labels("outer", "inner", "            break 'outer;\n"),
            &labels("inner", "outer", "            break 'outer;\n"),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "break")?));

    let parameter = |name: &str, call: &str| {
        formatdoc! {"
            function main(
              {name},
            ) {{
              c1();
              c2();
              c3();
            {call}  d1();
              d2();
              d3();
            }}
        "}
    };
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "app.js",
        [
            &parameter("target", ""),
            &parameter("target", "  target();\n"),
            &parameter("other", "  target();\n"),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "target()")?));

    let branches = |earlier: &str, call: &str| {
        formatdoc! {"
            def main(value):
                if value == 1:
                    first()
            {earlier}    elif value == 2:
                    c1()
                    c2()
                    c3()
            {call}        d1()
                    d2()
                    d3()
        "}
    };
    let winner = "    elif value > 0: winner()\n";
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(
        &repo,
        "app.py",
        [
            &branches("", ""),
            &branches("", "        reviewed()\n"),
            &branches(winner, "        reviewed()\n"),
        ],
    )?;
    assert!(!is_reviewed(state_of(&review, second, "reviewed")?));
    Ok(())
}

/// A parse error that breaks the constructs around approved code before it, as a function
/// header half written above it or a string left open above it in its block, reopens the code;
/// one after it, or inside another function, leaves the mark alone, as an agent's edit in
/// progress elsewhere in the file would.
#[test]
fn a_parse_error_reopens_only_the_code_it_reaches() -> eyre::Result<()> {
    let main = |call: &str, open: &str| {
        formatdoc! {"
            function main() {{
            {open}  c1();
              c2();
              c3();
            {call}  d1();
              d2();
              d3();
            }}
        "}
    };
    let reviewed = main("  reviewed();\n", "");
    let broken = "function broken( {\n";
    let other = indoc! {"
        function other() {
          x(;
        }
    "};
    for (head, reopens) in [
        (format!("{reviewed}{broken}"), false),
        (format!("{other}{reviewed}"), false),
        (format!("{broken}{reviewed}"), true),
        (main("  reviewed();\n", "  'abc\n"), true),
    ] {
        let repo = TestRepo::new()?;
        let (review, second) = approved_then(&repo, "app.js", [&main("", ""), &reviewed, &head])?;
        assert_eq!(
            !is_reviewed(state_of(&review, second, "reviewed")?),
            reopens,
            "{head}"
        );
    }
    Ok(())
}

/// `text` with the whole lines `lines` inserted before its first line that contains `before`.
fn inserted(text: &str, before: &str, lines: &str) -> String {
    let at = text
        .split_inclusive('\n')
        .take_while(|line| !line.contains(before))
        .map(str::len)
        .sum();
    let (head, tail) = text.split_at(at);
    format!("{head}{lines}{tail}")
}

/// Lines inserted inside an approved re-indent leave only themselves to review where they are
/// complete statements of the block the code around them stays in, even when the removed
/// guard's insertion point lies in their context; they reopen the code around them where they
/// can put it in another scope or nothing tells where they were inserted.
#[test]
fn a_split_by_inserted_lines_carries_only_where_they_leave_the_code_in_place() -> eyre::Result<()> {
    let audit = "  audit();\n";
    let carried = [
        // An ordinary call in the same block, and one within the removed guard's context.
        inserted(REINDENTED, "a4();", audit),
        inserted(REINDENTED, "a2();", audit),
    ];
    for later in carried {
        let repo = TestRepo::new()?;
        let review = approved_reindent(&repo)?;
        repo.write("app.js", &later)?;
        repo.commit("insert a call")?;
        let second = refresh(&review)?;
        assert_that!(
            open_units(&review, second)?,
            elements_are![eq(audit)],
            "{later}"
        );
    }
    let reopened = [
        // Three calls wrapped in a nested function: two places, so no one cut.
        inserted(
            &inserted(REINDENTED, "a3();", "  function later() {\n"),
            "a6();",
            "  }\n",
        ),
        // A function closed and another opened between two calls: one cut, but the calls
        // after it now run in the other function.
        inserted(
            REINDENTED,
            "a4();",
            indoc! {"
              fallback();
            }

            function extracted() {
        "},
        ),
        // A parse error.
        inserted(REINDENTED, "a4();", "  audit(;\n"),
        // A distant edit beside the insertion, an accepted limit: no image of every line.
        inserted(REINDENTED, "a4();", audit).replace("const mode = 1;", "const mode = 2;"),
    ];
    for later in reopened {
        let repo = TestRepo::new()?;
        let review = approved_reindent(&repo)?;
        repo.write("app.js", &later)?;
        repo.commit("insert lines")?;
        let second = refresh(&review)?;
        let open = open_units(&review, second)?;
        for call in ["a1();", "a5();"] {
            assert!(
                open.iter().any(|added| added.contains(call)),
                "{call} needs review after {later}: {open:?}"
            );
        }
    }
    Ok(())
}

/// Approves revision `revision`'s units that need review, as a reviewer who reviews only what
/// changed would.
fn approve_open(review: &Review, revision: RevisionNumber) -> eyre::Result<()> {
    let history = review.history()?;
    let open: Vec<_> = summaries(&history, revision)?
        .into_iter()
        .filter(|unit| !is_reviewed(unit.state))
        .map(|unit| unit.id)
        .collect();
    review.mark(&history.view(revision)?, &open, MarkVerdict::Accepted)?;
    Ok(())
}

/// A dialog whose children `children` are indented by `by`.
fn dialog(children: &str, by: &str) -> String {
    formatdoc! {"
        export function Dialog({{ saving, save, close }}) {{
          return (
            <Frame>
        {children}    </Frame>
          );
        }}
    ", children = indent(children, by)}
}

/// The children of [`dialog`], with the hint's call on several lines.
const CHILDREN: &str = indoc! {r#"
    <Title text="Save changes" />
    <Body
      kind="primary"
      style={{
        margin: 0,
      }}
      onClick={save}
    ></Body>
    <Hint
      text={describe(
        saving
      )}
    />
    <Footer close={close} />
    <Close onClick={close} />
    <Spacer />
"#};

/// A JSX attribute with the comment that explains it.
const ATTRIBUTE: &str = indoc! {"
    // Keeps the dialog open
    // while saving.
    disabled={saving}
"};

/// [`CHILDREN`] with the hint's call joined onto one line.
fn joined() -> String {
    CHILDREN.replace(
        indoc! {"
            text={describe(
                saving
              )}
        "},
        "text={describe(saving)}\n",
    )
}

/// A review of a dialog whose wrapper element was dropped and its children dedented, approved
/// whole, with the dialog's approved head.
fn approved_dialog(repo: &TestRepo) -> eyre::Result<(Review, String)> {
    let wrapped = formatdoc! {"
        <Wrapper>
        {children}</Wrapper>
    ", children = indent(CHILDREN, "  ")};
    repo.write("dialog.jsx", &dialog(&wrapped, "      "))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let approved = dialog(CHILDREN, "      ");
    repo.write("dialog.jsx", &approved)?;
    repo.commit("drop the wrapper")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;
    Ok((review, approved))
}

/// The real case of #242: a reviewer approves a dedented run of JSX, then a formatter joins a
/// call inside it, which only that call's approval follows, then three lines inserted inside
/// it, an attribute and its comment, leave only themselves to review, whether the removed
/// wrapper's insertion point or the joined call lies in their context.
/// Where formatting-only changes are approved automatically, the joined call stays reviewed
/// without its approval.
#[test]
fn lines_inserted_inside_an_approved_reindent_leave_only_themselves_to_review() -> eyre::Result<()>
{
    let attribute = indent(ATTRIBUTE, "        ");
    for (before, approve) in [("kind=", true), ("></Body>", true), ("kind=", false)] {
        let repo = TestRepo::new()?;
        let (review, approved) = approved_dialog(&repo)?;
        let formatted = dialog(&joined(), "      ");
        assert_ne!(formatted, approved);
        repo.write("dialog.jsx", &formatted)?;
        repo.commit("join a call")?;
        let second = refresh(&review)?;
        assert_that!(
            open_units(&review, second)?,
            elements_are![contains_substring("describe(saving)")]
        );
        if approve {
            approve_open(&review, second)?;
        }

        // The attribute goes in the body's tag, after its first line or before its end.
        let later = inserted(&formatted, before, &attribute);
        repo.write("dialog.jsx", &later)?;
        repo.commit("add an attribute")?;
        let third = refresh(&review)?;
        if approve {
            assert_that!(
                open_units(&review, third)?,
                elements_are![eq(&attribute)],
                "{later}"
            );
        } else {
            let history = review.history()?;
            let units = summaries(&history, third)?;
            let call = find(&units, "describe(saving)")?.id;
            let automatic = ReviewPolicy {
                auto_approve_formatting: true,
                auto_approve_comment_rewraps: false,
            };
            assert_that!(
                history.view_under(third, automatic)?.standing(call)?,
                eq(Standing::Reviewed(Verdict::Accepted))
            );
            let inserted = find(&units, "disabled")?;
            assert_that!(inserted.added, eq(&attribute));
        }
    }
    Ok(())
}

/// Lines inserted in an approved dedented run of JSX that change the code around them reopen
/// it: a line inside an attribute's object, which is no attribute of the tag, and an opening
/// tag that would take the children after it.
#[test]
fn lines_inserted_inside_approved_jsx_that_change_it_need_review() -> eyre::Result<()> {
    for (before, lines) in [
        ("margin: 0", "          padding: 0,\n"),
        ("<Hint", "      <Wrapper>\n"),
    ] {
        let repo = TestRepo::new()?;
        let (review, approved) = approved_dialog(&repo)?;
        let later = inserted(&approved, before, lines);
        repo.write("dialog.jsx", &later)?;
        repo.commit("insert lines")?;
        let second = refresh(&review)?;
        let open = open_units(&review, second)?;
        for retained in ["<Title", "<Footer"] {
            assert!(
                open.iter().any(|added| added.contains(retained)),
                "{retained} needs review after {lines:?}: {open:?}"
            );
        }
    }
    Ok(())
}

/// Statements inserted in the suite an approved dedent stands in leave only themselves to
/// review, even first in the suite, where the suite starts at the inserted statement now.
#[test]
fn statements_inserted_beside_approved_python_leave_only_themselves_to_review() -> eyre::Result<()>
{
    let base = indoc! {"
        def main(enabled):
            prepare()
            if enabled:
                start()
                tick()
                end()
            finish()
    "};
    let dedented = indoc! {"
        def main(enabled):
            prepare()
            start()
            tick()
            end()
            finish()
    "};
    let audit = "    audit()\n";
    for before in ["tick()", "prepare()"] {
        let repo = TestRepo::new()?;
        let later = inserted(dedented, before, audit);
        let (review, second) = approved_then(&repo, "app.py", [base, dedented, &later])?;
        assert_that!(
            open_units(&review, second)?,
            elements_are![eq(audit)],
            "{later}"
        );
    }
    Ok(())
}

/// A statement appended or prepended to a function whose whole body an approved dedent is
/// leaves the dedent approved: the body now reaches past the approved lines, which the
/// insertion proof shows standing where they were.
#[test]
fn a_statement_at_the_edge_of_an_approved_python_body_leaves_it_approved() -> eyre::Result<()> {
    let base = indoc! {"
        def main(enabled):
            if enabled:
                start()
                tick()
                end()
    "};
    let dedented = indoc! {"
        def main(enabled):
            start()
            tick()
            end()
    "};
    let audit = "    audit()\n";
    let appended = format!("{dedented}{audit}");
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(&repo, "app.py", [base, dedented, &appended])?;
    assert_that!(open_units(&review, second)?, elements_are![eq(audit)]);

    // Prepended, the statement takes the removed guard's place, whose removal reopens.
    let prepended = inserted(dedented, "start()", audit);
    let repo = TestRepo::new()?;
    let (review, second) = approved_then(&repo, "app.py", [base, dedented, &prepended])?;
    assert!(
        is_reviewed(state_of(&review, second, "tick()")?),
        "{:?}",
        open_units(&review, second)?
    );
    Ok(())
}

/// A guard inserted between two approved statements, which stay indented as they were, puts
/// the statements after it under the guard: the dedented statements reopen.
#[test]
fn a_guard_inserted_inside_approved_python_needs_review() -> eyre::Result<()> {
    let base = indoc! {"
        def main(enabled):
            with lock:
                if enabled:
                    start()
                    tick()
                    end()
    "};
    let dedented = indoc! {"
        def main(enabled):
            with lock:
                start()
                tick()
                end()
    "};
    let repo = TestRepo::new()?;
    let later = inserted(dedented, "tick()", "    if auditing:\n");
    let (review, second) = approved_then(&repo, "app.py", [base, dedented, &later])?;
    let open = open_units(&review, second)?;
    for call in ["start()", "end()"] {
        assert!(
            open.iter().any(|added| added.contains(call)),
            "{call} needs review: {open:?}"
        );
    }
    Ok(())
}

/// A statement inserted in the Rust block an approved dedent stands in leaves only itself to
/// review, but an attribute inserted above an approved statement, which it now applies to,
/// reopens the dedent.
#[test]
fn lines_inserted_inside_an_approved_rust_dedent() -> eyre::Result<()> {
    let base = indoc! {"
        fn main() {
            setup();
            if enabled() {
                load();
                validate();
                store();
            }
        }
    "};
    let dedented = indoc! {"
        fn main() {
            setup();
            load();
            validate();
            store();
        }
    "};
    let audit = "    audit();\n";
    let repo = TestRepo::new()?;
    let later = inserted(dedented, "validate();", audit);
    let (review, second) = approved_then(&repo, "src/lib.rs", [base, dedented, &later])?;
    assert_that!(open_units(&review, second)?, elements_are![eq(audit)]);

    let repo = TestRepo::new()?;
    let later = inserted(dedented, "validate();", "    #[cfg(test)]\n");
    let (review, second) = approved_then(&repo, "src/lib.rs", [base, dedented, &later])?;
    let open = open_units(&review, second)?;
    for call in ["load();", "validate();"] {
        assert!(
            open.iter().any(|added| added.contains(call)),
            "{call} needs review: {open:?}"
        );
    }
    Ok(())
}

/// Lines inserted where the two heads' lines do not tell one place reopen the code around them:
/// a call repeated beside its copy, and a call between two blank lines where one stood, an
/// accepted limit.
#[test]
fn lines_inserted_at_no_one_place_need_review() -> eyre::Result<()> {
    let repeated = [
        indoc! {"
            function main(enabled) {
              prepare();
              if (enabled) {
                start();
                tick();
                end();
              }
            }
        "},
        indoc! {"
            function main(enabled) {
              prepare();
              start();
              tick();
              end();
            }
        "},
    ];
    let blank = [
        indoc! {"
            function main(enabled) {
              prepare();
              if (enabled) {
                start();
                step();

                finish();
                end();
              }
            }
        "},
        indoc! {"
            function main(enabled) {
              prepare();
              start();
              step();

              finish();
              end();
            }
        "},
    ];
    let reset = indent(
        indoc! {"
            reset();
            tick();
        "},
        "  ",
    );
    for ([base, approved], before, lines) in [
        (repeated, "end();", reset.as_str()),
        (blank, "finish();", "  audit();\n\n"),
    ] {
        let repo = TestRepo::new()?;
        let later = inserted(approved, before, lines);
        let (review, second) = approved_then(&repo, "app.js", [base, approved, &later])?;
        let open = open_units(&review, second)?;
        assert!(
            open.iter().any(|added| added.contains("start();")),
            "the approved calls need review after {lines:?}: {open:?}"
        );
    }
    Ok(())
}

/// Pieces of a reformatted split whose change another function repeats in the same context
/// need review, as a whole unit repeated so does: nothing tells which run is which.
#[test]
fn indistinguishable_pieces_of_a_split_need_review() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let function = |name: &str, body: &str| {
        formatdoc! {"
            function {name}(enabled) {{
              setup();
              setup();
              setup();
            {body}  teardown();
              teardown();
              teardown();
            }}
        "}
    };
    let guarded = indoc! {"
          if (enabled) {
            a1();
            run(
              fast
            );
            b1();
          }
    "};
    let flat = indoc! {"
          a1();
          run(
            fast
          );
          b1();
    "};
    let joined = indoc! {"
          a1();
          run(fast);
          b1();
    "};
    let file = |body: &str| [function("one", body), function("two", body)].join("\n");
    repo.write("app.js", &file(guarded))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("app.js", &file(flat))?;
    repo.commit("drop the guards")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.write("app.js", &file(joined))?;
    repo.commit("join the calls")?;
    let second = refresh(&review)?;
    let open = open_units(&review, second)?;
    for call in ["a1();", "b1();"] {
        assert_that!(
            open.iter().filter(|added| added.contains(call)).count(),
            eq(2),
            "{call}: {open:?}"
        );
    }
    Ok(())
}

/// A note on an unchanged unit follows it to the next revision.
#[test]
fn notes_follow_their_unit() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(6);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let one = base.replace("let value = 1;", "let value = 100;");
    repo.write("src/lib.rs", &one)?;
    repo.commit("one")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    let history = review.history()?;
    let unit = summaries(&history, first)?[0].id;
    review.note(&history.view(first)?, unit, "fine")?;
    repo.write(
        "src/lib.rs",
        &one.replace("let value = 4;", "let value = 400;"),
    )?;
    repo.commit("two")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, second)?;
    let notes = history.view(second)?.notes();
    assert_that!(
        notes[0].attached,
        eq(&NoteAttachment::Unit {
            unit: find(&units, "100")?.id
        })
    );
    Ok(())
}

/// Unit IDs are revision-local: an ID of another revision is rejected.
#[test]
fn unit_ids_of_other_revisions_are_rejected() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(3);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(
        "src/lib.rs",
        &base.replace("let value = 1;", "let value = 100;"),
    )?;
    repo.commit("one")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    repo.write(
        "src/lib.rs",
        &base.replace("let value = 1;", "let value = 101;"),
    )?;
    repo.commit("two")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let old = summaries(&history, first)?[0].id;
    let result = review.mark(&history.view(second)?, &[old], MarkVerdict::Seen);
    assert!(
        matches!(result, Err(review_core::Error::WrongRevision { .. })),
        "{result:?}"
    );
    Ok(())
}

/// Observing A, then B, then a force-push back to A records A again as revision 3: revisions
/// form a chain in observation order, and the current revision is the last one.
#[test]
fn force_push_back_to_earlier_head_is_a_new_revision() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(4);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(
        "src/lib.rs",
        &base.replace("let value = 1;", "let value = 10;"),
    )?;
    let head_a = repo.commit("A")?;
    let review = repo.review()?;
    let first = refresh(&review)?;

    repo.write(
        "src/lib.rs",
        &base.replace("let value = 2;", "let value = 20;"),
    )?;
    repo.commit("B")?;
    let second = refresh(&review)?;
    mark_all(&review, second, MarkVerdict::Seen)?;

    repo.branch_at("feature", &head_a)?;
    let back = review.refresh()?;
    assert_that!(back.number.get(), eq(3));
    assert!(back.created);
    let history = review.history()?;
    assert_that!(history.current(), some(eq(back.number)));
    let records = history.revisions();
    assert_that!(records[2].head, eq(&records[0].head));
    let view = history.current_view()?;
    // A's edit in f1 is new again: B, the previous revision, did not have it.
    assert_that!(view.status().total.unreviewed(), eq(1));
    assert_that!(
        summaries(&history, first)?[0].unit.kind,
        eq(&summaries(&history, back.number)?[0].unit.kind)
    );

    // Observing the current head again records nothing.
    let again = review.refresh()?;
    assert!(!again.created);
    assert_that!(again.number, eq(back.number));
    Ok(())
}

/// The scenario that motivated the linear chain: X accepted on B, then marked `unseen` after
/// returning to A, then C keeps X. The newer `unseen` wins; with a `flagged` verdict instead, the
/// flag wins over the older acceptance.
#[test]
fn newer_verdict_after_return_is_not_overtaken() -> eyre::Result<()> {
    for (verdict, expected_name) in [
        (MarkVerdict::Unseen, "unseen"),
        (MarkVerdict::Flagged, "flagged"),
    ] {
        let repo = TestRepo::new()?;
        let base = rust_functions(5);
        repo.write("src/lib.rs", &base)?;
        repo.commit("base")?;
        repo.branch_at("feature", "main")?;
        let with_x = base.replace("let value = 1;", "let value = 10;");
        repo.write("src/lib.rs", &with_x)?;
        let head_a = repo.commit("A has X")?;
        let review = repo.review()?;
        refresh(&review)?;

        // B keeps X and adds an unrelated change; X is accepted there.
        repo.write(
            "src/lib.rs",
            &with_x.replace("let value = 3;", "let value = 30;"),
        )?;
        repo.commit("B")?;
        let on_b = refresh(&review)?;
        let history = review.history()?;
        let x_on_b = find(&summaries(&history, on_b)?, "let value = 10;")?.id;
        review.mark(&history.view(on_b)?, &[x_on_b], MarkVerdict::Accepted)?;

        // Back to A, which is a new revision; X gets the newer verdict there.
        repo.branch_at("feature", &head_a)?;
        let back = refresh(&review)?;
        let history = review.history()?;
        let x_back = find(&summaries(&history, back)?, "let value = 10;")?.id;
        review.mark(&history.view(back)?, &[x_back], verdict)?;

        // C keeps X with another unrelated change.
        repo.write(
            "src/lib.rs",
            &with_x.replace("let value = 4;", "let value = 40;"),
        )?;
        repo.commit("C")?;
        let on_c = refresh(&review)?;
        let history = review.history()?;
        let units = summaries(&history, on_c)?;
        let x_on_c = find(&units, "let value = 10;")?;
        assert_that!(
            x_on_c.state.name(),
            eq(expected_name),
            "{verdict:?}: {:?}",
            x_on_c.state
        );
    }
    Ok(())
}

/// Verdicts go only on the current revision; marking an older one is rejected and records
/// nothing, while notes may still go on any revision.
#[test]
fn marking_a_non_current_revision_is_rejected() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(3);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(
        "src/lib.rs",
        &base.replace("let value = 1;", "let value = 10;"),
    )?;
    repo.commit("one")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    let stale = review.history()?;
    repo.write(
        "src/lib.rs",
        &base.replace("let value = 1;", "let value = 11;"),
    )?;
    repo.commit("two")?;
    refresh(&review)?;

    // A view taken before revision 2 existed is rejected too: the check runs under the lock.
    let view = stale.view(first)?;
    let unit = view.unit_ids()[0];
    let result = review.mark(&view, &[unit], MarkVerdict::Seen);
    assert!(
        matches!(result, Err(review_core::Error::NotCurrentRevision { .. })),
        "{result:?}"
    );
    let history = review.history()?;
    let old_view = history.view(first)?;
    assert!(matches!(
        review.mark(&old_view, &[unit], MarkVerdict::Seen),
        Err(review_core::Error::NotCurrentRevision { .. })
    ));
    assert!(!history.view(first)?.state(unit)?.is_reviewed());
    review.note(&old_view, unit, "still allowed")?;
    Ok(())
}

/// A change of only the line ending reopens the unit, and the interdiff keeps the endings.
#[test]
fn line_ending_changes_stay_visible_in_interdiffs() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = format!("{}const LAST: u8 = 0;\n", rust_functions(3));
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let edited = base.replace("LAST: u8 = 0;", "LAST: u8 = 1;");
    repo.write("src/lib.rs", &edited)?;
    repo.commit("edit")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Seen)?;

    let endings = |revision| -> eyre::Result<Vec<(DiffLineKind, LineEnding)>> {
        let history = review.history()?;
        let view = history.view(revision)?;
        let unit = view.unit_ids()[0];
        let interdiff = view
            .interdiff(unit)?
            .ok_or_else(|| eyre::eyre!("no interdiff"))?;
        assert!(
            interdiff
                .head
                .lines
                .iter()
                .all(|line| line.text == "const LAST: u8 = 1;")
        );
        Ok(interdiff
            .head
            .lines
            .iter()
            .map(|line| (line.kind, line.ending))
            .collect())
    };
    repo.write("src/lib.rs", edited.trim_end_matches('\n'))?;
    repo.commit("drop the final newline")?;
    let second = refresh(&review)?;
    assert_that!(
        endings(second)?,
        elements_are![
            eq(&(DiffLineKind::Old, LineEnding::Lf)),
            eq(&(DiffLineKind::New, LineEnding::Missing))
        ]
    );

    repo.write(
        "src/lib.rs",
        &edited.replace("LAST: u8 = 1;\n", "LAST: u8 = 1;\r\n"),
    )?;
    repo.commit("CRLF")?;
    let third = refresh(&review)?;
    assert_that!(
        endings(third)?,
        elements_are![
            eq(&(DiffLineKind::Old, LineEnding::Lf)),
            eq(&(DiffLineKind::New, LineEnding::CrLf))
        ]
    );
    Ok(())
}

/// A flagged chunk that changed shows whole: an unrelated edit never folds the code the reviewer
/// flagged into lines shown as reviewed.
#[test]
fn a_flagged_chunk_that_changed_shows_whole() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let base = rust_functions(4);
    repo.write("src/lib.rs", &base)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(
        "src/lib.rs",
        &base.replace("let value = 2;", "let value = 222;"),
    )?;
    repo.commit("feature")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Flagged)?;
    repo.write(
        "src/lib.rs",
        &base.replace("let value = 2;", "let value = 223;"),
    )?;
    repo.commit("amended")?;
    let second = refresh(&review)?;

    let history = review.history()?;
    let units = summaries(&history, second)?;
    let unit = find(&units, "223")?;
    assert_that!(
        history.view(second)?.since_reviewed(unit.id)?,
        some(eq(SinceReviewed::Whole(Reopened::Flagged)))
    );
    Ok(())
}
