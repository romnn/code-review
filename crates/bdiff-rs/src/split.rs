//! Lines split into several, or several merged into one, with nothing else changed.

use crate::lines::{Line, MAX_HUNK_PAIRS, Taken, Texts};
use crate::script::Action;

/// Finds the splits within each hunk of at most [`MAX_HUNK_PAIRS`] pairs of lines, then the
/// merges, and takes their lines.
///
/// A removed line splits into the consecutive added lines whose code, joined, is its code; blank
/// lines between them belong to the split but are not counted.
/// The comparison ignores the whitespace around each piece, so a piece may be re-indented.
pub(crate) fn find(texts: &Texts<'_>, taken: &mut Taken) -> Vec<Action> {
    let max = texts.config.max_split_lines;
    let mut actions = Vec::new();
    for hunk in &texts.hunks {
        if hunk.left.len().saturating_mul(hunk.right.len()) > MAX_HUNK_PAIRS {
            continue;
        }
        for left in hunk.left.clone() {
            let Some(line) = texts.left(left).filter(|line| !line.code.is_empty()) else {
                continue;
            };
            let found = hunk.right.clone().find_map(|start| {
                let pieces = start..hunk.right.end;
                joined(line, &texts.right, pieces, &taken.right, max)
            });
            if let Some(right) = found {
                take(&mut taken.left, left..left + 1);
                take(&mut taken.right, right.clone());
                actions.push(Action::Split { left, right });
            }
        }
        for right in hunk.right.clone() {
            if taken.right(right) {
                continue;
            }
            let Some(line) = texts.right(right).filter(|line| !line.code.is_empty()) else {
                continue;
            };
            let found = hunk.left.clone().find_map(|start| {
                let pieces = start..hunk.left.end;
                joined(line, &texts.left, pieces, &taken.left, max)
            });
            if let Some(left) = found {
                take(&mut taken.left, left.clone());
                take(&mut taken.right, right..right + 1);
                actions.push(Action::Merge { left, right });
            }
        }
    }
    actions
}

/// The lines of `lines` from the start of `pieces` on whose code, joined, is `one`'s code: at
/// least two lines of code and at most `max`, starting with one, none of them taken.
fn joined(
    one: &Line<'_>,
    lines: &[Line<'_>],
    pieces: std::ops::Range<usize>,
    taken: &[bool],
    max: usize,
) -> Option<std::ops::Range<usize>> {
    let start = pieces.start;
    if lines.get(start).is_none_or(|line| line.code.is_empty()) {
        return None;
    }
    let mut rest = one.code;
    let mut count = 0;
    for index in pieces {
        if taken.get(index).copied().unwrap_or(true) {
            return None;
        }
        let piece = lines.get(index)?.code;
        if piece.is_empty() {
            continue;
        }
        count += 1;
        if count > max {
            return None;
        }
        if rest == piece {
            return (count >= 2).then_some(start..index + 1);
        }
        rest = rest.strip_prefix(piece)?.trim_start();
    }
    None
}

fn take(taken: &mut [bool], lines: std::ops::Range<usize>) {
    for line in lines {
        if let Some(slot) = taken.get_mut(line) {
            *slot = true;
        }
    }
}
