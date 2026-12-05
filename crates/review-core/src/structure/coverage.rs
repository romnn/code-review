//! Which chunks of a JSON file a data view shows whole, so approving from it approves only
//! what the reviewer saw there.
//!
//! The comparison accounts for every token that differs: one inside an edit's span, the
//! member's key through its value, changed there, and any other belongs to a value both
//! versions have unchanged at the same path, in the same order among the values around it, so
//! the text diff only moved it.
//! So a chunk that changes tokens is shown whole unless one of them lies inside an edit the
//! view hides, such as a key reorder the reviewer hid or a move folded under a summary; a
//! hidden move's spans take in the brackets and keys of the containers it went between, which
//! say in the text which values each holds.
//! A chunk that changes no token only lays its text out anew: it is shown whole only where
//! that lies inside a visible edit's span or the whitespace around it, as the indentation of
//! a value moved deeper, so a change of layout elsewhere still needs the text.
//! Whitespace the formatting proof cannot judge, such as a changed line ending, always needs
//! the text.

use std::ops::Range;

use super::{DataEdit, Holder, Key, Location, StructuralDiff};
use crate::analysis::{Chunk, EditKind};
use crate::view::Side;

/// Both versions of a JSON file with the spans of a data view's visible and hidden edits in
/// each.
pub(crate) struct Coverage<'s> {
    /// The old version.
    old: Version<'s>,
    /// The new version.
    new: Version<'s>,
}

/// One version of a data view's file, with the spans its edits take in it.
struct Version<'s> {
    source: &'s str,
    /// Where each line starts.
    lines: Vec<usize>,
    /// The visible edits' spans, each widened over the whitespace around it, merged and in
    /// order.
    shown: Vec<Range<usize>>,
    /// The hidden edits' spans, merged and in order.
    hidden: Vec<Range<usize>>,
}

impl<'s> Coverage<'s> {
    /// The coverage of `diff`, the comparison of `old` with `new`, whose edits at the indices
    /// `visible` accepts show and whose others are hidden.
    pub(crate) fn new(
        old: &'s str,
        new: &'s str,
        diff: &'s StructuralDiff,
        visible: &dyn Fn(usize) -> bool,
    ) -> Self {
        let mut old_version = Version::new(old);
        let mut new_version = Version::new(new);
        for (index, edit) in diff.edits.iter().enumerate() {
            let shows = visible(index);
            let (mut old_spans, mut new_spans) = spans(edit);
            // A hidden move hides which values its containers hold too, which their brackets
            // and keys say in the text.
            if !shows
                && let DataEdit::Move {
                    old_container,
                    new_container,
                    ..
                } = edit
            {
                old_spans.extend(edges(old_container));
                new_spans.extend(edges(new_container));
            }
            old_version.add(old_spans, shows);
            new_version.add(new_spans, shows);
        }
        old_version.finish();
        new_version.finish();
        Self {
            old: old_version,
            new: new_version,
        }
    }

    /// Whether the data view shows every change of `chunk` whole.
    pub(crate) fn shows(&self, chunk: &Chunk) -> bool {
        let (Some(old_at), Some(new_at)) = (
            self.old.at(chunk.old.start, &chunk.removed),
            self.new.at(chunk.new.start, &chunk.added),
        ) else {
            return false;
        };
        let stretches = || {
            chunk
                .edits
                .iter()
                .filter(|edit| edit.kind != EditKind::Same)
                .map(|edit| {
                    let removed = old_at + edit.removed.start..old_at + edit.removed.end;
                    let added = new_at + edit.added.start..new_at + edit.added.end;
                    (edit.kind, removed, added)
                })
        };
        if stretches().any(|(kind, ..)| kind == EditKind::Whitespace) {
            return false;
        }
        let tokens = stretches().any(|(kind, removed, added)| {
            kind == EditKind::Changed
                && (self.old.has_tokens(&removed) || self.new.has_tokens(&added))
        });
        if tokens {
            stretches().all(|(_, removed, added)| {
                !self.old.hides_tokens(&removed) && !self.new.hides_tokens(&added)
            })
        } else {
            stretches()
                .all(|(_, removed, added)| self.old.around(&removed) && self.new.around(&added))
        }
    }
}

