//! The readability fixtures of moves and copies: each states the chunks its review cuts, the
//! moves it finds with what acknowledging each marks, how each unit folds, and the rows it shows.
//!
//! A unit reads as its ID, its path, its removed and added lines as one-based start and count,
//! and how it folds; a move as its kind, its two ends and the units acknowledging it marks.

use std::fmt::Write as _;

use indoc::{formatdoc, indoc};
use review_core::{Collapse, RevisionView};

use super::{borrowed, indent, review, rows, shown, spelled};
use crate::config::DiffLayout;
use crate::rows::{Body, Folds, build, present};

/// Each chunk unit of `view`: its ID, path, removed and added lines, and how it folds.
pub(super) fn units(view: &RevisionView<'_>) -> Vec<String> {
    view.unit_ids()
        .into_iter()
        .filter_map(|unit| {
            let chunk = view.unit(unit).ok()?.chunk()?.clone();
            let path = view.file(unit).ok()?.display_path().to_owned();
            let fold = match view.collapse(unit).ok()? {
                None => "shown",
                Some(Collapse::Moved(_)) => "folded as moved",
                Some(Collapse::FormattingOnly) => "reformatting",
                Some(Collapse::Noise(_)) => "noise",
            };
            Some(format!(
                "{unit} {path} -{},{} +{},{} {fold}",
                chunk.old.start + 1,
                chunk.old.len,
                chunk.new.start + 1,
                chunk.new.len
            ))
        })
        .collect()
}

