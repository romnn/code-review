//! A `Cargo.lock`'s changes as its packages', laid out in place of its text while its data view
//! shows them, which it does unless the reviewer turns it off (ADR 17).
//!
//! Each changed package is one quiet row, `serde 1.0.216 → 1.0.217`, `+ foo 0.3.1`,
//! `− bar 2.0.0` or `serde 1.0.217 · checksum changed`, and a last row counts the hunks that
//! change the lockfile outside these packages, such as its own version or a comment.
//! A package's source shows only where its name comes from more than one source in either
//! version, such as a Git package whose pinned commit changed.
//!
//! The rows belong to no hunk, so they show no bars: Enter shows the text at a row's first
//! hunk, where the review keys mark it.

use review_core::UnitId;
use review_core::structure::{LockfileDiff, Package, PackageChange};

use super::{DataRows, DataStop, Layout, Note, RowKind, note_row};

/// Lays out `lockfile`'s package changes as section `file`'s rows of the first of `whole`, the
/// file's units, which the review keys mark together, each a stop, and then, as one more stop, how
/// many of `outside`, the units that change the lockfile outside these packages, there are.
pub(super) fn lay_out(
    layout: &mut Layout,
    file: usize,
    lockfile: &LockfileDiff,
    whole: &[UnitId],
    outside: &[UnitId],
) {
    let Some(&unit) = whole.first() else {
        return;
    };
    let changes = &lockfile.packages;
    let mut stops = Vec::with_capacity(changes.len() + 1);
    for (index, change) in changes.iter().enumerate() {
        stops.push(DataStop {
            entry: index,
            row: layout.rows.len(),
        });
        let qualified = lockfile.shared_names.contains(change.name());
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
            format!("{count} the lockfile outside these packages"),
        );
        layout.rows.push(note_row(file, unit, None, row));
    }
    layout.data = Some(DataRows {
        stops,
        whole: whole.to_vec(),
        text_only: Vec::new(),
        folded: 0,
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
            changed: Vec::new(),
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
