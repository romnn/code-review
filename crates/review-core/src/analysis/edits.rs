//! The edit script of a chunk: how its removed text becomes its added text, token by token.
//!
//! Tokens are aligned by a diff that ignores whitespace. Whitespace is judged where it stands:
//! - A gap both sides have, before a token both keep or before a run of replaced tokens, is the
//!   same text, or layout when the language's formatting proof gives the two gaps the same key
//!   and no line ending changes, or else a whitespace change of its own. A move's two ends
//!   follow different code, so the gaps before their first tokens are judged by the caller.
//!   Between the words of a paragraph of prose paired with one on the other side, a space and a
//!   soft line break put for each other are layout in Markdown and a rewrap in a comment, whose
//!   other gaps are its text, a change where no line break comes or goes.
//! - Where one side inserts or deletes tokens, it has one gap more than the other. A run of
//!   whole lines is one change from its first line's indentation through its last line's break,
//!   when the line break before it and the indentation after it make up the other side's gap.
//!   Otherwise the other side's gap pairs with the one before the run when they are the same
//!   text, and else with the one after it.
//! - A gap only one side has, beside or inside a run of changed tokens, belongs to the change
//!   unless it breaks a line. A line break there is layout where the proof shows that it means
//!   nothing, and a whitespace change otherwise, as between Python statements or the words of
//!   a comment.
//!   Only the new side's gap shows: one only the old side had shows as nothing, the tokens
//!   around it touching, so it is layout only where they may touch, as next to a bracket.
//! - A change never holds a line break but in a run of whole lines, so a line shown once has
//!   the line ending both versions have: a gap that breaks a line is layout, a rewrap or a
//!   whitespace change.

use std::ops::Range;

use super::{Edit, EditKind};
use crate::syntax::{breaks_free, may_vanish};
use crate::text::diff_tokens;

/// One side of a chunk: its text, its tokens, and for each token the key of the gap before it,
/// where something tells what the gap means.
pub(super) struct ScriptSide<'a> {
    pub text: &'a str,
    pub tokens: &'a [Range<usize>],
    pub keys: &'a [Option<Key<'a>>],
}

/// What tells what the gap before a token means, which the other side's gap may be put for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Key<'a> {
    /// The formatting proof's key: whitespace with the same key as the other side's is layout.
    Proof(&'a [u8]),
    /// Between two words of a paragraph of comments paired with one on the other side: the
    /// comment's text, so a change of it changes the comment, but for a `soft` separator, a
    /// space or a line break with the paragraph's margin, put for another, which is a rewrap.
    Comment { soft: bool },
    /// A space or a soft line break, with the paragraph's continuation, between two words of a
    /// Markdown paragraph paired with one on the other side, which the proof's soft-break rule
    /// takes for a space, so another put for it is layout.
    SoftBreak,
}

impl ScriptSide<'_> {
    fn token(&self, index: usize) -> &str {
        self.tokens
            .get(index)
            .and_then(|token| self.text.get(token.clone()))
            .unwrap_or_default()
    }

    /// Where token `index` starts, or the end of the text past the last token.
    fn start(&self, index: usize) -> usize {
        self.tokens
            .get(index)
            .map_or(self.text.len(), |token| token.start)
    }

    /// Where token `index` ends.
    fn end(&self, index: usize) -> usize {
        self.tokens.get(index).map_or(0, |token| token.end)
    }

    fn key(&self, index: usize) -> Option<Key<'_>> {
        self.keys.get(index).copied().flatten()
    }

    fn get(&self, range: &Range<usize>) -> &str {
        self.text.get(range.clone()).unwrap_or_default()
    }

    /// The tokens of `run` in pieces split where a line breaks between two of them: each
    /// piece's bytes and its first token.
    fn pieces(&self, run: &Range<usize>) -> Vec<(Range<usize>, usize)> {
        let mut pieces: Vec<(Range<usize>, usize)> = Vec::new();
        for index in run.clone() {
            match pieces.last_mut() {
                Some((piece, _)) if !self.get(&(piece.end..self.start(index))).contains('\n') => {
                    piece.end = self.end(index);
                }
                _ => pieces.push((self.start(index)..self.end(index), index)),
            }
        }
        pieces
    }
}

