//! A `Cargo.lock`'s changes as its packages' changes, for a summary a reviewer reads in place
//! of a lockfile's lines.
//!
//! Both versions are read as TOML by the data view's reader, and the records of their
//! `package` array of tables are paired by what Cargo names a package by, never by their
//! places in the array: those are positions, so a package added near the top moves every
//! record after it, and comparing by path would compare unrelated packages.
//!
//! - Records with the same name, source and version pair first; one whose other members differ,
//!   such as a checksum the registry changed, is [`PackageChange::Changed`], naming them.
//! - For one name and source, the records left pair as a version move only when exactly one is
//!   left on each side: two versions replaced by two others are two removals and two additions,
//!   since nothing says which became which.
//! - A package without a source, a workspace member or a path dependency, never moves: Cargo
//!   records no path, so two records of one name may be different packages.
//! - Every other record is an addition or a removal: a package renamed, or a Git package whose
//!   pinned commit changed, which is part of its source.
//!
//! An empty version, which stands for one the file does not have, lists no package, so every
//! package of an added or deleted lockfile is added or removed. Only the formats whose package
//! data the records hold are read: those Cargo marks with `version = 3` or `4`, and the
//! unmarked one before them, but not its first, which keeps a package in `[root]` and checksums
//! in `[metadata]`.
//!
//! What changed outside the packages is left to the text: the diff holds the lines of the
//! changed packages' records, and a text unit that changes any other line changes the lockfile
//! outside them, as [`Changes::units_changing_outside`](crate::view::Changes::units_changing_outside)
//! finds.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use super::align::{Budget, Element};
use super::tree::{Document, Member, Shape, Value};
use super::{Fallback, Limits, LineStarts, toml};
use crate::view::Side;

/// The lockfile formats Cargo marks with a `version`, which are read with the unmarked ones
/// before them.
const FORMATS: [i64; 2] = [3, 4];

/// The tables where Cargo's first lockfile format keeps package data the records leave out: a
/// package in `root`, and checksums in `metadata`.
const LEGACY: [&str; 2] = ["root", "metadata"];

/// A package as one version of a lockfile records it, in a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// Its name.
    pub name: String,
    /// Its version.
    pub version: String,
    /// Where it comes from, such as `registry+https://github.com/rust-lang/crates.io-index` or
    /// a Git repository with its pinned commit; none for a workspace member or a path
    /// dependency, which Cargo records without one.
    pub source: Option<String>,
    /// The zero-based lines of that version that hold what changed of it, in order: all of its
    /// record for a package only that version has, else the members that differ.
    pub changed: Vec<Range<usize>>,
}

/// What changed between two versions of a lockfile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockfileDiff {
    /// The package changes, in the order of their packages' names; one name's in the new
    /// version's order, its removals last.
    pub packages: Vec<PackageChange>,
    /// The names whose packages come from more than one source across both versions, which
    /// only their sources tell apart.
    pub shared_names: HashSet<String>,
    /// The zero-based lines of the old version that hold the changed packages' records, sorted
    /// and apart: each of a record's declarations with the blank lines next to it. A comment
    /// between records is the lockfile's own.
    pub old_listed: Vec<Range<usize>>,
    /// The zero-based lines of the new version that hold the changed packages' records, as
    /// [`Self::old_listed`] says of the old one.
    pub new_listed: Vec<Range<usize>>,
}

/// How one package changed between two versions of a lockfile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageChange {
    /// The one version of a name and source the old lockfile has left, replaced by the one the
    /// new lockfile has left.
    Moved {
        /// The old record.
        old: Package,
        /// The new record.
        new: Package,
    },
    /// A package only the new version has.
    Added {
        /// Its record.
        new: Package,
    },
    /// A package only the old version has.
    Removed {
        /// Its record.
        old: Package,
    },
    /// A package both versions have with the same name, source and version, whose other members
    /// differ.
    Changed {
        /// The old record.
        old: Package,
        /// The new record.
        new: Package,
        /// The members that differ, added or removed ones among them: the new record's in its
        /// order, then those only the old one has.
        keys: Vec<String>,
    },
}

