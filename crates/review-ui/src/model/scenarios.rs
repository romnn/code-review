//! The scenarios under `tests/scenarios/`, opened in the model as the apps open them: the rows
//! of each changed file keep the layout laws of PLAN.md's visual grammar and show what the
//! scenario wants shown.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use indoc::formatdoc;
use review_core::demo::{DemoPaths, DemoRequest, prepare};
use review_core::{Review, RevisionNumber};

use super::tests::{Host, settings};
use crate::config::{DiffLayout, DiffView};
use crate::rows::readability::laws::broken_laws;
use crate::rows::readability::spelled_row;

/// The scenarios' directory, at the workspace's root.
const SCENARIOS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/scenarios");

/// Each changed file's rows, spelled out, by path.
type Shown = BTreeMap<String, Vec<String>>;

/// What one revision of a scenario shows that its `want` asks for, beyond the laws.
struct Pin {
    scenario: &'static str,
    revision: u32,
    shows: fn(&Shown),
}

/// Every revision of every scenario, in order, with what it must show.
const PINS: &[Pin] = &[
    Pin {
        scenario: "format-line-width",
        revision: 1,
        // The real edit shows; the re-wraps fold to rules that say what they hide.
        shows: |shown| {
            shows(shown, "rustfmt.toml", &["~ max_width = {100}[80]"]);
            shows(
                shown,
                "src/report.rs",
                &["── ", "reformatted only · auto-approved"],
            );
        },
    },
    Pin {
        scenario: "function-rewritten-after-review",
        revision: 1,
        // Everything was accepted, so the loop's edits fold.
        shows: |shown| shows(shown, "src/summary.rs", &["accepted"]),
    },
    Pin {
        scenario: "function-rewritten-after-review",
        revision: 2,
        // The rewritten loop shows whole against what was accepted, as one diff.
        shows: |shown| {
            shows(
                shown,
                "src/summary.rs",
                &["[let Some(]temperature", "[match station.classify_wind(]"],
            );
            lacks(shown, "src/summary.rs", &["@ "]);
        },
    },
    Pin {
        scenario: "move-swap-two-functions",
        revision: 1,
        // One move, a note at each end, with its one edit where it arrives.
        shows: |shown| {
            shows(
                shown,
                "billing/store.py",
                &["moved with edits from", "moved with edits to", "fh.flush()"],
            );
            lacks(shown, "billing/store.py", &["- def save", "+ def save"]);
        },
    },
    Pin {
        scenario: "reindent-wrap-in-if-let",
        revision: 1,
        // The new `if let` and the re-indented body read as one diff.
        shows: |shown| {
            shows(shown, "src/engine.rs", &["if let Some(ledger)", "≈ ", "~ "]);
            lacks(shown, "src/engine.rs", &["@ "]);
        },
    },
    Pin {
        scenario: "rewritten-chain-under-new-binding",
        revision: 1,
        // The rewritten statement reads as one diff of re-indented and edited lines.
        shows: |shown| {
            shows(shown, "src/catalogue.rs", &["let [response] =", "≈ ", "~ "]);
            lacks(shown, "src/catalogue.rs", &["@ "]);
        },
    },
];

/// Every revision of every scenario keeps the layout laws in every changed file, shows rows for
/// each, and shows what its pin asks for.
#[test]
fn every_scenario_keeps_the_layout_laws() {
    let mut names: Vec<String> = std::fs::read_dir(SCENARIOS)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let pinned: BTreeSet<&str> = PINS.iter().map(|pin| pin.scenario).collect();
    assert_eq!(names, Vec::from_iter(pinned), "every scenario has its pins");

    let mut broken = Vec::new();
    // One demo per scenario, advanced revision by revision, so revision 1's marks carry over
    // as they do in the apps.
    let mut demos = BTreeMap::new();
    for pin in PINS {
        let dir = demos
            .entry(pin.scenario)
            .or_insert_with(|| tempfile::tempdir().unwrap());
        let paths = DemoPaths::under(dir.path());
        let fixture = Path::new(SCENARIOS).join(pin.scenario);
        let request = match pin.revision {
            1 => DemoRequest::Fresh,
            later => DemoRequest::UpTo(RevisionNumber::new(later).unwrap()),
        };
        let review = prepare(&paths, &fixture, request).unwrap();
        let shown = opened(
            review,
            &format!("{} r{}", pin.scenario, pin.revision),
            &mut broken,
        );
        (pin.shows)(&shown);
        // The scenario has no revision its pins leave out.
        let last = PINS
            .iter()
            .filter(|other| other.scenario == pin.scenario)
            .all(|other| other.revision <= pin.revision);
        if last {
            let next = RevisionNumber::new(pin.revision + 1).unwrap();
            assert!(
                prepare(&paths, &fixture, DemoRequest::UpTo(next)).is_err(),
                "{} has a revision {next} without a pin",
                pin.scenario
            );
        }
    }
    let (count, broken) = (broken.len(), broken.join("\n\n"));
    assert!(
        count == 0,
        "{}",
        formatdoc! {"
            {count} files break the layout laws:

            {broken}"}
    );
}

/// Opens `review` as the apps do, in the hunks view, unified, and shows each changed file's
/// diff in turn once its texts and highlights are in, adding to `broken` each file that breaks
/// a layout law, named after `place`, with its rows.
fn opened(review: Review, place: &str, broken: &mut Vec<String>) -> Shown {
    let mut settings = settings();
    settings.appearance.applied.view = DiffView::Hunks;
    settings.appearance.applied.layout = DiffLayout::Unified;
    let mut host = Host::open_with(review, settings);
    let paths: Vec<String> = host
        .model()
        .view()
        .unwrap()
        .files()
        .into_iter()
        .map(|file| file.path)
        .collect();
    assert!(!paths.is_empty(), "{place} changes files");
    let mut shown = Shown::new();
    for path in paths {
        host.update(|model| model.show_file(&path));
        host.settle();
        let layout = &host.model().rows;
        let rows = layout.all_rows();
        assert_eq!(
            layout.files.first().map(|section| section.path.as_str()),
            Some(path.as_str())
        );
        assert!(
            rows.iter().any(|row| row.hunk.is_some()),
            "{place} {path} shows its hunks"
        );
        let spelled: Vec<String> = rows.iter().map(spelled_row).collect();
        let violations = broken_laws(layout);
        if !violations.is_empty() {
            let (violations, rows) = (violations.join("\n"), numbered(&spelled));
            broken.push(formatdoc! {"
                {place} {path}:
                {violations}
                {rows}"});
        }
        shown.insert(path, spelled);
    }
    shown
}

/// `rows`, each after its index.
fn numbered(rows: &[String]) -> String {
    rows.iter()
        .enumerate()
        .map(|(index, row)| format!("{index:4} {row}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Checks that some row of `path` holds each of `wanted`.
fn shows(shown: &Shown, path: &str, wanted: &[&str]) {
    let rows = &shown[path];
    for text in wanted {
        assert!(
            rows.iter().any(|row| row.contains(text)),
            "{}",
            formatdoc! {"
                {path} shows {text:?}:
                {}", numbered(rows)}
        );
    }
}

/// Checks that no row of `path` starts with any of `unwanted`.
fn lacks(shown: &Shown, path: &str, unwanted: &[&str]) {
    let rows = &shown[path];
    for text in unwanted {
        assert!(
            !rows.iter().any(|row| row.starts_with(text)),
            "{}",
            formatdoc! {"
                {path} shows no row starting {text:?}:
                {}", numbered(rows)}
        );
    }
}
