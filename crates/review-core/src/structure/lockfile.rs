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
//! - Every other record is an addition or a removal: a package renamed, or a Git package whose
//!   pinned commit changed, which is part of its source.
//!
//! What changed outside the packages, such as the lockfile's own `version` or a comment, is
//! found by its data too, as the lines that hold it, so a reader of the packages learns that the
//! text holds more.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use super::align::{Budget, Element};
use super::tree::{Document, Member, Shape, Value, line_at};
use super::{Fallback, Limits, toml};
use crate::view::Side;

/// A package as one version of a lockfile records it.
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
    /// The zero-based lines of its record in that version, from its `[[package]]` header
    /// through its last member.
    pub lines: Range<usize>,
}

/// What changed between two versions of a lockfile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LockfileDiff {
    /// The package changes, in the order of their packages' names; one name's in the new
    /// version's order, its removals last.
    pub packages: Vec<PackageChange>,
    /// The zero-based lines of the old version that hold what changed outside the packages: a
    /// member of the lockfile other than `package`, such as its `version`, that the new version
    /// has otherwise or not at all, and a comment the new version does not have.
    pub old_outside: Vec<Range<usize>>,
    /// The zero-based lines of the new version that hold what changed outside the packages, as
    /// [`Self::old_outside`] says of the old one.
    pub new_outside: Vec<Range<usize>>,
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

/// Compares `old` with `new`, two versions of a `Cargo.lock`, package by package, and finds
/// where they differ outside the packages.
///
/// # Errors
///
/// Returns a [`Fallback`] when a version is not valid TOML or exceeds the reader's bounds,
/// [`Fallback::Package`] when it has a package without a name and a version as strings or a
/// `package` that is no list of tables, and [`Fallback::RepeatedPackage`] when it lists one
/// name, source and version twice.
pub fn diff_cargo_lock(old: &str, new: &str) -> Result<LockfileDiff, Fallback> {
    let limits = Limits::default();
    let old_document = toml::read(old, Side::Base, &limits)?;
    let new_document = toml::read(new, Side::Head, &limits)?;
    let old_records = records(&old_document, Side::Base)?;
    let new_records = records(&new_document, Side::Head)?;
    let budget = Budget::new(&limits);
    let old_by_identity: HashMap<Identity<'_>, &Record<'_>> = old_records
        .iter()
        .map(|record| (record.identity(), record))
        .collect();

    // Records with the same name, source and version
    let mut paired: HashSet<Identity<'_>> = HashSet::new();
    let mut new_left = Vec::new();
    let mut changes = Vec::new();
    for record in &new_records {
        let Some(before) = old_by_identity.get(&record.identity()) else {
            new_left.push(record);
            continue;
        };
        paired.insert(record.identity());
        let keys = changed_keys(
            &old_document,
            before.value,
            &new_document,
            record.value,
            &budget,
        );
        if !keys.is_empty() {
            changes.push(PackageChange::Changed {
                old: before.package.clone(),
                new: record.package.clone(),
                keys,
            });
        }
    }
    let old_left: Vec<&Record<'_>> = old_records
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
    let moved_from = |record: &Record<'_>| left.get(&record.origin()).and_then(Left::moved);

    // Moves and additions in the new version's order, then removals in the old one's
    for record in new_left {
        changes.push(match moved_from(record) {
            Some(before) => PackageChange::Moved {
                old: before.package.clone(),
                new: record.package.clone(),
            },
            None => PackageChange::Added {
                new: record.package.clone(),
            },
        });
    }
    for record in old_left {
        if moved_from(record).is_none() {
            changes.push(PackageChange::Removed {
                old: record.package.clone(),
            });
        }
    }
    changes.sort_by(|left, right| left.name().cmp(right.name()));
    Ok(LockfileDiff {
        packages: changes,
        old_outside: outside(&old_document, &new_document, &budget),
        new_outside: outside(&new_document, &old_document, &budget),
    })
}

/// The lines of `document` that hold what `other`, the lockfile's other version, has otherwise
/// or not at all outside the packages: its members other than `package`, and its comments.
fn outside(document: &Document<'_>, other: &Document<'_>, budget: &Budget) -> Vec<Range<usize>> {
    let (Shape::Object(members), Shape::Object(others)) = (&document.root.shape, &other.root.shape)
    else {
        return Vec::new();
    };
    let changed = members.iter().filter(|member| {
        member.key != "package"
            && find(others, &member.key).is_none_or(|kept| {
                Element {
                    document,
                    value: &member.value,
                    budget,
                } != Element {
                    document: other,
                    value: kept,
                    budget,
                }
            })
    });
    let kept: HashSet<&str> = other
        .trivia
        .comments
        .iter()
        .filter_map(|bytes| comment(other.source, bytes))
        .collect();
    let comments =
        document.trivia.comments.iter().filter(|bytes| {
            comment(document.source, bytes).is_none_or(|text| !kept.contains(text))
        });
    changed
        .flat_map(|member| document.fragments(&member.value, Some(member)))
        .chain(comments.cloned())
        .map(|bytes| lines(document.source, &bytes))
        .collect()
}

