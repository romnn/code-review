//! Tree-sitter parsing for the formatting-equivalence proof and token highlighting.
//!
//! Formatting-only is a claim that two files are equivalent, so it is only made when their
//! canonical forms are equal and neither has a parse error. The canonical form is lossless by
//! default (PLAN.md, "Format-independent classification"): it records the tree's node kinds,
//! fields and nesting, and every byte of the source as part of exactly one item:
//!
//! - a **token**, a leaf the language's lexical table classifies as an identifier, keyword or
//!   punctuator, with its exact text;
//! - an **opaque literal** or **comment**, with its exact bytes, hidden children included;
//! - the **prefix** before the first item, exactly;
//! - a **gap** between two items. A gap normalizes only when both neighbours are classified and
//!   every byte is in the language's whitespace alphabet; it then keeps whether it holds a line
//!   break, unless it is one of the language's wrap sites, and Rust keeps whether punctuation
//!   touches the next token. Any other gap is recorded byte for byte.
//!
//! Python also records the exact indentation of every logical line.
//! The one token left out is an optional trailing comma: a comma after the last element of a
//! list production where the language makes it mean nothing, such as a call's arguments, and
//! no Rust attribute or macro sees it; the gap across it is judged as if it were not there.
//!
//! Two tokens are recorded by what they mean rather than by their text (PLAN.md, "Commas and
//! other punctuation"):
//!
//! - A plain string literal of JavaScript, TypeScript or Python in a value position, by what
//!   lies between its quotes, so `'a'` and `"a"` compare alike.
//! - The semicolon that ends a JavaScript or TypeScript statement: where automatic semicolon
//!   insertion provably ends one of a few kinds of statement without it, the form records the
//!   semicolon it inserts, as if it were written out.
//!
//! Grammar acceptance is only evidence: the rules for which bytes may change come from each
//! language's specification.

use std::collections::HashMap;
use std::ops::Range;

use serde::{Deserialize, Serialize};
use tree_sitter::{Node, Parser, Tree};

mod placement;

pub(crate) use placement::Pair;

/// A language with a validated formatting-equivalence predicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    /// Rust.
    Rust,
    /// Python.
    Python,
    /// JavaScript and JSX, parsed with the TSX grammar as Zed does.
    JavaScript,
    /// TypeScript.
    TypeScript,
    /// TypeScript with JSX.
    Tsx,
    /// Go.
    Go,
    /// JSON.
    Json,
    /// TOML.
    Toml,
    /// Markdown prose.
    Markdown,
}

impl Language {
    /// Detects the language from a path's extension.
    #[must_use]
    pub fn from_path(path: &str) -> Option<Self> {
        let file_name = path.rsplit('/').next().unwrap_or(path);
        let extension = file_name.rsplit_once('.').map(|(_, extension)| extension)?;
        Some(match extension {
            "rs" => Self::Rust,
            "py" | "pyi" => Self::Python,
            "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "ts" | "mts" | "cts" => Self::TypeScript,
            "tsx" => Self::Tsx,
            "go" => Self::Go,
            "json" => Self::Json,
            "toml" => Self::Toml,
            "md" | "markdown" | "mdown" | "mkd" | "mkdn" => Self::Markdown,
            _ => return None,
        })
    }

    /// The tree-sitter grammar this crate parses the language with, so front ends that
    /// highlight code share it and link one tree-sitter.
    #[must_use]
    pub fn grammar(self) -> tree_sitter::Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::JavaScript | Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
            Self::Json => tree_sitter_json::LANGUAGE.into(),
            Self::Toml => tree_sitter_toml_ng::LANGUAGE.into(),
            Self::Markdown => tree_sitter_md::LANGUAGE.into(),
        }
    }

    /// The lexical class of a leaf `node`, or of a node compared whole.
    fn class(self, node: Node<'_>) -> Class {
        let kind = node.kind();
        let table = self.table();
        if table.literals.contains(&kind) {
            return Class::Literal;
        }
        if table.comments.contains(&kind) {
            return Class::Comment;
        }
        if node.child_count() > 0 {
            return Class::Structure;
        }
        if node.is_named() {
            if table.named_tokens.contains(&kind) {
                Class::Token
            } else {
                Class::Unclassified
            }
        } else if table.unclassified_anonymous.contains(&kind) {
            Class::Unclassified
        } else if is_lexical_token(kind) || table.odd_tokens.contains(&kind) {
            Class::Token
        } else {
            Class::Unclassified
        }
    }

    /// The language's lexical table.
    fn table(self) -> &'static Table {
        match self {
            Self::Rust => &RUST,
            Self::Python => &PYTHON,
            Self::JavaScript | Self::TypeScript | Self::Tsx => &ECMASCRIPT,
            Self::Go => &GO,
            Self::Json => &JSON,
            Self::Toml => &TOML,
            Self::Markdown => &MARKDOWN,
        }
    }

    /// Whether `character` is whitespace between tokens, a line break included.
    fn is_trivia(self, character: char) -> bool {
        self.is_break(character)
            || match self {
                // The Rust Reference, "Whitespace": Pattern_White_Space.
                Self::Rust => matches!(
                    character,
                    '\t' | '\u{b}'
                        | '\u{c}'
                        | '\r'
                        | ' '
                        | '\u{85}'
                        | '\u{200e}'
                        | '\u{200f}'
                        | '\u{2028}'
                        | '\u{2029}'
                ),
                // The Python Language Reference, "Whitespace between tokens".
                Self::Python => matches!(character, ' ' | '\t' | '\u{c}'),
                // ECMA-262, "White Space": TAB, VT, FF, ZWNBSP and the Zs category.
                Self::JavaScript | Self::TypeScript | Self::Tsx => matches!(
                    character,
                    '\t' | '\u{b}' | '\u{c}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
                        ..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
                ),
                // The Go specification, "Tokens": spaces, tabs and carriage returns besides
                // newlines.
                Self::Go => matches!(character, ' ' | '\t' | '\r'),
                // RFC 8259, section 2.
                Self::Json => matches!(character, ' ' | '\t'),
                // TOML 1.0.0: tab and space.
                Self::Toml => matches!(character, ' ' | '\t'),
                Self::Markdown => false,
            }
    }

    /// How many line breaks `gap` holds, a CRLF counting once, up to 255.
    fn breaks(self, gap: &str) -> u8 {
        let mut count = 0_u8;
        let mut characters = gap.chars().peekable();
        while let Some(character) = characters.next() {
            if character == '\r' && characters.peek() == Some(&'\n') {
                continue;
            }
            if self.is_break(character) {
                count = count.saturating_add(1);
            }
        }
        count
    }

    /// Whether `character` is (part of) a line break.
    fn is_break(self, character: char) -> bool {
        match self {
            Self::Rust | Self::Go => character == '\n',
            Self::Python | Self::Json | Self::Toml | Self::Markdown => {
                matches!(character, '\n' | '\r')
            }
            Self::JavaScript | Self::TypeScript | Self::Tsx => {
                matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}')
            }
        }
    }
}

/// What a leaf of the tree is to the proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// An identifier, keyword, punctuator or operator, compared by its text.
    Token,
    /// A literal, compared whole and exactly.
    Literal,
    /// A comment, compared whole and exactly; the gaps next to it keep their line breaks.
    Comment,
    /// A node with children, which the serializer descends into.
    Structure,
    /// Anything else, compared exactly with the gaps on both sides.
    Unclassified,
}

/// A language's lexical classification of the node kinds its grammar produces. Every kind a
/// leaf can have is listed somewhere or has the shape of a keyword or punctuator; the
/// completeness test holds each pinned grammar to that.
struct Table {
    /// Nodes compared whole and exactly: strings with their interpolations, numbers, regular
    /// expressions, characters, dates, quoted keys.
    literals: &'static [&'static str],
    comments: &'static [&'static str],
    /// Named leaves that are complete tokens.
    named_tokens: &'static [&'static str],
    /// Anonymous kinds that are tokens although they are not shaped like one.
    odd_tokens: &'static [&'static str],
    /// Anonymous kinds that are no token of the language, such as quotes outside a literal.
    unclassified_anonymous: &'static [&'static str],
}

/// Whether an anonymous kind is shaped like a keyword (letters, digits and `_`) or a punctuator
/// (ASCII punctuation other than quotes and backslashes).
fn is_lexical_token(kind: &str) -> bool {
    let keyword = kind
        .starts_with(|character: char| character.is_ascii_alphabetic() || character == '_')
        && kind
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_');
    let punctuator = !kind.is_empty()
        && kind.chars().all(|character| {
            character.is_ascii_punctuation() && !matches!(character, '"' | '`' | '\\')
        });
    keyword || punctuator
}

const RUST: Table = Table {
    literals: &[
        "string_literal",
        "raw_string_literal",
        "char_literal",
        "integer_literal",
        "float_literal",
        "shebang",
    ],
    comments: &["line_comment", "block_comment"],
    named_tokens: &[
        "identifier",
        "field_identifier",
        "type_identifier",
        "primitive_type",
        "shorthand_field_identifier",
        "crate",
        "self",
        "super",
        "metavariable",
        "fragment_specifier",
        "mutable_specifier",
        "boolean_literal",
    ],
    odd_tokens: &["macro_rules!"],
    unclassified_anonymous: &[r#"""#],
};

const PYTHON: Table = Table {
    literals: &["string", "integer", "float"],
    comments: &["comment"],
    named_tokens: &[
        "identifier",
        "true",
        "false",
        "none",
        "ellipsis",
        "keyword_separator",
        "positional_separator",
        "wildcard_import",
        "import_prefix",
    ],
    // `is not` and `not in` are two tokens each, compared with their spacing.
    odd_tokens: &["is not", "not in"],
    unclassified_anonymous: &[r"\"],
};

const ECMASCRIPT: Table = Table {
    literals: &[
        "string",
        "template_string",
        "template_literal_type",
        "regex",
        "number",
        "jsx_text",
        "html_character_reference",
        "hash_bang_line",
    ],
    comments: &["comment", "html_comment"],
    named_tokens: &[
        "identifier",
        "property_identifier",
        "shorthand_property_identifier",
        "shorthand_property_identifier_pattern",
        "private_property_identifier",
        "statement_identifier",
        "type_identifier",
        "this",
        "super",
        "true",
        "false",
        "null",
        "undefined",
        "import",
        "optional_chain",
        "this_type",
        "existential_type",
        "predefined_type",
        "accessibility_modifier",
        "override_modifier",
        "meta_property",
    ],
    odd_tokens: &["unique symbol"],
    unclassified_anonymous: &[r#"""#, "'", "`"],
};

const GO: Table = Table {
    literals: &[
        "interpreted_string_literal",
        "raw_string_literal",
        "rune_literal",
        "int_literal",
        "float_literal",
        "imaginary_literal",
    ],
    comments: &["comment"],
    named_tokens: &[
        "identifier",
        "field_identifier",
        "type_identifier",
        "package_identifier",
        "label_name",
        "blank_identifier",
        "nil",
        "true",
        "false",
        "iota",
        "dot",
    ],
    odd_tokens: &[],
    unclassified_anonymous: &[r#"""#, "`", "\u{0}"],
};

const JSON: Table = Table {
    literals: &["string", "number"],
    comments: &["comment"],
    named_tokens: &["true", "false", "null"],
    odd_tokens: &[],
    unclassified_anonymous: &[r#"""#],
};

const TOML: Table = Table {
    literals: &[
        "string",
        "quoted_key",
        "bare_key",
        "integer",
        "float",
        "boolean",
        "offset_date_time",
        "local_date_time",
        "local_date",
        "local_time",
    ],
    comments: &["comment"],
    named_tokens: &[],
    odd_tokens: &[],
    unclassified_anonymous: &[r#"""#, r#"""""#, "'", "\'\'\'"],
};

// Markdown uses its own paragraph proof and leaves program token classes unclassified.
static MARKDOWN: Table = Table {
    literals: &[],
    comments: &[],
    named_tokens: &[],
    odd_tokens: &[],
    unclassified_anonymous: &[],
};

/// A parsed file: its canonical form for the equivalence proof, and its leaf tokens.
pub(crate) struct ParsedFile {
    /// The canonical serialization, or `None` when the file has a parse error or holds
    /// something the language does not allow, such as a comment in JSON.
    pub canonical: Option<Vec<u8>>,
    /// Byte ranges of leaf tokens (literals and comments count as one token), in source order.
    /// An empty range is a semicolon that automatic semicolon insertion supplies, where the
    /// statement it ends stops.
    pub tokens: Vec<Range<usize>>,
    /// For each token, the byte range of `canonical` that records the gap before it: what the
    /// proof keeps of that whitespace, and of the line's indentation where it matters, as in
    /// Python.
    /// For an omitted comma and the token after it, the range is of `aside` instead.
    gaps: Vec<Range<usize>>,
    /// The indices of the tokens that are optional trailing commas, which `canonical` leaves out
    /// (PLAN.md, "Commas and other punctuation"), in ascending order.
    omitted: Vec<usize>,
    /// The keys of the gaps on both sides of each omitted comma, as they would be with the
    /// comma kept: `canonical` records one gap across the comma instead, which neither is.
    aside: Vec<u8>,
    /// The indices of the tokens that are plain string literals, which `canonical` records by
    /// what lies between their quotes, in ascending order.
    quoted: Vec<usize>,
    /// The indices of the tokens that are semicolons ending a statement that automatic semicolon
    /// insertion could end too, written out or supplied, in ascending order.
    terminators: Vec<usize>,
    /// The paragraphs of prose whose line breaks a rewrap may move, in order.
    pub paragraphs: Vec<Paragraph>,
}

/// What the formatting proof compares of a token: two tokens with equal items mean the same,
/// whatever their text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Item<'s> {
    /// Its text, as for almost every token.
    Text(&'s str),
    /// What lies between the quotes of a plain string literal, which is its value.
    Quoted(&'s str),
    /// The semicolon that ends a statement, written out or supplied by automatic semicolon
    /// insertion.
    Terminator,
}

/// Whether a gap with key `key` may break lines or not without changing anything: a wrap site
/// whose indentation is not recorded, such as a gap inside brackets.
pub(crate) fn breaks_free(key: &[u8]) -> bool {
    // A wrap site's gap is one `w` field, the tag, a length of eight bytes and the values
    // `[line, touch]`, whose `line` is 2 (see `Serializer::gap`); a recorded indentation, as
    // Python's, follows it as another field.
    key.len() == 11 && key.first() == Some(&b'w') && key.get(9) == Some(&2)
}

/// Whether a gap with key `key` may also vanish without changing anything, its tokens touching:
/// a wrap site where whether the tokens touch is not recorded either, as next to a bracket.
pub(crate) fn may_vanish(key: &[u8]) -> bool {
    // The second value of the `w` field, `touch`, is 2 when touching cannot matter.
    breaks_free(key) && key.get(10) == Some(&2)
}

/// What a gap's key says of the indentation after the gap's last line break.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Indentation<'a> {
    /// Nothing: the indentation means nothing there, as anywhere in Rust or inside Python's
    /// brackets.
    Free,
    /// These bytes, which mean something there, as at the start of a Python statement, where
    /// none, at column zero, means something too.
    Recorded(&'a [u8]),
}

/// What a gap with key `key` says of the indentation after its last line break, or `None` when
/// the key keeps more of the gap's bytes than that.
///
/// A gap between classified tokens keeps no byte of its whitespace but Python's indentation,
/// recorded as an `i` field after the gap's `w` or `k` field (see `Serializer::gap` and
/// `Serializer::python_indentation`); a gap kept byte for byte is an `x` field, and the text
/// before the first token a `p` field.
/// So two gaps whose keys differ only in what they say of the text before their last line
/// break, such as whether a blank line or a bracket comes first, are equivalent from there on
/// when they say the same of the indentation.
pub(crate) fn gap_indentation(key: &[u8]) -> Option<Indentation<'_>> {
    /// One field of a key, as `push_field` writes it, and what follows it.
    struct Field<'a> {
        tag: u8,
        bytes: &'a [u8],
        rest: &'a [u8],
    }
    fn field(key: &[u8]) -> Option<Field<'_>> {
        let (&tag, rest) = key.split_first()?;
        let (length, rest) = rest.split_first_chunk::<8>()?;
        let length = usize::try_from(u64::from_le_bytes(*length)).ok()?;
        Some(Field {
            tag,
            bytes: rest.get(..length)?,
            rest: rest.get(length..)?,
        })
    }
    let gap = field(key)?;
    if !matches!(gap.tag, b'w' | b'k') {
        return None;
    }
    if gap.rest.is_empty() {
        return Some(Indentation::Free);
    }
    match field(gap.rest)? {
        Field {
            tag: b'i',
            bytes,
            rest: [],
        } => Some(Indentation::Recorded(bytes)),
        Field { .. } => None,
    }
}

impl ParsedFile {
    /// What the proof keeps of the gap before token `token`: two gaps with equal keys are
    /// equivalent, so changing one into the other changes nothing. `None` when the file is
    /// refused, which proves nothing.
    ///
    /// The gaps on both sides of an omitted trailing comma have the keys they would have with
    /// the comma kept.
    pub(crate) fn gap_key(&self, token: usize) -> Option<&[u8]> {
        let canonical = self.canonical.as_ref()?;
        let range = self.gaps.get(token)?.clone();
        let beside_omitted = self.is_omitted(token)
            || token
                .checked_sub(1)
                .is_some_and(|comma| self.is_omitted(comma));
        if beside_omitted {
            self.aside.get(range)
        } else {
            canonical.get(range)
        }
    }

    /// Whether token `token` is an optional trailing comma that the canonical form leaves out.
    fn is_omitted(&self, token: usize) -> bool {
        self.omitted.binary_search(&token).is_ok()
    }

    /// The tokens that lie in `range`, wholly or in part, each with its index.
    /// A supplied semicolon, which takes no bytes, lies in the range that ends where it stands,
    /// as the statement it ends does, and not in the one that starts there.
    pub(crate) fn within<'p>(
        &'p self,
        range: &Range<usize>,
    ) -> impl Iterator<Item = (usize, &'p Range<usize>)> + use<'p> {
        let first = self
            .tokens
            .partition_point(|token| token.end <= range.start);
        let end = range.end;
        self.tokens
            .get(first..)
            .unwrap_or_default()
            .iter()
            .enumerate()
            .take_while(move |(_, token)| {
                token.start < end || (token.start == end && token.is_empty())
            })
            .map(move |(offset, token)| (first + offset, token))
    }

    /// What the formatting proof compares of token `token` of `source`, the file parsed: its
    /// text, but for a plain string literal or a statement's semicolon. A file the proof refuses
    /// compares text alone.
    pub(crate) fn item<'s>(&self, token: usize, source: &'s str) -> Item<'s> {
        let text = self
            .tokens
            .get(token)
            .and_then(|range| source.get(range.clone()))
            .unwrap_or_default();
        if self.canonical.is_none() {
            Item::Text(text)
        } else if self.terminators.binary_search(&token).is_ok() {
            Item::Terminator
        } else if self.quoted.binary_search(&token).is_ok() {
            Item::Quoted(
                text.get(1..text.len().saturating_sub(1))
                    .unwrap_or_default(),
            )
        } else {
            Item::Text(text)
        }
    }

    /// What the proof compares of the tokens inside `range` the canonical form keeps, every token
    /// but the trailing commas it leaves out; a token that starts or ends outside `range` is
    /// clipped to it and compares by the text inside.
    pub(crate) fn kept_items<'s>(
        &'s self,
        source: &'s str,
        range: &Range<usize>,
    ) -> impl Iterator<Item = Item<'s>> + 's {
        let range = range.clone();
        self.within(&range)
            .filter(|&(index, _)| !self.is_omitted(index))
            .map(move |(index, token)| {
                if token.start >= range.start && token.end <= range.end {
                    self.item(index, source)
                } else {
                    let clipped = token.start.max(range.start)..token.end.min(range.end);
                    Item::Text(source.get(clipped).unwrap_or_default())
                }
            })
    }

    /// Shrinks the retained buffers to drop allocation slack before long-lived caching.
    pub(crate) fn shrink_to_fit(&mut self) {
        if let Some(canonical) = &mut self.canonical {
            canonical.shrink_to_fit();
        }
        self.tokens.shrink_to_fit();
        self.gaps.shrink_to_fit();
        self.omitted.shrink_to_fit();
        self.aside.shrink_to_fit();
        self.quoted.shrink_to_fit();
        self.terminators.shrink_to_fit();
        self.paragraphs.shrink_to_fit();
        for paragraph in &mut self.paragraphs {
            paragraph.separator.shrink_to_fit();
            paragraph.words.shrink_to_fit();
        }
    }

    /// Minimum bytes this parsed file needs even after shrinking, counting used buffer lengths.
    pub(crate) fn used_bytes(&self) -> usize {
        size_of::<Self>()
            + self.canonical.as_ref().map_or(0, Vec::len)
            + (self.tokens.len() + self.gaps.len()) * size_of::<Range<usize>>()
            + (self.omitted.len() + self.quoted.len() + self.terminators.len()) * size_of::<usize>()
            + self.aside.len()
            + self
                .paragraphs
                .iter()
                .map(|paragraph| {
                    size_of::<Paragraph>()
                        + paragraph.separator.len()
                        + paragraph.words.len() * size_of::<Word>()
                })
                .sum::<usize>()
    }

    /// Actual bytes held by this parsed file, counting allocated buffer capacities.
    pub(crate) fn allocated_bytes(&self) -> usize {
        size_of::<Self>()
            + self.canonical.as_ref().map_or(0, Vec::capacity)
            + (self.tokens.capacity() + self.gaps.capacity()) * size_of::<Range<usize>>()
            + (self.omitted.capacity() + self.quoted.capacity() + self.terminators.capacity())
                * size_of::<usize>()
            + self.aside.capacity()
            + self.paragraphs.capacity() * size_of::<Paragraph>()
            + self
                .paragraphs
                .iter()
                .map(|paragraph| {
                    paragraph.separator.capacity() + paragraph.words.capacity() * size_of::<Word>()
                })
                .sum::<usize>()
    }
}

/// One version of a file in [`splice_is_formatting_only`]: its text, its canonical form, and the
/// bytes that change.
pub(crate) struct Spliced<'a> {
    pub text: &'a str,
    pub canonical: &'a [u8],
    pub range: Range<usize>,
}