/// How the gap before both sides' first tokens is judged where the two tokens pair.
#[derive(Clone, Copy)]
pub(super) enum FirstGap {
    /// By the two gaps' keys, as any other gap: both gaps start after the same text, as a
    /// chunk's do, which its unchanged lines precede on both sides.
    Keys,
    /// As decided by whoever knows what precedes each side: layout where `true` and the gaps
    /// differ only in whitespace, with no line ending changed.
    /// A move's two ends follow different code, so their first keys say more than the lines
    /// hold and are not compared.
    Equivalent(bool),
}

/// A side of the chunk.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Old,
    New,
}

/// The edit script from `old` to `new`.
pub(super) fn edit_script(
    old: &ScriptSide<'_>,
    new: &ScriptSide<'_>,
    first: FirstGap,
) -> Vec<Edit> {
    // Lines only added or only removed are one change, whitespace and all.
    if old.text.is_empty() || new.text.is_empty() {
        return vec![Edit {
            kind: EditKind::Changed,
            removed: 0..old.text.len(),
            added: 0..new.text.len(),
        }];
    }
    let before: Vec<&str> = (0..old.tokens.len())
        .map(|index| old.token(index))
        .collect();
    let after: Vec<&str> = (0..new.tokens.len())
        .map(|index| new.token(index))
        .collect();
    let mut script = Script {
        old,
        new,
        first,
        edits: Vec::new(),
        old_at: 0,
        new_at: 0,
    };
    let (mut i, mut j) = (0, 0);
    for hunk in diff_tokens(&before, &after) {
        while i < hunk.before.start && j < hunk.after.start {
            script.keep(i, j);
            (i, j) = (i + 1, j + 1);
        }
        script.run(&hunk.before, &hunk.after);
        (i, j) = (hunk.before.end, hunk.after.end);
    }
    while i < before.len() && j < after.len() {
        script.keep(i, j);
        (i, j) = (i + 1, j + 1);
    }
    // What follows the last token, a line ending above all, is never layout: a changed ending
    // or a missing final newline shows.
    let rest = (script.old_at..old.text.len(), script.new_at..new.text.len());
    let kind = if old.get(&rest.0) == new.get(&rest.1) {
        EditKind::Same
    } else {
        EditKind::Whitespace
    };
    script.push(kind, rest.0, rest.1);
    script.edits
}

/// An edit script being built: the steps so far, merged where they are of one kind, and the
/// next byte of each side.
struct Script<'a> {
    old: &'a ScriptSide<'a>,
    new: &'a ScriptSide<'a>,
    first: FirstGap,
    edits: Vec<Edit>,
    old_at: usize,
    new_at: usize,
}

impl<'a> Script<'a> {
    fn side(&self, side: Side) -> &'a ScriptSide<'a> {
        match side {
            Side::Old => self.old,
            Side::New => self.new,
        }
    }

    fn at(&self, side: Side) -> usize {
        match side {
            Side::Old => self.old_at,
            Side::New => self.new_at,
        }
    }

    fn push(&mut self, kind: EditKind, removed: Range<usize>, added: Range<usize>) {
        if removed.is_empty() && added.is_empty() {
            return;
        }
        (self.old_at, self.new_at) = (removed.end, added.end);
        match self.edits.last_mut() {
            Some(last) if last.kind == kind => {
                last.removed.end = removed.end;
                last.added.end = added.end;
            }
            _ => self.edits.push(Edit {
                kind,
                removed,
                added,
            }),
        }
    }

    /// A step of `kind` over the bytes of `side` up to `end`, and nothing of the other side.
    fn push_one(&mut self, side: Side, kind: EditKind, end: usize) {
        let range = self.at(side)..end;
        match side {
            Side::Old => self.push(kind, range, self.new_at..self.new_at),
            Side::New => self.push(kind, self.old_at..self.old_at, range),
        }
    }

    /// Token `i` of the old side and token `j` of the new one, the same text, with the gap
    /// before each.
    fn keep(&mut self, i: usize, j: usize) {
        let (old, new) = (self.old, self.new);
        self.both_gap(old.start(i), new.start(j), self.equivalence(i, j));
        self.push(
            EditKind::Same,
            old.start(i)..old.end(i),
            new.start(j)..new.end(j),
        );
    }

