//! Reads one version of a JSON document into a tree of values with exact source ranges.
//!
//! The pinned tree-sitter-json grammar is lenient: it accepts comments, several top-level values,
//! numbers such as `1.`, raw control characters in strings and any Unicode whitespace.
//! Reading checks each of those against RFC 8259 on top of the parse, so a document reads only
//! when it is strict JSON, and anything else is a [`Fallback`] that names the problem.
//! In one place the grammar is stricter than the RFC, an exponent's `+`, which reading lets it
//! parse.

use std::borrow::Cow;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::ops::Range;

use tree_sitter::{Node, Parser};

use super::{DataPath, Fallback, Limits, PathPart};
use crate::view::Side;

/// One version of a document, read.
#[derive(Debug)]
pub(super) struct Document<'a> {
    /// The source text the ranges point into.
    pub source: &'a str,
    /// Every token in source order: punctuation, whole strings, numbers and literals.
    pub tokens: Vec<Range<usize>>,
    /// The single top-level value.
    pub root: Value,
}

/// One value of a [`Document`].
#[derive(Debug)]
pub(super) struct Value {
    /// The whole value in the source.
    pub bytes: Range<usize>,
    /// The value's tokens, as indices into [`Document::tokens`].
    pub tokens: Range<usize>,
    /// A hash of the value's tokens, so two values with equal tokens hash alike.
    pub hash: u64,
    /// What kind of value it is.
    pub shape: Shape,
}

/// The kinds of [`Value`] the comparison tells apart.
#[derive(Debug)]
pub(super) enum Shape {
    /// An object's members, in source order.
    Object(Vec<Member>),
    /// An array's elements, in source order.
    Array(Vec<Value>),
    /// A string, number, `true`, `false` or `null`, compared by its source text.
    Scalar,
}

/// One member of an object.
#[derive(Debug)]
pub(super) struct Member {
    /// The key with its escapes decoded.
    pub key: String,
    /// The key in the source, with its quotes.
    pub key_bytes: Range<usize>,
    /// The member's value.
    pub value: Value,
}

impl Document<'_> {
    /// The source text of the token at `index`.
    pub fn token(&self, index: usize) -> &str {
        self.tokens
            .get(index)
            .and_then(|range| self.source.get(range.clone()))
            .unwrap_or_default()
    }
}

/// Reads `source`, the `side` version of a document, as strict JSON within `limits`.
pub(super) fn read<'a>(
    source: &'a str,
    side: Side,
    limits: &Limits,
) -> Result<Document<'a>, Fallback> {
    if source.trim().is_empty() {
        return Err(Fallback::Empty { side });
    }
    let line = |byte: usize| line_at(source, byte);
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_json::LANGUAGE.into())
        .map_err(|_| Fallback::Syntax { side, line: 1 })?;
    let tree = parser
        .parse(parseable(source).as_ref(), None)
        .ok_or(Fallback::Syntax { side, line: 1 })?;
    let root = tree.root_node();
    if root.has_error() {
        return Err(Fallback::Syntax {
            side,
            line: line(first_error(root).start_byte()),
        });
    }
    let mut reader = Reader {
        source,
        side,
        limits,
        tokens: Vec::new(),
        values: 0,
        path: Vec::new(),
    };
    let mut cursor = root.walk();
    let mut value = None;
    for child in root.children(&mut cursor) {
        reader.reject_comment(child)?;
        if value.is_some() {
            return Err(Fallback::ExtraValue {
                side,
                line: line(child.start_byte()),
            });
        }
        value = Some(reader.value(child, 0)?);
    }
    let root = value.ok_or(Fallback::Empty { side })?;
    reader.check_gaps()?;
    Ok(Document {
        source,
        tokens: reader.tokens,
        root,
    })
}

