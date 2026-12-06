//! Reads one version of a TOML document into the comparison's tree, each value with the
//! stretches of source that declare it.
//!
//! A conforming parser, `toml_edit`, settles whether a version is valid TOML 1.1 and resolves
//! which table each declaration belongs to.
//! A second pass over `toml_parser`'s events finds what that resolution does not keep: where
//! each dotted key starts, since a table resolved from `a.x = 1` and `a.y = 3` keeps where its
//! key `a` was named first only, where the comments are, and which commas separate values and
//! which of those trailing commas are, never punctuation inside a string or a comment.
//!
//! A scalar, an array or an inline table is spelled whole, and a key-value pair's declaration
//! runs from its key, dotted parts included, through its value.
//! A table is spelled in parts: its header, if it has one, and its members' declarations,
//! wherever they are, so `[workspace]` and, after another table, `[workspace.dependencies]`
//! both declare `workspace`.
//! An array of tables is its elements, each a table under its own `[[header]]`.
//! A table's members are in the order of their first declarations in the source.
//!
//! The tokens are the tree's own rather than the source's: a mark where each table and array
//! opens and closes, each member's key as spelled where it is first named, and each scalar's
//! whole spelling.
//! So equal tokens mean equal data spelled alike, however the source lays the tables out,
//! and a string's quotes, a number's underscores or a date's form count as its spelling.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::ops::Range;

use toml_edit::{ArrayOfTables, InlineTable, Item, Table};
use toml_parser::parser::EventReceiver;
use toml_parser::{ErrorSink, Span};

use super::tree::{Document, Member, Shape, Spelled, Value, line_at};
use super::{Comma, DataFormat, Fallback, Limits, Trivia};
use crate::view::Side;

/// The tokens that stand for where a table opens and closes, and an array, which TOML spells
/// by headers and lines as often as by brackets.
///
/// No key or scalar is spelled as one of them: a bare key is letters, digits, `-` and `_`, and a
/// quoted key or a string starts with its quote.
const OPEN_TABLE: &str = "{";
const CLOSE_TABLE: &str = "}";
const OPEN_ARRAY: &str = "[";
const CLOSE_ARRAY: &str = "]";

/// Reads `source`, the `side` version of a document, as TOML within `limits`.
pub(super) fn read<'a>(
    source: &'a str,
    side: Side,
    limits: &Limits,
) -> Result<Document<'a>, Fallback> {
    let parsed = toml_edit::Document::parse(source).map_err(|err| Fallback::Toml {
        side,
        line: line_at(source, err.span().map_or(0, |span| span.start)),
    })?;
    let layout = Layout::of(source);
    let mut reader = Reader {
        side,
        limits,
        starts: layout.starts,
        values: 0,
    };
    let mut root = reader.table(parsed.as_table(), None, 0)?;
    let mut sealer = Sealer {
        source,
        text: String::with_capacity(source.len()),
        tokens: Vec::new(),
    };
    sealer.seal(&mut root);
    Ok(Document {
        format: DataFormat::Toml,
        source,
        text: Cow::Owned(sealer.text),
        tokens: sealer.tokens,
        root,
        trivia: Trivia {
            comments: layout.comments,
            commas: layout.commas,
            markers: Vec::new(),
        },
    })
}

/// What `toml_edit`'s resolution does not keep, from the parser's events.
#[derive(Debug, Default)]
struct Layout {
    /// Where each dotted key of a key-value pair starts, by where its last part starts.
    starts: HashMap<usize, usize>,
    /// Every comment, in order.
    comments: Vec<Range<usize>>,
    /// Every comma that separates the values of an array or an inline table, in order.
    commas: Vec<Comma>,
    /// The comma read last, by its place in [`Self::commas`], while only whitespace and
    /// comments have followed it, so a closing bracket next makes it trailing.
    last_comma: Option<usize>,
    /// The key being read: where it starts, and where its last part read so far starts.
    key: Option<KeyStart>,
    /// Whether the events are inside a table's header, whose key names a table.
    header: bool,
}

