//! Compares two versions of a JSON, TOML or YAML document by path, for a view that lists what
//! changed in the data instead of in the lines.
//!
//! [`diff_json`] reads both versions as strict RFC 8259 JSON, [`diff_toml`] as TOML 1.1 and
//! [`diff_yaml`] as a stream of YAML 1.2 documents, and each reports each change as a
//! [`DataEdit`] at a [`DataPath`], with the exact bytes of the values on each side.
//! A document it cannot read exactly, or whose comparison would exceed its bounds, is a
//! [`Fallback`]: the text view must show it instead.
//! [`diff_cargo_lock`] reads a `Cargo.lock` as TOML and compares it package by package instead,
//! since its packages' places in their array say nothing.
//!
//! The comparison never hides a change in the source and never guesses:
//!
//! - Values whose tokens are equal are unchanged, so re-indenting or re-wrapping shows nothing.
//! - Scalars compare by their source text, never by their parsed value, so `1` and `1.0`
//!   differ, and so do TOML's `'x'` and `"x"`, or `1_000` and `1000`; a YAML scalar compares by
//!   its text and by what it decodes to, which a block scalar's indentation can change.
//! - Object and table members match by their decoded key; a key spelled with other escapes
//!   replaces its member, where a key and its value are spelled together.
//! - A TOML table compares by its members wherever the document declares them, so the same
//!   data under a header or under dotted keys is the same, and only its text says how it is
//!   spelled.
//! - Array elements align by a sequence diff over equal elements; a lone changed element
//!   compares in place, and every other change is removals and additions.
//! - In JSON, a value removed at one path and added unchanged at another is a
//!   [`DataEdit::Move`] only when its tokens occur as a value exactly once in each version, one
//!   of its ends was removed or added whole, and its keys are spelled alike if either has
//!   escapes.
//!   A value edited while it moved, or one with a copy elsewhere, shows as removed and added,
//!   and so does one removed and added at the same path, and any TOML or YAML value that moved.
//! - A YAML file is an ordered list of documents, its paths starting at a document's index:
//!   documents with equal data anchor each other in order, and between two anchors those left
//!   pair by position where both versions have as many, compared by path, and are removed or
//!   added whole where they have not.

mod align;
mod compare;
pub(crate) mod coverage;
mod json;
mod lockfile;
mod moves;
mod render;
mod toml;
mod tree;
mod yaml;

use std::fmt;
use std::ops::Range;

pub use lockfile::{LockfileDiff, Package, PackageChange, diff_cargo_lock};
pub use render::{LineStarts, Rendered, rendered};

use crate::view::Side;

/// One step of a [`DataPath`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PathPart {
    /// An object member, by its key with escapes decoded.
    Key(String),
    /// An array element, by its zero-based index.
    Index(usize),
}

/// The path from a document's root to one of its values.
///
/// It renders as a [JSON Pointer][rfc6901], the root as an empty string.
/// A key that looks like an index renders as that index does; the parts tell them apart.
///
/// [rfc6901]: https://datatracker.ietf.org/doc/html/rfc6901
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct DataPath(Vec<PathPart>);

impl DataPath {
    /// The steps from the root, outermost first; empty for the root.
    #[must_use]
    pub fn parts(&self) -> &[PathPart] {
        &self.0
    }
}

impl From<Vec<PathPart>> for DataPath {
    fn from(parts: Vec<PathPart>) -> Self {
        Self(parts)
    }
}

impl fmt::Display for DataPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for part in &self.0 {
            match part {
                PathPart::Key(key) => {
                    formatter.write_str("/")?;
                    for letter in key.chars() {
                        match letter {
                            '~' => formatter.write_str("~0")?,
                            '/' => formatter.write_str("~1")?,
                            other => fmt::Write::write_char(formatter, other)?,
                        }
                    }
                }
                PathPart::Index(index) => write!(formatter, "/{index}")?,
            }
        }
        Ok(())
    }
}

/// The formats a document can be compared in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum DataFormat {
    /// Strict RFC 8259 JSON, compared by [`diff_json`].
    #[default]
    Json,
    /// TOML 1.1, compared by [`diff_toml`].
    Toml,
    /// A stream of YAML 1.2 documents, compared by [`diff_yaml`].
    Yaml,
}

/// A value in one version of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    /// The value's path in that version.
    pub path: DataPath,
    /// The whole value, as byte offsets into that version's source; for a TOML table, from
    /// the start of its first fragment to the end of its last, which may hold other values.
    /// A YAML block sequence's element starts at its `-`, and a YAML document at its `---`
    /// and ends with its `...`, where it has them.
    pub bytes: Range<usize>,
    /// The member's key as its declaration spells it, as byte offsets into that version's
    /// source, when the value is an object or table member: a JSON or YAML key with its quotes,
    /// a TOML key-value pair's whole key, dotted parts included, or the key that first names a
    /// TOML table, in a header or a dotted key.
    pub key: Option<Range<usize>>,
    /// For TOML and YAML, the stretches of that version's source that declare the value, as
    /// byte offsets, in order, those apart only by whitespace and comments joined: one for a
    /// scalar, an array or an inline table, or any YAML value, its key through its value when
    /// it is a member; for a TOML table, its header, if it has one, and the declarations of its
    /// members, wherever they are.
    /// None for JSON, whose value is its bytes, from its key when it is a member.
    pub fragments: Vec<Range<usize>>,
}