impl PackageChange {
    /// The package's name, which both ends of a change share.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Moved { new, .. } | Self::Added { new } | Self::Changed { new, .. } => &new.name,
            Self::Removed { old } => &old.name,
        }
    }

    /// The record in each version that has one: the old, then the new.
    #[must_use]
    pub fn records(&self) -> [Option<&Package>; 2] {
        match self {
            Self::Moved { old, new } | Self::Changed { old, new, .. } => [Some(old), Some(new)],
            Self::Added { new } => [None, Some(new)],
            Self::Removed { old } => [Some(old), None],
        }
    }
}

/// Compares `old` with `new`, two versions of a `Cargo.lock`, package by package.
///
/// # Errors
///
/// Returns a [`Fallback`] when a version is not valid TOML or exceeds the reader's bounds,
/// [`Fallback::LockfileFormat`] when it is in a format Cargo does not write,
/// [`Fallback::LegacyLockfile`] when it keeps package data as Cargo's first format did,
/// [`Fallback::Package`]
/// when it has a package without a name and a version as strings or a `package` that is no
/// list of tables, and [`Fallback::RepeatedPackage`] when it lists one name, source and
/// version twice.
pub fn diff_cargo_lock(old: &str, new: &str) -> Result<LockfileDiff, Fallback> {
    let limits = Limits::default();
    let old_document = toml::read(old, Side::Base, &limits)?;
    let new_document = toml::read(new, Side::Head, &limits)?;
    let old = Version::read(&old_document, Side::Base)?;
    let new = Version::read(&new_document, Side::Head)?;
    let budget = Budget::new(&limits);
    let differing =
        |before: &Record<'_>, after: &Record<'_>| changed_keys(&old, before, &new, after, &budget);
    let old_by_identity: HashMap<Identity<'_>, &Record<'_>> = old
        .records
        .iter()
        .map(|record| (record.identity(), record))
        .collect();
    let mut changes = Vec::new();
    let mut old_listed: Vec<&Record<'_>> = Vec::new();
    let mut new_listed: Vec<&Record<'_>> = Vec::new();

    // Records with the same name, source and version
    let mut paired: HashSet<Identity<'_>> = HashSet::new();
    let mut new_left = Vec::new();
    for record in &new.records {
        let Some(&before) = old_by_identity.get(&record.identity()) else {
            new_left.push(record);
            continue;
        };
        paired.insert(record.identity());
        let keys = differing(before, record);
        if !keys.is_empty() {
            changes.push(PackageChange::Changed {
                old: old.package(before, Some(&keys)),
                new: new.package(record, Some(&keys)),
                keys,
            });
            old_listed.push(before);
            new_listed.push(record);
        }
    }
    let old_left: Vec<&Record<'_>> = old
        .records
        .iter()
        .filter(|record| !paired.contains(&record.identity()))
        .collect();

    // The records left of each name and source
    let mut left: HashMap<Origin<'_>, Left<'_>> = HashMap::new();
    for &record in &old_left {
        left.entry(record.origin()).or_default().old.push(record);
    }
    for &record in &new_left {
        left.entry(record.origin()).or_default().new += 1;
    }
    let moved_from = |record: &Record<'_>| {
        // Without a source, two records of one name may be different packages.
        record.source.as_ref()?;
        left.get(&record.origin()).and_then(Left::moved)
    };

    // Moves and additions in the new version's order, then removals in the old one's
    for record in new_left {
        new_listed.push(record);
        changes.push(match moved_from(record) {
            Some(before) => {
                let keys = differing(before, record);
                PackageChange::Moved {
                    old: old.package(before, Some(&keys)),
                    new: new.package(record, Some(&keys)),
                }
            }
            None => PackageChange::Added {
                new: new.package(record, None),
            },
        });
    }
    for record in old_left {
        old_listed.push(record);
        if moved_from(record).is_none() {
            changes.push(PackageChange::Removed {
                old: old.package(record, None),
            });
        }
    }
    changes.sort_by(|left, right| left.name().cmp(right.name()));
    Ok(LockfileDiff {
        packages: changes,
        shared_names: shared_names(&old.records, &new.records),
        old_listed: old.listed(&old_listed),
        new_listed: new.listed(&new_listed),
    })
}

/// One version of a lockfile as read: its document, where its lines start, and its package
/// records in order.
struct Version<'d> {
    document: &'d Document<'d>,
    lines: LineStarts,
    records: Vec<Record<'d>>,
}