/// Where a key-value pair's key starts, and where its last part read so far starts.
#[derive(Debug, Clone, Copy)]
struct KeyStart {
    whole: usize,
    last: usize,
}

impl Layout {
    /// The layout of `source`, a valid TOML document.
    ///
    /// The parser recurses once per nested array or inline table, unguarded here, since
    /// `toml_edit` refused any document nested deeper than its own bound.
    fn of(source: &str) -> Self {
        let tokens = toml_parser::Source::new(source).lex().into_vec();
        let mut layout = Self::default();
        toml_parser::parser::parse_document(&tokens, &mut layout, &mut ());
        layout
    }

    fn header(&mut self, inside: bool) {
        self.header = inside;
        self.key = None;
    }

    /// Marks the comma read last trailing, as an array or inline table closes right after it.
    fn close(&mut self) {
        if let Some(comma) = self
            .last_comma
            .take()
            .and_then(|index| self.commas.get_mut(index))
        {
            comma.trailing = true;
        }
    }
}

impl EventReceiver for Layout {
    fn std_table_open(&mut self, _span: Span, _error: &mut dyn ErrorSink) {
        self.header(true);
    }

    fn std_table_close(&mut self, _span: Span, _error: &mut dyn ErrorSink) {
        self.header(false);
    }

    fn array_table_open(&mut self, _span: Span, _error: &mut dyn ErrorSink) {
        self.header(true);
    }

    fn array_table_close(&mut self, _span: Span, _error: &mut dyn ErrorSink) {
        self.header(false);
    }

    fn simple_key(
        &mut self,
        span: Span,
        _kind: Option<toml_parser::decoder::Encoding>,
        _error: &mut dyn ErrorSink,
    ) {
        self.last_comma = None;
        if self.header {
            return;
        }
        // A key's first part starts it; each part after a dot keeps that start.
        let whole = self.key.map_or(span.start(), |key| key.whole);
        self.key = Some(KeyStart {
            whole,
            last: span.start(),
        });
    }

    fn key_val_sep(&mut self, _span: Span, _error: &mut dyn ErrorSink) {
        if let Some(KeyStart { whole, last }) = self.key.take()
            && whole != last
        {
            self.starts.insert(last, whole);
        }
    }

    fn comment(&mut self, span: Span, _error: &mut dyn ErrorSink) {
        self.comments.push(span.start()..span.end());
    }

    fn value_sep(&mut self, span: Span, _error: &mut dyn ErrorSink) {
        self.last_comma = Some(self.commas.len());
        self.commas.push(Comma {
            at: span.start(),
            trailing: false,
        });
    }

    fn scalar(
        &mut self,
        _span: Span,
        _kind: Option<toml_parser::decoder::Encoding>,
        _error: &mut dyn ErrorSink,
    ) {
        self.last_comma = None;
    }

    fn array_open(&mut self, _span: Span, _error: &mut dyn ErrorSink) -> bool {
        self.last_comma = None;
        true
    }

    fn inline_table_open(&mut self, _span: Span, _error: &mut dyn ErrorSink) -> bool {
        self.last_comma = None;
        true
    }

    fn array_close(&mut self, _span: Span, _error: &mut dyn ErrorSink) {
        self.close();
    }

    fn inline_table_close(&mut self, _span: Span, _error: &mut dyn ErrorSink) {
        self.close();
    }
}

/// The state of reading one document's tree.
struct Reader<'l> {
    side: Side,
    limits: &'l Limits,
    /// Where each dotted key of a key-value pair starts, by where its last part starts.
    starts: HashMap<usize, usize>,
    /// How many values were read so far, bounded by [`Limits::values`].
    values: usize,
}

