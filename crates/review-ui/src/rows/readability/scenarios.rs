//! The layout laws, checked over every scenario under `tests/scenarios/`.
//!
//! Each scenario is a demo fixture, built at each of its revisions as `--demo-fixture` builds
//! it, with its marks, and each changed file is laid out as the apps open it: the hunks view,
//! unified, with the default folds and the default review policy.
//! A new scenario is checked with no new test code.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use indoc::formatdoc;
use review_core::RevisionNumber;
use review_core::demo::{DemoPaths, DemoRequest, prepare};
use serde::Deserialize;

use super::{Body, Folds, Layout, RowKind, build, present, presentation, spelled_row};
use crate::config::{Config, DiffLayout};
use crate::rows::{FullText, Row, Source};
use crate::syntax::{self, FileSyntax};

/// The scenarios' directory, at the workspace's root.
const SCENARIOS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/scenarios");

/// The part of a scenario's manifest the laws need.
#[derive(Deserialize)]
struct Manifest {
    revisions: Vec<Revision>,
}

#[derive(Deserialize)]
struct Revision {
    base: String,
    head: String,
}

/// Every scenario keeps the layout laws at every revision, in every changed file:
///
/// - L1: no header row splits code whose lines are adjacent in the file;
/// - L2: no header text appears twice in one block;
/// - L3: the nearest header above every code row belongs to that row's own unit.
///
/// A block is the rows between two gaps or file edges.
#[test]
fn every_scenario_keeps_the_layout_laws() {
    let mut scenarios: Vec<PathBuf> = std::fs::read_dir(SCENARIOS)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join("manifest.json").is_file())
        .collect();
    scenarios.sort();
    assert!(!scenarios.is_empty(), "no scenarios under {SCENARIOS}");

    // Each broken law, then the rows of each file that breaks one.
    let (mut violations, mut files) = (Vec::new(), Vec::new());
    for scenario in &scenarios {
        let name = scenario.file_name().unwrap().to_string_lossy();
        let manifest: Manifest =
            serde_json::from_slice(&std::fs::read(scenario.join("manifest.json")).unwrap())
                .unwrap();
        // One demo per scenario, advanced revision by revision, so revision 1's marks carry
        // over as they do in the apps.
        let dir = tempfile::tempdir().unwrap();
        for (index, revision) in manifest.revisions.iter().enumerate() {
            let number = RevisionNumber::new(u32::try_from(index + 1).unwrap()).unwrap();
            let request = if index == 0 {
                DemoRequest::Fresh
            } else {
                DemoRequest::UpTo(number)
            };
            let review = prepare(&DemoPaths::under(dir.path()), scenario, request).unwrap();
            let history = review.history().unwrap();
            let view = history
                .current_view_under(Config::default().policy)
                .unwrap();
            let trees = Trees {
                base: scenario.join("trees").join(&revision.base),
                head: scenario.join("trees").join(&revision.head),
            };
            for file in view.files() {
                let base_path = file.renamed_from.as_deref().unwrap_or(&file.path);
                let layout = opened(view, &file.path, base_path, &trees);
                let broken = broken_laws(&layout);
                if broken.is_empty() {
                    continue;
                }
                let place = format!("{name} r{number} {}", file.path);
                violations.extend(
                    broken
                        .iter()
                        .map(|violation| format!("{place}: {violation}")),
                );
                let rows = layout
                    .all_rows()
                    .iter()
                    .enumerate()
                    .map(|(index, row)| format!("{index:4} {}", spelled_row(row)))
                    .collect::<Vec<_>>()
                    .join("\n");
                files.push(formatdoc! {"
                    {place}:
                    {rows}"});
            }
        }
    }
    let (count, violations, files) = (violations.len(), violations.join("\n"), files.join("\n\n"));
    assert!(
        count == 0,
        "{}",
        formatdoc! {"
            {count} layout law violations:
            {violations}

            {files}"}
    );
}

/// The trees a revision's base and head are built from.
struct Trees {
    base: PathBuf,
    head: PathBuf,
}

/// The rows of `path` in `view` as the apps open the file once its text and syntax are read,
/// from the revision's `trees`, so unchanged lines show around the hunks and headers name
/// their scopes; `base_path` is where the file is in the base.
fn opened(
    view: review_core::RevisionView<'_>,
    path: &str,
    base_path: &str,
    trees: &Trees,
) -> Layout {
    let read = |tree: &Path, path: &str| std::fs::read_to_string(tree.join(path)).ok();
    let (base, head) = (read(&trees.base, base_path), read(&trees.head, path));
    let mut folds = Folds {
        single_file: true,
        ..Folds::default()
    };
    if let Some(text) = &head {
        folds
            .texts
            .insert(path.to_owned(), Arc::new(FullText::new(text)));
    }
    let syntax = FileSyntax {
        head: head.map(|text| Arc::new(syntax::analyze(path, &text))),
        base: base.map(|text| Arc::new(syntax::analyze(base_path, &text))),
        ..FileSyntax::default()
    };
    folds.syntax.insert(path.to_owned(), Arc::new(syntax));
    let units = view.units_of_file(path);
    present(
        build(&Source::Verified(view), &units, &folds),
        presentation(DiffLayout::Unified),
    )
}

/// Each break of a layout law in `layout`, naming the law and the rows.
fn broken_laws(layout: &Layout) -> Vec<String> {
    let rows = layout.all_rows();
    let mut broken = Vec::new();
    // The block so far: the headers in it, the nearest one, and its last code row.
    let mut seen = HashSet::new();
    let mut nearest: Option<usize> = None;
    let mut last_code: Option<(usize, Lines)> = None;
    // The first header since the last code row.
    let mut split: Option<usize> = None;
    for (index, row) in rows.iter().enumerate() {
        match row.kind() {
            RowKind::FileHeader | RowKind::Gap | RowKind::Spacer => {
                seen.clear();
                nearest = None;
                last_code = None;
                split = None;
            }
            RowKind::Header => {
                let text = spelled_row(row);
                if !seen.insert(text.clone()) {
                    broken.push(format!("L2 row {index}: `{text}` again in its block"));
                }
                nearest = Some(index);
                split.get_or_insert(index);
            }
            _ => {
                let Some(lines) = Lines::of(row) else {
                    continue;
                };
                if let (Some(header), Some((before, before_lines))) = (split.take(), last_code)
                    && before_lines.adjoins(lines)
                {
                    broken.push(format!(
                        "L1 row {header}: `{}` splits `{}` (row {before}) from `{}` (row {index})",
                        spelled_row(&rows[header]),
                        spelled_row(&rows[before]),
                        spelled_row(row),
                    ));
                }
                if row.hunk.is_some()
                    && let Some(header) = nearest
                    && rows[header].unit != row.unit
                {
                    broken.push(format!(
                        "L3 row {index}: `{}` under `{}` (row {header}), another unit's header",
                        spelled_row(row),
                        spelled_row(&rows[header]),
                    ));
                }
                last_code = Some((index, lines));
            }
        }
    }
    broken
}

/// A code row's line in the base and in the head file, where it has one.
#[derive(Debug, Clone, Copy, Default)]
struct Lines {
    base: Option<usize>,
    head: Option<usize>,
}

impl Lines {
    /// The lines of a row of code, `None` for any other row.
    fn of(row: &Row<'_>) -> Option<Self> {
        let cells = match &row.body {
            Body::Code(cell) => [Some(cell), None],
            Body::Pair(pair) => [pair.left.as_ref(), pair.right.as_ref()],
            Body::Note(_) => return None,
        };
        let mut lines = Self::default();
        for cell in cells.into_iter().flatten() {
            lines.base = lines.base.or(cell.base);
            lines.head = lines.head.or(cell.head.map(|head| head.line));
        }
        Some(lines)
    }

    /// Whether `next` holds the line right after one of these, in the base or in the head.
    fn adjoins(self, next: Self) -> bool {
        let follows = |before: Option<usize>, after: Option<usize>| {
            before
                .zip(after)
                .is_some_and(|(before, after)| after == before + 1)
        };
        follows(self.base, next.base) || follows(self.head, next.head)
    }
}
