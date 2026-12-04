//! The edit script: the actions that explain a change, and how they read.

use std::fmt;
use std::ops::Range;

use crate::block::Run;
use crate::lines::{Taken, Texts};
use crate::select::Candidate;

/// What changed, as the actions [`diff`](crate::diff) found, in the order of the lines they
/// touch in a unified view of both versions.
///
/// It reads as the paper's tool writes it, one action per line, with lines counted from 1.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EditScript {
    /// The actions, each line of either version in at most one, apart from a copy's source.
    pub actions: Vec<Action>,
}

/// One edit action; lines are counted from 0, `left` in the old version and `right` in the new.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// A line removed.
    Delete {
        /// The removed line.
        left: usize,
    },
    /// A line added.
    Insert {
        /// The added line.
        right: usize,
    },
    /// A line changed in place.
    Update {
        /// The line before.
        left: usize,
        /// The line after.
        right: usize,
        /// How much deeper the line is indented after, in columns; negative when shallower.
        indent: isize,
    },
    /// One line written as several consecutive lines, its code otherwise unchanged.
    Split {
        /// The line before.
        left: usize,
        /// The lines after, blank lines between the pieces included.
        right: Range<usize>,
    },
    /// Several consecutive lines written as one, their code otherwise unchanged.
    Merge {
        /// The lines before, blank lines between the pieces included.
        left: Range<usize>,
        /// The line after.
        right: usize,
    },
    /// A block that left its place and arrived elsewhere, or only changed its indentation.
    Move(Block),
    /// A block written again elsewhere; its source stays, or is deleted by an action of its own.
    Copy(Block),
}

/// The lines a move or copy maps, line for line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// The block's lines in the old version.
    pub left: Range<usize>,
    /// The block's lines in the new version, as many as in the old.
    pub right: Range<usize>,
    /// How much deeper the block is indented in the new version, in columns; negative when
    /// shallower.
    pub indent: isize,
    /// The lines of the block whose code changed beyond its indentation.
    pub updates: Vec<LinePair>,
}

/// A line of the old version and the line it became in the new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinePair {
    /// The line before.
    pub left: usize,
    /// The line after.
    pub right: usize,
}

/// The actions the chosen candidates make, and a deletion or insertion for every removed or
/// added line that neither they nor a split or merge explain.
pub(crate) fn explain(texts: &Texts<'_>, taken: &Taken, chosen: &[Candidate]) -> Vec<Action> {
    let mut explained_left = taken.left.clone();
    let mut explained_right = taken.right.clone();
    let mut explain = |left: Option<usize>, right: usize| {
        if let Some(slot) = left.and_then(|left| explained_left.get_mut(left)) {
            *slot = true;
        }
        if let Some(slot) = explained_right.get_mut(right) {
            *slot = true;
        }
    };
    let mut actions = Vec::new();
    for candidate in chosen {
        match candidate {
            Candidate::Update(update) => {
                explain(Some(update.left), update.right);
                actions.push(Action::Update {
                    left: update.left,
                    right: update.right,
                    indent: texts.shift(update.left, update.right),
                });
            }
            Candidate::Move(run) => {
                for pair in run.pairs() {
                    explain(Some(pair.left), pair.right);
                }
                actions.push(Action::Move(block(texts, *run)));
            }
            Candidate::Copy(run) => {
                for pair in run.pairs() {
                    explain(None, pair.right);
                }
                actions.push(Action::Copy(block(texts, *run)));
            }
        }
    }
    for (left, (&removed, &explained)) in texts.removed.iter().zip(&explained_left).enumerate() {
        if removed && !explained {
            actions.push(Action::Delete { left });
        }
    }
    for (right, (&added, &explained)) in texts.added.iter().zip(&explained_right).enumerate() {
        if added && !explained {
            actions.push(Action::Insert { right });
        }
    }
    actions
}

fn block(texts: &Texts<'_>, run: Run) -> Block {
    Block {
        left: run.left..run.left + run.len,
        right: run.right..run.right + run.len,
        indent: run.shift(texts),
        updates: run.updates(texts).collect(),
    }
}

/// Orders `actions` by where they stand in a unified view of both versions, a deletion before
/// what is added at its place.
pub(crate) fn order(texts: &Texts<'_>, actions: &mut [Action]) {
    let place = |places: &[usize], line: usize| places.get(line).copied().unwrap_or(usize::MAX);
    actions.sort_by_key(|action| match action {
        Action::Delete { left } => (place(&texts.left_place, *left), 0),
        Action::Insert { right } | Action::Update { right, .. } | Action::Merge { right, .. } => {
            (place(&texts.right_place, *right), 1)
        }
        Action::Split { right, .. } => (place(&texts.right_place, right.start), 1),
        Action::Move(block) | Action::Copy(block) => {
            (place(&texts.right_place, block.right.start), 1)
        }
    });
}

impl fmt::Display for EditScript {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for action in &self.actions {
            writeln!(formatter, "{action}")?;
        }
        Ok(())
    }
}

impl fmt::Display for Action {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Delete { left } => write!(formatter, "Delete line {}", left + 1),
            Self::Insert { right } => write!(formatter, "Insert line {}", right + 1),
            Self::Update {
                left,
                right,
                indent,
            } => write!(
                formatter,
                "Update line {} to line {}{}",
                left + 1,
                right + 1,
                Shift(*indent)
            ),
            Self::Split { left, right } => write!(
                formatter,
                "Split line {} to lines {}-{}",
                left + 1,
                right.start + 1,
                right.end
            ),
            Self::Merge { left, right } => write!(
                formatter,
                "Merge lines {}-{} to line {}",
                left.start + 1,
                left.end,
                right + 1
            ),
            Self::Move(block) => write_block(formatter, "Move", block),
            Self::Copy(block) => write_block(formatter, "Copy", block),
        }
    }
}

fn write_block(formatter: &mut fmt::Formatter<'_>, verb: &str, block: &Block) -> fmt::Result {
    write!(
        formatter,
        "{verb} a {}-line block from line {} to line {}{}",
        block.left.len(),
        block.left.start + 1,
        block.right.start + 1,
        Shift(block.indent)
    )?;
    for update in &block.updates {
        writeln!(formatter)?;
        write!(
            formatter,
            "  Update line {} to line {}",
            update.left + 1,
            update.right + 1
        )?;
    }
    Ok(())
}

/// An indentation change as the paper's tool words it.
struct Shift(isize);

impl fmt::Display for Shift {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(shift) = *self;
        match shift {
            0 => Ok(()),
            1.. => write!(formatter, " with moving right {shift} whitespaces"),
            _ => write!(
                formatter,
                " with moving left {} whitespaces",
                shift.unsigned_abs()
            ),
        }
    }
}