/// The text the grammar parses for `source`: the same bytes, but `-` for each `+` that follows
/// a digit and an `e` or `E`, as an exponent's sign does.
///
/// RFC 8259 lets an exponent's sign be `+` or `-`, but the pinned grammar's numbers take only
/// `-`, so it would read `1e+5` as an error.
/// The two signs parse alike, and the swap keeps every byte where it was, so the tree's ranges
/// hold in `source` too.
/// Reading takes every token's text from `source` itself, where [`is_number`] checks each
/// number as it is spelled, so the swap accepts no number the RFC forbids; inside a string or
/// a comment it changes nothing the grammar tells apart.
fn parseable(source: &str) -> Cow<'_, str> {
    let signed =
        |window: &[u8]| matches!(window, [digit, b'e' | b'E', b'+'] if digit.is_ascii_digit());
    if !source.as_bytes().windows(3).any(signed) {
        return Cow::Borrowed(source);
    }
    let mut bytes = source.as_bytes().to_vec();
    for end in 3..=bytes.len() {
        if bytes.get(end - 3..end).is_some_and(signed)
            && let Some(sign) = bytes.get_mut(end - 1)
        {
            *sign = b'-';
        }
    }
    // Swapping one ASCII byte for another keeps the text UTF-8.
    String::from_utf8(bytes).map_or(Cow::Borrowed(source), Cow::Owned)
}

/// The one-based line of `byte` in `source`.
pub(super) fn line_at(source: &str, byte: usize) -> usize {
    1 + crate::text::line_breaks_before(source, byte)
}