/// The zero-based lines of `source` that `bytes` spans.
fn lines(source: &str, bytes: &Range<usize>) -> Range<usize> {
    let last = bytes.end.saturating_sub(1).max(bytes.start);
    line_at(source, bytes.start) - 1..line_at(source, last)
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

/// A package's record as read, with its value in the document, whose other members a change
/// at the same version is told by.
struct Record<'d> {
    package: Package,
    value: &'d Value,
}

impl Record<'_> {
    fn identity(&self) -> Identity<'_> {
        Identity {
            origin: self.origin(),
            version: &self.package.version,
        }
    }

    fn origin(&self) -> Origin<'_> {
        Origin {
            name: &self.package.name,
            source: self.package.source.as_deref(),
        }
    }
}

/// The package records of `document`, the `side` version of a lockfile, in order; none when it
/// has no `package` list, as a lockfile of a workspace without packages has none.
fn records<'d>(document: &'d Document<'d>, side: Side) -> Result<Vec<Record<'d>>, Fallback> {
    let unreadable = |bytes: &Range<usize>| Fallback::Package {
        side,
        line: line_at(document.source, bytes.start),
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
    let mut seen: HashSet<Identity<'_>> = HashSet::new();
    let mut records = Vec::with_capacity(elements.len());
    for element in elements {
        let Shape::Object(fields) = &element.shape else {
            return Err(unreadable(&element.bytes));
        };
        let text = |key: &str| {
            fields
                .iter()
                .find(|field| field.key == key)
                .map(|field| string(document, &field.value))
        };
        let (Some(Some(name)), Some(Some(version))) = (text("name"), text("version")) else {
            return Err(unreadable(&element.bytes));
        };
        let source = match text("source") {
            None => None,
            Some(Some(source)) => Some(source),
            Some(None) => return Err(unreadable(&element.bytes)),
        };
        records.push(Record {
            package: Package {
                name,
                version,
                source,
                lines: lines(document.source, &element.bytes),
            },
            value: element,
        });
    }
    for record in &records {
        if !seen.insert(record.identity()) {
            return Err(Fallback::RepeatedPackage {
                side,
                line: record.package.lines.start + 1,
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

/// The members of `old` and `new`, two records of one package, whose values differ or that
/// only one has: the new record's in its order, then the old one's.
fn changed_keys(
    old_document: &Document<'_>,
    old: &Value,
    new_document: &Document<'_>,
    new: &Value,
    budget: &Budget,
) -> Vec<String> {
    let (Shape::Object(old_members), Shape::Object(new_members)) = (&old.shape, &new.shape) else {
        return Vec::new();
    };
    let same = |old: &Value, new: &Value| {
        Element {
            document: old_document,
            value: old,
            budget,
        } == Element {
            document: new_document,
            value: new,
            budget,
        }
    };
    let changed = new_members.iter().filter(|member| {
        find(old_members, &member.key).is_none_or(|before| !same(before, &member.value))
    });
    let removed = old_members
        .iter()
        .filter(|member| find(new_members, &member.key).is_none());
    changed
        .chain(removed)
        .map(|member| member.key.clone())
        .collect()
}

/// The text of the comment at `bytes` in `source`, without the whitespace around it.
fn comment<'s>(source: &'s str, bytes: &Range<usize>) -> Option<&'s str> {
    source.get(bytes.clone()).map(str::trim)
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

    /// One version moved reads as one move, whatever its checksum did, and its lines are its
    /// record's in each version.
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

        let changes = diff_cargo_lock(&lockfile(&old), &lockfile(&new))?.packages;
        let [Some(before), Some(after)] = changes[0].records() else {
            eyre::bail!("a move has both records: {changes:?}");
        };
        // The header comments, `version = 4`, a blank line and `quill`'s record come first.
        assert_eq!(before.lines, 10..15);
        assert_eq!(after.lines, 10..15);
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

    /// The lockfile's own version and a comment that changed are found outside the packages,
    /// by their lines; a comment that only moved is no change.
    #[test]
    fn changes_outside_the_packages() -> eyre::Result<()> {
        let packages = [registry("quill", "0.4.1", "aa")];
        let old = lockfile(&packages);
        let new = old.replacen("version = 4", "version = 5", 1).replacen(
            "# It is not intended",
            "# It is never intended",
            1,
        );
        let diff = diff_cargo_lock(&old, &new)?;
        assert_eq!(diff.packages, []);
        assert_eq!(diff.old_outside, [2..3, 1..2]);
        assert_eq!(diff.new_outside, [2..3, 1..2]);

        let unchanged = diff_cargo_lock(&old, &old)?;
        assert_eq!(unchanged, super::LockfileDiff::default());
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
