//! Navigating from a structural edit of a JSON document to the text hunks that show it.

use std::ops::Range;

use color_eyre::eyre;
use indoc::indoc;
use review_core::structure::{DataEdit, diff_json};
use review_core::{LineBytes, Side};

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

    let removed = lines_of(BEFORE, &removed.bytes);
    let found =
        view.first_unit_touching("settings.json", Side::Base, std::slice::from_ref(&removed));
    let Some((unit, lines)) = found else {
        eyre::bail!("the removal touches no unit");
    };
    assert_eq!(lines, removed);
    let summary = units.iter().find(|summary| summary.id == unit);
    assert!(summary.is_some_and(|summary| summary.removed.contains(r#""port": 8080"#)));

    // The first span a unit changes is the one found; the unchanged line before it is not.
    let replaced = lines_of(AFTER, &replacement.bytes);
    let found = view.first_unit_touching("settings.json", Side::Head, &[0..1, replaced.clone()]);
    let Some((unit, lines)) = found else {
        eyre::bail!("the replacement touches no unit");
    };
    assert_eq!(lines, replaced);
    let summary = units.iter().find(|summary| summary.id == unit);
    assert!(summary.is_some_and(|summary| summary.added.contains(r#""level": "debug""#)));

    let elsewhere = view.first_unit_touching("other.json", Side::Head, &[replaced]);
    assert_eq!(elsewhere, None);
    Ok(())
}

/// A stretch on one line leads first to the chunk that deletes or inserts its text, then, when
/// no chunk does, to the chunk that changes its line for something else, unless only a chunk
/// that changes its text is looked for.
#[test]
fn a_stretch_leads_to_the_hunk_that_changes_its_text() -> eyre::Result<()> {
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
    let summary = |unit| units.iter().find(|summary| summary.id == unit);

    // The value beside `"level"` changed, not the key; the whole line of `"port"` was removed.
    let level = stretch(AFTER, r#""level""#)?;
    let port = stretch(BEFORE, r#""port""#)?;
    let found = view.first_unit_showing(
        "settings.json",
        std::slice::from_ref(&level),
        std::slice::from_ref(&port),
    );
    let Some((unit, side, line)) = found else {
        eyre::bail!("no unit changes the key's text");
    };
    assert_eq!((side, line), (Side::Base, port.line));
    assert!(summary(unit).is_some_and(|summary| summary.removed.contains(r#""port": 8080"#)));

    // With no chunk changing the text, the chunk that changes the line is the one found.
    let found = view.first_unit_showing("settings.json", std::slice::from_ref(&level), &[]);
    let Some((unit, side, line)) = found else {
        eyre::bail!("no unit changes the key's line");
    };
    assert_eq!((side, line), (Side::Head, level.line));
    assert!(summary(unit).is_some_and(|summary| summary.added.contains(r#""level": "debug""#)));
    // Looking only for a chunk that changes the text, a changed line alone leads nowhere.
    let found = view.first_unit_changing("settings.json", std::slice::from_ref(&level), &[]);
    assert_eq!(found, None);

    // A stretch on an unchanged line leads nowhere.
    let format = stretch(AFTER, r#""format""#)?;
    let found = view.first_unit_showing("settings.json", &[format], &[]);
    assert_eq!(found, None);
    Ok(())
}

/// Where the first `needle` is in `text`, as a stretch of its line.
fn stretch(text: &str, needle: &str) -> eyre::Result<LineBytes> {
    let at = text
        .find(needle)
        .ok_or_else(|| eyre::eyre!("no {needle} in the text"))?;
    let start = text[..at].rfind('\n').map_or(0, |newline| newline + 1);
    Ok(LineBytes {
        line: text[..at].matches('\n').count(),
        bytes: at - start..at - start + needle.len(),
    })
}

/// The zero-based lines of `text` that hold a byte of `bytes`.
fn lines_of(text: &str, bytes: &Range<usize>) -> Range<usize> {
    let line = |byte: usize| text[..byte].matches('\n').count();
    line(bytes.start)..line(bytes.end.saturating_sub(1).max(bytes.start)) + 1
}

/// The units of `data.json` changed from `old` to `new`, as the text of their removed and added
/// lines, split into those a data view that shows the edits `visible` accepts shows whole and
/// those only the text shows.
fn units_shown(
    old: &str,
    new: &str,
    visible: fn(&DataEdit) -> bool,
) -> eyre::Result<(Vec<String>, Vec<String>)> {
    let repo = TestRepo::new()?;
    repo.write("data.json", old)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write("data.json", new)?;
    repo.commit("change")?;
    let review = repo.review()?;
    let revision = refresh(&review)?;
    let history = review.history()?;
    let view = history.view(revision)?;
    let units = summaries(&history, revision)?;
    let diff = diff_json(old, new)?;
    let shown = view.units_shown("data.json", old, new, &diff, &|index| {
        diff.edits.get(index).is_some_and(visible)
    });
    let text = |ids: &[review_core::UnitId]| {
        ids.iter()
            .filter_map(|id| units.iter().find(|unit| unit.id == *id))
            .map(|unit| format!("{}=>{}", unit.removed, unit.added))
            .collect()
    };
    assert_eq!(shown.whole.len() + shown.text_only.len(), units.len());
    Ok((text(&shown.whole), text(&shown.text_only)))
}

/// Every edit shows.
fn all(_: &DataEdit) -> bool {
    true
}

/// Every edit shows but the key reorders.
fn no_order(edit: &DataEdit) -> bool {
    !matches!(edit, DataEdit::KeyOrder { .. })
}

/// Every edit shows but the moves.
fn no_moves(edit: &DataEdit) -> bool {
    !matches!(edit, DataEdit::Move { .. })
}

/// A data view that shows every edit shows every unit of a change to values whole: a removed
/// section and an edited value.
#[test]
fn a_data_view_shows_changed_values_whole() -> eyre::Result<()> {
    let (whole, text_only) = units_shown(BEFORE, AFTER, all)?;
    assert!(text_only.is_empty(), "{text_only:?}");
    assert_eq!(whole.len(), 2, "{whole:?}");
    Ok(())
}

/// A changelog whose unreleased entries move into a new release, re-indented, shows whole
/// while its moves show, and leaves the units that move them to the text while they are
/// hidden.
#[test]
fn moved_entries_show_whole_only_while_their_moves_show() -> eyre::Result<()> {
    let old = indoc! {r#"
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
    let new = indoc! {r#"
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
    let (_, text_only) = units_shown(old, new, all)?;
    assert!(text_only.is_empty(), "{text_only:?}");
    let (_, text_only) = units_shown(old, new, no_moves)?;
    assert!(
        text_only
            .iter()
            .any(|unit| unit.contains("The first entry")),
        "{text_only:?}"
    );
    Ok(())
}

/// A key reorder the view hides keeps the unit that reorders open, though edits it shows
/// replace both values on the same line.
#[test]
fn a_hidden_key_reorder_keeps_its_unit_open() -> eyre::Result<()> {
    let old = "{\"a\": 1, \"b\": 2}\n";
    let new = "{\"b\": 20, \"a\": 10}\n";
    let (whole, _) = units_shown(old, new, all)?;
    assert_eq!(whole.len(), 1, "{whole:?}");
    let (whole, text_only) = units_shown(old, new, no_order)?;
    assert!(whole.is_empty(), "{whole:?}");
    assert_eq!(text_only.len(), 1, "{text_only:?}");
    Ok(())
}

/// A change of layout away from every edit the view shows needs the text, and so does a blank
/// line after the document; the edited value beside them shows whole.
#[test]
fn layout_away_from_the_changes_needs_the_text() -> eyre::Result<()> {
    let old = indoc! {r#"
        {
          "list": [1, 2, 3],
          "spacer": 0,
          "value": "old"
        }
    "#};
    let new = indoc! {r#"
        {
          "list": [
            1,
            2,
            3
          ],
          "spacer": 0,
          "value": "new"
        }

    "#};
    let (whole, text_only) = units_shown(old, new, all)?;
    assert!(
        whole.iter().all(|unit| unit.contains("\"value\"")),
        "{whole:?}"
    );
    assert!(
        text_only.iter().any(|unit| unit.contains("[1, 2, 3]")),
        "{text_only:?}"
    );
    assert!(
        text_only.iter().any(|unit| unit.ends_with("=>\n")),
        "{text_only:?}"
    );
    Ok(())
}

/// Values folded away as moves keep open the brackets that wrap them into a new array, which
/// say in the text which values it holds.
#[test]
fn hidden_moves_keep_their_containers_brackets_open() -> eyre::Result<()> {
    let old = indoc! {"
        [
          1,
          2
        ]
    "};
    let new = indoc! {"
        [
          [
          1,
          2
          ]
        ]
    "};
    let diff = diff_json(old, new)?;
    assert!(
        diff.edits
            .iter()
            .any(|edit| matches!(edit, DataEdit::Move { .. })),
        "{:?}",
        diff.edits
    );
    let (_, text_only) = units_shown(old, new, all)?;
    assert!(text_only.is_empty(), "{text_only:?}");
    let (whole, _) = units_shown(old, new, no_moves)?;
    assert!(whole.is_empty(), "{whole:?}");
    Ok(())
}
