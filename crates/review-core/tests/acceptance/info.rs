//! What a review is about: stored at refresh, read back by the front ends.

use color_eyre::eyre::{self, OptionExt as _};
use googletest::prelude::*;
use indoc::indoc;
use review_core::ReviewInfo;
use review_core::demo::{DemoPaths, DemoRequest, fixture_dir, prepare};

use crate::common::{TestRepo, refresh};

/// A range review stores its commits, newest first, with subjects and bodies.
#[test]
fn range_reviews_store_their_commits() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write("a.txt", "one\n")?;
    let base = repo.commit("base")?;
    repo.branch_at("feature", &base)?;
    repo.write("a.txt", "two\n")?;
    repo.commit(indoc! {"
        Change a

        Because two is better."})?;
    repo.write("b.txt", "new\n")?;
    repo.commit("Add b")?;
    let review = repo.review()?;
    assert_that!(review.info()?, none());
    refresh(&review)?;

    let Some(ReviewInfo::Commits { commits }) = review.info()? else {
        eyre::bail!("expected commits");
    };
    let subjects: Vec<&str> = commits
        .iter()
        .map(|commit| commit.subject.as_str())
        .collect();
    assert_that!(subjects, eq(&vec!["Add b", "Change a"]));
    assert_that!(commits[1].body, eq("Because two is better."));
    Ok(())
}

/// A signed commit keeps its ID where the user has `git log` check signatures, whose result git
/// prints above it.
#[test]
fn a_signed_commit_keeps_its_id() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write("a.txt", "one\n")?;
    let base = repo.commit("base")?;
    repo.branch_at("feature", &base)?;
    repo.write("a.txt", "two\n")?;
    repo.commit("Change a")?;
    // No key made this signature, so checking it needs no program and fails.
    let signature = indoc! {"
        gpgsig -----BEGIN SSH SIGNATURE-----
         bm9uZQ==
         -----END SSH SIGNATURE-----"};
    let unsigned = repo.git(&["cat-file", "commit", "HEAD"])?;
    let (header, message) = unsigned
        .split_once("\n\n")
        .ok_or_eyre("a commit has a message")?;
    let scratch = tempfile::tempdir()?;
    let object = scratch.path().join("commit");
    std::fs::write(&object, [header, signature, "", message, ""].join("\n"))?;
    let object = object.display().to_string();
    let signed = repo.git(&["hash-object", "-t", "commit", "-w", &object])?;
    repo.git(&["update-ref", "refs/heads/feature", &signed])?;
    repo.git(&["config", "log.showSignature", "true"])?;

    let review = repo.review()?;
    refresh(&review)?;
    let Some(ReviewInfo::Commits { commits }) = review.info()? else {
        eyre::bail!("expected commits");
    };
    let ids: Vec<&str> = commits.iter().map(|commit| commit.id.as_str()).collect();
    assert_that!(ids, eq(&vec![signed.as_str()]));
    Ok(())
}

/// The demo plays a pull request with a title, a Markdown description and labels.
#[test]
fn the_demo_is_a_pull_request() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let review = prepare(
        &DemoPaths::under(dir.path()),
        &fixture_dir(),
        DemoRequest::Fresh,
    )?;
    let Some(ReviewInfo::PullRequest(pr)) = review.info()? else {
        eyre::bail!("expected a pull request");
    };
    assert_that!(pr.number, eq(128));
    assert!(pr.body.contains("## Summary"));
    assert_that!(pr.labels, len(eq(2)));
    Ok(())
}