/// The spans `edit` takes in the old version and in the new one: each value's key through its
/// value, each kept key's of a reorder, and a split container's whole.
fn spans(edit: &DataEdit) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let member = |location: &Location| {
        let start = location
            .key
            .as_ref()
            .map_or(location.bytes.start, |key| key.start);
        start..location.bytes.end
    };
    match edit {
        DataEdit::Add { new } => (Vec::new(), vec![member(new)]),
        DataEdit::Remove { old } => (vec![member(old)], Vec::new()),
        DataEdit::Replace { old, new } | DataEdit::Move { old, new, .. } => {
            (vec![member(old)], vec![member(new)])
        }
        DataEdit::KeyOrder { old, new, .. } => {
            let members = |keys: &[Key]| {
                keys.iter()
                    .map(|key| key.bytes.start..key.value.end)
                    .collect()
            };
            (members(old), members(new))
        }
        DataEdit::Container {
            side, bytes, key, ..
        } => {
            let start = key.as_ref().map_or(bytes.start, |key| key.start);
            let whole: Vec<Range<usize>> = std::iter::once(start..bytes.end).collect();
            match side {
                Side::Base => (whole, Vec::new()),
                Side::Head => (Vec::new(), whole),
            }
        }
    }
}

/// The brackets and the key of `holder`, the object or array a moved value is in.
fn edges(holder: &Holder) -> Vec<Range<usize>> {
    let Range { start, end } = holder.bytes;
    [start..start + 1, end.saturating_sub(1)..end]
        .into_iter()
        .chain(holder.key.clone())
        .collect()
}

/// Whether `byte` is whitespace between JSON tokens.
fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

impl<'s> Version<'s> {
    fn new(source: &'s str) -> Self {
        let lines = std::iter::once(0)
            .chain(source.match_indices('\n').map(|(at, _)| at + 1))
            .collect();
        Self {
            source,
            lines,
            shown: Vec::new(),
            hidden: Vec::new(),
        }
    }

    /// Adds `spans`, shown when `shows`, the shown ones widened over the whitespace around
    /// them.
    fn add(&mut self, spans: Vec<Range<usize>>, shows: bool) {
        if !shows {
            self.hidden.extend(spans);
            return;
        }
        let bytes = self.source.as_bytes();
        for span in spans {
            let mut start = span.start.min(bytes.len());
            while start > 0 && bytes.get(start - 1).copied().is_some_and(is_space) {
                start -= 1;
            }
            let mut end = span.end.min(bytes.len());
            while bytes.get(end).copied().is_some_and(is_space) {
                end += 1;
            }
            self.shown.push(start..end);
        }
    }

    /// Sorts and merges the spans, so each lookup is one binary search.
    fn finish(&mut self) {
        merge(&mut self.shown);
        merge(&mut self.hidden);
    }

    /// Where the lines of `text` start in this version, when they are its lines from `line` on.
    fn at(&self, line: usize, text: &str) -> Option<usize> {
        if text.is_empty() {
            // Nothing of this version changes: no stretch of it is looked at.
            return Some(self.lines.get(line).copied().unwrap_or(self.source.len()));
        }
        let start = *self.lines.get(line)?;
        (self.source.get(start..start + text.len())? == text).then_some(start)
    }

    /// Whether `bytes` holds a byte of a token.
    fn has_tokens(&self, bytes: &Range<usize>) -> bool {
        self.source
            .as_bytes()
            .get(bytes.clone())
            .is_some_and(|text| text.iter().any(|&byte| !is_space(byte)))
    }

    /// Whether `bytes`, whitespace, lies inside a visible edit's span or the whitespace around
    /// it.
    fn around(&self, bytes: &Range<usize>) -> bool {
        bytes.is_empty()
            || covering(&self.shown, bytes.start).is_some_and(|span| bytes.end <= span.end)
    }

    /// Whether a token byte of `bytes` lies inside a hidden edit's span.
    fn hides_tokens(&self, bytes: &Range<usize>) -> bool {
        let first = self.hidden.partition_point(|span| span.end <= bytes.start);
        self.hidden
            .iter()
            .skip(first)
            .take_while(|span| span.start < bytes.end)
            .any(|span| {
                let inside = span.start.max(bytes.start)..span.end.min(bytes.end);
                self.has_tokens(&inside)
            })
    }
}

/// Sorts `spans` and merges those that overlap or touch.
fn merge(spans: &mut Vec<Range<usize>>) {
    spans.retain(|span| !span.is_empty());
    spans.sort_by_key(|span| span.start);
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(spans.len());
    for span in spans.drain(..) {
        match merged.last_mut() {
            Some(last) if span.start <= last.end => last.end = last.end.max(span.end),
            _ => merged.push(span),
        }
    }
    *spans = merged;
}

/// The span of `spans`, merged and in order, that holds `byte`.
fn covering(spans: &[Range<usize>], byte: usize) -> Option<&Range<usize>> {
    let after = spans.partition_point(|span| span.start <= byte);
    spans
        .get(after.checked_sub(1)?)
        .filter(|span| byte < span.end)
}