/// An object or table member's key in one version of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    /// The key with its escapes decoded.
    pub name: String,
    /// The key as spelled where it first names the member, as byte offsets into that version's
    /// source: a JSON or YAML key with its quotes, or the part of a TOML key or header that
    /// names it.
    pub bytes: Range<usize>,
    /// The member's value, as byte offsets into that version's source, as [`Location::bytes`]
    /// says.
    pub value: Range<usize>,
    /// The stretches that declare the member, as [`Location::fragments`] says: none for JSON.
    pub fragments: Vec<Range<usize>>,
}

/// The object or array that holds a moved value, in one version of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    /// The whole object or array, as byte offsets into that version's source.
    pub bytes: Range<usize>,
    /// Its key with its quotes, as byte offsets into that version's source, when it is an
    /// object member.
    pub key: Option<Range<usize>>,
}

/// One change between two versions of a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DataEdit {
    /// A value only the new version has: an object member or an array element.
    Add {
        /// Where it is in the new version.
        new: Location,
    },
    /// A value only the old version has: an object member or an array element.
    Remove {
        /// Where it was in the old version.
        old: Location,
    },
    /// A value replaced whole: a scalar spelled differently, a value of another type, or a
    /// member whose key is spelled with other escapes.
    Replace {
        /// The old value.
        old: Location,
        /// The value in its place.
        new: Location,
    },
    /// An object whose members kept in both versions appear in another order.
    ///
    /// Only the order of kept members counts; added and removed members are edits of their own.
    KeyOrder {
        /// The object's path in the new version.
        path: DataPath,
        /// The keys of the kept members in their old order.
        old: Vec<Key>,
        /// The keys of the kept members in their new order.
        new: Vec<Key>,
    },
    /// A value removed at one path and added at another, unchanged: its tokens are equal and
    /// occur as a value exactly once in each version, one of its ends was removed or added
    /// whole, and its keys are spelled alike if either has escapes.
    Move {
        /// Where it was in the old version.
        old: Location,
        /// Where it is in the new version.
        new: Location,
        /// The object or array it was in, in the old version.
        old_container: Holder,
        /// The object or array it is in, in the new version.
        new_container: Holder,
    },
    /// An object or array removed or added, of which moves took or brought some values.
    ///
    /// The edits after it list its other values, each whole or split in turn, while its moved
    /// values show as their moves, so each value shows once.
    Container {
        /// The version that has it: the old one for a removed container, the new one for an
        /// added one.
        side: Side,
        /// Its path in that version.
        path: DataPath,
        /// The whole object or array, its brackets included, as byte offsets into that
        /// version's source.
        bytes: Range<usize>,
        /// The member's key with its quotes, as byte offsets into that version's source, when
        /// the container is an object member.
        key: Option<Range<usize>>,
    },
}

/// Every change between two versions of a document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StructuralDiff {
    /// The changes in the new version's document order, each removal after the old value that
    /// preceded it, and an object's [`DataEdit::KeyOrder`] before the changes inside it.
    /// A move is where its value is in the new version, and a split container's
    /// [`DataEdit::Container`] is where the container would be, before the edits of its values.
    /// A TOML table is where its first fragment is.
    pub edits: Vec<DataEdit>,
    /// The format the versions were compared in.
    pub format: DataFormat,
    /// What the old version spells beside its data; nothing for JSON.
    pub old_trivia: Trivia,
    /// What the new version spells beside its data; nothing for JSON.
    pub new_trivia: Trivia,
}

/// What a TOML or YAML version spells beside its data, which a view that approves what it
/// shows must leave to the text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trivia {
    /// Every comment, as byte offsets into the version's source, in order: in TOML as its
    /// parser reads them; in YAML, whose parser reports none, every `#` at the start of a line
    /// or after a space or a tab, through the end of its line, which may also be text inside a
    /// string.
    pub comments: Vec<Range<usize>>,
    /// Every comma that separates the values of a TOML array or inline table, or of a YAML flow
    /// sequence or mapping, in order; none inside a string or a comment.
    pub commas: Vec<Comma>,
    /// The `---` and `...` markers of every YAML document with no content, in order: an empty
    /// document holds no data its consumers agree on, since some read it as null and others
    /// skip it.
    pub markers: Vec<Range<usize>>,
}

/// A comma that separates the values of a TOML array or inline table, or of a YAML flow
/// sequence or mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Comma {
    /// Where it is, as a byte offset into the version's source.
    pub at: usize,
    /// Whether it is trailing: the collection closes after it, past whitespace and comments,
    /// so it separates nothing.
    pub trailing: bool,
}