    /// What makes the gap before old token `i` and the one before new token `j` equivalent: the
    /// proof's equal keys, or, for the gaps before both first tokens, `first`; or the two being
    /// soft separators of paired prose, or the text of a comment.
    fn equivalence(&self, i: usize, j: usize) -> Equivalence {
        if let FirstGap::Equivalent(equivalent) = self.first
            && i == 0
            && j == 0
        {
            return if equivalent {
                Equivalence::Proven
            } else {
                Equivalence::None
            };
        }
        match (self.old.key(i), self.new.key(j)) {
            (Some(Key::Comment { soft: true }), Some(Key::Comment { soft: true })) => {
                Equivalence::Soft(EditKind::Rewrap)
            }
            (Some(Key::SoftBreak), Some(Key::SoftBreak)) => Equivalence::Soft(EditKind::Layout),
            (Some(Key::Comment { .. }), _) | (_, Some(Key::Comment { .. })) => Equivalence::Text,
            (Some(Key::Proof(old)), Some(Key::Proof(new))) if old == new => Equivalence::Proven,
            _ => Equivalence::None,
        }
    }

    /// The gap both sides have, up to `old_end` and `new_end`, as [`judged`] by `equivalence`.
    fn both_gap(&mut self, old_end: usize, new_end: usize, equivalence: Equivalence) {
        let (removed, added) = (self.old_at..old_end, self.new_at..new_end);
        let kind = judged(self.old.get(&removed), self.new.get(&added), equivalence);
        self.push(kind, removed, added);
    }

    /// The gap only `side` has, up to `end`, before the token whose gap key is `key`: part of
    /// the change beside it unless it breaks a line, which is layout only where the code means
    /// the same as it shows: the new side's gap as it is, the old side's as nothing.
    /// A line break between words of prose that only one side has moves none the other has, so
    /// it is never a rewrap or layout.
    fn one_gap(&mut self, side: Side, end: usize, key: Option<Key<'_>>) {
        let gap = self.side(side).get(&(self.at(side)..end));
        let free = |key: &[u8]| match side {
            Side::Old => may_vanish(key),
            Side::New => breaks_free(key),
        };
        let kind = if !gap.contains('\n') {
            EditKind::Changed
        } else if let Some(Key::Proof(key)) = key
            && free(key)
        {
            EditKind::Layout
        } else {
            EditKind::Whitespace
        };
        self.push_one(side, kind, end);
    }

    /// A step of `kind` over the bytes of `side` up to `end` and of the other side up to
    /// `other_end`.
    fn push_both(&mut self, kind: EditKind, side: Side, end: usize, other_end: usize) {
        let (old_end, new_end) = match side {
            Side::Old => (end, other_end),
            Side::New => (other_end, end),
        };
        self.push(kind, self.old_at..old_end, self.new_at..new_end);
    }

    /// The pieces of a run of changed tokens on `side`, each after the gap before it.
    fn pieces(&mut self, side: Side, pieces: &[(Range<usize>, usize)]) {
        let tokens = self.side(side);
        for (piece, first) in pieces {
            self.one_gap(side, piece.start, tokens.key(*first));
            self.push_one(side, EditKind::Changed, piece.end);
        }
    }