/// Whether replacing `old`'s bytes with `new`'s changes nothing but formatting: each version
/// with the other's bytes put in has its own canonical form, as `canonical` makes it.
pub(crate) fn splice_is_formatting_only(
    canonical: impl Fn(&str) -> Option<Vec<u8>>,
    old: &Spliced<'_>,
    new: &Spliced<'_>,
) -> bool {
    let splice = |into: &Spliced<'_>, from: &Spliced<'_>| {
        let with = from.text.get(from.range.clone())?;
        Some(
            [
                into.text.get(..into.range.start)?,
                with,
                into.text.get(into.range.end..)?,
            ]
            .concat(),
        )
    };
    let keeps = |into: &Spliced<'_>, from: &Spliced<'_>| {
        splice(into, from)
            .and_then(|text| canonical(&text))
            .is_some_and(|canonical| canonical == into.canonical)
    };
    keeps(old, new) && keeps(new, old)
}

/// The canonical form of `source` for proving that a change since review is only formatting:
/// [`parse`]'s, but a soft break before an opening parenthesis in a Markdown paragraph is
/// formatting too, which the per-chunk proof, whose results analyses keep, does not take it for.
pub(crate) fn since_review_canonical(language: Language, source: &str) -> Option<Vec<u8>> {
    if language != Language::Markdown {
        return canonical(language, source);
    }
    let tree = tree(language, source)?;
    crate::markdown::canonical(
        source,
        &tree,
        crate::markdown::Breaks::AlsoBeforeParentheses,
    )
}

/// Parses `source` as `language` into its syntax tree, or `None` when the parser fails entirely.
fn tree(language: Language, source: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&language.grammar()).ok()?;
    parser.parse(source, None)
}

/// Parses `source` as `language`: its canonical form, its leaf tokens with the keys of their
/// gaps, and its paragraphs of prose.
///
/// Returns `None` when the parser fails entirely.
pub(crate) fn parse(language: Language, source: &str) -> Option<ParsedFile> {
    let tree = tree(language, source)?;
    if language == Language::Markdown {
        let read = crate::markdown::read(source, &tree);
        let (canonical, paragraphs) = read.map_or((None, Vec::new()), |(canonical, paragraphs)| {
            let paragraphs = paragraphs
                .into_iter()
                .filter_map(|words| {
                    let lines = physical_lines(source, &words);
                    paragraph(source, words, &lines)
                })
                .collect();
            (Some(canonical), paragraphs)
        });
        return Some(ParsedFile {
            canonical,
            tokens: crate::text::generic_tokens(source),
            gaps: Vec::new(),
            omitted: Vec::new(),
            aside: Vec::new(),
            quoted: Vec::new(),
            terminators: Vec::new(),
            paragraphs,
        });
    }
    let mut parsed = serialize(language, &tree, source, HashMap::new());
    if parsed.canonical.is_some() {
        parsed.paragraphs = comment_paragraphs(language, &tree, source);
    }
    Some(parsed)
}

/// The canonical form of `source` as [`parse`] gives it, for a proof that compares forms alone.
pub(crate) fn canonical(language: Language, source: &str) -> Option<Vec<u8>> {
    let tree = tree(language, source)?;
    if language == Language::Markdown {
        return crate::markdown::canonical(source, &tree, crate::markdown::Breaks::BeforeWords);
    }
    serialize(language, &tree, source, HashMap::new()).canonical
}

/// The canonical form of `source` that takes a rewrap of comments for formatting, as
/// [`parse`]'s does not: a group of comments that [`prose_group`] reads as prose compares by its
/// marker, words and paragraphs, and any other comment exactly, as in [`parse`]. Markdown has no
/// comments.
pub(crate) fn prose_canonical(language: Language, source: &str) -> Option<Vec<u8>> {
    if language == Language::Markdown {
        return None;
    }
    let tree = tree(language, source)?;
    let groups = prose_groups(language, &tree, source);
    serialize(language, &tree, source, groups).canonical
}

/// Appends a length-prefixed byte string, so field boundaries are unambiguous.
pub(crate) fn push_field(out: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    out.push(tag);
    out.extend_from_slice(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// Walks the tree in source order, emitting the canonical form and collecting leaf tokens.
struct Serializer<'a> {
    language: Language,
    source: &'a str,
    canonical: Vec<u8>,
    tokens: Vec<Range<usize>>,
    gaps: Vec<Range<usize>>,
    omitted: Vec<usize>,
    /// The last leaf; an omitted comma is not one.
    previous: Option<Leaf<'a>>,
    /// The trailing comma left out since the last leaf, which the gap before the next leaf
    /// leaves out too.
    skipped: Option<Node<'a>>,
    /// The keys of the gaps before an omitted comma and the leaf after it, as they are, for
    /// display; the canonical form keeps neither.
    aside: Vec<u8>,
    /// Python only: bracket nesting depth, inside which line breaks are insignificant.
    bracket_depth: usize,
    /// Whether the source holds something the proof refuses outright.
    refused: bool,
    /// The nodes open around the current one, outermost first: the context a gap is judged in,
    /// carried down the walk so no gap looks up through its ancestors.
    frames: Vec<Frame<'a>>,
    /// Where the gap before the next leaf lies: the shallowest frame whose children it separates
    /// since the last leaf, with the kind of the child before it.
    split: Option<(usize, &'a str)>,
    /// The comments that compare as prose, by node: the first of each group with the group's
    /// canonical form, which stands for the others; empty in [`parse`]'s form.
    groups: HashMap<usize, Grouped>,
    /// The tokens recorded by what lies between their quotes, as [`ParsedFile::quoted`].
    quoted: Vec<usize>,
    /// The semicolons that end statements, as [`ParsedFile::terminators`].
    terminators: Vec<usize>,
    /// The semicolon recorded where the last statement stopped without one, until the next
    /// token shows whether automatic semicolon insertion supplies it.
    owed: Option<Owed>,
    /// The comments since the last token, when there are any.
    comments: Option<Comments<'a>>,
}

/// A leaf the walk has passed, as the gap after it is judged.
#[derive(Debug, Clone, Copy)]
struct Leaf<'a> {
    kind: &'a str,
    text: &'a str,
    /// Where it ends in the source.
    end: usize,
    class: Class,
}

/// Where a statement that stops without a semicolon gets one: after its last token, and before
/// any comments recorded since.
#[derive(Debug, Clone, Copy)]
struct Spot<'a> {
    /// The offset in the canonical form.
    at: usize,
    /// The index the semicolon's token takes.
    token: usize,
    /// The statement's last token.
    last: Leaf<'a>,
    /// The split of the gap before the semicolon, as [`Serializer::split`].
    split: Option<(usize, &'a str)>,
}

/// A run of comments right after a token, which a statement that stops at that token may hold.
#[derive(Debug, Clone, Copy)]
struct Comments<'a> {
    /// Where a semicolon after the token would go.
    spot: Spot<'a>,
    /// The index of the frame whose children the comments are.
    depth: usize,
}

/// A semicolon recorded where a statement stopped without one (see
/// [`Serializer::supply_semicolon`]).
#[derive(Debug, Clone, Copy)]
struct Owed {
    /// Where the statement stops, the end of its last token.
    end: usize,
    /// Its empty token's index.
    token: usize,
    /// Where the tag of its text field lies in the canonical form.
    tag: usize,
}

/// A comment of a group that reads as prose.
enum Grouped {
    /// The first, with the group's canonical form.
    Head(Vec<u8>),
    /// One after it.
    Member,
}

/// What the canonical form keeps of a gap between two leaves.
enum Gap<'g> {
    /// The bytes, exactly.
    Exact(&'g str),
    /// Next to a comment: how many line breaks, up to two.
    BesideComment(u8),
    /// Between two tokens: whether it breaks the line, and whether they touch, each 2 where it
    /// cannot matter.
    Between { line: u8, touch: u8 },
}

impl Gap<'_> {
    fn push(&self, out: &mut Vec<u8>) {
        match *self {
            Self::Exact(gap) => push_field(out, b'x', gap.as_bytes()),
            Self::BesideComment(breaks) => push_field(out, b'k', &[breaks]),
            Self::Between { line, touch } => push_field(out, b'w', &[line, touch]),
        }
    }
}

/// One open node during the walk.
#[derive(Debug, Clone, Copy)]
struct Frame<'a> {
    node: Node<'a>,
    /// Whether the node is, or is inside, a JSX element's name.
    jsx_name: bool,
    /// Rust only: whether an attribute or a macro can see the node's tokens, so every comma in
    /// it is kept.
    observed: bool,
    /// Rust only: whether a run of attributes that see their target has passed among the
    /// node's children and waits for that target, the next child.
    attributes_pending: bool,
    /// Rust only: whether an attribute sees the node's last child so far, past comments: an
    /// attribute on a list's last element sees the separator after it too, a trailing comma
    /// and its spacing included. A macro there sees only its own tokens.
    last_child_observed: bool,
    /// Whether the node is, or is inside, type syntax whose strings keep their quotes (see
    /// [`is_type_syntax`]).
    types: bool,
}

/// Whether a Rust node of `kind` holds tokens a macro reads as they are: a token tree, a
/// macro invocation or a macro definition.
fn is_macro_tokens(kind: &str) -> bool {
    matches!(kind, "token_tree" | "macro_invocation" | "macro_definition")
}

fn serialize<'a>(
    language: Language,
    tree: &'a Tree,
    source: &'a str,
    groups: HashMap<usize, Grouped>,
) -> ParsedFile {
    let root = tree.root_node();
    let mut serializer = Serializer {
        language,
        source,
        canonical: Vec::with_capacity(source.len() * 2),
        tokens: Vec::new(),
        gaps: Vec::new(),
        omitted: Vec::new(),
        previous: None,
        skipped: None,
        aside: Vec::new(),
        bracket_depth: 0,
        refused: false,
        frames: Vec::new(),
        split: None,
        groups,
        quoted: Vec::new(),
        terminators: Vec::new(),
        owed: None,
        comments: None,
    };
    serializer.node(root);
    serializer.end();
    let refused = serializer.refused || root.has_error();
    ParsedFile {
        canonical: (!refused).then_some(serializer.canonical),
        tokens: serializer.tokens,
        gaps: serializer.gaps,
        omitted: serializer.omitted,
        aside: serializer.aside,
        quoted: serializer.quoted,
        terminators: serializer.terminators,
        paragraphs: Vec::new(),
    }
}

