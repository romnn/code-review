//! Carrying review state across revisions.

use color_eyre::eyre;
use googletest::prelude::*;
use indoc::{formatdoc, indoc};
use review_core::analysis::Proof;
use review_core::{
    DiffLineKind, LineEnding, MarkVerdict, NoteAttachment, Reopened, Repo, Review, ReviewPolicy,
    ReviewTarget, ReviewedBaseline, RevisionNumber, SinceReviewed, Standing, UnitState, Verdict,
};

use crate::common::{TestRepo, find, mark_all, refresh, rust_functions, summaries};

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
                "
                    fn f{index}() -> u32 {{
                        log(\"enter\");
                        let value = {index};
                        value
                    }}

                "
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
    repo.write(
        "app.js",
        indoc! {"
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
        "},
    )?;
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

/// Lines inserted inside an approved re-indent reopen its pieces: they can put the pieces in
/// another scope, as here, and no proof shows that they do not.
#[test]
fn a_split_by_inserted_lines_needs_review() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    let review = approved_reindent(&repo)?;
    repo.write(
        "app.js",
        indoc! {"
            const mode = 1;
            const speed = 2;

            function main(enabled) {
              a1();
              a2();
              function later() {
              a3();
              a4();
              a5();
              }
              a6();
              run(
                fast
              );
              b1();
              b2();
              b3();
            }
        "},
    )?;
    repo.commit("wrap three calls")?;
    let second = refresh(&review)?;
    let open = open_units(&review, second)?;
    for call in ["a1();", "a3();", "b1();"] {
        assert!(
            open.iter().any(|added| added.contains(call)),
            "{call} needs review: {open:?}"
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
