//! Which chunks of a data file a data view shows whole, so approving from it approves only
//! what the reviewer saw there.
//!
//! For JSON, the comparison accounts for every token that differs: one inside an edit's span,
//! the member's key through its value, changed there, and any other belongs to a value both
//! versions have unchanged at the same path, in the same order among the values around it, so
//! the text diff only moved it.
//! So a chunk that changes tokens is shown whole unless one of them lies inside an edit the
//! view hides, a key reorder the reviewer hid, whose kept members carry the order in the text.
//! A chunk that changes no token only lays its text out anew: it is shown whole only where
//! that lies inside a visible edit's span or the whitespace around it, as the indentation of
//! a value moved deeper, so a change of layout elsewhere still needs the text.
//!
//! TOML can say the same data in other words, a dotted key for a header or a trailing comma,
//! which the comparison finds equal, and it has comments, so its rule is the stricter one:
//! a chunk is shown whole only when every byte it changes, token or whitespace, lies inside a
//! visible edit's fragments, or in the whitespace around one with a comma that must part it
//! from its neighbor, and none lies inside a comment or a hidden edit's fragments.
//! A changed stretch on a line with a comment the shown fragments leave out, one that holds or
//! touches a trailing comma, kept or not, or one that holds a carriage return or reaches the
//! end of a version without a final line break, needs the text too, since the view's rows show
//! none of them.
//! A key reorder shows a kept member's fragments only where its text is the same in both
//! versions, since the order alone is what it shows; hidden, it hides every kept member's.
//! The commas are those the parser read as separators, never punctuation inside a string or a
//! comment, and every check runs in time linear in the stretch and the gaps around it.
//!
//! YAML takes TOML's rule, over fragments that hold what makes them what they are: a member's
//! key and `:`, a block sequence element's `-` and a document's markers.
//! Its layout is its structure, so each row counts only the source it renders or accounts for,
//! found once from the reader's fragments, and nothing widens what another row counted.
//! A changed value counts the stretch its row renders, as [`super::rendered`] says, and the
//! line break right after it.
//! An added or removed one counts the same, and in a flow collection a comma the reader
//! confirmed parts it from a neighbor, at either edge on that edge's line, as
//! [`Version::show_entry`] says.
//! A key reorder, whose row names only keys, counts a kept member's fragment where it is
//! spelled alike, and the member's stretch of its line only where that reads the same in both
//! versions, indentation, commas and line break included, as [`Version::owned`] says.
//! A blank line, a re-indented line outside every fragment, or a `---` of a document that does
//! not show whole still needs the text, and so does an empty document's marker, which holds no
//! data its consumers agree on.
//! No formatting proof judges YAML, so a change of whitespace alone counts as any other change
//! does, inside what the rows show, but whitespace that ends a line shows in no row, whatever
//! stretch of the edit script holds it.
//! YAML's parser reports no comments, so a changed stretch on a line with a `#` that may start
//! one needs the text, even inside a fragment, where the `#` may be text of a string.
//!
//! Elsewhere, whitespace the formatting proof cannot judge, such as a changed line ending,
//! always needs the text.

use std::collections::HashMap;
use std::ops::Range;

use super::{Comma, DataEdit, DataFormat, Key, LineStarts, Location, StructuralDiff, Trivia};
use crate::analysis::{Chunk, EditKind};
use crate::view::Side;

/// Both versions of a data file with the spans of a data view's visible and hidden edits in
/// each.
pub(crate) struct Coverage<'s> {
    /// The format the versions were compared in, which picks the rule.
    format: DataFormat,
    /// The old version.
    old: Version<'s>,
    /// The new version.
    new: Version<'s>,
}