/// The first error or missing node under `node`, in source order, or `node` itself.
fn first_error(node: Node<'_>) -> Node<'_> {
    let mut node = node;
    loop {
        if node.is_error() || node.is_missing() {
            return node;
        }
        let mut cursor = node.walk();
        let next = node
            .children(&mut cursor)
            .find(|child| child.has_error() || child.is_missing());
        match next {
            Some(child) => node = child,
            None => return node,
        }
    }
}

/// The state of reading one document.
struct Reader<'s, 'l> {
    source: &'s str,
    side: Side,
    limits: &'l Limits,
    tokens: Vec<Range<usize>>,
    /// How many values were read so far, bounded by [`Limits::values`].
    values: usize,
    /// The path to the value being read, for naming a duplicate key.
    path: Vec<PathPart>,
}

impl Reader<'_, '_> {
    fn line(&self, byte: usize) -> usize {
        line_at(self.source, byte)
    }

    fn reject_comment(&self, node: Node<'_>) -> Result<(), Fallback> {
        if node.kind() == "comment" {
            return Err(Fallback::Comment {
                side: self.side,
                line: self.line(node.start_byte()),
            });
        }
        Ok(())
    }

    fn token(&mut self, node: Node<'_>) {
        self.tokens.push(node.byte_range());
    }

    /// Reads the value at `node`, `depth` containers deep.
    fn value(&mut self, node: Node<'_>, depth: usize) -> Result<Value, Fallback> {
        self.values += 1;
        if self.values > self.limits.values {
            return Err(Fallback::TooLarge {
                side: self.side,
                limit: self.limits.values,
            });
        }
        let first_token = self.tokens.len();
        let mut hasher = DefaultHasher::new();
        let shape = match node.kind() {
            "object" | "array" if depth >= self.limits.depth => {
                return Err(Fallback::TooDeep {
                    side: self.side,
                    limit: self.limits.depth,
                });
            }
            "object" => Shape::Object(self.object(node, depth, &mut hasher)?),
            "array" => Shape::Array(self.array(node, depth, &mut hasher)?),
            kind @ ("string" | "number" | "true" | "false" | "null") => {
                let text = self.source.get(node.byte_range()).unwrap_or_default();
                let valid = match kind {
                    "string" => scan_string(text, |_| {}),
                    "number" => is_number(text),
                    _ => true,
                };
                if !valid {
                    let line = self.line(node.start_byte());
                    return Err(if kind == "string" {
                        Fallback::String {
                            side: self.side,
                            line,
                        }
                    } else {
                        Fallback::Number {
                            side: self.side,
                            line,
                        }
                    });
                }
                0_u8.hash(&mut hasher);
                text.hash(&mut hasher);
                self.token(node);
                Shape::Scalar
            }
            _ => {
                return Err(Fallback::Syntax {
                    side: self.side,
                    line: self.line(node.start_byte()),
                });
            }
        };
        Ok(Value {
            bytes: node.byte_range(),
            tokens: first_token..self.tokens.len(),
            hash: hasher.finish(),
            shape,
        })
    }

    fn object(
        &mut self,
        node: Node<'_>,
        depth: usize,
        hasher: &mut DefaultHasher,
    ) -> Result<Vec<Member>, Fallback> {
        1_u8.hash(hasher);
        let mut members = Vec::new();
        let mut keys = HashSet::new();
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.reject_comment(child)?;
            if child.kind() != "pair" {
                self.token(child);
                continue;
            }
            let member = self.member(child, depth)?;
            if !keys.insert(member.key.clone()) {
                let mut path = self.path.clone();
                path.push(PathPart::Key(member.key));
                return Err(Fallback::DuplicateKey {
                    side: self.side,
                    path: DataPath::from(path),
                });
            }
            self.source
                .get(member.key_bytes.clone())
                .unwrap_or_default()
                .hash(hasher);
            member.value.hash.hash(hasher);
            members.push(member);
        }
        members.len().hash(hasher);
        Ok(members)
    }

    fn member(&mut self, node: Node<'_>, depth: usize) -> Result<Member, Fallback> {
        // The line is counted only for an error: counting it for every member would scan the
        // source before it once per key.
        let syntax = |reader: &Self| Fallback::Syntax {
            side: reader.side,
            line: reader.line(node.start_byte()),
        };
        let (Some(key_node), Some(value_node)) = (
            node.child_by_field_name("key"),
            node.child_by_field_name("value"),
        ) else {
            return Err(syntax(self));
        };
        let raw_key = self.source.get(key_node.byte_range()).unwrap_or_default();
        let mut key = String::new();
        if key_node.kind() != "string" || !scan_string(raw_key, |letter| key.push(letter)) {
            return Err(Fallback::String {
                side: self.side,
                line: self.line(key_node.start_byte()),
            });
        }
        let mut value = None;
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.reject_comment(child)?;
            if child.id() == value_node.id() {
                self.path.push(PathPart::Key(key.clone()));
                let read = self.value(child, depth + 1);
                self.path.pop();
                value = Some(read?);
            } else {
                self.token(child);
            }
        }
        Ok(Member {
            key,
            key_bytes: key_node.byte_range(),
            value: value.ok_or_else(|| syntax(self))?,
        })
    }

    fn array(
        &mut self,
        node: Node<'_>,
        depth: usize,
        hasher: &mut DefaultHasher,
    ) -> Result<Vec<Value>, Fallback> {
        2_u8.hash(hasher);
        let mut elements = Vec::new();
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.reject_comment(child)?;
            if matches!(child.kind(), "[" | "]" | ",") {
                self.token(child);
                continue;
            }
            self.path.push(PathPart::Index(elements.len()));
            let read = self.value(child, depth + 1);
            self.path.pop();
            let element = read?;
            element.hash.hash(hasher);
            elements.push(element);
        }
        elements.len().hash(hasher);
        Ok(elements)
    }

    /// Checks that only the whitespace RFC 8259 allows lies between the tokens.
    ///
    /// The grammar skips any Unicode whitespace, a byte order mark among it, which JSON forbids.
    fn check_gaps(&self) -> Result<(), Fallback> {
        let end_of_source = self.source.len();
        let mut at = 0;
        for (start, end) in self
            .tokens
            .iter()
            .map(|token| (token.start, token.end))
            .chain([(end_of_source, end_of_source)])
        {
            let gap = self.source.as_bytes().get(at..start).unwrap_or_default();
            if let Some(offset) = gap
                .iter()
                .position(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
            {
                return Err(Fallback::Character {
                    side: self.side,
                    line: self.line(at + offset),
                });
            }
            at = end;
        }
        Ok(())
    }
}

/// Checks a number's text against RFC 8259's grammar:
/// `-? (0 | [1-9][0-9]*) (. [0-9]+)? ([eE] [+-]? [0-9]+)?`.
fn is_number(text: &str) -> bool {
    let digits = |rest: &[u8]| rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let mut rest = text.as_bytes();
    if let Some(after) = rest.strip_prefix(b"-") {
        rest = after;
    }
    match rest.first() {
        Some(b'0') => rest = rest.get(1..).unwrap_or_default(),
        Some(b'1'..=b'9') => rest = rest.get(digits(rest)..).unwrap_or_default(),
        _ => return false,
    }
    if let Some(after) = rest.strip_prefix(b".") {
        let count = digits(after);
        if count == 0 {
            return false;
        }
        rest = after.get(count..).unwrap_or_default();
    }
    if let Some(after) = rest.strip_prefix(b"e").or_else(|| rest.strip_prefix(b"E")) {
        let after = after
            .strip_prefix(b"+")
            .or_else(|| after.strip_prefix(b"-"))
            .unwrap_or(after);
        let count = digits(after);
        if count == 0 {
            return false;
        }
        rest = after.get(count..).unwrap_or_default();
    }
    rest.is_empty()
}

