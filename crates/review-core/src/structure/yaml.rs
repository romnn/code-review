//! Reads one version of a YAML file into the comparison's tree: an ordered list of its
//! documents, each value with the stretch of source that declares it.
//!
//! `saphyr-parser`'s pull parser settles whether a version is valid YAML 1.2 and reports each
//! node as an event with its span, one at a time, so the depth and value bounds stop a deep or
//! large version before the parser reads on.
//! Its spans count characters, which are turned into byte offsets once per version, and they
//! are not all exact: a quoted scalar's span runs on past its closing quote, a flow
//! collection's end may name a trailing comma, a block collection's end names what follows it,
//! and an empty node takes the span of the token after it.
//! So each value's bytes come from what the source says around the events: a scalar's through
//! its closing quote or its last line with content, a flow collection's from its opening
//! bracket through its closing one, and a block collection's from its first entry through the
//! end of its last.
//!
//! Between two things read, the source may hold only whitespace, comments and the indicators
//! the reader expects there: a mapping's `:`, a block sequence's `-`, a flow collection's `,`
//! and a document's markers.
//! Anything else, which the parser reads but the reader does not expect, falls back, so every
//! byte of a version is either inside a value's bytes or one of those.
//!
//! A member's fragment is its key through its value, a block sequence's element starts at its
//! `-`, and a document starts at its `---` and ends with its `...` where it has them, so the
//! fragments hold the punctuation that makes them what they are.
//!
//! The tokens are the tree's own: a mark where each mapping and sequence opens and closes, each
//! key as spelled, and each scalar as spelled together with what it decodes to.
//! A block scalar's text keeps its header, its indentation and its lines, but what it decodes
//! to depends on the indentation of the key it belongs to too, so `|2-` moved deeper with its
//! lines unchanged decodes otherwise, and both must be equal for two scalars to be.
//!
//! Only the subset of YAML whose data is its text reads; an anchor or an alias, a merge key, a
//! tag, a directive, a complex key, a plain key the YAML 1.2 Core schema reads as no string and
//! a repeated key each fall back.

use std::borrow::Cow;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::ops::Range;

use saphyr_parser::{Event, Parser, ScalarStyle, ScanError, Span};

use super::tree::{Document, Member, Shape, Spelled, Value, line_at};
use super::{Comma, DataFormat, Fallback, Limits, Trivia, YamlReason};
use crate::view::Side;

/// The tokens that stand for where a mapping and a sequence open and close.
///
/// No key or scalar token is spelled as one of them: a plain scalar never starts with a
/// bracket, a quoted one starts with its quote and a block one with `|` or `>`.
const OPEN_MAPPING: &str = "{";
const CLOSE_MAPPING: &str = "}";
const OPEN_SEQUENCE: &str = "[";
const CLOSE_SEQUENCE: &str = "]";

/// The byte order mark, which may start a document.
const BOM: char = '\u{feff}';

/// Reads `source`, the `side` version of a file, as a stream of YAML documents within
/// `limits`.
pub(super) fn read<'a>(
    source: &'a str,
    side: Side,
    limits: &Limits,
) -> Result<Document<'a>, Fallback> {
    let mut reader = Reader::new(source, side, limits);
    for event in Parser::new_from_str(source) {
        let (event, span) = event.map_err(|err| reader.scan_error(&err))?;
        match event {
            Event::Nothing | Event::StreamStart => {}
            Event::StreamEnd => break,
            Event::DocumentStart(explicit) => reader.document_start(explicit, span)?,
            Event::DocumentEnd => reader.document_end(span)?,
            // The parser refuses an alias without an anchor before it, which falls back first.
            Event::Alias(_) => {
                return Err(reader.fallback(YamlReason::Unsupported, span.start.line()));
            }
            Event::Scalar(text, style, anchor, tag) => {
                reader.plain_node(anchor, tag.is_some(), span)?;
                reader.scalar(&text, style, span)?;
            }
            Event::SequenceStart(anchor, tag) => {
                reader.plain_node(anchor, tag.is_some(), span)?;
                reader.open(Kind::Sequence, span)?;
            }
            Event::MappingStart(anchor, tag) => {
                reader.plain_node(anchor, tag.is_some(), span)?;
                reader.open(Kind::Mapping, span)?;
            }
            Event::SequenceEnd | Event::MappingEnd => reader.close()?,
        }
    }
    reader.finish()
}

/// The kinds of collection.
#[derive(Debug, Clone, Copy)]
enum Kind {
    Mapping,
    Sequence,
}

/// The state of reading one version.
struct Reader<'s, 'l> {
    source: &'s str,
    side: Side,
    limits: &'l Limits,
    offsets: Offsets<'s>,
    /// The byte after the last thing read: a scalar, a bracket, an indicator or a document
    /// marker.
    cursor: usize,
    /// The collections open now, innermost last.
    frames: Vec<Frame>,
    /// The document being read.
    document: Option<OpenDocument>,
    /// The documents read so far.
    documents: Vec<Value>,
    /// The hash of the stream's tokens read so far.
    hasher: DefaultHasher,
    /// The tokens spelled one after another.
    text: String,
    /// Each token, as byte offsets into [`Self::text`].
    tokens: Vec<Range<usize>>,
    /// How many values were read so far, bounded by [`Limits::values`].
    values: usize,
    /// Every comma that separates the entries of a flow collection, in order.
    commas: Vec<Comma>,
    /// The markers of every empty document, in order.
    markers: Vec<Range<usize>>,
}

/// A collection being read.
struct Frame {
    /// What it has read so far.
    entries: Entries,
    /// Whether brackets delimit it.
    flow: bool,
    /// Where its bytes start: its opening bracket, the `-` of the block sequence entry it is,
    /// or else the start of its first entry, once read.
    start: Option<usize>,
    /// Where its last entry read ends.
    end: usize,
    /// Its first token, as an index into [`Reader::tokens`].
    first_token: usize,
    /// The hash of its tokens read so far.
    hasher: DefaultHasher,
}