/// One version of a data view's file, with the spans its edits take in it.
struct Version<'s> {
    source: &'s str,
    /// The format the version was read in, which says what may part an edit from the values
    /// around it.
    format: DataFormat,
    /// Where each line starts.
    lines: LineStarts,
    /// The visible edits' spans, each widened over what may lie around it, or in YAML the
    /// stretches its rows render or account for, merged and in order.
    shown: Vec<Range<usize>>,
    /// The hidden edits' spans, merged and in order.
    hidden: Vec<Range<usize>>,
    /// The comments and the separating commas, in order: none for JSON.
    trivia: &'s Trivia,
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
        let format = diff.format;
        let mut old_version = Version::new(old, format, &diff.old_trivia);
        let mut new_version = Version::new(new, format, &diff.new_trivia);
        for (index, edit) in diff.edits.iter().enumerate() {
            let shows = visible(index);
            if format == DataFormat::Yaml {
                yaml_edit(edit, shows, &mut old_version, &mut new_version);
                continue;
            }
            let mut add = |side, span| match side {
                Side::Base => old_version.add(span, shows),
                Side::Head => new_version.add(span, shows),
            };
            if format == DataFormat::Json {
                each_span(edit, add);
            } else {
                each_fragment(edit, (old, new), shows, &mut add);
            }
        }
        old_version.finish();
        new_version.finish();
        Self {
            format,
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
        // No formatting proof judges YAML, so its rows show a change of whitespace where it lies
        // inside a fragment, as its positive rule checks, but never whitespace that ends a line,
        // whatever stretch of the edit script holds it.
        let unshown = |(kind, removed, added): &(EditKind, Range<usize>, Range<usize>)| {
            if self.format == DataFormat::Yaml {
                self.old.trails(removed) || self.new.trails(added)
            } else {
                *kind == EditKind::Whitespace
            }
        };
        if stretches().any(|stretch| unshown(&stretch)) {
            return false;
        }
        // A change that reaches the end of a version without a final line break needs the
        // text, even where its stretch there is empty, as when only the other version adds the
        // break after words the text diff kept.
        let unterminated = stretches().any(|(_, removed, added)| {
            self.old.unterminated(&removed) || self.new.unterminated(&added)
        });
        if self.format != DataFormat::Json && unterminated {
            return false;
        }
        if self.format != DataFormat::Json {
            return stretches()
                .all(|(_, removed, added)| self.old.shows(&removed) && self.new.shows(&added));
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

/// Passes `found` each fragment of a TOML `edit`, between the versions `old` and `new`, with
/// the version it is in: each value's, and of a key reorder, while it `shows`, each kept
/// member's whose text is the same in both versions, or, hidden, every kept member's.
fn each_fragment(
    edit: &DataEdit,
    (old, new): (&str, &str),
    shows: bool,
    found: &mut impl FnMut(Side, Range<usize>),
) {
    let mut fragments = |side: Side, fragments: &[Range<usize>]| {
        for fragment in fragments {
            found(side, fragment.clone());
        }
    };
    match edit {
        DataEdit::Add { new: added } => fragments(Side::Head, &added.fragments),
        DataEdit::Remove { old: removed } => fragments(Side::Base, &removed.fragments),
        DataEdit::Replace {
            old: before,
            new: after,
        } => {
            fragments(Side::Base, &before.fragments);
            fragments(Side::Head, &after.fragments);
        }
        DataEdit::KeyOrder {
            old: before,
            new: after,
            ..
        } => {
            let olds: HashMap<&str, &Key> =
                before.iter().map(|key| (key.name.as_str(), key)).collect();
            for new_key in after {
                let Some(old_key) = olds.get(new_key.name.as_str()) else {
                    continue;
                };
                if shows && texts(old, old_key) != texts(new, new_key) {
                    continue;
                }
                fragments(Side::Base, &old_key.fragments);
                fragments(Side::Head, &new_key.fragments);
            }
        }
        // TOML pairs no moves, so no move or split container reaches here.
        DataEdit::Move { .. } | DataEdit::Container { .. } => {}
    }
}

/// Adds what a YAML `edit` shows, while it `shows`, to `old` and `new`, its two versions, each
/// row counting only the source it renders or accounts for; hidden, it hides its fragments.
///
/// - A changed value counts the stretch its row renders on each side, and the line break that
///   ends its last line when it comes right after it.
/// - An added or removed value counts the same on its side, and the flow commas that part it
///   from its neighbors, as [`Version::show_entry`] says.
/// - A key reorder pairs its kept members by key: each counts its fragment where that is
///   spelled alike in both versions, and its stretch of its line, as [`Version::owned`] says,
///   only where that too reads alike, so a swap of intact lines shows whole and one that also
///   re-indents leaves the indentation to the text.
fn yaml_edit(edit: &DataEdit, shows: bool, old: &mut Version<'_>, new: &mut Version<'_>) {
    match edit {
        DataEdit::Replace {
            old: before,
            new: after,
        } => {
            if !shows {
                old.hidden.extend(before.fragments.iter().cloned());
                new.hidden.extend(after.fragments.iter().cloned());
                return;
            }
            let rendered = super::rendered(
                (old.source, &old.lines),
                Some(before),
                (new.source, &new.lines),
                Some(after),
            );
            old.show_rendered(&rendered.old);
            new.show_rendered(&rendered.new);
        }
        DataEdit::Add { new: added } => {
            if !shows {
                new.hidden.extend(added.fragments.iter().cloned());
                return;
            }
            let rendered = super::rendered(
                (old.source, &old.lines),
                None,
                (new.source, &new.lines),
                Some(added),
            );
            new.show_entry(&rendered.new, &added.fragments);
        }
        DataEdit::Remove { old: removed } => {
            if !shows {
                old.hidden.extend(removed.fragments.iter().cloned());
                return;
            }
            let rendered = super::rendered(
                (old.source, &old.lines),
                Some(removed),
                (new.source, &new.lines),
                None,
            );
            old.show_entry(&rendered.old, &removed.fragments);
        }
        DataEdit::KeyOrder {
            old: before,
            new: after,
            ..
        } => {
            let olds: HashMap<&str, &Key> =
                before.iter().map(|key| (key.name.as_str(), key)).collect();
            for new_key in after {
                let Some(old_key) = olds.get(new_key.name.as_str()) else {
                    continue;
                };
                if !shows {
                    old.hidden.extend(old_key.fragments.iter().cloned());
                    new.hidden.extend(new_key.fragments.iter().cloned());
                    continue;
                }
                if texts(old.source, old_key) != texts(new.source, new_key) {
                    continue;
                }
                old.shown.extend(old_key.fragments.iter().cloned());
                new.shown.extend(new_key.fragments.iter().cloned());
                if let ([old_fragment], [new_fragment]) =
                    (old_key.fragments.as_slice(), new_key.fragments.as_slice())
                {
                    let (old_line, new_line) = (old.owned(old_fragment), new.owned(new_fragment));
                    if old.source.get(old_line.clone()) == new.source.get(new_line.clone()) {
                        old.shown.push(old_line);
                        new.shown.push(new_line);
                    }
                }
            }
        }
        // YAML pairs no moves, so no move or split container reaches here.
        DataEdit::Move { .. } | DataEdit::Container { .. } => {}
    }
}

/// The text of each fragment of `key` in `source`, the version it is in.
fn texts<'s>(source: &'s str, key: &Key) -> Vec<&'s str> {
    key.fragments
        .iter()
        .map(|fragment| source.get(fragment.clone()).unwrap_or_default())
        .collect()
}