impl<'d> Version<'d> {
    /// Reads `document`, the `side` version of a lockfile.
    fn read(document: &'d Document<'d>, side: Side) -> Result<Self, Fallback> {
        format(document, side)?;
        let lines = LineStarts::of(document.source);
        let records = records(document, &lines, side)?;
        Ok(Self {
            document,
            lines,
            records,
        })
    }

    /// `record` as a change shows it, the members `keys` changed, or all of it when none are
    /// named.
    fn package(&self, record: &Record<'_>, keys: Option<&[String]>) -> Package {
        let mut stretches = match keys {
            None => self.document.fragments(record.value, None),
            Some(keys) => record
                .members
                .iter()
                .filter(|member| keys.contains(&member.key))
                .flat_map(|member| self.document.fragments(&member.value, Some(member)))
                .collect(),
        };
        stretches.sort_by_key(|stretch| stretch.start);
        Package {
            name: record.name.clone(),
            version: record.version.clone(),
            source: record.source.clone(),
            changed: stretches
                .iter()
                .map(|stretch| self.lines.spanned(stretch))
                .collect(),
        }
    }

    /// The lines of `records`, sorted and apart: each of their declarations with the blank
    /// lines next to it.
    fn listed(&self, records: &[&Record<'_>]) -> Vec<Range<usize>> {
        let mut lines: Vec<Range<usize>> = records
            .iter()
            .flat_map(|record| self.document.fragments(record.value, None))
            .map(|stretch| {
                let mut lines = self.lines.spanned(&stretch);
                while lines.start > 0 && self.blank(lines.start - 1) {
                    lines.start -= 1;
                }
                while self.blank(lines.end) {
                    lines.end += 1;
                }
                lines
            })
            .collect();
        lines.sort_by_key(|lines| lines.start);
        let mut joined: Vec<Range<usize>> = Vec::with_capacity(lines.len());
        for next in lines {
            match joined.last_mut() {
                Some(last) if next.start <= last.end => last.end = last.end.max(next.end),
                _ => joined.push(next),
            }
        }
        joined
    }

    /// Whether this version has the zero-based line `line` and it holds only whitespace; the
    /// end of a text whose last line ends is no line.
    fn blank(&self, line: usize) -> bool {
        let source = self.document.source;
        let Some(start) = self.lines.start(line).filter(|&start| start < source.len()) else {
            return false;
        };
        let end = self.lines.start(line + 1).unwrap_or(source.len());
        source
            .get(start..end)
            .is_some_and(|text| text.trim().is_empty())
    }
}

/// A package's name and source, whose versions are what a lockfile moves.
#[derive(PartialEq, Eq, Hash)]
struct Origin<'r> {
    name: &'r str,
    source: Option<&'r str>,
}

/// A package's name, source and version, which Cargo lists once in a lockfile.
#[derive(PartialEq, Eq, Hash)]
struct Identity<'r> {
    origin: Origin<'r>,
    version: &'r str,
}

/// The records of one name and source that pair with none of the same version.
#[derive(Default)]
struct Left<'r> {
    /// The old version's.
    old: Vec<&'r Record<'r>>,
    /// How many the new version has.
    new: usize,
}

impl<'r> Left<'r> {
    /// The old record a move starts from: the only one left, when the new version has only one
    /// left too.
    fn moved(&self) -> Option<&'r Record<'r>> {
        match (self.old.as_slice(), self.new) {
            (&[before], 1) => Some(before),
            _ => None,
        }
    }
}

/// A package's record as read.
struct Record<'d> {
    name: String,
    version: String,
    source: Option<String>,
    /// Its value in the document, whose declarations are where it is.
    value: &'d Value,
    /// Its members, by which a change at the same version is told.
    members: &'d [Member],
}

impl Record<'_> {
    fn identity(&self) -> Identity<'_> {
        Identity {
            origin: self.origin(),
            version: &self.version,
        }
    }

    fn origin(&self) -> Origin<'_> {
        Origin {
            name: &self.name,
            source: self.source.as_deref(),
        }
    }
}