/// The entries of a collection being read.
enum Entries {
    Mapping {
        members: Vec<Member>,
        /// The keys read so far, decoded.
        keys: HashSet<String>,
        /// The key read last, while its value is still to come.
        key: Option<PendingKey>,
    },
    Sequence(Vec<Value>),
}

/// A key whose value is still to come.
struct PendingKey {
    name: String,
    bytes: Range<usize>,
}

/// A document being read.
struct OpenDocument {
    /// Its `---`, where it has one.
    marker: Option<Range<usize>>,
    /// Its one node, once read.
    content: Option<Value>,
    /// Whether it has no content: its node is the empty scalar the parser gives a document
    /// without one.
    empty: bool,
}

/// Where the next node goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// A document's content.
    Content,
    /// A mapping's key.
    Key,
    /// A mapping's value.
    Value,
    /// A sequence's entry.
    Entry,
}

impl Frame {
    /// Whether it has read no entry yet.
    fn is_empty(&self) -> bool {
        match &self.entries {
            Entries::Mapping { members, key, .. } => members.is_empty() && key.is_none(),
            Entries::Sequence(elements) => elements.is_empty(),
        }
    }
}

impl<'s, 'l> Reader<'s, 'l> {
    fn new(source: &'s str, side: Side, limits: &'l Limits) -> Self {
        let mut hasher = DefaultHasher::new();
        2_u8.hash(&mut hasher);
        let mut reader = Self {
            source,
            side,
            limits,
            offsets: Offsets::of(source),
            cursor: 0,
            frames: Vec::new(),
            document: None,
            documents: Vec::new(),
            hasher,
            text: String::with_capacity(source.len()),
            tokens: Vec::new(),
            values: 0,
            commas: Vec::new(),
            markers: Vec::new(),
        };
        reader.push_token(OPEN_SEQUENCE);
        reader
    }

    fn fallback(&self, reason: YamlReason, line: usize) -> Fallback {
        Fallback::Yaml {
            side: self.side,
            reason,
            line,
        }
    }

    /// The fallback for a layout the reader does not expect at `byte`.
    fn unsupported(&self, byte: usize) -> Fallback {
        self.fallback(YamlReason::Unsupported, line_at(self.source, byte))
    }

    /// The fallback for the parser's `err`.
    fn scan_error(&self, err: &ScanError) -> Fallback {
        // The parser's scanner bounds flow collections' nesting at 255 levels of its own.
        if err.info() == "recursion limit exceeded" {
            return Fallback::TooDeep {
                side: self.side,
                limit: self.limits.depth.min(usize::from(u8::MAX)),
            };
        }
        self.fallback(YamlReason::Syntax, err.marker().line())
    }

    /// Refuses a node with an anchor or a tag, which the comparison does not read.
    fn plain_node(&self, anchor: usize, tagged: bool, span: Span) -> Result<(), Fallback> {
        let line = span.start.line();
        if anchor != 0 {
            return Err(self.fallback(YamlReason::Anchor, line));
        }
        if tagged {
            return Err(self.fallback(YamlReason::Tag, line));
        }
        Ok(())
    }

    /// Counts one more value against the bound.
    fn count(&mut self) -> Result<(), Fallback> {
        self.values += 1;
        if self.values > self.limits.values {
            return Err(Fallback::TooLarge {
                side: self.side,
                limit: self.limits.values,
            });
        }
        Ok(())
    }

    fn push_token(&mut self, token: &str) {
        let start = self.text.len();
        self.text.push_str(token);
        self.tokens.push(start..self.text.len());
    }

    /// The byte at `at`, if any.
    fn byte(&self, at: usize) -> Option<u8> {
        self.source.as_bytes().get(at).copied()
    }

    /// `span` as byte offsets into the source.
    fn bytes(&self, span: Span) -> Result<Range<usize>, Fallback> {
        let (Some(start), Some(end)) = (
            self.offsets.byte(span.start.index()),
            self.offsets.byte(span.end.index()),
        ) else {
            return Err(self.unsupported(self.cursor));
        };
        Ok(start..end.max(start))
    }

    /// Where the next thing after `at` starts, past whitespace, comments and byte order marks.
    ///
    /// A `#` starts a comment only at the start of a line or after whitespace or a byte order
    /// mark; one right after a token, which the parser may still take for a comment, falls back,
    /// so every comment read here is one that [`possible_comments`] keeps for approval to see.
    fn skip(&self, mut at: usize) -> Result<usize, Fallback> {
        let bytes = self.source.as_bytes();
        while let Some(&byte) = bytes.get(at) {
            match byte {
                b' ' | b'\t' | b'\r' | b'\n' => at += 1,
                b'#' => {
                    let parted = self.source.get(..at).is_some_and(|before| {
                        before.is_empty() || before.ends_with([' ', '\t', '\r', '\n', BOM])
                    });
                    if !parted {
                        return Err(self.unsupported(at));
                    }
                    at = bytes
                        .get(at..)
                        .and_then(|rest| rest.iter().position(|&letter| letter == b'\n'))
                        .map_or(bytes.len(), |line_end| at + line_end);
                }
                _ if self
                    .source
                    .get(at..)
                    .is_some_and(|rest| rest.starts_with(BOM)) =>
                {
                    at += BOM.len_utf8();
                }
                _ => break,
            }
        }
        Ok(at)
    }

    /// Where the next node goes.
    fn slot(&self) -> Slot {
        match self.frames.last().map(|frame| &frame.entries) {
            None => Slot::Content,
            Some(Entries::Mapping { key: None, .. }) => Slot::Key,
            Some(Entries::Mapping { key: Some(_), .. }) => Slot::Value,
            Some(Entries::Sequence(_)) => Slot::Entry,
        }
    }