/// Passes `found` each span `edit` takes, with the version it is in: each value's key through
/// its value, each kept key's of a reorder, and a split container's whole.
fn each_span(edit: &DataEdit, mut found: impl FnMut(Side, Range<usize>)) {
    let member = |location: &Location| {
        let start = location
            .key
            .as_ref()
            .map_or(location.bytes.start, |key| key.start);
        start..location.bytes.end
    };
    match edit {
        DataEdit::Add { new } => found(Side::Head, member(new)),
        DataEdit::Remove { old } => found(Side::Base, member(old)),
        DataEdit::Replace { old, new } | DataEdit::Move { old, new, .. } => {
            found(Side::Base, member(old));
            found(Side::Head, member(new));
        }
        DataEdit::KeyOrder { old, new, .. } => {
            for (side, keys) in [(Side::Base, old), (Side::Head, new)] {
                for key in keys {
                    found(side, key.bytes.start..key.value.end);
                }
            }
        }
        DataEdit::Container {
            side, bytes, key, ..
        } => {
            let start = key.as_ref().map_or(bytes.start, |key| key.start);
            found(*side, start..bytes.end);
        }
    }
}

/// Whether `byte` is whitespace between JSON, TOML or YAML tokens.
fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

impl<'s> Version<'s> {
    fn new(source: &'s str, format: DataFormat, trivia: &'s Trivia) -> Self {
        Self {
            source,
            format,
            lines: LineStarts::of(source),
            shown: Vec::new(),
            hidden: Vec::new(),
            trivia,
        }
    }