impl Reader<'_> {
    /// Counts one more value, `depth` containers deep, one more container itself when
    /// `container`, against the bounds.
    fn count(&mut self, depth: usize, container: bool) -> Result<(), Fallback> {
        self.values += 1;
        if self.values > self.limits.values {
            return Err(Fallback::TooLarge {
                side: self.side,
                limit: self.limits.values,
            });
        }
        if container && depth >= self.limits.depth {
            return Err(Fallback::TooDeep {
                side: self.side,
                limit: self.limits.depth,
            });
        }
        Ok(())
    }

    /// The span `toml_edit` kept, which a parsed document keeps for every key and value.
    fn span(&self, span: Option<Range<usize>>) -> Result<Range<usize>, Fallback> {
        span.ok_or(Fallback::Toml {
            side: self.side,
            line: 1,
        })
    }

    /// Reads `table`, `depth` containers deep, under `header` if it has one.
    fn table(
        &mut self,
        table: &Table,
        header: Option<Range<usize>>,
        depth: usize,
    ) -> Result<Value, Fallback> {
        self.count(depth, true)?;
        let mut members = Vec::new();
        for (name, item) in table {
            let Some(key) = table.key(name) else {
                continue;
            };
            let key_bytes = self.span(key.span())?;
            let value = match item {
                Item::None => continue,
                Item::Value(value) => self.value(value, depth + 1)?,
                Item::Table(table) => {
                    let header = if table.is_implicit() {
                        None
                    } else {
                        Some(self.span(table.span())?)
                    };
                    self.table(table, header, depth + 1)?
                }
                Item::ArrayOfTables(tables) => self.tables(tables, depth + 1)?,
            };
            members.push(self.member(name, key_bytes, value));
        }
        Ok(parts(header, object(members)))
    }

    /// Reads an array of tables, `depth` containers deep: each element a table under its own
    /// header.
    fn tables(&mut self, tables: &ArrayOfTables, depth: usize) -> Result<Value, Fallback> {
        self.count(depth, true)?;
        let mut elements = Vec::with_capacity(tables.len());
        for table in tables {
            let header = self.span(table.span())?;
            elements.push(self.table(table, Some(header), depth + 1)?);
        }
        Ok(parts(None, Shape::Array(elements)))
    }

    /// Reads the value of a key-value pair or an array element, `depth` containers deep.
    fn value(&mut self, value: &toml_edit::Value, depth: usize) -> Result<Value, Fallback> {
        match value {
            toml_edit::Value::Array(array) => {
                self.count(depth, true)?;
                let bytes = self.span(array.span())?;
                let mut elements = Vec::with_capacity(array.len());
                for element in array {
                    elements.push(self.value(element, depth + 1)?);
                }
                Ok(whole(bytes, Shape::Array(elements)))
            }
            toml_edit::Value::InlineTable(table) => self.inline(table, depth),
            scalar => {
                self.count(depth, false)?;
                Ok(whole(self.span(scalar.span())?, Shape::Scalar))
            }
        }
    }

    /// Reads an inline table, `depth` containers deep, or a table inside one that only its
    /// members' dotted keys declare, such as `a` in `{ a.x = 1, a.y = 2 }`.
    fn inline(&mut self, table: &InlineTable, depth: usize) -> Result<Value, Fallback> {
        self.count(depth, true)?;
        let mut members = Vec::with_capacity(table.len());
        for (name, value) in table {
            let Some(key) = table.key(name) else {
                continue;
            };
            let key_bytes = self.span(key.span())?;
            let value = self.value(value, depth + 1)?;
            members.push(self.member(name, key_bytes, value));
        }
        if table.is_dotted() {
            return Ok(parts(None, object(members)));
        }
        Ok(whole(self.span(table.span())?, object(members)))
    }

    /// The member `name`, named at `key_bytes`, holding `value`: a key-value pair's key is
    /// declared from its first dotted part.
    fn member(&self, name: &str, key_bytes: Range<usize>, value: Value) -> Member {
        let declared = match value.spelled {
            Spelled::Whole => {
                let start = self
                    .starts
                    .get(&key_bytes.start)
                    .copied()
                    .unwrap_or(key_bytes.start);
                start..key_bytes.end
            }
            Spelled::Parts { .. } => key_bytes.clone(),
        };
        Member {
            key: name.to_owned(),
            key_bytes,
            declared,
            value,
        }
    }
}

