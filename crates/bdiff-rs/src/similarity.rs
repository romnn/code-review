//! How alike two lines are: the indel-normalized Levenshtein ratio of their characters.

use std::collections::HashMap;

use crate::lines::fraction;

/// The most characters on either side that a comparison weighs; anything longer, such as a
/// minified line or a long context joined, is alike only to the same characters.
pub(crate) const MAX_COMPARED_CHARS: usize = 2048;

/// One line's characters prepared to be compared with many others.
///
/// It computes the longest common subsequence bit-parallel (Hyyrö 2004): one bit per
/// character of the pattern, so a comparison costs a pass over the other line per 64
/// characters of this one, and its masks take at most [`MAX_COMPARED_CHARS`] words each.
pub(crate) struct Pattern<'a> {
    chars: &'a [char],
    /// For each character of the pattern, the bits of the positions it is at; none for a
    /// pattern too long to weigh.
    masks: HashMap<char, Vec<u64>>,
    words: usize,
}

impl<'a> Pattern<'a> {
    pub(crate) fn new(chars: &'a [char]) -> Self {
        let words = chars.len().div_ceil(64);
        let mut masks: HashMap<char, Vec<u64>> = HashMap::new();
        let weighed = if chars.len() <= MAX_COMPARED_CHARS {
            chars
        } else {
            &[]
        };
        for (position, &character) in weighed.iter().enumerate() {
            let mask = masks.entry(character).or_insert_with(|| vec![0; words]);
            if let Some(word) = mask.get_mut(position / 64) {
                *word |= 1 << (position % 64);
            }
        }
        Self {
            chars,
            masks,
            words,
        }
    }

    /// The length of the longest common subsequence of the pattern and `text`.
    fn common(&self, text: &[char]) -> usize {
        if self.chars.is_empty() || text.is_empty() {
            return 0;
        }
        // A zero bit marks a pattern position the subsequence so far ends at.
        let mut row = vec![u64::MAX; self.words];
        let none = vec![0; self.words];
        for character in text {
            let mask = self.masks.get(character).unwrap_or(&none);
            let mut carry = false;
            for (word, &matched) in row.iter_mut().zip(mask) {
                let taken = *word & matched;
                let (sum, overflow) = word.overflowing_add(taken);
                let (sum, carried) = sum.overflowing_add(u64::from(carry));
                carry = overflow || carried;
                *word = sum | (*word & !matched);
            }
        }
        let full = self.chars.len() / 64;
        let zeros: usize = row
            .iter()
            .take(full)
            .map(|word| word.count_zeros() as usize)
            .sum();
        let rest = self.chars.len() % 64;
        let last = row.get(full).map_or(0, |word| {
            if rest == 0 {
                0
            } else {
                (!word & ((1 << rest) - 1)).count_ones() as usize
            }
        });
        zeros + last
    }

    /// The ratio of the pattern and `text`: twice their longest common subsequence over their
    /// total length, `1` for two empty lines; where either is longer than
    /// [`MAX_COMPARED_CHARS`], `1` when they are the same and `0` otherwise.
    pub(crate) fn ratio(&self, text: &[char]) -> f64 {
        if self.chars.len() > MAX_COMPARED_CHARS || text.len() > MAX_COMPARED_CHARS {
            return if self.chars == text { 1.0 } else { 0.0 };
        }
        let total = self.chars.len() + text.len();
        if total == 0 {
            return 1.0;
        }
        fraction(2 * self.common(text), total)
    }
}

/// The ratio of `left` and `right`; see [`Pattern::ratio`].
pub(crate) fn ratio(left: &[char], right: &[char]) -> f64 {
    Pattern::new(left).ratio(right)
}

/// The highest ratio two lines of `left` and `right` characters can have.
pub(crate) fn bound(left: usize, right: usize) -> f64 {
    if left + right == 0 {
        return 1.0;
    }
    fraction(2 * left.min(right), left + right)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(text: &str) -> Vec<char> {
        text.chars().collect()
    }

    /// The longest common subsequence by dynamic programming, to check the bit-parallel one.
    fn slow(left: &[char], right: &[char]) -> usize {
        let mut row = vec![0; right.len() + 1];
        for &a in left {
            let mut diagonal = 0;
            for (column, &b) in right.iter().enumerate() {
                let above = row[column + 1];
                row[column + 1] = if a == b {
                    diagonal + 1
                } else {
                    above.max(row[column])
                };
                diagonal = above;
            }
        }
        row[right.len()]
    }

    #[test]
    fn the_ratio_counts_the_common_subsequence_twice() {
        assert!((ratio(&chars("kitten"), &chars("sitting")) - 8.0 / 13.0).abs() < 1e-12);
        assert!((ratio(&chars("same"), &chars("same")) - 1.0).abs() < 1e-12);
        assert!(ratio(&chars("abc"), &chars("xyz")).abs() < 1e-12);
        assert!((ratio(&[], &[]) - 1.0).abs() < 1e-12);
        assert!(ratio(&chars("a"), &[]).abs() < 1e-12);
    }

    /// Patterns longer than a word carry across words, as the dynamic program finds.
    #[test]
    fn long_lines_match_the_dynamic_program() {
        let texts = [
            "let value = compute(first_argument, second_argument, third_argument);",
            "let value = compute(first, second_argument, third_argument, fourth);",
            "the quick brown fox jumps over the lazy dog and then some more text after it",
            "αβγ unicode text that is longer than sixty-four characters for sure, yes it is",
            "",
        ];
        for left in texts {
            for right in texts {
                let (left, right) = (chars(left), chars(right));
                assert_eq!(Pattern::new(&left).common(&right), slow(&left, &right));
            }
        }
    }
}