    /// Adds `span`, a JSON or TOML edit's, shown when `shows`, a shown one widened over the
    /// whitespace around it, and in TOML over a comma that parts it from the value beside it in
    /// an array or an inline table, with the whitespace past that comma, on each side.
    fn add(&mut self, span: Range<usize>, shows: bool) {
        if !shows {
            self.hidden.push(span);
            return;
        }
        let bytes = self.source.as_bytes();
        let before = |at: usize| {
            at.checked_sub(1)
                .and_then(|before| bytes.get(before))
                .copied()
        };
        let back = |mut start: usize| {
            while before(start).is_some_and(is_space) {
                start -= 1;
            }
            start
        };
        let forward = |mut end: usize| {
            while bytes.get(end).copied().is_some_and(is_space) {
                end += 1;
            }
            end
        };
        let mut start = back(span.start.min(bytes.len()));
        let mut end = forward(span.end.min(bytes.len()));
        if self.format == DataFormat::Toml {
            // A comma before the span parts it from the value before; one after parts it from
            // the value after only when one follows, and is otherwise an optional trailing
            // comma, which no edit shows.
            if let Some(comma) = start.checked_sub(1).and_then(|at| self.comma(at)) {
                start = back(comma.at);
            }
            if self.comma(end).is_some_and(|comma| !comma.trailing) {
                end = forward(end + 1);
            }
        }
        self.shown.push(start..end);
    }

    /// Counts `stretches`, the stretches of a YAML version a row renders, each with the line
    /// break right after it, which ends the row's last line; the line break a row adds to a
    /// stretch that ends without one is no evidence.
    fn show_rendered(&mut self, stretches: &[Range<usize>]) {
        for stretch in stretches {
            let end = self.line_break_after(stretch.end);
            self.shown.push(stretch.start..end);
        }
    }

    /// Counts what an added or removed YAML value shows: `stretches`, the stretches its row
    /// renders, as [`Self::show_rendered`] does, and in a flow collection a comma the reader
    /// confirmed parts it from a neighbor, at either edge of its `fragments` on that edge's line,
    /// with the spaces between.
    ///
    /// A comma after it takes the spaces that part it from the next value on its line, or else
    /// the line break right after the comma.
    /// A comma that ends the line before, right before its line break, counts with that line
    /// break only when the value before it ends on that line and nothing but this value's own
    /// indentation, which its row renders, follows the line break, so `[one,two]` becoming
    /// `[one,\n  three,two]` shows whole, and the same with a blank line before `three`, or with
    /// the comma on a line of its own, does not.
    fn show_entry(&mut self, stretches: &[Range<usize>], fragments: &[Range<usize>]) {
        self.show_rendered(stretches);
        let (Some(first), Some(last)) = (fragments.first(), fragments.last()) else {
            return;
        };
        let bytes = self.source.as_bytes();
        let blank = |byte: &u8| matches!(byte, b' ' | b'\t');
        let mut after = last.end;
        while bytes.get(after).is_some_and(blank) {
            after += 1;
        }
        if self.comma(after).is_some_and(|comma| !comma.trailing) {
            let mut past = after + 1;
            while bytes.get(past).is_some_and(blank) {
                past += 1;
            }
            // The spaces that part the comma from the next value on its line, or else the line
            // break right after the comma; spaces that end the line show in no row.
            let end = match bytes.get(past) {
                Some(b'\n' | b'\r') | None => self.line_break_after(after + 1),
                Some(_) => past,
            };
            self.shown.push(last.end..end);
        }
        let mut before = first.start;
        while before > 0 && bytes.get(before - 1).is_some_and(blank) {
            before -= 1;
        }
        let separating = |at: usize| self.comma(at).filter(|comma| !comma.trailing).copied();
        if let Some(comma) = before.checked_sub(1).and_then(separating) {
            self.shown.push(comma.at..first.start);
        } else if before.checked_sub(1).and_then(|at| bytes.get(at)) == Some(&b'\n')
            && let Some(comma) = before.checked_sub(2).and_then(separating)
            && self.line_start_before(comma.at).is_none()
        {
            self.shown.push(comma.at..before);
        }
    }