/// Why a document must be shown as text instead of compared by path.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Fallback {
    /// A version is empty or only whitespace.
    #[error("the {} version is empty", version(*.side))]
    Empty {
        /// The version.
        side: Side,
    },
    /// A version does not parse as JSON.
    #[error("the {} version is not valid JSON at line {line}", version(*.side))]
    Syntax {
        /// The version.
        side: Side,
        /// The one-based line of the first error.
        line: usize,
    },
    /// A version has a comment, which JSON does not allow.
    #[error("the {} version has a comment at line {line}", version(*.side))]
    Comment {
        /// The version.
        side: Side,
        /// The one-based line of the comment.
        line: usize,
    },
    /// A version has more than one top-level value.
    #[error("the {} version has a second top-level value at line {line}", version(*.side))]
    ExtraValue {
        /// The version.
        side: Side,
        /// The one-based line of the second value.
        line: usize,
    },
    /// A version has a number spelled as JSON does not allow, such as `1.`.
    #[error("the {} version has an invalid number at line {line}", version(*.side))]
    Number {
        /// The version.
        side: Side,
        /// The one-based line of the number.
        line: usize,
    },
    /// A version has a string with an invalid escape, an unpaired surrogate or a raw control
    /// character.
    #[error("the {} version has an invalid string at line {line}", version(*.side))]
    String {
        /// The version.
        side: Side,
        /// The one-based line of the string.
        line: usize,
    },
    /// A version has a character between tokens that JSON does not allow, such as a byte order
    /// mark or a non-breaking space.
    #[error("the {} version has an invalid character at line {line}", version(*.side))]
    Character {
        /// The version.
        side: Side,
        /// The one-based line of the character.
        line: usize,
    },
    /// A version has an object with the same key twice, after decoding escapes.
    #[error("the {} version repeats the key {path}", version(*.side))]
    DuplicateKey {
        /// The version.
        side: Side,
        /// The path of the repeated member.
        path: DataPath,
    },
    /// A version is not valid TOML 1.1: it does not parse, or it breaks one of TOML's rules,
    /// such as a key or a table defined twice, or a bad escape.
    #[error("the {} version is not valid TOML at line {line}", version(*.side))]
    Toml {
        /// The version.
        side: Side,
        /// The one-based line of the first error.
        line: usize,
    },
    /// A lockfile version has a package without a name and a version as strings, or a
    /// `package` that is no list of tables.
    #[error(
        "the {} version has a package without a name and a version at line {line}",
        version(*.side)
    )]
    Package {
        /// The version.
        side: Side,
        /// The one-based line where the package starts.
        line: usize,
    },
    /// A lockfile version is in a format Cargo does not write: Cargo marks those it writes with
    /// `version = 3` or `4`, and none before them.
    #[error("the {} version has lockfile format {found}, which is not read", version(*.side))]
    LockfileFormat {
        /// The version.
        side: Side,
        /// The format it names, as spelled.
        found: String,
    },
    /// A lockfile version keeps package data where only Cargo's first lockfile format kept it,
    /// which the comparison does not read: a package in `[root]` or checksums in `[metadata]`.
    #[error(
        "the {} version keeps package data in [{table}], as Cargo's first lockfile format did, \
         which is not read",
        version(*.side)
    )]
    LegacyLockfile {
        /// The version.
        side: Side,
        /// The table that holds it, `root` or `metadata`.
        table: String,
    },
    /// A lockfile version lists one package, by its name, source and version, twice.
    #[error("the {} version lists a package twice, again at line {line}", version(*.side))]
    RepeatedPackage {
        /// The version.
        side: Side,
        /// The one-based line where it starts the second time.
        line: usize,
    },
    /// A version nests objects and arrays deeper than the comparison reads.
    #[error("the {} version nests deeper than {limit} levels", version(*.side))]
    TooDeep {
        /// The version.
        side: Side,
        /// The deepest nesting read.
        limit: usize,
    },
    /// A version has more values than the comparison reads.
    #[error("the {} version has more than {limit} values", version(*.side))]
    TooLarge {
        /// The version.
        side: Side,
        /// The most values read.
        limit: usize,
    },
    /// Comparing the versions would take more work, or give more edits, than the comparison
    /// allows.
    #[error("the versions differ too much to compare")]
    TooComplex,
    /// A version is not valid YAML, or spells something the comparison does not read exactly,
    /// such as an anchor or a tag.
    #[error("the {} version {reason} at line {line}", version(*.side))]
    Yaml {
        /// The version.
        side: Side,
        /// What the comparison found there.
        reason: YamlReason,
        /// The one-based line where it is.
        line: usize,
    },
}

/// What a YAML version holds that the comparison does not read, beyond its bounds.
///
/// Each would make the data depend on more than the text at a value's path: an anchor and its
/// aliases share a value, a merge key copies another mapping's members, a tag or a directive
/// changes how a value is read, a key that is no string matches another key only by what a
/// loader makes of it, and a repeated key leaves the loader to pick one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YamlReason {
    /// The version does not parse as YAML.
    Syntax,
    /// An anchor, such as `&base`; an alias, such as `*base`, needs one before it.
    Anchor,
    /// A merge key, `<<` unquoted.
    MergeKey,
    /// An explicit tag, such as `!!binary` or `!Ref`.
    Tag,
    /// A directive, `%YAML` or `%TAG`.
    Directive,
    /// A key that is a sequence or a mapping, or that `?` introduces.
    ComplexKey,
    /// A plain key the YAML 1.2 Core schema reads as no string, such as `012`, `true`, `~` or
    /// `.inf`.
    NonStringKey,
    /// A mapping with the same key twice.
    DuplicateKey,
    /// A layout the comparison does not read exactly, though the parser does.
    Unsupported,
}

