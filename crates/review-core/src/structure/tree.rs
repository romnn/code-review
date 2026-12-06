//! The document model the comparison reads every format into: a tree of values, each with the
//! stretches of source that spell it out, and the tokens that decide which values are equal.
//!
//! A JSON or YAML value is one stretch, its bytes, from its key when it is a member.
//! A TOML table is not: TOML resolves a value's path from its key and the table its
//! declaration is under, so one table may be declared in several stretches of a file, and each
//! of its members wherever the file declares it.
//! So each value says how its source spells it, and [`Document::fragments`] finds the
//! stretches of a TOML member or value from that.

use std::borrow::Cow;
use std::ops::Range;

use super::{DataFormat, Trivia};

/// One version of a document, read.
#[derive(Debug)]
pub(super) struct Document<'a> {
    /// The format the document was read in.
    pub format: DataFormat,
    /// The source text every value's ranges point into.
    pub source: &'a str,
    /// The text the tokens point into: the source itself for JSON, whose tokens are its own; for
    /// TOML, the tree's own tokens spelled out one after another, since its source may spell
    /// one table in several places, and for YAML, since a scalar's token holds what it decodes
    /// to beside its spelling.
    pub text: Cow<'a, str>,
    /// Every token, as byte offsets into [`Self::text`], in the order of the values they spell:
    /// punctuation, whole strings, numbers and literals for JSON, in source order; for TOML and
    /// YAML, marks where tables and arrays open and close, keys as spelled and whole scalars,
    /// a YAML scalar's spelling followed by a NUL and what it decodes to.
    /// Equal tokens mean equal data spelled alike.
    pub tokens: Vec<Range<usize>>,
    /// The single top-level value: for YAML, the ordered list of its documents.
    pub root: Value,
    /// What the version spells beside its data, as [`Trivia`] says: always none for JSON.
    pub trivia: Trivia,
}

/// One value of a [`Document`].
#[derive(Debug)]
pub(super) struct Value {
    /// The whole value in the source; for a value spelled in parts, from the start of its first
    /// part to the end of its last, which may hold other values' parts too.
    pub bytes: Range<usize>,
    /// The value's tokens, as indices into [`Document::tokens`].
    pub tokens: Range<usize>,
    /// A hash of the value's tokens, so two values with equal tokens hash alike.
    pub hash: u64,
    /// How the source spells it.
    pub spelled: Spelled,
    /// What kind of value it is.
    pub shape: Shape,
}

/// How the source spells a [`Value`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Spelled {
    /// In one stretch, its bytes: any JSON or YAML value, and a TOML scalar, array or inline
    /// table.
    Whole,
    /// In its header, if it has one, and its members' declarations, wherever they are: a TOML
    /// table, or an array of tables, whose elements each have a header.
    Parts {
        /// The table's header, such as `[workspace]` or `[[bin]]`; none for a table only its
        /// members' keys or the headers of its tables declare, or for an array of tables.
        header: Option<Range<usize>>,
    },
}

/// The kinds of [`Value`] the comparison tells apart.
#[derive(Debug)]
pub(super) enum Shape {
    /// An object's or a table's members, in the order of their first declarations.
    Object(Vec<Member>),
    /// An array's elements, in their order.
    Array(Vec<Value>),
    /// A string, number, date, `true`, `false` or `null`, compared by its source text.
    Scalar,
}

/// One member of an object or a table.
#[derive(Debug)]
pub(super) struct Member {
    /// The key with its escapes decoded.
    pub key: String,
    /// The key as spelled where it is first named: with its quotes for JSON and YAML; for TOML,
    /// the last part of a key-value pair's key, or the part of a header or a dotted key that
    /// first names a table.
    pub key_bytes: Range<usize>,
    /// The key as its declaration spells it: [`Self::key_bytes`], or for a TOML key-value pair
    /// its whole key, dotted parts included, such as `a.b` in `a.b = 1`.
    pub declared: Range<usize>,
    /// The member's value.
    pub value: Value,
}

impl Document<'_> {
    /// The text of the token at `index`.
    pub fn token(&self, index: usize) -> &str {
        self.tokens
            .get(index)
            .and_then(|range| self.text.get(range.clone()))
            .unwrap_or_default()
    }

    /// The stretches of source that declare `member`, or `value` when it is no member, in
    /// order, those apart only by whitespace and comments joined; none for JSON, whose value
    /// is its bytes, from its key when it is a member, which its location already holds.
    ///
    /// A value spelled whole is one stretch: its member's key through its value, or the value
    /// alone.
    /// A value spelled in parts is its header and the stretches of each of its members or
    /// elements.
    pub fn fragments(&self, value: &Value, member: Option<&Member>) -> Vec<Range<usize>> {
        if self.format == DataFormat::Json {
            return Vec::new();
        }
        let mut fragments = Vec::new();
        match member {
            Some(member) => collect_member(member, &mut fragments),
            None => collect_value(value, &mut fragments),
        }
        fragments.sort_by_key(|fragment| fragment.start);
        fragments.dedup_by(|next, kept| {
            let joins = next.start <= kept.end
                || self.source.get(kept.end..next.start).is_some_and(is_trivia);
            if joins {
                kept.end = kept.end.max(next.end);
            }
            joins
        });
        fragments
    }
}

/// Pushes the stretches that declare `member` onto `fragments`.
fn collect_member(member: &Member, fragments: &mut Vec<Range<usize>>) {
    match member.value.spelled {
        Spelled::Whole => fragments.push(member.declared.start..member.value.bytes.end),
        Spelled::Parts { .. } => collect_value(&member.value, fragments),
    }
}

/// Pushes the stretches that spell `value` onto `fragments`.
fn collect_value(value: &Value, fragments: &mut Vec<Range<usize>>) {
    let Spelled::Parts { header } = &value.spelled else {
        fragments.push(value.bytes.clone());
        return;
    };
    fragments.extend(header.clone());
    match &value.shape {
        Shape::Object(members) => {
            for member in members {
                collect_member(member, fragments);
            }
        }
        Shape::Array(elements) => {
            for element in elements {
                collect_value(element, fragments);
            }
        }
        Shape::Scalar => {}
    }
}

/// Whether `gap`, text between two declarations, is only whitespace and comments.
///
/// A gap starts after one declaration's value, so a `#` the scan reaches outside a comment
/// would have to follow a token, which ends the scan first.
fn is_trivia(gap: &str) -> bool {
    let mut rest = gap;
    loop {
        rest = rest.trim_start_matches([' ', '\t', '\r', '\n']);
        match rest.strip_prefix('#') {
            Some(comment) => rest = comment.split_once('\n').map_or("", |(_, after)| after),
            None => return rest.is_empty(),
        }
    }
}

/// The one-based line of `byte` in `source`.
pub(super) fn line_at(source: &str, byte: usize) -> usize {
    1 + crate::text::line_breaks_before(source, byte)
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::is_trivia;

    /// Whitespace and whole comments join two declarations; anything else keeps them apart.
    #[test]
    fn trivia_is_whitespace_and_comments() {
        let comments = indoc! {"

            # a note

              # another
        "};
        for trivia in ["", "\n", " \t\r\n", comments] {
            assert!(is_trivia(trivia), "{trivia:?}");
        }
        let declaration = indoc! {"

            b = 2
        "};
        let commented = indoc! {"
            # a note
            [table]
        "};
        for not_trivia in [declaration, commented] {
            assert!(!is_trivia(not_trivia), "{not_trivia:?}");
        }
    }
}