    /// The stretch of its line that a YAML member at `fragment` owns: from the start of its line
    /// when only indentation comes before it there, or only indentation and a comma that parts
    /// it from the member before, through the end of `fragment`, a comma that parts it from the
    /// next member on its line with the spaces before that comma, and the line break right
    /// after.
    fn owned(&self, fragment: &Range<usize>) -> Range<usize> {
        let bytes = self.source.as_bytes();
        let blank = |byte: &u8| matches!(byte, b' ' | b'\t');
        let leading = |at: usize| {
            let mut before = at;
            while before > 0 && bytes.get(before - 1).is_some_and(blank) {
                before -= 1;
            }
            before
                .checked_sub(1)
                .and_then(|comma| self.comma(comma))
                .filter(|comma| !comma.trailing)
        };
        let fragment_start = fragment.start.min(bytes.len());
        let start = self
            .line_start_before(fragment_start)
            .or_else(|| leading(fragment_start).and_then(|comma| self.line_start_before(comma.at)))
            .unwrap_or(fragment_start);
        let mut end = fragment.end.min(bytes.len());
        let mut after = end;
        while bytes.get(after).is_some_and(blank) {
            after += 1;
        }
        if self.comma(after).is_some_and(|comma| !comma.trailing) {
            end = after + 1;
        }
        start..self.line_break_after(end)
    }

    /// Where the line that holds byte `at` starts, when only indentation comes before `at` there.
    fn line_start_before(&self, at: usize) -> Option<usize> {
        let bytes = self.source.as_bytes();
        let mut start = at.min(bytes.len());
        while start > 0
            && bytes
                .get(start - 1)
                .is_some_and(|byte| matches!(byte, b' ' | b'\t'))
        {
            start -= 1;
        }
        (start == 0 || bytes.get(start - 1) == Some(&b'\n')).then_some(start)
    }