impl fmt::Display for YamlReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Syntax => "is not valid YAML",
            Self::Anchor => "has a YAML anchor",
            Self::MergeKey => "has a YAML merge key",
            Self::Tag => "has a YAML tag",
            Self::Directive => "has a YAML directive",
            Self::ComplexKey => "has a complex YAML key",
            Self::NonStringKey => "has a YAML key that is no string",
            Self::DuplicateKey => "repeats a YAML key",
            Self::Unsupported => "has YAML the data view does not read",
        })
    }
}

/// How a [`Fallback`] names a version.
fn version(side: Side) -> &'static str {
    match side {
        Side::Base => "old",
        Side::Head => "new",
    }
}

/// The bounds that keep a comparison fast on any document under the blob ceiling.
#[derive(Debug, Clone)]
pub(crate) struct Limits {
    /// The most objects and arrays a value may nest in.
    pub depth: usize,
    /// The most values a version may have.
    pub values: usize,
    /// The most tokens that confirming equal values may compare, across the whole comparison.
    pub work: usize,
    /// The largest sum of the products of the lengths of the stretches of array elements the
    /// histogram diff aligns, across the whole comparison; stretches beyond it align more
    /// coarsely.
    pub alignment: usize,
    /// The most bytes the edits' locations and keys may hold in all, their paths' keys among
    /// them, which bounds the memory of a result with many edits under long keys or deep in a
    /// document; the moves pass spends from it too.
    pub output: usize,
    /// What pairing moves may spend in all: values visited, values indexed, tokens compared
    /// and path steps made; past it, the edits stand without moves.
    pub moves: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            depth: 256,
            values: 1 << 20,
            work: 1 << 26,
            alignment: 1 << 26,
            output: 1 << 27,
            moves: 1 << 26,
        }
    }
}

/// Compares `old` with `new`, two versions of a JSON document, by path.
///
/// Both versions must be strict RFC 8259 JSON of one top-level value, without comments or
/// duplicate keys.
/// The work is bounded for any document under the blob ceiling: nesting depth and value count
/// per version, the tokens compared to confirm equal values, the size of the array stretches a
/// histogram diff aligns, and the bytes the edits hold.
/// A long stretch past that budget is cut at the elements that occur once on each side, and
/// what is still past it shows as removals and additions.
/// Pairing moves has a budget of its own, and the edits it makes count towards the bytes the
/// edits hold; past either, the changes show without moves.
///
/// # Errors
///
/// Returns a [`Fallback`] naming the first version that is not strict JSON and why, or the bound
/// the comparison would exceed.
pub fn diff_json(old: &str, new: &str) -> Result<StructuralDiff, Fallback> {
    diff_json_within(old, new, &Limits::default())
}

/// Compares `old` with `new` as [`diff_json`] does, within `limits`.
pub(crate) fn diff_json_within(
    old: &str,
    new: &str,
    limits: &Limits,
) -> Result<StructuralDiff, Fallback> {
    let old = json::read(old, Side::Base, limits)?;
    let new = json::read(new, Side::Head, limits)?;
    compare_read(&old, &new, limits)
}

/// Compares two read versions of a JSON document by path, then pairs the moves between them.
fn compare_read(
    old: &tree::Document<'_>,
    new: &tree::Document<'_>,
    limits: &Limits,
) -> Result<StructuralDiff, Fallback> {
    let budget = align::Budget::new(limits);
    let edits = compare::Comparison::run(old, new, &budget)?;
    let edits = moves::pair(old, new, edits, limits.moves, &budget);
    Ok(StructuralDiff {
        edits,
        ..StructuralDiff::default()
    })
}

/// Compares `old` with `new`, two versions of a TOML document, by path.
///
/// Both versions must be valid TOML 1.1, as a conforming parser reads it: no key or table
/// defined twice, no dotted key extending a table a header defined, no bad escape.
/// The comparison is bounded as [`diff_json`]'s is, but pairs no moves: a value that moved
/// shows as removed where it was and added where it is.
/// Each edit's locations carry the fragments that declare its values, and the diff carries
/// each version's comments, which a view that approves what it shows must leave to the text.
///
/// # Errors
///
/// Returns [`Fallback::Toml`] naming the first version that is not valid TOML and the line of
/// its first error, or the bound the comparison would exceed.
pub fn diff_toml(old: &str, new: &str) -> Result<StructuralDiff, Fallback> {
    diff_toml_within(old, new, &Limits::default())
}