/// Checks that `document`, the `side` version of a lockfile, is in a format whose package data
/// its records hold: one Cargo marks with a `version` of [`FORMATS`], or none, as the formats
/// before them, but for the first one's [`LEGACY`] tables.
fn format(document: &Document<'_>, side: Side) -> Result<(), Fallback> {
    let Shape::Object(members) = &document.root.shape else {
        return Ok(());
    };
    if let Some(legacy) = members
        .iter()
        .find(|member| LEGACY.contains(&member.key.as_str()))
    {
        return Err(Fallback::LegacyLockfile {
            side,
            table: legacy.key.clone(),
        });
    }
    let Some(marked) = find(members, "version") else {
        return Ok(());
    };
    let spelled = document
        .source
        .get(marked.bytes.clone())
        .unwrap_or_default();
    let format = spelled
        .parse::<toml_edit::Value>()
        .ok()
        .and_then(|value| value.as_integer());
    if format.is_some_and(|format| FORMATS.contains(&format)) {
        return Ok(());
    }
    Err(Fallback::LockfileFormat {
        side,
        found: spelled.to_owned(),
    })
}

/// The package records of `document`, the `side` version of a lockfile whose lines start at
/// `lines`, in order; none when it has no `package` list, as a lockfile of a workspace without
/// packages has none.
fn records<'d>(
    document: &'d Document<'d>,
    lines: &LineStarts,
    side: Side,
) -> Result<Vec<Record<'d>>, Fallback> {
    let unreadable = |bytes: &Range<usize>| Fallback::Package {
        side,
        line: lines.line(bytes.start) + 1,
    };
    let Shape::Object(members) = &document.root.shape else {
        return Ok(Vec::new());
    };
    let Some(list) = members.iter().find(|member| member.key == "package") else {
        return Ok(Vec::new());
    };
    let Shape::Array(elements) = &list.value.shape else {
        return Err(unreadable(&list.key_bytes));
    };
    let mut records = Vec::with_capacity(elements.len());
    for element in elements {
        let Shape::Object(fields) = &element.shape else {
            return Err(unreadable(&element.bytes));
        };
        let text = |key: &str| find(fields, key).map(|value| string(document, value));
        let (Some(Some(name)), Some(Some(version))) = (text("name"), text("version")) else {
            return Err(unreadable(&element.bytes));
        };
        let source = match text("source") {
            None => None,
            Some(Some(source)) => Some(source),
            Some(None) => return Err(unreadable(&element.bytes)),
        };
        records.push(Record {
            name,
            version,
            source,
            value: element,
            members: fields,
        });
    }
    let mut seen: HashSet<Identity<'_>> = HashSet::new();
    for record in &records {
        if !seen.insert(record.identity()) {
            return Err(Fallback::RepeatedPackage {
                side,
                line: lines.line(record.value.bytes.start) + 1,
            });
        }
    }
    Ok(records)
}

/// The string `value` holds, decoded, or none when it holds no string.
fn string(document: &Document<'_>, value: &Value) -> Option<String> {
    let Shape::Scalar = value.shape else {
        return None;
    };
    let spelled = document.source.get(value.bytes.clone())?;
    let parsed: toml_edit::Value = spelled.parse().ok()?;
    parsed.as_str().map(str::to_owned)
}

/// The members of `before` in `old` and `after` in `new`, two records of one package, whose
/// values differ or that only one has: the new record's in its order, then the old one's.
fn changed_keys(
    old: &Version<'_>,
    before: &Record<'_>,
    new: &Version<'_>,
    after: &Record<'_>,
    budget: &Budget,
) -> Vec<String> {
    let same = |was: &Value, is: &Value| {
        Element {
            document: old.document,
            value: was,
            budget,
        } == Element {
            document: new.document,
            value: is,
            budget,
        }
    };
    let changed = after.members.iter().filter(|member| {
        find(before.members, &member.key).is_none_or(|was| !same(was, &member.value))
    });
    let removed = before
        .members
        .iter()
        .filter(|member| find(after.members, &member.key).is_none());
    changed
        .chain(removed)
        .map(|member| member.key.clone())
        .collect()
}