/// A value spelled whole at `bytes`, its tokens still to seal.
fn whole(bytes: Range<usize>, shape: Shape) -> Value {
    Value {
        bytes,
        tokens: 0..0,
        hash: 0,
        spelled: Spelled::Whole,
        shape,
    }
}

/// A value spelled in parts, under `header` if it has one, its bytes from the start of its
/// first part to the end of its last, its tokens still to seal.
fn parts(header: Option<Range<usize>>, shape: Shape) -> Value {
    let extents: Vec<Range<usize>> = match &shape {
        Shape::Object(members) => members.iter().map(extent).collect(),
        Shape::Array(elements) => elements
            .iter()
            .map(|element| element.bytes.clone())
            .collect(),
        Shape::Scalar => Vec::new(),
    };
    let all = || header.iter().chain(&extents);
    let bytes = match (
        all().map(|part| part.start).min(),
        all().map(|part| part.end).max(),
    ) {
        (Some(start), Some(end)) => start..end,
        _ => 0..0,
    };
    Value {
        bytes,
        tokens: 0..0,
        hash: 0,
        spelled: Spelled::Parts { header },
        shape,
    }
}

/// An object of `members`, in the order of their first declarations.
fn object(mut members: Vec<Member>) -> Shape {
    members.sort_by_key(|member| extent(member).start);
    Shape::Object(members)
}

/// Where `member` is declared, from the start of its first declaration to the end of its last.
fn extent(member: &Member) -> Range<usize> {
    match member.value.spelled {
        Spelled::Whole => member.declared.start..member.value.bytes.end,
        Spelled::Parts { .. } => member.value.bytes.clone(),
    }
}

/// The tokens of a document, as its tree is sealed.
struct Sealer<'s> {
    source: &'s str,
    /// The tokens spelled one after another.
    text: String,
    /// Each token, as byte offsets into [`Self::text`].
    tokens: Vec<Range<usize>>,
}