    /// Reads what comes before a node in its slot, a flow collection's `,`, a mapping value's
    /// `:` or a block sequence entry's `-`, and checks that only whitespace and comments then
    /// lie before the node's `start`, when it has one; returns where a block sequence entry's
    /// `-` is, which its bytes start at.
    fn lead(&mut self, start: Option<usize>) -> Result<Option<usize>, Fallback> {
        let flow = self.frames.last().is_some_and(|frame| frame.flow);
        let mut entry = None;
        match self.slot() {
            Slot::Content => {}
            Slot::Key => {
                self.separate()?;
                let at = self.skip(self.cursor)?;
                // `?` starts an explicit key only before whitespace; `?probe` is a plain key.
                let explicit = self.byte(at) == Some(b'?')
                    && self
                        .byte(at + 1)
                        .is_none_or(|next| matches!(next, b' ' | b'\t' | b'\r' | b'\n'));
                if explicit {
                    return Err(self.fallback(YamlReason::ComplexKey, line_at(self.source, at)));
                }
            }
            Slot::Value => {
                let at = self.skip(self.cursor)?;
                if self.byte(at) == Some(b':') {
                    self.cursor = at + 1;
                }
            }
            Slot::Entry if flow => self.separate()?,
            Slot::Entry => {
                let at = self.skip(self.cursor)?;
                if self.byte(at) != Some(b'-') {
                    return Err(self.unsupported(at));
                }
                entry = Some(at);
                self.cursor = at + 1;
            }
        }
        if let Some(start) = start {
            let at = self.skip(self.cursor)?;
            if at != start {
                return Err(self.unsupported(at));
            }
        }
        Ok(entry)
    }

    /// Reads the `,` before every entry of a flow collection but its first.
    fn separate(&mut self) -> Result<(), Fallback> {
        let Some(frame) = self.frames.last() else {
            return Ok(());
        };
        if !frame.flow || frame.is_empty() {
            return Ok(());
        }
        let at = self.skip(self.cursor)?;
        if self.byte(at) != Some(b',') {
            return Err(self.unsupported(at));
        }
        self.commas.push(Comma {
            at,
            trailing: false,
        });
        self.cursor = at + 1;
        Ok(())
    }

    fn document_start(&mut self, explicit: bool, span: Span) -> Result<(), Fallback> {
        let at = self.skip(self.cursor)?;
        // A directive is the only other thing that may come before a document.
        if self.byte(at) == Some(b'%') {
            return Err(self.fallback(YamlReason::Directive, line_at(self.source, at)));
        }
        if self.document.is_some() || !self.frames.is_empty() {
            return Err(self.unsupported(at));
        }
        let marker = if explicit {
            let marker = self.bytes(span)?;
            if marker.start != at || self.source.get(marker.clone()) != Some("---") {
                return Err(self.unsupported(at));
            }
            self.cursor = marker.end;
            Some(marker)
        } else {
            None
        };
        self.document = Some(OpenDocument {
            marker,
            content: None,
            empty: false,
        });
        Ok(())
    }

    /// Ends the document being read: it runs from its `---` or its content through its `...`
    /// or its content.
    fn document_end(&mut self, span: Span) -> Result<(), Fallback> {
        let Some(OpenDocument {
            marker,
            content: Some(mut content),
            empty,
        }) = self.document.take()
        else {
            return Err(self.unsupported(self.cursor));
        };
        // A document without `...` ends where the next token starts, whose span it takes.
        let end = self.bytes(span)?;
        let explicit = (self.source.get(end.clone()) == Some("...")
            && self.skip(self.cursor)? == end.start)
            .then_some(end);
        if let Some(end) = &explicit {
            self.cursor = end.end;
        }
        let start = marker
            .as_ref()
            .map_or(content.bytes.start, |marker| marker.start);
        let stop = explicit
            .as_ref()
            .map_or(content.bytes.end, |end| end.end)
            .max(content.bytes.end);
        if empty {
            self.markers.extend(marker);
            self.markers.extend(explicit);
        }
        content.bytes = start..stop;
        content.hash.hash(&mut self.hasher);
        self.documents.push(content);
        Ok(())
    }

    fn scalar(&mut self, text: &str, style: ScalarStyle, span: Span) -> Result<(), Fallback> {
        // A plain scalar is empty only where a node is missing, which takes the span of the
        // token after it.
        let empty = style == ScalarStyle::Plain && text.is_empty();
        let spelled = if empty {
            None
        } else {
            Some(self.scalar_bytes(style, span)?)
        };
        let slot = self.slot();
        if slot == Slot::Key {
            return self.key(text, style, spelled, span);
        }
        self.count()?;
        let entry = self.lead(spelled.as_ref().map(|bytes| bytes.start))?;
        let bytes = spelled.unwrap_or(self.cursor..self.cursor);
        self.cursor = bytes.end;
        let first = self.tokens.len();
        let start = self.text.len();
        self.text
            .push_str(self.source.get(bytes.clone()).unwrap_or_default());
        self.text.push('\0');
        self.text.push_str(text);
        self.tokens.push(start..self.text.len());
        let mut hasher = DefaultHasher::new();
        0_u8.hash(&mut hasher);
        self.text.get(start..).unwrap_or_default().hash(&mut hasher);
        if empty
            && slot == Slot::Content
            && let Some(document) = &mut self.document
        {
            document.empty = true;
        }
        self.attach(Value {
            bytes: entry.unwrap_or(bytes.start)..bytes.end,
            tokens: first..self.tokens.len(),
            hash: hasher.finish(),
            spelled: Spelled::Whole,
            shape: Shape::Scalar,
        })
    }

    /// Reads a mapping's key `text`, spelled at `bytes` unless it is empty.
    fn key(
        &mut self,
        text: &str,
        style: ScalarStyle,
        bytes: Option<Range<usize>>,
        span: Span,
    ) -> Result<(), Fallback> {
        let line = span.start.line();
        self.lead(bytes.as_ref().map(|bytes| bytes.start))?;
        if style == ScalarStyle::Plain {
            if text == "<<" {
                return Err(self.fallback(YamlReason::MergeKey, line));
            }
            if !is_string(text) {
                return Err(self.fallback(YamlReason::NonStringKey, line));
            }
        }
        let bytes = bytes.unwrap_or(self.cursor..self.cursor);
        let spelling = self.source.get(bytes.clone()).unwrap_or_default();
        let Some(Frame {
            entries: Entries::Mapping { keys, key, .. },
            start,
            hasher,
            ..
        }) = self.frames.last_mut()
        else {
            return Err(self.unsupported(bytes.start));
        };
        // A repeated key falls back before its member is read, so no member is ever replaced.
        if !keys.insert(text.to_owned()) {
            return Err(self.fallback(YamlReason::DuplicateKey, line));
        }
        *key = Some(PendingKey {
            name: text.to_owned(),
            bytes: bytes.clone(),
        });
        spelling.hash(hasher);
        start.get_or_insert(bytes.start);
        self.push_token(spelling);
        self.cursor = bytes.end;
        Ok(())
    }

