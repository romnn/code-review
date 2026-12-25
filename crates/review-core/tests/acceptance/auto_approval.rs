//! Proven formatting-only units approved automatically: derived per revision from the proof,
//! never written as marks, and always overruled by a mark on the unit's chain.

use color_eyre::eyre;
use googletest::prelude::*;
use indoc::{formatdoc, indoc};
use review_core::analysis::Proof;
use review_core::export::export;
use review_core::{MarkVerdict, ReviewPolicy, Standing, UnitState, Verdict};

use crate::common::{TestRepo, find, mark_all, refresh, summaries};

/// The policy of a front end that approves proven formatting-only units automatically.
const AUTO_APPROVE: ReviewPolicy = ReviewPolicy {
    auto_approve_formatting: true,
    auto_approve_comment_rewraps: false,
};

/// A Rust file whose call re-wraps (proven formatting-only) beside one real edit.
const BEFORE: &str = indoc! {"
    fn main() {
        let total = compute(alpha, beta, gamma);
        let other = 0;
        let limit = 1;
        run(total, limit);
    }
"};
const AFTER: &str = indoc! {"
    fn main() {
        let total = compute(
            alpha,
            beta,
            gamma
        );
        let other = 0;
        let limit = 2;
        run(total, limit);
    }
"};

/// A repository whose `feature` re-wraps a call and makes one real edit, and its review at
/// revision 1.
fn rewrap_and_edit() -> eyre::Result<(TestRepo, review_core::Review)> {
    let repo = TestRepo::new()?;
    repo.write("src/lib.rs", BEFORE)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/lib.rs", AFTER)?;
    repo.commit("re-wrap and edit")?;
    let review = repo.review()?;
    refresh(&review)?;
    Ok((repo, review))
}

/// The re-wrap counts as approved automatically and the edit still needs review, with no mark
/// written for the re-wrap: its recorded state stays new.
#[test]
fn formatting_only_units_count_as_approved_automatically() -> eyre::Result<()> {
    let (_repo, review) = rewrap_and_edit()?;
    let history = review.history()?;
    let view = history.current_view_under(AUTO_APPROVE)?;
    let units = summaries(&history, view.number())?;
    let rewrap = find(&units, "compute(")?;
    let edit = find(&units, "limit = 2")?;

    assert_that!(view.standing(rewrap.id)?, eq(Standing::AutoApproved));
    assert_that!(view.standing(edit.id)?, eq(Standing::Open));
    // Nothing was recorded on the reviewer's behalf.
    assert_that!(rewrap.state, eq(UnitState::New));

    let total = view.status().total;
    assert_that!(total.units, eq(2));
    assert_that!(total.auto_approved, eq(1));
    assert_that!(total.new, eq(1));
    assert_that!(total.unreviewed(), eq(1));
    assert_that!(total.approved(), eq(1));
    Ok(())
}

/// A flag on a formatting-only unit keeps it flagged rather than approved automatically.
#[test]
fn an_explicit_flag_wins() -> eyre::Result<()> {
    let (_repo, review) = rewrap_and_edit()?;
    let history = review.history()?;
    let view = history.current_view_under(AUTO_APPROVE)?;
    let rewrap = find(&summaries(&history, view.number())?, "compute(")?.id;
    review.mark(&view, &[rewrap], MarkVerdict::Flagged)?;

    let history = review.history()?;
    let view = history.current_view_under(AUTO_APPROVE)?;
    assert_that!(
        view.standing(rewrap)?,
        eq(Standing::Reviewed(Verdict::Flagged))
    );
    let total = view.status().total;
    assert_that!(total.flagged, eq(1));
    assert_that!(total.auto_approved, eq(0));
    Ok(())
}

/// An explicit reset makes a formatting-only unit need review again.
#[test]
fn an_explicit_reset_wins() -> eyre::Result<()> {
    let (_repo, review) = rewrap_and_edit()?;
    let history = review.history()?;
    let view = history.current_view_under(AUTO_APPROVE)?;
    let rewrap = find(&summaries(&history, view.number())?, "compute(")?.id;
    review.mark(&view, &[rewrap], MarkVerdict::Unseen)?;

    let history = review.history()?;
    let view = history.current_view_under(AUTO_APPROVE)?;
    assert_that!(view.standing(rewrap)?, eq(Standing::Open));
    let total = view.status().total;
    assert_that!(total.new, eq(2));
    assert_that!(total.auto_approved, eq(0));
    Ok(())
}

/// Turning the policy off makes every unit need a mark, and a view built without a policy,
/// as an embedder that never opted in builds it, decides by marks alone.
#[test]
fn the_policy_can_turn_it_off() -> eyre::Result<()> {
    let (_repo, review) = rewrap_and_edit()?;
    let history = review.history()?;
    let marks_only = history.current_view_under(ReviewPolicy::MARKS_ONLY)?;
    let rewrap = find(&summaries(&history, marks_only.number())?, "compute(")?.id;
    for view in [marks_only, history.current_view()?] {
        assert_that!(view.policy(), eq(ReviewPolicy::MARKS_ONLY));
        assert_that!(view.standing(rewrap)?, eq(Standing::Open));
        let total = view.status().total;
        assert_that!(total.new, eq(2));
        assert_that!(total.auto_approved, eq(0));
    }
    // Walkthrough progress and next-open navigation, as an embedder that never opted in reads
    // them, count the re-wrap as open too.
    let view = history.current_view()?;
    let partition = review_core::walkthrough::partition(&view);
    let reviewed: usize = partition
        .progress(&view)
        .iter()
        .map(|step| step.reviewed)
        .sum();
    assert_that!(reviewed, eq(0));
    let mut open = Vec::new();
    let mut from = None;
    while let Some(next) = partition.next_unreviewed(&view, from) {
        if open.contains(&next) {
            break;
        }
        open.push(next);
        from = Some(next);
    }
    assert_that!(open, contains(eq(&rewrap)));
    Ok(())
}

/// A whitespace change the proof cannot show equivalent, such as dedenting a Python statement
/// out of its block, is never approved automatically.
#[test]
fn unproven_whitespace_changes_are_not_approved() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write(
        "main.py",
        indoc! {"
            if ready:
                start()
                finish()
        "},
    )?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(
        "main.py",
        indoc! {"
            if ready:
                start()
            finish()
        "},
    )?;
    repo.commit("dedent")?;
    let review = repo.review()?;
    refresh(&review)?;
    let history = review.history()?;
    let view = history.current_view_under(AUTO_APPROVE)?;
    let units = summaries(&history, view.number())?;
    let dedent = find(&units, "finish()")?;
    // The chunk changes only whitespace, but that is not proven to mean the same.
    assert!(
        dedent
            .unit
            .chunk()
            .is_some_and(|chunk| chunk.whitespace_only)
    );
    assert!(!dedent.unit.formatting_only());
    assert_that!(view.standing(dedent.id)?, eq(Standing::Open));
    assert_that!(view.status().total.auto_approved, eq(0));
    Ok(())
}

/// Automatic approval is decided again in every revision from that revision's proof: once a
/// push turns the re-wrap into a real edit, it needs review, since no mark was ever carried.
#[test]
fn a_revision_without_the_proof_needs_review() -> eyre::Result<()> {
    let (repo, review) = rewrap_and_edit()?;
    let first = review
        .history()?
        .current()
        .ok_or_else(|| eyre::eyre!("a revision"))?;

    repo.write(
        "src/lib.rs",
        &AFTER.replace("        beta,\n", "        delta,\n"),
    )?;
    repo.commit("edit inside the re-wrap")?;
    let second = refresh(&review)?;
    assert_that!(second, not(eq(first)));

    let history = review.history()?;
    let view = history.view_under(second, AUTO_APPROVE)?;
    let units = summaries(&history, second)?;
    let rewrap = find(&units, "delta")?;
    assert!(!rewrap.unit.formatting_only());
    assert_that!(view.standing(rewrap.id)?, eq(Standing::Open));
    assert_that!(view.status().total.auto_approved, eq(0));
    // The first revision still reads as it did.
    assert_that!(
        history
            .view_under(first, AUTO_APPROVE)?
            .status()
            .total
            .auto_approved,
        eq(1)
    );
    Ok(())
}

/// A Rust file before a feature, and with the feature's call wrapped, which a later commit
/// joins onto one line.
const BEFORE_CALL: &str = indoc! {"
    fn main() {
        let other = 0;
        finish(other);
    }

    fn tail() {
        let unrelated = 1;
    }
"};
const WRAPPED_CALL: &str = indoc! {"
        let total = compute(alpha,
            beta);
"};
const JOINED_CALL: &str = indoc! {"
        let total = compute(alpha, beta);
"};

/// `BEFORE_CALL` with `call` inserted after its first statement.
fn with_call(call: &str) -> String {
    BEFORE_CALL.replace(
        "    finish(other);\n",
        &format!("{call}    finish(other);\n"),
    )
}

/// A review of a feature that adds a wrapped call, marked `verdict`.
fn reviewed_call(verdict: MarkVerdict) -> eyre::Result<(TestRepo, review_core::Review)> {
    let repo = TestRepo::new()?;
    repo.write("src/main.rs", BEFORE_CALL)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/main.rs", &with_call(WRAPPED_CALL))?;
    repo.commit("add a call")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, verdict)?;
    Ok((repo, review))
}

/// Where the latest revision's one unit stands under each policy.
fn standings(review: &review_core::Review) -> eyre::Result<(Standing, Standing, UnitState)> {
    let history = review.history()?;
    let latest = history
        .current()
        .ok_or_else(|| eyre::eyre!("no revision"))?;
    let units = summaries(&history, latest)?;
    let unit = find(&units, "compute")?.id;
    Ok((
        history.view_under(latest, AUTO_APPROVE)?.standing(unit)?,
        history.view(latest)?.standing(unit)?,
        history.view(latest)?.state(unit)?,
    ))
}

/// A change only reformatted since its review counts as reviewed with that review's verdict
/// where formatting-only changes are approved automatically, a flag included, in the export too,
/// and shows what changed where only marks decide; no mark is written for it.
#[test]
fn a_change_reformatted_since_its_review_follows_the_policy() -> eyre::Result<()> {
    for (verdict, reviewed) in [
        (MarkVerdict::Accepted, Verdict::Accepted),
        (MarkVerdict::Flagged, Verdict::Flagged),
    ] {
        let (repo, review) = reviewed_call(verdict)?;
        repo.write("src/main.rs", &with_call(JOINED_CALL))?;
        repo.commit("join the call")?;
        refresh(&review)?;
        let (automatic, marks_only, state) = standings(&review)?;
        assert_that!(automatic, eq(Standing::Reviewed(reviewed)));
        assert_that!(marks_only, eq(Standing::Changed));
        assert!(
            matches!(state, UnitState::ChangedSinceReviewed { .. }),
            "{state:?}"
        );
        let history = review.history()?;
        let exported = |policy| -> eyre::Result<Vec<Option<Verdict>>> {
            let export = export(&history.current_view_under(policy)?, review.key());
            Ok(export.items.iter().map(|item| item.verdict).collect())
        };
        assert_eq!(exported(AUTO_APPROVE)?, [Some(reviewed)]);
        assert_eq!(exported(ReviewPolicy::MARKS_ONLY)?, []);
    }
    Ok(())
}

/// A reformatting after a real edit since the review leaves the edit to review, and an
/// `unseen` mark on a reformatted change makes it need review.
#[test]
fn a_reformatting_never_covers_an_edit_or_an_unseen_mark() -> eyre::Result<()> {
    let (repo, review) = reviewed_call(MarkVerdict::Accepted)?;
    repo.write(
        "src/main.rs",
        &with_call(&WRAPPED_CALL.replace("beta", "gamma")),
    )?;
    repo.commit("edit the call")?;
    refresh(&review)?;
    repo.write(
        "src/main.rs",
        &with_call(&JOINED_CALL.replace("beta", "gamma")),
    )?;
    repo.commit("join the call")?;
    refresh(&review)?;
    assert_that!(standings(&review)?.0, eq(Standing::Changed));

    let (repo, review) = reviewed_call(MarkVerdict::Accepted)?;
    repo.write("src/main.rs", &with_call(JOINED_CALL))?;
    repo.commit("join the call")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let view = history.view(second)?;
    let unit = find(&summaries(&history, second)?, "compute")?.id;
    review.mark(&view, &[unit], MarkVerdict::Unseen)?;
    assert_that!(standings(&review)?.0, eq(Standing::Open));
    Ok(())
}

/// A later commit elsewhere in the file keeps a reformatted change reviewed, but a rebase onto
/// a target that changed the file reopens it: the moved base could make its formatting matter
/// where no change shows it.
#[test]
fn a_reformatted_change_stays_reviewed_until_a_rebase() -> eyre::Result<()> {
    let (repo, review) = reviewed_call(MarkVerdict::Accepted)?;
    let joined = with_call(JOINED_CALL);
    repo.write("src/main.rs", &joined)?;
    repo.commit("join the call")?;
    refresh(&review)?;
    repo.write(
        "src/main.rs",
        &joined.replace("let unrelated = 1;", "let unrelated = 2;"),
    )?;
    repo.commit("edit elsewhere")?;
    refresh(&review)?;
    assert_that!(
        standings(&review)?.0,
        eq(Standing::Reviewed(Verdict::Accepted))
    );

    let (repo, review) = reviewed_call(MarkVerdict::Accepted)?;
    repo.write("src/main.rs", &joined)?;
    repo.commit("join the call")?;
    refresh(&review)?;
    repo.switch("main")?;
    let moved = BEFORE_CALL.replace("let unrelated = 1;", "let unrelated = 3;");
    repo.write("src/main.rs", &moved)?;
    repo.commit("target edits the file")?;
    repo.branch_at("feature", "main")?;
    repo.write(
        "src/main.rs",
        &joined.replace("let unrelated = 1;", "let unrelated = 3;"),
    )?;
    repo.commit("rebased")?;
    refresh(&review)?;
    assert_that!(standings(&review)?.0, eq(Standing::Changed));
    Ok(())
}

/// A reformatting that also removes another base line changes what the change replaces, so it
/// needs review.
#[test]
fn a_reformatting_that_removes_a_base_line_needs_review() -> eyre::Result<()> {
    let (repo, review) = reviewed_call(MarkVerdict::Accepted)?;
    repo.write(
        "src/main.rs",
        &with_call(JOINED_CALL).replace("    let other = 0;\n", ""),
    )?;
    repo.commit("join the call, drop a line")?;
    refresh(&review)?;
    let (automatic, ..) = standings(&review)?;
    assert!(automatic.needs_review(), "{automatic:?}");
    Ok(())
}

/// An approved changelog bullet that a later commit only rewraps, moving a line break to before
/// a parenthesis, counts as reviewed where formatting-only changes are approved automatically,
/// and shows what changed where only marks decide.
#[test]
fn a_rewrapped_markdown_bullet_follows_the_policy() -> eyre::Result<()> {
    let changelog = |bullet: &str| {
        formatdoc! {"
            # Changelog

            ## Unreleased

            {bullet}- Internal: the scenario runner counts failed tool calls.
        "}
    };
    let wrapped = indoc! {"
        - Fix: field-extraction batches now have a time budget too, the base budget of a check
          batch (#1127).
    "};
    let rewrapped = indoc! {"
        - Fix: field-extraction batches now have a time budget too, the base budget of a check batch
          (#1127).
    "};
    let repo = TestRepo::new()?;
    repo.write("CHANGELOG.md", &changelog(""))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("CHANGELOG.md", &changelog(wrapped))?;
    repo.commit("add an entry")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.write("CHANGELOG.md", &changelog(rewrapped))?;
    repo.commit("rewrap the entry")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, second)?;
    let unit = find(&units, "(#1127)")?;
    assert_that!(
        history
            .view_under(second, AUTO_APPROVE)?
            .standing(unit.id)?,
        eq(Standing::Reviewed(Verdict::Accepted))
    );
    assert_that!(
        history.view(second)?.standing(unit.id)?,
        eq(Standing::Changed)
    );
    Ok(())
}

/// A reformatting in a file the feature adds counts as reviewed too, though the file's head
/// entry changes with it.
#[test]
fn a_reformatting_in_an_added_file_follows_the_policy() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write("README.md", "Read me.\n")?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/main.rs", &with_call(WRAPPED_CALL))?;
    repo.commit("add a module")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.write("src/main.rs", &with_call(JOINED_CALL))?;
    repo.commit("join the call")?;
    refresh(&review)?;
    let history = review.history()?;
    let latest = history
        .current()
        .ok_or_else(|| eyre::eyre!("no revision"))?;
    let unit = summaries(&history, latest)?[0].id;
    assert_that!(
        history.view_under(latest, AUTO_APPROVE)?.standing(unit)?,
        eq(Standing::Reviewed(Verdict::Accepted))
    );
    Ok(())
}

/// A reformatting next to an edit of its context needs review: the edit can change what the
/// reformatted lines mean, as it does for an unchanged unit.
#[test]
fn a_reformatting_beside_an_edit_needs_review() -> eyre::Result<()> {
    let (repo, review) = reviewed_call(MarkVerdict::Accepted)?;
    repo.write(
        "src/main.rs",
        &with_call(JOINED_CALL).replace("fn main()", "fn start()"),
    )?;
    repo.commit("join the call, rename the function")?;
    refresh(&review)?;
    let (automatic, ..) = standings(&review)?;
    assert!(automatic.needs_review(), "{automatic:?}");
    Ok(())
}

/// Calls repeated in the same context, both reformatted, need review: nothing tells which
/// reviewed call each one is, as for repeated unchanged units.
#[test]
fn indistinguishable_reformattings_need_review() -> eyre::Result<()> {
    let function = |name: &str, call: &str| {
        formatdoc! {"
            fn {name}() {{
                setup();
                setup();
                setup();
            {call}    finish();
                finish();
                finish();
            }}
        "}
    };
    let file = |call: &str| [function("one", call), function("two", call)].join("\n");
    let repo = TestRepo::new()?;
    repo.write("src/main.rs", &file(""))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/main.rs", &file(WRAPPED_CALL))?;
    repo.commit("add the calls")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.write("src/main.rs", &file(JOINED_CALL))?;
    repo.commit("join the calls")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let view = history.view_under(second, AUTO_APPROVE)?;
    let calls: Vec<Standing> = summaries(&history, second)?
        .iter()
        .filter(|unit| unit.added.contains("compute"))
        .map(|unit| view.standing(unit.id))
        .collect::<Result<_, _>>()?;
    assert_that!(calls, len(eq(2)));
    assert!(
        calls.iter().all(|standing| standing.needs_review()),
        "{calls:?}"
    );
    Ok(())
}

/// A sentence on one line, and rewrapped onto two.
const ONE_LINE: &str = "The fox jumps over the lazy dog and keeps running far away.";
const TWO_LINES: &str = indoc! {"
    The fox jumps over the lazy dog
    and keeps running far away."};

/// Notes whose middle line is `sentence`, inside a fenced block when `fenced`, between lines
/// that keep the fence outside its context.
fn notes(fenced: bool, sentence: &str) -> String {
    let fence = |line: &str| {
        if fenced {
            format!("{line}\n")
        } else {
            String::new()
        }
    };
    formatdoc! {"
        # Notes

        {}pad one
        pad two
        pad three
        pad four
        {sentence}
        pad five
        pad six
        pad seven
        pad eight
        {}",
        fence("```text"),
        fence("```"),
    }
}

/// A sentence the reviewer approved as prose, then rewrapped, needs review once fences that
/// match the target branch come back around it: its moved line break is literal in the code
/// block, though the restored fences are no change to show.
#[test]
fn a_rewrap_needs_review_once_fences_make_it_literal() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write("NOTES.md", &notes(true, "The fox jumps over the dog."))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("NOTES.md", &notes(false, ONE_LINE))?;
    repo.commit("unfence and extend the sentence")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    let standing = |revision| -> eyre::Result<Standing> {
        let history = review.history()?;
        let units = summaries(&history, revision)?;
        let sentence = find(&units, "lazy dog")?.id;
        Ok(history
            .view_under(revision, AUTO_APPROVE)?
            .standing(sentence)?)
    };
    repo.write("NOTES.md", &notes(false, TWO_LINES))?;
    repo.commit("rewrap")?;
    let second = refresh(&review)?;
    assert_that!(standing(second)?, eq(Standing::Reviewed(Verdict::Accepted)));
    repo.write("NOTES.md", &notes(true, TWO_LINES))?;
    repo.commit("fence again")?;
    let third = refresh(&review)?;
    assert!(standing(third)?.needs_review(), "{:?}", standing(third)?);
    Ok(())
}

/// A sentence the reviewer approved inside a code block, whose fences go and which is then
/// rewrapped, needs review: the rewrap is formatting only in prose, not in the block the
/// reviewer read it in.
#[test]
fn a_rewrap_since_fences_went_needs_review() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write("NOTES.md", &notes(true, "The fox jumps over the dog."))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("NOTES.md", &notes(true, ONE_LINE))?;
    repo.commit("extend the sentence")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    repo.write("NOTES.md", &notes(false, ONE_LINE))?;
    repo.commit("unfence")?;
    refresh(&review)?;
    repo.write("NOTES.md", &notes(false, TWO_LINES))?;
    repo.commit("rewrap")?;
    let third = refresh(&review)?;
    let history = review.history()?;
    let sentence = find(&summaries(&history, third)?, "lazy dog")?.id;
    let standing = history
        .view_under(third, AUTO_APPROVE)?
        .standing(sentence)?;
    assert!(standing.needs_review(), "{standing:?}");
    Ok(())
}

/// The same text reformatted in files of two languages counts as reviewed in both: each proof
/// compares the forms of its own language.
#[test]
fn the_same_reformatting_in_two_languages_follows_the_policy() -> eyre::Result<()> {
    let paths = ["notes.md", "run.js"];
    let repo = TestRepo::new()?;
    for path in paths {
        repo.write(path, "start();\n")?;
    }
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    let wrapped = indoc! {"
        start();
        run(alpha,
        beta);
    "};
    for path in paths {
        repo.write(path, wrapped)?;
    }
    repo.commit("add the call twice")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;

    let joined = indoc! {"
        start();
        run(alpha, beta);
    "};
    for path in paths {
        repo.write(path, joined)?;
    }
    repo.commit("join the calls")?;
    let second = refresh(&review)?;
    let history = review.history()?;
    let view = history.view_under(second, AUTO_APPROVE)?;
    let standings: Vec<Standing> = summaries(&history, second)?
        .iter()
        .map(|unit| view.standing(unit.id))
        .collect::<Result<_, _>>()?;
    assert_eq!(standings, [Standing::Reviewed(Verdict::Accepted); 2]);
    Ok(())
}

/// The policy of a front end that also approves rewraps of comments automatically.
const AUTO_APPROVE_REWRAPS: ReviewPolicy = ReviewPolicy {
    auto_approve_formatting: true,
    auto_approve_comment_rewraps: true,
};
const WRAPPED_COMMENT: &str = indoc! {"
        // Each retry waits twice as long as the last one. The scheduler caps
        // the wait at a minute.
"};
const REWRAPPED_COMMENT: &str = indoc! {"
        // Each retry waits twice as long as the last one.
        // The scheduler caps the wait at a minute.
"};

/// Where unit `needle` of the latest revision stands where formatting-only changes are
/// approved automatically, without and with rewraps of comments, and its state.
fn rewrap_standings(
    review: &review_core::Review,
    needle: &str,
) -> eyre::Result<(Standing, Standing, UnitState, Proof)> {
    let history = review.history()?;
    let latest = history
        .current()
        .ok_or_else(|| eyre::eyre!("no revision"))?;
    let units = summaries(&history, latest)?;
    let unit = find(&units, needle)?;
    Ok((
        history
            .view_under(latest, AUTO_APPROVE)?
            .standing(unit.id)?,
        history
            .view_under(latest, AUTO_APPROVE_REWRAPS)?
            .standing(unit.id)?,
        unit.state,
        history.view(latest)?.unit(unit.id)?.proof,
    ))
}

/// A comment only rewrapped against the base is approved automatically only where the policy
/// opts in to rewraps; no mark is written for it.
#[test]
fn a_rewrapped_comment_is_approved_only_by_opting_in() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write("src/main.rs", &with_call(WRAPPED_COMMENT))?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/main.rs", &with_call(REWRAPPED_COMMENT))?;
    repo.commit("rewrap the comment")?;
    let review = repo.review()?;
    refresh(&review)?;
    let (formatting, rewraps, state, proof) = rewrap_standings(&review, "scheduler")?;
    assert_that!(proof, eq(Proof::Rewrap));
    assert_that!(formatting, eq(Standing::Open));
    assert_that!(rewraps, eq(Standing::AutoApproved));
    assert_that!(state, eq(UnitState::New));
    Ok(())
}

/// A comment only rewrapped since its review counts as reviewed with the review's verdict only
/// where the policy opts in to rewraps.
#[test]
fn a_comment_rewrapped_since_review_counts_only_by_opting_in() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write("src/main.rs", BEFORE_CALL)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("src/main.rs", &with_call(WRAPPED_COMMENT))?;
    repo.commit("add a comment")?;
    let review = repo.review()?;
    let first = refresh(&review)?;
    mark_all(&review, first, MarkVerdict::Accepted)?;
    repo.write("src/main.rs", &with_call(REWRAPPED_COMMENT))?;
    repo.commit("rewrap the comment")?;
    refresh(&review)?;
    let (formatting, rewraps, state, _) = rewrap_standings(&review, "scheduler")?;
    assert_that!(formatting, eq(Standing::Changed));
    assert_that!(rewraps, eq(Standing::Reviewed(Verdict::Accepted)));
    assert!(
        matches!(
            state,
            UnitState::ChangedSinceReviewed {
                reformatted: Proof::Rewrap,
                ..
            }
        ),
        "{state:?}"
    );
    Ok(())
}