impl<'a> Serializer<'a> {
    fn text(&self, range: Range<usize>) -> &'a str {
        self.source.get(range).unwrap_or("")
    }

    /// Serializes `root` and its subtree iteratively, so deep trees cannot overflow the stack.
    /// Each node and gap costs constant work, whatever the tree's depth.
    fn node(&mut self, root: Node<'a>) {
        let mut cursor = root.walk();
        let mut entered = true;
        loop {
            if entered && matches!(self.groups.get(&cursor.node().id()), Some(Grouped::Member)) {
                // The group's first comment stands for it.
                self.previous = Some(self.leaf_of(cursor.node(), Class::Comment));
                self.split = None;
            } else if entered && self.is_optional_trailing_comma(cursor.node()) {
                self.omit(cursor.node());
            } else if entered {
                let node = cursor.node();
                let observed = self.observed(node);
                let class = self.language.class(node);
                if class == Class::Comment {
                    self.note_comment();
                }
                let field = cursor.field_name();
                push_field(&mut self.canonical, b'f', field.unwrap_or("").as_bytes());
                let kind = node.kind();
                let tag = if node.is_named() { b'n' } else { b'a' };
                push_field(&mut self.canonical, tag, kind.as_bytes());
                if node.is_missing() {
                    self.canonical.push(b'm');
                }
                if class != Class::Structure {
                    let value = (class == Class::Literal)
                        .then(|| self.plain_string(node, field))
                        .flatten();
                    self.leaf(node, class, value);
                } else if cursor.goto_first_child() {
                    let parent = self.frames.last().copied();
                    let jsx_name = parent.is_some_and(|parent| {
                        parent.jsx_name
                            || (field == Some("name") && parent.node.kind().starts_with("jsx_"))
                    });
                    let types = parent.is_some_and(|parent| parent.types)
                        || is_type_syntax(self.language, kind);
                    self.frames.push(Frame {
                        node,
                        jsx_name,
                        observed,
                        attributes_pending: false,
                        last_child_observed: false,
                        types,
                    });
                    self.canonical.push(b'(');
                    continue;
                }
            }
            let child = cursor.node().kind();
            if cursor.goto_next_sibling() {
                // The next leaf's gap separates two children of the innermost open node, or of
                // a shallower one when an earlier step since the last leaf was shallower.
                let depth = self.frames.len().saturating_sub(1);
                if self.split.is_none_or(|(split, _)| depth < split) {
                    self.split = Some((depth, child));
                }
                entered = true;
                continue;
            }
            if !cursor.goto_parent() {
                break;
            }
            let ended =
                self.has_semicolon_slot(cursor.node()) && self.end_statement(cursor.node(), child);
            // A child that turned observed after it was entered, as a match arm or a field
            // initializer holding an attribute does, is observed for its parent's list too.
            if let Some(closed) = self.frames.pop()
                && let Some(parent) = self.frames.last_mut()
                && closed.node.is_named()
                && !closed.node.is_extra()
            {
                parent.last_child_observed |=
                    closed.observed && !is_macro_tokens(closed.node.kind());
            }
            if !ended {
                self.canonical.push(b')');
            }
            if cursor.node() == root {
                break;
            }
            entered = false;
        }
    }

    /// What the walk keeps of `node`, a leaf of `class`, for the gap after it.
    fn leaf_of(&self, node: Node<'a>, class: Class) -> Leaf<'a> {
        Leaf {
            kind: node.kind(),
            text: self.text(node.byte_range()),
            end: node.end_byte(),
            class,
        }
    }

    /// Records one leaf: the gap before it, Python's indentation, and its exact text, or `value`,
    /// what lies between its quotes, for a plain string whose quotes may change.
    fn leaf(&mut self, node: Node<'a>, class: Class, value: Option<&'a str>) {
        let range = node.byte_range();
        push_field(&mut self.canonical, b'c', &[class as u8]);
        if range.is_empty() {
            // A zero-width node, such as an automatic semicolon, has no bytes or gaps.
            return;
        }
        if self.language == Language::Json && class == Class::Comment {
            // A comment is not JSON.
            self.refused = true;
        }
        let next = self.leaf_of(node, class);
        if class != Class::Comment {
            self.comments = None;
            if let Some(owed) = self.owed.take() {
                self.settle(owed, next, range.start);
            }
        }
        let gap_start = self.canonical.len();
        let mut beside_comma = None;
        match (self.previous, self.skipped.take()) {
            (None, _) => {
                let prefix = self.text(0..range.start).as_bytes().to_vec();
                push_field(&mut self.canonical, b'p', &prefix);
            }
            (Some(previous), None) => {
                let gap = self.text(previous.end..range.start);
                self.gap(gap, previous, next).push(&mut self.canonical);
            }
            (Some(previous), Some(comma)) => {
                // The canonical form judges the gap as if the omitted comma were not there, the
                // whitespace on its two sides joined, and display the gap after the comma.
                let joined = [
                    self.text(previous.end..comma.start_byte()),
                    self.text(comma.end_byte()..range.start),
                ]
                .concat();
                self.gap(&joined, previous, next).push(&mut self.canonical);
                let aside_start = self.aside.len();
                let gap = self.text(comma.end_byte()..range.start);
                self.gap(gap, self.leaf_of(comma, Class::Token), next)
                    .push(&mut self.aside);
                beside_comma = Some(aside_start..self.aside.len());
            }
        }
        if self.language == Language::Python {
            self.python_indentation(&range);
        }
        self.gaps
            .push(beside_comma.unwrap_or(gap_start..self.canonical.len()));
        if let Some(Grouped::Head(group)) = self.groups.get(&node.id()) {
            push_field(&mut self.canonical, b'g', group);
        } else if let Some(value) = value {
            self.quoted.push(self.tokens.len());
            push_field(&mut self.canonical, b'q', value.as_bytes());
        } else {
            push_field(&mut self.canonical, b't', next.text.as_bytes());
        }
        self.tokens.push(range);
        self.previous = Some(next);
        self.split = None;
    }

    /// Notes a comment the walk is about to record: the first after a token starts a run of them
    /// that a statement stopping at that token may hold (see [`Self::end_statement`]).
    fn note_comment(&mut self) {
        if let Some(previous) = self.previous
            && previous.class != Class::Comment
        {
            self.comments = Some(Comments {
                spot: Spot {
                    at: self.canonical.len(),
                    token: self.tokens.len(),
                    last: previous,
                    split: self.split,
                },
                depth: self.frames.len().saturating_sub(1),
            });
        }
    }

    /// What lies between the quotes of `literal`, the `field` child of the innermost open node,
    /// when it is a plain string literal in a value position, so its quotes may change: its value
    /// is what lies between them (see [`between_plain_quotes`]), and nothing reads its text.
    ///
    /// - JavaScript and TypeScript (ECMA-262, "Static Semantics: SV"): a string literal that is an
    ///   expression or a module specifier means its string value (see [`ecmascript_value`]).
    ///   Outside them, a directive such as `"use strict"`, a JSX attribute, a literal type, a
    ///   `typeof` query and an `import(...)` keep their text.
    /// - Python (Language Reference, "String and Bytes literals"): an unprefixed one-line string in
    ///   an expression is a `str` of what lies between its quotes (see [`python_value`]).
    ///   Docstrings, implicit concatenations, annotations, which
    ///   `from __future__ import annotations` keeps as source text, and anything in an f-string
    ///   keep their text.
    fn plain_string(&self, literal: Node<'a>, field: Option<&str>) -> Option<&'a str> {
        let (outer, parent) = match self.frames.as_slice() {
            [.., outer, parent] => (Some(outer.node), parent),
            [parent] => (None, parent),
            [] => return None,
        };
        let value = !parent.types
            && literal.kind() == "string"
            && match self.language {
                Language::JavaScript | Language::TypeScript | Language::Tsx => {
                    ecmascript_value(parent.node.kind(), outer, field)
                }
                Language::Python => python_value(parent.node.kind()),
                Language::Rust
                | Language::Go
                | Language::Json
                | Language::Toml
                | Language::Markdown => false,
            };
        value
            .then(|| between_plain_quotes(self.text(literal.byte_range())))
            .flatten()
    }

    /// Whether `statement`, the node just closed in the walk, is a JavaScript or TypeScript
    /// statement whose closing semicolon automatic semicolon insertion may supply, so the
    /// canonical form records one whether it is written out or not (PLAN.md, "Commas and other
    /// punctuation"):
    ///
    /// - a simple static import or export, whose source or braces end it;
    /// - a `const` or `let` declaration in a statement list or an `export`, never in a loop's
    ///   head;
    /// - an expression statement in a statement list or an `if`;
    /// - a `return` with its operand on its own line, which ECMA-262's `[no LineTerminator here]`
    ///   requires.
    ///
    /// Empty statements, `for` heads, class and type members, `break`, `continue`, `throw`,
    /// `var` and every other statement keep their semicolons exact.
    fn has_semicolon_slot(&self, statement: Node<'a>) -> bool {
        if !matches!(
            self.language,
            Language::JavaScript | Language::TypeScript | Language::Tsx
        ) {
            return false;
        }
        let Some(parent) = self
            .frames
            .len()
            .checked_sub(2)
            .and_then(|index| self.frames.get(index))
            .map(|frame| frame.node.kind())
        else {
            return false;
        };
        let in_list = |more: &[&str]| {
            matches!(
                parent,
                "program" | "statement_block" | "switch_case" | "switch_default"
            ) || more.contains(&parent)
        };
        match statement.kind() {
            "expression_statement" => in_list(&["if_statement", "else_clause"]),
            "return_statement" => {
                in_list(&["if_statement", "else_clause"]) && self.returns_on_its_line(statement)
            }
            "lexical_declaration" => {
                in_list(&["export_statement"])
                    && statement
                        .child(0)
                        .is_some_and(|keyword| matches!(keyword.kind(), "const" | "let"))
            }
            "import_statement" => {
                parent == "program"
                    && statement
                        .child_by_field_name("source")
                        .is_some_and(|source| last_but_semicolon(statement) == Some(source))
            }
            "export_statement" => {
                parent == "program"
                    && last_but_semicolon(statement).is_some_and(|last| {
                        last.kind() == "export_clause"
                            || Some(last) == statement.child_by_field_name("source")
                    })
            }
            _ => false,
        }
    }

    /// Whether `statement`, a `return`, has an operand that starts on its line.
    fn returns_on_its_line(&self, statement: Node<'a>) -> bool {
        let (Some(keyword), Some(operand)) = (statement.child(0), statement.child(1)) else {
            return false;
        };
        operand.is_named()
            && !operand.is_extra()
            && !self
                .text(keyword.end_byte()..operand.start_byte())
                .chars()
                .any(|character| self.language.is_break(character))
    }

    /// Ends `statement`, which has a semicolon slot (see [`Self::has_semicolon_slot`]) and whose
    /// last child is of kind `last_child`: a semicolon written out at its end is its
    /// terminator, and where it stops at a token without one, one is supplied there, before any
    /// comments that close it.
    /// Returns whether it recorded the statement's close, which it does with a supplied
    /// semicolon.
    fn end_statement(&mut self, statement: Node<'a>, last_child: &'a str) -> bool {
        let Some(previous) = self.previous else {
            return false;
        };
        if previous.end != statement.end_byte() || self.owed.is_some() {
            return false;
        }
        if previous.kind == ";" {
            self.terminators.push(self.tokens.len().saturating_sub(1));
            return false;
        }
        let depth = self.frames.len().saturating_sub(1);
        let spot = match previous.class {
            Class::Token | Class::Literal => Spot {
                at: self.canonical.len(),
                token: self.tokens.len(),
                last: previous,
                split: Some((depth, last_child)),
            },
            // The grammar ends a statement after a comment on its last line when automatic
            // semicolon insertion ends it, and before the comment when its semicolon is written
            // out, so the supplied semicolon and the statement's close go before the comment.
            Class::Comment => match self.comments {
                Some(comments) if comments.depth == depth => comments.spot,
                _ => return false,
            },
            Class::Structure | Class::Unclassified => return false,
        };
        if !matches!(spot.last.class, Class::Token | Class::Literal) {
            return false;
        }
        self.supply_semicolon(spot);
        true
    }

    /// Records the semicolon a statement would end with at `spot`, right after its last token,
    /// exactly as one written out there would be, with the statement's close after it and an
    /// empty token for display; any comments already recorded after the spot move after them.
    /// Whether automatic semicolon insertion really supplies it shows only at the next token,
    /// which settles it (see [`Self::settle`]).
    fn supply_semicolon(&mut self, spot: Spot<'a>) {
        let semicolon = Leaf {
            kind: ";",
            text: ";",
            end: spot.last.end,
            class: Class::Token,
        };
        let mut item = Vec::new();
        push_field(&mut item, b'f', b"");
        push_field(&mut item, b'a', b";");
        push_field(&mut item, b'c', &[Class::Token as u8]);
        let gap_start = item.len();
        let split = std::mem::replace(&mut self.split, spot.split);
        self.gap("", spot.last, semicolon).push(&mut item);
        self.split = split;
        let gap = spot.at + gap_start..spot.at + item.len();
        let tag = spot.at + item.len();
        push_field(&mut item, b't', b";");
        item.push(b')');
        let moved = item.len();
        self.canonical.splice(spot.at..spot.at, item);
        for range in self.gaps.get_mut(spot.token..).unwrap_or_default() {
            *range = range.start + moved..range.end + moved;
        }
        self.gaps.insert(spot.token, gap);
        self.tokens.insert(spot.token, spot.last.end..spot.last.end);
        self.terminators.push(spot.token);
        self.owed = Some(Owed {
            end: spot.last.end,
            token: spot.token,
            tag,
        });
        self.comments = None;
    }

    /// Settles the semicolon `owed` where a statement stopped, now that `next`, the first token
    /// after it, starting at `start`, shows whether automatic semicolon insertion supplies it
    /// (ECMA-262, 12.10): before a `}`, or after a line terminator before a token that no
    /// production can take there.
    /// A supplied semicolon stays, and the gap after it is judged as after one written out.
    /// Any other is marked unproven in the canonical form, which then equals no form with a
    /// semicolon written out there, and its token goes; only comments came after it.
    fn settle(&mut self, owed: Owed, next: Leaf<'a>, start: usize) {
        let broken = self
            .text(owed.end..start)
            .chars()
            .any(|character| self.language.is_break(character));
        let supplied = next.class == Class::Token
            && (next.text == "}" || (broken && cannot_continue_a_statement(next.text)));
        if !supplied {
            if let Some(tag) = self.canonical.get_mut(owed.tag) {
                *tag = b'u';
            }
            self.tokens.remove(owed.token);
            self.gaps.remove(owed.token);
            // No terminator came after it.
            self.terminators.pop();
        } else if self
            .previous
            .is_some_and(|previous| previous.end == owed.end)
        {
            self.previous = Some(Leaf {
                kind: ";",
                text: ";",
                end: owed.end,
                class: Class::Token,
            });
        }
    }

    /// Whether `node` is an optional trailing comma, which the canonical form leaves out: an
    /// anonymous `,` after the real last element of a list the language allows one in (see
    /// [`trailing_comma_closer`]), right before the list's closing delimiter, with only
    /// whitespace on either side, and in nothing a Rust attribute or macro sees.
    fn is_optional_trailing_comma(&self, node: Node<'a>) -> bool {
        if node.is_named() || node.kind() != "," {
            return false;
        }
        let (Some(list), Some(closer)) = (self.frames.last(), self.comma_list_closer()) else {
            return false;
        };
        let Some(previous) = self.previous else {
            return false;
        };
        let end = list.node.end_byte();
        let closer_start = end.saturating_sub(closer.len());
        let trivia = |range: Range<usize>| {
            self.source.get(range).is_some_and(|text| {
                text.chars()
                    .all(|character| self.language.is_trivia(character))
            })
        };
        // Only a list's last comma has nothing but whitespace up to the closing delimiter, so the
        // test of the list's children runs once per list at most.
        matches!(previous.class, Class::Token | Class::Literal)
            && self.text(closer_start..end) == closer
            && trivia(previous.end..node.start_byte())
            && trivia(node.end_byte()..closer_start)
            && ends_list(self.language, list.node, node)
    }

    /// The closing delimiter of the innermost open node when it is a list whose optional
    /// trailing comma the canonical form leaves out: a production [`trailing_comma_closer`]
    /// names, which no Rust attribute or macro sees, not even through its last element, and
    /// neither an import's arguments nor a setter's parameter (`set v(a,)` is invalid).
    /// TypeScript rejects `import("dep",)` as an import type (diagnostic 1005); as an
    /// expression it accepts one, and keeping that comma there too is a conservative choice.
    fn comma_list_closer(&self) -> Option<&'static str> {
        let (outer, list) = match self.frames.as_slice() {
            [.., outer, list] => (Some(outer.node), list),
            [list] => (None, list),
            [] => return None,
        };
        let closer = trailing_comma_closer(self.language, list.node.kind())?;
        let refused = outer.is_some_and(|outer| match (list.node.kind(), outer.kind()) {
            ("arguments", "call_expression") => outer
                .child_by_field_name("function")
                .is_some_and(|function| function.kind() == "import"),
            ("formal_parameters", _) => {
                let mut cursor = outer.walk();
                outer
                    .children(&mut cursor)
                    .any(|child| !child.is_named() && child.kind() == "set")
            }
            _ => false,
        });
        let seen = list.observed || list.attributes_pending || list.last_child_observed;
        (!seen && !refused).then_some(closer)
    }

    /// Rust: whether an attribute or a macro sees the tokens of `node`, so that every comma
    /// inside it is kept. That is anything inside a macro invocation, a `macro_rules!`
    /// definition or an attribute, the target of an outer attribute and the item of an inner
    /// one, unless the attribute is a bare `cfg`.
    ///
    /// An attribute macro or derive receives its target's tokens, commas included, and
    /// `cfg_attr` may expand to one, so its target is seen without evaluating its condition.
    /// An outer attribute binds to the next node among its siblings, past comments, and that
    /// node and everything in it are seen; this records a run of attributes that waits for its
    /// target in the parent's frame.
    fn observed(&mut self, node: Node<'a>) -> bool {
        if self.language != Language::Rust {
            return false;
        }
        let source = self.source;
        let Some(parent) = self.frames.last_mut() else {
            return observed_by_inner_attribute(node, source);
        };
        let kind = node.kind();
        match kind {
            "attribute_item" => {
                if attribute_observes(node, source) {
                    // A match arm or field initializer holds its own attributes.
                    if matches!(
                        parent.node.kind(),
                        "match_arm" | "field_initializer" | "shorthand_field_initializer"
                    ) {
                        parent.observed = true;
                    } else {
                        parent.attributes_pending = true;
                    }
                }
                true
            }
            "inner_attribute_item" => true,
            _ => {
                // Any target takes the waiting run, a macro too, which sees its own tokens.
                let child = node.is_named() && !node.is_extra();
                let target = child && std::mem::take(&mut parent.attributes_pending);
                let macro_tokens = is_macro_tokens(kind);
                let observed = parent.observed
                    || target
                    || macro_tokens
                    || observed_by_inner_attribute(node, source);
                if child {
                    // A macro sees its own tokens, never the separator after them.
                    parent.last_child_observed = target || (observed && !macro_tokens);
                }
                observed
            }
        }
    }

    /// Leaves `comma`, an optional trailing comma, out of the canonical form, its field, kind,
    /// text and the gap before it, as if it were not there. Its token stays for display, with
    /// the gap before it recorded aside.
    fn omit(&mut self, comma: Node<'a>) {
        let aside_start = self.aside.len();
        if let Some(previous) = self.previous {
            let gap = self.text(previous.end..comma.start_byte());
            self.gap(gap, previous, self.leaf_of(comma, Class::Token))
                .push(&mut self.aside);
        }
        self.omitted.push(self.tokens.len());
        self.gaps.push(aside_start..self.aside.len());
        self.tokens.push(comma.byte_range());
        self.skipped = Some(comma);
    }

    /// What the canonical form keeps of `gap`, the bytes between the leaves `previous` and
    /// `next`.
    fn gap<'g>(&self, gap: &'g str, previous: Leaf<'a>, next: Leaf<'a>) -> Gap<'g> {
        let exact = previous.class == Class::Unclassified
            || next.class == Class::Unclassified
            || !gap
                .chars()
                .all(|character| self.language.is_trivia(character))
            || self.exact_gap()
            || (next.class == Class::Comment && self.is_directive(next.text));
        if exact {
            return Gap::Exact(gap);
        }
        let breaks = self.breaks(gap);
        if previous.class == Class::Comment || next.class == Class::Comment {
            // Next to a comment, a line break and a blank line are kept.
            return Gap::BesideComment(breaks.min(2));
        }
        let line = if self.wrap_site(previous, next.text) {
            2
        } else {
            u8::from(breaks > 0)
        };
        // Whether the two touch is kept unless the language shows it cannot matter.
        let touch = if self.separable(previous, next) {
            2
        } else {
            u8::from(gap.is_empty())
        };
        Gap::Between { line, touch }
    }

    /// Whether touching or separating the leaves `before` and `after` provably changes nothing,
    /// so the gap between them may become empty or not. Only two classes qualify; a gap next to
    /// any other punctuation keeps whether it is empty, because the real lexers merge or reject
    /// sequences the grammars split (Go `<-`, JavaScript `<!--`, Rust `0x1.0` and `foo#bar`).
    ///
    /// - **A bracket `( ) [ ] { }` on either side**, when the tokens are unchanged: a bracket is a
    ///   token of one character in every supported language, no longer token contains one
    ///   outside a literal (which is opaque), so whitespace next to it can neither join it to a
    ///   neighbour nor split a neighbour.
    ///   - Rust (Reference, "Tokens", "Delimiters"): brackets are delimiters, which a macro
    ///     receives as a `Group` without spacing. Punctuation before a bracket still keeps its
    ///     touching, since its own `Spacing` reaches the macro, unless the bracket closes a list
    ///     that takes an optional trailing comma: no attribute or macro sees that list or its
    ///     last element.
    ///   - Python (Language Reference, "Delimiters"): brackets are delimiters; inside an f-string
    ///     they belong to the opaque literal.
    ///   - JavaScript and TypeScript (ECMA-262, "Punctuators"): brackets are punctuators of one
    ///     character; a template's `${` and `}` belong to the opaque template literal, and
    ///     `<!--` and `-->` contain no bracket, so a gap next to a bracket cannot create or break
    ///     one.
    ///   - Go (specification, "Operators and punctuation"): brackets are single-character
    ///     tokens; whether a line ends after `)`, `]` or `}` is the line-break rule's concern.
    ///   - TOML 1.0.0: whitespace inside arrays and inline tables and around a table header's key
    ///     "is ignored"; the `[[` and `]]` of array tables are tokens of their own, not brackets
    ///     here, so their gaps keep touching.
    /// - **JSON, every gap** (RFC 8259, section 2): insignificant whitespace is allowed before or
    ///   after any structural character, every gap is next to one, and JSON has no comments or
    ///   operators that touching could form.
    fn separable(&self, previous: Leaf<'a>, next: Leaf<'a>) -> bool {
        if self.language == Language::Json {
            return true;
        }
        if self.language == Language::Rust
            && is_rust_punctuation(previous.text)
            && self.comma_list_closer() != Some(next.text)
        {
            // Punctuation's spacing to whatever follows reaches procedural macros. The closing
            // delimiter of a list that takes an optional trailing comma is the exception: no
            // attribute or macro sees that list or its last element, and the comma may come or go
            // before it.
            return false;
        }
        let bracket = |leaf: Leaf<'_>| {
            leaf.class == Class::Token && matches!(leaf.text, "(" | ")" | "[" | "]" | "{" | "}")
        };
        bracket(previous) || bracket(next) || self.chain_link(previous, next.text)
    }

    /// The one token pair besides brackets: a member access `.` (and `?.` in JavaScript and
    /// TypeScript) right after an identifier, which is where rustfmt and prettier break a
    /// chain. An identifier is a maximal token, so a following `.` cannot join it:
    ///
    /// - Rust (Reference, "Identifiers" and "Reserved prefixes"): an identifier ends at the
    ///   first character that cannot continue it, the only characters that make a touching
    ///   identifier lex differently are `#`, `"` and `'`, never `.`, and `proc_macro::Ident`
    ///   carries no spacing to a macro. `self`, `Self`, `super` and `crate` count as
    ///   identifiers here; a literal does not, since `0x1.0` lexes differently from `0x1 .0`.
    /// - JavaScript and TypeScript (ECMA-262, "Punctuators", "Names and Keywords"): after an
    ///   `IdentifierName`, `.` is always the punctuator `.`, and `?.` is the
    ///   `OptionalChainingPunctuator` whenever it is not followed by a digit, which the
    ///   unchanged tokens show; only a numeric literal followed by `.` lexes differently, and it
    ///   is excluded. `this` and `super` count as identifiers here.
    ///
    /// Python and Go do not get it: black wraps inside brackets, and gofmt keeps the dot at the
    /// end of the line.
    fn chain_link(&self, previous: Leaf<'a>, after: &str) -> bool {
        if previous.class != Class::Token {
            return false;
        }
        match self.language {
            Language::Rust => {
                after == "."
                    && (matches!(
                        previous.kind,
                        "identifier"
                            | "field_identifier"
                            | "type_identifier"
                            | "shorthand_field_identifier"
                    ) || matches!(previous.text, "self" | "Self" | "super" | "crate"))
            }
            Language::JavaScript | Language::TypeScript | Language::Tsx => {
                matches!(after, "." | "?.")
                    && (matches!(
                        previous.kind,
                        "identifier"
                            | "property_identifier"
                            | "shorthand_property_identifier"
                            | "type_identifier"
                    ) || matches!(previous.text, "this" | "super"))
            }
            Language::Python
            | Language::Go
            | Language::Json
            | Language::Toml
            | Language::Markdown => false,
        }
    }

    /// Go comments that are directives, whose place is part of their meaning (`//line` and
    /// `/*line` must start a line; `//go:`, `//export`, `//extern` and `// +build` are found by
    /// their position): the gap before one is exact. A cgo preamble sits right before
    /// `import "C"`, and comment gaps already keep whether a blank line separates them.
    fn is_directive(&self, comment: &str) -> bool {
        const DIRECTIVES: [&str; 6] = [
            "//line ",
            "/*line ",
            "//go:",
            "//export ",
            "//extern ",
            "// +build",
        ];
        self.language == Language::Go && DIRECTIVES.iter().any(|prefix| comment.starts_with(prefix))
    }

    /// The end of the source: trailing whitespace is trivia, anything else is exact, and so is
    /// everything after an unclassified item, even nothing.
    /// A semicolon still owed there stays supplied: automatic semicolon insertion ends the input
    /// with one.
    fn end(&mut self) {
        let start = self.previous.map_or(0, |previous| previous.end);
        let rest = self.text(start..self.source.len());
        let unclassified = self
            .previous
            .is_some_and(|previous| previous.class == Class::Unclassified);
        if self.previous.is_none()
            || unclassified
            || !rest
                .chars()
                .all(|character| self.language.is_trivia(character))
        {
            push_field(&mut self.canonical, b'e', rest.as_bytes());
        }
    }

    /// How many line breaks `gap` holds, a CRLF counting once, up to 255.
    fn breaks(&self, gap: &str) -> u8 {
        self.language.breaks(gap)
    }

    /// Gaps a language keeps byte for byte although they hold only whitespace: JSX text
    /// between elements, and inside a JSX element name.
    fn exact_gap(&self) -> bool {
        if !matches!(self.language, Language::JavaScript | Language::Tsx) {
            return false;
        }
        self.split_frame().is_some_and(|(frame, _)| {
            frame.jsx_name || matches!(frame.node.kind(), "jsx_element" | "jsx_fragment")
        })
    }

    /// The node whose children the current gap separates, with the kind of the child before it.
    fn split_frame(&self) -> Option<(Frame<'a>, &'a str)> {
        let (depth, child) = self.split?;
        self.frames.get(depth).map(|&frame| (frame, child))
    }

    /// Whether a line break may come or go in the gap between `previous` and the next leaf, with
    /// text `after`; each rule is justified in PLAN.md, "Per language".
    fn wrap_site(&self, previous: Leaf<'a>, after: &str) -> bool {
        let parent = self
            .frames
            .last()
            .map(|frame| frame.node.kind())
            .unwrap_or_default();
        let split = self.split_frame();
        match self.language {
            // Free-form: whitespace only separates tokens.
            Language::Rust | Language::Json => true,
            // Implicit line joining inside brackets.
            Language::Python => self.bracket_depth > 0,
            // Semicolons are inserted only after these tokens when a line ends, and one before
            // a list's closing brace changes nothing.
            Language::Go => {
                !go_inserts_semicolon_after(previous) || go_closes_a_list(parent, after)
            }
            Language::JavaScript | Language::TypeScript | Language::Tsx => {
                ecmascript_wrap_site(previous, parent, after, split)
            }
            // Arrays span lines between their own elements, commas and brackets.
            Language::Toml => split.is_some_and(|(frame, _)| frame.node.kind() == "array"),
            Language::Markdown => false,
        }
    }

    /// Records the indentation of a Python leaf that starts a logical line.
    ///
    /// A line starts a logical line unless it is inside brackets or follows an explicit line
    /// continuation, which is a leaf of its own whose gaps are exact.
    fn python_indentation(&mut self, range: &Range<usize>) {
        let first_leaf = self.previous.is_none();
        let gap_start = self.previous.map_or(0, |previous| previous.end);
        let gap = self.text(gap_start..range.start);
        let starts_line = first_leaf || gap.contains(['\n', '\r']);
        if starts_line && self.bracket_depth == 0 {
            let line_start = self
                .text(0..range.start)
                .rfind(['\n', '\r'])
                .map_or(0, |newline| newline + 1);
            let indentation = self.text(line_start..range.start).as_bytes().to_vec();
            push_field(&mut self.canonical, b'i', &indentation);
        }
        match self.text(range.clone()) {
            "(" | "[" | "{" => self.bracket_depth += 1,
            ")" | "]" | "}" => self.bracket_depth = self.bracket_depth.saturating_sub(1),
            _ => {}
        }
    }
}

