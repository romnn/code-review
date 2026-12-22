//! A `Cargo.lock`'s changes as its packages', laid out while its data view shows them, which it
//! does unless the reviewer turns it off (ADR 17): in place of its text in the hunks view, and
//! above its text in the file view, which keeps its lines in file order.
//!
//! Each changed package is one quiet row, `serde 1.0.216 → 1.0.217`, `+ foo 0.3.1`,
//! `− bar 2.0.0` or `serde 1.0.217 · checksum changed`, and a last row counts the hunks that
//! change the lockfile outside its packages, such as its own version or a comment.
//! A package's source shows only where the rows of its name name more than one, such as a Git
//! package whose pinned commit changed.
//!
//! The rows belong to no hunk, so they show no bars: Enter shows the text at a row's first
//! hunk, where the review keys mark it, below them in the file view.

use std::collections::{HashMap, HashSet};

use review_core::UnitId;
use review_core::structure::{Package, PackageChange};

use super::{DataRows, DataStop, Layout, Note, RowKind, note_row, push_plain};

/// What stands for a lockfile whose packages are the same.
const NO_PACKAGE: &str = "No package changed. See the text diff for the lockfile's changes.";

/// What a lockfile's section shows of its packages, for [`lay_out`].
#[derive(Clone, Copy)]
pub(super) struct Preface<'p> {
    /// The file's section.
    pub file: usize,
    /// The file's first unit, which every row belongs to, as its file header does.
    pub unit: UnitId,
    /// The package changes.
    pub changes: &'p [PackageChange],
    /// The units that change the lockfile outside its packages.
    pub outside: &'p [UnitId],
    /// Whether the file's text follows the rows, as in the file view.
    pub text_follows: bool,
}

/// Lays out `preface.changes`, a lockfile's package changes, as its section's rows, each a
/// stop, and then, as one more stop, how many of `preface.outside`, the hunks that change the
/// lockfile outside its packages, there are; a blank row parts them from the text that follows.
pub(super) fn lay_out(layout: &mut Layout, preface: Preface<'_>) {
    let Preface {
        file,
        unit,
        changes,
        outside,
        text_follows,
    } = preface;
    let mut sources: HashMap<&str, HashSet<Option<&str>>> = HashMap::new();
    for package in changes.iter().flat_map(PackageChange::records).flatten() {
        sources
            .entry(&package.name)
            .or_default()
            .insert(package.source.as_deref());
    }
    let mut stops = Vec::with_capacity(changes.len() + 1);
    if changes.is_empty() {
        push_plain(layout, file, unit, RowKind::Info, NO_PACKAGE.to_owned());
    }
    for (index, change) in changes.iter().enumerate() {
        let qualified = sources
            .get(change.name())
            .is_some_and(|sources| sources.len() > 1);
        stops.push(DataStop {
            entry: index,
            row: layout.rows.len(),
        });
        let row = Note::plain(RowKind::Package, label(change, qualified));
        layout.rows.push(note_row(file, unit, None, row));
    }
    if !outside.is_empty() {
        stops.push(DataStop {
            entry: changes.len(),
            row: layout.rows.len(),
        });
        let count = match outside.len() {
            1 => "1 hunk changes".to_owned(),
            count => format!("{count} hunks change"),
        };
        let row = Note::plain(
            RowKind::Package,
            format!("{count} the lockfile outside its packages"),
        );
        layout.rows.push(note_row(file, unit, None, row));
    }
    let end = text_follows.then(|| {
        push_plain(layout, file, unit, RowKind::Spacer, String::new());
        layout.rows.len()
    });
    layout.data = Some(DataRows {
        stops,
        whole: Vec::new(),
        text_only: outside.to_vec(),
        folded: 0,
        end,
    });
}

/// What `change`'s row says, each package with its source when `qualified`.
#[must_use]
pub fn label(change: &PackageChange, qualified: bool) -> String {
    match change {
        PackageChange::Moved { old, new } => {
            let moved = format!("{} → {}", old.version, new.version);
            named(&old.name, &moved, old.source.as_deref(), qualified)
        }
        PackageChange::Added { new } => format!("+ {}", package(new, qualified)),
        PackageChange::Removed { old } => format!("− {}", package(old, qualified)),
        PackageChange::Changed { new, keys, .. } => {
            format!("{} · {} changed", package(new, qualified), keys.join(", "))
        }
    }
}

/// `record`'s name and version, and its source when `qualified`.
fn package(record: &Package, qualified: bool) -> String {
    named(
        &record.name,
        &record.version,
        record.source.as_deref(),
        qualified,
    )
}

/// A package's `name` and `version`, then its `source` when `qualified`, last, so a long Git
/// source never cuts the version off: a workspace member or a path dependency, which has none,
/// is local.
fn named(name: &str, version: &str, source: Option<&str>, qualified: bool) -> String {
    match (qualified, source) {
        (false, _) => format!("{name} {version}"),
        (true, Some(source)) => format!("{name} {version} ({source})"),
        (true, None) => format!("{name} {version} (local)"),
    }
}

#[cfg(test)]
mod tests {
    use review_core::structure::{Package, PackageChange};

    use super::label;

    /// A package of `name` at `version` from `source`.
    fn record(name: &str, version: &str, source: Option<&str>) -> Package {
        Package {
            name: name.to_owned(),
            version: version.to_owned(),
            source: source.map(str::to_owned),
            lines: 0..1,
        }
    }

    /// Each kind of change reads as one line, its source shown only when qualified.
    #[test]
    fn each_change_reads_as_one_line() {
        let registry = Some("registry+https://example.com/index");
        let moved = PackageChange::Moved {
            old: record("tallow", "1.0.216", registry),
            new: record("tallow", "1.0.217", registry),
        };
        assert_eq!(label(&moved, false), "tallow 1.0.216 → 1.0.217");
        let added = PackageChange::Added {
            new: record("spindle", "0.3.1", registry),
        };
        assert_eq!(label(&added, false), "+ spindle 0.3.1");
        let removed = PackageChange::Removed {
            old: record("anvil", "2.0.0", None),
        };
        assert_eq!(label(&removed, false), "− anvil 2.0.0");
        assert_eq!(label(&removed, true), "− anvil 2.0.0 (local)");
        let changed = PackageChange::Changed {
            old: record("tallow", "1.0.217", registry),
            new: record("tallow", "1.0.217", registry),
            keys: vec!["checksum".to_owned()],
        };
        assert_eq!(label(&changed, false), "tallow 1.0.217 · checksum changed");
        let pinned = PackageChange::Added {
            new: record("loom", "0.3.0", Some("git+https://example.com/loom#2222")),
        };
        assert_eq!(
            label(&pinned, true),
            "+ loom 0.3.0 (git+https://example.com/loom#2222)"
        );
    }
}
