//! The words of a line, which marks are narrowed to and lines are compared by: runs of letters,
//! digits and `_`, runs of whitespace, and single other characters.

use std::ops::Range;

/// The most cells an alignment's table may take, so a huge line costs bounded memory and time:
/// past it, words are not aligned.
const MAX_ALIGNMENT_CELLS: usize = 1 << 20;

/// The words of `line` as byte ranges: runs of letters, digits and `_`, runs of whitespace,
/// and single other characters.
pub(super) fn words(line: &str) -> Vec<Range<usize>> {
    #[derive(PartialEq)]
    enum Class {
        Word,
        Space,
        Other,
    }
    let class = |letter: char| {
        if letter.is_alphanumeric() || letter == '_' {
            Class::Word
        } else if letter.is_whitespace() {
            Class::Space
        } else {
            Class::Other
        }
    };
    let mut words: Vec<Range<usize>> = Vec::new();
    let mut last = None;
    for (at, letter) in line.char_indices() {
        let this = class(letter);
        let end = at + letter.len_utf8();
        match (words.last_mut(), &last) {
            (Some(word), Some(previous)) if *previous == this && this != Class::Other => {
                word.end = end;
            }
            _ => words.push(at..end),
        }
        last = Some(this);
    }
    words
}

/// Two positions a longest common subsequence matches, one in each sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Matched {
    pub old: usize,
    pub new: usize,
}

/// The pairs of positions a longest common subsequence of `old` and `new` matches, in order, or
/// `None` when aligning them would take more than [`MAX_ALIGNMENT_CELLS`].
pub(super) fn lcs<T: PartialEq>(old: &[T], new: &[T]) -> Option<Vec<Matched>> {
    let columns = new.len() + 1;
    if (old.len() + 1).saturating_mul(columns) > MAX_ALIGNMENT_CELLS {
        return None;
    }
    // The length of the longest common subsequence of `old[row..]` and `new[column..]`, at
    // `row * columns + column`.
    let mut table = vec![0_usize; (old.len() + 1) * columns];
    let at = |table: &[usize], row: usize, column: usize| {
        table.get(row * columns + column).copied().unwrap_or(0)
    };
    for (row, old_item) in old.iter().enumerate().rev() {
        for (column, new_item) in new.iter().enumerate().rev() {
            let length = if old_item == new_item {
                at(&table, row + 1, column + 1) + 1
            } else {
                at(&table, row + 1, column).max(at(&table, row, column + 1))
            };
            if let Some(cell) = table.get_mut(row * columns + column) {
                *cell = length;
            }
        }
    }
    let (mut row, mut column) = (0, 0);
    let mut matched = Vec::new();
    while let (Some(old_item), Some(new_item)) = (old.get(row), new.get(column)) {
        if old_item == new_item {
            matched.push(Matched {
                old: row,
                new: column,
            });
            row += 1;
            column += 1;
        } else if at(&table, row + 1, column) >= at(&table, row, column + 1) {
            row += 1;
        } else {
            column += 1;
        }
    }
    Some(matched)
}

/// The words of two lines that differ, in the bytes of each.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Differing {
    /// The words of the old line that the new one does not keep.
    pub old: Vec<Range<usize>>,
    /// The words of the new line that the old one did not have.
    pub new: Vec<Range<usize>>,
}

/// The words `old` and `new` do not share, whitespace too, aligned word by word; `None` when
/// they are too long to align.
pub(super) fn differing(old: &str, new: &str) -> Option<Differing> {
    let (old_words, new_words) = (words(old), words(new));
    let texts = |line: &str, words: &[Range<usize>]| -> Vec<String> {
        words
            .iter()
            .map(|word| line.get(word.clone()).unwrap_or_default().to_owned())
            .collect()
    };
    let matched = lcs(&texts(old, &old_words), &texts(new, &new_words))?;
    let unmatched = |words: &[Range<usize>], kept: &mut dyn Iterator<Item = usize>| {
        let mut kept = kept.peekable();
        words
            .iter()
            .enumerate()
            .filter(|(index, _)| kept.next_if_eq(index).is_none())
            .map(|(_, word)| word.clone())
            .collect()
    };
    Some(Differing {
        old: unmatched(&old_words, &mut matched.iter().map(|pair| pair.old)),
        new: unmatched(&new_words, &mut matched.iter().map(|pair| pair.new)),
    })
}

/// The parts of `marks` that lie within `differing`, joined where they touch: what a line marks
/// once its marks are narrowed to the words that differ from the line it pairs with.
pub(super) fn narrow(marks: &[Range<usize>], differing: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut narrowed: Vec<Range<usize>> = Vec::new();
    for mark in marks {
        for word in differing {
            let part = mark.start.max(word.start)..mark.end.min(word.end);
            if part.is_empty() {
                continue;
            }
            match narrowed.last_mut() {
                Some(last) if last.end == part.start => last.end = part.end,
                _ => narrowed.push(part),
            }
        }
    }
    narrowed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Words are runs of letters, digits and `_`, runs of whitespace, and single other
    /// characters.
    #[test]
    fn a_line_splits_into_words() {
        let line = "let  x_1 = (a);";
        let split: Vec<&str> = words(line).into_iter().map(|word| &line[word]).collect();
        assert_eq!(
            split,
            ["let", "  ", "x_1", " ", "=", " ", "(", "a", ")", ";"]
        );
    }

    /// Two lines differ in the words one has and the other does not, whitespace included, and
    /// marks narrow to those words.
    #[test]
    fn marks_narrow_to_the_words_that_differ() {
        let differ = differing("let width = 3;", "let height = 4;").unwrap();
        assert_eq!(differ.old, [4..9, 12..13]);
        assert_eq!(differ.new, [4..10, 13..14]);
        // A mark over the whole statement keeps only the two words that changed.
        assert_eq!(
            narrow(std::slice::from_ref(&(0..15)), &differ.new),
            [4..10, 13..14]
        );
        assert!(lcs(&[0; 2000], &[0; 2000]).is_none());
    }
}