/// The comments of `tree` that compare as prose in [`prose_canonical`], by node: the first of
/// each group that [`prose_group`] reads as prose with the group's canonical form, and the others
/// as its members.
fn prose_groups(language: Language, tree: &Tree, source: &str) -> HashMap<usize, Grouped> {
    let mut groups = HashMap::new();
    each_comment_group(language, tree, source, |group| {
        if let Some(first) = group.first()
            && let Some(canonical) = prose_group(language, source, group)
        {
            groups.insert(first.id(), Grouped::Head(canonical));
            groups.extend(
                group
                    .iter()
                    .skip(1)
                    .map(|member| (member.id(), Grouped::Member)),
            );
        }
    });
    groups
}

/// Calls `visit` with each group of the comments of `tree`, in order: a group is every comment
/// on the line after the one before.
fn each_comment_group(
    language: Language,
    tree: &Tree,
    source: &str,
    mut visit: impl FnMut(&[Node<'_>]),
) {
    let mut comments = Vec::new();
    let mut cursor = tree.walk();
    'walk: loop {
        let node = cursor.node();
        if language.class(node) == Class::Comment {
            comments.push(node);
        } else if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }
    let text = |node: Node<'_>| source.get(node.byte_range()).unwrap_or("");
    let next_line = |before: Node<'_>, after: Node<'_>| {
        // A Rust doc comment holds the line break that ends it.
        let end = before.start_byte() + text(before).trim_end_matches(['\n', '\r']).len();
        let gap = source.get(end..after.start_byte()).unwrap_or("");
        gap.chars().all(|character| language.is_trivia(character)) && language.breaks(gap) == 1
    };
    let mut rest = comments.as_slice();
    while let Some(first) = rest.first() {
        let mut length = 1;
        let mut last = *first;
        while let Some(&next) = rest.get(length).filter(|&&next| next_line(last, next)) {
            last = next;
            length += 1;
        }
        let (group, after) = rest.split_at(length);
        visit(group);
        rest = after;
    }
}

/// The canonical form of comment `group` when [`prose_lines`] reads it as prose.
/// It records the marker or opener, each paragraph's lines joined by a space, and a line break
/// for each blank line, so only a line break that takes a space's place within a paragraph
/// changes nothing.
///
/// Go takes a paragraph of one line for a heading, so whether a paragraph is one line is kept.
fn prose_group(language: Language, source: &str, group: &[Node<'_>]) -> Option<Vec<u8>> {
    let Prose { marker, lines, .. } = prose_lines(language, source, group)?;
    let lines: Vec<&str> = lines
        .iter()
        .map(|line| source.get(line.clone()).unwrap_or_default())
        .collect();
    // A blank line keeps its bytes, a block comment's margin with them; only a paragraph's
    // breaks may move.
    let blanks: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| is_blank(line))
        .collect();
    let paragraphs: Vec<String> = lines
        .split(|line| is_blank(line))
        .map(|paragraph| {
            let words = paragraph.join(" ");
            if language == Language::Go && paragraph.len() == 1 {
                format!("\u{1}{words}")
            } else {
                words
            }
        })
        .collect();
    let mut canonical = Vec::new();
    push_field(&mut canonical, b'm', marker.as_bytes());
    push_field(&mut canonical, b'r', paragraphs.join("\n").as_bytes());
    push_field(&mut canonical, b'b', blanks.join("\n").as_bytes());
    Some(canonical)
}

/// Whether a line a group of comments says is blank: spaces, tabs and a block comment's stars.
fn is_blank(line: &str) -> bool {
    line.chars()
        .all(|character| matches!(character, ' ' | '\t' | '*'))
}

/// A group of comments that reads as prose: its line comments' marker, or its block comment's
/// opener with the margin its lines after the first share, and what each of its lines says, as
/// bytes of the file, a blank line's margin included.
struct Prose {
    marker: String,
    lines: Vec<Range<usize>>,
}

/// What comment `group` says when it reads as prose: line comments with one marker, or one block
/// comment, alone on their lines, whose every line is blank or reads as prose, with no `<`, which
/// may open raw HTML that keeps its line breaks.
///
/// Some places keep more:
/// - Python reads an encoding declaration in a comment on the first two lines, so a group
///   there reads as no prose.
/// - A Go comment right before `import "C"` is C code, cgo's preamble, so it is no prose.
fn prose_lines(language: Language, source: &str, group: &[Node<'_>]) -> Option<Prose> {
    let text = |node: &Node<'_>| source.get(node.byte_range()).unwrap_or("");
    let alone = |range: Range<usize>| {
        source
            .get(range)
            .is_some_and(|text| text.chars().all(|character| language.is_trivia(character)))
    };
    let line_start = |node: &Node<'_>| {
        source
            .get(..node.start_byte())
            .and_then(|before| before.rfind('\n'))
            .map_or(0, |newline| newline + 1)
    };
    if !group
        .iter()
        .all(|node| alone(line_start(node)..node.start_byte()))
    {
        return None;
    }
    if language == Language::Python && group.iter().any(|node| node.start_position().row < 2) {
        return None;
    }
    if language == Language::Go && in_or_before_import(group.last()?) {
        return None;
    }
    if group.iter().any(|node| text(node).contains('<')) {
        return None;
    }
    // Bytes of a comment's text as bytes of the file.
    let in_file = |node: &Node<'_>, line: Range<usize>| {
        node.start_byte() + line.start..node.start_byte() + line.end
    };
    match group {
        [only] if text(only).starts_with("/*") => {
            let line_end = source
                .get(only.end_byte()..)?
                .find('\n')
                .map_or(source.len(), |newline| only.end_byte() + newline);
            if !alone(only.end_byte()..line_end) {
                return None;
            }
            let (opener, lines) = prose_block(language, text(only))?;
            Some(Prose {
                marker: opener,
                lines: lines.into_iter().map(|line| in_file(only, line)).collect(),
            })
        }
        _ => {
            let lines: Vec<(&str, Range<usize>)> = group
                .iter()
                .map(|node| {
                    let (marker, line) = prose_line(language, text(node))?;
                    Some((marker, in_file(node, line)))
                })
                .collect::<Option<_>>()?;
            let marker = lines.first()?.0;
            if lines.iter().any(|&(other, _)| other != marker) {
                return None;
            }
            Some(Prose {
                marker: marker.to_owned(),
                lines: lines.into_iter().map(|(_, line)| line).collect(),
            })
        }
    }
}

/// Words that open a comment a tool reads as an instruction rather than prose, where only its
/// first word says so: `# noqa`, `// NOLINT`, `// istanbul ignore next`, `# endregion`. A
/// directive that opens with any other kind of word, such as `eslint-disable-next-line` or
/// `type:`, reads as no prose anyway.
const DIRECTIVE_WORDS: [&str; 7] = [
    "noqa",
    "nosec",
    "nolint",
    "istanbul",
    "lgtm",
    "region",
    "endregion",
];

/// The marker of line comment `text` and the bytes of `text` it says, when it reads as prose: a
/// blank line, or a space after the marker and a line that [`reads_as_prose`].
fn prose_line(language: Language, text: &str) -> Option<(&'static str, Range<usize>)> {
    let markers: &[&'static str] = match language {
        Language::Rust | Language::JavaScript | Language::TypeScript | Language::Tsx => {
            &["///", "//!", "//"]
        }
        Language::Go => &["//"],
        Language::Python | Language::Toml => &["#"],
        Language::Json | Language::Markdown => &[],
    };
    let marker = *markers.iter().find(|marker| text.starts_with(**marker))?;
    let rest = text.get(marker.len()..)?;
    // Only a CRLF terminator's `\r` goes.
    let rest = match rest.strip_suffix('\n') {
        Some(line) => line.strip_suffix('\r').unwrap_or(line),
        None => rest,
    };
    let end = marker.len() + rest.len();
    if rest.is_empty() {
        return Some((marker, end..end));
    }
    // No space after the marker: a directive such as `//go:generate` or `//nolint`.
    let content = rest.strip_prefix(' ')?;
    reads_as_prose(content).then_some((marker, end - content.len()..end))
}

/// Whether Go comment `comment` stands in an import declaration or right before one, where cgo
/// reads a comment before `import "C"`, or before its spec, as C code.
fn in_or_before_import(comment: &Node<'_>) -> bool {
    let import = |node: Option<Node<'_>>| {
        node.is_some_and(|node| matches!(node.kind(), "import_declaration" | "import_spec_list"))
    };
    import(comment.parent()) || import(comment.next_named_sibling())
}

/// The opener of block comment `text` with the prefix each of its lines after the first opens
/// with, and the bytes of `text` each of its lines says, when every line reads as prose or is
/// blank: its opener, one space after it and its closer aside, and the prefix, its indentation
/// and in Rust, JavaScript and TypeScript one `*`, which every such line but a blank one shares
/// byte for byte, as tools strip a margin only where it is the same.
/// Only a CRLF terminator's `\r` goes; any other byte stays.
/// Go reads a `*` as the line's own, such as a list item's.
fn prose_block(language: Language, text: &str) -> Option<(String, Vec<Range<usize>>)> {
    let starred = match language {
        Language::Rust | Language::JavaScript | Language::TypeScript | Language::Tsx => true,
        Language::Go => false,
        Language::Python | Language::Json | Language::Toml | Language::Markdown => return None,
    };
    let inner = text.strip_suffix("*/")?;
    let (opener, inner) = ["/**", "/*!", "/*"]
        .iter()
        .find_map(|opener| Some((*opener, inner.strip_prefix(opener)?)))?;
    let line = |range: &Range<usize>| text.get(range.clone()).unwrap_or_default();
    let mut start = opener.len();
    let mut lines: Vec<Range<usize>> = inner
        .split('\n')
        .map(|line| {
            let range = start..start + line.len();
            start = range.end + 1;
            range
        })
        .collect();
    let ended = lines.len().saturating_sub(1);
    for range in lines.iter_mut().take(ended) {
        if line(range).ends_with('\r') {
            range.end -= 1;
        }
    }
    let (first, rest) = lines.split_first_mut()?;
    // A directive such as Go's `/*line` touches the opener.
    if first.start < first.end {
        if !line(first).starts_with(' ') {
            return None;
        }
        first.start += 1;
    }
    // Indentation, one `*` where tools strip it, and the spaces after it.
    let margin = |line: &str| {
        let indented = line.trim_start_matches([' ', '\t']);
        let unstarred = indented
            .strip_prefix('*')
            .filter(|_| starred)
            .unwrap_or(indented);
        line.len() - unstarred.trim_start_matches([' ', '\t']).len()
    };
    let blank = |line: &str| margin(line) == line.len();
    let prefix = rest
        .iter()
        .map(line)
        .find(|line| !blank(line))
        .and_then(|line| line.get(..margin(line)))
        .unwrap_or_default();
    // A line with a wider margin opens with what is left of it, which reads as no prose.
    for range in rest.iter_mut() {
        if blank(line(range)) {
            continue;
        }
        if !line(range).starts_with(prefix) {
            return None;
        }
        range.start += prefix.len();
    }
    lines
        .iter()
        .map(line)
        .all(|line| blank(line) || reads_as_prose(line))
        .then(|| (format!("{opener}{prefix}"), lines))
}

/// Whether a comment's line `content` reads as prose whose line breaks a rewrap may move: it
/// opens with a plain word, letters with apostrophes and a closing `.`, `,`, `;`, `!` or `?`,
/// whose letters up to the first other character name no directive, so it starts nothing whose
/// shape matters, as a list item, a heading, code or a tool's instruction does; and it ends in
/// no hard line break, a backslash or two spaces.
fn reads_as_prose(content: &str) -> bool {
    let Some(first) = content.split_whitespace().next() else {
        return false;
    };
    let word = first.trim_end_matches(['.', ',', ';', '!', '?']);
    !content.starts_with(char::is_whitespace)
        && !content.ends_with('\\')
        && !content.ends_with("  ")
        && word.starts_with(char::is_alphabetic)
        && word
            .chars()
            .all(|character| character.is_alphabetic() || character == '\'')
        && !DIRECTIVE_WORDS.iter().any(|directive| {
            word.split(|character: char| !character.is_alphabetic())
                .next()
                .is_some_and(|letters| letters.eq_ignore_ascii_case(directive))
        })
}

/// A word of a paragraph of prose: its bytes in the file, and whether the gap before it is a
/// soft separator, a space or a line break that the proof's soft-break rule takes for one, which
/// a rewrap may put another for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Word {
    pub bytes: Range<usize>,
    pub soft: bool,
}

/// A paragraph of prose whose line breaks a rewrap may move: a Markdown paragraph that stands
/// alone, or one of a group of line comments that reads as prose, its text read as Markdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Paragraph {
    /// What stands at each of its line breaks: the line ending, of one kind on every line, the
    /// last one's included, and the margin before the next line's words, the same on every
    /// line, a comment's indentation, marker and the space after it.
    pub separator: String,
    /// Its words, in order: its prose's words and punctuation, each inline construct, such as a
    /// link or a code span, one word.
    pub words: Vec<Word>,
}

/// The paragraphs of the groups of line comments of `tree` that read as prose, each group's
/// text read as Markdown.
///
/// Comments whose lines something reads have none: doc comments in a Rust macro's tokens, which
/// the macro reads line by line, and Go's comments, whose directives, such as `// Code
/// generated … DO NOT EDIT.`, read as prose to a person and as lines to a tool.
/// Block comments have none either.
fn comment_paragraphs(language: Language, tree: &Tree, source: &str) -> Vec<Paragraph> {
    if language == Language::Go {
        return Vec::new();
    }
    let mut paragraphs = Vec::new();
    each_comment_group(language, tree, source, |group| {
        let block = group
            .first()
            .and_then(|first| source.get(first.byte_range()))
            .is_some_and(|text| text.starts_with("/*"));
        if block || (language == Language::Rust && group.iter().any(in_macro)) {
            return;
        }
        if let Some(prose) = prose_lines(language, source, group) {
            paragraphs.extend(read_as_markdown(source, &prose.lines));
        }
    });
    paragraphs
}

/// Whether Rust comment `comment` stands in the tokens of a macro, invoked or defined.
fn in_macro(comment: &Node<'_>) -> bool {
    std::iter::successors(comment.parent(), Node::parent).any(|node| is_macro_tokens(node.kind()))
}

/// The paragraphs of the comment lines that say `lines` of `source`, their text read as a
/// Markdown document.
fn read_as_markdown(source: &str, lines: &[Range<usize>]) -> Vec<Paragraph> {
    // Each line's text, without the carriage return of a CRLF ending a comment node may hold,
    // and where it starts in the document.
    let lines: Vec<Range<usize>> = lines
        .iter()
        .map(|line| {
            let text = source.get(line.clone()).unwrap_or_default();
            line.start..line.start + text.trim_end_matches('\r').len()
        })
        .collect();
    let mut document = String::new();
    let mut starts = Vec::with_capacity(lines.len());
    for line in &lines {
        starts.push(document.len());
        document.push_str(source.get(line.clone()).unwrap_or_default());
        document.push('\n');
    }
    let Some(paragraphs) = tree(Language::Markdown, &document)
        .and_then(|tree| crate::markdown::paragraphs(&document, &tree))
    else {
        return Vec::new();
    };
    let line_of = |at: usize| {
        starts
            .partition_point(|&start| start <= at)
            .saturating_sub(1)
    };
    let in_source = |at: usize| {
        let line = line_of(at);
        let (start, line) = (starts.get(line).copied(), lines.get(line));
        start
            .zip(line)
            .map_or(at, |(start, line)| line.start + at - start)
    };
    paragraphs
        .into_iter()
        .filter_map(|words| {
            let (first, last) = (words.first()?, words.last()?);
            let held = lines.get(line_of(first.bytes.start)..=line_of(last.bytes.end - 1))?;
            let words = words
                .iter()
                .map(|word| Word {
                    bytes: in_source(word.bytes.start)..in_source(word.bytes.end - 1) + 1,
                    soft: word.soft,
                })
                .collect();
            paragraph(source, words, held)
        })
        .collect()
}

/// The lines of `source` that `words` stand on, each from its start up to its line ending.
fn physical_lines(source: &str, words: &[Word]) -> Vec<Range<usize>> {
    let (Some(first), Some(last)) = (words.first(), words.last()) else {
        return Vec::new();
    };
    let mut at = source
        .get(..first.bytes.start)
        .and_then(|before| before.rfind('\n'))
        .map_or(0, |newline| newline + 1);
    let mut lines = Vec::new();
    while at < last.bytes.end {
        let end = source
            .get(at..)
            .and_then(|rest| rest.find('\n'))
            .map_or(source.len(), |newline| at + newline);
        let text = source.get(at..end).unwrap_or_default();
        lines.push(at..at + text.trim_end_matches('\r').len());
        at = end + 1;
    }
    lines
}

/// The paragraph of `words` on the lines that say `lines` of `source`, where every line ends in a
/// line ending of one kind, the last one included, and has the same margin before what it says.
fn paragraph(source: &str, words: Vec<Word>, lines: &[Range<usize>]) -> Option<Paragraph> {
    let separators: Vec<String> = lines
        .iter()
        .map(|line| {
            let start = source
                .get(..line.start)?
                .rfind('\n')
                .map_or(0, |newline| newline + 1);
            let (ending, margin) = (source.get(line.end..)?, source.get(start..line.start)?);
            let ending = ending.get(..=ending.find('\n')?)?;
            matches!(ending, "\n" | "\r\n").then(|| [ending, margin].concat())
        })
        .collect::<Option<_>>()?;
    let separator = separators.first()?.clone();
    separators
        .iter()
        .all(|other| *other == separator)
        .then_some(Paragraph { separator, words })
}

/// Whether a Rust token is punctuation that a procedural macro sees with its spacing: any
/// non-delimiter punctuator, the `'` of lifetimes and labels, and the `$` of metavariables.
fn is_rust_punctuation(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|character| "!#$%&*+,-./:;<=>?@^|~'".contains(character))
}

/// The closing delimiter of `list` when it is a production whose optional trailing comma the
/// canonical form leaves out (PLAN.md, "Commas and other punctuation"): each language's
/// specification makes a comma after the last element there mean nothing, and its formatter
/// adds or removes one when it breaks or joins the list.
fn trailing_comma_closer(language: Language, list: &str) -> Option<&'static str> {
    match (language, list) {
        (Language::Rust, "parameters" | "arguments")
        | (
            Language::JavaScript | Language::TypeScript | Language::Tsx,
            "arguments" | "formal_parameters",
        )
        | (Language::Python, "argument_list") => Some(")"),
        (Language::Rust, "array_expression")
        | (Language::JavaScript | Language::TypeScript | Language::Tsx, "array")
        | (Language::Python, "list") => Some("]"),
        (Language::Rust, "field_initializer_list")
        | (Language::JavaScript | Language::TypeScript | Language::Tsx, "object")
        | (Language::Python, "dictionary") => Some("}"),
        _ => None,
    }
}

/// Whether `comma` ends `list` after a real last element, one a trailing comma may follow, and
/// right before the list's closing delimiter.
///
/// Python's `f(x for x in xs,)` needs no test here: the grammar makes the unparenthesized
/// generator the call's arguments, so its comma is the generator's, never an argument list's.
fn ends_list(language: Language, list: Node<'_>, comma: Node<'_>) -> bool {
    let count = list.child_count();
    let child = |back: u32| count.checked_sub(back).and_then(|index| list.child(index));
    let (Some(closer), Some(before_closer), Some(element)) = (child(1), child(2), child(3)) else {
        return false;
    };
    if closer.is_named() || before_closer != comma || !element.is_named() || element.is_extra() {
        return false;
    }
    match (language, list.kind(), element.kind()) {
        // An attribute is no element, and `S { ..s, }` is invalid.
        (Language::Rust, _, "attribute_item")
        | (Language::Rust, "field_initializer_list", "base_field_initializer") => false,
        // `function f(...xs,) {}` is invalid.
        (Language::JavaScript | Language::TypeScript | Language::Tsx, "formal_parameters", _) => {
            element
                .child_by_field_name("pattern")
                .is_none_or(|pattern| pattern.kind() != "rest_pattern")
        }
        _ => true,
    }
}

/// Whether the attribute of `item`, an outer or inner attribute item, can see the tokens of
/// what it applies to. Every attribute can but a bare `cfg`, which only keeps or removes its
/// target; doc comments are comments, not attribute items.
fn attribute_observes(item: Node<'_>, source: &str) -> bool {
    let mut cursor = item.walk();
    let Some(attribute) = item
        .children(&mut cursor)
        .find(|child| child.kind() == "attribute")
    else {
        return true;
    };
    let bare_cfg = attribute.named_child(0).is_some_and(|path| {
        path.kind() == "identifier" && source.get(path.byte_range()) == Some("cfg")
    }) && attribute
        .child_by_field_name("arguments")
        .is_some_and(|arguments| arguments.kind() == "token_tree")
        && attribute.child_by_field_name("value").is_none();
    !bare_cfg
}

