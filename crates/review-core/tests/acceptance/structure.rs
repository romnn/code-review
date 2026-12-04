//! Navigating from a structural edit of a JSON document to the text hunks that show it.

use color_eyre::eyre;
use indoc::indoc;
use review_core::Side;
use review_core::structure::{DataEdit, diff_json};

use crate::common::{TestRepo, refresh, summaries};

/// A settings file with three sections, of which the change edits one value in the last and
/// removes the first.
const BEFORE: &str = indoc! {r#"
    {
      "network": {
        "port": 8080,
        "host": "localhost"
      },
      "storage": {
        "path": "/var/lib/data"
      },
      "logging": {
        "level": "info",
        "format": "plain"
      }
    }
"#};

const AFTER: &str = indoc! {r#"
    {
      "storage": {
        "path": "/var/lib/data"
      },
      "logging": {
        "level": "debug",
        "format": "plain"
      }
    }
"#};

/// Each structural edit leads to the chunk that changes its lines on its side, and only to it.
#[test]
fn a_structural_edit_leads_to_its_text_hunk() -> eyre::Result<()> {
    let repo = TestRepo::new()?;
    repo.write("settings.json", BEFORE)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("settings.json", AFTER)?;
    repo.commit("change")?;
    let review = repo.review()?;
    let revision = refresh(&review)?;
    let history = review.history()?;
    let view = history.view(revision)?;
    let units = summaries(&history, revision)?;

    let diff = diff_json(BEFORE, AFTER)?;
    let [
        DataEdit::Remove { old: removed },
        DataEdit::Replace {
            new: replacement, ..
        },
    ] = diff.edits.as_slice()
    else {
        eyre::bail!("unexpected edits {:?}", diff.edits);
    };

    let touched = view.units_touching("settings.json", Side::Base, BEFORE, removed.bytes.clone());
    let [unit] = touched.as_slice() else {
        eyre::bail!("the removal touches {touched:?}");
    };
    let summary = units.iter().find(|summary| summary.id == *unit);
    assert!(summary.is_some_and(|summary| summary.removed.contains(r#""port": 8080"#)));

    let touched = view.units_touching(
        "settings.json",
        Side::Head,
        AFTER,
        replacement.bytes.clone(),
    );
    let [unit] = touched.as_slice() else {
        eyre::bail!("the replacement touches {touched:?}");
    };
    let summary = units.iter().find(|summary| summary.id == *unit);
    assert!(summary.is_some_and(|summary| summary.added.contains(r#""level": "debug""#)));

    let elsewhere = view.units_touching("other.json", Side::Head, AFTER, replacement.bytes.clone());
    assert_eq!(elsewhere.len(), 0);
    Ok(())
}