    /// The bytes that spell a scalar of `style` the parser reports at `span`: a quoted
    /// scalar through its closing quote, and a block scalar through the end of its last line
    /// with content.
    fn scalar_bytes(&self, style: ScalarStyle, span: Span) -> Result<Range<usize>, Fallback> {
        let reported = self.bytes(span)?;
        let text = self.source.get(reported.clone()).unwrap_or_default();
        let length = match style {
            ScalarStyle::Plain => Some(text.len()),
            ScalarStyle::SingleQuoted => single_quoted_length(text),
            ScalarStyle::DoubleQuoted => double_quoted_length(text),
            ScalarStyle::Literal | ScalarStyle::Folded => Some(block_length(text)),
        };
        match length {
            Some(length) if length > 0 => Ok(reported.start..reported.start + length),
            _ => Err(self.unsupported(reported.start)),
        }
    }

    fn open(&mut self, kind: Kind, span: Span) -> Result<(), Fallback> {
        let line = span.start.line();
        if self.slot() == Slot::Key {
            return Err(self.fallback(YamlReason::ComplexKey, line));
        }
        self.count()?;
        if self.frames.len() >= self.limits.depth {
            return Err(Fallback::TooDeep {
                side: self.side,
                limit: self.limits.depth,
            });
        }
        let at = self.bytes(span)?;
        let (bracket, token, tag) = match kind {
            Kind::Mapping => (b'{', OPEN_MAPPING, 1_u8),
            Kind::Sequence => (b'[', OPEN_SEQUENCE, 2_u8),
        };
        // A flow collection's start spans its bracket; a block collection's, and a flow pair's
        // such as `a: 1` in `[a: 1]`, span nothing, wherever they are.
        let flow = !at.is_empty() && self.byte(at.start) == Some(bracket);
        let entry = self.lead(flow.then_some(at.start))?;
        if flow {
            self.cursor = at.start + 1;
        }
        let mut hasher = DefaultHasher::new();
        tag.hash(&mut hasher);
        let first_token = self.tokens.len();
        self.push_token(token);
        self.frames.push(Frame {
            entries: match kind {
                Kind::Mapping => Entries::Mapping {
                    members: Vec::new(),
                    keys: HashSet::new(),
                    key: None,
                },
                Kind::Sequence => Entries::Sequence(Vec::new()),
            },
            flow,
            start: entry.or(flow.then_some(at.start)),
            end: self.cursor,
            first_token,
            hasher,
        });
        Ok(())
    }

    /// Ends the collection read last: a flow collection at its closing bracket, past a
    /// trailing comma, and a block one with its last entry.
    fn close(&mut self) -> Result<(), Fallback> {
        let Some(mut frame) = self.frames.pop() else {
            return Err(self.unsupported(self.cursor));
        };
        let (closer, token) = match frame.entries {
            Entries::Mapping { .. } => (b'}', CLOSE_MAPPING),
            Entries::Sequence(_) => (b']', CLOSE_SEQUENCE),
        };
        let end = if frame.flow {
            let mut at = self.skip(self.cursor)?;
            if self.byte(at) == Some(b',') {
                self.commas.push(Comma { at, trailing: true });
                at = self.skip(at + 1)?;
            }
            if self.byte(at) != Some(closer) {
                return Err(self.unsupported(at));
            }
            self.cursor = at + 1;
            at + 1
        } else {
            frame.end
        };
        self.push_token(token);
        let shape = match frame.entries {
            Entries::Mapping {
                members, key: None, ..
            } => {
                members.len().hash(&mut frame.hasher);
                Shape::Object(members)
            }
            Entries::Sequence(elements) => {
                elements.len().hash(&mut frame.hasher);
                Shape::Array(elements)
            }
            Entries::Mapping { key: Some(_), .. } => return Err(self.unsupported(end)),
        };
        self.attach(Value {
            bytes: frame.start.unwrap_or(end)..end,
            tokens: frame.first_token..self.tokens.len(),
            hash: frame.hasher.finish(),
            spelled: Spelled::Whole,
            shape,
        })
    }

    /// Puts `value`, read whole, in its slot: its document, or the collection open last.
    fn attach(&mut self, value: Value) -> Result<(), Fallback> {
        let Some(frame) = self.frames.last_mut() else {
            return match &mut self.document {
                Some(OpenDocument { content, .. }) if content.is_none() => {
                    *content = Some(value);
                    Ok(())
                }
                _ => Err(self.unsupported(value.bytes.start)),
            };
        };
        frame.end = value.bytes.end;
        value.hash.hash(&mut frame.hasher);
        match &mut frame.entries {
            Entries::Mapping { members, key, .. } => {
                let Some(PendingKey { name, bytes }) = key.take() else {
                    return Err(self.unsupported(value.bytes.start));
                };
                members.push(Member {
                    key: name,
                    key_bytes: bytes.clone(),
                    declared: bytes,
                    value,
                });
            }
            Entries::Sequence(elements) => {
                frame.start.get_or_insert(value.bytes.start);
                elements.push(value);
            }
        }
        Ok(())
    }

    /// The document read, its stream of documents as its one top-level value.
    fn finish(mut self) -> Result<Document<'s>, Fallback> {
        if self.document.is_some() || !self.frames.is_empty() {
            return Err(self.unsupported(self.source.len()));
        }
        self.push_token(CLOSE_SEQUENCE);
        self.documents.len().hash(&mut self.hasher);
        let root = Value {
            bytes: 0..self.source.len(),
            tokens: 0..self.tokens.len(),
            hash: self.hasher.finish(),
            spelled: Spelled::Whole,
            shape: Shape::Array(self.documents),
        };
        Ok(Document {
            format: DataFormat::Yaml,
            source: self.source,
            text: Cow::Owned(self.text),
            tokens: self.tokens,
            root,
            trivia: Trivia {
                comments: possible_comments(self.source),
                commas: self.commas,
                markers: self.markers,
            },
        })
    }
}

