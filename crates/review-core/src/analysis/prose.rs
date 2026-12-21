//! The words of the paragraph of prose a chunk holds on each side, for its edit script (ADR 6).
//!
//! A chunk whose two sides each hold words of one paragraph and of no other, the two with the
//! same separator, compares the two paragraphs word by word rather than comment by comment, so a
//! word that only moved across a line break is no change.
//! The paragraphs are those the parse of each whole file found ([`ParsedFile::paragraphs`]),
//! never the chunk's lines alone.
//! Their words stand in for the chunk's tokens only in its edit script: whether it changes only
//! whitespace, its proofs and the moves read the file's tokens.
//!
//! [`ParsedFile::paragraphs`]: crate::syntax::ParsedFile::paragraphs

use std::ops::Range;

use super::edits::Key;
use crate::syntax::{Paragraph, Word};

/// One side of a chunk: where its lines are in its file, the file's paragraphs, and the tokens of
/// its edit script, as bytes of its lines, with the key of the gap before each.
pub(super) struct Side<'s, 'k> {
    pub lines: Range<usize>,
    pub paragraphs: &'s [Paragraph],
    pub tokens: &'s mut Vec<Range<usize>>,
    pub keys: &'s mut Vec<Option<Key<'k>>>,
}

/// Puts the words of the paragraph each side of a chunk holds in place of the tokens they lie
/// in, where each side holds words of one paragraph and of no other, cutting none, and the two
/// paragraphs have the same separator: the same line endings and margins.
/// `comments` says whether the paragraphs are comments, whose spaces are their text, or
/// Markdown.
pub(super) fn pair_words(old: Side<'_, '_>, new: Side<'_, '_>, comments: bool) {
    let (Some((old_paragraph, old_words)), Some((new_paragraph, new_words))) =
        (held(&old), held(&new))
    else {
        return;
    };
    if old_paragraph.separator == new_paragraph.separator {
        old.put(old_words, comments);
        new.put(new_words, comments);
    }
}

/// The paragraph whose words the lines of `side` hold, and those words, where they hold words of
/// one paragraph and of no other and cut none.
fn held<'p>(side: &Side<'p, '_>) -> Option<(&'p Paragraph, &'p [Word])> {
    let lines = &side.lines;
    let first = side.paragraphs.partition_point(|paragraph| {
        paragraph
            .words
            .last()
            .is_none_or(|word| word.bytes.end <= lines.start)
    });
    let mut touched = side
        .paragraphs
        .get(first..)
        .unwrap_or_default()
        .iter()
        .take_while(|paragraph| {
            paragraph
                .words
                .first()
                .is_some_and(|word| word.bytes.start < lines.end)
        });
    let paragraph = touched.next()?;
    if touched.next().is_some() {
        return None;
    }
    let start = paragraph
        .words
        .partition_point(|word| word.bytes.end <= lines.start);
    let end = paragraph
        .words
        .partition_point(|word| word.bytes.start < lines.end);
    let words = paragraph.words.get(start..end).unwrap_or_default();
    let (first, last) = (words.first()?, words.last()?);
    (first.bytes.start >= lines.start && last.bytes.end <= lines.end).then_some((paragraph, words))
}

impl Side<'_, '_> {
    /// Puts `words` in place of the tokens that lie between the first and the last, each with
    /// the key of the gap before it: none for the first, whose gap starts outside the paragraph
    /// or the lines, and for the others what separates them in the paragraph.
    fn put(self, words: &[Word], comments: bool) {
        let (Some(first), Some(last)) = (words.first(), words.last()) else {
            return;
        };
        let at = self.lines.start;
        let span = first.bytes.start - at..last.bytes.end - at;
        let from = self.tokens.partition_point(|token| token.end <= span.start);
        let to = self.tokens.partition_point(|token| token.start < span.end);
        let key = |index: usize, word: &Word| match (index, comments) {
            (0, _) => None,
            (_, true) => Some(Key::Comment { soft: word.soft }),
            (_, false) => word.soft.then_some(Key::SoftBreak),
        };
        self.tokens.splice(
            from..to,
            words
                .iter()
                .map(|word| word.bytes.start - at..word.bytes.end - at),
        );
        self.keys.splice(
            from..to,
            words
                .iter()
                .enumerate()
                .map(|(index, word)| key(index, word)),
        );
    }
}