/// Checks a string's text, quotes included, against RFC 8259, passing each decoded character
/// to `push`.
///
/// An escaped surrogate must pair with the escape after it: RFC 8259 leaves an unpaired one's
/// meaning to the reader, so it is not read at all.
fn scan_string(text: &str, mut push: impl FnMut(char)) -> bool {
    let Some(inner) = text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return false;
    };
    let mut letters = inner.chars();
    while let Some(letter) = letters.next() {
        let decoded = match letter {
            '"' | '\u{0}'..='\u{1f}' => return false,
            '\\' => match letters.next() {
                Some('"') => '"',
                Some('\\') => '\\',
                Some('/') => '/',
                Some('b') => '\u{8}',
                Some('f') => '\u{c}',
                Some('n') => '\n',
                Some('r') => '\r',
                Some('t') => '\t',
                Some('u') => match unicode_escape(&mut letters) {
                    Some(decoded) => decoded,
                    None => return false,
                },
                _ => return false,
            },
            other => other,
        };
        push(decoded);
    }
    true
}

/// Decodes the hex digits of a `\u` escape, and the low surrogate escape after a high one.
fn unicode_escape(letters: &mut std::str::Chars<'_>) -> Option<char> {
    let first = hex_unit(letters)?;
    match first {
        0xD800..=0xDBFF => {
            if letters.next()? != '\\' || letters.next()? != 'u' {
                return None;
            }
            let second = hex_unit(letters)?;
            if !(0xDC00..=0xDFFF).contains(&second) {
                return None;
            }
            let high = u32::from(first - 0xD800);
            let low = u32::from(second - 0xDC00);
            char::from_u32(0x10000 + (high << 10) + low)
        }
        0xDC00..=0xDFFF => None,
        unit => char::from_u32(u32::from(unit)),
    }
}

/// Reads four hex digits as one UTF-16 code unit.
fn hex_unit(letters: &mut std::str::Chars<'_>) -> Option<u16> {
    let mut unit = 0_u16;
    for _ in 0..4 {
        let digit = letters.next()?.to_digit(16)?;
        unit = unit * 16 + u16::try_from(digit).ok()?;
    }
    Some(unit)
}

#[cfg(test)]
mod tests {
    use super::{is_number, scan_string};

    /// Numbers read exactly as RFC 8259 spells them.
    #[test]
    fn numbers_follow_the_rfc() {
        for valid in [
            "0", "-0", "1", "10", "1.5", "-1.5e10", "1E+2", "1e-2", "0.0",
        ] {
            assert!(is_number(valid), "{valid}");
        }
        for invalid in [
            "01", "1.", ".5", "+1", "0x1", "1e", "1e+", "-", "", "1.e2", "--1",
        ] {
            assert!(!is_number(invalid), "{invalid}");
        }
    }

    /// Strings decode their escapes and refuse what RFC 8259 forbids.
    #[test]
    fn strings_decode_and_validate() {
        let decode = |text: &str| {
            let mut decoded = String::new();
            scan_string(text, |letter| decoded.push(letter)).then_some(decoded)
        };
        assert_eq!(decode(r#""a\u0062\n""#).as_deref(), Some("ab\n"));
        assert_eq!(decode(r#""\ud83d\ude00""#).as_deref(), Some("\u{1f600}"));
        assert_eq!(decode(r#""""#).as_deref(), Some(""));
        for invalid in [
            r#""\x""#,
            r#""\u12""#,
            r#""\ud83d""#,
            r#""\ude00""#,
            "\"a\tb\"",
        ] {
            assert_eq!(decode(invalid), None, "{invalid}");
        }
    }
}
