//! The words of the paragraph of prose a chunk holds on each side, for its edit script (ADR 6).
//!
//! A chunk whose two sides each hold words of one paragraph and of no other, a paragraph of
//! Markdown or of a group of comments that reads as prose, with the same margin, compares the
//! two paragraphs word by word rather than comment by comment, so a word that only moved across
//! a line break is no change.
//! The paragraphs come from the whole files ([`syntax::paragraphs`]), never from the chunk's
//! lines alone.
//! Their words stand in for the chunk's tokens only in its edit script: whether it changes only
//! whitespace, its proofs and the moves read the file's tokens.

use std::ops::Range;

use super::edits::Key;
use crate::syntax::{self, Paragraph};

/// One side of a chunk as its edit script reads it: its tokens, as bytes of its lines, and the
/// key of the gap before each.
pub(super) struct Tokens<'a> {
    pub tokens: Vec<Range<usize>>,
    pub keys: Vec<Option<Key<'a>>>,
}

/// One side of a chunk among the paragraphs of its file: where its lines are in the file, and
/// the paragraphs, in order.
pub(super) struct Lines<'p> {
    pub bytes: Range<usize>,
    pub paragraphs: &'p [Paragraph],
}

/// Puts the words of the paragraph each side of a chunk holds in place of the tokens of `old`
/// and `new` they lie in, where the two pair: each side holds words of one paragraph and of no
/// other, and cuts none, and the two paragraphs have the same margin, or one has none since it
/// is one line.
/// `comments` says whether they are comments, whose spaces are their text, or Markdown.
pub(super) fn pair_words(
    (old, old_lines): (&mut Tokens<'_>, &Lines<'_>),
    (new, new_lines): (&mut Tokens<'_>, &Lines<'_>),
    comments: bool,
) {
    let (Some(old_held), Some(new_held)) = (held(old_lines), held(new_lines)) else {
        return;
    };
    let margins = (&old_held.paragraph.margin, &new_held.paragraph.margin);
    if let (Some(old_margin), Some(new_margin)) = margins
        && old_margin != new_margin
    {
        return;
    }
    old_held.put(old, &old_lines.bytes, comments);
    new_held.put(new, &new_lines.bytes, comments);
}

/// The words of a paragraph that one side of a chunk holds.
struct Held<'p> {
    paragraph: &'p Paragraph,
    /// Their places among the paragraph's words.
    words: Range<usize>,
}

/// The words of the one paragraph `lines` hold some of, or `None` where they hold none, some of
/// two, or cut a word.
fn held<'p>(lines: &Lines<'p>) -> Option<Held<'p>> {
    let bytes = &lines.bytes;
    let first = lines.paragraphs.partition_point(|paragraph| {
        paragraph
            .words
            .last()
            .is_none_or(|word| word.end <= bytes.start)
    });
    let mut touched = lines
        .paragraphs
        .get(first..)
        .unwrap_or_default()
        .iter()
        .take_while(|paragraph| {
            paragraph
                .words
                .first()
                .is_some_and(|word| word.start < bytes.end)
        });
    let paragraph = touched.next()?;
    if touched.next().is_some() {
        return None;
    }
    let start = paragraph
        .words
        .partition_point(|word| word.end <= bytes.start);
    let end = paragraph
        .words
        .partition_point(|word| word.start < bytes.end);
    let words = paragraph.words.get(start..end).unwrap_or_default();
    let (first, last) = (words.first()?, words.last()?);
    (first.start >= bytes.start && last.end <= bytes.end).then_some(Held {
        paragraph,
        words: start..end,
    })
}

impl Held<'_> {
    /// Puts the held words in place of the tokens of `side`, as bytes of the lines at `bytes`,
    /// that lie between the first and the last, each with the key of the gap before it: none
    /// for the first, whose gap starts outside the paragraph or the lines, and for the others
    /// what separates them in the paragraph, a comment's text or a Markdown soft separator.
    fn put(&self, side: &mut Tokens<'_>, bytes: &Range<usize>, comments: bool) {
        let words = self
            .paragraph
            .words
            .get(self.words.clone())
            .unwrap_or_default();
        let soft = self
            .paragraph
            .soft
            .get(self.words.clone())
            .unwrap_or_default();
        let (Some(first), Some(last)) = (words.first(), words.last()) else {
            return;
        };
        let span = first.start - bytes.start..last.end - bytes.start;
        let from = side.tokens.partition_point(|token| token.end <= span.start);
        let to = side.tokens.partition_point(|token| token.start < span.end);
        let key = |soft: bool| {
            if comments {
                Some(Key::Comment { soft })
            } else {
                soft.then_some(Key::SoftBreak)
            }
        };
        side.tokens.splice(
            from..to,
            words
                .iter()
                .map(|word| word.start - bytes.start..word.end - bytes.start),
        );
        side.keys.splice(
            from..to,
            soft.iter()
                .enumerate()
                .map(|(at, &soft)| if at == 0 { None } else { key(soft) }),
        );
    }
}

/// Whether the lines at `bytes` of a file in `language`, whose leaves are `tokens`, touch a leaf
/// that may hold some of a paragraph, a cheap test before [`syntax::paragraphs`] parses the file.
pub(super) fn touch_prose(
    language: syntax::Language,
    text: &str,
    tokens: &[Range<usize>],
    bytes: &Range<usize>,
) -> bool {
    let first = tokens.partition_point(|token| token.end <= bytes.start);
    tokens
        .get(first..)
        .unwrap_or_default()
        .iter()
        .take_while(|token| token.start < bytes.end)
        .any(|token| syntax::may_be_prose(language, text.get(token.clone()).unwrap_or_default()))
}