/// The names whose records in `old` and `new`, a lockfile's two versions, come from more than
/// one source.
fn shared_names(old: &[Record<'_>], new: &[Record<'_>]) -> HashSet<String> {
    let mut sources: HashMap<&str, HashSet<Option<&str>>> = HashMap::new();
    for record in old.iter().chain(new) {
        sources
            .entry(&record.name)
            .or_default()
            .insert(record.source.as_deref());
    }
    sources
        .into_iter()
        .filter(|(_, sources)| sources.len() > 1)
        .map(|(name, _)| name.to_owned())
        .collect()
}

/// The value of `members`' member `key`, if it has one.
fn find<'v>(members: &'v [Member], key: &str) -> Option<&'v Value> {
    members
        .iter()
        .find(|member| member.key == key)
        .map(|member| &member.value)
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;
    use indoc::{formatdoc, indoc};

    use super::{Package, PackageChange, diff_cargo_lock};
    use crate::structure::Fallback;
    use crate::view::Side;

    /// The registry every test package comes from but the Git ones.
    const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";

    /// A lockfile of `packages`, each a `[[package]]` record already spelled out.
    fn lockfile(packages: &[String]) -> String {
        let mut text = indoc! {"
            # This file is automatically @generated by Cargo.
            # It is not intended for manual editing.
            version = 4
        "}
        .to_owned();
        for package in packages {
            text.push('\n');
            text.push_str(package);
        }
        text
    }

    /// A registry package's record with `checksum`.
    fn registry(name: &str, version: &str, checksum: &str) -> String {
        formatdoc! {r#"
            [[package]]
            name = "{name}"
            version = "{version}"
            source = "{REGISTRY}"
            checksum = "{checksum}"
        "#}
    }

    /// Each change as one line: its kind, its package's name and its versions.
    fn described(old: &[String], new: &[String]) -> eyre::Result<Vec<String>> {
        let version = |package: &Package| match &package.source {
            Some(source) if source != REGISTRY => format!("{} ({source})", package.version),
            _ => package.version.clone(),
        };
        Ok(diff_cargo_lock(&lockfile(old), &lockfile(new))?
            .packages
            .iter()
            .map(|change| match change {
                PackageChange::Moved { old, new } => {
                    format!("{} {} -> {}", new.name, version(old), version(new))
                }
                PackageChange::Added { new } => format!("+ {} {}", new.name, version(new)),
                PackageChange::Removed { old } => format!("- {} {}", old.name, version(old)),
                PackageChange::Changed { new, keys, .. } => {
                    format!("{} {} changed {}", new.name, version(new), keys.join(", "))
                }
            })
            .collect())
    }

    /// One version moved reads as one move, whatever its checksum did, and what changed of it
    /// is its version's and its checksum's lines in each version.
    #[test]
    fn one_version_moved() -> eyre::Result<()> {
        let old = [
            registry("quill", "0.4.1", "aa"),
            registry("tallow", "1.0.216", "bb"),
        ];
        let new = [
            registry("quill", "0.4.1", "aa"),
            registry("tallow", "1.0.217", "cc"),
        ];
        assert_eq!(described(&old, &new)?, ["tallow 1.0.216 -> 1.0.217"]);

        let diff = diff_cargo_lock(&lockfile(&old), &lockfile(&new))?;
        let [Some(before), Some(after)] = diff.packages[0].records() else {
            eyre::bail!("a move has both records: {:?}", diff.packages);
        };
        // The header comments, `version = 4`, a blank line and `quill`'s record come first.
        assert_eq!(before.changed, [12..13, 14..15]);
        assert_eq!(after.changed, [12..13, 14..15]);
        // `tallow`'s record with the blank line before it, which parts it from `quill`'s.
        assert_eq!(diff.old_listed, std::slice::from_ref(&(9..15)));
        assert_eq!(diff.new_listed, std::slice::from_ref(&(9..15)));
        Ok(())
    }

    /// A package without a source never moves: Cargo records no path, so two versions of one
    /// name may be different packages.
    #[test]
    fn a_package_without_a_source() -> eyre::Result<()> {
        let local = |version: &str| {
            formatdoc! {r#"
                [[package]]
                name = "loom"
                version = "{version}"
            "#}
        };
        assert_eq!(
            described(&[local("0.1.0")], &[local("0.2.0")])?,
            ["+ loom 0.2.0", "- loom 0.1.0"]
        );
        Ok(())
    }

    /// A name from two sources is told apart by its sources wherever either version has both,
    /// though only one of them changed.
    #[test]
    fn a_name_from_two_sources() -> eyre::Result<()> {
        let private = |version: &str| {
            formatdoc! {r#"
                [[package]]
                name = "quill"
                version = "{version}"
                source = "registry+https://registry.example.com/index"
            "#}
        };
        let old = lockfile(&[registry("quill", "0.4.1", "aa"), private("0.4.1")]);
        let new = lockfile(&[registry("quill", "0.4.1", "aa"), private("0.5.0")]);
        let diff = diff_cargo_lock(&old, &new)?;
        assert_eq!(diff.packages.len(), 1);
        assert!(
            diff.shared_names.contains("quill"),
            "{:?}",
            diff.shared_names
        );
        Ok(())
    }

    /// A record split around another table shows what changed of it in its own declarations
    /// only, never in the table between them.
    #[test]
    fn a_record_split_around_another_table() -> eyre::Result<()> {
        let split = |note: &str, flag: bool| {
            formatdoc! {r#"
                [[package]]
                name = "quill"
                version = "0.4.1"

                [[patch.unused]]
                name = "{note}"

                [package.extra]
                flag = {flag}
            "#}
        };
        let diff = diff_cargo_lock(&split("one", false), &split("two", true))?;
        let [PackageChange::Changed { old, new, keys }] = diff.packages.as_slice() else {
            eyre::bail!("one package changed: {:?}", diff.packages);
        };
        assert_eq!(keys, &["extra"]);
        assert_eq!(old.changed, std::slice::from_ref(&(7..9)));
        assert_eq!(new.changed, std::slice::from_ref(&(7..9)));
        // The record's declarations, with the blank lines next to them, around the patch.
        assert_eq!(diff.new_listed, [0..4, 6..9]);
        Ok(())
    }

    /// A version the file does not have reads as empty, so an added lockfile lists its
    /// packages as added.
    #[test]
    fn an_added_lockfile() -> eyre::Result<()> {
        let new = [registry("quill", "0.4.1", "aa")];
        let diff = diff_cargo_lock("", &lockfile(&new))?;
        assert_eq!(diff.packages.len(), 1);
        assert!(matches!(diff.packages[0], PackageChange::Added { .. }));
        Ok(())
    }

    /// Several versions of one name pair as a move only when one is left on each side.
    #[test]
    fn several_versions_of_one_name() -> eyre::Result<()> {
        let versions = |versions: &[&str]| -> Vec<String> {
            versions
                .iter()
                .map(|version| registry("tallow", version, version))
                .collect()
        };
        // The kept version pairs with itself; the others are the one move left.
        assert_eq!(
            described(
                &versions(&["1.0.0", "2.0.0"]),
                &versions(&["2.0.0", "3.0.0"])
            )?,
            ["tallow 1.0.0 -> 3.0.0"]
        );
        // Nothing says which of two became which of the other two.
        assert_eq!(
            described(
                &versions(&["1.0.0", "2.0.0"]),
                &versions(&["3.0.0", "4.0.0"])
            )?,
            [
                "+ tallow 3.0.0",
                "+ tallow 4.0.0",
                "- tallow 1.0.0",
                "- tallow 2.0.0",
            ]
        );
        Ok(())
    }

    /// A package added, one removed and one renamed read as additions and removals, in the
    /// order of their names.
    #[test]
    fn added_and_removed_packages() -> eyre::Result<()> {
        let old = [
            registry("anvil", "2.0.0", "aa"),
            registry("quill", "0.4.1", "bb"),
            registry("wicker", "0.1.0", "cc"),
        ];
        let new = [
            registry("quill", "0.4.1", "bb"),
            registry("spindle", "0.3.1", "dd"),
            registry("wicker-core", "0.1.0", "cc"),
        ];
        assert_eq!(
            described(&old, &new)?,
            [
                "- anvil 2.0.0",
                "+ spindle 0.3.1",
                "- wicker 0.1.0",
                "+ wicker-core 0.1.0",
            ]
        );
        Ok(())
    }

    /// A checksum changed at the same version names what changed, so a republished package
    /// never reads as nothing; a record only laid out anew is no change.
    #[test]
    fn a_checksum_change_at_the_same_version() -> eyre::Result<()> {
        let old = [registry("tallow", "1.0.217", "aa")];
        let new = [registry("tallow", "1.0.217", "bb")];
        assert_eq!(described(&old, &new)?, ["tallow 1.0.217 changed checksum"]);

        let dependencies = |list: &str| {
            formatdoc! {r#"
                [[package]]
                name = "tallow"
                version = "1.0.217"
                dependencies = {list}
            "#}
        };
        assert_eq!(
            described(
                &[dependencies(r#"["quill"]"#)],
                &[dependencies(r#"["quill", "wick"]"#)]
            )?,
            ["tallow 1.0.217 changed dependencies"]
        );
        assert_eq!(
            described(
                &[dependencies(r#"["quill"]"#)],
                &[dependencies(indoc! {r#"
                    [
                     "quill",
                    ]"#})]
            )?,
            Vec::<String>::new()
        );
        Ok(())
    }

    /// A Git package whose pinned commit changed at the same version is another source: one
    /// removal and one addition.
    #[test]
    fn a_git_source_pin_change() -> eyre::Result<()> {
        let pinned = |commit: &str| {
            formatdoc! {r#"
                [[package]]
                name = "loom-weave"
                version = "0.3.0"
                source = "git+https://example.com/loom-weave?branch=main#{commit}"
            "#}
        };
        assert_eq!(
            described(&[pinned("1111111")], &[pinned("2222222")])?,
            [
                "+ loom-weave 0.3.0 (git+https://example.com/loom-weave?branch=main#2222222)",
                "- loom-weave 0.3.0 (git+https://example.com/loom-weave?branch=main#1111111)",
            ]
        );
        Ok(())
    }

    /// Only the lockfile formats whose package data the records hold are read: those Cargo
    /// marks with `version = 3` or `4`, and the unmarked one before them, but not its first,
    /// which keeps a package in `[root]` and checksums in `[metadata]`.
    #[test]
    fn only_the_formats_cargo_writes() -> eyre::Result<()> {
        let packages = [registry("quill", "0.4.1", "aa")];
        let marked = lockfile(&packages);
        let unmarked = marked.replacen("version = 4\n", "", 1);
        let next = marked.replacen("version = 4", "version = 5", 1);
        assert_eq!(diff_cargo_lock(&unmarked, &marked)?.packages, []);
        assert_eq!(
            diff_cargo_lock(&marked, &next),
            Err(Fallback::LockfileFormat {
                side: Side::Head,
                found: "5".to_owned()
            })
        );
        let checksums = formatdoc! {r#"
            {unmarked}
            [metadata]
            "checksum quill 0.4.1 (registry+https://example.com/index)" = "aa"
        "#};
        assert_eq!(
            diff_cargo_lock(&checksums, &unmarked),
            Err(Fallback::LegacyLockfile {
                side: Side::Base,
                table: "metadata".to_owned()
            })
        );
        let root = formatdoc! {r#"
            [root]
            name = "loom"
            version = "0.1.0"

            {unmarked}"#};
        assert_eq!(
            diff_cargo_lock(&unmarked, &root),
            Err(Fallback::LegacyLockfile {
                side: Side::Head,
                table: "root".to_owned()
            })
        );
        Ok(())
    }

    /// A lockfile the summary cannot read says which version and where.
    #[test]
    fn an_unreadable_lockfile() {
        let valid = lockfile(&[registry("quill", "0.4.1", "aa")]);
        let unparsed = formatdoc! {"
            {valid}
            [[package]
        "};
        assert_eq!(
            diff_cargo_lock(&valid, &unparsed),
            Err(Fallback::Toml {
                side: Side::Head,
                line: 11
            })
        );
        let unnamed = lockfile(&[indoc! {r#"
            [[package]]
            version = "0.4.1"
        "#}
        .to_owned()]);
        assert_eq!(
            diff_cargo_lock(&unnamed, &valid),
            Err(Fallback::Package {
                side: Side::Base,
                line: 5
            })
        );
        let twice = lockfile(&[
            registry("quill", "0.4.1", "aa"),
            registry("quill", "0.4.1", "bb"),
        ]);
        assert_eq!(
            diff_cargo_lock(&valid, &twice),
            Err(Fallback::RepeatedPackage {
                side: Side::Head,
                line: 11
            })
        );
    }
}