    /// The old tokens `old_run` replaced by the new tokens `new_run`, one of them possibly empty.
    fn run(&mut self, old_run: &Range<usize>, new_run: &Range<usize>) {
        let (old, new) = (self.old, self.new);
        let (old_pieces, new_pieces) = (old.pieces(old_run), new.pieces(new_run));
        let (side, pieces, other_next) = match (old_pieces.split_first(), new_pieces.split_first())
        {
            (Some(((old_first, _), old_rest)), Some(((new_first, _), new_rest))) => {
                let equivalence = self.equivalence(old_run.start, new_run.start);
                self.both_gap(old_first.start, new_first.start, equivalence);
                self.push(EditKind::Changed, old_first.clone(), new_first.clone());
                self.pieces(Side::Old, old_rest);
                self.pieces(Side::New, new_rest);
                return;
            }
            (None, Some(_)) => (Side::New, new_pieces, old_run.start),
            (Some(_), None) => (Side::Old, old_pieces, new_run.start),
            (None, None) => return,
        };
        // `side` has a gap before the run and one after it where the other side has one: the
        // other's pairs with the gap before when they are the same text, and else with the gap
        // after, which the next kept token or the chunk's end then judges.
        let other = match side {
            Side::Old => Side::New,
            Side::New => Side::Old,
        };
        let other_end = self.side(other).start(other_next);
        let other_gap = self.side(other).get(&(self.at(other)..other_end));
        let (Some((first, _)), Some((last, _))) = (pieces.first(), pieces.last()) else {
            return;
        };
        let tokens = self.side(side);
        let next = match side {
            Side::Old => old_run.end,
            Side::New => new_run.end,
        };
        let lead = tokens.get(&(self.at(side)..first.start));
        let trail = tokens.get(&(last.end..tokens.start(next)));
        // A run of whole lines: it starts a line, after a line break or at the chunk's start, and
        // a line break ends it. The line break before it and the indentation after it are the
        // other side's gap, and the lines between are the change.
        let head = lead.rfind('\n').map_or(0, |at| at + 1);
        if let Some(line_end) = trail.find('\n')
            && (head > 0 || self.at(side) == 0)
            && let rest = trail.get(line_end + 1..).unwrap_or_default()
            && other_gap.len() == head + rest.len()
            && other_gap.starts_with(lead.get(..head).unwrap_or_default())
            && other_gap.ends_with(rest)
        {
            let other_at = self.at(other);
            self.push_both(EditKind::Same, side, self.at(side) + head, other_at + head);
            self.push_one(side, EditKind::Changed, last.end + line_end + 1);
            self.push_both(EditKind::Same, side, tokens.start(next), other_end);
            return;
        }
        if other_gap == lead {
            self.push_both(EditKind::Same, side, first.start, other_end);
            self.push_one(side, EditKind::Changed, first.end);
            self.pieces(side, pieces.get(1..).unwrap_or_default());
            // The gap after the run is this side's alone, unless the chunk ends there.
            if next < tokens.tokens.len() {
                self.one_gap(side, tokens.start(next), tokens.key(next));
            }
        } else {
            self.pieces(side, &pieces);
        }
    }
}

/// What makes two gaps equivalent, so that putting one for the other keeps the code.
#[derive(Clone, Copy)]
enum Equivalence {
    /// Nothing.
    None,
    /// The formatting proof, for gaps of whitespace: layout.
    Proven,
    /// Being both soft separators of paired paragraphs of prose, margins included: a step of
    /// this kind, layout in Markdown and a rewrap in a comment.
    Soft(EditKind),
    /// One of them being a comment's text, which no gap stands for but itself.
    Text,
}

/// How gap `old` became gap `new`, which `equivalence` relates: the same text; a step of the
/// equivalence's kind where the two are soft separators, or layout where the proof shows two
/// gaps of whitespace equivalent, and no line ending changes kind; a whitespace change where a
/// line breaks, since a change never holds a line break; otherwise a change where either is a
/// comment's text or holds more than whitespace, since bytes no token holds are never
/// whitespace to judge, and a whitespace change.
fn judged(old: &str, new: &str, equivalence: Equivalence) -> EditKind {
    let endings = same_endings(old, new);
    let whitespace = old.trim().is_empty() && new.trim().is_empty();
    match equivalence {
        _ if old == new => EditKind::Same,
        Equivalence::Soft(kind) if endings => kind,
        Equivalence::Proven if endings && whitespace => EditKind::Layout,
        _ if old.contains('\n') || new.contains('\n') => EditKind::Whitespace,
        Equivalence::Text => EditKind::Changed,
        _ if !whitespace => EditKind::Changed,
        _ => EditKind::Whitespace,
    }
}

/// Whether no line ending changes between two gaps: one may break a line where the other does
/// not, but a line ending both have stays the same kind.
fn same_endings(old: &str, new: &str) -> bool {
    let endings = |gap: &str| {
        let crlf = gap.matches("\r\n").count();
        (crlf, gap.matches('\n').count() - crlf)
    };
    let ((old_crlf, old_lf), (new_crlf, new_lf)) = (endings(old), endings(new));
    !(old_crlf > 0 && new_lf > 0 || old_lf > 0 && new_crlf > 0)
}