/// Whether an inner attribute that can see its item applies to `node`: one among its children,
/// as at the top of a file, or among its body's, as in a function's block or a module's
/// declaration list.
fn observed_by_inner_attribute(node: Node<'_>, source: &str) -> bool {
    let observes = |container: Node<'_>| {
        let mut cursor = container.walk();
        container.children(&mut cursor).any(|child| {
            child.kind() == "inner_attribute_item" && attribute_observes(child, source)
        })
    };
    node.child_count() > 0
        && (observes(node) || node.child_by_field_name("body").is_some_and(observes))
}

/// The Go specification, "Semicolons": a line's final token gets a semicolon after it when it
/// is an identifier, a basic literal, `break`, `continue`, `fallthrough`, `return`, `++`, `--`,
/// `)`, `]` or `}`. Identifiers are lexical: `nil`, `true`, `false` and `iota` are identifiers
/// whatever node kind the grammar gives them.
fn go_inserts_semicolon_after(previous: Leaf<'_>) -> bool {
    const KEYWORDS: [&str; 25] = [
        "break",
        "case",
        "chan",
        "const",
        "continue",
        "default",
        "defer",
        "else",
        "fallthrough",
        "for",
        "func",
        "go",
        "goto",
        "if",
        "import",
        "interface",
        "map",
        "package",
        "range",
        "return",
        "select",
        "struct",
        "switch",
        "type",
        "var",
    ];
    if GO.literals.contains(&previous.kind) {
        return true;
    }
    let text = previous.text;
    let identifier = text
        .starts_with(|character: char| character.is_alphabetic() || character == '_')
        && text
            .chars()
            .all(|character| character.is_alphanumeric() || character == '_');
    if identifier {
        return !KEYWORDS.contains(&text)
            || matches!(text, "break" | "continue" | "fallthrough" | "return");
    }
    matches!(text, "++" | "--" | ")" | "]" | "}")
}

/// The Go specification, "Semicolons": "a semicolon may be omitted before a closing `}`" of a
/// statement or declaration list, so one inserted before it changes nothing. A composite
/// literal's `}` closes elements separated by commas instead, and is not one of these.
fn go_closes_a_list(parent: &str, text: &str) -> bool {
    const LISTS: [&str; 6] = [
        "block",
        "field_declaration_list",
        "interface_type",
        "expression_switch_statement",
        "type_switch_statement",
        "select_statement",
    ];
    text == "}" && LISTS.contains(&parent)
}

/// The JavaScript and TypeScript wrap sites of PLAN.md, "Per language".
fn ecmascript_wrap_site(
    previous: Leaf<'_>,
    parent: &str,
    after: &str,
    split: Option<(Frame<'_>, &str)>,
) -> bool {
    const OPENERS: [&str; 5] = ["(", "[", "{", ",", ";"];
    const CLOSERS: [&str; 3] = [")", "]", "}"];
    const OPERATORS: [&str; 39] = [
        "=", "+=", "-=", "*=", "/=", "%=", "**=", "<<=", ">>=", ">>>=", "&=", "|=", "^=", "&&=",
        "||=", "??=", "+", "-", "*", "/", "%", "**", "==", "!=", "===", "!==", "<=", ">=", "<<",
        ">>", ">>>", "&", "|", "^", "&&", "||", "??", "=>", "...",
    ];
    const OPERANDS: [&str; 7] = [
        "identifier",
        "property_identifier",
        "private_property_identifier",
        "shorthand_property_identifier",
        "type_identifier",
        "this",
        "super",
    ];
    let before = previous.text;
    // The spread operator `...` is followed by its operand; a break after it is harmless.
    if OPENERS.contains(&before) || CLOSERS.contains(&after) || OPERATORS.contains(&before) {
        return true;
    }
    if matches!(after, "." | "?.")
        && (OPERANDS.contains(&previous.kind) || matches!(before, ")" | "]"))
    {
        return true;
    }
    if matches!(after, "?" | ":") && matches!(parent, "ternary_expression" | "conditional_type") {
        return true;
    }
    if matches!(after, "|" | "&") && matches!(parent, "union_type" | "intersection_type") {
        return true;
    }
    // Between the name, attributes and closing `>` or `/>` of a JSX tag, never after `<`.
    split.is_some_and(|(frame, child)| {
        matches!(
            frame.node.kind(),
            "jsx_opening_element" | "jsx_self_closing_element"
        ) && !matches!(child, "<" | "</")
    })
}

/// What lies between the quotes of `text`, a string literal's, when that is its value whatever
/// the quotes: one `'` or `"` on each side, and between them printable ASCII without a quote or
/// a backslash, so it holds no escape, prefix, triple quote or line break.
fn between_plain_quotes(text: &str) -> Option<&str> {
    let quote = text
        .chars()
        .next()
        .filter(|character| matches!(character, '\'' | '"'))?;
    let value = text.strip_prefix(quote)?.strip_suffix(quote)?;
    value
        .bytes()
        .all(|byte| matches!(byte, b' '..=b'~') && !matches!(byte, b'\'' | b'"' | b'\\'))
        .then_some(value)
}

/// Whether a node of `kind` starts type syntax whose strings keep their quotes, even where the
/// grammar gives its parts the kinds of expressions: a Python annotation, which
/// `from __future__ import annotations` keeps as source text, and a TypeScript `typeof` query,
/// whose `x['k']` and `import('m')` look like a subscript and a call.
fn is_type_syntax(language: Language, kind: &str) -> bool {
    match language {
        Language::Python => kind == "type",
        Language::JavaScript | Language::TypeScript | Language::Tsx => kind == "type_query",
        Language::Rust | Language::Go | Language::Json | Language::Toml | Language::Markdown => {
            false
        }
    }
}

/// Whether a JavaScript or TypeScript string literal that is the `field` child of a node of
/// kind `parent`, inside `outer`, is an expression or a module specifier, whose meaning is its
/// string value: an argument, an element, an operand, a returned or assigned value, a default,
/// a `case` label, or the source of an import or export.
/// An `import(...)` keeps its quotes, since TypeScript writes an import type the same way.
fn ecmascript_value(parent: &str, outer: Option<Node<'_>>, field: Option<&str>) -> bool {
    match (parent, field) {
        ("arguments", _) => outer.is_some_and(|call| {
            call.child_by_field_name("function")
                .is_none_or(|function| function.kind() != "import")
        }),
        (
            "array"
            | "binary_expression"
            | "ternary_expression"
            | "return_statement"
            | "arrow_function"
            | "subscript_expression",
            _,
        )
        | (
            "pair"
            | "variable_declarator"
            | "public_field_definition"
            | "required_parameter"
            | "optional_parameter"
            | "switch_case",
            Some("value"),
        )
        | (
            "assignment_expression"
            | "augmented_assignment_expression"
            | "assignment_pattern"
            | "object_assignment_pattern",
            Some("right"),
        )
        | ("import_statement" | "export_statement", Some("source")) => true,
        _ => false,
    }
}

/// Whether a Python string literal that is a child of a node of kind `parent` is an operand of
/// an ordinary expression: an argument, an element, a key or value, a subscript, an operand, a
/// returned or assigned value, or a default. A docstring, a string of an implicit
/// concatenation and an annotation's are not.
fn python_value(parent: &str) -> bool {
    matches!(
        parent,
        "argument_list"
            | "keyword_argument"
            | "assignment"
            | "augmented_assignment"
            | "pair"
            | "list"
            | "tuple"
            | "set"
            | "subscript"
            | "comparison_operator"
            | "binary_operator"
            | "boolean_operator"
            | "conditional_expression"
            | "return_statement"
            | "expression_list"
            | "attribute"
            | "default_parameter"
            | "typed_default_parameter"
            | "assert_statement"
    )
}

/// The last child of `statement` but a semicolon written out after it.
fn last_but_semicolon(statement: Node<'_>) -> Option<Node<'_>> {
    let count = statement.child_count();
    let last = statement.child(count.checked_sub(1)?)?;
    if last.kind() == ";" {
        statement.child(count.checked_sub(2)?)
    } else {
        Some(last)
    }
}

/// Whether `token`, on a line after a statement's last token, cannot go on with that statement,
/// so automatic semicolon insertion ends the statement before it (ECMA-262, 12.10, rule 1): a
/// keyword or an identifier, never a punctuator such as `(`, `[`, `+`, `-`, `/`, `.` or `?.`,
/// nor a literal such as a template or a regular expression.
/// Of the words, those that can go on with a statement are excluded: the binary operators `in`
/// and `instanceof`, TypeScript's `as`, `satisfies`, `extends`, `implements` and `is`, the `of`
/// of a `for` head, and the `from`, `with` and `assert` of an import or export.
fn cannot_continue_a_statement(token: &str) -> bool {
    const CONTINUING: [&str; 11] = [
        "as",
        "assert",
        "extends",
        "from",
        "implements",
        "in",
        "instanceof",
        "is",
        "of",
        "satisfies",
        "with",
    ];
    let word = token.starts_with(|character: char| {
        character.is_ascii_alphabetic() || matches!(character, '_' | '$')
    }) && token
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '$'));
    word && !CONTINUING.contains(&token)
}

#[cfg(test)]
mod tests {
    use indoc::{formatdoc, indoc};

    use super::*;

    fn equivalent(language: Language, before: &str, after: &str) -> bool {
        let before = parse(language, before).unwrap().canonical;
        let after = parse(language, after).unwrap().canonical;
        before.is_some() && before == after
    }

    fn rewrap(language: Language, before: &str, after: &str) -> bool {
        let before = prose_canonical(language, before);
        before.is_some() && before == prose_canonical(language, after)
    }