/// Compares `old` with `new` as [`diff_toml`] does, within `limits`.
pub(crate) fn diff_toml_within(
    old: &str,
    new: &str,
    limits: &Limits,
) -> Result<StructuralDiff, Fallback> {
    let old = toml::read(old, Side::Base, limits)?;
    let new = toml::read(new, Side::Head, limits)?;
    let budget = align::Budget::new(limits);
    let edits = compare::Comparison::run(&old, &new, &budget)?;
    Ok(StructuralDiff {
        edits,
        format: DataFormat::Toml,
        old_trivia: old.trivia,
        new_trivia: new.trivia,
    })
}

/// Compares `old` with `new`, two versions of a YAML file, by path.
///
/// Each version is read as a stream of YAML 1.2 documents, an ordered list whose paths start
/// at a document's index, such as `/0/spec/replicas`, even in a file of one document.
/// Documents with equal data anchor each other in order; between two anchors, or before the
/// first or after the last, the documents left pair by position where both versions have as
/// many, each pair compared by path, and are removed or added whole where they have not.
/// So a value changed in one document of several shows at its path, such as `/1/spec/replicas`.
/// Each document reads the subset of YAML whose data is its text: block and flow mappings and
/// sequences, string keys under the YAML 1.2 Core schema, and scalars, which compare by their
/// whole spelling and by what they decode to.
/// The comparison is bounded as [`diff_json`]'s is, and pairs no moves.
/// Each edit's locations carry the fragments that declare its values, and the diff carries
/// each version's possible comments, the commas of its flow collections and the markers of its
/// empty documents, which a view that approves what it shows must leave to the text.
///
/// # Errors
///
/// Returns [`Fallback::Yaml`] naming the first version that does not parse or holds what the
/// comparison does not read, such as an anchor, a merge key, a tag, a directive, a key that is
/// no string or a repeated key, with the reason and its line, or the bound the comparison would
/// exceed.
pub fn diff_yaml(old: &str, new: &str) -> Result<StructuralDiff, Fallback> {
    diff_yaml_within(old, new, &Limits::default())
}

