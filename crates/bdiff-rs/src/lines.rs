//! The lines of both versions, and the histogram diff that BDiff starts from.

use std::hash::Hash;
use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput, TokenSource};

use crate::Config;

/// One line of a version.
pub(crate) struct Line<'a> {
    /// Its code: its text without the whitespace around it.
    pub code: &'a str,
    /// The characters of its code, which similarity compares.
    pub chars: Vec<char>,
    /// The width of its leading whitespace, a tab counting to the next tab stop.
    pub indent: usize,
    /// Whether it counts toward a block's size: it holds a letter or a digit, so it is neither
    /// blank nor a lone bracket such as `{`.
    pub counts: bool,
}

impl<'a> Line<'a> {
    fn new(text: &'a str, tab_width: usize) -> Self {
        let code = text.trim();
        let mut indent = 0;
        for character in text
            .chars()
            .take_while(|character| character.is_whitespace())
        {
            indent = if character == '\t' {
                (indent / tab_width.max(1) + 1) * tab_width.max(1)
            } else {
                indent + 1
            };
        }
        Self {
            code,
            chars: code.chars().collect(),
            indent,
            counts: code.chars().any(char::is_alphanumeric),
        }
    }
}

/// A maximal run of lines the histogram diff removes and adds.
pub(crate) struct Hunk {
    pub left: Range<usize>,
    pub right: Range<usize>,
}

/// Both versions, the histogram diff between them, and the configuration that weighs them.
pub(crate) struct Texts<'a> {
    pub left: Vec<Line<'a>>,
    pub right: Vec<Line<'a>>,
    pub hunks: Vec<Hunk>,
    /// For each left line, whether the diff removes it.
    pub removed: Vec<bool>,
    /// For each right line, whether the diff adds it.
    pub added: Vec<bool>,
    /// For each left line, its place on the diff's one axis, where each unchanged line takes a
    /// place and each hunk as many as the longer of its sides.
    pub left_place: Vec<usize>,
    /// For each right line, its place on the diff's one axis.
    pub right_place: Vec<usize>,
    pub config: &'a Config,
}

impl<'a> Texts<'a> {
    pub(crate) fn new(left: &[&'a str], right: &[&'a str], config: &'a Config) -> Self {
        let input = InternedInput::new(Tokens(left), Tokens(right));
        let mut diff = Diff::compute(Algorithm::Histogram, &input);
        diff.postprocess_lines(&input);
        let hunks: Vec<Hunk> = diff
            .hunks()
            .map(|hunk| Hunk {
                left: hunk.before.start as usize..hunk.before.end as usize,
                right: hunk.after.start as usize..hunk.after.end as usize,
            })
            .collect();
        let mut removed = vec![false; left.len()];
        let mut added = vec![false; right.len()];
        let mut left_place = vec![0; left.len()];
        let mut right_place = vec![0; right.len()];
        let (mut old, mut new, mut place) = (0, 0, 0);
        // Each hunk, then the end of both versions, after the unchanged lines before it.
        let end = Hunk {
            left: left.len()..left.len(),
            right: right.len()..right.len(),
        };
        for hunk in hunks.iter().chain([&end]) {
            while old < hunk.left.start {
                set(&mut left_place, old, place);
                set(&mut right_place, new, place);
                (old, new, place) = (old + 1, new + 1, place + 1);
            }
            for (offset, line) in hunk.left.clone().enumerate() {
                set(&mut removed, line, true);
                set(&mut left_place, line, place + offset);
            }
            for (offset, line) in hunk.right.clone().enumerate() {
                set(&mut added, line, true);
                set(&mut right_place, line, place + offset);
            }
            (old, new) = (hunk.left.end, hunk.right.end);
            place += hunk.left.len().max(hunk.right.len());
        }
        Self {
            left: left
                .iter()
                .map(|text| Line::new(text, config.tab_width))
                .collect(),
            right: right
                .iter()
                .map(|text| Line::new(text, config.tab_width))
                .collect(),
            hunks,
            removed,
            added,
            left_place,
            right_place,
            config,
        }
    }

    pub(crate) fn left(&self, line: usize) -> Option<&Line<'a>> {
        self.left.get(line)
    }

    pub(crate) fn right(&self, line: usize) -> Option<&Line<'a>> {
        self.right.get(line)
    }

    /// How far apart left line `left` and right line `right` are on the diff's one axis.
    pub(crate) fn distance(&self, left: usize, right: usize) -> usize {
        let left = self.left_place.get(left).copied().unwrap_or_default();
        let right = self.right_place.get(right).copied().unwrap_or_default();
        left.abs_diff(right)
    }

    /// How much deeper right line `right` is indented than left line `left`, in columns.
    pub(crate) fn shift(&self, left: usize, right: usize) -> isize {
        let indent = |line: Option<&Line<'_>>| {
            isize::try_from(line.map_or(0, |line| line.indent)).unwrap_or(isize::MAX)
        };
        indent(self.right(right)) - indent(self.left(left))
    }
}

/// The lines a split or merge took, which no other action explains.
pub(crate) struct Taken {
    pub left: Vec<bool>,
    pub right: Vec<bool>,
}

impl Taken {
    pub(crate) fn new(texts: &Texts<'_>) -> Self {
        Self {
            left: vec![false; texts.left.len()],
            right: vec![false; texts.right.len()],
        }
    }

    pub(crate) fn left(&self, line: usize) -> bool {
        self.left.get(line).copied().unwrap_or(true)
    }

    pub(crate) fn right(&self, line: usize) -> bool {
        self.right.get(line).copied().unwrap_or(true)
    }
}

/// The lines of one version as the diff's tokens.
struct Tokens<'a, T>(&'a [T]);

impl<'a, T: Copy + Hash + Eq> TokenSource for Tokens<'a, T> {
    type Token = T;
    type Tokenizer = std::iter::Copied<std::slice::Iter<'a, T>>;

    fn tokenize(&self) -> Self::Tokenizer {
        self.0.iter().copied()
    }

    fn estimate_tokens(&self) -> u32 {
        u32::try_from(self.0.len()).unwrap_or(u32::MAX)
    }
}

fn set<T>(slots: &mut [T], index: usize, value: T) {
    if let Some(slot) = slots.get_mut(index) {
        *slot = value;
    }
}

/// `count` as a float; counts of lines and characters stay far below where it loses precision.
pub(crate) fn float(count: usize) -> f64 {
    f64::from(u32::try_from(count).unwrap_or(u32::MAX))
}

/// `numerator` over `denominator` as a fraction, `0` over `0` being `0`.
pub(crate) fn fraction(numerator: usize, denominator: usize) -> f64 {
    if denominator == 0 {
        return 0.0;
    }
    float(numerator) / float(denominator)
}
