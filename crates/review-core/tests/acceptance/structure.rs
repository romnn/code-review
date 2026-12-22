//! Navigating from a structural edit of a JSON, TOML or YAML document to the text hunks that
//! show it, and which of them a data view shows whole.

use std::ops::Range;

use color_eyre::eyre;
use indoc::{formatdoc, indoc};
use review_core::structure::{
    DataEdit, LineStarts, StructuralDiff, diff_json, diff_toml, diff_yaml, rendered,
};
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
    let Some((unit, line)) = found else {
        eyre::bail!("the removal touches no unit");
    };
    assert_eq!(line, removed.start);
    let summary = units.iter().find(|summary| summary.id == unit);
    assert!(summary.is_some_and(|summary| summary.removed.contains(r#""port": 8080"#)));

    // The first span a unit changes is the one found; the unchanged line before it is not.
    let replaced = lines_of(AFTER, &replacement.bytes);
    let found = view.first_unit_touching("settings.json", Side::Head, &[0..1, replaced.clone()]);
    let Some((unit, line)) = found else {
        eyre::bail!("the replacement touches no unit");
    };
    assert_eq!(line, replaced.start);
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
    units_shown_in("data.json", (old, new), &diff_json(old, new)?, visible)
}

/// The units of `data.toml` changed from `old` to `new`, split as [`units_shown`] splits them,
/// for a data view that shows every edit.
fn toml_units_shown(old: &str, new: &str) -> eyre::Result<(Vec<String>, Vec<String>)> {
    toml_units_shown_with(old, new, all)
}

/// The units of `data.toml` changed from `old` to `new`, split as [`units_shown`] splits them,
/// for a data view that shows the edits `visible` accepts.
fn toml_units_shown_with(
    old: &str,
    new: &str,
    visible: fn(&DataEdit) -> bool,
) -> eyre::Result<(Vec<String>, Vec<String>)> {
    units_shown_in("data.toml", (old, new), &diff_toml(old, new)?, visible)
}

/// The units of `data.yaml` changed from `old` to `new`, split as [`units_shown`] splits them,
/// for a data view that shows every edit.
fn yaml_units_shown(old: &str, new: &str) -> eyre::Result<(Vec<String>, Vec<String>)> {
    yaml_units_shown_with(old, new, all)
}

/// The units of `data.yaml` changed from `old` to `new`, split as [`units_shown`] splits them,
/// for a data view that shows the edits `visible` accepts.
fn yaml_units_shown_with(
    old: &str,
    new: &str,
    visible: fn(&DataEdit) -> bool,
) -> eyre::Result<(Vec<String>, Vec<String>)> {
    units_shown_in("data.yaml", (old, new), &diff_yaml(old, new)?, visible)
}

/// The units of the file at `path` changed from `old` to `new`, compared as `diff`, split as
/// [`units_shown`] splits them.
fn units_shown_in(
    path: &str,
    (old, new): (&str, &str),
    diff: &StructuralDiff,
    visible: fn(&DataEdit) -> bool,
) -> eyre::Result<(Vec<String>, Vec<String>)> {
    let repo = TestRepo::new()?;
    repo.write(path, old)?;
    repo.commit("base")?;
    repo.branch_at("feature", "main")?;
    repo.write(path, new)?;
    repo.commit("change")?;
    let review = repo.review()?;
    let revision = refresh(&review)?;
    let history = review.history()?;
    let view = history.view(revision)?;
    let units = summaries(&history, revision)?;
    let shown = view.units_shown(path, old, new, diff, &|index| {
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

/// A data view that shows every edit shows every unit of a change to values whole: a removed
/// section and an edited value.
#[test]
fn a_data_view_shows_changed_values_whole() -> eyre::Result<()> {
    let (whole, text_only) = units_shown(BEFORE, AFTER, all)?;
    assert!(text_only.is_empty(), "{text_only:?}");
    assert_eq!(whole.len(), 2, "{whole:?}");
    Ok(())
}

/// A changelog whose unreleased entries move into a new release, re-indented, shows whole: the
/// units that re-indent the moved entries lie inside the moves, and the emptied array's bracket
/// and the key after it, which the text diff moves, belong to values both versions keep.
#[test]
fn moved_entries_show_whole() -> eyre::Result<()> {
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
    let (whole, text_only) = units_shown(old, new, all)?;
    assert!(text_only.is_empty(), "{text_only:?}");
    assert!(
        whole.iter().any(|unit| unit.contains("The first entry")),
        "{whole:?}"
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
    assert_eq!(whole.len(), 1, "{whole:?}");
    assert!(whole[0].contains(r#""value": "new""#), "{whole:?}");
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

/// A manifest whose dependencies a change edits: one value, beside a comment, and an array.
const MANIFEST: &str = indoc! {r#"
    [package]
    name = "demo"
    version = "0.1.0"

    # Keep these sorted.
    [dependencies]
    serde = "1"
    features = [
      "a", # the first
      "b"
    ]
"#};

/// A TOML data view shows whole the unit of an element added to an inline array with the
/// comma that parts it from the one before, and of a key added to a table declared around
/// another, with its blank line.
#[test]
fn a_toml_data_view_shows_changed_values_whole() -> eyre::Result<()> {
    let inline = MANIFEST.replace(
        r#"serde = "1""#,
        r#"serde = { version = "1", features = ["rc"] }"#,
    );
    let new = inline.replace(r#"["rc"]"#, r#"["rc", "derive"]"#);
    let (whole, text_only) = toml_units_shown(&inline, &new)?;
    assert_eq!(whole.len(), 1, "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");

    let old = indoc! {r#"
        [workspace]
        members = ["a"]

        [patch.crates-io]
        serde = { path = "serde" }

        [workspace.dependencies]
        serde = "1"
    "#};
    let new = formatdoc! {r#"
        {old}
        thiserror = "2"
    "#};
    let (whole, text_only) = toml_units_shown(old, &new)?;
    assert_eq!(whole.len(), 1, "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");
    Ok(())
}

/// A change only the text shows keeps its unit open in a TOML data view, though the data is
/// the same: a trailing comma, a dotted key for a header, a reworded comment, and a trailing
/// comma in a member a key reorder moved, which shows only the order.
#[test]
fn a_toml_change_only_the_text_shows_stays_open() -> eyre::Result<()> {
    let header = indoc! {r#"
        [package]
        name = "demo"
    "#};
    let sorted = indoc! {"
        b = [1]
        a = 2
    "};
    let resorted = indoc! {"
        a = 2
        b = [1]
    "};
    for (old, new) in [
        (MANIFEST, MANIFEST.replace(r#""b""#, r#""b","#)),
        (header, r#"package.name = "demo""#.to_owned()),
        (
            MANIFEST,
            MANIFEST.replace("# Keep these sorted.", "# Keep these in order."),
        ),
        (sorted, resorted.replace("[1]", "[1,]")),
    ] {
        let (whole, text_only) = toml_units_shown(old, &new)?;
        assert!(whole.is_empty(), "{whole:?}");
        assert!(!text_only.is_empty(), "{old:?} -> {new:?}");
    }

    // The reorder alone shows whole: the unit that removes `b` and the one that adds it back.
    let (whole, text_only) = toml_units_shown(sorted, resorted)?;
    assert_eq!(whole.len(), 2, "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");
    Ok(())
}

/// A reworded comment keeps its unit open in a TOML data view even beside a changed element
/// of the array it is in, which the view shows.
#[test]
fn a_toml_comment_beside_a_shown_change_stays_open() -> eyre::Result<()> {
    let new = MANIFEST
        .replace("# the first", "# the one")
        .replace(r#""b""#, r#""c""#);
    let (whole, text_only) = toml_units_shown(MANIFEST, &new)?;
    assert!(whole.is_empty(), "{whole:?}");
    assert_eq!(text_only.len(), 1, "{text_only:?}");
    assert!(text_only[0].contains("# the one"), "{text_only:?}");

    // Without the comment's change, the element's unit shows whole.
    let new = MANIFEST.replace(r#""b""#, r#""c""#);
    let (whole, text_only) = toml_units_shown(MANIFEST, &new)?;
    assert_eq!(whole.len(), 1, "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");

    // A changed comment keeps its unit open even inside a fragment the view shows.
    let old = indoc! {r#"
        [dependencies]
        serde = "1"
    "#};
    let added = indoc! {r#"
        [dependencies]
        serde = "1"
        features = [
          "a",
          "b"
        ]
    "#};
    let (whole, text_only) = toml_units_shown(old, added)?;
    assert_eq!(whole.len(), 1, "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");
    let commented = added.replace(r#""a","#, r#""a", # the first"#);
    let (whole, text_only) = toml_units_shown(old, &commented)?;
    assert!(whole.is_empty(), "{whole:?}");
    assert_eq!(text_only.len(), 1, "{text_only:?}");
    Ok(())
}

/// A key reorder the view hides keeps the hunks of the reordered members open in a TOML data
/// view, though a replacement it shows covers the same bytes.
#[test]
fn a_hidden_toml_key_reorder_keeps_its_hunks_open() -> eyre::Result<()> {
    let old = indoc! {"
        x = 1
        y = 2
    "};
    let new = indoc! {"
        y = 3
        x = 1
    "};
    let (whole, text_only) = toml_units_shown(old, new)?;
    assert!(!whole.is_empty(), "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");
    let (whole, text_only) = toml_units_shown_with(old, new, no_order)?;
    assert!(whole.is_empty(), "{whole:?}");
    assert!(!text_only.is_empty(), "{text_only:?}");
    Ok(())
}

/// A TOML data view shows a comma that must part an added or removed element from the one
/// before it, but never an optional trailing comma, added, removed or left trailing by a
/// removal, in an array or an inline table, which keeps its unit open.
#[test]
fn a_toml_trailing_comma_keeps_its_unit_open() -> eyre::Result<()> {
    for (old, new) in [("x = [1]\n", "x = [1, 2]\n"), ("x = [1, 2]\n", "x = [1]\n")] {
        let (whole, text_only) = toml_units_shown(old, new)?;
        assert_eq!(whole.len(), 1, "{new}: {whole:?}");
        assert!(text_only.is_empty(), "{new}: {text_only:?}");
    }
    for (old, new) in [
        ("x = [1]\n", "x = [2,]\n"),
        ("x = [1]\n", "x = [1, 2,]\n"),
        ("x = [1, 2]\n", "x = [1,]\n"),
        ("x = [1, 2,]\n", "x = [1,]\n"),
        ("t = { a = 1, b = 2 }\n", "t = { a = 1, }\n"),
        ("x = [{ a = 1 }, { a = 2 }]\n", "x = [{ a = 1 },]\n"),
    ] {
        let (whole, text_only) = toml_units_shown(old, new)?;
        assert!(whole.is_empty(), "{new}: {whole:?}");
        assert_eq!(text_only.len(), 1, "{new}: {text_only:?}");
    }
    Ok(())
}

/// A TOML data view leaves to the text a change at the end of a version without a final line
/// break, and one that holds a carriage return, since its rows show neither.
#[test]
fn a_toml_line_ending_keeps_its_unit_open() -> eyre::Result<()> {
    let old = "a = 1\n";
    let (whole, text_only) = toml_units_shown(old, &format!("{old}b = 1\n"))?;
    assert_eq!(whole.len(), 1, "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");

    let crlf = |text: &str| text.replace('\n', "\r\n");
    for (old, new) in [
        (old.to_owned(), format!("{old}b = 1")),
        (crlf(old), crlf(&format!("{old}b = 1\n"))),
    ] {
        let (whole, text_only) = toml_units_shown(&old, &new)?;
        assert!(whole.is_empty(), "{new:?}: {whole:?}");
        assert_eq!(text_only.len(), 1, "{new:?}: {text_only:?}");
    }
    Ok(())
}

/// A TOML data view leaves to the text a change on a line whose comment it does not show.
#[test]
fn a_toml_change_beside_an_unshown_comment_stays_open() -> eyre::Result<()> {
    let old = indoc! {"
        x = [1 # Required for production
        ]
    "};
    let new = old.replace("[1 ", "[1, 2 ");
    let (whole, text_only) = toml_units_shown(old, &new)?;
    assert!(whole.is_empty(), "{whole:?}");
    assert_eq!(text_only.len(), 1, "{text_only:?}");
    Ok(())
}

/// Only the commas that part an array's or an inline table's values count as separators: one
/// inside a string, followed there by a bracket, is part of the string's changed text, which
/// the view shows.
#[test]
fn a_toml_comma_inside_a_string_separates_nothing() -> eyre::Result<()> {
    for (old, new) in [
        ("pattern = '[0-9,]'\n", "pattern = '[0-9A-F,]'\n"),
        (r#"x = ["a,]"]"#, r#"x = ["b,]"]"#),
    ] {
        let (whole, text_only) = toml_units_shown(old, new)?;
        assert_eq!(whole.len(), 1, "{new}: {whole:?}");
        assert!(text_only.is_empty(), "{new}: {text_only:?}");
    }
    Ok(())
}

/// A long changed comment full of commas and hashes stays open, as any changed comment does.
#[test]
fn a_long_changed_comment_stays_open() -> eyre::Result<()> {
    let old = indoc! {"
        a = 1 # one
        b = 2
    "};
    let new = old.replace("# one", &format!("# one{}", ", # ".repeat(5000)));
    let (whole, text_only) = toml_units_shown(old, &new)?;
    assert!(whole.is_empty(), "{whole:?}");
    assert_eq!(text_only.len(), 1, "{} units", text_only.len());
    Ok(())
}

/// A short YAML document: a count, a pinned image and a block sequence of steps with a flow
/// sequence of arguments.
const STEPS: &str = indoc! {"
    replicas: 2
    image: nginx:1.27
    steps:
      - run: serve
        args: [--port]
"};

/// A YAML data view shows a changed value whole, and an element added to a block sequence
/// with its `-` and its indentation, or to a flow sequence with the comma before it.
#[test]
fn a_changed_yaml_value_shows_whole() -> eyre::Result<()> {
    let added = format!("{STEPS}  - run: test\n");
    for new in [
        STEPS.replace("replicas: 2", "replicas: 3"),
        added,
        STEPS.replace("[--port]", r#"[--port, "80"]"#),
    ] {
        let (whole, text_only) = yaml_units_shown(STEPS, &new)?;
        assert_eq!(whole.len(), 1, "{new}: {whole:?}");
        assert!(text_only.is_empty(), "{new}: {text_only:?}");
    }
    Ok(())
}

/// A YAML data view leaves to the text a change on a line with a `#` that may start a comment,
/// since YAML's parser reports none: beside a changed value, and in a block scalar's header,
/// inside the scalar's own fragment, even when the comment itself stays.
#[test]
fn a_yaml_comment_on_a_touched_line_stays_open() -> eyre::Result<()> {
    let pinned = STEPS.replace("nginx:1.27", "nginx:1.27 # pinned");
    let script = indoc! {"
        script: |- # old
          echo
    "};
    for (old, new) in [
        (pinned.clone(), pinned.replace("1.27", "1.28")),
        (script.to_owned(), script.replace("|- # old", ">- # new")),
        (script.to_owned(), script.replace("|-", ">-")),
    ] {
        let (whole, text_only) = yaml_units_shown(&old, &new)?;
        assert!(whole.is_empty(), "{new}: {whole:?}");
        assert_eq!(text_only.len(), 1, "{new}: {text_only:?}");
    }

    // A comment on a line the change leaves alone keeps nothing open.
    let (whole, text_only) =
        yaml_units_shown(&pinned, &pinned.replace("replicas: 2", "replicas: 3"))?;
    assert_eq!(whole.len(), 1, "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");
    Ok(())
}

/// A YAML data view counts whitespace only where its rows show it: a line re-indented outside
/// every changed value's fragment, a blank line added beside an added member, or whitespace
/// that ends a line stays open, while the indentation of a changed value, whose row shows its
/// line from the start, and the line breaks and indentation between added lines count.
#[test]
fn a_yaml_layout_change_outside_a_fragment_stays_open() -> eyre::Result<()> {
    let old = indoc! {"
        spec:
          replicas: 2
          paused: false
    "};
    let reindented = indoc! {"
        spec:
            replicas: 3
            paused: false
    "};
    let (whole, text_only) = yaml_units_shown(old, reindented)?;
    // The text diff gives each re-indented line a unit of its own, as `removed=>added`.
    let unit = |removed: &str, added: &str| {
        formatdoc! {"
            {removed}
            =>{added}
        "}
    };
    assert_eq!(whole, [unit("  replicas: 2", "    replicas: 3")]);
    assert_eq!(text_only, [unit("  paused: false", "    paused: false")]);

    let spaced = indoc! {"
        spec:
          replicas: 2
          paused: false

        status: {}
    "};
    // Spaces that end a line, even inside a block scalar the view shows changed, show in no row.
    let script = indoc! {"
        script: |
          make
          make test
    "};
    for (old, new) in [
        (old, spaced.to_owned()),
        (old, old.replace("replicas: 2", "replicas: 3  ")),
        (script, script.replace("make\n", "make  \n")),
    ] {
        let (whole, text_only) = yaml_units_shown(old, &new)?;
        assert!(whole.is_empty(), "{new}: {whole:?}");
        assert_eq!(text_only.len(), 1, "{new}: {text_only:?}");
    }

    // Without the blank line, the added member shows whole, and so does a changed element
    // beside an added one, though the edit script parts their lines by whitespace alone.
    let env = indoc! {"
        env:
          - name: LOG_LEVEL
            value: info
        command: serve
    "};
    for (old, new) in [
        (old, spaced.replace("\n\n", "\n")),
        (
            env,
            env.replace(
                "value: info\n",
                indoc! {"
                    value: debug
                      - name: CACHE_DIR
                        value: /var/cache
                "},
            ),
        ),
    ] {
        let (whole, text_only) = yaml_units_shown(old, &new)?;
        assert_eq!(whole.len(), 1, "{new}: {whole:?}");
        assert!(text_only.is_empty(), "{new}: {text_only:?}");
    }
    Ok(())
}

/// A YAML key reorder the view hides keeps the hunks of the reordered members open, though a
/// replacement it shows covers the same bytes.
#[test]
fn a_hidden_yaml_key_reorder_keeps_its_hunks_open() -> eyre::Result<()> {
    let old = indoc! {"
        x: 1
        y: 2
    "};
    let new = indoc! {"
        y: 3
        x: 1
    "};
    let (whole, text_only) = yaml_units_shown(old, new)?;
    assert!(!whole.is_empty(), "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");
    let (whole, text_only) = yaml_units_shown_with(old, new, no_order)?;
    assert!(whole.is_empty(), "{whole:?}");
    assert!(!text_only.is_empty(), "{text_only:?}");
    Ok(())
}

/// A YAML data view leaves to the text a change that holds a carriage return or reaches the
/// end of a version without a final line break, since its rows show neither.
#[test]
fn a_yaml_line_ending_keeps_its_unit_open() -> eyre::Result<()> {
    let old = "a: 1\n";
    let (whole, text_only) = yaml_units_shown(old, &format!("{old}b: 1\n"))?;
    assert_eq!(whole.len(), 1, "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");

    let crlf = |text: &str| text.replace('\n', "\r\n");
    for (old, new) in [
        (old.to_owned(), format!("{old}b: 1")),
        (crlf(old), crlf(&format!("{old}b: 1\n"))),
    ] {
        let (whole, text_only) = yaml_units_shown(&old, &new)?;
        assert!(whole.is_empty(), "{new:?}: {whole:?}");
        assert_eq!(text_only.len(), 1, "{new:?}: {text_only:?}");
    }
    Ok(())
}

/// A document's `---` counts only where its document shows whole: an added document shows
/// whole with it, while an added empty document, which holds no data its consumers agree on,
/// and a `---` added before a document that only changed a value inside, stay open.
#[test]
fn a_yaml_document_marker_shows_with_its_document() -> eyre::Result<()> {
    let old = "a: 1\n";
    let added = formatdoc! {"
        {old}---
        b: 2
    "};
    let (whole, text_only) = yaml_units_shown(old, &added)?;
    assert_eq!(whole.len(), 1, "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");

    let marked = indoc! {"
        ---
        a: 2
    "};
    for new in [format!("{old}---\n"), marked.to_owned()] {
        let (whole, text_only) = yaml_units_shown(old, &new)?;
        assert!(whole.is_empty(), "{new:?}: {whole:?}");
        assert_eq!(text_only.len(), 1, "{new:?}: {text_only:?}");
    }
    Ok(())
}

/// A YAML key reorder accounts for its members' lines only where it kept their layout: a
/// reorder alone shows whole, but one that also re-indents the members, which its row never
/// shows, stays open.
#[test]
fn a_yaml_key_reorder_shows_no_reindentation() -> eyre::Result<()> {
    let old = indoc! {"
        outer:
          a: 1
          b: 2
    "};
    let reordered = indoc! {"
        outer:
          b: 2
          a: 1
    "};
    let (whole, text_only) = yaml_units_shown(old, reordered)?;
    assert!(!whole.is_empty(), "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");

    let reindented = indoc! {"
        outer:
            b: 2
            a: 1
    "};
    let (whole, text_only) = yaml_units_shown(old, reindented)?;
    assert!(whole.is_empty(), "{whole:?}");
    assert!(!text_only.is_empty(), "{text_only:?}");
    Ok(())
}

/// A comma that parts an added flow element from the one before it counts only across the
/// line break that ends its line, never across a blank line no row shows.
#[test]
fn a_yaml_flow_comma_covers_no_blank_line() -> eyre::Result<()> {
    let old = "a: [one,two]\n";
    let wrapped = indoc! {"
        a: [one,
          three,two]
    "};
    let (whole, text_only) = yaml_units_shown(old, wrapped)?;
    assert_eq!(whole.len(), 1, "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");

    let spaced = indoc! {"
        a: [one,

          three,two]
    "};
    let (whole, text_only) = yaml_units_shown(old, spaced)?;
    assert!(whole.is_empty(), "{whole:?}");
    assert_eq!(text_only.len(), 1, "{text_only:?}");
    Ok(())
}

/// Spaces that end an added line of a block scalar stay open, though the text diff counts them
/// in one changed stretch with the line's words.
#[test]
fn a_yaml_trailing_space_in_a_changed_stretch_stays_open() -> eyre::Result<()> {
    let old = indoc! {"
        script: |-
          old
    "};
    let new = format!("{old}  new  \n");
    let (whole, text_only) = yaml_units_shown(old, &new)?;
    assert!(whole.is_empty(), "{whole:?}");
    assert_eq!(text_only.len(), 1, "{text_only:?}");
    Ok(())
}

/// Two documents changed side by side between equal ones pair by position, each compared by
/// path; a document marker added between them, which no entry shows, leaves its hunk to the
/// text.
#[test]
fn consecutive_yaml_documents_pair_by_position() -> eyre::Result<()> {
    let old = indoc! {"
        a: 1
        ---
        b: 1
        ---
        c: 1
        ---
        d: 1
    "};
    let new = indoc! {"
        a: 1
        ---
        b: 2
        ...
        ---
        c: 2
        ---
        d: 1
    "};
    let diff = diff_yaml(old, new)?;
    let paths: Vec<String> = diff
        .edits
        .iter()
        .map(|edit| match edit {
            DataEdit::Replace { old, new } => format!("{} -> {}", old.path, new.path),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(paths, ["/1/b -> /1/b", "/2/c -> /2/c"]);
    // Each unit reads as its removed and added lines, `removed=>added`.
    let (whole, text_only) = yaml_units_shown(old, new)?;
    let changed = indoc! {"
        c: 1
        =>c: 2
    "};
    assert_eq!(whole, [changed]);
    let marked = indoc! {"
        b: 1
        =>b: 2
        ...
    "};
    assert_eq!(text_only, [marked]);
    Ok(())
}

/// A flow mapping spread over lines, one member to a line, each line ending with its comma.
const FLOW: &str = indoc! {"
    outer: {
      first: 0,
      a: 1,
      b: 2,
      last: 3 }
"};

/// Two interior lines of a flow mapping swapped whole show whole, since each member's line,
/// its indentation and comma included, reads the same in both versions.
#[test]
fn a_yaml_flow_swap_of_intact_lines_shows_whole() -> eyre::Result<()> {
    let swapped = indoc! {"
        outer: {
          first: 0,
          b: 2,
          a: 1,
          last: 3 }
    "};
    let (whole, text_only) = yaml_units_shown(FLOW, swapped)?;
    assert!(!whole.is_empty(), "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");
    Ok(())
}

/// Swapping two lines of a flow mapping and re-indenting both stays open: the comma that ends
/// the line before them parts no shown value from them, so it claims none of their
/// indentation.
#[test]
fn a_yaml_flow_swap_that_reindents_stays_open() -> eyre::Result<()> {
    let swapped = indoc! {"
        outer: {
          first: 0,
            b: 2,
            a: 1,
          last: 3 }
    "};
    let (whole, text_only) = yaml_units_shown(FLOW, swapped)?;
    assert!(whole.is_empty(), "{whole:?}");
    assert!(!text_only.is_empty(), "{text_only:?}");
    Ok(())
}

/// A kept member whose line ends at its line break claims nothing on the line after it: the
/// re-indented comma that starts that line stays open.
#[test]
fn a_yaml_reorder_claims_no_comma_on_the_next_line() -> eyre::Result<()> {
    let old = indoc! {"
        outer: {
          first: 0
          , a: 1
          , b: 2
          , last: 3 }
    "};
    let new = indoc! {"
        outer: {
          first: 0
            , b: 2
            , a: 1
          , last: 3 }
    "};
    let (whole, text_only) = yaml_units_shown(old, new)?;
    assert!(whole.is_empty(), "{whole:?}");
    assert!(!text_only.is_empty(), "{text_only:?}");
    Ok(())
}

/// A comma changed on a line of its own beside a changed element stays open, moved there or
/// re-indented where it starts the element's line: a replacement claims only the slice its row
/// renders.
#[test]
fn a_yaml_comma_on_a_line_of_its_own_stays_open() -> eyre::Result<()> {
    let trailing = indoc! {"
        a: [one,
          two]
    "};
    let leading = indoc! {"
        a: [one
          , two]
    "};
    let alone = indoc! {"
        a: [one
          ,
          three]
    "};
    let reindented = indoc! {"
        a: [one
            , three]
    "};
    for (old, new) in [(trailing, alone), (leading, reindented)] {
        let (whole, text_only) = yaml_units_shown(old, new)?;
        assert!(whole.is_empty(), "{new}: {whole:?}");
        assert!(!text_only.is_empty(), "{new}: {text_only:?}");
    }
    Ok(())
}

/// A line break added at the end of a version that had none stays open, though the text diff
/// keeps the words before it and gives the break a stretch empty on the old side.
#[test]
fn a_yaml_final_line_break_added_stays_open() -> eyre::Result<()> {
    let (whole, text_only) = yaml_units_shown("a: one tail", "a: two tail\n")?;
    assert!(whole.is_empty(), "{whole:?}");
    assert_eq!(text_only.len(), 1, "{text_only:?}");
    Ok(())
}

/// A value added to or removed from a flow collection on one line shows whole with the comma
/// that parts it from its neighbor and the spaces beside that comma, wherever it stands.
#[test]
fn a_yaml_flow_entry_shows_with_its_comma() -> eyre::Result<()> {
    for (old, new) in [
        ("a: [x, y]\n", "a: [x, m, y]\n"),
        ("a: [x, y]\n", "a: [m, x, y]\n"),
        ("a: [x, y]\n", "a: [y]\n"),
        ("a: [x, m, y]\n", "a: [x, y]\n"),
        ("a: {p: 1, q: 2}\n", "a: {p: 1, r: 3, q: 2}\n"),
    ] {
        let (whole, text_only) = yaml_units_shown(old, new)?;
        assert_eq!(whole.len(), 1, "{new}: {whole:?}");
        assert!(text_only.is_empty(), "{new}: {text_only:?}");
    }
    Ok(())
}

/// A block scalar under `- run: |2-` whose line moved deeper changes what it decodes to; its
/// row shows that line from its start, so approval counts the moved indentation as shown.
#[test]
fn a_yaml_value_changed_by_its_line_shows_whole() -> eyre::Result<()> {
    let old = indoc! {"
        steps:
          - run: |2-
                body
    "};
    let new = indoc! {"
        steps:
            - run: |2-
                body
    "};
    let (whole, text_only) = yaml_units_shown(old, new)?;
    assert_eq!(whole.len(), 1, "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");
    Ok(())
}

/// A comma on a line of its own stays open where it parts a plain scalar in two: the line
/// before the added element ends with no element, so the comma there parts it from none a row
/// shows.
#[test]
fn a_yaml_comma_that_splits_a_scalar_stays_open() -> eyre::Result<()> {
    let old = indoc! {"
        [one
          two,
          end]
    "};
    let new = indoc! {"
        [one
        ,
          two,
          end]
    "};
    let (whole, text_only) = yaml_units_shown(old, new)?;
    assert!(whole.is_empty(), "{whole:?}");
    assert!(!text_only.is_empty(), "{text_only:?}");
    Ok(())
}

/// Two lines of a flow mapping that each start with their comma, swapped whole, show whole:
/// each member's line, its indentation and the comma before it included, reads the same in
/// both versions.
#[test]
fn a_yaml_swap_of_intact_comma_led_lines_shows_whole() -> eyre::Result<()> {
    let old = indoc! {"
        outer: {
          first: 0
          , a: 1
          , b: 2
          , last: 3 }
    "};
    let new = indoc! {"
        outer: {
          first: 0
          , b: 2
          , a: 1
          , last: 3 }
    "};
    let (whole, text_only) = yaml_units_shown(old, new)?;
    assert!(!whole.is_empty(), "{whole:?}");
    assert!(text_only.is_empty(), "{text_only:?}");
    Ok(())
}

/// Thousands of values changed on one line, after a long value, render each as its own
/// fragment; finding where a fragment's line starts takes one search however long the line,
/// so this finishes within the bound `.config/nextest.toml` sets for it.
#[test]
fn thousands_of_values_changed_on_one_yaml_line_render() -> eyre::Result<()> {
    const COUNT: usize = 80_000;
    let line = |value: &str| {
        let items: Vec<String> = (0..COUNT).map(|at| format!("k{at}, {value}{at}")).collect();
        format!("a: [{}, {}]\n", "x".repeat(8_000_000), items.join(", "))
    };
    let (old, new) = (line("v"), line("w"));
    let diff = diff_yaml(&old, &new)?;
    let (old_lines, new_lines) = (LineStarts::of(&old), LineStarts::of(&new));
    let mut replaced = 0;
    for edit in &diff.edits {
        let DataEdit::Replace {
            old: before,
            new: after,
        } = edit
        else {
            eyre::bail!("{edit:?} replaces no value");
        };
        let shown = rendered(
            (&old, &old_lines),
            Some(before),
            (&new, &new_lines),
            Some(after),
        );
        assert_eq!(shown.old, before.fragments);
        assert_eq!(shown.new, after.fragments);
        replaced += 1;
    }
    assert_eq!(replaced, COUNT);
    Ok(())
}