/// Compares `old` with `new` as [`diff_yaml`] does, within `limits`.
pub(crate) fn diff_yaml_within(
    old: &str,
    new: &str,
    limits: &Limits,
) -> Result<StructuralDiff, Fallback> {
    let old = yaml::read(old, Side::Base, limits)?;
    let new = yaml::read(new, Side::Head, limits)?;
    let budget = align::Budget::new(limits);
    let edits = compare::Comparison::run(&old, &new, &budget)?;
    Ok(StructuralDiff {
        edits,
        format: DataFormat::Yaml,
        old_trivia: old.trivia,
        new_trivia: new.trivia,
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use color_eyre::eyre;
    use indoc::indoc;

    use super::{
        DataEdit, DataPath, Fallback, Key, Limits, Location, PathPart, StructuralDiff, diff_json,
        diff_json_within,
    };
    use crate::view::Side;

    /// The source text of `location` in `source`.
    pub(super) fn slice<'a>(source: &'a str, location: &Location) -> &'a str {
        &source[location.bytes.clone()]
    }

    /// Each edit between `old` and `new` as one line of what it shows.
    pub(super) fn described(old: &str, new: &str) -> eyre::Result<Vec<String>> {
        Ok(describe(old, new, &diff_json(old, new)?))
    }

    /// Each edit of `diff`, between `old` and `new`, as one line of what it shows; a move by
    /// its paths alone, and a split container by its version and path.
    pub(super) fn describe(old: &str, new: &str, diff: &StructuralDiff) -> Vec<String> {
        diff.edits
            .iter()
            .map(|edit| match edit {
                DataEdit::Add { new: added } => {
                    format!("add {} {}", added.path, slice(new, added))
                }
                DataEdit::Remove { old: removed } => {
                    format!("remove {} {}", removed.path, slice(old, removed))
                }
                DataEdit::Replace {
                    old: before,
                    new: after,
                } => format!(
                    "replace {} {} -> {} {}",
                    before.path,
                    slice(old, before),
                    after.path,
                    slice(new, after)
                ),
                DataEdit::KeyOrder {
                    path,
                    old: before,
                    new: after,
                } => {
                    let keys = |keys: &[Key]| {
                        keys.iter()
                            .map(|key| key.name.as_str())
                            .collect::<Vec<_>>()
                            .join(",")
                    };
                    format!("order {path} {} -> {}", keys(before), keys(after))
                }
                DataEdit::Move {
                    old: before,
                    new: after,
                    ..
                } => format!("move {} -> {}", before.path, after.path),
                DataEdit::Container {
                    side, path, bytes, ..
                } => {
                    let (version, source) = match side {
                        Side::Base => ("old", old),
                        Side::Head => ("new", new),
                    };
                    assert!(
                        matches!(&source[bytes.start..=bytes.start], "{" | "["),
                        "a container opens"
                    );
                    format!("container {version} {path}")
                }
            })
            .collect()
    }

    /// Reordering an object's members alone is one key-order edit and nothing else.
    #[test]
    fn a_reorder_alone_is_one_key_order_edit() -> eyre::Result<()> {
        let old = r#"{"a": 1, "b": {"x": true}, "c": null}"#;
        let new = r#"{"c": null, "a": 1, "b": {"x": true}}"#;
        assert_eq!(described(old, new)?, ["order  a,b,c -> c,a,b"]);
        let diff = diff_json(old, new)?;
        let [DataEdit::KeyOrder { new: keys, .. }] = diff.edits.as_slice() else {
            eyre::bail!("expected one key order, got {:?}", diff.edits);
        };
        let spelled: Vec<&str> = keys.iter().map(|key| &new[key.bytes.clone()]).collect();
        assert_eq!(spelled, [r#""c""#, r#""a""#, r#""b""#]);
        Ok(())
    }

    /// Added and removed members show at their paths, a removal where it was.
    #[test]
    fn added_and_removed_members_show_at_their_paths() -> eyre::Result<()> {
        let old = r#"{"keep": 1, "gone": [1, 2], "last": 3}"#;
        let new = r#"{"keep": 1, "last": 3, "new": {"deep": "x"}}"#;
        assert_eq!(
            described(old, new)?,
            ["remove /gone [1, 2]", r#"add /new {"deep": "x"}"#,]
        );
        Ok(())
    }

    /// Re-indenting a document shows nothing; the one edited string inside it is one
    /// replacement at its path, with exact bytes on both sides.
    #[test]
    fn an_edit_inside_a_reindented_document_is_one_replacement() -> eyre::Result<()> {
        let old = indoc! {r#"
            {"releases": [{"entries": [{"description": {"en": "Old text", "de": "Alt"}}]}]}
        "#};
        let new = indoc! {r#"
            {
              "releases": [
                {
                  "entries": [
                    {
                      "description": {
                        "en": "New text",
                        "de": "Alt"
                      }
                    }
                  ]
                }
              ]
            }
        "#};
        let diff = diff_json(old, new)?;
        let [
            DataEdit::Replace {
                old: before,
                new: after,
            },
        ] = diff.edits.as_slice()
        else {
            eyre::bail!("expected one replacement, got {:?}", diff.edits);
        };
        assert_eq!(
            before.path.to_string(),
            "/releases/0/entries/0/description/en"
        );
        assert_eq!(before.path, after.path);
        assert_eq!(slice(old, before), r#""Old text""#);
        assert_eq!(slice(new, after), r#""New text""#);
        let old_at = old.find(r#""Old text""#).unwrap_or_default();
        assert_eq!(before.bytes, old_at..old_at + 10);
        let new_at = new.find(r#""New text""#).unwrap_or_default();
        assert_eq!(after.bytes, new_at..new_at + 10);
        let key = after.key.clone().unwrap_or_default();
        assert_eq!(&new[key], r#""en""#);
        Ok(())
    }

    /// An element inserted in the middle of an array is one addition; the elements after it
    /// keep their identity although their indices shift.
    #[test]
    fn an_array_insertion_in_the_middle_is_one_addition() -> eyre::Result<()> {
        let old = r#"[{"id": 1}, {"id": 2}, {"id": 3}]"#;
        let new = r#"[{"id": 1}, {"id": 2}, {"id": 9}, {"id": 3}]"#;
        assert_eq!(described(old, new)?, [r#"add /2 {"id": 9}"#]);
        Ok(())
    }

    /// An array element edited in place compares member by member, keeping both indices.
    #[test]
    fn an_element_edited_in_place_compares_inside() -> eyre::Result<()> {
        let old = r#"{"items": [{"id": 1, "name": "a"}, {"id": 2, "name": "b"}, 5]}"#;
        let new = r#"{"items": [{"id": 1, "name": "a"}, {"id": 2, "name": "B", "x": 0}, 5]}"#;
        assert_eq!(
            described(old, new)?,
            [
                r#"replace /items/1/name "b" -> /items/1/name "B""#,
                "add /items/1/x 0",
            ]
        );
        Ok(())
    }

    /// A gap of several elements on either side is removals and additions, never a pairing.
    #[test]
    fn a_wider_gap_is_removals_and_additions() -> eyre::Result<()> {
        let old = r#"[0, {"a": 1}, {"a": 2}, 9]"#;
        let new = r#"[0, {"a": 3}, 9]"#;
        assert_eq!(
            described(old, new)?,
            [
                r#"remove /1 {"a": 1}"#,
                r#"remove /2 {"a": 2}"#,
                r#"add /1 {"a": 3}"#,
            ]
        );
        Ok(())
    }

    /// Scalars compare by their spelling, never by the value they parse to.
    #[test]
    fn scalars_compare_by_spelling() -> eyre::Result<()> {
        assert_eq!(described("[1]", "[1.0]")?, ["replace /0 1 -> /0 1.0"]);
        assert_eq!(
            described("[9007199254740992]", "[9007199254740993]")?,
            ["replace /0 9007199254740992 -> /0 9007199254740993"]
        );
        assert_eq!(
            described(r#"{"k": "a"}"#, r#"{"k": "\u0061"}"#)?,
            [r#"replace /k "a" -> /k "\u0061""#]
        );
        assert_eq!(described("[1e2]", "[1E2]")?, ["replace /0 1e2 -> /0 1E2"]);
        Ok(())
    }

    /// An exponent may have a `+` sign, as RFC 8259 allows, though the grammar takes only `-`;
    /// a sign without digits, or two signs, still fall back.
    #[test]
    fn exponents_take_either_sign() -> eyre::Result<()> {
        assert_eq!(
            described("[1e+20, 1E+5, -0.5e+3]", "[1e+20, 1E+6, -0.5e+3]")?,
            ["replace /1 1E+5 -> /1 1E+6"]
        );
        assert_eq!(described("[1e+2]", "[1e2]")?, ["replace /0 1e+2 -> /0 1e2"]);
        assert_eq!(
            described(r#"{"1e+2": ["2e+3", 0]}"#, r#"{"1e+2": ["2e+3", 1]}"#)?,
            ["replace /1e+2/1 0 -> /1e+2/1 1"]
        );
        for invalid in ["[1e+]", "[1e++5]", "[1e+-5]", "[+1]", "[1+5]", "[e+5]"] {
            assert!(
                matches!(
                    diff_json("[]", invalid),
                    Err(Fallback::Syntax { .. } | Fallback::Number { .. })
                ),
                "{invalid}"
            );
        }
        Ok(())
    }

    /// Reading an object with many members takes time in proportion to its size, not to the
    /// square of its size.
    #[test]
    fn many_members_read_quickly() -> eyre::Result<()> {
        let members: Vec<String> = (0..200_000)
            .map(|index| format!(r#""k{index}": 0"#))
            .collect();
        let old = format!("{{{}}}", members.join(", "));
        let new = old.replacen(r#""k0": 0"#, r#""k0": 1"#, 1);
        let started = Instant::now();
        assert_eq!(described(&old, &new)?, ["replace /k0 0 -> /k0 1"]);
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "took {:?}",
            started.elapsed()
        );
        Ok(())
    }

    /// A value that changes type is replaced whole.
    #[test]
    fn a_type_change_replaces_the_whole_value() -> eyre::Result<()> {
        assert_eq!(
            described(r#"{"v": "1"}"#, r#"{"v": 1}"#)?,
            [r#"replace /v "1" -> /v 1"#]
        );
        assert_eq!(
            described(r#"{"v": {"a": 1}}"#, r#"{"v": [1]}"#)?,
            [r#"replace /v {"a": 1} -> /v [1]"#]
        );
        assert_eq!(described("{}", "[]")?, ["replace  {} ->  []"]);
        Ok(())
    }

    /// A key spelled with other escapes is the same member, replaced so the respelling shows.
    #[test]
    fn a_respelled_key_replaces_its_member() -> eyre::Result<()> {
        let diff = diff_json(r#"{"a": 1}"#, r#"{"\u0061": 1}"#)?;
        let [
            DataEdit::Replace {
                old: before,
                new: after,
            },
        ] = diff.edits.as_slice()
        else {
            eyre::bail!("expected one replacement, got {:?}", diff.edits);
        };
        assert_eq!(before.path.parts(), [PathPart::Key("a".to_owned())]);
        assert_eq!(after.key, Some(1..9));
        Ok(())
    }

    /// Whitespace and line breaks between tokens never show.
    #[test]
    fn whitespace_alone_shows_nothing() -> eyre::Result<()> {
        let old = r#"{"a":[1,2,{"b":null}]}"#;
        let new = indoc! {r#"
            {
                "a": [ 1,
                       2, { "b" : null } ]
            }
        "#};
        assert_eq!(described(old, new)?, Vec::<String>::new());
        Ok(())
    }

    /// Each kind of document that is not strict JSON falls back with its reason.
    #[test]
    fn documents_that_are_not_strict_json_fall_back() {
        let valid = "{}";
        let new = |text: &str| diff_json(valid, text).err();
        let at = |line: usize| line;
        assert_eq!(new(""), Some(Fallback::Empty { side: Side::Head }));
        assert_eq!(new(" \n\t"), Some(Fallback::Empty { side: Side::Head }));
        assert_eq!(
            new(indoc! {r#"
                {
                "a": }"#}),
            Some(Fallback::Syntax {
                side: Side::Head,
                line: at(2)
            })
        );
        assert_eq!(
            new(indoc! {r#"
                {
                "a": 1 // why
                }"#}),
            Some(Fallback::Comment {
                side: Side::Head,
                line: at(2)
            })
        );
        assert_eq!(
            new(indoc! {"
                {}
                []"}),
            Some(Fallback::ExtraValue {
                side: Side::Head,
                line: at(2)
            })
        );
        assert_eq!(
            new(r#"{"a": 1.}"#),
            Some(Fallback::Number {
                side: Side::Head,
                line: at(1)
            })
        );
        assert_eq!(
            new(r#"["\ud800"]"#),
            Some(Fallback::String {
                side: Side::Head,
                line: at(1)
            })
        );
        assert_eq!(
            new("\u{feff}{}"),
            Some(Fallback::Character {
                side: Side::Head,
                line: at(1)
            })
        );
        assert_eq!(
            diff_json(r#"{"x": {"a": 1, "\u0061": 2}}"#, valid).err(),
            Some(Fallback::DuplicateKey {
                side: Side::Base,
                path: DataPath::from(vec![
                    PathPart::Key("x".to_owned()),
                    PathPart::Key("a".to_owned()),
                ]),
            })
        );
        for invalid in ["[01]", "[.5]", "[+1]", "[0x1]"] {
            assert!(new(invalid).is_some(), "{invalid}");
        }
    }

    /// Fallback reasons read as short notes.
    #[test]
    fn fallback_reasons_read_as_notes() {
        let duplicate = Fallback::DuplicateKey {
            side: Side::Base,
            path: DataPath::from(vec![PathPart::Key("a/b".to_owned())]),
        };
        assert_eq!(
            duplicate.to_string(),
            "the old version repeats the key /a~1b"
        );
        let comment = Fallback::Comment {
            side: Side::Head,
            line: 3,
        };
        assert_eq!(
            comment.to_string(),
            "the new version has a comment at line 3"
        );
    }

    /// Documents beyond the depth, size or work bounds fall back.
    #[test]
    fn documents_beyond_the_bounds_fall_back() {
        let limits = Limits {
            depth: 3,
            values: 8,
            ..Limits::default()
        };
        let within = |old: &str, new: &str| diff_json_within(old, new, &limits).err();
        assert_eq!(within("[[[1]]]", "[[[2]]]"), None);
        assert_eq!(
            within("[[[[1]]]]", "[]"),
            Some(Fallback::TooDeep {
                side: Side::Base,
                limit: 3
            })
        );
        assert_eq!(
            within("[]", "[1, 2, 3, 4, 5, 6, 7, 8]"),
            Some(Fallback::TooLarge {
                side: Side::Head,
                limit: 8
            })
        );
        // A few edits under a long key would hold a copy of the key each.
        let output = Limits {
            output: 4096,
            ..Limits::default()
        };
        let key = "k".repeat(256);
        let zeroes = format!(r#"{{"{key}": [{}]}}"#, ["0"; 8].join(", "));
        let ones = format!(r#"{{"{key}": [{}]}}"#, ["1"; 8].join(", "));
        assert_eq!(
            diff_json_within(&zeroes, &ones, &output).err(),
            Some(Fallback::TooComplex)
        );
        assert_eq!(
            diff_json_within(r#"{"k": [0, 0]}"#, r#"{"k": [1, 1]}"#, &output)
                .map(|diff| diff.edits.len()),
            Ok(4)
        );
        // Confirming that each of the two equal leading elements is equal compares five tokens.
        let work = Limits {
            work: 9,
            ..Limits::default()
        };
        assert_eq!(
            diff_json_within(
                "[[1, 2], [1, 2], [1, 2]]",
                "[[1, 2], [1, 2], [1, 3]]",
                &work
            )
            .err(),
            Some(Fallback::TooComplex)
        );
    }

    /// The default depth bound refuses a deeply nested document without exhausting the stack.
    #[test]
    fn deep_nesting_falls_back() {
        let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
        assert_eq!(
            diff_json(&deep, "[]").err(),
            Some(Fallback::TooDeep {
                side: Side::Base,
                limit: 256
            })
        );
    }

    /// Long arrays of few distinct values align without a quadratic blowup.
    #[test]
    fn repetitive_arrays_align_quickly() -> eyre::Result<()> {
        let mut state = 7_u64;
        let mut digits = |count: usize| {
            let digits: Vec<String> = (0..count)
                .map(|_| {
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    ((state >> 33) % 3).to_string()
                })
                .collect();
            format!("[{}]", digits.join(","))
        };
        let (old, new) = (digits(100_000), digits(100_000));
        let started = Instant::now();
        let diff = diff_json(&old, &new)?;
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "took {:?}",
            started.elapsed()
        );
        assert_ne!(diff.edits.len(), 0);
        Ok(())
    }

    /// Over the alignment budget, unique elements still anchor the alignment, and a stretch
    /// between them that is still over it is removals and additions.
    #[test]
    fn over_the_alignment_budget_unique_elements_anchor() -> eyre::Result<()> {
        let limits = Limits {
            alignment: 3,
            ..Limits::default()
        };
        let diff = diff_json_within("[1, 1, 9, 2, 2]", "[2, 2, 9, 1, 1]", &limits)?;
        let described: Vec<String> = diff
            .edits
            .iter()
            .map(|edit| match edit {
                DataEdit::Add { new } => format!("add {}", new.path),
                DataEdit::Remove { old } => format!("remove {}", old.path),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            described,
            [
                "remove /0",
                "remove /1",
                "add /0",
                "add /1",
                "remove /3",
                "remove /4",
                "add /3",
                "add /4",
            ]
        );
        Ok(())
    }

    /// Paths render as JSON Pointers, escaping `~` and `/`.
    #[test]
    fn paths_render_as_json_pointers() {
        let path = DataPath::from(vec![
            PathPart::Key("a/b".to_owned()),
            PathPart::Key("m~n".to_owned()),
            PathPart::Index(0),
            PathPart::Key(String::new()),
            PathPart::Key("0".to_owned()),
        ]);
        assert_eq!(path.to_string(), "/a~1b/m~0n/0//0");
        assert_eq!(DataPath::default().to_string(), "");
    }
}