    /// A comment whose lines read as prose may be rewrapped, its words in the same order, in
    /// each language with comments; the strict form still tells the two apart.
    #[test]
    fn a_rewrapped_comment_is_formatting_as_prose() {
        let cases = [
            (
                Language::Rust,
                indoc! {"
                    fn retry() {
                        // Each retry waits twice as long as the last one. The scheduler caps
                        // the wait at a minute, which the tests rely on.
                        wait();
                    }
                "},
                indoc! {"
                    fn retry() {
                        // Each retry waits twice as long as the last one.
                        // The scheduler caps the wait at a minute, which the tests rely on.
                        wait();
                    }
                "},
            ),
            (
                Language::Rust,
                indoc! {"
                    /// Returns the wait before the next retry, which doubles each
                    /// time.
                    fn wait() {}
                "},
                indoc! {"
                    /// Returns the wait before the next retry, which doubles each time.
                    fn wait() {}
                "},
            ),
            (
                Language::Python,
                indoc! {"
                    import time


                    def wait():
                        # Each retry waits twice as long as
                        # the last one.
                        return 2
                "},
                indoc! {"
                    import time


                    def wait():
                        # Each retry waits twice as long as the last one.
                        return 2
                "},
            ),
            (
                Language::TypeScript,
                indoc! {"
                    /**
                     * Waits twice as long as the last one,
                     * capped at a minute.
                     */
                    function wait() {}
                "},
                indoc! {"
                    /**
                     * Waits twice as long as the last one, capped
                     * at a minute.
                     */
                    function wait() {}
                "},
            ),
            (
                Language::Go,
                indoc! {"
                    package retry

                    // Wait doubles each time and stops at
                    // a minute.
                    func Wait() {}
                "},
                indoc! {"
                    package retry

                    // Wait doubles each time and
                    // stops at a minute.
                    func Wait() {}
                "},
            ),
        ];
        for (language, before, after) in cases {
            assert!(rewrap(language, before, after), "{language:?}: {after}");
            assert!(
                !equivalent(language, before, after),
                "{language:?}: {after}"
            );
        }
    }

    /// Changes that are no rewrap of prose: words that change, move across a blank line or into
    /// another kind of comment, lines whose shape means something, such as a directive, a list
    /// item, a trailing comment or a hard line break, and bytes the comment keeps.
    const NOT_REWRAPS: &[(Language, &str, &str)] = &[
        // Another word.
        (
            Language::Rust,
            indoc! {"
                // Waits twice as long
                // as the last.
                fn a() {}
            "},
            indoc! {"
                // Waits twice as long as
                // the first.
                fn a() {}
            "},
        ),
        // A paragraph break moved.
        (
            Language::Rust,
            indoc! {"
                // One two.
                //
                // Three four.
                fn a() {}
            "},
            indoc! {"
                // One two.
                // Three four.
                //
                fn a() {}
            "},
        ),
        // From a doc comment into an ordinary one.
        (
            Language::Rust,
            indoc! {"
                /// Waits twice
                /// as long.
                fn a() {}
            "},
            indoc! {"
                /// Waits twice
                // as long.
                fn a() {}
            "},
        ),
        // A trailing comment.
        (
            Language::Rust,
            indoc! {"
                fn a() {} // waits twice
                // as long
            "},
            indoc! {"
                fn a() {} // waits
                // twice as long
            "},
        ),
        // Directives that name themselves by their first word or touch their marker.
        (
            Language::TypeScript,
            indoc! {"
                // Skip the check here
                // eslint-disable-next-line no-console
                log();
            "},
            indoc! {"
                // Skip the check here eslint-disable-next-line
                // no-console
                log();
            "},
        ),
        (
            Language::Python,
            indoc! {"
                # Long lines are fine here
                # noqa
                x = 1
            "},
            indoc! {"
                # Long lines are fine here noqa
                x = 1
            "},
        ),
        (
            Language::Python,
            indoc! {"
                # The type is checked below
                # type: ignore
                x = 1
            "},
            indoc! {"
                # The type is checked below type:
                # ignore
                x = 1
            "},
        ),
        (
            Language::Go,
            indoc! {"
                package a

                // Generate the mocks
                //go:generate mockgen
                func A() {}
            "},
            indoc! {"
                package a

                // Generate the mocks //go:generate
                // mockgen
                func A() {}
            "},
        ),
        (
            Language::TypeScript,
            indoc! {"
                /**
                 * Waits for the job.
                 * @param job the job
                 */
                function a(job) {}
            "},
            indoc! {"
                /**
                 * Waits for the job. @param job
                 * the job
                 */
                function a(job) {}
            "},
        ),
        // A list item.
        (
            Language::Rust,
            indoc! {"
                // Waits for:
                // - the job
                // - the lock
                fn a() {}
            "},
            indoc! {"
                // Waits for: - the job
                // - the lock
                fn a() {}
            "},
        ),
        // A hard line break.
        (
            Language::Rust,
            indoc! {r"
                /// First line\
                /// second line.
                fn a() {}
            "},
            indoc! {r"
                /// First line\ second
                /// line.
                fn a() {}
            "},
        ),
        // A block comment code shares a line with.
        (
            Language::Go,
            indoc! {"
                package a

                func A() int {
                \treturn /* the
                \tlimit */ 1
                }
            "},
            indoc! {"
                package a

                func A() int {
                \treturn /* the limit */ 1
                }
            "},
        ),
        // A doc comment that becomes an ordinary one.
        (
            Language::Rust,
            indoc! {"
                /// Waits twice
                /// as long.
                fn a() {}
            "},
            indoc! {"
                // Waits twice as
                // long.
                fn a() {}
            "},
        ),
        // Code fenced in the group, whose lines are literal.
        (
            Language::Rust,
            indoc! {"
                // Use it so:
                // ```
                // use raw bytes
                // ```
                fn a() {}
            "},
            indoc! {"
                // Use it so:
                // ```
                // use raw
                // bytes
                // ```
                fn a() {}
            "},
        ),
        // A directive next to the group, which counts its lines.
        (
            Language::TypeScript,
            indoc! {"
                /* c8 ignore next 2 */
                // Runs only in the browser.
                work();
            "},
            indoc! {"
                /* c8 ignore next 2 */
                // Runs only in the
                // browser.
                work();
            "},
        ),
        // Python reads an encoding declaration on the first two lines.
        (
            Language::Python,
            indoc! {"
                # Project notes
                # This source uses the coding: latin-1 setting.
                x = 1
            "},
            indoc! {"
                # Project notes
                # This source uses
                # the coding: latin-1 setting.
                x = 1
            "},
        ),
        (
            Language::Python,
            indoc! {"
                # Project notes
                # This source uses
                # the encoding notes.
                x = 1
            "},
            indoc! {"
                # Project notes
                # This source uses the
                # encoding notes.
                x = 1
            "},
        ),
        // Whitespace within a line.
        (
            Language::Rust,
            indoc! {"
                // Writes to `two  spaces.txt` each
                // time.
                fn a() {}
            "},
            indoc! {"
                // Writes to `two spaces.txt` each
                // time.
                fn a() {}
            "},
        ),
        // Raw HTML, which may keep its line breaks.
        (
            Language::Rust,
            indoc! {"
                /// Keep <span>red green
                /// blue</span> together.
                fn a() {}
            "},
            indoc! {"
                /// Keep <span>red
                /// green blue</span> together.
                fn a() {}
            "},
        ),
        // A folding marker the comment's first word names, whatever follows its letters.
        (
            Language::Python,
            indoc! {"
                import a


                # Keep the marker name
                # endregion's spelling.
                x = 1
            "},
            indoc! {"
                import a


                # Keep the marker name endregion's
                # spelling.
                x = 1
            "},
        ),
        // cgo's preamble is C, before `import "C"` or its spec.
        (
            Language::Go,
            indoc! {r#"
                package a

                // Retry counts it
                // twice and then
                // stops.
                import "C"
            "#},
            indoc! {r#"
                package a

                // Retry counts it twice
                // and then stops.
                import "C"
            "#},
        ),
        (
            Language::Go,
            indoc! {"
                package a

                import (
                \t// Retry counts it
                \t// twice and then
                \t// stops.
                \t\"C\"
                )
            "},
            indoc! {"
                package a

                import (
                \t// Retry counts it twice
                \t// and then stops.
                \t\"C\"
                )
            "},
        ),
        // Trailing spaces, which a code span keeps.
        (
            Language::Rust,
            indoc! {"
                /// Open `alpha 
                /// beta file` first.
                fn a() {}
            "},
            indoc! {"
                /// Open `alpha beta file` first.
                fn a() {}
            "},
        ),
        // Two spaces end a block comment's line in a hard break.
        (
            Language::TypeScript,
            indoc! {"
                /**
                 * Waits for it.  
                 * Then stops.
                 */
                function a() {}
            "},
            indoc! {"
                /**
                 * Waits for it. Then stops.
                 */
                function a() {}
            "},
        ),
        // Go reads a block comment's `*` as its own, here a list.
        (
            Language::Go,
            indoc! {"
                package a

                /*
                  * Opens the cache.
                  * Starts the timer.
                */
                func A() {}
            "},
            indoc! {"
                package a

                /*
                  Opens the cache.
                  Starts the timer.
                */
                func A() {}
            "},
        ),
        (
            Language::Go,
            indoc! {"
                package a

                /*
                  * Opens the
                  * cache and the
                  * timer.
                */
                func A() {}
            "},
            indoc! {"
                package a

                /*
                  * Opens the cache
                  * and the timer.
                */
                func A() {}
            "},
        ),
        // Rustdoc strips a margin of stars only where every line has the same.
        (
            Language::Rust,
            indoc! {"
                /**
                 * Opens the cache.
                 * Starts the timer.
                 */
                fn a() {}
            "},
            indoc! {"
                /**
                 * Opens the cache.
                  * Starts the timer.
                 */
                fn a() {}
            "},
        ),
        // A second star, which rustdoc leaves for a list item.
        (
            Language::Rust,
            indoc! {"
                /**
                 ** See the
                 ** raw bytes for details.
                 */
                fn a() {}
            "},
            indoc! {"
                /**
                 ** See the raw bytes
                 ** for details.
                 */
                fn a() {}
            "},
        ),
        // A bare carriage return at the end of the file.
        (
            Language::Rust,
            indoc! {"
                //! Alpha beta
                //! gamma delta.\r"},
            "//! Alpha beta gamma delta.",
        ),
        // A bare carriage return, which Rust refuses in a doc comment.
        (
            Language::Rust,
            indoc! {"
                /** Open the file. */
                fn a() {}
            "},
            indoc! {"
                /** Open the file. \r*/
                fn a() {}
            "},
        ),
        (
            Language::Rust,
            indoc! {"
                /// Open the\r\r
                /// file.\r
                fn a() {}\r
            "},
            indoc! {"
                /// Open the file.\r
                fn a() {}\r
            "},
        ),
        // A blank line keeps its bytes, a margin of stars with them.
        (
            Language::Rust,
            indoc! {"
                /**
                 * Opens the
                 * cache.
                 *
                 * Then stops.
                 */
                fn a() {}
            "},
            indoc! {"
                /**
                 * Opens the cache.

                 * Then stops.
                 */
                fn a() {}
            "},
        ),
        // Go reads an indented paragraph as a code block.
        (
            Language::Go,
            indoc! {"
                package a

                /*
                Waits for it.

                Opens the cache
                and the timer.
                */
                func A() {}
            "},
            indoc! {"
                package a

                /*
                Waits for it.

                 Opens the cache
                 and the timer.
                */
                func A() {}
            "},
        ),
        // A margin is the comment's own, even where every line has it.
        (
            Language::Go,
            indoc! {"
                package a

                /*
                Waits for it.

                Opens the cache
                and the timer.
                */
                func A() {}
            "},
            indoc! {"
                package a

                /*
                 Waits for it.

                 Opens the cache and
                 the timer.
                */
                func A() {}
            "},
        ),
        // Go takes a paragraph of one line for a heading.
        (
            Language::Go,
            indoc! {"
                package a

                // Waits for it.
                //
                // Retry Limits
                //
                // Stops at a minute.
                func A() {}
            "},
            indoc! {"
                package a

                // Waits for it.
                //
                // Retry
                // Limits
                //
                // Stops at a minute.
                func A() {}
            "},
        ),
    ];

    /// A paragraph of prose holds its words, each with whether a rewrap may put another
    /// separator for the gap before it, and what stands at its line breaks: in a group of line
    /// comments read as Markdown, between blank lines, and in a Markdown paragraph that stands
    /// alone, an inline construct one word.
    /// A paragraph in a list, or whose line endings differ, is none.
    #[test]
    fn paragraphs_hold_their_words_and_separators() {
        /// Each paragraph's words, each with whether it follows a soft separator, and its
        /// separator.
        type Read<'s> = Vec<(Vec<(&'s str, bool)>, String)>;
        fn read(language: Language, source: &str) -> Read<'_> {
            parse(language, source)
                .unwrap()
                .paragraphs
                .into_iter()
                .map(|paragraph| {
                    let words = paragraph
                        .words
                        .iter()
                        .map(|word| (&source[word.bytes.clone()], word.soft))
                        .collect();
                    (words, paragraph.separator)
                })
                .collect()
        }
        assert_eq!(
            read(
                Language::Rust,
                indoc! {"
                    /// Waits for the lock,  giving up
                    /// after a minute.
                    ///
                    /// Never blocks.
                    fn wait() {}
                "},
            ),
            [
                (
                    vec![
                        ("Waits", false),
                        ("for", true),
                        ("the", true),
                        ("lock", true),
                        (",", false),
                        ("giving", false),
                        ("up", true),
                        ("after", true),
                        ("a", true),
                        ("minute", true),
                        (".", false),
                    ],
                    "\n/// ".to_owned()
                ),
                (
                    vec![("Never", false), ("blocks", true), (".", false)],
                    "\n/// ".to_owned()
                ),
            ]
        );
        assert_eq!(
            read(
                Language::Markdown,
                indoc! {r#"
                    The `max requests` bucket
                    refills [here](/a "b c").
                "#},
            ),
            [(
                vec![
                    ("The", false),
                    ("`max requests`", true),
                    ("bucket", true),
                    ("refills", true),
                    (r#"[here](/a "b c")"#, true),
                    (".", false),
                ],
                "\n".to_owned()
            )]
        );
        let listed = indoc! {"
            - The bucket
              refills.
        "};
        assert_eq!(read(Language::Markdown, listed), []);
        let mixed = ["The bucket\r\n", "refills.\n"].concat();
        assert_eq!(read(Language::Markdown, &mixed), []);
    }

    /// Only a rewrap of prose is one.
    #[test]
    fn only_prose_is_rewrapped() {
        for &(language, before, after) in NOT_REWRAPS {
            assert!(!rewrap(language, before, after), "{language:?}: {after}");
        }
    }

    /// A comment ending in a backslash does not continue the line, so the next line's
    /// indentation still counts; a real continuation's indentation does not.
    #[test]
    fn python_continuation_is_lexical() {
        assert!(!equivalent(
            Language::Python,
            indoc! {r"
                if ready:
                    a()
                    # \
                    b()
            "},
            indoc! {r"
                if ready:
                    a()
                    # \
                      b()
            "},
        ));
        // An explicit continuation is exact, with the gaps around it.
        assert!(!equivalent(
            Language::Python,
            indoc! {r"
                x = 1 + \
                    2
            "},
            indoc! {r"
                x = 1 + \
                        2
            "},
        ));
        // A bare carriage return ends a line too.
        assert!(!equivalent(
            Language::Python,
            "if a:\r    b()\r    c()\r",
            "if a:\r    b()\r      c()\r",
        ));
    }

    const ECMASCRIPT_LINE_BREAK_CASES: &[(&str, &str)] = &[
        (
            r#"throw new Error("denied");"#,
            indoc! {r#"
                throw
                new Error("denied");"#},
        ),
        (
            "function f(x) { return x; }",
            indoc! {"
                function f(x) { return
                x; }"},
        ),
        (
            "a: for (;;) { break a; }",
            indoc! {"
                a: for (;;) { break
                a; }"},
        ),
        (
            "a: for (;;) { continue a; }",
            indoc! {"
                a: for (;;) { continue
                a; }"},
        ),
        (
            "function* g() { yield x; }",
            indoc! {"
                function* g() { yield
                x; }"},
        ),
        (
            "const f = async (x) => x;",
            indoc! {"
                const f = async
                (x) => x;"},
        ),
        (
            "async function f() {}",
            indoc! {"
                async
                function f() {}"},
        ),
        (
            "const f = (x) => x;",
            indoc! {"
                const f = (x)
                => x;"},
        ),
        (
            "x++;",
            indoc! {"
                x
                ++;"},
        ),
        ("throw new Error();", "throw\u{2028}new Error();"),
        ("throw new Error();", "throw\u{2029}new Error();"),
        ("throw new Error();", "throw\rnew Error();"),
        (
            "throw new Error();",
            indoc! {"
                throw /*
                */ new Error();"},
        ),
    ];

    const TYPESCRIPT_LINE_BREAK_CASES: &[(&str, &str)] = &[
        (
            "type A = B;",
            indoc! {"
                type
                A = B;"},
        ),
        (
            "declare const x: number;",
            indoc! {"
                declare
                const x: number;"},
        ),
        (
            "const y = x as T;",
            indoc! {"
                const y = x
                as T;"},
        ),
        (
            "function f(x): x is T { return true; }",
            indoc! {"
                function f(x): x
                is T { return true; }"},
        ),
        (
            "let a = b!;",
            indoc! {"
                let a = b
                !;"},
        ),
    ];

    /// Every restricted production of ECMAScript, and TypeScript's own, records whether a line
    /// terminator separates its tokens; any line terminator counts.
    #[test]
    fn ecmascript_restricted_line_breaks_are_significant() {
        for &(before, after) in ECMASCRIPT_LINE_BREAK_CASES {
            for language in [Language::JavaScript, Language::TypeScript] {
                assert!(
                    !equivalent(language, before, after),
                    "{language:?}: {before:?} against {after:?}"
                );
            }
        }
        for &(before, after) in TYPESCRIPT_LINE_BREAK_CASES {
            assert!(
                !equivalent(Language::TypeScript, before, after),
                "{before:?} against {after:?}"
            );
        }
        // Line breaks elsewhere stay formatting.
        assert!(equivalent(
            Language::JavaScript,
            indoc! {"
                f(a, b);
                const x = [1, 2];
            "},
            indoc! {"
                f(
                  a,
                  b,
                );
                const x =
                  [1, 2];
            "}
            .replace(
                indoc! {"
                    ,
                    );"},
                "\n);"
            )
            .as_str(),
        ));
        assert!(equivalent(
            Language::TypeScript,
            "function f(x: number) { return g(x); }\n",
            indoc! {"
                function f(x: number) {
                  return g(x);
                }
            "},
        ));
    }

    /// Inside a macro, adjacent punctuation's spacing reaches the macro; elsewhere it does not.
    #[test]
    fn rust_macro_punctuation_spacing_is_significant() {
        assert!(!equivalent(
            Language::Rust,
            "const FLAG: bool = first_spacing!(++);\n",
            "const FLAG: bool = first_spacing!(+ +);\n",
        ));
        assert!(!equivalent(
            Language::Rust,
            indoc! {"
                #[attr(a = -1)]
                fn f() {}
            "},
            indoc! {"
                #[attr(a =- 1)]
                fn f() {}
            "},
        ));
        assert!(!equivalent(
            Language::Rust,
            "macro_rules! m { ($a:expr) => { $a + -1 }; }\n",
            "macro_rules! m { ($a:expr) => { $a +-1 }; }\n",
        ));
        assert!(equivalent(
            Language::Rust,
            "fn f() { vec![1, 2]; }\n",
            indoc! {"
                fn f() {
                    vec![
                        1,
                        2
                    ];
                }
            "},
        ));
        // Outside macros too: an attribute macro receives the whole item.
        assert!(!equivalent(
            Language::Rust,
            indoc! {"
                #[policy]
                fn f() -> i32 { a + -b }
            "},
            indoc! {"
                #[policy]
                fn f() -> i32 { a +-b }
            "},
        ));
    }

    /// Every terminal kind of every pinned grammar is classified: a token, a literal, a
    /// comment, a node with children, or deliberately unclassified. A grammar upgrade that adds
    /// a kind fails here instead of having its bytes normalized.
    #[test]
    fn every_terminal_kind_is_classified() {
        let grammars = [
            (Language::Rust, tree_sitter_rust::NODE_TYPES),
            (Language::Python, tree_sitter_python::NODE_TYPES),
            (Language::Tsx, tree_sitter_typescript::TSX_NODE_TYPES),
            (
                Language::TypeScript,
                tree_sitter_typescript::TYPESCRIPT_NODE_TYPES,
            ),
            (Language::Go, tree_sitter_go::NODE_TYPES),
            (Language::Json, tree_sitter_json::NODE_TYPES),
            (Language::Toml, tree_sitter_toml_ng::NODE_TYPES),
        ];
        for (language, node_types) in grammars {
            let table = language.table();
            let structural = structural(language);
            let kinds: Vec<serde_json::Value> = serde_json::from_str(node_types).unwrap();
            for kind in kinds {
                let name = kind["type"].as_str().unwrap();
                let named = kind["named"].as_bool().unwrap();
                let terminal = kind.get("fields").is_none()
                    && kind.get("children").is_none()
                    && kind.get("subtypes").is_none();
                let classified = if named {
                    !terminal
                        || table.literals.contains(&name)
                        || table.comments.contains(&name)
                        || table.named_tokens.contains(&name)
                        || structural.contains(&name)
                } else {
                    is_lexical_token(name)
                        || table.odd_tokens.contains(&name)
                        || table.unclassified_anonymous.contains(&name)
                };
                assert!(
                    classified,
                    "{language:?}: {name:?} (named: {named}) is unclassified"
                );
            }
        }
    }

    /// Named kinds that only occur with children, or only inside literals and comments, so the
    /// serializer never meets them as a leaf of its own; a leaf of one would be unclassified.
    fn structural(language: Language) -> &'static [&'static str] {
        match language {
            Language::Rust => &[
                "empty_statement",
                "never_type",
                "remaining_field_pattern",
                "unit_expression",
                "unit_type",
                "doc_comment",
                "escape_sequence",
                "inner_doc_comment_marker",
                "outer_doc_comment_marker",
                "string_content",
            ],
            Language::Python => &[
                "break_statement",
                "continue_statement",
                "pass_statement",
                "escape_interpolation",
                "escape_sequence",
                "string_start",
                "string_end",
                "type_conversion",
                "line_continuation",
            ],
            Language::JavaScript | Language::TypeScript | Language::Tsx => &[
                "debugger_statement",
                "empty_statement",
                "escape_sequence",
                "string_fragment",
                "regex_pattern",
                "regex_flags",
            ],
            Language::Go => &[
                "empty_statement",
                "fallthrough_statement",
                "escape_sequence",
                "interpreted_string_literal_content",
                "raw_string_literal_content",
            ],
            Language::Json => &["escape_sequence", "string_content"],
            Language::Toml => &["escape_sequence"],
            Language::Markdown => &[],
        }
    }

    const REVIEW_COUNTEREXAMPLES: &[(Language, &str, &str)] = {
        use Language::{Go, JavaScript, Json, Python, Rust, Toml, Tsx, TypeScript};
        &[
            // Python: a vertical tab is no whitespace; a comment's backslash continues nothing.
            (Python, "x = (1 + 2)\n", "x = (1\u{b}+ 2)\n"),
            (
                Python,
                indoc! {r"
                    if ready:
                        a()
                        # \
                        b()
                "},
                indoc! {r"
                    if ready:
                        a()
                        # \
                          b()
                "},
            ),
            (
                Python,
                indoc! {"
                    if a:
                        b()
                        c()
                "},
                indoc! {"
                    if a:
                        b()
                          c()
                "},
            ),
            // JavaScript: restricted productions, the hashbang's position, `-->` comments.
            (
                JavaScript,
                "throw new Error(\"denied\");\n",
                indoc! {r#"
                    throw
                    new Error("denied");
                "#},
            ),
            (
                JavaScript,
                indoc! {"
                    #!/usr/bin/env node
                    f();
                "},
                indoc! {"
                     #!/usr/bin/env node
                    f();
                "},
            ),
            (
                JavaScript,
                indoc! {"
                    const x = 1;
                    --> comment
                "},
                "const x = 1; --> comment\n",
            ),
            // TypeScript: `interface` before a break; angle-list commas are tokens.
            (
                TypeScript,
                "interface I {}\n",
                indoc! {"
                    interface
                    I {}
                "},
            ),
            (TypeScript, "f<string>();\n", "f<string,>();\n"),
            (
                Tsx,
                "const id = <T,>(x: T) => x;\n",
                "const id = <T>(x: T) => x;\n",
            ),
            // Go: a break after an operand inserts a semicolon.
            (
                Go,
                indoc! {"
                    package p
                    var a = g(1 + 2)
                "},
                indoc! {"
                    package p
                    var a = g(1
                    + 2)
                "},
            ),
            (
                Go,
                indoc! {"
                    package p
                    func f(x int) {}
                "},
                indoc! {"
                    package p
                    func f(x
                    int) {}
                "},
            ),
            (
                Go,
                indoc! {"
                    package p
                    var a = []int{1}
                "},
                indoc! {"
                    package p
                    var a = []int{1
                    }
                "},
            ),
            // JSON: a vertical tab is no whitespace; a comment is no JSON.
            (Json, r#"{"a": 1}"#, "{\"a\":\u{b}1}"),
            (
                Json,
                r#"{"a": 1}"#,
                indoc! {r#"
                    {"a": 1 // one
                    }"#},
            ),
            // TOML: quoted keys are exact.
            (Toml, "\" \" = 1\n", "\"  \" = 1\n"),
            (Toml, "' ' = 1\n", "'  ' = 1\n"),
            // Rust: punctuation touching the next token reaches macros, and an attribute macro
            // sees its item's commas.
            (
                Rust,
                "const F: bool = first_spacing!(+'a);\n",
                "const F: bool = first_spacing!(+ 'a);\n",
            ),
            (
                Rust,
                indoc! {"
                    #[policy]
                    fn f() -> i32 { a + -b }
                "},
                indoc! {"
                    #[policy]
                    fn f() -> i32 { a +-b }
                "},
            ),
            (
                Rust,
                indoc! {"
                    #[probe]
                    fn f(x: u8) {}
                "},
                indoc! {"
                    #[probe]
                    fn f(x: u8,) {}
                "},
            ),
        ]
    };

    /// Every counterexample from the reviews of the proof: each pair has the same tree in the
    /// pinned grammar, and the language accepts one and rejects the other or reads them
    /// differently.
    #[test]
    fn review_counterexamples_are_not_equivalent() {
        assert_never_equivalent(REVIEW_COUNTEREXAMPLES);
    }

    /// The counterexamples of the fifth review: touching tokens that are one lexeme or that a
    /// language forbids, the end of a file after an unclassified item, and comments whose place
    /// is their meaning.
    #[test]
    fn touching_and_placement_counterexamples_are_not_equivalent() {
        use Language::{Go, JavaScript, Python, Rust, TypeScript};
        let cases = [
            // Round 5: touching tokens are one lexeme, or the language forbids them touching.
            (
                Rust,
                "const A: u8 = probe!(1custom);\n",
                "const A: u8 = probe!(1 custom);\n",
            ),
            (
                Rust,
                "const A: u8 = probe!(\"a\"x);\n",
                "const A: u8 = probe!(\"a\" x);\n",
            ),
            (
                Rust,
                "const A: u8 = probe!(r\"a\"x);\n",
                "const A: u8 = probe!(r\"a\" x);\n",
            ),
            (
                Rust,
                "const A: u8 = probe!('a'x);\n",
                "const A: u8 = probe!('a' x);\n",
            ),
            (
                TypeScript,
                "const a = 1 as number;\n",
                "const a = 1as number;\n",
            ),
            (JavaScript, "const a = 1 in obj;\n", "const a = 1in obj;\n"),
            // Python's encoding declaration counts only on line 1 or 2.
            (
                Python,
                indoc! {"
                    # -*- coding: latin-1 -*-
                    x = 1
                "},
                indoc! {"


                    # -*- coding: latin-1 -*-
                    x = 1
                "},
            ),
            (
                Python,
                indoc! {"
                    #!/usr/bin/env python
                    # coding: latin-1
                    x = 1
                "},
                indoc! {"
                    #!/usr/bin/env python

                    # coding: latin-1
                    x = 1
                "},
            ),
            // Round 6: the real lexers merge or reject what the grammars split.
            (
                Go,
                indoc! {"
                    package p

                    var x = a< -b
                "},
                indoc! {"
                    package p

                    var x = a<-b
                "},
            ),
            (
                Go,
                indoc! {"
                    package p

                    var x = a+ +b
                "},
                indoc! {"
                    package p

                    var x = a++b
                "},
            ),
            (
                Go,
                indoc! {"
                    package p

                    var x = a- -b
                "},
                indoc! {"
                    package p

                    var x = a--b
                "},
            ),
            (
                Go,
                indoc! {"
                    package p

                    var x = a/ *b
                "},
                indoc! {"
                    package p

                    var x = a/*b
                "},
            ),
            (JavaScript, "f(a< !--b);\n", "f(a<!--b);\n"),
            (
                Rust,
                "const A: u8 = m!(0x1 .0);\n",
                "const A: u8 = m!(0x1.0);\n",
            ),
            (
                Rust,
                "const A: u8 = m!(foo #bar);\n",
                "const A: u8 = m!(foo#bar);\n",
            ),
            // An explicit continuation at the end of the file.
            (Python, "x=1\\\n", "x=1\\\n\n"),
            // A Go `//line` directive must start its line.
            (
                Go,
                indoc! {"
                    package p

                    //line x:notanumber
                    var a = 1
                "},
                indoc! {"
                    package p

                     //line x:notanumber
                    var a = 1
                "},
            ),
            (
                Go,
                indoc! {"
                    package p

                    //go:noinline
                    func f() {}
                "},
                indoc! {"
                    package p

                      //go:noinline
                    func f() {}
                "},
            ),
        ];
        assert_never_equivalent(&cases);
    }

    /// Asserts that each pair is not equivalent, either way round.
    fn assert_never_equivalent(cases: &[(Language, &str, &str)]) {
        for &(language, before, after) in cases {
            assert!(
                !equivalent(language, before, after),
                "{language:?}: {before:?} against {after:?}"
            );
            assert!(
                !equivalent(language, after, before),
                "{language:?}: {after:?} against {before:?}"
            );
        }
    }

    /// Spacing next to punctuation other than brackets stays unproven: the real lexers merge or
    /// reject sequences the grammars split, so these reflows, though harmless here, are never
    /// claimed. A `.` after a literal or other punctuation is one of them.
    #[test]
    fn spacing_next_to_punctuation_stays_unproven() {
        use Language::{Go, Python, Rust, TypeScript};
        let cases = [
            (Python, "f(a,b)\n", "f(a, b)\n"),
            (Python, "x=y+1\n", "x = y + 1\n"),
            (TypeScript, "f(a,b);\n", "f(a, b);\n"),
            (TypeScript, "const x=y+1;\n", "const x = y + 1;\n"),
            (
                Go,
                indoc! {"
                    package p

                    var x = f(a,b)
                "},
                indoc! {"
                    package p

                    var x = f(a, b)
                "},
            ),
            (Rust, "fn f() { g(a,b); }\n", "fn f() { g(a, b); }\n"),
            // Not after a literal or other punctuation.
            (
                Rust,
                "const A: u8 = m!(0x1 .0);\n",
                "const A: u8 = m!(0x1.0);\n",
            ),
            (
                Rust,
                "const A: u8 = m!(foo #bar);\n",
                "const A: u8 = m!(foo#bar);\n",
            ),
            (
                TypeScript,
                "const s = 1 .toString();\n",
                "const s = 1.toString();\n",
            ),
        ];
        assert_never_equivalent(&cases);
    }

    /// A chain may break right after an identifier, the one token pair besides brackets whose
    /// touching is not kept, in Rust, JavaScript and TypeScript.
    #[test]
    fn chains_break_after_an_identifier() {
        use Language::{Rust, TypeScript};
        let cases = [
            (
                TypeScript,
                "const total = items.filter(f);\n",
                indoc! {"
                    const total = items
                      .filter(f);
                "},
            ),
            (TypeScript, "const y = x?.y;\n", "const y = x ?.y;\n"),
            (
                TypeScript,
                "const y = this.y;\n",
                indoc! {"
                    const y = this
                      .y;
                "},
            ),
            (
                Rust,
                "fn f() -> u32 { fraction.chars().count() }\n",
                indoc! {"
                    fn f() -> u32 {
                        fraction
                            .chars()
                            .count()
                    }
                "},
            ),
            (
                Rust,
                "fn f(&self) -> u32 { self.a.len() }\n",
                indoc! {"
                    fn f(&self) -> u32 {
                        self
                            .a
                            .len()
                    }
                "},
            ),
        ];
        for (language, before, after) in cases {
            assert!(
                equivalent(language, before, after),
                "{language:?}: {before:?} against {after:?}"
            );
        }
    }

    /// The work per gap does not grow with the tree's depth: a long left-deep sum serializes in
    /// time linear in its length, where looking up through ancestors for every gap would take
    /// over a billion steps.
    #[test]
    fn deep_trees_serialize_in_linear_time() {
        let terms = 25_000;
        for (language, prefix, suffix) in [
            (Language::Rust, "const A: u64 = ", ";\n"),
            (Language::Tsx, "const a = ", ";\n"),
            (
                Language::Go,
                indoc! {"
                    package p

                    var a = "},
                "\n",
            ),
        ] {
            let source = format!("{prefix}{}{suffix}", vec!["1"; terms].join(" + "));
            let started = std::time::Instant::now();
            let parsed = parse(language, &source).unwrap();
            assert!(parsed.canonical.is_some(), "{language:?}");
            assert!(parsed.tokens.len() > terms);
            assert!(
                started.elapsed() < std::time::Duration::from_secs(20),
                "{language:?} took {:?}",
                started.elapsed()
            );
        }
    }

    const COMMON_REFLOW_CASES: &[(Language, &str, &str)] = {
        use Language::{Go, Json, Python, Rust, TypeScript};
        &[
            (
                Rust,
                indoc! {"
                    fn f(&mut self) {
                        for entry in &entries[..take] { self.apply(entry); }
                    }
                "},
                indoc! {"
                    fn f(&mut self) {
                        for entry in &entries[..take] {
                            self.apply(entry);
                        }
                    }
                "},
            ),
            (
                Rust,
                "fn f() -> u32 { a.iter().map(g).sum() }\n",
                indoc! {"
                    fn f() -> u32 {
                        a.iter()
                            .map(g)
                            .sum()
                    }
                "},
            ),
            (
                Rust,
                "fn f() -> bool { alpha && beta || gamma }\n",
                indoc! {"
                    fn f() -> bool {
                        alpha
                            && beta
                            || gamma
                    }
                "},
            ),
            (
                TypeScript,
                "const total = items.filter((x) => x.ok).map((x) => x.value);\n",
                indoc! {"
                    const total = items.filter((x) => x.ok)
                      .map((x) => x.value);
                "},
            ),
            (
                TypeScript,
                indoc! {"
                    const ok = alpha && beta;
                    const v = cond ? a : b;
                "},
                indoc! {"
                    const ok =
                      alpha &&
                      beta;
                    const v = cond
                      ? a
                      : b;
                "},
            ),
            (
                Go,
                indoc! {"
                    package p

                    type S struct {
                    \ta int // a
                    \tlonger string // b
                    }

                    func f() { g(1, 2) }
                "},
                indoc! {"
                    package p

                    type S struct {
                    \ta      int    // a
                    \tlonger string // b
                    }

                    func f() {
                    \tg(1,
                    \t\t2)
                    }
                "},
            ),
            (
                Python,
                "result = compute(alpha, beta, gamma)\n",
                indoc! {"
                    result = compute(
                        alpha, beta,
                        gamma
                    )
                "},
            ),
            (
                Python,
                indoc! {"
                    x = 1
                    y = [a, b]



                    z = 2
                "},
                indoc! {"
                    x = 1
                    y = [a, b]

                    z = 2
                "},
            ),
            (Python, "f( a, b )\n", "f(a, b)\n"),
            (
                Json,
                r#"{"a": [1, 2], "b": {"c": null}}"#,
                indoc! {r#"
                    {
                      "a": [
                        1,
                        2
                      ],
                      "b": {
                        "c": null
                      }
                    }
                "#},
            ),
        ]
    };

    /// The reflows formatters make of formatted code stay proven when no token changes.
    #[test]
    fn common_reflows_stay_equivalent() {
        for &(language, before, after) in COMMON_REFLOW_CASES {
            assert!(
                equivalent(language, before, after),
                "{language:?}: {before:?} against {after:?}"
            );
        }
    }

    /// Lists that formatters break at a narrower width, adding a trailing comma, or join at a
    /// wider one, removing it: rustfmt 1.11.0, Prettier 3.10.1 and black 26.12.0 output of the
    /// same code at two widths, and black's expansion of a list a trailing comma was added to.
    const TRAILING_COMMA_REFLOWS: &[(Language, &str, &str)] = {
        use Language::{JavaScript, Python, Rust, TypeScript};
        &[
            // rustfmt at `max_width = 48`: a macro as the last argument sees only its own
            // tokens, so the comma after it is layout.
            (
                Rust,
                indoc! {r#"
                    fn log(request_id: u32, destination: &mut Sink) {
                        report(destination, format!("request {request_id}"));
                    }
                "#},
                indoc! {r#"
                    fn log(
                        request_id: u32,
                        destination: &mut Sink,
                    ) {
                        report(
                            destination,
                            format!("request {request_id}"),
                        );
                    }
                "#},
            ),
            // rustfmt: parameters, arguments and an array at `max_width = 50`.
            (
                Rust,
                indoc! {"
                    fn configure(path: &str, retries: u32, verbose: bool) -> Settings {
                        let stages = [parse_stage(path), check_stage(retries), emit_stage(verbose)];
                        let settings = Settings { retries, verbose };
                        finish_pipeline(settings, stages, retries, path.len())
                    }
                "},
                indoc! {"
                    fn configure(
                        path: &str,
                        retries: u32,
                        verbose: bool,
                    ) -> Settings {
                        let stages = [
                            parse_stage(path),
                            check_stage(retries),
                            emit_stage(verbose),
                        ];
                        let settings = Settings { retries, verbose };
                        finish_pipeline(
                            settings,
                            stages,
                            retries,
                            path.len(),
                        )
                    }
                "},
            ),
            // rustfmt: a struct literal under `use_small_heuristics = "Max"` and the default.
            (
                Rust,
                indoc! {"
                    fn settings(path: &str) -> Settings {
                        Settings { source: path.to_owned(), retries: 3 }
                    }
                "},
                indoc! {"
                    fn settings(path: &str) -> Settings {
                        Settings {
                            source: path.to_owned(),
                            retries: 3,
                        }
                    }
                "},
            ),
            // Prettier: parameters, an object, an array and arguments at `--print-width 30`.
            (
                JavaScript,
                indoc! {"
                    function schedule(task, delayMs, attempts) {
                      const limits = { delayMs, attempts, label: task.name };
                      const order = [task.first, task.second, task.third];
                      return enqueue(task.name, limits, order, delayMs);
                    }
                "},
                indoc! {"
                    function schedule(
                      task,
                      delayMs,
                      attempts,
                    ) {
                      const limits = {
                        delayMs,
                        attempts,
                        label: task.name,
                      };
                      const order = [
                        task.first,
                        task.second,
                        task.third,
                      ];
                      return enqueue(
                        task.name,
                        limits,
                        order,
                        delayMs,
                      );
                    }
                "},
            ),
            (
                TypeScript,
                indoc! {"
                    const order = [task.first, task.second, task.third];
                    enqueue(task.name, order);
                "},
                indoc! {"
                    const order = [
                      task.first,
                      task.second,
                      task.third,
                    ];
                    enqueue(
                      task.name,
                      order,
                    );
                "},
            ),
            // black: a dictionary, a list and arguments at `-l 30`.
            (
                Python,
                indoc! {r#"
                    def schedule(task, delay, attempts):
                        limits = {"delay": delay, "attempts": attempts, "label": task.name}
                        order = [task.first, task.second, task.third]
                        return enqueue(task.name, limits, order, delay)
                "#},
                indoc! {r#"
                    def schedule(
                        task, delay, attempts
                    ):
                        limits = {
                            "delay": delay,
                            "attempts": attempts,
                            "label": task.name,
                        }
                        order = [
                            task.first,
                            task.second,
                            task.third,
                        ]
                        return enqueue(
                            task.name,
                            limits,
                            order,
                            delay,
                        )
                "#},
            ),
            // rustfmt: lists whose last element ends in `>`, at `max_width = 50`.
            (
                Rust,
                indoc! {"
                    fn measure(first_argument: usize, second_argument: Option<usize>) -> usize {
                        consume(first_argument, second_argument, Example::<ReallyLongName>)
                    }
                "},
                indoc! {"
                    fn measure(
                        first_argument: usize,
                        second_argument: Option<usize>,
                    ) -> usize {
                        consume(
                            first_argument,
                            second_argument,
                            Example::<ReallyLongName>,
                        )
                    }
                "},
            ),
            // black: the magic trailing comma, added to a list, which black then breaks.
            (
                Python,
                "order = [task.first, task.second]\n",
                indoc! {"
                    order = [
                        task.first,
                        task.second,
                    ]
                "},
            ),
        ]
    };

    /// A trailing comma a formatter adds or removes is formatting where the language
    /// guarantees it changes nothing.
    #[test]
    fn formatter_trailing_commas_are_formatting() {
        for &(language, before, after) in TRAILING_COMMA_REFLOWS {
            assert!(
                equivalent(language, before, after),
                "{language:?}: {before:?} against {after:?}"
            );
            assert!(
                equivalent(language, after, before),
                "{language:?}: {after:?} against {before:?}"
            );
        }
    }

    /// Trailing commas that no attribute or macro sees: under a bare `cfg` or a doc comment, in
    /// a list whose earlier element has an attribute of its own, after an item an attribute and a macro
    /// see, after a C variadic `...` (rustfmt's output against its input), and after a
    /// parenthesized generator.
    #[test]
    fn unobserved_trailing_commas_are_formatting() {
        let cases = [
            (
                Language::Rust,
                indoc! {"
                    #[macro_export]
                    macro_rules! m { () => {} }
                    pub fn f(x: u8) {}
                "},
                indoc! {"
                    #[macro_export]
                    macro_rules! m { () => {} }
                    pub fn f(x: u8,) {}
                "},
            ),
            (
                Language::Rust,
                indoc! {"
                    #[observe]
                    items! { a }
                    pub fn f(x: u8) {}
                "},
                indoc! {"
                    #[observe]
                    items! { a }
                    pub fn f(x: u8,) {}
                "},
            ),
            (
                Language::Rust,
                indoc! {r#"
                    unsafe extern "C" {
                        fn f(x: i32, ...,);
                    }
                "#},
                indoc! {r#"
                    unsafe extern "C" {
                        fn f(x: i32, ...);
                    }
                "#},
            ),
            (
                Language::Rust,
                indoc! {"
                    #[cfg(test)]
                    fn f(x: u8) {}
                "},
                indoc! {"
                    #[cfg(test)]
                    fn f(x: u8,) {}
                "},
            ),
            (
                Language::Rust,
                indoc! {"
                    /// Doc.
                    fn f(x: u8) {}
                "},
                indoc! {"
                    /// Doc.
                    fn f(x: u8,) {}
                "},
            ),
            (
                Language::Rust,
                "fn f() { g(#[allow(unused)] a, b); }\n",
                "fn f() { g(#[allow(unused)] a, b,); }\n",
            ),
            (
                Language::Python,
                "f((x for x in xs))\n",
                "f((x for x in xs),)\n",
            ),
        ];
        for (language, before, after) in cases {
            assert!(
                equivalent(language, before, after),
                "{language:?}: {before:?} against {after:?}"
            );
        }
    }

    /// Trailing commas that change meaning, or whose list the language does not allow one in,
    /// each against the same code without the comma.
    const MEANINGFUL_TRAILING_COMMAS: &[(Language, &str, &str)] = {
        use Language::{JavaScript, Python, Rust, Tsx, TypeScript};
        &[
            // An attribute on a macro that ends the list sees the comma after it.
            (
                Rust,
                "fn f() { g(#[probe] m!(x)); }\n",
                "fn f() { g(#[probe] m!(x),); }\n",
            ),
            // Lists without an element.
            (Rust, "fn f() { g(); }\n", "fn f() { g(,); }\n"),
            (Rust, "fn f() {}\n", "fn f(,) {}\n"),
            (
                Rust,
                "const A: [u8; 0] = [];\n",
                "const A: [u8; 0] = [,];\n",
            ),
            (JavaScript, "f();\n", "f(,);\n"),
            (JavaScript, "x = [];\n", "x = [,];\n"),
            (JavaScript, "x = {};\n", "x = {,};\n"),
            (Python, "f()\n", "f(,)\n"),
            (Python, "x = {}\n", "x = {,}\n"),
            (Python, "class C(): pass\n", "class C(,): pass\n"),
            // Rust: a base, tuples.
            (Rust, "fn f() { S { ..s } }\n", "fn f() { S { ..s, } }\n"),
            (Rust, "fn f() { g((x)); }\n", "fn f() { g((x,)); }\n"),
            (
                Rust,
                "fn f() { let (x) = v; }\n",
                "fn f() { let (x,) = v; }\n",
            ),
            // Rust: what an attribute or a macro sees, the separator after an attributed last
            // element included.
            (
                Rust,
                "fn f() { g(#[probe] Id::<T>,); }\n",
                "fn f() { g(#[probe] Id::<T> ,); }\n",
            ),
            (
                Rust,
                "fn f() { g(#[probe] x,); }\n",
                "fn f() { g(#[probe] x); }\n",
            ),
            (
                Rust,
                "fn f() { S { #[probe] x: 1, }; }\n",
                "fn f() { S { #[probe] x: 1 }; }\n",
            ),
            (
                Rust,
                "macro_rules! m { (($x:expr)) => {1}; (($x:expr)) => {2}; }\n",
                "macro_rules! m { (($x:expr,)) => {1}; (($x:expr)) => {2}; }\n",
            ),
            (Rust, "fn f() { g!(a, b); }\n", "fn f() { g!(a, b,); }\n"),
            (
                Rust,
                "fn f() { vec![a, b]; }\n",
                "fn f() { vec![a, b,]; }\n",
            ),
            (
                Rust,
                indoc! {"
                    #[derive(Clone)]
                    fn f(x: u8) {}
                "},
                indoc! {"
                    #[derive(Clone)]
                    fn f(x: u8,) {}
                "},
            ),
            (
                Rust,
                indoc! {"
                    #[test]
                    fn f(x: u8) {}
                "},
                indoc! {"
                    #[test]
                    fn f(x: u8,) {}
                "},
            ),
            (
                Rust,
                indoc! {"
                    #[tokio::main]
                    async fn main() { run(a) }
                "},
                indoc! {"
                    #[tokio::main]
                    async fn main() { run(a,) }
                "},
            ),
            (
                Rust,
                indoc! {"
                    #[instrument]
                    fn f(x: u8) {}
                "},
                indoc! {"
                    #[instrument]
                    fn f(x: u8,) {}
                "},
            ),
            (
                Rust,
                indoc! {r#"
                    #[cfg_attr(feature = "x", observe)]
                    fn f(x: u8) {}
                "#},
                indoc! {r#"
                    #[cfg_attr(feature = "x", observe)]
                    fn f(x: u8,) {}
                "#},
            ),
            (
                Rust,
                indoc! {"
                    #[cfg(test)]
                    // Note.
                    #[observe]
                    fn f(x: u8) {}
                "},
                indoc! {"
                    #[cfg(test)]
                    // Note.
                    #[observe]
                    fn f(x: u8,) {}
                "},
            ),
            (
                Rust,
                indoc! {r#"
                    #[derive(Deserialize)]
                    struct S {
                        #[serde(default = "zero")]
                        a: [u8; size(1, 2)],
                    }
                "#},
                indoc! {r#"
                    #[derive(Deserialize)]
                    struct S {
                        #[serde(default = "zero")]
                        a: [u8; size(1, 2,)],
                    }
                "#},
            ),
            (
                Rust,
                indoc! {"
                    struct S {
                        #[observe]
                        a: [u8; size(1, 2)],
                    }
                "},
                indoc! {"
                    struct S {
                        #[observe]
                        a: [u8; size(1, 2,)],
                    }
                "},
            ),
            (
                Rust,
                indoc! {"
                    #[observe]
                    mod m {
                        fn f(x: u8) {}
                    }
                "},
                indoc! {"
                    #[observe]
                    mod m {
                        fn f(x: u8,) {}
                    }
                "},
            ),
            (
                Rust,
                indoc! {"
                    fn f() {
                        #[observe]
                        let v = [1, 2];
                    }
                "},
                indoc! {"
                    fn f() {
                        #[observe]
                        let v = [1, 2,];
                    }
                "},
            ),
            (
                Rust,
                "fn f() { match v { #[observe] P => g(a), } }\n",
                "fn f() { match v { #[observe] P => g(a,), } }\n",
            ),
            (
                Rust,
                indoc! {"
                    #[x = f(a)]
                    fn h() {}
                "},
                indoc! {"
                    #[x = f(a,)]
                    fn h() {}
                "},
            ),
            (
                Rust,
                indoc! {"
                    fn f(x: u8) {
                        #![observe]
                    }
                "},
                indoc! {"
                    fn f(x: u8,) {
                        #![observe]
                    }
                "},
            ),
            (
                Rust,
                indoc! {"
                    #![observe]
                    fn f(x: u8) {}
                "},
                indoc! {"
                    #![observe]
                    fn f(x: u8,) {}
                "},
            ),
            // JavaScript: holes, an extra that is no element, a rest parameter, a setter.
            (JavaScript, "x = [a,];\n", "x = [a,,];\n"),
            (
                JavaScript,
                "x = [a, /* note */];\n",
                "x = [a, /* note */,];\n",
            ),
            (
                JavaScript,
                "function f(...xs) {}\n",
                "function f(...xs,) {}\n",
            ),
            (
                TypeScript,
                "function f(...xs: T[]) {}\n",
                "function f(...xs: T[],) {}\n",
            ),
            (
                JavaScript,
                "x = { set v(a) {} };\n",
                "x = { set v(a,) {} };\n",
            ),
            // TypeScript: an import's arguments, in a type or an expression.
            (
                TypeScript,
                r#"type T = import("dep").Item;"#,
                r#"type T = import("dep",).Item;"#,
            ),
            (
                Tsx,
                r#"type T = import("dep").Item;"#,
                r#"type T = import("dep",).Item;"#,
            ),
            (
                TypeScript,
                r#"type T = import("dep", { with: { "resolution-mode": "import" } }).Item;"#,
                r#"type T = import("dep", { with: { "resolution-mode": "import" } },).Item;"#,
            ),
            (
                JavaScript,
                r#"const dep = import("dep");"#,
                r#"const dep = import("dep",);"#,
            ),
            // Python: a tuple, a subscript, an unparenthesized generator.
            (Python, "print((a))\n", "print((a,))\n"),
            (Python, "a[1]\n", "a[1,]\n"),
            (Python, "f(x for x in xs)\n", "f(x for x in xs,)\n"),
            // A comma next to a comment.
            (
                Rust,
                "fn f() { g(a /* c */); }\n",
                "fn f() { g(a /* c */,); }\n",
            ),
            (
                Rust,
                "fn f() { g(a, /* c */); }\n",
                "fn f() { g(a /* c */); }\n",
            ),
            (
                JavaScript,
                indoc! {"
                    f(a // c
                    );
                "},
                indoc! {"
                    f(a, // c
                    );
                "},
            ),
            (
                Python,
                indoc! {"
                    f(a  # c
                    )
                "},
                indoc! {"
                    f(a,  # c
                    )
                "},
            ),
        ]
    };

    /// Trailing commas that change meaning stay significant.
    #[test]
    fn meaningful_trailing_commas_stay_significant() {
        assert_never_equivalent(MEANINGFUL_TRAILING_COMMAS);
    }

    /// Asserts that each pair is equivalent, either way round.
    fn assert_always_equivalent(cases: &[(Language, &str, &str)]) {
        for &(language, before, after) in cases {
            assert!(
                equivalent(language, before, after),
                "{language:?}: {before:?} against {after:?}"
            );
            assert!(
                equivalent(language, after, before),
                "{language:?}: {after:?} against {before:?}"
            );
        }
    }

    /// Prettier's and black's change of quotes is formatting wherever a plain string is a value
    /// or a module specifier.
    #[test]
    fn formatter_quotes_are_formatting() {
        use Language::{JavaScript, Python, Tsx, TypeScript};
        let typescript = (
            indoc! {"
                import { a } from './a'
                import type { B } from './b'
                export * from './c'
                const x = 'x'
                let y = f('y', x === 'z' ? 'p' : 'q', ['e'])
                y = 'w'
                y += 'v'
                const o = { k: 'v' }
                function g(p = 'd', { q = 'e' } = o) { return o['k'] }
                switch (x) { case 'c': break }
                const h = () => 'arrow'
                class C { field = 'f' }
            "},
            indoc! {r#"
                import { a } from "./a"
                import type { B } from "./b"
                export * from "./c"
                const x = "x"
                let y = f("y", x === "z" ? "p" : "q", ["e"])
                y = "w"
                y += "v"
                const o = { k: "v" }
                function g(p = "d", { q = "e" } = o) { return o["k"] }
                switch (x) { case "c": break }
                const h = () => "arrow"
                class C { field = "f" }
            "#},
        );
        let python = (
            indoc! {"
                x = 'a'
                f('b', key='c')
                d = {'k': 'v', 'n': ['l', ('t', 'u')]}
                d['k'] = 'w'
                s = ', '.join(x) + 'p' if x == 'a' or 'b' else 'q'
                def g(a='d', b: int = 'e'):
                    return 'r', 'z'
                assert x, 'msg'
                x += ''
            "},
            indoc! {r#"
                x = "a"
                f("b", key="c")
                d = {"k": "v", "n": ["l", ("t", "u")]}
                d["k"] = "w"
                s = ", ".join(x) + "p" if x == "a" or "b" else "q"
                def g(a="d", b: int = "e"):
                    return "r", "z"
                assert x, "msg"
                x += ""
            "#},
        );
        assert_always_equivalent(&[
            (TypeScript, typescript.0, typescript.1),
            (Tsx, typescript.0, typescript.1),
            (Python, python.0, python.1),
            (JavaScript, "f('a', x === 'b')", r#"f("a", x === "b")"#),
        ]);
    }

    /// Strings whose quotes may change their value, or whose text something reads.
    const MEANINGFUL_QUOTES: &[(Language, &str, &str)] = {
        use Language::{JavaScript, Python, Tsx, TypeScript};
        &[
            // An escape, a quote inside, or a character beyond printable ASCII
            (TypeScript, r"f('a\'b')", r#"f("a'b")"#),
            (TypeScript, r#"f('a"b')"#, r#"f("a\"b")"#),
            (TypeScript, r"f('a\nb')", r#"f("a\nb")"#),
            (TypeScript, "f('é')", r#"f("é")"#),
            (Python, r"f('a\'b')", r#"f("a'b")"#),
            (Python, r#"f('a"b')"#, r#"f("a\"b")"#),
            // Prefixes, triple quotes and f-strings, inside and out
            (Python, "f(r'a')", r#"f(r"a")"#),
            (Python, "f(b'a')", r#"f(b"a")"#),
            (Python, "f(u'a')", r#"f(u"a")"#),
            (Python, "f(f'a')", r#"f(f"a")"#),
            (Python, "f(f'{x}')", r#"f(f"{x}")"#),
            (Python, r#"f(f"{d['k']}")"#, r#"f(f"{d["k"]}")"#),
            (Python, "f('''a''')", r#"f("""a""")"#),
            // An implicit concatenation
            (Python, "f('a' 'b')", r#"f("a" "b")"#),
            // Docstrings and other statements of a string alone
            (Python, "'''Doc.'''", r#""""Doc.""""#),
            (Python, "'Doc.'", r#""Doc.""#),
            (
                Python,
                indoc! {"
                    def f():
                        'Doc.'
                "},
                indoc! {r#"
                    def f():
                        "Doc."
                "#},
            ),
            // Annotations, which `from __future__ import annotations` keeps as source text
            (Python, "x: 'Foo' = 1", r#"x: "Foo" = 1"#),
            (
                Python,
                "x: Optional['Foo'] = 1",
                r#"x: Optional["Foo"] = 1"#,
            ),
            (
                Python,
                "def f(a: 'A') -> 'B': pass",
                r#"def f(a: "A") -> "B": pass"#,
            ),
            (Python, "type X = 'Y'", r#"type X = "Y""#),
            // A pattern
            (
                Python,
                indoc! {"
                    match x:
                        case 'a':
                            pass
                "},
                indoc! {r#"
                    match x:
                        case "a":
                            pass
                "#},
            ),
            // A directive prologue
            (
                JavaScript,
                indoc! {"
                    'use strict'
                    f()
                "},
                indoc! {r#"
                    "use strict"
                    f()
                "#},
            ),
            (
                TypeScript,
                indoc! {"
                    function f() {
                      'use client'
                    }
                "},
                indoc! {r#"
                    function f() {
                      "use client"
                    }
                "#},
            ),
            // JSX attributes, which take no escapes, and expressions in JSX
            (Tsx, "<a href='x' />", r#"<a href="x" />"#),
            (JavaScript, "<a href='x' />", r#"<a href="x" />"#),
            (Tsx, "<a>{'x'}</a>", r#"<a>{"x"}</a>"#),
            // TypeScript's type syntax
            (TypeScript, "type A = 'a' | 'b'", r#"type A = "a" | "b""#),
            (TypeScript, "let x: 'a' = y", r#"let x: "a" = y"#),
            (TypeScript, "let x = y as 'a'", r#"let x = y as "a""#),
            (
                TypeScript,
                "let x: typeof import('m')",
                r#"let x: typeof import("m")"#,
            ),
            (
                TypeScript,
                "let x: import('m').T",
                r#"let x: import("m").T"#,
            ),
            (
                TypeScript,
                "declare module 'm' {}",
                r#"declare module "m" {}"#,
            ),
            (
                TypeScript,
                "import x = require('m')",
                r#"import x = require("m")"#,
            ),
            // Templates and regular expressions
            (TypeScript, "f(`a`)", "f('a')"),
            (TypeScript, "f(`${'a'}`)", r#"f(`${"a"}`)"#),
            (TypeScript, "f(/'/)", r#"f(/"/)"#),
            // Property names and dynamic imports
            (TypeScript, "f({ 'k': 1 })", r#"f({ "k": 1 })"#),
            (TypeScript, "import('./m')", r#"import("./m")"#),
        ]
    };

    /// A string whose quotes may change its value, or whose text something reads, keeps its
    /// quotes.
    #[test]
    fn meaningful_quotes_stay_significant() {
        assert_never_equivalent(MEANINGFUL_QUOTES);
    }

    /// Prettier's added semicolons are formatting where automatic semicolon insertion ends the
    /// statement anyway: at the end of the input, before a `}`, or on a line before a word that
    /// cannot go on with it. A statement may move to a line of its own after one written out.
    #[test]
    fn formatter_semicolons_are_formatting() {
        use Language::{JavaScript, Tsx, TypeScript};
        let typescript = (
            indoc! {"
                import { a } from './a'
                import type { B } from './b'
                import './c'
                export { a }
                export * from './c'
                export const X = 1
                const y = f(a) // why
                let z
                z = y + 1
                function g() {
                  if (z) return z
                  else z = 0
                  switch (z) {
                    case 1:
                      z++
                  }
                  return () => { z-- }
                }
                g()"},
            indoc! {"
                import { a } from './a';
                import type { B } from './b';
                import './c';
                export { a };
                export * from './c';
                export const X = 1;
                const y = f(a); // why
                let z;
                z = y + 1;
                function g() {
                  if (z) return z;
                  else z = 0;
                  switch (z) {
                    case 1:
                      z++;
                  }
                  return () => { z--; };
                }
                g();
            "},
        );
        assert_always_equivalent(&[
            (TypeScript, typescript.0, typescript.1),
            (Tsx, typescript.0, typescript.1),
            (
                JavaScript,
                "a = 1; b = 2\n",
                indoc! {"
                    a = 1
                    b = 2
                "},
            ),
            (
                JavaScript,
                indoc! {"
                    a = 1 /* c */
                    b = 2 // d
                "},
                indoc! {"
                    a = 1; /* c */
                    b = 2; // d
                "},
            ),
            (
                JavaScript,
                "function f() { return 1 }\n",
                indoc! {"
                    function f() {
                      return 1;
                    }
                "},
            ),
        ]);
    }

    /// Semicolons automatic semicolon insertion is not proven to supply: before a token on the
    /// same line, a `return` whose operand is on the next line, a semicolon set apart from its
    /// statement, and statements outside the rule.
    const UNPROVEN_SEMICOLONS: &[(Language, &str, &str)] = {
        use Language::{JavaScript, TypeScript};
        &[
            // A token on the same line
            (
                JavaScript,
                "if (a) b(); else c()\n",
                "if (a) b() else c()\n",
            ),
            // A `return` whose operand is on the next line
            (
                JavaScript,
                indoc! {"
                    function f() {
                      return x;
                    }
                "},
                indoc! {"
                    function f() {
                      return
                      x
                    }
                "},
            ),
            // A semicolon set apart from its statement
            (
                JavaScript,
                indoc! {"
                    a = b ;
                    c()
                "},
                indoc! {"
                    a = b
                    c()
                "},
            ),
            (
                JavaScript,
                indoc! {"
                    a = b
                    ;c()
                "},
                indoc! {"
                    a = b
                    c()
                "},
            ),
            // Statements outside the rule
            (
                JavaScript,
                "function f() { throw e; }\n",
                "function f() { throw e }\n",
            ),
            (
                JavaScript,
                "while (a) { break; }\n",
                "while (a) { break }\n",
            ),
            (
                JavaScript,
                "while (a) { continue; }\n",
                "while (a) { continue }\n",
            ),
            (
                JavaScript,
                "function f() { return; }\n",
                "function f() { return }\n",
            ),
            (JavaScript, "while (a) b();\n", "while (a) b()\n"),
            (JavaScript, "var a = 1;\n", "var a = 1\n"),
            (JavaScript, "export default a;\n", "export default a\n"),
            (JavaScript, "a();;\n", "a();\n"),
            (JavaScript, "class A { x = 1; }\n", "class A { x = 1 }\n"),
            (
                TypeScript,
                "interface I { a: string; }\n",
                "interface I { a: string }\n",
            ),
            (TypeScript, "type A = B;\n", "type A = B\n"),
            (
                TypeScript,
                "import x = require('m');\n",
                "import x = require('m')\n",
            ),
        ]
    };

    /// A semicolon stays exact where automatic semicolon insertion is not proven to supply it:
    /// before a token that can go on with the statement, and for statements outside the rule.
    #[test]
    fn unproven_semicolons_stay_significant() {
        use Language::{JavaScript, TypeScript};
        // Tokens on the next line that go on with the statement, and words that may
        for (language, statement, next) in [
            (JavaScript, "a = b", "(c)"),
            (JavaScript, "a = b", "[c]"),
            (JavaScript, "a = b", "`c`"),
            (JavaScript, "a = b", "+c"),
            (JavaScript, "a = b", "-c"),
            (JavaScript, "let n = 12", "/2/g"),
            (JavaScript, "a = b", ".c"),
            (JavaScript, "a = b", "?.c"),
            (JavaScript, "a = b", "++c"),
            (TypeScript, "let a = b", "as"),
            (TypeScript, "let a = b", "of()"),
            (TypeScript, "export { a }", "from()"),
        ] {
            let written = formatdoc! {"
                {statement};
                {next}
            "};
            let supplied = formatdoc! {"
                {statement}
                {next}
            "};
            assert_never_equivalent(&[(language, &written, &supplied)]);
        }
        assert_never_equivalent(UNPROVEN_SEMICOLONS);
    }

    /// A `for` head's semicolons separate its parts and end no statement, so no statement's
    /// semicolon pairs with them; the one after a statement does.
    #[test]
    fn a_for_heads_semicolons_end_no_statement() {
        let source = indoc! {"
            for (let i = 0; i < n; i++) {}
            let m = 1;
        "};
        let parsed = parse(Language::TypeScript, source).unwrap();
        let items: Vec<Item<'_>> = (0..parsed.tokens.len())
            .map(|token| parsed.item(token, source))
            .filter(|item| matches!(item, Item::Text(";") | Item::Terminator))
            .collect();
        assert_eq!(items, [Item::Text(";"), Item::Text(";"), Item::Terminator]);
    }

    #[test]
    fn rust_rewrap_is_equivalent() {
        assert!(equivalent(
            Language::Rust,
            indoc! {"
                fn main() {
                    call(alpha, beta, gamma);
                }
            "},
            indoc! {"
                fn main() {
                    call(
                        alpha,
                        beta,
                        gamma
                    );
                }
            "},
        ));
    }

    #[test]
    fn rust_literals_and_comments_are_verbatim() {
        assert!(!equivalent(
            Language::Rust,
            r#"const S: &str = "a b";"#,
            r#"const S: &str = "a  b";"#
        ));
        assert!(!equivalent(
            Language::Rust,
            indoc! {r##"
                const S: &str = r#"a
                b"#;"##},
            indoc! {r##"
                const S: &str = r#"a
                  b"#;"##}
        ));
        assert!(!equivalent(
            Language::Rust,
            indoc! {"
                // a b
                fn f() {}"},
            indoc! {"
                // a  b
                fn f() {}"}
        ));
        assert!(!equivalent(
            Language::Rust,
            "const C: char = ' ';",
            "const C: char = '\t';"
        ));
        assert!(!equivalent(
            Language::Rust,
            "fn f() { let x = 1; }",
            "fn f() { let x = 2; }"
        ));
    }

    #[test]
    fn parse_errors_are_never_equivalent() {
        assert!(!equivalent(Language::Rust, "fn f( {", "fn f( {"));
    }

    #[test]
    fn markdown_soft_breaks_in_quoted_prose_are_equivalent() {
        assert!(equivalent(
            Language::Markdown,
            indoc! {"
                > Use `--local` for the established workflow.
            "},
            indoc! {"
                > Use `--local` for
                > the established workflow.
            "},
        ));
    }

    /// A break moved to before a parenthesis is formatting for a change since review, but not
    /// for the per-chunk proof, whose results analyses keep; a break before a list marker is
    /// formatting for neither.
    #[test]
    fn markdown_takes_a_break_before_a_parenthesis_only_since_review() {
        let wrapped = indoc! {"
            - Fix: batches have a time budget, the budget of a check
              batch (#1127).
        "};
        let rewrapped = indoc! {"
            - Fix: batches have a time budget, the budget of a check batch
              (#1127).
        "};
        let since_review = |text| since_review_canonical(Language::Markdown, text);
        assert!(!equivalent(Language::Markdown, wrapped, rewrapped));
        assert!(since_review(wrapped).is_some());
        assert_eq!(since_review(wrapped), since_review(rewrapped));
        let item = indoc! {"
            Read the items
            1) first.
        "};
        assert_ne!(
            since_review(item),
            since_review("Read the items 1) first.\n")
        );
    }

    #[test]
    fn markdown_preserves_markup_and_paragraph_boundaries() {
        for (before, after) in [
            (
                indoc! {"
                    The first sentence. The second sentence.
                "},
                indoc! {"
                    The first sentence.

                    The second sentence.
                "},
            ),
            (
                "Read this ---",
                indoc! {"
                Read this
                ---
            "},
            ),
            (
                indoc! {"
                    ```text
                    Keep these words together.
                    ```
                "},
                indoc! {"
                    ```text
                    Keep these words
                    together.
                    ```
                "},
            ),
            ("Use the [guide](before.md)", "Use the [guide](after.md)"),
            (
                indoc! {r#"
                    <span style="white-space: pre">Two words.</span>
                "#},
                indoc! {r#"
                    <span style="white-space: pre">Two
                    words.</span>
                "#},
            ),
        ] {
            assert!(
                !equivalent(Language::Markdown, before, after),
                "{before:?} -> {after:?}"
            );
        }
    }

    #[test]
    fn javascript_return_line_break_is_not_equivalent() {
        assert!(!equivalent(
            Language::JavaScript,
            indoc! {"
                function f() {
                  return isAdmin;
                }
            "},
            indoc! {"
                function f() {
                  return
                  isAdmin;
                }
            "},
        ));
        assert!(equivalent(
            Language::JavaScript,
            indoc! {"
                function f() {
                  return isAdmin;
                }
            "},
            indoc! {"
                function f() {
                    return isAdmin;
                }
            "},
        ));
    }

    #[test]
    fn javascript_template_and_jsx_whitespace_is_significant() {
        assert!(!equivalent(
            Language::JavaScript,
            "const a = `x ${b} y`;",
            "const a = `x  ${b} y`;"
        ));
        // Template literals are compared verbatim, substitutions included.
        assert!(!equivalent(
            Language::JavaScript,
            "const a = `x ${b} y`;",
            "const a = `x ${ b } y`;"
        ));
        assert!(!equivalent(
            Language::Tsx,
            "const a = <p><b>x</b> <i>y</i></p>;",
            "const a = <p><b>x</b><i>y</i></p>;",
        ));
        assert!(equivalent(
            Language::Tsx,
            r#"const a = <p className="c">x</p>;"#,
            r#"const a = <p   className="c">x</p>;"#,
        ));
    }

    #[test]
    fn python_indentation_is_significant_but_bracket_wrapping_is_not() {
        let original = indoc! {"
            if a:
                x()
                y()
        "};
        assert!(!equivalent(
            Language::Python,
            original,
            indoc! {"
                if a:
                    x()
                y()
            "}
        ));
        assert!(!equivalent(
            Language::Python,
            original,
            indoc! {"
                if a:
                  x()
                  y()
            "}
        ));
        assert!(!equivalent(
            Language::Python,
            indoc! {"
                if a:
                    x()
                for i in b:
                    c(i)
            "},
            indoc! {"
                if a:
                    x()
                    for i in b:
                        c(i)
            "}
        ));
        assert!(equivalent(
            Language::Python,
            "f(a, b)\n",
            indoc! {"
                f(
                    a,
                    b)
            "}
        ));
        assert!(!equivalent(
            Language::Python,
            indoc! {r#"
                s = """a
                 b"""
            "#},
            indoc! {r#"
                s = """a
                  b"""
            "#}
        ));
    }

    #[test]
    fn go_json_and_toml_follow_the_same_rules() {
        assert!(!equivalent(
            Language::Go,
            indoc! {"
                package p
                func f() int {
                \treturn 1
                }
            "},
            indoc! {"
                package p
                func f() int {
                \treturn
                \t1
                }
            "}
        ));
        assert!(equivalent(
            Language::Go,
            indoc! {"
                package p
                func f() { g(1, 2) }
            "},
            indoc! {"
                package p
                func f() {
                \tg(1,
                \t\t2)
                }
            "}
        ));
        assert!(equivalent(
            Language::Json,
            r#"{"a": [1, 2]}"#,
            indoc! {r#"
                {
                  "a": [
                    1,
                    2
                  ]
                }"#}
        ));
        assert!(!equivalent(
            Language::Json,
            r#"{"a b": 1}"#,
            r#"{"a  b": 1}"#
        ));
        // A trailing comma is an extra token, not formatting.
        assert!(!equivalent(
            Language::Toml,
            "a = [1, 2]\n",
            indoc! {"
                a = [
                  1,
                  2,
                ]
            "}
        ));
        assert!(!equivalent(
            Language::Toml,
            "\"a b\" = 1\n",
            "\"a  b\" = 1\n"
        ));
        assert!(equivalent(
            Language::Toml,
            "a = [1, 2]\n",
            indoc! {"
                a = [
                  1,
                  2
                ]
            "}
        ));
        assert!(!equivalent(
            Language::Toml,
            "a = \"x y\"\n",
            "a = \"x  y\"\n"
        ));
    }

    /// Lexemes a grammar splits into several tokens must stay contiguous: inserting whitespace
    /// inside one changes or breaks the program.
    #[test]
    fn split_lexemes_are_not_equivalent_with_inserted_whitespace() {
        use Language::{JavaScript, Rust, Tsx};
        let cases = [
            (Rust, "fn f<'a>(x: &'a u8) {}", "fn f<' a>(x: &' a u8) {}"),
            (
                Rust,
                "fn f() { 'outer: loop { break 'outer; } }",
                "fn f() { ' outer: loop { break ' outer; } }",
            ),
            (Rust, "fn f() { m!('a); }", "fn f() { m!(' a); }"),
            (Rust, "fn f() { m!($x); }", "fn f() { m!($ x); }"),
            (Rust, "fn f() { x.0.1; }", "fn f() { x.0. 1; }"),
            (
                Rust,
                "macro_rules! m { ($x:expr) => {}; }",
                "macro_rules! m { ($x: expr) => {}; }",
            ),
            (JavaScript, "x = <a.b/>;", "x = <a. b/>;"),
            (Tsx, "x = <a.b></a.b>;", "x = <a.b></a. b>;"),
        ];
        for (language, before, after) in cases {
            assert!(
                !equivalent(language, before, after),
                "{language:?}: {before:?} vs {after:?}"
            );
        }
        // Ordinary re-wrapping around those constructs stays formatting-only.
        assert!(equivalent(
            Rust,
            "fn f<'a>(x: &'a u8, y: u8) {}",
            indoc! {"
                fn f<'a>(
                    x: &'a u8,
                    y: u8
                ) {}"}
        ));
        assert!(equivalent(
            Rust,
            "fn f() { a.b().c(); }",
            indoc! {"
                fn f() {
                    a.b()
                        .c();
                }"}
        ));
    }
}