/// Each move of `view`: its kind, its two ends, and what acknowledging it marks.
pub(super) fn moves(view: &RevisionView<'_>) -> Vec<String> {
    view.moves()
        .into_iter()
        .map(|found| {
            let marks = match view.units_covered_by_move(found.id) {
                Ok(units) => format!(
                    "acknowledging marks [{}]",
                    units
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(" ")
                ),
                Err(review_core::Error::MoveHasEdits(_)) => "has edits".to_owned(),
                Err(err) => err.to_string(),
            };
            let (source, target) = (&found.source.location, &found.target.location);
            format!(
                "{:?} {}:{}–{} → {}:{}–{}, {marks}",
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

/// The rows of `units` of `view` in `layout`, spelled out.
fn unit_rows(
    view: RevisionView<'_>,
    units: &[review_core::UnitId],
    layout: DiffLayout,
) -> Vec<String> {
    let folds = Folds {
        layout,
        ..Folds::default()
    };
    spelled(&present(
        build(&crate::rows::Source::Verified(view), units, &folds),
        super::presentation(layout),
    ))
}

/// A Rust function of seven lines that the fixtures move, copy and edit.
const FUNCTION: &str = indoc! {"
    fn moved_function(input: u32) -> u32 {
        let doubled = input * 2;
        let shifted = doubled + 7;
        let masked = shifted & 0xff;
        let scaled = masked * 3;
        scaled - 1
    }
"};

/// A changelog entry as #164's reproduction writes them, with Python's `json.dump(indent=2)`,
/// at `depth` levels of two spaces.
fn changelog_entry(
    index: usize,
    title: Option<&str>,
    description: Option<&str>,
    depth: usize,
) -> String {
    let tag = ["feature", "fix", "improvement"][index % 3];
    let title = title.map_or_else(|| format!("Entry {index} does a thing"), str::to_owned);
    let description = description.map_or_else(
        || format!("Entry {index} explains what changed for the reader in a sentence or two."),
        str::to_owned,
    );
    indent(
        &formatdoc! {r#"
            {{
              "tag": "{tag}",
              "title": {{
                "en": "{title}",
                "de": "Eintrag {index} tut etwas"
              }},
              "description": {{
                "en": "{description}",
                "de": "Eintrag {index} erklärt kurz, was sich geändert hat."
              }}
            }}"#},
        &"  ".repeat(depth),
    )
}

/// `items` as the items of a JSON list, each but the last ending in a comma.
fn json_items(items: &[String]) -> String {
    let last = items.len().saturating_sub(1);
    items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let item = item.trim_end_matches('\n');
            if index < last {
                format!("{item},\n")
            } else {
                format!("{item}\n")
            }
        })
        .collect()
}

/// #164's reproduction: a changelog whose twelve unreleased entries move one level deeper into
/// a new release, two of them reworded and a new one inserted among them.
fn issue_164() -> [String; 2] {
    let older: Vec<String> = (0..4)
        .map(|index| changelog_entry(100 + index, None, None, 4))
        .collect();
    let release = |version: &str, date: &str, entries: &[String]| {
        formatdoc! {r#"
                {{
                  "version": "{version}",
                  "date": "{date}",
                  "entries": [
            {entries}      ]
                }}"#, entries = json_items(entries)}
    };
    let unreleased: Vec<String> = (0..12)
        .map(|index| changelog_entry(index, None, None, 2))
        .collect();
    let old = formatdoc! {r#"
        {{
          "product": "demo",
          "unreleased": [
        {unreleased}  ],
          "releases": [
        {releases}  ]
        }}
    "#,
        unreleased = json_items(&unreleased),
        releases = json_items(&[release("v0.0.5", "2026-11-01", &older)]),
    };
    let mut entries: Vec<String> = (0..12)
        .map(|index| match index {
            2 => changelog_entry(
                index,
                None,
                Some("Entry 2 now explains the change more plainly."),
                4,
            ),
            7 => changelog_entry(index, Some("Entry 7 got a clearer title"), None, 4),
            _ => changelog_entry(index, None, None, 4),
        })
        .collect();
    entries.insert(
        5,
        changelog_entry(50, Some("A new entry in the middle"), None, 4),
    );
    let new = formatdoc! {r#"
        {{
          "product": "demo",
          "unreleased": [],
          "releases": [
        {releases}  ]
        }}
    "#,
        releases = json_items(&[
            release("v0.1.0", "2026-12-04", &entries),
            release("v0.0.5", "2026-11-01", &older),
        ]),
    };
    [old, new]
}

/// ADR 6's wrap: a call wrapped around a constructor, whose fields re-indent with it.
fn adr_6_wrap() -> [&'static str; 2] {
    [
        indoc! {"
            fn reasoning(id: &str, summary: &[&str]) -> ThreadItem {
                ThreadItem::Reasoning(Box::new(ReasoningThreadItem {
                    content: Some(Vec::new()),
                    id: id.to_owned(),
                    summary: Some(summary.iter().map(|&line| line.to_owned()).collect()),
                }))
            }
        "},
        indoc! {"
            fn reasoning(id: &str, summary: &[&str]) -> ThreadItem {
                item(ThreadItemVariant::Reasoning(Box::new(
                    ReasoningThreadItem {
                        content: Some(Vec::new()),
                        id: id.to_owned(),
                        summary: Some(summary.iter().map(|&line| line.to_owned()).collect()),
                    },
                )))
            }
        "},
    ]
}

/// A short changelog entry of four lines, at `depth` levels of two spaces.
fn short_entry(index: usize, title: &str, depth: usize) -> String {
    let tag = ["feature", "fix", "improvement"][index % 3];
    indent(
        &formatdoc! {r#"
            {{
              "tag": "{tag}",
              "title": "{title}"
            }}"#},
        &"  ".repeat(depth),
    )
}

/// Six entries moved from a.json into a release of b.json, one level deeper, with a new entry
/// inserted among them.
fn inserted_entry() -> [[(&'static str, String); 2]; 2] {
    let title = |index: usize| format!("Entry {index} does a thing");
    let moved: Vec<String> = (0..6)
        .map(|index| short_entry(index, &title(index), 2))
        .collect();
    let mut arrived: Vec<String> = (0..6)
        .map(|index| short_entry(index, &title(index), 4))
        .collect();
    arrived.insert(3, short_entry(50, "A new entry in the middle", 4));
    [
        [
            (
                "a.json",
                formatdoc! {r#"
                    {{
                      "product": "demo",
                      "unreleased": [
                    {moved}  ]
                    }}
                "#, moved = json_items(&moved)},
            ),
            (
                "b.json",
                indoc! {r#"
                    {
                      "releases": []
                    }
                "#}
                .to_owned(),
            ),
        ],
        [
            (
                "a.json",
                indoc! {r#"
                    {
                      "product": "demo",
                      "unreleased": []
                    }
                "#}
                .to_owned(),
            ),
            (
                "b.json",
                formatdoc! {r#"
                    {{
                      "releases": [
                        {{
                          "version": "v0.1.0",
                          "entries": [
                    {arrived}      ]
                        }}
                      ]
                    }}
                "#, arrived = json_items(&arrived)},
            ),
        ],
    ]
}

/// A plain-text recipe of fifteen lines moved into another file, one of its lines broken in two
/// and two others joined into one, where no language says a line break means nothing.
fn split_and_merge() -> [[(&'static str, String); 2]; 2] {
    let steps: Vec<String> = (1..=15)
        .map(|step| format!("Step {step}: stir the pot for {step} minutes over a low flame.\n"))
        .collect();
    let mut arrived = steps.clone();
    // Step 4 breaks in two, and steps 10 and 11 join into one.
    arrived[3] = "Step 4: stir the pot for 4 minutes\n".to_owned();
    arrived.insert(4, "over a low flame.\n".to_owned());
    arrived[10] = "Step 10: stir the pot for 10 minutes over a low flame. Step 11: stir the pot for 11 minutes over a low flame.\n".to_owned();
    arrived.remove(11);
    [
        [
            (
                "a.txt",
                formatdoc! {"
                    Ingredients first.
                    {}Serve warm.
                ", steps.concat()},
            ),
            ("b.txt", "Other notes.\n".to_owned()),
        ],
        [
            (
                "a.txt",
                indoc! {"
                    Ingredients first.
                    Serve warm.
                "}
                .to_owned(),
            ),
            (
                "b.txt",
                formatdoc! {"
                    Other notes.
                    {}", arrived.concat()},
            ),
        ],
    ]
}

/// A line of the overlapping blocks' fixture, long enough that three make a move.
fn statement(index: usize) -> String {
    format!("    let value_{index} = compute_value({index}, &inputs, &mut state);\n")
}

/// #164's reproduction: a changelog's entries move one level deeper into a new release, two
/// reworded and one inserted. Aligned by code, the entries stay where they are, re-indented and
/// only reformatted, so there is no move; the restructuring, the two rewordings and the new
/// entry are what is left to review.
#[test]
fn issue_164_reads_as_its_real_edits_and_no_move() {
    let [old, new] = issue_164();
    let (_dir, review) = review(
        &[("changelog.json", old.as_str())],
        &[("changelog.json", new.as_str())],
    );
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        units(&view),
        [
            "u1-0000 changelog.json -3,1 +3,6 shown",
            "u1-0001 changelog.json -4,29 +9,29 reformatting",
            "u1-0002 changelog.json -33,1 +38,1 shown",
            "u1-0003 changelog.json -34,25 +39,25 reformatting",
            "u1-0004 changelog.json -59,0 +64,11 shown",
            "u1-0005 changelog.json -59,25 +75,25 reformatting",
            "u1-0006 changelog.json -84,1 +100,1 shown",
            "u1-0007 changelog.json -85,51 +101,51 reformatting",
            "u1-0008 changelog.json -136,2 +152,2 shown",
        ]
    );
    assert_eq!(moves(&view), [] as [&str; 0]);
    let shown: Vec<review_core::UnitId> = view
        .unit_ids()
        .into_iter()
        .filter(|&unit| view.collapse(unit).unwrap().is_none())
        .collect();
    assert_eq!(
        unit_rows(view, &shown, DiffLayout::Unified),
        [
            r#"~   "unreleased": [[],]"#,
            r#"+   "releases": ["#,
            "+     {",
            r#"+       "version": "v0.1.0","#,
            r#"+       "date": "2026-12-04","#,
            r#"+       "entries": ["#,
            r#"-         "en": "Entry 2 [explains what changed for] the [reader in a sentence or two].","#,
            r#"+             "en": "Entry 2 [now explains] the [change more plainly].","#,
            "+         {",
            r#"+           "tag": "improvement","#,
            r#"+           "title": {"#,
            r#"+             "en": "A new entry in the middle","#,
            r#"+             "de": "Eintrag 50 tut etwas""#,
            "+           },",
            r#"+           "description": {"#,
            r#"+             "en": "Entry 50 explains what changed for the reader in a sentence or two.","#,
            r#"+             "de": "Eintrag 50 erklärt kurz, was sich geändert hat.""#,
            "+           }",
            "+         },",
            r#"-         "en": "Entry 7 [does] a [thing]","#,
            r#"+             "en": "Entry 7 [got] a [clearer title]","#,
            "~       ]",
            "~     [}],",
            r#"-   "releases": ["#,
        ]
    );
}

/// ADR 6's wrap: a call wrapped around a constructor is three units, the call opened, the
/// fields re-indented and only reformatted, and the call closed, which show once in seven rows,
/// and no move.
#[test]
fn adr_6_wrap_shows_once_in_seven_rows() {
    let [old, new] = adr_6_wrap();
    let (_dir, review) = review(&[("item.rs", old)], &[("item.rs", new)]);
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        units(&view),
        [
            "u1-0000 item.rs -2,1 +2,2 shown",
            "u1-0001 item.rs -3,3 +4,3 reformatting",
            "u1-0002 item.rs -6,1 +7,2 shown",
        ]
    );
    assert_eq!(moves(&view), [] as [&str; 0]);
    assert_eq!(
        rows(view, "item.rs", DiffLayout::Unified),
        [
            "~     [item(]ThreadItem[Variant]::Reasoning(Box::new(",
            "~         ReasoningThreadItem {",
            "≈             content: Some(Vec::new()),",
            "≈             id: id.to_owned(),",
            "≈             summary: Some(summary.iter().map(|&line| line.to_owned()).collect()),",
            "~         }[,]",
            "~     [)]))",
        ]
    );
}

/// A list moved into another file, one level deeper, with an entry inserted among its entries
/// is one move with edits, which acknowledging cannot mark: where it arrives, each line shows
/// once and the inserted entry's lines once, as new.
#[test]
fn a_moved_list_with_an_inserted_entry_is_one_move() {
    let [base, head] = inserted_entry();
    let (_dir, review) = review(&borrowed(&base), &borrowed(&head));
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        units(&view),
        [
            "u1-0000 a.json -3,26 +3,1 shown",
            "u1-0001 b.json -2,1 +2,35 shown",
        ]
    );
    assert_eq!(
        moves(&view),
        ["MovedWithEdits a.json:4–28 → b.json:6–34, has edits",]
    );
    assert_eq!(
        rows(view, "a.json", DiffLayout::Unified),
        [
            r#"-   "unreleased": ["#,
            "↗ moved with edits to b.json:6–34",
            r#"+   "unreleased": []"#,
        ]
    );
    assert_eq!(
        rows(view, "b.json", DiffLayout::Unified),
        [
            r#"-   "releases": []"#,
            r#"+   "releases": ["#,
            "+     {",
            r#"+       "version": "v0.1.0","#,
            r#"+       "entries": ["#,
            "↙ moved with edits from a.json:4–28",
            "=         {",
            r#"=           "tag": "feature","#,
            r#"=           "title": "Entry 0 does a thing""#,
            "=         },",
            "=         {",
            r#"=           "tag": "fix","#,
            r#"=           "title": "Entry 1 does a thing""#,
            "=         },",
            "=         {",
            r#"=           "tag": "improvement","#,
            r#"=           "title": "Entry 2 does a thing""#,
            "=         },",
            "=         {",
            r#"=           "tag": ["improvement",]"#,
            r#"<           "title": "A new entry in the middle""#,
            "<         },",
            "<         {",
            r#"=           ["tag": ]"feature","#,
            r#"=           "title": "Entry 3 does a thing""#,
            "=         },",
            "=         {",
            r#"=           "tag": "fix","#,
            r#"=           "title": "Entry 4 does a thing""#,
            "=         },",
            "=         {",
            r#"=           "tag": "improvement","#,
            r#"=           "title": "Entry 5 does a thing""#,
            "=         }",
            "=       ]",
            "+     }",
            "+   ]",
        ]
    );
}

/// Where the list moved with an inserted entry arrives, each line shown once that it kept
/// counts its base line in a.json, the base it leaves, not in the base of b.json it shows in.
#[test]
fn a_move_shown_once_names_the_base_its_lines_leave() {
    let [base, head] = inserted_entry();
    let (_dir, review) = review(&borrowed(&base), &borrowed(&head));
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    let layout = shown(view, "b.json", DiffLayout::Unified);
    let kept: Vec<_> = layout
        .all_rows()
        .into_iter()
        .filter_map(|row| match row.body {
            Body::Code(cell) if cell.moved && cell.head.is_some() && cell.base.is_some() => {
                Some(cell)
            }
            _ => None,
        })
        .collect();
    assert!(!kept.is_empty(), "the move keeps lines it shows once");
    for cell in kept {
        let source = cell.source.expect("a kept line names the base it leaves");
        assert_eq!(source.side.path, "a.json", "{}", cell.code());
        assert_eq!(cell.base, Some(source.line), "{}", cell.code());
    }
}

/// The list moved with an inserted entry, side by side: each kept line faces its old version,
/// and the inserted entry's lines face padding.
#[test]
fn a_moved_list_with_an_inserted_entry_side_by_side() {
    let [base, head] = inserted_entry();
    let (_dir, review) = review(&borrowed(&base), &borrowed(&head));
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        rows(view, "b.json", DiffLayout::SideBySide),
        [
            r#"-   "releases": [] │ +   "releases": ["#,
            "· │ +     {",
            r#"· │ +       "version": "v0.1.0","#,
            r#"· │ +       "entries": ["#,
            "↙ moved with edits from a.json:4–28",
            "=     { │ =         {",
            r#"=       "tag": "feature", │ =           "tag": "feature","#,
            r#"=       "title": "Entry 0 does a thing" │ =           "title": "Entry 0 does a thing""#,
            "=     }, │ =         },",
            "=     { │ =         {",
            r#"=       "tag": "fix", │ =           "tag": "fix","#,
            r#"=       "title": "Entry 1 does a thing" │ =           "title": "Entry 1 does a thing""#,
            "=     }, │ =         },",
            "=     { │ =         {",
            r#"=       "tag": "improvement", │ =           "tag": "improvement","#,
            r#"=       "title": "Entry 2 does a thing" │ =           "title": "Entry 2 does a thing""#,
            "=     }, │ =         },",
            "=     { │ =         {",
            r#"· │ <           "tag": ["improvement",]"#,
            r#"· │ <           "title": "A new entry in the middle""#,
            "· │ <         },",
            "· │ <         {",
            r#">       "tag": "feature", │ <           "tag": "feature","#,
            r#"=       "title": "Entry 3 does a thing" │ =           "title": "Entry 3 does a thing""#,
            "=     }, │ =         },",
            "=     { │ =         {",
            r#"=       "tag": "fix", │ =           "tag": "fix","#,
            r#"=       "title": "Entry 4 does a thing" │ =           "title": "Entry 4 does a thing""#,
            "=     }, │ =         },",
            "=     { │ =         {",
            r#"=       "tag": "improvement", │ =           "tag": "improvement","#,
            r#"=       "title": "Entry 5 does a thing" │ =           "title": "Entry 5 does a thing""#,
            "=     } │ =         }",
            "=   ] │ =       ]",
            "· │ +     }",
            "· │ +   ]",
        ]
    );
}

/// A plain-text block moved with one line broken in two and two lines joined into one keeps
/// both versions of those lines, each with its own line breaks: no language says a line break
/// means nothing there.
#[test]
fn a_moved_split_and_merge_keep_both_versions() {
    let [base, head] = split_and_merge();
    let (_dir, review) = review(&borrowed(&base), &borrowed(&head));
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        units(&view),
        [
            "u1-0000 a.txt -2,15 +2,0 shown",
            "u1-0001 b.txt -2,0 +2,15 shown",
        ]
    );
    assert_eq!(
        moves(&view),
        ["MovedWithEdits a.txt:2–16 → b.txt:2–16, has edits",]
    );
    assert_eq!(
        rows(view, "b.txt", DiffLayout::Unified),
        [
            "↙ moved with edits from a.txt:2–16",
            "= Step 1: stir the pot for 1 minutes over a low flame.",
            "= Step 2: stir the pot for 2 minutes over a low flame.",
            "= Step 3: stir the pot for 3 minutes over a low flame.",
            "> Step 4: stir the pot for 4 minutes over a low flame.",
            "< Step 4: stir the pot for 4 minutes",
            "< over a low flame.",
            "= Step 5: stir the pot for 5 minutes over a low flame.",
            "= Step 6: stir the pot for 6 minutes over a low flame.",
            "= Step 7: stir the pot for 7 minutes over a low flame.",
            "= Step 8: stir the pot for 8 minutes over a low flame.",
            "= Step 9: stir the pot for 9 minutes over a low flame.",
            "> Step 10: stir the pot for 10 minutes over a low flame.",
            "> Step 11: stir the pot for 11 minutes over a low flame.",
            "< Step 10: stir the pot for 10 minutes over a low flame. Step 11: stir the pot for 11 minutes over a low flame.",
            "= Step 12: stir the pot for 12 minutes over a low flame.",
            "= Step 13: stir the pot for 13 minutes over a low flame.",
            "= Step 14: stir the pot for 14 minutes over a low flame.",
            "= Step 15: stir the pot for 15 minutes over a low flame.",
        ]
    );
    assert_eq!(
        rows(view, "b.txt", DiffLayout::SideBySide),
        [
            "↙ moved with edits from a.txt:2–16",
            "= Step 1: stir the pot for 1 minutes over a low flame. │ = Step 1: stir the pot for 1 minutes over a low flame.",
            "= Step 2: stir the pot for 2 minutes over a low flame. │ = Step 2: stir the pot for 2 minutes over a low flame.",
            "= Step 3: stir the pot for 3 minutes over a low flame. │ = Step 3: stir the pot for 3 minutes over a low flame.",
            "> Step 4: stir the pot for 4 minutes over a low flame. │ < Step 4: stir the pot for 4 minutes",
            "· │ < over a low flame.",
            "= Step 5: stir the pot for 5 minutes over a low flame. │ = Step 5: stir the pot for 5 minutes over a low flame.",
            "= Step 6: stir the pot for 6 minutes over a low flame. │ = Step 6: stir the pot for 6 minutes over a low flame.",
            "= Step 7: stir the pot for 7 minutes over a low flame. │ = Step 7: stir the pot for 7 minutes over a low flame.",
            "= Step 8: stir the pot for 8 minutes over a low flame. │ = Step 8: stir the pot for 8 minutes over a low flame.",
            "= Step 9: stir the pot for 9 minutes over a low flame. │ = Step 9: stir the pot for 9 minutes over a low flame.",
            "> Step 10: stir the pot for 10 minutes over a low flame. │ ·",
            "> Step 11: stir the pot for 11 minutes over a low flame. │ < Step 10: stir the pot for 10 minutes over a low flame. Step 11: stir the pot for 11 minutes over a low flame.",
            "= Step 12: stir the pot for 12 minutes over a low flame. │ = Step 12: stir the pot for 12 minutes over a low flame.",
            "= Step 13: stir the pot for 13 minutes over a low flame. │ = Step 13: stir the pot for 13 minutes over a low flame.",
            "= Step 14: stir the pot for 14 minutes over a low flame. │ = Step 14: stir the pot for 14 minutes over a low flame.",
            "= Step 15: stir the pot for 15 minutes over a low flame. │ = Step 15: stir the pot for 15 minutes over a low flame.",
        ]
    );
}

/// Code copied from a file the change leaves alone notes where it came from above its lines,
/// which stay added code to review: the note carries no review state.
#[test]
fn a_copy_from_an_unchanged_file_is_noted() {
    let unchanged = formatdoc! {"
        fn c() {{}}
        {FUNCTION}fn tail() {{}}
    "};
    let base = [
        ("b.rs", "fn b() {}\n".to_owned()),
        ("c.rs", unchanged.clone()),
    ];
    let head = [
        (
            "b.rs",
            formatdoc! {"
            fn b() {{}}
            {FUNCTION}"},
        ),
        ("c.rs", unchanged),
    ];
    let (_dir, review) = review(&borrowed(&base), &borrowed(&head));
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(units(&view), ["u1-0000 b.rs -2,0 +2,7 shown",]);
    assert_eq!(moves(&view), [] as [&str; 0]);
    assert_eq!(
        rows(view, "b.rs", DiffLayout::Unified),
        [
            "↙ copied from c.rs:2–8",
            "+ fn moved_function(input: u32) -> u32 {",
            "+     let doubled = input * 2;",
            "+     let shifted = doubled + 7;",
            "+     let masked = shifted & 0xff;",
            "+     let scaled = masked * 3;",
            "+     scaled - 1",
            "+ }",
        ]
    );
    assert_eq!(
        rows(view, "b.rs", DiffLayout::SideBySide),
        [
            "↙ copied from c.rs:2–8",
            "· │ + fn moved_function(input: u32) -> u32 {",
            "· │ +     let doubled = input * 2;",
            "· │ +     let shifted = doubled + 7;",
            "· │ +     let masked = shifted & 0xff;",
            "· │ +     let scaled = masked * 3;",
            "· │ +     scaled - 1",
            "· │ + }",
        ]
    );
}

/// Code copied from one place to two notes the same origin at both.
#[test]
fn a_copy_to_two_places_is_noted_at_both() {
    let unchanged = formatdoc! {"
        fn c() {{}}
        {FUNCTION}fn tail() {{}}
    "};
    let base = [
        ("a.rs", "fn a() {}\n".to_owned()),
        ("b.rs", "fn b() {}\n".to_owned()),
        ("c.rs", unchanged.clone()),
    ];
    let head = [
        (
            "a.rs",
            formatdoc! {"
            fn a() {{}}
            {FUNCTION}"},
        ),
        (
            "b.rs",
            formatdoc! {"
            fn b() {{}}
            {FUNCTION}"},
        ),
        ("c.rs", unchanged),
    ];
    let (_dir, review) = review(&borrowed(&base), &borrowed(&head));
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        units(&view),
        [
            "u1-0000 a.rs -2,0 +2,7 shown",
            "u1-0001 b.rs -2,0 +2,7 shown",
        ]
    );
    assert_eq!(moves(&view), [] as [&str; 0]);
    assert_eq!(
        rows(view, "a.rs", DiffLayout::Unified),
        [
            "↙ copied from c.rs:2–8",
            "+ fn moved_function(input: u32) -> u32 {",
            "+     let doubled = input * 2;",
            "+     let shifted = doubled + 7;",
            "+     let masked = shifted & 0xff;",
            "+     let scaled = masked * 3;",
            "+     scaled - 1",
            "+ }",
        ]
    );
    assert_eq!(
        rows(view, "b.rs", DiffLayout::Unified),
        [
            "↙ copied from c.rs:2–8",
            "+ fn moved_function(input: u32) -> u32 {",
            "+     let doubled = input * 2;",
            "+     let shifted = doubled + 7;",
            "+     let masked = shifted & 0xff;",
            "+     let scaled = masked * 3;",
            "+     scaled - 1",
            "+ }",
        ]
    );
}

/// A function removed from one file and added to two others has two destinations as well
/// supported, so the component abstains: the removal and both additions show in full, nothing
/// folds, and each addition notes where the base held the code.
#[test]
fn an_ambiguous_component_abstains() {
    let base = [
        (
            "a.rs",
            formatdoc! {"
                fn keep() {{}}
                {FUNCTION}fn tail() {{}}
            "},
        ),
        ("b.rs", "fn b() {}\n".to_owned()),
        ("c.rs", "fn c() {}\n".to_owned()),
    ];
    let head = [
        (
            "a.rs",
            indoc! {"
                fn keep() {}
                fn tail() {}
            "}
            .to_owned(),
        ),
        (
            "b.rs",
            formatdoc! {"
            fn b() {{}}
            {FUNCTION}"},
        ),
        (
            "c.rs",
            formatdoc! {"
            fn c() {{}}
            {FUNCTION}"},
        ),
    ];
    let (_dir, review) = review(&borrowed(&base), &borrowed(&head));
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        units(&view),
        [
            "u1-0000 a.rs -2,7 +2,0 shown",
            "u1-0001 b.rs -2,0 +2,7 shown",
            "u1-0002 c.rs -2,0 +2,7 shown",
        ]
    );
    assert_eq!(moves(&view), [] as [&str; 0]);
    assert_eq!(
        rows(view, "a.rs", DiffLayout::Unified),
        [
            "- fn moved_function(input: u32) -> u32 {",
            "-     let doubled = input * 2;",
            "-     let shifted = doubled + 7;",
            "-     let masked = shifted & 0xff;",
            "-     let scaled = masked * 3;",
            "-     scaled - 1",
            "- }",
        ]
    );
    assert_eq!(
        rows(view, "b.rs", DiffLayout::Unified),
        [
            "↙ copied from a.rs:2–8",
            "+ fn moved_function(input: u32) -> u32 {",
            "+     let doubled = input * 2;",
            "+     let shifted = doubled + 7;",
            "+     let masked = shifted & 0xff;",
            "+     let scaled = masked * 3;",
            "+     scaled - 1",
            "+ }",
        ]
    );
    assert_eq!(
        rows(view, "c.rs", DiffLayout::Unified),
        [
            "↙ copied from a.rs:2–8",
            "+ fn moved_function(input: u32) -> u32 {",
            "+     let doubled = input * 2;",
            "+     let shifted = doubled + 7;",
            "+     let masked = shifted & 0xff;",
            "+     let scaled = masked * 3;",
            "+     scaled - 1",
            "+ }",
        ]
    );
}

/// Three blocks overlap on their removed lines, the first and the second sharing a line and the
/// second and the third another: the first and the third move together, though the second is
/// the longest, each folding the unit it covers, and the second's destination notes where its
/// lines came from.
#[test]
fn overlapping_blocks_let_the_first_and_third_coexist() {
    let lines: Vec<String> = (0..8).map(statement).collect();
    let base = [
        (
            "a.rs",
            formatdoc! {"
                fn keep() {{
                {}}}
            ", lines.concat()},
        ),
        ("b.rs", "fn b() {}\n".to_owned()),
        ("c.rs", "fn c() {}\n".to_owned()),
        ("d.rs", "fn d() {}\n".to_owned()),
    ];
    let head = [
        (
            "a.rs",
            indoc! {"
                fn keep() {
                }
            "}
            .to_owned(),
        ),
        (
            "b.rs",
            formatdoc! {"
                fn b() {{}}
                {}", lines[0..3].concat()},
        ),
        (
            "c.rs",
            formatdoc! {"
                fn c() {{}}
                {}", lines[2..6].concat()},
        ),
        (
            "d.rs",
            formatdoc! {"
                fn d() {{}}
                {}", lines[5..8].concat()},
        ),
    ];
    let (_dir, review) = review(&borrowed(&base), &borrowed(&head));
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        units(&view),
        [
            "u1-0000 a.rs -2,8 +2,0 shown",
            "u1-0001 b.rs -2,0 +2,3 folded as moved",
            "u1-0002 c.rs -2,0 +2,4 shown",
            "u1-0003 d.rs -2,0 +2,3 folded as moved",
        ]
    );
    assert_eq!(
        moves(&view),
        [
            "Moved a.rs:2–4 → b.rs:2–4, acknowledging marks [u1-0001]",
            "Moved a.rs:7–9 → d.rs:2–4, acknowledging marks [u1-0003]",
        ]
    );
    assert_eq!(
        rows(view, "a.rs", DiffLayout::Unified),
        [
            "↗ moved to b.rs:2–4",
            "-     let value_3 = compute_value(3, &inputs, &mut state);",
            "-     let value_4 = compute_value(4, &inputs, &mut state);",
            "↗ moved to d.rs:2–4",
        ]
    );
    assert_eq!(
        rows(view, "b.rs", DiffLayout::Unified),
        ["↙ moved from a.rs:2–4",]
    );
    assert_eq!(
        rows(view, "c.rs", DiffLayout::Unified),
        [
            "↙ copied from a.rs:4–7",
            "+     let value_2 = compute_value(2, &inputs, &mut state);",
            "+     let value_3 = compute_value(3, &inputs, &mut state);",
            "+     let value_4 = compute_value(4, &inputs, &mut state);",
            "+     let value_5 = compute_value(5, &inputs, &mut state);",
        ]
    );
    assert_eq!(
        rows(view, "d.rs", DiffLayout::Unified),
        ["↙ moved from a.rs:7–9",]
    );
}

/// Five lines moved with a line inserted one line from either end are one move with edits:
/// the exact four lines beside the insertion are a weaker account of the same pairing, which
/// the whole block extends, so they compete with nothing, and the inserted line shows once.
#[test]
fn a_line_inserted_next_to_an_end_of_a_move_is_its_edit() {
    let block = indoc! {"
        let configuration = Configuration::load(&arguments.path)?;
        let connection = Connection::open(&configuration.database_url)?;
        let repository = Repository::new(connection, configuration.cache_size);
        let service = Service::start(repository, configuration.workers)?;
        let server = Server::bind(&configuration.address, service)?;
    "};
    let lines: Vec<&str> = block.lines().collect();
    let inserted = r#"tracing::info!("connected");"#;
    for at in [1, 4] {
        let mut arrived = lines.clone();
        arrived.insert(at, inserted);
        let base = [
            (
                "a.rs",
                formatdoc! {"
                    fn keep() {{}}
                    {block}fn tail() {{}}
                "},
            ),
            ("b.rs", "fn b() {}\n".to_owned()),
        ];
        let head = [
            (
                "a.rs",
                indoc! {"
                    fn keep() {}
                    fn tail() {}
                "}
                .to_owned(),
            ),
            (
                "b.rs",
                formatdoc! {"
                    fn b() {{}}
                    {}
                ", arrived.join("\n")},
            ),
        ];
        let (_dir, review) = review(&borrowed(&base), &borrowed(&head));
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        assert_eq!(
            units(&view),
            [
                "u1-0000 a.rs -2,5 +2,0 shown",
                "u1-0001 b.rs -2,0 +2,6 shown",
            ],
            "inserted at {at}"
        );
        assert_eq!(
            moves(&view),
            ["MovedWithEdits a.rs:2–6 → b.rs:2–7, has edits"],
            "inserted at {at}"
        );
        let mut expected: Vec<String> = lines.iter().map(|line| format!("= {line}")).collect();
        expected.insert(at, format!("< {inserted}"));
        expected.insert(0, "↙ moved with edits from a.rs:2–6".to_owned());
        assert_eq!(
            rows(view, "b.rs", DiffLayout::Unified),
            expected,
            "inserted at {at}"
        );
    }
}

/// A block moved with an entry `X` that arrives twice, a new line after each copy: which copy is
/// the entry that moved is a guess, but the block's other lines are its own, so it is one move
/// with edits, which marks nothing reviewed, and both copies of `X` show where it arrives.
#[test]
fn a_move_through_either_copy_of_an_entry_shows_both() {
    let numbered = |name: &str, count: usize| -> String {
        (0..count).fold(String::new(), |mut text, index| {
            // Writing to a `String` cannot fail.
            writeln!(
                text,
                "let {name}_{index} = compute_{name}({index}, &inputs);"
            )
            .ok();
            text
        })
    };
    let (a, x, z) = (numbered("a", 2), numbered("x", 2), numbered("z", 12));
    let (dropped, first, second) = (
        numbered("dropped", 2),
        numbered("new", 1),
        numbered("more", 1),
    );
    let base = [
        ("a.rs", [a.as_str(), &dropped, &x, &z].concat()),
        ("b.rs", "fn b() {}\n".to_owned()),
    ];
    let head = [
        ("a.rs", "fn a() {}\n".to_owned()),
        (
            "b.rs",
            ["fn b() {}\n", &a, &x, &first, &x, &second, &z].concat(),
        ),
    ];
    let (_dir, review) = review(&borrowed(&base), &borrowed(&head));
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        units(&view),
        [
            "u1-0000 a.rs -1,18 +1,1 shown",
            "u1-0001 b.rs -2,0 +2,20 shown",
        ]
    );
    assert_eq!(
        moves(&view),
        ["MovedWithEdits a.rs:1–18 → b.rs:2–21, has edits"]
    );
    let z: Vec<String> = z.lines().skip(1).map(|line| format!("= {line}")).collect();
    let expected: Vec<String> = [
        "↙ moved with edits from a.rs:1–18",
        "= let a_0 = compute_a(0, &inputs);",
        "= let a_1 = compute_a(1, &inputs);",
        "> let [dropped_0] = [compute_dropped](0, &inputs);",
        "> let [dropped_1] = [compute_dropped](1, &inputs);",
        "< let [x_0] = [compute_x](0, &inputs);",
        "< let [x_1] = [compute_x](1, &inputs);",
        "= let [new_0 = compute_new(0, &inputs);]",
        "= [let ]x_0 = compute_x(0, &inputs);",
        "= let x_1 = compute_x(1, &inputs);",
        "= let [more_0 = compute_more(0, &inputs);]",
        "= [let ]z_0 = compute_z(0, &inputs);",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain(z)
    .collect();
    assert_eq!(rows(view, "b.rs", DiffLayout::Unified), expected);
}

/// Two runs of two lines around one inserted line make a move of four equal lines in five,
/// though neither run is a move on its own: the inserted line shows once, as new.
#[test]
fn two_short_runs_bridge_an_inserted_line() {
    let block = indoc! {"
        let configuration = Configuration::load(&arguments.path)?;
        let connection = Connection::open(&configuration.database_url)?;
        let repository = Repository::new(connection, configuration.cache_size);
        let service = Service::start(repository, configuration.workers)?;
    "};
    let lines: Vec<&str> = block.lines().collect();
    let arrived = formatdoc! {r#"
        {}
        {}
        tracing::info!("connected");
        {}
        {}
    "#, lines[0], lines[1], lines[2], lines[3]};
    let base = [
        (
            "a.rs",
            formatdoc! {"
                fn keep() {{}}
                {block}fn tail() {{}}
            "},
        ),
        ("b.rs", "fn b() {}\n".to_owned()),
    ];
    let head = [
        (
            "a.rs",
            indoc! {"
                fn keep() {}
                fn tail() {}
            "}
            .to_owned(),
        ),
        (
            "b.rs",
            formatdoc! {"
                fn b() {{}}
                {arrived}"},
        ),
    ];
    let (_dir, review) = review(&borrowed(&base), &borrowed(&head));
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        units(&view),
        [
            "u1-0000 a.rs -2,4 +2,0 shown",
            "u1-0001 b.rs -2,0 +2,5 shown",
        ]
    );
    assert_eq!(
        moves(&view),
        ["MovedWithEdits a.rs:2–5 → b.rs:2–6, has edits",]
    );
    assert_eq!(
        rows(view, "b.rs", DiffLayout::Unified),
        [
            "↙ moved with edits from a.rs:2–5",
            "= let configuration = Configuration::load(&arguments.path)?;",
            "= let connection = Connection::open(&configuration.database_url)?;",
            r#"< tracing::info!("connected");"#,
            "= let repository = Repository::new(connection, configuration.cache_size);",
            "= let service = Service::start(repository, configuration.workers)?;",
        ]
    );
    assert_eq!(
        rows(view, "b.rs", DiffLayout::SideBySide),
        [
            "↙ moved with edits from a.rs:2–5",
            "= let configuration = Configuration::load(&arguments.path)?; │ = let configuration = Configuration::load(&arguments.path)?;",
            "= let connection = Connection::open(&configuration.database_url)?; │ = let connection = Connection::open(&configuration.database_url)?;",
            r#"· │ < tracing::info!("connected");"#,
            "= let repository = Repository::new(connection, configuration.cache_size); │ = let repository = Repository::new(connection, configuration.cache_size);",
            "= let service = Service::start(repository, configuration.workers)?; │ = let service = Service::start(repository, configuration.workers)?;",
        ]
    );
}

/// Code extracted from around a call that stays where it was, re-indented into a new branch,
/// moves as two blocks: none bridges across the call, which stays a chunk of its own, though a
/// copy of it lies between them where they arrive. Neither covers a unit whole, so neither folds
/// one. A line that may have stayed inside one chunk is refused as a bridge in `candidates.rs`.
#[test]
fn a_bridge_never_crosses_code_that_stayed() {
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
        formatdoc! {"
            fn {name}(entries: &[Entry]) {{
            {body}}}
        ", body = indent(body, "    ")}
    };
    let base = [
        (
            "a.rs",
            function("process", &[before, audit, after].concat()),
        ),
        ("b.rs", function("summary", "log(entries);\n")),
    ];
    let branch = formatdoc! {"
        if !entries.is_empty() {{
        {audit}}}
    ", audit = indent(audit, "    ")};
    let head = [
        ("a.rs", function("process", &branch)),
        (
            "b.rs",
            function(
                "summary",
                &["log(entries);\n", before, audit, after].concat(),
            ),
        ),
    ];
    let (_dir, review) = review(&borrowed(&base), &borrowed(&head));
    let history = review.history().unwrap();
    let view = history.current_view().unwrap();
    assert_eq!(
        units(&view),
        [
            "u1-0000 a.rs -2,3 +2,1 shown",
            "u1-0001 a.rs -5,1 +3,1 reformatting",
            "u1-0002 a.rs -6,3 +4,1 shown",
            "u1-0003 b.rs -3,0 +3,7 shown",
        ]
    );
    assert_eq!(
        moves(&view),
        [
            "Moved a.rs:2–4 → b.rs:3–5, acknowledging marks []",
            "Moved a.rs:6–8 → b.rs:7–9, acknowledging marks []",
        ]
    );
    assert_eq!(
        rows(view, "a.rs", DiffLayout::Unified),
        [
            "↗ moved to b.rs:3–5",
            "+     [if !]entries.[is_empty]() [{]",
            r#"≈         audit("process", entries.len());"#,
            "↗ moved to b.rs:7–9",
            "+     }",
        ]
    );
    assert_eq!(
        rows(view, "b.rs", DiffLayout::Unified),
        [
            "↙ moved from a.rs:2–4",
            r#"+     audit("process", entries.len());"#,
            "↙ moved from a.rs:6–8",
        ]
    );
}
