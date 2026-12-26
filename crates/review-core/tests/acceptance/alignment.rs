//! How a review aligns the lines of a file to cut its chunks: a new review aligns them by code,
//! and a review an earlier version stored keeps aligning them byte for byte, so the marks it
//! recorded still name its chunks.

use color_eyre::eyre;
use googletest::prelude::*;
use indoc::indoc;
use review_core::analysis::Alignment;
use review_core::store::ReviewDir;
use review_core::{Error, MarkVerdict, UnitState, Verdict};

use crate::common::{TestRepo, mark_all, refresh, summaries};

/// A changelog whose unreleased entries move into a new release, one level deeper, with one
/// entry reworded.
const BEFORE: &str = indoc! {r#"
    {
      "unreleased": [
        {
          "title": "The first entry of the release",
          "tag": "feature"
        },
        {
          "title": "The second entry of the release",
          "tag": "fix"
        }
      ],
      "releases": [
        {
          "version": "v0.0.1"
        }
      ]
    }
"#};

const AFTER: &str = indoc! {r#"
    {
      "unreleased": [],
      "releases": [
        {
          "version": "v0.1.0",
          "entries": [
            {
              "title": "The first entry of the release",
              "tag": "feature"
            },
            {
              "title": "The second entry, reworded",
              "tag": "fix"
            }
          ]
        },
        {
          "version": "v0.0.1"
        }
      ]
    }
"#};

/// A repository whose `feature` branch makes the change.
fn changelog() -> eyre::Result<TestRepo> {
    let repo = TestRepo::new()?;
    repo.write("changelog.json", BEFORE)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("changelog.json", AFTER)?;
    repo.commit("release")?;
    Ok(repo)
}

/// A new review keeps the re-indented entries where they are: each run of them is a chunk of
/// its own, only reformatted, and the reworded title is a change of its own.
#[test]
fn a_new_review_aligns_lines_by_code() -> eyre::Result<()> {
    let repo = changelog()?;
    let review = repo.review()?;
    assert_that!(review.alignment(), eq(Alignment::CodePatience));
    let revision = refresh(&review)?;
    let history = review.history()?;
    let units = summaries(&history, revision)?;
    // The first entry is only re-indented: the unit that holds it holds it on both sides and
    // is only reformatted, rather than removing it and adding it anew.
    let first: Vec<_> = units
        .iter()
        .filter(|unit| {
            unit.removed.contains("The first entry") || unit.added.contains("The first entry")
        })
        .collect();
    assert!(!first.is_empty());
    assert!(first.iter().all(|unit| unit.unit.formatting_only()
        && unit.removed.contains("The first entry")
        && unit.added.contains("The first entry")));
    assert!(
        units
            .iter()
            .any(|unit| unit.removed.contains("The second entry of")
                && unit.added.contains("The second entry, reworded"))
    );
    Ok(())
}

/// A review an earlier version stored, whose log records no alignment, keeps cutting its
/// chunks byte for byte when this version opens it, the analyses it cached of the other
/// alignment set aside, so every mark it recorded still lands on the chunk it was made on.
#[test]
fn a_review_an_earlier_version_stored_keeps_its_chunks() -> eyre::Result<()> {
    let repo = changelog()?;
    let review = repo.review()?;
    let revision = refresh(&review)?;
    let dir = ReviewDir::new(repo.data_dir(), review.key());
    let history = review.history()?;
    let revisions = history.revisions();
    let Some(record) = revisions.last() else {
        eyre::bail!("no revision recorded");
    };
    let analysis = dir.analysis(&record.base, &record.head);
    let aligned_by_code = std::fs::read(&analysis)?;
    // The log as an earlier version wrote it: a revision, and no alignment before it.
    let events = dir.events();
    let log = std::fs::read_to_string(&events)?;
    let earlier = without_alignment(&log);
    assert_ne!(earlier, log, "the new review recorded its alignment");
    std::fs::write(&events, earlier)?;

    let review = repo.review()?;
    assert_that!(review.alignment(), eq(Alignment::Bytes));
    let history = review.history()?;
    let units = summaries(&history, revision)?;
    // Byte for byte, the entries leave as one removal and arrive again as one addition.
    assert!(
        units
            .iter()
            .any(|unit| unit.removed.contains("The first entry"))
    );
    assert!(
        units
            .iter()
            .any(|unit| unit.added.contains("The first entry"))
    );
    assert!(units.iter().all(|unit| !unit.unit.formatting_only()));
    mark_all(&review, revision, MarkVerdict::Accepted)?;
    // The cache holds the analysis aligned by code again, which the review must set aside.
    std::fs::write(&analysis, aligned_by_code)?;

    // Opened again, the review still aligns bytes and every mark still holds.
    let review = repo.review()?;
    assert!(!std::fs::read_to_string(&events)?.contains(r#""event":"aligned""#));
    assert_that!(review.alignment(), eq(Alignment::Bytes));
    let history = review.history()?;
    for unit in summaries(&history, revision)? {
        assert!(
            matches!(
                unit.state,
                UnitState::Reviewed {
                    verdict: Verdict::Accepted,
                    ..
                }
            ),
            "{}: {:?}",
            unit.id,
            unit.state
        );
    }
    Ok(())
}

/// A review keeps the alignment its log records, though new ones start with another.
#[test]
fn a_review_keeps_the_alignment_it_recorded() -> eyre::Result<()> {
    let repo = changelog()?;
    let review = repo.review()?;
    refresh(&review)?;
    let events = ReviewDir::new(repo.data_dir(), review.key()).events();
    let log = std::fs::read_to_string(&events)?;
    let earlier = log.replacen(r#""alignment":"code_patience""#, r#""alignment":"code""#, 1);
    assert_ne!(earlier, log);
    std::fs::write(&events, earlier)?;
    assert_that!(repo.review()?.alignment(), eq(Alignment::Code));
    Ok(())
}

/// A log replaced under an open review, as by restoring one an earlier version wrote, is refused
/// rather than read under the alignment of the log the review opened, so no mark is recorded on
/// chunks the log does not cut.
#[test]
fn a_log_replaced_under_an_open_review_is_refused() -> eyre::Result<()> {
    let repo = changelog()?;
    let review = repo.review()?;
    refresh(&review)?;
    let events = ReviewDir::new(repo.data_dir(), review.key()).events();
    let log = std::fs::read_to_string(&events)?;

    let review = repo.review()?;
    assert_that!(review.alignment(), eq(Alignment::CodePatience));
    std::fs::write(&events, without_alignment(&log))?;
    assert!(matches!(review.history(), Err(Error::LogReplaced { .. })));
    Ok(())
}

/// `log` without the record of its alignment, as an earlier version wrote it.
fn without_alignment(log: &str) -> String {
    log.split_inclusive('\n')
        .filter(|record| !record.contains(r#""event":"aligned""#))
        .collect()
}