impl Sealer<'_> {
    fn push(&mut self, token: &str) {
        let start = self.text.len();
        self.text.push_str(token);
        self.tokens.push(start..self.text.len());
    }

    /// Gives `value` and everything in it their tokens and hashes, in its members' order.
    fn seal(&mut self, value: &mut Value) {
        let first = self.tokens.len();
        let mut hasher = DefaultHasher::new();
        match &mut value.shape {
            Shape::Object(members) => {
                1_u8.hash(&mut hasher);
                self.push(OPEN_TABLE);
                for member in members.iter_mut() {
                    let key = self
                        .source
                        .get(member.key_bytes.clone())
                        .unwrap_or_default();
                    self.push(key);
                    self.seal(&mut member.value);
                    key.hash(&mut hasher);
                    member.value.hash.hash(&mut hasher);
                }
                members.len().hash(&mut hasher);
                self.push(CLOSE_TABLE);
            }
            Shape::Array(elements) => {
                2_u8.hash(&mut hasher);
                self.push(OPEN_ARRAY);
                for element in elements.iter_mut() {
                    self.seal(element);
                    element.hash.hash(&mut hasher);
                }
                elements.len().hash(&mut hasher);
                self.push(CLOSE_ARRAY);
            }
            Shape::Scalar => {
                let text = self.source.get(value.bytes.clone()).unwrap_or_default();
                0_u8.hash(&mut hasher);
                text.hash(&mut hasher);
                self.push(text);
            }
        }
        value.tokens = first..self.tokens.len();
        value.hash = hasher.finish();
    }
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;
    use indoc::indoc;

    use super::super::{DataEdit, Fallback, Key, Location, diff_toml};
    use crate::view::Side;

    /// The text of each fragment of `location` in `source`, joined by ` | `.
    fn fragments(source: &str, location: &Location) -> String {
        location
            .fragments
            .iter()
            .map(|fragment| &source[fragment.clone()])
            .collect::<Vec<_>>()
            .join(" | ")
    }

    /// Each edit between `old` and `new` as one line of its path and its fragments' text.
    fn described(old: &str, new: &str) -> eyre::Result<Vec<String>> {
        let diff = diff_toml(old, new)?;
        Ok(diff
            .edits
            .iter()
            .map(|edit| match edit {
                DataEdit::Add { new: added } => {
                    format!("add {} {}", added.path, fragments(new, added))
                }
                DataEdit::Remove { old: removed } => {
                    format!("remove {} {}", removed.path, fragments(old, removed))
                }
                DataEdit::Replace {
                    old: before,
                    new: after,
                } => format!(
                    "replace {} {} -> {}",
                    after.path,
                    fragments(old, before),
                    fragments(new, after)
                ),
                DataEdit::KeyOrder {
                    path,
                    old: before,
                    new: after,
                } => {
                    let names = |keys: &[Key]| {
                        keys.iter()
                            .map(|key| key.name.as_str())
                            .collect::<Vec<_>>()
                            .join(",")
                    };
                    format!("order {path} {} -> {}", names(before), names(after))
                }
                other => format!("{other:?}"),
            })
            .collect())
    }

    /// A manifest that declares `workspace` in two places, around `patch`, with interleaved
    /// dotted keys, inline tables, an array of tables and comments.
    const MANIFEST: &str = indoc! {r#"
        # A workspace of its own.
        [workspace]
        members = ["crates/a", "crates/b"]
        resolver = "3"

        [workspace.package]
        edition = "2024"

        [patch.crates-io]
        tree-sitter = { git = "https://example.com/tree-sitter", branch = "main" }

        # Shared by every crate.
        [workspace.dependencies]
        serde = { version = "1", features = ["derive"] }
        thiserror = "2"

        [package]
        name = "demo"
        metadata.docs = true
        version = "0.1.0"
        metadata.release = false

        [[bin]]
        name = "first"
        path = "src/first.rs"

        [[bin]]
        name = "second"
        path = "src/second.rs"
    "#};

    /// A value changed under each form TOML declares one in shows at its path, with the
    /// declaration that spells it: in a table split around another, in an inline table and an
    /// inline array, under an interleaved dotted key and in an array of tables; a key added to
    /// a split table shows where it is, and a changed comment shows nothing.
    #[test]
    fn a_value_changed_under_each_form_shows_at_its_path() -> eyre::Result<()> {
        let new = MANIFEST
            .replace(r#""crates/b"]"#, r#""crates/b", "crates/c"]"#)
            .replace(r#"["derive"]"#, r#"["derive", "rc"]"#)
            .replace(
                r#"thiserror = "2""#,
                indoc! {r#"
                    thiserror = "2.0.12"
                    rayon = "1.12""#},
            )
            .replace("metadata.release = false", "metadata.release = true")
            .replace("src/second.rs", "src/bin/second.rs")
            .replace("# Shared by every crate.", "# Shared by all crates.");
        assert_eq!(
            described(MANIFEST, &new)?,
            [
                r#"add /workspace/members/2 "crates/c""#,
                r#"add /workspace/dependencies/serde/features/1 "rc""#,
                r#"replace /workspace/dependencies/thiserror thiserror = "2" -> thiserror = "2.0.12""#,
                r#"add /workspace/dependencies/rayon rayon = "1.12""#,
                "replace /package/metadata/release metadata.release = false -> \
                 metadata.release = true",
                r#"replace /bin/1/path path = "src/second.rs" -> path = "src/bin/second.rs""#,
            ]
        );
        Ok(())
    }

    /// A table declared in two places, and one declared by interleaved dotted keys, are added
    /// as their fragments, each run of declarations apart only by whitespace and comments one
    /// fragment, and a header's own comment above it outside them.
    #[test]
    fn a_split_table_is_its_fragments() -> eyre::Result<()> {
        let old = indoc! {r#"
            [patch.crates-io]
            tree-sitter = { git = "https://example.com/tree-sitter", branch = "main" }
        "#};
        let diff = diff_toml(old, MANIFEST)?;
        let added: Vec<&Location> = diff
            .edits
            .iter()
            .filter_map(|edit| match edit {
                DataEdit::Add { new } => Some(new),
                _ => None,
            })
            .collect();
        let workspace = added
            .iter()
            .find(|location| location.path.to_string() == "/workspace")
            .ok_or_else(|| eyre::eyre!("no /workspace in {added:?}"))?;
        let runs: Vec<&str> = workspace
            .fragments
            .iter()
            .map(|fragment| &MANIFEST[fragment.clone()])
            .collect();
        assert_eq!(
            runs,
            [
                indoc! {r#"
                    [workspace]
                    members = ["crates/a", "crates/b"]
                    resolver = "3"

                    [workspace.package]
                    edition = "2024""#},
                indoc! {r#"
                    [workspace.dependencies]
                    serde = { version = "1", features = ["derive"] }
                    thiserror = "2""#},
            ]
        );

        let old = indoc! {"
            b = 2
        "};
        let new = indoc! {"
            a.x = 1
            b = 2
            a.y = 3
        "};
        assert_eq!(described(old, new)?, ["add /a a.x = 1 | a.y = 3"]);
        Ok(())
    }

    /// Scalars compare by their whole spelling: quotes, underscores, a date's form and a key's
    /// quotes all count.
    #[test]
    fn scalars_and_keys_compare_by_spelling() -> eyre::Result<()> {
        assert_eq!(
            described("x = 'v'\n", "x = \"v\"\n")?,
            [r#"replace /x x = 'v' -> x = "v""#]
        );
        assert_eq!(
            described("n = 1_000\n", "n = 1000\n")?,
            ["replace /n n = 1_000 -> n = 1000"]
        );
        assert_eq!(
            described("d = 1979-05-27T07:32:00Z\n", "d = 1979-05-27 07:32:00Z\n")?,
            ["replace /d d = 1979-05-27T07:32:00Z -> d = 1979-05-27 07:32:00Z"]
        );
        assert_eq!(
            described("\"serde\" = \"1\"\n", "serde = \"1\"\n")?,
            [r#"replace /serde "serde" = "1" -> serde = "1""#]
        );
        Ok(())
    }

    /// The same data spelled otherwise shows no edit, its text left to the text view: a dotted
    /// key for a header, a table's key unquoted, a trailing comma, an inline table for a table,
    /// an array of tables for an inline array of them, a reflowed array and a comment.
    #[test]
    fn the_same_data_spelled_otherwise_shows_nothing() -> eyre::Result<()> {
        let header = indoc! {"
            [a]
            b = 1
        "};
        let alike = [
            (header, "a.b = 1"),
            (
                indoc! {r#"
                    ["a"]
                    b = 1
                "#},
                header,
            ),
            ("x = [1]", "x = [1,]"),
            (
                "a = { b = 1, c = [2] }",
                indoc! {"
                    [a]
                    b = 1
                    c = [2]
                "},
            ),
            (
                indoc! {r#"
                    [[bin]]
                    name = "a"
                "#},
                r#"bin = [{ name = "a" }]"#,
            ),
            (
                "x = [1, 2]",
                indoc! {"
                    x = [
                      1,
                      2,
                    ]
                "},
            ),
            ("a = 1 # one", "a = 1 # uno"),
        ];
        for (old, new) in alike {
            assert_eq!(
                described(old, new)?,
                Vec::<String>::new(),
                "{old:?} -> {new:?}"
            );
        }
        Ok(())
    }

    /// A table's kept members in another order are one key reorder, wherever the source
    /// declares them.
    #[test]
    fn a_reorder_is_one_key_order_edit() -> eyre::Result<()> {
        let old = indoc! {r#"
            [dependencies]
            serde = "1"
            anyhow = "1"
        "#};
        let new = indoc! {r#"
            [dependencies]
            anyhow = "1"
            serde = "1"
        "#};
        assert_eq!(
            described(old, new)?,
            ["order /dependencies serde,anyhow -> anyhow,serde"]
        );

        // `a` is declared first by `[a.b]` in the old version, and after `c` in the new one,
        // though its own header comes last in both.
        let old = indoc! {"
            [a.b]
            x = 1
            [c]
            y = 1
            [a]
            z = 1
        "};
        let new = indoc! {"
            [c]
            y = 1
            [a.b]
            x = 1
            [a]
            z = 1
        "};
        assert_eq!(described(old, new)?, ["order  a,c -> c,a"]);
        Ok(())
    }

    /// A multi-line string whose lines change only their leading whitespace is replaced, with
    /// its whole declaration on each side.
    #[test]
    fn a_reindented_line_inside_a_string_is_a_change() -> eyre::Result<()> {
        let old = indoc! {r#"
            text = """
              first
              second
            """
        "#};
        let new = old.replace("  second", "    second");
        let diff = diff_toml(old, &new)?;
        let [
            DataEdit::Replace {
                old: before,
                new: after,
            },
        ] = diff.edits.as_slice()
        else {
            eyre::bail!("expected one replacement, got {:?}", diff.edits);
        };
        assert_eq!(fragments(old, before), old.trim_end());
        assert_eq!(fragments(&new, after), new.trim_end());
        Ok(())
    }

    /// A version that is not valid TOML falls back, naming the version and the line of its
    /// first error: a key defined twice, a header for a table dotted keys defined, a header
    /// extending an inline table, and a bad escape.
    #[test]
    fn invalid_toml_falls_back() {
        let at = |line: usize| {
            Some(Fallback::Toml {
                side: Side::Head,
                line,
            })
        };
        let new = |text: &str| diff_toml("", text).err();
        let twice = indoc! {"
            a = 1
            a = 2
        "};
        let dotted = indoc! {"
            a.b = 1
            [a]
            c = 2
        "};
        let inline = indoc! {"
            a = { x = 1 }
            [a]
            y = 2
        "};
        assert_eq!(new(twice), at(2));
        assert_eq!(new(dotted), at(2));
        assert_eq!(new(inline), at(2));
        assert_eq!(new(r#"s = "\q""#), at(1));
        let tables = indoc! {"
            [t]
            [t]
        "};
        assert_eq!(
            diff_toml(tables, "").err(),
            Some(Fallback::Toml {
                side: Side::Base,
                line: 2
            })
        );
        assert_eq!(
            Fallback::Toml {
                side: Side::Head,
                line: 3
            }
            .to_string(),
            "the new version is not valid TOML at line 3"
        );
    }

    /// Each version's comments are kept, for a view that leaves them to the text.
    #[test]
    fn comments_are_kept() -> eyre::Result<()> {
        let old = indoc! {"
            # top
            a = 1 # one
        "};
        let diff = diff_toml(old, "a = 1")?;
        let comments: Vec<&str> = diff
            .old_trivia
            .comments
            .iter()
            .map(|comment| &old[comment.clone()])
            .collect();
        assert_eq!(comments, ["# top", "# one"]);
        assert!(
            diff.new_trivia.comments.is_empty(),
            "{:?}",
            diff.new_trivia.comments
        );
        Ok(())
    }
}
