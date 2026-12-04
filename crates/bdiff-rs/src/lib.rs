//! A block-aware line diff after BDiff (Lu et al., "BDiff: Block-aware and Accurate Text-based
//! Code Differencing", 2025, [arXiv:2510.21094][paper]).
//!
//! A line diff explains a change only as lines removed and lines added.
//! [`diff`] starts from one, a histogram diff, and explains its changes further with the
//! paper's seven edit actions: a line deleted, inserted or updated in place, one line split into
//! several or several merged into one, and a block of lines moved or copied, possibly
//! re-indented and with lines updated inside it.
//!
//! ```
//! use indoc::indoc;
//!
//! let before = indoc! {"
//!     total = 0
//!     for value in values:
//!         total += value
//!     print(total)
//! "};
//! let after = indoc! {"
//!     total = 0
//!     if values:
//!         for value in values:
//!             total += value
//!     print(total)
//! "};
//! let script = bdiff_rs::diff(before, after, &bdiff_rs::Config::default());
//! assert_eq!(
//!     script.to_string(),
//!     indoc! {"
//!         Insert line 2
//!         Move a 2-line block from line 2 to line 3 with moving right 4 whitespaces
//!     "},
//! );
//! ```
//!
//! # How it explains a change
//!
//! 1. A histogram diff, with git's indentation heuristic, finds the removed and added lines
//!    and groups them into hunks.
//! 2. Within each hunk, a removed line whose code is the code of several consecutive added
//!    lines joined is a split, and the reverse a merge.
//! 3. Within each hunk, a removed and an added line whose code and context are alike are a
//!    candidate update; of candidates that cross, the one crossing the most others goes first.
//! 4. Across the file, runs of removed lines matched line for line by runs of added lines, alike
//!    in code and shifted by one indentation, are candidate moves; runs of any lines matched by
//!    added lines are candidate copies.
//! 5. The candidates are chosen together, in rounds of a minimum-cost assignment (the
//!    Kuhn-Munkres algorithm), until no remaining piece of a candidate is worth taking: the
//!    updates and moves first, then the copies.
//! 6. What no candidate explains is a deletion or an insertion.
//!
//! # Choices the paper leaves open
//!
//! This is an independent implementation from the paper alone.
//! Where the paper does not settle a question, this crate decides it as follows:
//!
//! - Lines compare by their code, without the whitespace around it, so a re-indented line
//!   matches its old self; a block's indentation shift is the difference in leading whitespace,
//!   a tab counting to the next tab stop.
//! - Line similarity is the indel-normalized Levenshtein ratio of the two codes' characters,
//!   twice their longest common subsequence over their total length.
//! - An update's context similarity is the share of the lines around one line, up to
//!   [`Config::context_lines`] above and below, that the other line's surroundings also hold.
//!   A block's is the similarity of the lines around it on each side, joined.
//! - Among candidate updates that cross the most others, the weakest goes first.
//! - Copies compete only for the added lines that the chosen updates and moves leave, since a
//!   copy explains only its added lines; a copy's source may still be part of a move.
//! - The assignment is optional: a candidate is worth taking when it explains its lines with
//!   fewer edit actions than deleting and inserting them would, a block counting one action and
//!   one more for each of its lines updated, and a copy saving only its added lines.
//!   It weighs each candidate by the actions it saves per added line it explains, as the paper's
//!   edits per line rank blocks, so a long block goes before a short one and an update before a
//!   block that is mostly updates; the paper's weights decide between candidates that save as
//!   much.
//! - A line taken by a split or merge is part of no other action; a line of code holds a letter
//!   or a digit, and only such lines count toward a block's size.
//! - A block moved or copied either changes its indentation or leaves the hunk that adds it: a
//!   block that stays in its hunk at its indentation is lines updated in place, as the paper's
//!   moves that change only their indentation are.
//!
//! Some work is bounded so that a large change stays fast, at the cost of explaining less of
//! it, never of explaining it wrongly:
//!
//! - A hunk with more than a million pairs of removed and added lines has no splits, merges or
//!   updates, and one with more than a few thousand candidate updates has no updates.
//! - A line of code matching more than 64 lines seeds no block, though it may be part of one,
//!   similarity seeds blocks only within a budget of comparisons for the whole file, and blocks
//!   stop growing past a quarter of a million pairs of lines in all.
//! - A line, or a context joined, longer than 2,048 characters is alike only to the same
//!   characters.
//! - A set of competing candidates too large for the assignment is chosen greedily, cheapest
//!   first.
//!
//! [paper]: https://arxiv.org/abs/2510.21094

mod assignment;
mod block;
mod lines;
mod script;
mod select;
mod similarity;
mod split;
mod update;

pub use script::{Action, Block, EditScript, LinePair};

/// How [`diff`] weighs lines; [`Config::default`] holds the paper's values.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// How many lines above and below a line its update compares with the other line's.
    pub context_lines: usize,
    /// The share of an update's score that the lines' own similarity makes up; their context
    /// makes up the rest.
    pub line_weight: f64,
    /// The least score of a removed and an added line that pair as an update.
    pub update_threshold: f64,
    /// The similarity above which two lines of a moved or copied block match.
    pub block_threshold: f64,
    /// The fewest lines of code a moved block holds.
    pub min_move_lines: usize,
    /// The fewest lines of code a copied block holds.
    pub min_copy_lines: usize,
    /// The most lines of code a split or merge spans.
    pub max_split_lines: usize,
    /// The width of a tab stop in leading whitespace.
    pub tab_width: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            context_lines: 4,
            line_weight: 0.6,
            update_threshold: 0.5,
            block_threshold: 0.6,
            min_move_lines: 2,
            min_copy_lines: 2,
            max_split_lines: 8,
            tab_width: 4,
        }
    }
}

/// Explains how `right` changed from `left`, line by line, with the paper's edit actions.
///
/// Lines are split as [`str::lines`] splits them, so line endings never differ.
#[must_use]
pub fn diff(left: &str, right: &str, config: &Config) -> EditScript {
    let left_texts: Vec<&str> = left.lines().collect();
    let right_texts: Vec<&str> = right.lines().collect();
    let texts = lines::Texts::new(&left_texts, &right_texts, config);
    let mut taken = lines::Taken::new(&texts);
    let mut actions = split::find(&texts, &mut taken);
    let mut candidates: Vec<select::Candidate> = update::find(&texts, &taken)
        .into_iter()
        .map(select::Candidate::Update)
        .collect();
    candidates.extend(block::find(&texts, &taken));
    let chosen = select::choose(&texts, candidates);
    actions.extend(script::explain(&texts, &taken, &chosen));
    script::order(&texts, &mut actions);
    EditScript { actions }
}