/// Turns the parser's character indices into byte offsets into the source.
struct Offsets<'s> {
    source: &'s str,
    /// The byte offset of every [`Self::STRIDE`]th character, from the first; none for an
    /// ASCII source, whose characters are its bytes.
    checkpoints: Option<Vec<usize>>,
}

impl<'s> Offsets<'s> {
    /// How many characters lie between two checkpoints, which bounds the walk of a lookup.
    const STRIDE: usize = 64;

    fn of(source: &'s str) -> Self {
        let checkpoints = (!source.is_ascii()).then(|| {
            source
                .char_indices()
                .step_by(Self::STRIDE)
                .map(|(byte, _)| byte)
                .collect()
        });
        Self {
            source,
            checkpoints,
        }
    }

    /// The byte offset of the character at `index`, the source's length for the index right
    /// after its last character, or `None` past that.
    fn byte(&self, index: usize) -> Option<usize> {
        let Some(checkpoints) = &self.checkpoints else {
            return (index <= self.source.len()).then_some(index);
        };
        let checkpoint = index / Self::STRIDE;
        let from = match checkpoints.get(checkpoint) {
            Some(&from) => from,
            None if checkpoint == checkpoints.len() => self.source.len(),
            None => return None,
        };
        self.source
            .get(from..)?
            .char_indices()
            .map(|(byte, _)| from + byte)
            .chain([self.source.len()])
            .nth(index % Self::STRIDE)
    }
}

/// The length of the single-quoted scalar `text` starts with, through its closing quote; a
/// doubled quote inside it is one quote.
fn single_quoted_length(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'\'') {
        return None;
    }
    let mut at = 1;
    while let Some(&byte) = bytes.get(at) {
        if byte == b'\'' {
            if bytes.get(at + 1) != Some(&b'\'') {
                return Some(at + 1);
            }
            at += 1;
        }
        at += 1;
    }
    None
}

/// The length of the double-quoted scalar `text` starts with, through its closing quote; a
/// backslash escapes the character after it.
fn double_quoted_length(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut at = 1;
    while let Some(&byte) = bytes.get(at) {
        match byte {
            b'\\' => at += 2,
            b'"' => return Some(at + 1),
            _ => at += 1,
        }
    }
    None
}

/// The length of the block scalar `text` holds, the stretch the parser reports for it, through
/// the end of its last line holding anything but whitespace, its header's when it has none.
///
/// Its fragment ends there, so the line break after that line, and any lines of whitespace
/// alone after it, show in no row, whatever the scalar's chomping and indentation make of them.
/// What the scalar decodes to counts them, and decides with its spelling whether two scalars
/// are equal.
fn block_length(text: &str) -> usize {
    let Some(last) = text.rfind(|letter: char| !matches!(letter, ' ' | '\t' | '\r' | '\n')) else {
        return text.len();
    };
    text.get(last..)
        .and_then(|rest| rest.find(['\r', '\n']))
        .map_or(text.len(), |line_end| last + line_end)
}

/// Whether the plain scalar `text` is a string under the YAML 1.2 Core schema: neither null,
/// a boolean, an integer nor a float.
///
/// So `on`, `yes` and `0x` are strings, and `~`, `true`, `012`, `0o12`, `1e3` and `.inf` are not.
fn is_string(text: &str) -> bool {
    !(is_null(text) || is_bool(text) || is_int(text) || is_float(text))
}

fn is_null(text: &str) -> bool {
    matches!(text, "" | "~" | "null" | "Null" | "NULL")
}

fn is_bool(text: &str) -> bool {
    matches!(text, "true" | "True" | "TRUE" | "false" | "False" | "FALSE")
}

/// Whether `text` is `[-+]?[0-9]+`, `0o[0-7]+` or `0x[0-9a-fA-F]+`.
fn is_int(text: &str) -> bool {
    let all = |digits: &str, digit: fn(&u8) -> bool| {
        !digits.is_empty() && digits.as_bytes().iter().all(digit)
    };
    all(
        text.strip_prefix(['-', '+']).unwrap_or(text),
        u8::is_ascii_digit,
    ) || text
        .strip_prefix("0o")
        .is_some_and(|digits| all(digits, |digit| (b'0'..=b'7').contains(digit)))
        || text
            .strip_prefix("0x")
            .is_some_and(|digits| all(digits, u8::is_ascii_hexdigit))
}

/// Whether `text` is `[-+]?(\.[0-9]+|[0-9]+(\.[0-9]*)?)([eE][-+]?[0-9]+)?`,
/// `[-+]?\.(inf|Inf|INF)` or `\.nan|\.NaN|\.NAN`.
fn is_float(text: &str) -> bool {
    let digits = |part: &str| part.bytes().all(|digit| digit.is_ascii_digit());
    if matches!(text, ".nan" | ".NaN" | ".NAN") {
        return true;
    }
    let unsigned = text.strip_prefix(['-', '+']).unwrap_or(text);
    if matches!(unsigned, ".inf" | ".Inf" | ".INF") {
        return true;
    }
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (unsigned, None),
    };
    let mantissa = match mantissa.split_once('.') {
        Some((whole, fraction)) => {
            digits(whole) && digits(fraction) && !(whole.is_empty() && fraction.is_empty())
        }
        None => !mantissa.is_empty() && digits(mantissa),
    };
    let exponent = exponent.is_none_or(|exponent| {
        let exponent = exponent.strip_prefix(['-', '+']).unwrap_or(exponent);
        !exponent.is_empty() && digits(exponent)
    });
    mantissa && exponent
}