    /// Past the line break at `at`, when one is there.
    fn line_break_after(&self, at: usize) -> usize {
        if self.source.as_bytes().get(at) == Some(&b'\n') {
            at + 1
        } else {
            at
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
            return Some(self.lines.start(line).unwrap_or(self.source.len()));
        }
        let start = self.lines.start(line)?;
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

    /// Whether `bytes`, a changed stretch of a TOML or YAML version, lies inside one visible
    /// edit's widened span, clear of every comment, every hidden edit's fragments and every
    /// empty YAML document's markers, on lines with no comment the visible spans leave out, or
    /// in YAML with no possible comment at all, and holds or touches nothing the view's rows
    /// show otherwise: a trailing comma, a carriage return, or the end of a version that lacks
    /// a final line break.
    fn shows(&self, bytes: &Range<usize>) -> bool {
        let comments = &self.trivia.comments;
        if overlaps(comments, bytes)
            || overlaps(&self.hidden, bytes)
            || overlaps(&self.trivia.markers, bytes)
        {
            return false;
        }
        if self.touches_trailing_comma(bytes) {
            return false;
        }
        let Some(text) = self
            .source
            .get(bytes.clone())
            .filter(|text| !text.is_empty())
        else {
            return bytes.is_empty();
        };
        if text.contains('\r') || (bytes.end == self.source.len() && !self.source.ends_with('\n')) {
            return false;
        }
        let lines = self.lines_of(bytes);
        let first = comments.partition_point(|comment| comment.end <= lines.start);
        let mut on_lines = comments
            .iter()
            .skip(first)
            .take_while(|comment| comment.start < lines.end);
        // A `#` YAML's parser may have read as text inside a fragment is no comment the view
        // can be sure it shows.
        let unshown = if self.format == DataFormat::Yaml {
            on_lines.next().is_some()
        } else {
            on_lines.any(|comment| {
                covering(&self.shown, comment.start).is_none_or(|span| span.end < comment.end)
            })
        };
        !unshown && self.around(bytes)
    }

    /// Whether `bytes` reaches the end of this version, which lacks a final line break.
    fn unterminated(&self, bytes: &Range<usize>) -> bool {
        bytes.end >= self.source.len() && !self.source.is_empty() && !self.source.ends_with('\n')
    }

    /// Whether `bytes` holds a space or a tab that ends its line: one before a line break, or
    /// one that only spaces and tabs follow to the end of its line or of the version, which no
    /// row shows.
    fn trails(&self, bytes: &Range<usize>) -> bool {
        let source = self.source.as_bytes();
        let Some(text) = source.get(bytes.clone()) else {
            return false;
        };
        let blank = |byte: &u8| matches!(byte, b' ' | b'\t');
        let inside = text
            .windows(2)
            .any(|pair| matches!(pair, [b' ' | b'\t', b'\n' | b'\r']));
        let ends = text.last().is_some_and(blank)
            && source
                .get(bytes.end..)
                .unwrap_or_default()
                .iter()
                .find(|byte| !blank(byte))
                .is_none_or(|byte| matches!(byte, b'\n' | b'\r'));
        inside || ends
    }

    /// Whether `bytes`, a changed stretch, or the point where one was when it is empty, holds
    /// a trailing comma or touches one across whitespace and comments, kept or not: a comma
    /// whose next token closes its array or inline table, which no row shows, so a separator
    /// left trailing by a removal, or one removed or added with an element, needs the text.
    fn touches_trailing_comma(&self, bytes: &Range<usize>) -> bool {
        let source = self.source.as_bytes();
        let commas = &self.trivia.commas;
        let first = commas.partition_point(|comma| comma.at < bytes.start);
        let inside = commas
            .iter()
            .skip(first)
            .take_while(|comma| comma.at < bytes.end)
            .any(|comma| comma.trailing);
        if inside {
            return true;
        }
        let trailing = |at: usize| self.comma(at).is_some_and(|comma| comma.trailing);
        let comments = &self.trivia.comments;
        let mut before = bytes.start;
        loop {
            while before > 0 && source.get(before - 1).copied().is_some_and(is_space) {
                before -= 1;
            }
            let ending = comments.binary_search_by_key(&before, |comment| comment.end);
            match ending.ok().and_then(|index| comments.get(index)) {
                Some(comment) => before = comment.start,
                None => break,
            }
        }
        let mut after = bytes.end;
        loop {
            while source.get(after).copied().is_some_and(is_space) {
                after += 1;
            }
            let starting = comments.binary_search_by_key(&after, |comment| comment.start);
            match starting.ok().and_then(|index| comments.get(index)) {
                Some(comment) => after = comment.end,
                None => break,
            }
        }
        before.checked_sub(1).is_some_and(trailing) || trailing(after)
    }

    /// The comma that separates two values of an array or an inline table at byte `at`, as
    /// the parser read it, never one inside a string or a comment.
    fn comma(&self, at: usize) -> Option<&Comma> {
        let commas = &self.trivia.commas;
        let index = commas.binary_search_by_key(&at, |comma| comma.at).ok()?;
        commas.get(index)
    }

    /// The bytes of the whole lines that hold a byte of `bytes`, which is not empty.
    fn lines_of(&self, bytes: &Range<usize>) -> Range<usize> {
        let first = self.lines.line(bytes.start);
        let after = self
            .lines
            .line(bytes.end.saturating_sub(1).max(bytes.start))
            + 1;
        let start = self.lines.start(first).unwrap_or(0);
        let end = self.lines.start(after).unwrap_or(self.source.len());
        start..end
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
    // Each span folds into the kept one before it while they overlap or touch.
    spans.dedup_by(|next, kept| {
        let joins = next.start <= kept.end;
        if joins {
            kept.end = kept.end.max(next.end);
        }
        joins
    });
}

/// Whether a span of `spans`, in order and apart, shares a byte with `bytes`.
fn overlaps(spans: &[Range<usize>], bytes: &Range<usize>) -> bool {
    let first = spans.partition_point(|span| span.end <= bytes.start);
    spans.get(first).is_some_and(|span| span.start < bytes.end)
}

/// The span of `spans`, merged and in order, that holds `byte`.
fn covering(spans: &[Range<usize>], byte: usize) -> Option<&Range<usize>> {
    let after = spans.partition_point(|span| span.start <= byte);
    spans
        .get(after.checked_sub(1)?)
        .filter(|span| byte < span.end)
}