/// Every `#` in `source` that may start a comment, through the end of its line: one at the
/// start of a line, or after whitespace or a character that is not ASCII, such as a byte order
/// mark.
///
/// YAML's parser reports no comments, and a `#` after a space inside a quoted or a block scalar
/// is text, which this cannot tell apart.
fn possible_comments(source: &str) -> Vec<Range<usize>> {
    let bytes = source.as_bytes();
    let mut comments = Vec::new();
    let mut at = 0;
    while let Some(found) = bytes
        .get(at..)
        .and_then(|rest| rest.iter().position(|&byte| byte == b'#'))
    {
        let hash = at + found;
        let starts = hash
            .checked_sub(1)
            .and_then(|before| bytes.get(before))
            .is_none_or(|&before| {
                matches!(before, b' ' | b'\t' | b'\r' | b'\n') || !before.is_ascii()
            });
        if !starts {
            at = hash + 1;
            continue;
        }
        let end = bytes
            .get(hash..)
            .and_then(|rest| rest.iter().position(|&byte| byte == b'\n'))
            .map_or(bytes.len(), |line_end| hash + line_end);
        comments.push(hash..end);
        at = end;
    }
    comments
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;
    use indoc::{formatdoc, indoc};

    use super::super::{DataEdit, Fallback, Key, Limits, Location, YamlReason};
    use super::super::{diff_yaml, diff_yaml_within};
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
        let diff = diff_yaml(old, new)?;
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

    /// The fallback of reading `new` against an empty old version.
    fn fallback(new: &str) -> Option<Fallback> {
        diff_yaml("", new).err()
    }

    /// The YAML fallback for `reason` at `line` of the new version.
    fn at(reason: YamlReason, line: usize) -> Fallback {
        Fallback::Yaml {
            side: Side::Head,
            reason,
            line,
        }
    }

    /// A Kubernetes manifest of three documents.
    const MANIFEST: &str = indoc! {"
        apiVersion: apps/v1
        kind: Deployment
        metadata:
          name: web
        spec:
          replicas: 2
          template:
            spec:
              containers:
                - name: web
                  image: nginx:1.27
        ---
        apiVersion: v1
        kind: Service
        metadata:
          name: web
        ---
        apiVersion: v1
        kind: ConfigMap
        metadata:
          name: web-config
        data:
          LOG_LEVEL: info
    "};

    /// An ingress, a document to add to [`MANIFEST`].
    const INGRESS: &str = indoc! {"
        apiVersion: networking.k8s.io/v1
        kind: Ingress
        metadata:
          name: web
    "};

    /// The deployment, the service and the config map of [`MANIFEST`], each without its `---`.
    fn documents() -> eyre::Result<[&'static str; 3]> {
        let documents: Vec<&str> = MANIFEST.split("---\n").collect();
        <[&str; 3]>::try_from(documents).map_err(|_| eyre::eyre!("three documents"))
    }

    /// A document as it shows after another, with its `---`.
    fn marked(document: &str) -> String {
        formatdoc! {"
            ---
            {}", document.trim_end()}
    }

    /// A value changed in the second of three documents shows only at its path, the documents
    /// left between the equal ones on each side pairing by position.
    #[test]
    fn a_value_changed_in_one_document_shows_at_its_path() -> eyre::Result<()> {
        let [deployment, service, config] = documents()?;
        let renamed = service.replace("name: web", "name: frontend");
        let new = [deployment, renamed.as_str(), config].join("---\n");
        assert_eq!(
            described(MANIFEST, &new)?,
            ["replace /1/metadata/name name: web -> name: frontend"]
        );
        Ok(())
    }

    /// A document added between two others shows whole, with its `---`: the versions leave
    /// different numbers of documents between the equal ones, which pair by no position.
    #[test]
    fn a_document_added_between_two_others_shows_whole() -> eyre::Result<()> {
        let [deployment, service, config] = documents()?;
        let new = [deployment, INGRESS, service, config].join("---\n");
        assert_eq!(
            described(MANIFEST, &new)?,
            [format!("add /1 {}", marked(INGRESS))]
        );
        Ok(())
    }

    /// A manifest whose deployment's replicas change, whose service and config map swap places
    /// and which gains an ingress: the config map aligns, so the versions leave two documents
    /// against one before it and none against two after it, which show whole, each with its
    /// `---`, the swapped service removed where it was and added where it is.
    #[test]
    fn a_reorder_shows_its_unaligned_documents_whole() -> eyre::Result<()> {
        let [deployment, service, config] = documents()?;
        let changed = deployment.replace("replicas: 2", "replicas: 3");
        let new = [changed.as_str(), config, service, INGRESS].join("---\n");
        assert_eq!(
            described(MANIFEST, &new)?,
            [
                format!("remove /0 {}", deployment.trim_end()),
                format!("remove /1 {}", marked(service)),
                format!("add /0 {}", changed.trim_end()),
                format!("add /2 {}", marked(service)),
                format!("add /3 {}", marked(INGRESS)),
            ]
        );
        Ok(())
    }

    /// Two files of one document each compare it by path, with its index first in each path.
    #[test]
    fn one_document_compares_by_path() -> eyre::Result<()> {
        let new = MANIFEST.replace("image: nginx:1.27", "image: nginx:1.28");
        let old = MANIFEST.split("---\n").next().unwrap_or_default();
        let new = new.split("---\n").next().unwrap_or_default();
        assert_eq!(
            described(old, new)?,
            [
                "replace /0/spec/template/spec/containers/0/image image: nginx:1.27 -> image: \
              nginx:1.28"
            ]
        );
        Ok(())
    }

    /// A GitHub workflow's `${{ }}` expressions are plain YAML strings, and `on` is a key: the
    /// workflow reads, and a changed expression shows at its path.
    #[test]
    fn a_github_workflow_reads() -> eyre::Result<()> {
        let old = indoc! {"
            on:
              push:
                branches: [main]
            jobs:
              deploy:
                if: ${{ github.ref == 'refs/heads/main' }}
                runs-on: ubuntu-latest
                steps:
                  - uses: actions/checkout@v4
                  - run: echo ${{ secrets.TOKEN }}
        "};
        let new = old.replace("refs/heads/main", "refs/heads/release");
        assert_eq!(
            described(old, &new)?,
            [
                "replace /0/jobs/deploy/if if: ${{ github.ref == 'refs/heads/main' }} -> if: \
                 ${{ github.ref == 'refs/heads/release' }}"
            ]
        );
        Ok(())
    }

    /// One document holding a sequence is no stream of its elements as documents: the two
    /// differ.
    #[test]
    fn a_sequence_is_no_stream() -> eyre::Result<()> {
        let stream = indoc! {"
            --- a
            --- b
        "};
        assert_eq!(
            described("[a, b]\n", stream)?,
            ["remove /0 [a, b]", "add /0 --- a", "add /1 --- b"]
        );
        Ok(())
    }

    /// A block scalar whose `|2-` header moves deeper with its key, its lines unchanged, decodes
    /// otherwise, so it is a change, though its text from `|` is the same.
    #[test]
    fn a_block_scalar_moved_deeper_is_a_change() -> eyre::Result<()> {
        let old = indoc! {"
            outer:
              script: |2-
                  body
        "};
        let new = indoc! {"
            outer:
                script: |2-
                  body
        "};
        assert_eq!(
            described(old, new)?,
            [indoc! {"
                replace /0/outer/script script: |2-
                      body -> script: |2-
                      body"}]
        );
        Ok(())
    }

    /// Spans count bytes, past characters of several bytes: `é: x`'s value starts at its
    /// fourth character and its fifth byte.
    #[test]
    fn spans_count_bytes() -> eyre::Result<()> {
        let diff = diff_yaml("é: x\n", "é: y\n")?;
        let [DataEdit::Replace { new: after, .. }] = diff.edits.as_slice() else {
            eyre::bail!("expected one replacement, got {:?}", diff.edits);
        };
        assert_eq!(after.bytes, 4..5);
        assert_eq!(after.key, Some(0..2));
        assert_eq!(fragments("é: y\n", after), "é: y");

        // Past the checkpoints of a long line of characters of several bytes.
        let long = "é".repeat(200);
        let old = formatdoc! {"
            {long}: x
            b: 1
        "};
        let new = old.replace("b: 1", "b: 2");
        let diff = diff_yaml(&old, &new)?;
        let [DataEdit::Replace { new: after, .. }] = diff.edits.as_slice() else {
            eyre::bail!("expected one replacement, got {:?}", diff.edits);
        };
        assert_eq!(&new[after.fragments[0].clone()], "b: 2");
        Ok(())
    }

    /// A flow collection's fragment runs from its opening bracket through its closing one,
    /// whitespace and a trailing comma before the next token left out, an empty one included.
    #[test]
    fn flow_collections_reach_their_brackets() -> eyre::Result<()> {
        assert_eq!(
            described(
                "rules: [{allow: []}]\n",
                "rules: [{allow: [], deny: {}}]  \n"
            )?,
            ["add /0/rules/0/deny deny: {}"]
        );
        assert_eq!(
            described("rules: [{allow: []}]\n", "rules: [{allow: []}, {} ]  \n")?,
            ["add /0/rules/1 {}"]
        );
        assert_eq!(
            described("rules: [{allow: []}]\n", "rules: {allow: [ ],}  \n")?,
            ["replace /0/rules rules: [{allow: []}] -> rules: {allow: [ ],}"]
        );
        assert_eq!(
            described(r#"a: ["x"   , 'y']"#, r#"a: ["x"   , 'z']"#)?,
            ["replace /0/a/1 'y' -> 'z'"]
        );
        Ok(())
    }

    /// An indentless sequence ends with its last element, though the parser ends it at the key
    /// after it.
    #[test]
    fn an_indentless_sequence_ends_with_its_last_element() -> eyre::Result<()> {
        let old = indoc! {"
            args:
            - serve
            - --port
            next: 1
        "};
        let new = old.replace(
            indoc! {"
                args:
                - serve
                - --port"},
            "args: serve",
        );
        assert_eq!(
            described(old, &new)?,
            [indoc! {"
                replace /0/args args:
                - serve
                - --port -> args: serve"}]
        );
        let appended = old.replace(
            "- --port\n",
            indoc! {r#"
                - --port
                - "80"
            "#},
        );
        assert_eq!(described(old, &appended)?, [r#"add /0/args/2 - "80""#]);
        Ok(())
    }

    /// A block sequence's element starts at its `-`, a key with an empty value ends at its `:`,
    /// and an empty element is its `-`.
    #[test]
    fn block_fragments_hold_their_indicators() -> eyre::Result<()> {
        let old = indoc! {"
            steps:
              - run: a
            env:
        "};
        let new = indoc! {"
            steps:
              - run: a
              - run: b
                name: B
              -
            env:
              x:
        "};
        assert_eq!(
            described(old, new)?,
            [
                indoc! {"
                    add /0/steps/1 - run: b
                        name: B"},
                "add /0/steps/2 -",
                indoc! {"
                    replace /0/env env: -> env:
                      x:"},
            ]
        );
        Ok(())
    }

    /// Scalars compare by their spelling and by what they decode to: quotes, a Core schema
    /// boolean against a YAML 1.1 one, and a folded scalar against a literal one all count.
    #[test]
    fn scalars_compare_by_spelling() -> eyre::Result<()> {
        let literal = indoc! {"
            a: |
              x
        "}
        .to_owned();
        assert_eq!(
            described("a: x\n", "a: 'x'\n")?,
            ["replace /0/a a: x -> a: 'x'"]
        );
        assert_eq!(
            described("a: true\n", "a: yes\n")?,
            ["replace /0/a a: true -> a: yes"]
        );
        assert_eq!(
            described(&literal, &literal.replace('|', ">"))?,
            [indoc! {"
                replace /0/a a: |
                  x -> a: >
                  x"}]
        );
        assert_eq!(described("a: x  \n", "a:   x\n")?, Vec::<String>::new());
        Ok(())
    }

    /// A mapping's kept keys in another order are one key reorder, as in JSON and TOML.
    #[test]
    fn a_reorder_is_one_key_order_edit() -> eyre::Result<()> {
        assert_eq!(
            described(
                indoc! {"
                    a: 1
                    b: 2
                "},
                indoc! {"
                    b: 2
                    a: 1
                "}
            )?,
            ["order /0 a,b -> b,a"]
        );
        Ok(())
    }

    /// Everything the comparison does not read exactly falls back, naming the version, the
    /// reason and its line; a quoted `<<` and a key the Core schema reads as a string read.
    #[test]
    fn what_the_comparison_does_not_read_falls_back() -> eyre::Result<()> {
        // An anchor, and an alias, which the parser refuses without an anchor before it
        assert_eq!(
            fallback(indoc! {"
                a: 1
                b: &base 1
            "}),
            Some(at(YamlReason::Anchor, 2))
        );
        assert_eq!(fallback("a: *base\n"), Some(at(YamlReason::Syntax, 1)));
        // A merge key, and a quoted `<<`, an ordinary key
        assert_eq!(
            fallback(indoc! {"
                a: 1
                <<: {x: 1}
            "}),
            Some(at(YamlReason::MergeKey, 2))
        );
        assert_eq!(described("\"<<\": 1\n", "\"<<\": 2\n")?.len(), 1);
        // Tags, a Core schema one among them
        assert_eq!(fallback("a: !Ref x\n"), Some(at(YamlReason::Tag, 1)));
        assert_eq!(fallback("a: !!binary aGk=\n"), Some(at(YamlReason::Tag, 1)));
        assert_eq!(fallback("a: !!str 1\n"), Some(at(YamlReason::Tag, 1)));
        // Directives
        assert_eq!(
            fallback(indoc! {"
                %YAML 1.2
                ---
                a: 1
            "}),
            Some(at(YamlReason::Directive, 1))
        );
        assert_eq!(
            fallback(indoc! {"
                a: 1
                ...
                %TAG ! tag:example.com,2026:
                ---
                b: 1
            "}),
            Some(at(YamlReason::Directive, 3))
        );
        // Repeated, complex and non-string keys
        assert_eq!(
            fallback(indoc! {"
                a: 1
                a: 2
            "}),
            Some(at(YamlReason::DuplicateKey, 2))
        );
        let explicit = indoc! {"
            ? a
            : 1
        "};
        assert_eq!(fallback(explicit), Some(at(YamlReason::ComplexKey, 1)));
        assert_eq!(fallback("{? a : 1}\n"), Some(at(YamlReason::ComplexKey, 1)));
        assert_eq!(fallback("[a]: 1\n"), Some(at(YamlReason::ComplexKey, 1)));
        // A `?` that no space follows starts a plain key.
        assert_eq!(
            described("?probe: yes\n", "?probe: no\n")?,
            ["replace /0/?probe ?probe: yes -> ?probe: no"]
        );
        for key in [
            "012", "0o12", "0x1F", "1e3", ".inf", "-.Inf", ".nan", "~", "null", "true",
        ] {
            assert_eq!(
                fallback(&format!("{key}: x\n")),
                Some(at(YamlReason::NonStringKey, 1)),
                "{key}"
            );
        }
        for key in ["on", "yes", "off", "0x", "1_000", "'012'", "1.2.3"] {
            assert_eq!(
                described(&format!("{key}: x\n"), &format!("{key}: y\n"))?.len(),
                1
            );
        }
        // Syntax errors, and a `#` the parser takes for a comment though no space parts it from
        // the token before it, which starts none
        assert_eq!(fallback("a: [1\n"), Some(at(YamlReason::Syntax, 2)));
        let unparted = indoc! {r#"
            config: {"key":# note
              value}
        "#};
        assert_eq!(fallback(unparted), Some(at(YamlReason::Unsupported, 1)));
        assert_eq!(
            Fallback::Yaml {
                side: Side::Base,
                reason: YamlReason::Anchor,
                line: 3
            }
            .to_string(),
            "the old version has a YAML anchor at line 3"
        );
        Ok(())
    }

    /// An empty file and one of comments hold no document; an explicitly empty document still
    /// takes a slot, its marker kept apart.
    #[test]
    fn an_empty_document_takes_a_slot() -> eyre::Result<()> {
        assert_eq!(described("", "# nothing\n")?, Vec::<String>::new());
        let empty = indoc! {"
            a: 1
            ---
        "};
        assert_eq!(described("a: 1\n", empty)?, ["add /1 ---"]);
        let ended = indoc! {"
            ---
            a: 1
            ---
            ...
        "};
        let diff = diff_yaml("a: 1\n", ended)?;
        assert_eq!(diff.new_trivia.markers, [9..12, 13..16]);
        Ok(())
    }

    /// The depth bound refuses a deeply nested block sequence before the parser reads on, and a
    /// deeply nested flow sequence at the parser's own bound, without exhausting the stack.
    #[test]
    fn deep_nesting_falls_back() {
        let limits = Limits {
            depth: 3,
            ..Limits::default()
        };
        let within = |text: &str| diff_yaml_within("", text, &limits).err();
        assert_eq!(within("- - - x\n"), None);
        assert_eq!(
            within("- - - - x\n"),
            Some(Fallback::TooDeep {
                side: Side::Head,
                limit: 3
            })
        );
        let block = format!("{}x\n", "- ".repeat(100_000));
        assert_eq!(
            diff_yaml("", &block).err(),
            Some(Fallback::TooDeep {
                side: Side::Head,
                limit: 256
            })
        );
        let flow = format!("{}{}\n", "[".repeat(100_000), "]".repeat(100_000));
        assert_eq!(
            diff_yaml("", &flow).err(),
            Some(Fallback::TooDeep {
                side: Side::Head,
                limit: 255
            })
        );
        let values = Limits {
            values: 3,
            ..Limits::default()
        };
        assert_eq!(
            diff_yaml_within("", "[1, 2, 3]\n", &values).err(),
            Some(Fallback::TooLarge {
                side: Side::Head,
                limit: 3
            })
        );
    }

    /// Every `#` that may start a comment is kept, through the end of its line; one inside a
    /// plain scalar is not.
    #[test]
    fn possible_comments_are_kept() -> eyre::Result<()> {
        let old = indoc! {"
            # top
            a: b#c # note
            d: 'e # f'
        "};
        let diff = diff_yaml(old, "a: 1\n")?;
        let comments: Vec<&str> = diff
            .old_trivia
            .comments
            .iter()
            .map(|comment| &old[comment.clone()])
            .collect();
        assert_eq!(comments, ["# top", "# note", "# f'"]);
        Ok(())
    }
}
