//! A chunk's lines as the unified layout shows them, from its edit script (ADR 6), and a move's
//! from its own: where the change is tokens inserted and a few short ones deleted, each new line
//! shows once, the tokens it inserted marked and the deleted ones shown deleted where they stood;
//! everywhere else the old lines show above the new ones, with the words that changed marked.
//!
//! Lines go together when kept code joins them, an old line with the new line its kept tokens
//! went to, when a blank line is kept whole, and when one change or whitespace change touches
//! them: each group is a stretch of old lines and a stretch of new ones that no edit crosses.
//! A rewrap of a comment, a space and a line break put for each other, ties no lines, since the
//! words around it do, but changes them, so a rewrapped comment shows once, never quietly.
//! A line no kept code joins is a removed or an added line of its own.
//!
//! A removed or an added line marks the words it changed only when it keeps some code beside
//! them: a line new or gone whole says so by its color alone.
//!
//! A group shows once only when the reviewer still sees everything that changed in it and can
//! read it: it has no whitespace change the proof could not show means nothing; every deletion
//! in it is short, on one old line that kept some of its code, with a place on one of the
//! group's new lines, and takes less of its line than the code the line kept; each new line
//! holds deleted text at one place at most, short with what it inserted there, so two versions
//! never interleave word by word; and every mark starts and ends between whole characters, so a
//! deleted accent never joins the letter before it. The marks cover every byte a change
//! replaced, whitespace inside a string too.
//!
//! The old and new lines of each group, and of each stretch between groups, pair by how alike
//! they are ([`pairs`]): side by side a line faces the line it pairs with, and a line shown in
//! two versions marks only the words that differ from it.

use std::collections::HashSet;
use std::ops::Range;

use review_core::analysis::{Chunk, Edit, EditKind, kept_code};
use unicode_segmentation::UnicodeSegmentation;

use super::pairs::{self, Budget, Pair, Stretch};
use super::words;

/// The longest deletion a line shows deleted, in characters.
const MAX_DELETION: usize = 32;

/// Two texts and the edit script between them: a chunk's removed and added lines, or a move's
/// source and target lines.
#[derive(Debug, Clone, Copy)]
pub(super) struct Script<'a> {
    /// The old text, each line with its line ending.
    pub removed: &'a str,
    /// The new text, each line with its line ending.
    pub added: &'a str,
    /// The steps from `removed` to `added`, which cover both in order, byte for byte.
    pub edits: &'a [Edit],
}

impl<'a> Script<'a> {
    /// The removed and added lines of `chunk` and its edit script.
    pub(super) fn of(chunk: &'a Chunk) -> Self {
        Self {
            removed: &chunk.removed,
            added: &chunk.added,
            edits: &chunk.edits,
        }
    }
}

/// How one line of a script shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Shown {
    /// Removed line `line`, with the words it changed, in its content's bytes, and what it
    /// changed that no mark shows.
    Removed {
        line: usize,
        words: Vec<Range<usize>>,
        unmarked: Unmarked,
        /// Its place side by side; see [`Paired`].
        paired: Paired,
    },
    /// Added line `line`, with the words it changed and the changes no mark shows on it.
    Added {
        line: usize,
        words: Vec<Range<usize>>,
        unmarked: Unmarked,
        paired: Paired,
    },
    /// Added line `line` shown once: `text` is its content with the deleted words spliced in at
    /// `deleted`, and `inserted` the words it inserted, both in `text`'s bytes.
    /// `old` is the old line it pairs with, where it pairs with one, and `unchanged` whether its
    /// group changed nothing but layout.
    Once {
        line: usize,
        old: Option<usize>,
        text: String,
        inserted: Vec<Range<usize>>,
        deleted: Vec<Range<usize>>,
        unchanged: bool,
    },
}

/// Where a line shown in two versions stands side by side, and how it reads there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Paired {
    /// Its row among the script's lines side by side: an old and a new line with the same row
    /// face each other, a line whose row no other line takes faces nothing, and the rows grow
    /// down each side.
    pub slot: usize,
    /// Whether its group changed nothing but layout, so it reads as kept code, as most lines of
    /// a move with edits do.
    pub unchanged: bool,
}

/// The lines of `script` as they show, each new line once where it can when `once` allows it,
/// and otherwise its old lines above its new ones.
/// In the unified layout, the lines between two groups that show once show as one block, old
/// above new, so a rewrite whose few kept words tie its lines into small groups still reads as
/// its old code and then its new code; a blank line kept whole joins such a block rather than
/// splitting it.
/// Side by side pairs the old and new lines of each group with each other, so there each group
/// and the lines before it show on their own.
pub(super) fn lines(script: Script<'_>, once: bool) -> Vec<Shown> {
    lines_within(script, once, words::SCRIPT_WORD_CELLS)
}

/// [`lines`], with `word_cells` the cells the script's word alignments may take.
fn lines_within(script: Script<'_>, once: bool, word_cells: usize) -> Vec<Shown> {
    let shape = Shape::of(script);
    let mut pairing = Pairing {
        shape: &shape,
        budget: Budget::default(),
        word_cells,
        slots: 0,
    };
    let mut shown = Vec::new();
    let mut block = Block::default();
    let (mut old_at, mut new_at) = (0, 0);
    for group in &shape.groups {
        block.add(pairing.two_versions(old_at..group.old.start, new_at..group.new.start, false));
        if !once {
            block.end(&mut shown);
        }
        let pairs = pairing.pairs(&group.old, &group.new);
        let lines = if once && group.blank && !block.is_empty() {
            None
        } else {
            shape.once_lines(group, &pairs)
        };
        match lines {
            Some(lines) if once => {
                block.end(&mut shown);
                shown.extend(pairing.with_slots(lines));
            }
            lines => {
                let unchanged = lines.is_some() && group.layout;
                block.add(pairing.place(&group.old, &group.new, &pairs, unchanged));
                if !once {
                    block.end(&mut shown);
                }
            }
        }
        (old_at, new_at) = (group.old.end, group.new.end);
    }
    block.add(pairing.two_versions(
        old_at..shape.old.lines.count(),
        new_at..shape.new.lines.count(),
        false,
    ));
    block.end(&mut shown);
    shown
}

/// Lines shown in two versions so far: the old ones, which show first, and the new ones.
#[derive(Default)]
struct Block {
    old: Vec<Shown>,
    new: Vec<Shown>,
}

impl Block {
    fn is_empty(&self) -> bool {
        self.old.is_empty() && self.new.is_empty()
    }

    fn add(&mut self, mut lines: Block) {
        self.old.append(&mut lines.old);
        self.new.append(&mut lines.new);
    }

    /// Shows the block, its old lines above its new ones, and starts a new one.
    fn end(&mut self, shown: &mut Vec<Shown>) {
        shown.append(&mut self.old);
        shown.append(&mut self.new);
    }
}

/// The pairing of a script's lines: its shape, what is left of the budgets for aligning lines
/// and for aligning the words of paired lines, and the next row side by side.
struct Pairing<'a> {
    shape: &'a Shape<'a>,
    budget: Budget,
    word_cells: usize,
    slots: usize,
}

impl Pairing<'_> {
    /// The pairs of the old lines `old` and the new lines `new`, in the script's lines.
    fn pairs(&mut self, old: &Range<usize>, new: &Range<usize>) -> Vec<Pair> {
        if old.is_empty() || new.is_empty() {
            return Vec::new();
        }
        let shape = self.shape;
        let old_lines: Vec<&str> = old
            .clone()
            .map(|line| line_text(&shape.old.lines, line))
            .collect();
        let new_lines: Vec<&str> = new
            .clone()
            .map(|line| line_text(&shape.new.lines, line))
            .collect();
        let local = |pair: &Pair| {
            (old.contains(&pair.old) && new.contains(&pair.new)).then(|| Pair {
                old: pair.old - old.start,
                new: pair.new - new.start,
            })
        };
        // The anchors are in order on both sides, so those among these lines are one stretch.
        let first = shape
            .anchors
            .partition_point(|anchor| anchor.old < old.start);
        let end = shape.anchors.partition_point(|anchor| anchor.old < old.end);
        let anchors: Vec<Pair> = shape
            .anchors
            .get(first..end)
            .unwrap_or_default()
            .iter()
            .filter_map(local)
            .collect();
        let linked = |pair: Pair| {
            shape.links.contains(&Pair {
                old: old.start + pair.old,
                new: new.start + pair.new,
            })
        };
        pairs::pair(
            &Stretch {
                old: &old_lines,
                new: &new_lines,
                linked: &linked,
                anchors: &anchors,
            },
            &mut self.budget,
        )
        .into_iter()
        .map(|pair| Pair {
            old: old.start + pair.old,
            new: new.start + pair.new,
        })
        .collect()
    }

    /// The old lines `old` and the new lines `new`, paired, in two versions.
    fn two_versions(&mut self, old: Range<usize>, new: Range<usize>, unchanged: bool) -> Block {
        let pairs = self.pairs(&old, &new);
        self.place(&old, &new, &pairs, unchanged)
    }

    /// The old lines `old` and the new lines `new` in two versions, each in its row side by
    /// side: a pair of `pairs` in one, and a line it leaves alone in one of its own, the old
    /// ones before a pair first.
    fn place(
        &mut self,
        old: &Range<usize>,
        new: &Range<usize>,
        pairs: &[Pair],
        unchanged: bool,
    ) -> Block {
        let shape = self.shape;
        let mut block = Block::default();
        let (mut old_at, mut new_at) = (old.start, new.start);
        let ends = pairs.iter().copied().map(Some).chain(std::iter::once(None));
        for pair in ends {
            let (old_end, new_end) = pair.map_or((old.end, new.end), |pair| (pair.old, pair.new));
            for line in old_at..old_end {
                let paired = self.next(unchanged);
                block.old.push(shape.removed(line, None, paired));
            }
            for line in new_at..new_end {
                let paired = self.next(unchanged);
                block.new.push(shape.added(line, None, paired));
            }
            if let Some(pair) = pair {
                let paired = self.next(unchanged);
                let differing = self.differing(pair);
                block.old.push(shape.removed(
                    pair.old,
                    differing.as_ref().map(|words| words.old.as_slice()),
                    paired,
                ));
                block.new.push(shape.added(
                    pair.new,
                    differing.as_ref().map(|words| words.new.as_slice()),
                    paired,
                ));
                (old_at, new_at) = (pair.old + 1, pair.new + 1);
            }
        }
        block
    }

    /// The words that differ between the two lines of `pair`, or `None` when neither line has
    /// marks to narrow, as a line only re-indented has none, or the lines are too long to tell,
    /// or the script's word alignments have taken their budget.
    /// Side by side shows every pair this way, so a pair with nothing to narrow takes nothing,
    /// as it takes nothing unified, where it shows once.
    fn differing(&mut self, pair: Pair) -> Option<words::Differing> {
        let shape = self.shape;
        if shape.old.marks(pair.old).is_empty() && shape.new.marks(pair.new).is_empty() {
            return None;
        }
        words::differing(
            line_text(&shape.old.lines, pair.old),
            line_text(&shape.new.lines, pair.new),
            &mut self.word_cells,
        )
    }

    /// The next row side by side.
    fn next(&mut self, unchanged: bool) -> Paired {
        let slot = self.slots;
        self.slots += 1;
        Paired { slot, unchanged }
    }

    /// `lines` of a group shown once, each added line among them in a row of its own.
    fn with_slots(&mut self, lines: Vec<Shown>) -> Vec<Shown> {
        lines
            .into_iter()
            .map(|line| match line {
                Shown::Added {
                    line,
                    words,
                    unmarked,
                    ..
                } => Shown::Added {
                    line,
                    words,
                    unmarked,
                    paired: self.next(false),
                },
                other => other,
            })
            .collect()
    }
}

/// The lines of one side of a script.
struct Lines<'a> {
    text: &'a str,
    /// Where each line starts, then the text's end.
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    fn new(text: &'a str) -> Self {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(at, _)| at + 1));
        if starts.last() != Some(&text.len()) {
            starts.push(text.len());
        }
        Self { text, starts }
    }

    fn count(&self) -> usize {
        self.starts.len() - 1
    }

    /// The line holding byte `at`; the end of the text belongs to the last line.
    fn of(&self, at: usize) -> usize {
        self.starts
            .partition_point(|&start| start <= at)
            .saturating_sub(1)
            .min(self.count().saturating_sub(1))
    }

    /// The lines `range` touches, none when it is empty.
    fn span(&self, range: &Range<usize>) -> Range<usize> {
        if range.is_empty() {
            return 0..0;
        }
        self.of(range.start)..self.of(range.end - 1) + 1
    }

    /// The bytes of line `line` with its ending.
    fn whole(&self, line: usize) -> Range<usize> {
        let start = self.starts.get(line).copied().unwrap_or(self.text.len());
        let end = self
            .starts
            .get(line + 1)
            .copied()
            .unwrap_or(self.text.len());
        start..end
    }

    /// The bytes of line `line` without its ending.
    fn content(&self, line: usize) -> Range<usize> {
        let whole = self.whole(line);
        let text = self.text.get(whole.clone()).unwrap_or_default();
        // As `split_line_ending` splits it: a `\r` is part of the ending only before `\n`.
        let content = match text.strip_suffix('\n') {
            Some(rest) => rest.strip_suffix('\r').unwrap_or(rest),
            None => text,
        };
        whole.start..whole.start + content.len()
    }

    /// The parts of `range` on each line it touches, without line endings.
    fn parts(&self, range: &Range<usize>) -> Vec<Word> {
        self.span(range)
            .map(|line| {
                let content = self.content(line);
                range.start.max(content.start)..range.end.min(content.end)
            })
            .filter(|part| !part.is_empty())
            .collect()
    }
}

/// One side of a script, worked out once for all its groups.
struct Side<'a> {
    lines: Lines<'a>,
    /// The words each line changed, in the line's own bytes.
    marks: Vec<Vec<Range<usize>>>,
    /// The characters of code each line keeps: all but its whitespace and the words it changed.
    kept: Vec<usize>,
    /// Whether a whitespace change touches each line.
    spaced: Vec<bool>,
}

impl<'a> Side<'a> {
    /// `lines` with the `words` marked on them and the whitespace changes over `spaces`.
    fn new(lines: Lines<'a>, words: &[Word], spaces: impl Iterator<Item = Range<usize>>) -> Self {
        let mut marks = vec![Vec::new(); lines.count()];
        // Each word lies on one line.
        for word in words {
            let line = lines.of(word.start);
            let start = lines.content(line).start;
            if let Some(marked) = marks.get_mut(line) {
                marked.push(word.start - start..word.end - start);
            }
        }
        // A line's marks do not overlap.
        let kept = marks
            .iter()
            .enumerate()
            .map(|(line, marked)| kept_code(line_text(&lines, line), marked))
            .collect();
        let mut whitespace = vec![false; lines.count()];
        for range in spaces {
            for line in lines.span(&range) {
                if let Some(touched) = whitespace.get_mut(line) {
                    *touched = true;
                }
            }
        }
        Self {
            lines,
            marks,
            kept,
            spaced: whitespace,
        }
    }

    fn marks(&self, line: usize) -> &[Range<usize>] {
        self.marks.get(line).map(Vec::as_slice).unwrap_or_default()
    }

    /// What line `line` changed of `steps` that its marks may leave unshown, as a removed or an
    /// added line shows it, of the old side or the new one: nothing when it keeps no code, as its
    /// color says all of it changed.
    fn unmarked(&self, line: usize, steps: &UnmarkedSteps, old: bool) -> Unmarked {
        if self.kept(line) == 0 {
            return Unmarked::default();
        }
        steps.on(old, self.lines.whole(line), self.lines.content(line).len())
    }

    /// What line `line` marks as a removed or an added line: nothing when it keeps no code, as a
    /// line new or gone whole, and otherwise the words it changed, narrowed to `differing`, the
    /// words that differ from the line it pairs with, where it pairs with one.
    /// What a line keeps, and with it which groups show once, counts every word it changed, so
    /// a line deleted whole never reads as kept; a line that pairs keeps what its narrowed marks
    /// leave, so it marks what differs from its partner.
    /// Changed words with only whitespace between them mark as one run, which reads better than
    /// a box per word and hides nothing on a line that shows whole.
    fn marked(&self, line: usize, differing: Option<&[Range<usize>]>) -> Vec<Range<usize>> {
        let content = line_text(&self.lines, line);
        let narrowed = differing.map(|differing| words::narrow(self.marks(line), differing));
        let (marks, kept) = match &narrowed {
            Some(narrowed) => (narrowed.as_slice(), kept_code(content, narrowed)),
            None => (self.marks(line), self.kept(line)),
        };
        if kept == 0 {
            return Vec::new();
        }
        let mut runs: Vec<Range<usize>> = Vec::new();
        for word in marks {
            match runs.last_mut() {
                Some(last)
                    if content
                        .get(last.end..word.start)
                        .is_some_and(|gap| gap.trim().is_empty()) =>
                {
                    last.end = word.end;
                }
                _ => runs.push(word.clone()),
            }
        }
        runs
    }

    fn kept(&self, line: usize) -> usize {
        self.kept.get(line).copied().unwrap_or_default()
    }

    fn spaced(&self, lines: Range<usize>) -> bool {
        self.spaced.get(lines).unwrap_or_default().contains(&true)
    }
}

/// Line `line` of `lines` without its ending.
fn line_text<'a>(lines: &Lines<'a>, line: usize) -> &'a str {
    lines.text.get(lines.content(line)).unwrap_or_default()
}

/// A script's two sides, the deletions its changes made, its groups and how its lines tie.
struct Shape<'a> {
    script: Script<'a>,
    old: Side<'a>,
    new: Side<'a>,
    /// The deletions, in the order of their old bytes.
    deletions: Vec<Deletion>,
    /// The steps no mark shows.
    unmarked: UnmarkedSteps,
    /// The groups of lines that show together, in order.
    groups: Vec<Group>,
    /// The old and new lines kept code or a blank line kept whole joins.
    links: HashSet<Pair>,
    /// The joined lines equal byte for byte, in order on both sides.
    anchors: Vec<Pair>,
}

impl<'a> Shape<'a> {
    fn of(script: Script<'a>) -> Self {
        let (old, new) = (Lines::new(script.removed), Lines::new(script.added));
        let marks = Marks::of(script, &old, &new);
        // Marks hold no line endings, so a change that does not keep its lines' endings shows
        // both versions, as a whitespace change the proof cannot vouch for does.
        let spaces = script.edits.iter().filter(|edit| match edit.kind {
            EditKind::Whitespace => indent(script, edit).is_none(),
            EditKind::Changed => !keeps_endings(script, edit),
            // A rewrap moves the soft line breaks of prose, and its lines read as changed.
            EditKind::Same | EditKind::Layout | EditKind::Rewrap => false,
        });
        let Grouped { groups, links } = groups(script, &old, &new);
        let mut anchors: Vec<Pair> = links
            .iter()
            .copied()
            .filter(|pair| old.text.get(old.whole(pair.old)) == new.text.get(new.whole(pair.new)))
            .collect();
        anchors.sort_unstable();
        // One old line may join two new ones, as a line split in two does, so only anchors in
        // order on both sides stay.
        let mut ordered: Vec<Pair> = Vec::with_capacity(anchors.len());
        for anchor in anchors {
            if ordered
                .last()
                .is_none_or(|last| last.old < anchor.old && last.new < anchor.new)
            {
                ordered.push(anchor);
            }
        }
        Self {
            script,
            old: Side::new(
                old,
                &marks.old,
                spaces.clone().map(|edit| edit.removed.clone()),
            ),
            new: Side::new(new, &marks.new, spaces.map(|edit| edit.added.clone())),
            unmarked: UnmarkedSteps::of(script),
            deletions: marks.deletions,
            groups,
            links,
            anchors: ordered,
        }
    }

    /// Removed line `line`, with what it marks against the words that `differing` says differ
    /// from the line it pairs with, at `paired`.
    fn removed(&self, line: usize, differing: Option<&[Range<usize>]>, paired: Paired) -> Shown {
        Shown::Removed {
            line,
            words: self.old.marked(line, differing),
            unmarked: self.old.unmarked(line, &self.unmarked, true),
            paired,
        }
    }

    /// Added line `line`, with what it marks.
    fn added(&self, line: usize, differing: Option<&[Range<usize>]>, paired: Paired) -> Shown {
        Shown::Added {
            line,
            words: self.new.marked(line, differing),
            unmarked: self.new.unmarked(line, &self.unmarked, false),
            paired,
        }
    }

    /// The new lines of `group` shown once, or `None` when the group must show both versions;
    /// each pairs with its old line of `pairs`.
    fn once_lines(&self, group: &Group, pairs: &[Pair]) -> Option<Vec<Shown>> {
        let (old, new) = (&self.old, &self.new);
        if old.spaced(group.old.clone()) || new.spaced(group.new.clone()) {
            return None;
        }
        let first = self
            .deletions
            .partition_point(|deletion| old.lines.of(deletion.word.start) < group.old.start);
        let mut deletions: Vec<(usize, &Deletion)> = Vec::new();
        let mut deleted_on = vec![0_usize; group.new.len()];
        for deletion in self
            .deletions
            .get(first..)
            .unwrap_or_default()
            .iter()
            .take_while(|deletion| old.lines.of(deletion.word.start) < group.old.end)
        {
            let text = self
                .script
                .removed
                .get(deletion.word.clone())
                .unwrap_or_default();
            let new_line = new.lines.of(deletion.at);
            let chars = text.chars().count();
            // Lost indentation is no code, so it may be longer than the code its line keeps.
            let placeable = !deletion.across
                && old.kept(old.lines.of(deletion.word.start)) > 0
                && group.new.contains(&new_line)
                && (deletion.indent || chars <= MAX_DELETION);
            if !placeable {
                return None;
            }
            if !deletion.indent
                && let Some(total) = deleted_on.get_mut(new_line - group.new.start)
            {
                *total += chars;
            }
            deletions.push((new_line, deletion));
        }
        if group
            .new
            .clone()
            .zip(&deleted_on)
            .any(|(line, &deleted)| deleted > new.kept(line))
        {
            return None;
        }
        // The deletions of each new line are one stretch of them.
        deletions.sort_by_key(|&(new_line, _)| new_line);
        let on = |line: usize| {
            let first = deletions.partition_point(|&(new_line, _)| new_line < line);
            let end = deletions.partition_point(|&(new_line, _)| new_line <= line);
            deletions.get(first..end).unwrap_or_default()
        };
        if group
            .new
            .clone()
            .zip(&deleted_on)
            .any(|(line, &deleted)| !self.one_interruption(line, deleted, on(line)))
        {
            return None;
        }
        let unchanged = group.layout;
        let mut shown = Vec::with_capacity(group.new.len());
        for line in group.new.clone() {
            let ghosts: Vec<(usize, &str)> = on(line)
                .iter()
                .map(|(_, deletion)| {
                    (
                        deletion.at - new.lines.content(line).start,
                        self.script
                            .removed
                            .get(deletion.word.clone())
                            .unwrap_or_default(),
                    )
                })
                .collect();
            // The pairs are in order on both sides.
            let old_line = pairs
                .binary_search_by_key(&line, |pair| pair.new)
                .ok()
                .and_then(|at| pairs.get(at))
                .map(|pair| pair.old);
            // A line that keeps no code and deletes nothing is a new line, as an added line
            // shows it, unless it is a blank line kept whole.
            let kept_blank = old_line.is_some_and(|old_line| self.kept_blank(old_line, line));
            if new.kept(line) == 0 && ghosts.is_empty() && !kept_blank {
                // Its row side by side is set where the group shows.
                shown.push(self.added(line, None, Paired::default()));
                continue;
            }
            let content = self
                .script
                .added
                .get(new.lines.content(line))
                .unwrap_or_default();
            let once = splice(line, old_line, content, new.marks(line), &ghosts, unchanged);
            if !whole_characters(&once) {
                return None;
            }
            shown.push(once);
        }
        Some(shown)
    }

    /// Whether new line `new` is a blank line kept whole from old line `old`.
    fn kept_blank(&self, old: usize, new: usize) -> bool {
        self.links.contains(&Pair { old, new })
            && line_text(&self.new.lines, new).trim().is_empty()
            && self.new.marks(new).is_empty()
    }

    /// Whether new line `line` reads as itself with old text at one place at most: the
    /// `deletions` on it other than lost indentation stand at one offset, and the `deleted`
    /// characters there and the word the line inserts from there take at most
    /// [`MAX_DELETION`] characters together. A line reworded in several places would make the
    /// reader switch between its two versions word by word, so it shows old above new instead;
    /// insertions elsewhere are part of the new line as written.
    fn one_interruption(
        &self,
        line: usize,
        deleted: usize,
        deletions: &[(usize, &Deletion)],
    ) -> bool {
        let mut offsets = deletions
            .iter()
            .filter(|(_, deletion)| !deletion.indent)
            .map(|(_, deletion)| deletion.at);
        let Some(at) = offsets.next() else {
            return true;
        };
        if offsets.any(|other| other != at) {
            return false;
        }
        let start = self.new.lines.content(line).start;
        let content = line_text(&self.new.lines, line);
        let inserted = self
            .new
            .marks(line)
            .iter()
            .find(|word| start + word.start == at)
            .map_or(0, |word| {
                content
                    .get(word.clone())
                    .unwrap_or_default()
                    .chars()
                    .count()
            });
        deleted + inserted <= MAX_DELETION
    }
}

/// A stretch of old lines and the stretch of new lines that go together, whether they are only
/// one blank line kept whole, and whether no change but layout touches them.
#[derive(Debug, Clone)]
struct Group {
    old: Range<usize>,
    new: Range<usize>,
    blank: bool,
    layout: bool,
}

/// The old lines and the new lines a set of lines spans, where it has any.
type Spans = (Option<Range<usize>>, Option<Range<usize>>);

/// A script's groups, and the old and new lines kept code or a blank line kept whole joins.
struct Grouped {
    groups: Vec<Group>,
    links: HashSet<Pair>,
}

/// The groups of `script`'s lines that show together, in order, none crossing another.
fn groups(script: Script<'_>, old: &Lines<'_>, new: &Lines<'_>) -> Grouped {
    // One node per old line, then one per new line.
    let mut sets = Sets::new(old.count() + new.count());
    let offset = old.count();
    let mut links = HashSet::new();
    let mut blanks = HashSet::new();
    // The lines a change of code, a rewrap, or whitespace the proof cannot vouch for touches.
    let mut changed = vec![false; old.count() + new.count()];
    for edit in script.edits {
        // A blank line kept whole joins its old line and its new line, as kept code does: one
        // the same text holds on both sides, or one between line breaks that stay where they
        // were when only the indentation after them changed.
        if edit.kind != EditKind::Changed {
            for pair in kept_blanks(script, edit, old, new) {
                sets.union(pair.old, offset + pair.new);
                links.insert(pair);
                blanks.insert(pair);
            }
        }
        match edit.kind {
            // Kept code joins its old line and its new line.
            EditKind::Same | EditKind::Layout => {
                for pair in joined_by_code(script, edit, old, new) {
                    sets.union(pair.old, offset + pair.new);
                    links.insert(pair);
                }
            }
            // A re-indent ties the line it indents, not the line whose break comes before it.
            EditKind::Whitespace if indent(script, edit).is_some() => {
                let tied = [old.of(edit.removed.end), offset + new.of(edit.added.end)];
                sets.union(tied[0], tied[1]);
                for line in tied {
                    if let Some(changed) = changed.get_mut(line) {
                        *changed = true;
                    }
                }
            }
            EditKind::Changed | EditKind::Whitespace | EditKind::Rewrap => {
                let touched: Vec<usize> = old
                    .span(&edit.removed)
                    .chain(new.span(&edit.added).map(|line| offset + line))
                    .collect();
                for &line in &touched {
                    if let Some(changed) = changed.get_mut(line) {
                        *changed = true;
                    }
                }
                // A rewrap ties no lines: the words it kept on both sides do.
                if edit.kind == EditKind::Rewrap {
                    continue;
                }
                for pair in touched.windows(2) {
                    if let &[first, second] = pair {
                        sets.union(first, second);
                    }
                }
            }
        }
    }
    // The old and the new lines each set spans, by its root.
    let mut spans: Vec<Spans> = vec![(None, None); old.count() + new.count()];
    for node in 0..old.count() + new.count() {
        let root = sets.find(node);
        let Some((old_span, new_span)) = spans.get_mut(root) else {
            continue;
        };
        let (side, line) = if node < offset {
            (old_span, node)
        } else {
            (new_span, node - offset)
        };
        *side = Some(side.take().map_or(line..line + 1, |span| {
            span.start.min(line)..span.end.max(line + 1)
        }));
    }
    let groups: Vec<Group> = spans
        .into_iter()
        .filter_map(|(old, new)| {
            let (old, new) = (old?, new?);
            let blank = old.len() == 1
                && new.len() == 1
                && blanks.contains(&Pair {
                    old: old.start,
                    new: new.start,
                });
            Some(Group {
                old,
                new,
                blank,
                layout: false,
            })
        })
        .collect();
    Grouped {
        groups: merged(groups, &changed, offset),
        links,
    }
}

/// `groups` in order, those that overlap or cross on either side made one, so no edit or line
/// falls between two of them, each telling whether no line of it is `changed`: an old line `i`
/// at `changed[i]`, a new line `j` at `changed[offset + j]`.
fn merged(mut groups: Vec<Group>, changed: &[bool], offset: usize) -> Vec<Group> {
    groups.sort_by_key(|group| (group.old.start, group.new.start));
    let mut merged: Vec<Group> = Vec::new();
    for group in groups {
        match merged.last_mut() {
            Some(last) if group.old.start < last.old.end || group.new.start < last.new.end => {
                last.old = last.old.start.min(group.old.start)..last.old.end.max(group.old.end);
                last.new = last.new.start.min(group.new.start)..last.new.end.max(group.new.end);
                last.blank = false;
            }
            _ => merged.push(group),
        }
    }
    let touched = |lines: Range<usize>| {
        changed
            .get(lines)
            .is_some_and(|lines| lines.contains(&true))
    };
    for group in &mut merged {
        group.layout = !touched(group.old.clone())
            && !touched(offset + group.new.start..offset + group.new.end);
    }
    merged
}

/// The old and new lines the code that `edit` keeps joins: each line its old text holds code on
/// with the other side's line that holds the same piece, in order.
///
/// The same text breaks lines in the same places on both sides; so does code the proof compares
/// alike although its text differs, as a string whose quotes changed. Whitespace joins nothing.
fn joined_by_code<'a>(
    script: Script<'a>,
    edit: &Edit,
    old: &'a Lines<'_>,
    new: &'a Lines<'_>,
) -> impl Iterator<Item = Pair> + 'a {
    /// Where each line piece of `text` that holds code starts.
    fn code(text: &str) -> impl Iterator<Item = usize> + '_ {
        text.split_inclusive('\n')
            .scan(0, |at, piece| {
                let start = *at;
                *at += piece.len();
                Some((start, piece))
            })
            .filter(|(_, piece)| !piece.trim().is_empty())
            .map(|(start, _)| start)
    }
    let (removed, added) = (edit.removed.clone(), edit.added.clone());
    code(script.removed.get(removed.clone()).unwrap_or_default())
        .zip(code(script.added.get(added.clone()).unwrap_or_default()))
        .map(move |(old_at, new_at)| Pair {
            old: old.of(removed.start + old_at),
            new: new.of(added.start + new_at),
        })
}

/// The blank lines `edit`, which changes no code, keeps whole: each whole line of whitespace
/// its two stretches hold at the same place among their line breaks, equal byte for byte.
fn kept_blanks(script: Script<'_>, edit: &Edit, old: &Lines<'_>, new: &Lines<'_>) -> Vec<Pair> {
    let (Some(removed), Some(added)) = (
        script.removed.get(edit.removed.clone()),
        script.added.get(edit.added.clone()),
    ) else {
        return Vec::new();
    };
    if removed.matches('\n').count() != added.matches('\n').count() {
        return Vec::new();
    }
    let mut kept = Vec::new();
    let (mut old_at, mut new_at) = (edit.removed.start, edit.added.start);
    for (old_piece, new_piece) in removed
        .split_inclusive('\n')
        .zip(added.split_inclusive('\n'))
    {
        let whole = |lines: &Lines<'_>, at: usize, piece: &str| {
            let line = lines.of(at);
            (lines.whole(line).start == at && piece.ends_with('\n') && piece.trim().is_empty())
                .then_some(line)
        };
        if old_piece == new_piece
            && let (Some(old_line), Some(new_line)) =
                (whole(old, old_at, old_piece), whole(new, new_at, new_piece))
        {
            kept.push(Pair {
                old: old_line,
                new: new_line,
            });
        }
        (old_at, new_at) = (old_at + old_piece.len(), new_at + new_piece.len());
    }
    kept
}

/// Disjoint sets of lines, joined as kept code and edits tie them.
struct Sets {
    parents: Vec<usize>,
}

impl Sets {
    fn new(count: usize) -> Self {
        Self {
            parents: (0..count).collect(),
        }
    }

    fn find(&mut self, node: usize) -> usize {
        let mut root = node;
        while let Some(&parent) = self.parents.get(root)
            && parent != root
        {
            root = parent;
        }
        let mut at = node;
        while let Some(parent) = self.parents.get_mut(at)
            && *parent != root
        {
            at = std::mem::replace(parent, root);
        }
        root
    }

    fn union(&mut self, first: usize, second: usize) {
        let (first, second) = (self.find(first), self.find(second));
        if let Some(parent) = self.parents.get_mut(first.max(second)) {
            *parent = first.min(second);
        }
    }
}

/// A word to mark on one side: its bytes in that side's text.
type Word = Range<usize>;

/// A deletion shown deleted: its bytes in the old text, where it stands in the new text,
/// whether its edit deleted code on more than one line, which no line can show, and whether it
/// is indentation a line lost.
#[derive(Debug, Clone)]
struct Deletion {
    word: Word,
    at: usize,
    across: bool,
    indent: bool,
}

/// A whitespace change that only re-indents a line, so the line can show once with it marked.
#[derive(Debug, Clone)]
enum Indent {
    /// The indentation the line gained, in the new text, after the indentation it kept.
    Gained(Word),
    /// The indentation the line lost, in the old text, and where it stands in the new text:
    /// after the indentation the line kept.
    Lost { word: Word, at: usize },
}

/// What a line changed that its marks may leave unshown: changes of its code, in the code's
/// bytes, a change that takes no bytes of it being the place between two where it changed, and
/// whether its line ending changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Unmarked {
    pub code: Vec<Range<usize>>,
    pub ending: bool,
}

/// The steps of a script that marks may leave unshown: a whitespace change, which marks show
/// only as a re-indent shown once, and a change that does not keep its lines' endings, since
/// marks hold none.
///
/// Each step is trimmed of what its two sides share at either end, so a line ending changed
/// before indentation both keep is that ending alone, and a line re-indented is the indentation
/// it gained or lost. A side the step takes no bytes of keeps the place where it changed, unless
/// the other side is whole lines inserted or deleted, which change no line this side keeps.
#[derive(Debug, Default)]
pub(super) struct UnmarkedSteps {
    steps: Vec<UnmarkedStep>,
    /// The length of the old text and of the new text.
    lens: [usize; 2],
}

/// A step no mark shows, trimmed: its bytes on each side, whether an empty side is a place
/// where it changed, and whether it changes a line ending.
#[derive(Debug)]
struct UnmarkedStep {
    sides: [Range<usize>; 2],
    places: bool,
    ending: bool,
}

impl UnmarkedSteps {
    pub(super) fn of(script: Script<'_>) -> Self {
        let steps = script
            .edits
            .iter()
            .filter(|edit| match edit.kind {
                EditKind::Whitespace => true,
                EditKind::Changed => !keeps_endings(script, edit),
                EditKind::Same | EditKind::Layout | EditKind::Rewrap => false,
            })
            .map(|edit| {
                let (old, new) = differing_part(script, edit);
                UnmarkedStep {
                    places: !whole_lines(script.removed, &old) && !whole_lines(script.added, &new),
                    ending: ends_line(script.removed, &old) || ends_line(script.added, &new),
                    sides: [old, new],
                }
            })
            .collect();
        Self {
            steps,
            lens: [script.removed.len(), script.added.len()],
        }
    }

    /// What the line `whole`, of the old side or the new one, whose first `content` bytes are its
    /// code, changed in these steps: the parts of its code they take, the places where a step
    /// that takes no bytes of it changed something other than a line ending, and whether one
    /// changed its ending.
    /// A place at the end of the text is on the last line.
    pub(super) fn on(&self, old: bool, whole: Range<usize>, content: usize) -> Unmarked {
        let side = usize::from(!old);
        let len = self.lens.get(side).copied().unwrap_or_default();
        let code = whole.start..whole.start + content;
        let bytes = |step: &UnmarkedStep| step.sides.get(side).cloned().unwrap_or_default();
        // The steps are in order on both sides.
        let first = self
            .steps
            .partition_point(|step| bytes(step).end < whole.start);
        let mut unmarked = Unmarked::default();
        for step in self.steps.get(first..).unwrap_or_default() {
            let range = bytes(step);
            if range.start > whole.end {
                break;
            }
            if range.is_empty() {
                let at = range.start;
                let here = whole.start <= at && (at < whole.end || at == len);
                if !step.places || !here {
                    continue;
                }
                // A place within the code is where the line changed, even when the step breaks
                // or joins it there; only one at the code's end changes its ending.
                if step.ending && at >= code.end {
                    unmarked.ending = true;
                } else {
                    let at = at.min(code.end) - whole.start;
                    unmarked.code.push(at..at);
                }
            } else if range.start < whole.end && whole.start < range.end {
                let part = range.start.max(code.start)..range.end.min(code.end);
                if !part.is_empty() {
                    unmarked
                        .code
                        .push(part.start - whole.start..part.end - whole.start);
                }
                unmarked.ending |= range.end > code.end;
            }
        }
        unmarked
    }
}

/// Whether `range` of `text` is whole lines: it starts a line and ends one, or the text.
fn whole_lines(text: &str, range: &Range<usize>) -> bool {
    let starts = |at: usize| {
        text.get(..at)
            .is_some_and(|before| before.is_empty() || before.ends_with('\n'))
    };
    !range.is_empty() && starts(range.start) && (starts(range.end) || range.end == text.len())
}

/// Whether `range` of `text` takes a line ending, or the carriage return of one.
fn ends_line(text: &str, range: &Range<usize>) -> bool {
    let bytes = text.get(range.clone()).unwrap_or_default();
    bytes.contains('\n')
        || (bytes.ends_with('\r')
            && text
                .get(range.end..)
                .is_some_and(|rest| rest.starts_with('\n')))
}

/// The bytes of each side of `edit` that differ from the other side's, past what the two share
/// at their start and at their end.
fn differing_part(script: Script<'_>, edit: &Edit) -> (Range<usize>, Range<usize>) {
    let (old, new) = (
        script.removed.get(edit.removed.clone()).unwrap_or_default(),
        script.added.get(edit.added.clone()).unwrap_or_default(),
    );
    let start = shared(old.chars(), new.chars());
    let (old_rest, new_rest) = (
        old.get(start..).unwrap_or_default(),
        new.get(start..).unwrap_or_default(),
    );
    let end = shared(old_rest.chars().rev(), new_rest.chars().rev());
    (
        edit.removed.start + start..edit.removed.end - end,
        edit.added.start + start..edit.added.end - end,
    )
}

/// The bytes of the characters `old` and `new` start with alike.
fn shared(old: impl Iterator<Item = char>, new: impl Iterator<Item = char>) -> usize {
    old.zip(new)
        .take_while(|(old, new)| old == new)
        .map(|(letter, _)| letter.len_utf8())
        .sum()
}

/// Whether `edit` keeps the line endings it touches, so the lines shown once in its place end as
/// the old lines did.
/// It touches them when it removes a line feed, when it replaces code with text that breaks a
/// line on either side, when it inserts a line break after code on its line, which then ends
/// where the old line went on, or when it ends in the carriage return of a line's ending, whose
/// line feed is the next step's.
/// It keeps them when it touches none, as an insertion after a line's indentation does, or when
/// both sides hold the same endings between the same blank and non-blank lines.
fn keeps_endings(script: Script<'_>, edit: &Edit) -> bool {
    let ends_crlf = |text: &str, range: &Range<usize>| {
        text.get(range.clone())
            .is_some_and(|piece| piece.ends_with('\r'))
            && text
                .get(range.end..)
                .is_some_and(|rest| rest.starts_with('\n'))
    };
    let (removed, added) = (
        script.removed.get(edit.removed.clone()).unwrap_or_default(),
        script.added.get(edit.added.clone()).unwrap_or_default(),
    );
    // Only an insertion that breaks a line looks back along its first line.
    let after_code = || {
        script
            .added
            .get(..edit.added.start)
            .and_then(|before| before.rsplit('\n').next())
            .is_some_and(|line| !line.trim().is_empty())
    };
    let touches = removed.contains('\n')
        || (added.contains('\n') && (!removed.is_empty() || after_code()))
        || ends_crlf(script.removed, &edit.removed)
        || ends_crlf(script.added, &edit.added);
    !touches || line_shape(removed).eq(line_shape(added))
}

/// Each line of `text`: whether it is blank, and its ending.
fn line_shape(text: &str) -> impl Iterator<Item = (bool, &str)> {
    text.split_inclusive('\n').map(|piece| {
        let content = piece.trim_end_matches('\n').trim_end_matches('\r');
        (
            content.is_empty(),
            piece.get(content.len()..).unwrap_or_default(),
        )
    })
}

/// The re-indent `edit` makes, if it is one: the line breaks it spans are the same text on both
/// sides, so only the indentation of the line after them changes, and one side's indentation
/// starts with the other's, so the line shown once with the difference marked reads back as
/// both versions.
/// Indentation in tabs against spaces, or a line broken or joined, shows both versions.
fn indent(script: Script<'_>, edit: &Edit) -> Option<Indent> {
    if edit.kind != EditKind::Whitespace {
        return None;
    }
    let removed = script.removed.get(edit.removed.clone())?;
    let added = script.added.get(edit.added.clone())?;
    let breaks = |gap: &str| gap.rfind('\n').map_or(0, |at| at + 1);
    let (old_breaks, new_breaks) = (breaks(removed), breaks(added));
    if removed.get(..old_breaks) != added.get(..new_breaks) {
        return None;
    }
    // Without a line break, the whitespace is indentation only at the start of a line.
    let starts_line = |text: &str, at: usize| {
        text.get(..at)
            .is_some_and(|before| before.is_empty() || before.ends_with('\n'))
    };
    if old_breaks == 0
        && !(starts_line(script.removed, edit.removed.start)
            && starts_line(script.added, edit.added.start))
    {
        return None;
    }
    // Indentation is what stands before code: a line of whitespace alone has nothing to show once.
    let code_follows = |text: &str, at: usize| {
        text.get(at..)
            .and_then(|rest| rest.chars().next())
            .is_some_and(|next| !next.is_whitespace())
    };
    if !code_follows(script.removed, edit.removed.end)
        || !code_follows(script.added, edit.added.end)
    {
        return None;
    }
    let (old_indent, new_indent) = (removed.get(old_breaks..)?, added.get(new_breaks..)?);
    if let Some(gained) = new_indent.strip_prefix(old_indent)
        && !gained.is_empty()
    {
        return Some(Indent::Gained(
            edit.added.end - gained.len()..edit.added.end,
        ));
    }
    if let Some(lost) = old_indent.strip_prefix(new_indent)
        && !lost.is_empty()
    {
        return Some(Indent::Lost {
            word: edit.removed.end - lost.len()..edit.removed.end,
            at: edit.added.end,
        });
    }
    None
}

/// The words the edit script changed on each side, and where each deleted word stands in the
/// new text.
#[derive(Default)]
struct Marks {
    old: Vec<Word>,
    new: Vec<Word>,
    deletions: Vec<Deletion>,
}

impl Marks {
    fn of(script: Script<'_>, old: &Lines<'_>, new: &Lines<'_>) -> Self {
        let mut marks = Self::default();
        for edit in script.edits {
            match (edit.kind, indent(script, edit)) {
                (EditKind::Changed, _) => {}
                (_, Some(Indent::Gained(word))) => {
                    marks.new.push(word);
                    continue;
                }
                (_, Some(Indent::Lost { word, at })) => {
                    marks.deletions.push(Deletion {
                        word: word.clone(),
                        at,
                        across: false,
                        indent: true,
                    });
                    marks.old.push(word);
                    continue;
                }
                (_, None) => continue,
            }
            let old_words = old.parts(&edit.removed);
            let new_words = new.parts(&edit.added);
            // One line's code replaced by another's marks only what differs, of a word what it
            // gained or lost: `ThreadItem` to `ThreadItemVariant` adds `Variant`, and a comment
            // that gained a word marks that word.
            if let ([old_word], [new_word]) = (old_words.as_slice(), new_words.as_slice()) {
                let PairMarks { deleted, inserted } = pair_marks(
                    script.removed.get(old_word.clone()).unwrap_or_default(),
                    script.added.get(new_word.clone()).unwrap_or_default(),
                );
                for (part, at) in deleted {
                    let part = old_word.start + part.start..old_word.start + part.end;
                    marks.deletions.push(Deletion {
                        word: part.clone(),
                        at: new_word.start + at,
                        across: false,
                        indent: false,
                    });
                    marks.old.push(part);
                }
                marks.new.extend(
                    inserted
                        .into_iter()
                        .map(|part| new_word.start + part.start..new_word.start + part.end),
                );
                continue;
            }
            let at = new_words
                .first()
                .map_or(edit.added.start, |word| word.start);
            let across = old_words.len() > 1;
            for word in old_words {
                marks.deletions.push(Deletion {
                    word: word.clone(),
                    at,
                    across,
                    indent: false,
                });
                marks.old.push(word);
            }
            marks.new.extend(new_words);
        }
        marks
    }
}

/// What a line's code replaced by another's marks, in the bytes of each.
#[derive(Debug, Default)]
struct PairMarks {
    /// The parts of the old code it deleted, each with where it stands in the new code.
    deleted: Vec<(Range<usize>, usize)>,
    /// The parts of the new code it inserted.
    inserted: Vec<Range<usize>>,
}

/// What a line's code `old` replaced by `new` marks. A word that is part of the other marks
/// only what the longer adds; other text marks the words that differ; and text too long to
/// align marks whole.
fn pair_marks(old: &str, new: &str) -> PairMarks {
    const SHORTEST: usize = 3;
    let around = |longer: &str, at: usize, len: usize| -> Vec<Range<usize>> {
        [0..at, at + len..longer.len()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect()
    };
    if old.len() >= SHORTEST
        && let Some(at) = new.find(old)
    {
        return PairMarks {
            deleted: Vec::new(),
            inserted: around(new, at, old.len()),
        };
    }
    if new.len() >= SHORTEST
        && let Some(at) = old.find(new)
    {
        // A part before the kept text stands before it, one after it after it.
        let deleted = around(old, at, new.len())
            .into_iter()
            .map(|part| {
                let stands = if part.start == 0 { 0 } else { new.len() };
                (part, stands)
            })
            .collect();
        return PairMarks {
            deleted,
            inserted: Vec::new(),
        };
    }
    word_marks(old, new).unwrap_or_else(|| PairMarks {
        deleted: std::iter::once((0..old.len(), 0)).collect(),
        inserted: std::iter::once(0..new.len()).collect(),
    })
}

/// The words `old` and `new` do not share, whitespace too, aligned word by word: each run of
/// deleted words of `old` with where it stands in `new`, before what took its place, and each
/// run of inserted words of `new`; `None` when they share no word of letters or digits, whose
/// marks would split code into characters, or are too long to align.
fn word_marks(old: &str, new: &str) -> Option<PairMarks> {
    let (old_words, new_words) = (words::words(old), words::words(new));
    let old_texts: Vec<&str> = old_words
        .iter()
        .map(|word| old.get(word.clone()).unwrap_or_default())
        .collect();
    let new_texts: Vec<&str> = new_words
        .iter()
        .map(|word| new.get(word.clone()).unwrap_or_default())
        .collect();
    let matched = words::lcs(&old_texts, &new_texts)?;
    if !matched.iter().any(|pair| {
        old_texts
            .get(pair.old)
            .is_some_and(|word| word.chars().any(char::is_alphanumeric))
    }) {
        return None;
    }
    let mut marks = PairMarks::default();
    let (mut i, mut j) = (0, 0);
    let ends = matched
        .into_iter()
        .map(|pair| (pair.old, pair.new))
        .chain(std::iter::once((old_words.len(), new_words.len())));
    for (old_end, new_end) in ends {
        let stands = new_words.get(j).map_or(new.len(), |word| word.start);
        for word in old_words.get(i..old_end).unwrap_or_default() {
            match marks.deleted.last_mut() {
                // Words deleted together show as one.
                Some((last, _)) if last.end == word.start => last.end = word.end,
                _ => marks.deleted.push((word.clone(), stands)),
            }
        }
        for word in new_words.get(j..new_end).unwrap_or_default() {
            match marks.inserted.last_mut() {
                Some(last) if last.end == word.start => last.end = word.end,
                _ => marks.inserted.push(word.clone()),
            }
        }
        (i, j) = (old_end + 1, new_end + 1);
    }
    Some(marks)
}

/// New line `line`, `content`, paired with `old`, with the `ghosts` (where each stands, and its
/// text) spliced in before whatever stands there, and its `inserted` words moved past them.
/// No ghost stands inside an inserted word: a deletion stands where the words that took its
/// place start.
fn splice(
    line: usize,
    old: Option<usize>,
    content: &str,
    inserted: &[Range<usize>],
    ghosts: &[(usize, &str)],
    unchanged: bool,
) -> Shown {
    let mut text = String::with_capacity(content.len());
    let mut deleted = Vec::new();
    let mut at = 0;
    for (ghost_at, ghost) in ghosts {
        text.push_str(content.get(at..*ghost_at).unwrap_or_default());
        deleted.push(text.len()..text.len() + ghost.len());
        text.push_str(ghost);
        at = *ghost_at;
    }
    text.push_str(content.get(at..).unwrap_or_default());
    let inserted = inserted
        .iter()
        .map(|word| {
            let shift: usize = ghosts
                .iter()
                .filter(|(ghost_at, _)| *ghost_at <= word.start)
                .map(|(_, ghost)| ghost.len())
                .sum();
            word.start + shift..word.end + shift
        })
        .collect();
    Shown::Once {
        line,
        old,
        text,
        inserted,
        deleted,
        unchanged,
    }
}

/// Whether every mark of a line shown once starts and ends between whole characters as a
/// screen draws them, so no mark splits a letter from the accent or joiner that completes it.
fn whole_characters(shown: &Shown) -> bool {
    let Shown::Once {
        text,
        inserted,
        deleted,
        ..
    } = shown
    else {
        return true;
    };
    let mut boundaries: Vec<usize> = text.grapheme_indices(true).map(|(at, _)| at).collect();
    boundaries.push(text.len());
    inserted.iter().chain(deleted).all(|mark| {
        [mark.start, mark.end]
            .iter()
            .all(|at| boundaries.binary_search(at).is_ok())
    })
}

#[cfg(test)]
pub(super) mod tests {
    use indoc::indoc;
    use review_core::analysis::{Edit, LineRange};

    use super::*;

    /// A chunk whose edit script is `steps`, each a kind with its old and its new text.
    fn chunk(steps: &[(EditKind, &str, &str)]) -> Chunk {
        let (mut removed, mut added) = (String::new(), String::new());
        let mut edits = Vec::new();
        for &(kind, old, new) in steps {
            edits.push(Edit {
                kind,
                removed: removed.len()..removed.len() + old.len(),
                added: added.len()..added.len() + new.len(),
            });
            removed.push_str(old);
            added.push_str(new);
        }
        Chunk {
            old: LineRange {
                start: 0,
                len: removed.lines().count(),
            },
            new: LineRange {
                start: 0,
                len: added.lines().count(),
            },
            removed,
            added,
            edits,
            whitespace_only: false,
            context: String::new(),
        }
    }

    use EditKind::{Changed, Layout, Same, Whitespace};

    /// Each line as it shows, with its marks spelled out: `~` once, its inserted words in `[]`
    /// and its deleted ones in `{}`; `-` removed and `+` added, their words in `[]`.
    fn shapes(chunk: &Chunk) -> Vec<String> {
        let line = |text: &str, line: usize| text.lines().nth(line).unwrap_or_default().to_owned();
        let marked = |text: &str, marks: &[(Range<usize>, char, char)]| {
            let mut out = String::new();
            for (at, letter) in text.char_indices() {
                for (range, open, _) in marks {
                    if range.start == at {
                        out.push(*open);
                    }
                }
                out.push(letter);
                for (range, _, close) in marks {
                    if range.end == at + letter.len_utf8() {
                        out.push(*close);
                    }
                }
            }
            out
        };
        lines(Script::of(chunk), true)
            .into_iter()
            .map(|shown| match shown {
                Shown::Removed {
                    line: at, words, ..
                } => {
                    let marks: Vec<_> = words.into_iter().map(|word| (word, '[', ']')).collect();
                    format!("- {}", marked(&line(&chunk.removed, at), &marks))
                }
                Shown::Added {
                    line: at, words, ..
                } => {
                    let marks: Vec<_> = words.into_iter().map(|word| (word, '[', ']')).collect();
                    format!("+ {}", marked(&line(&chunk.added, at), &marks))
                }
                Shown::Once {
                    text,
                    inserted,
                    deleted,
                    ..
                } => {
                    let marks: Vec<_> = inserted
                        .into_iter()
                        .map(|word| (word, '[', ']'))
                        .chain(deleted.into_iter().map(|word| (word, '{', '}')))
                        .collect();
                    format!("~ {}", marked(&text, &marks))
                }
            })
            .collect()
    }

    /// Checks that the rows of `script` read back as its old version and its new one, each
    /// without the layout the proof showed means nothing and a comment's rewrap: a line shown
    /// once gives the old version all but what it inserted, and the new version all but what it
    /// deleted.
    /// Returns how many lines shown once inserted and deleted something.
    pub(in crate::rows) fn read_back(script: Script<'_>) -> (usize, usize) {
        let layout = |side: fn(&Edit) -> &Range<usize>| -> Vec<Range<usize>> {
            script
                .edits
                .iter()
                .filter(|edit| matches!(edit.kind, Layout | EditKind::Rewrap))
                .map(|edit| side(edit).clone())
                .collect()
        };
        let (old_layout, new_layout) = (layout(|edit| &edit.removed), layout(|edit| &edit.added));
        let in_any =
            |ranges: &[Range<usize>], at: usize| ranges.iter().any(|range| range.contains(&at));
        // The bytes of `text` in `bytes`, but its layout.
        let read = |out: &mut String, text: &str, bytes: Range<usize>, layout: &[Range<usize>]| {
            for (at, letter) in text.get(bytes.clone()).unwrap_or_default().char_indices() {
                if !in_any(layout, bytes.start + at) {
                    out.push(letter);
                }
            }
        };
        let (old_side, new_side) = (Lines::new(script.removed), Lines::new(script.added));
        let line_bytes =
            |lines: &Lines<'_>, line: usize| lines.starts[line]..lines.starts[line + 1];
        let (mut old, mut new) = (String::new(), String::new());
        let (mut inserting, mut deleting) = (0, 0);
        for shown in lines(script, true) {
            match shown {
                Shown::Removed { line, .. } => {
                    read(
                        &mut old,
                        script.removed,
                        line_bytes(&old_side, line),
                        &old_layout,
                    );
                }
                Shown::Added { line, .. } => {
                    read(
                        &mut new,
                        script.added,
                        line_bytes(&new_side, line),
                        &new_layout,
                    );
                }
                Shown::Once {
                    line,
                    text,
                    inserted,
                    deleted,
                    ..
                } => {
                    inserting += usize::from(!inserted.is_empty());
                    deleting += usize::from(!deleted.is_empty());
                    // Each byte of `text` but deleted text is the next byte of the line.
                    let mut at = new_side.content(line).start;
                    for (shown_at, letter) in text.char_indices() {
                        if in_any(&deleted, shown_at) {
                            old.push(letter);
                            continue;
                        }
                        if !in_any(&new_layout, at) {
                            new.push(letter);
                            if !in_any(&inserted, shown_at) {
                                old.push(letter);
                            }
                        }
                        at += letter.len_utf8();
                    }
                    // The line's ending, the same on both sides unless it is layout.
                    let ending = new_side.content(line).end..new_side.starts[line + 1];
                    read(&mut new, script.added, ending.clone(), &new_layout);
                    read(&mut old, script.added, ending, &new_layout);
                }
            }
        }
        let mut expected = (String::new(), String::new());
        read(
            &mut expected.0,
            script.removed,
            0..script.removed.len(),
            &old_layout,
        );
        read(
            &mut expected.1,
            script.added,
            0..script.added.len(),
            &new_layout,
        );
        assert_eq!((old, new), expected, "{script:?}");
        (inserting, deleting)
    }

    /// Every chunk of every revision of the demo shows all it changed, byte for byte, as
    /// [`read_back`] reads its rows, and a whitespace change other than a re-indent always shows
    /// both versions.
    #[test]
    fn every_change_of_the_demo_shows() {
        // How many lines shown once inserted and deleted something, so the check checks.
        let (mut inserting, mut deleting) = (0, 0);
        for revision in 1..=3 {
            let (_dir, review) = super::super::tests::demo_review(revision);
            let history = review.history().unwrap();
            let view = history.current_view().unwrap();
            for chunk in view.diff().units.iter().filter_map(|unit| unit.chunk()) {
                let (inserted, deleted) = read_back(Script::of(chunk));
                inserting += inserted;
                deleting += deleted;
                let old_side = Lines::new(&chunk.removed);
                let removed: Vec<usize> = lines(Script::of(chunk), true)
                    .into_iter()
                    .filter_map(|shown| match shown {
                        Shown::Removed { line, .. } => Some(line),
                        _ => None,
                    })
                    .collect();
                // A re-indent shows as marks, which the read back already checks.
                for edit in chunk.edits.iter().filter(|edit| {
                    edit.kind == Whitespace && indent(Script::of(chunk), edit).is_none()
                }) {
                    assert!(
                        old_side
                            .span(&edit.removed)
                            .all(|line| removed.contains(&line)),
                        "{chunk:?}"
                    );
                }
            }
        }
        assert!(inserting > 0 && deleting > 0, "{inserting} {deleting}");
    }

    /// Code wrapped in a call and rewrapped shows once, only what the wrapping inserted marked,
    /// and of a renamed word only what it gained.
    #[test]
    fn a_wrapped_call_shows_once() {
        let chunk = chunk(&[
            (Same, "    ", "    "),
            (Changed, "ThreadItem", "item(ThreadItemVariant"),
            (Same, "::Reasoning(Box::new(", "::Reasoning(Box::new("),
            (Layout, "", "\n        "),
            (Same, "ReasoningThreadItem {", "ReasoningThreadItem {"),
            (Layout, "\n        ", "\n            "),
            (Same, "id: id,", "id: id,"),
            (Layout, "\n    ", "\n        "),
            (Same, "}", "}"),
            (Changed, "", ","),
            (Layout, "", "\n    "),
            (Changed, "", ")"),
            (Same, "))\n", "))\n"),
        ]);
        assert_eq!(
            shapes(&chunk),
            [
                "~     [item(]ThreadItem[Variant]::Reasoning(Box::new(",
                "~         ReasoningThreadItem {",
                "~             id: id,",
                "~         }[,]",
                "~     [)]))",
            ]
        );
    }

    /// A string whose quotes changed beside an edit joins its old line and its new one as kept
    /// code does, so a line that holds nothing else shows once, and its quotes are not marked.
    #[test]
    fn code_compared_alike_shows_once() {
        let chunk = chunk(&[
            (Same, "call(\n  ", "call(\n  "),
            (Layout, "'a'", r#""a""#),
            (Same, "\n) + ", "\n) + "),
            (Changed, "1", "2"),
            (Same, "\n", "\n"),
        ]);
        assert_eq!(shapes(&chunk), ["~ call(", r#"~   "a""#, "~ ) + {1}[2]"]);
    }

    /// A long run of re-indented lines, which mark nothing, takes nothing of the word budget
    /// side by side either: an edit after it, shown in two versions, marks only the words that
    /// differ from the line it pairs with in both layouts, however small the budget.
    #[test]
    fn layout_only_pairs_leave_the_word_budget_to_edits() {
        let kept: Vec<String> = (0..20)
            .map(|line| format!("let value_{line} = {line};\n"))
            .collect();
        let mut steps: Vec<(EditKind, &str, &str)> = Vec::new();
        for line in &kept {
            steps.extend([(Layout, "", "    "), (Same, line.as_str(), line.as_str())]);
        }
        // One change across two lines marks all it replaced on each of them.
        steps.extend([
            (Same, "call(", "call("),
            (
                Changed,
                indoc! {"
                    alpha, beta, gamma);
                    finish(one"},
                indoc! {"
                    alpha, delta, gamma);
                    finish(two"},
            ),
            (Same, ");\n", ");\n"),
        ]);
        let chunk = chunk(&steps);
        // What each removed or added line past the re-indented ones marks.
        let edits = |once: bool| -> Vec<(bool, usize, Vec<String>)> {
            let marked = |text: &str, line: usize, words: Vec<Range<usize>>| {
                let line = text.lines().nth(line).unwrap_or_default();
                words
                    .into_iter()
                    .map(|word| line[word].to_owned())
                    .collect()
            };
            lines_within(Script::of(&chunk), once, 500)
                .into_iter()
                .filter_map(|shown| match shown {
                    Shown::Removed { line, words, .. } if line >= 20 => {
                        Some((true, line, marked(&chunk.removed, line, words)))
                    }
                    Shown::Added { line, words, .. } if line >= 20 => {
                        Some((false, line, marked(&chunk.added, line, words)))
                    }
                    _ => None,
                })
                .collect()
        };
        let unified = edits(true);
        let words = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect();
        assert_eq!(
            unified,
            [
                (true, 20, words(&["beta"])),
                (true, 21, words(&["one"])),
                (false, 20, words(&["delta"])),
                (false, 21, words(&["two"])),
            ]
        );
        let mut side_by_side = edits(false);
        side_by_side.sort_by_key(|&(old, line, _)| (!old, line));
        assert_eq!(side_by_side, unified);
    }

    /// A short deletion shows deleted where it stood, before what took its place.
    #[test]
    fn a_short_deletion_shows_in_place() {
        let chunk = chunk(&[
            (
                Same,
                "let shift = self.attempt.min(",
                "let shift = self.attempt.min(",
            ),
            (Changed, "32", "20"),
            (Same, ");\n", ");\n"),
        ]);
        assert_eq!(
            shapes(&chunk),
            ["~ let shift = self.attempt.min({32}[20]);"]
        );
    }

    /// The shapes of every chunk of a review changing `path` from `old` to `new`.
    fn reviewed(path: &str, old: &str, new: &str) -> Vec<Vec<String>> {
        let dir = tempfile::tempdir().unwrap();
        let review = crate::testing::review_of(dir.path(), &[(path, old)], &[(path, new)]);
        let history = review.history().unwrap();
        let view = history.current_view().unwrap();
        view.diff()
            .units
            .iter()
            .filter_map(|unit| unit.chunk())
            .map(shapes)
            .collect()
    }

    /// A string reworded in several places shows its old line above its new one, each with its
    /// changed words marked, since splicing them would interleave two sentences word by word;
    /// one short change in a string still shows once.
    #[test]
    fn a_line_reworded_in_several_places_shows_both_versions() {
        let old = indoc! {r#"
            {
              "id": 7,
              "en": "Ledger entries and shipping costs"
            }
        "#};
        let new = indoc! {r#"
            {
              "id": 7,
              "en": "Audits compare booked ledger with shipping costs"
            }
        "#};
        assert_eq!(
            reviewed("changelog.json", old, new),
            [[
                r#"-   "en": "[Ledger entries and] shipping costs""#,
                r#"+   "en": "[Audits compare booked ledger with ]shipping costs""#,
            ]]
        );
        let renamed = new.replace("booked", "posted");
        assert_eq!(
            reviewed("changelog.json", new, &renamed),
            [[r#"~   "en": "Audits compare {booked}[posted] ledger with shipping costs""#]]
        );
    }

    /// A short word replaced by a long one at one place, with an insertion just before it,
    /// shows both versions: what it deletes and what it inserts there count together against
    /// the budget, however the marks before it join for painting.
    #[test]
    fn a_long_replacement_at_one_place_shows_both_versions() {
        let old = indoc! {r#"
            {
              "id": 7,
              "en": "Default low for external accounts"
            }
        "#};
        let new = old.replace(
            "Default low",
            "Default: maximum_throughput_for_priority_accounts",
        );
        let shapes = reviewed("settings.json", old, &new);
        assert!(
            shapes.iter().flatten().all(|line| !line.starts_with('~')),
            "{shapes:#?}"
        );
    }

    /// The same short correction at two places of a line, as the demo's `40` to `55` in one
    /// assertion, shows both versions too: a line shown once may hold old text at one place
    /// only, which costs this line its compact form but never hides a change.
    #[test]
    fn a_correction_at_two_places_shows_both_versions() {
        let old = indoc! {"
            fn check() {
                assert_eq!(release(JobId(1), 40), Some(40));
            }
        "};
        let new = old.replace("40", "55");
        assert_eq!(
            reviewed("check.rs", old, &new),
            [[
                "-     assert_eq!(release(JobId(1), [40]), Some([40]));",
                "+     assert_eq!(release(JobId(1), [55]), Some([55]));",
            ]]
        );
    }

    /// A comment, one token, marks only the words that changed: one it gained, and, where the
    /// two share no word, all that changed.
    #[test]
    fn a_reworded_comment_marks_its_words() {
        let gained = chunk(&[
            (
                Changed,
                "/// The queue was full.",
                "/// The ready queue was full.",
            ),
            (Same, "\n", "\n"),
        ]);
        assert_eq!(shapes(&gained), ["~ /// The [ready ]queue was full."]);
        let reworded = chunk(&[
            (
                Same,
                "/* Drives its C interface",
                "/* Drives its C interface",
            ),
            (Changed, ", as a", ": the FFI"),
            (Same, " smoke test. */\n", " smoke test. */\n"),
        ]);
        assert_eq!(
            shapes(&reworded),
            ["~ /* Drives its C interface{, as a}[: the FFI] smoke test. */"]
        );
    }

    /// A string whose only change is its spacing marks that spacing, and an accent added to or
    /// deleted from a letter, which no mark can cover apart from the letter, shows both versions.
    #[test]
    fn every_changed_byte_shows() {
        let spaced = chunk(&[
            (Same, r#"say(""#, r#"say(""#),
            (Changed, "hello world", "hello  world"),
            (Same, "\");\n", "\");\n"),
        ]);
        assert_eq!(shapes(&spaced), [r#"~ say("hello{ }[  ]world");"#]);
        for (old, new) in [("Cafe\u{301}", "Cafe"), ("Cafe", "Cafe\u{301}")] {
            let accent = chunk(&[
                (Same, r#"say(""#, r#"say(""#),
                (Changed, old, new),
                (Same, "\");\n", "\");\n"),
            ]);
            let shown = shapes(&accent);
            assert!(
                shown.len() == 2 && shown[0].starts_with('-') && shown[1].starts_with('+'),
                "{shown:?}"
            );
        }
    }

    /// Groups that show both versions, and the lines between them, show as one block, old above
    /// new, as a rewrite reads best.
    /// A line deleted whole among them marks nothing, as its color says it is gone, while the
    /// lines that keep code mark what they changed.
    #[test]
    fn a_rewrite_shows_its_old_code_above_its_new_code() {
        let rewrite = chunk(&[
            (Same, "x ", "x "),
            (Changed, "verylongdeletedtext", "short"),
            (Same, "\n", "\n"),
            (Changed, "    removed line\n", ""),
            (Same, "y ", "y "),
            (Changed, "anotherlongdeletion", "tiny"),
            (Same, "\n", "\n"),
        ]);
        assert_eq!(
            shapes(&rewrite),
            [
                "- x [verylongdeletedtext]",
                "-     removed line",
                "- y [anotherlongdeletion]",
                "+ x [short]",
                "+ y [tiny]"
            ]
        );
    }

    /// A line replaced by a block of new lines, its call moved into a `let` below a new comment,
    /// marks nothing on the new comment, which its color says is new whole, and marks what
    /// changed on the lines that keep some of its code.
    #[test]
    fn new_lines_mark_only_beside_kept_code() {
        let before = indoc! {"
            // Retry once.
            let verdict ="};
        let after = indoc! {"
            ;
            match verdict"};
        let chunk = chunk(&[
            (Changed, "match", before),
            (Same, " check(request)", " check(request)"),
            (Changed, "", after),
            (Same, " {\n", " {\n"),
        ]);
        assert_eq!(
            shapes(&chunk),
            [
                "- [match] check(request) {",
                "+ // Retry once.",
                "+ [let verdict =] check(request)[;]",
                "+ [match verdict] {",
            ]
        );
    }

    /// Side by side keeps each group's lines together, after the lines before it, so a new
    /// comment above a changed line faces padding and the two versions of the line face each
    /// other.
    #[test]
    fn side_by_side_pairs_each_group_on_its_own() {
        let commented = chunk(&[
            (Changed, "", "    // Nothing to spread.\n"),
            (Same, "    if ceiling ", "    if ceiling "),
            (Changed, "== 0", "<= 1"),
            (Same, " {\n", " {\n"),
        ]);
        let kinds: Vec<(&str, usize)> = lines(Script::of(&commented), false)
            .iter()
            .map(|shown| match shown {
                Shown::Removed { line, .. } => ("-", *line),
                Shown::Added { line, .. } => ("+", *line),
                Shown::Once { line, .. } => ("~", *line),
            })
            .collect();
        assert_eq!(kinds, [("+", 0), ("-", 0), ("+", 1)]);
    }

    /// A line that would delete more than it keeps shows its old version above its new one.
    #[test]
    fn a_heavy_replacement_shows_both_versions() {
        let chunk = chunk(&[
            (Same, "let ", "let "),
            (Changed, "width", "height"),
            (Same, " = ", " = "),
            (Changed, "3", "4"),
            (Same, ";\n", ";\n"),
        ]);
        assert_eq!(
            shapes(&chunk),
            ["- let [width] = [3];", "+ let [height] = [4];"]
        );
    }

    /// On a line that shows whole, changed words with only spaces between them mark as one run.
    #[test]
    fn changed_words_mark_as_one_run() {
        let reworded = chunk(&[
            (
                Changed,
                "/// Writes the ledger to the legacy file.",
                "/// Returns the accounts that differ.",
            ),
            (Same, "\n", "\n"),
        ]);
        assert_eq!(
            shapes(&reworded),
            [
                "- /// [Writes] the [ledger to the legacy file].",
                "+ /// [Returns] the [accounts that differ]."
            ]
        );
    }

    /// A re-indent the proof cannot show means nothing, such as a dedent in Python, shows once
    /// with the indentation it lost shown deleted as a change of its own, even beside a rename, and
    /// the indentation a line gained marked.
    #[test]
    fn a_reindent_shows_once_with_its_indentation_marked() {
        let dedented = chunk(&[
            (Whitespace, "    ", ""),
            (Changed, "send", "deliver"),
            (Same, "(payload)\n", "(payload)\n"),
        ]);
        assert_eq!(shapes(&dedented), ["~ {    }{send}[deliver](payload)"]);
        let indented = chunk(&[(Whitespace, "  ", "      "), (Same, "x: 1\n", "x: 1\n")]);
        assert_eq!(shapes(&indented), ["~   [    ]x: 1"]);
    }

    /// Any other whitespace change the proof cannot show means nothing shows both versions:
    /// indentation in tabs against spaces, or a line broken anew.
    #[test]
    fn a_whitespace_change_shows_both_versions() {
        let tabbed = chunk(&[
            (Whitespace, "    ", "\t"),
            (Same, "send(payload)\n", "send(payload)\n"),
        ]);
        assert_eq!(
            shapes(&tabbed),
            ["-     send(payload)", "+ \tsend(payload)"]
        );
        let broken = chunk(&[
            (Same, "a", "a"),
            (Whitespace, " ", "\n"),
            (Same, "b\n", "b\n"),
        ]);
        assert_eq!(shapes(&broken), ["- a b", "+ a", "+ b"]);
        // A line of whitespace alone, without a line ending, is no indentation of code.
        let spaces = chunk(&[(Whitespace, "  ", "    ")]);
        assert_eq!(shapes(&spaces), ["-   ", "+     "]);
    }

    /// A whitespace change and a changed line ending are what a line changed that no mark
    /// shows, trimmed of what the two sides share: the space a line lost and the place where the
    /// other side lost it, a carriage return before a kept line feed and the final newline a file
    /// dropped, on the lines that hold them. A re-indent's line ending before it is no change, a
    /// line deleted whole changes no line after it, and a space added at the end of a file
    /// without a final newline is a place in its code, not a changed ending.
    #[test]
    fn unmarked_changes_are_what_differs() {
        let on = |chunk: &Chunk, old: bool, line: usize| {
            let lines = Lines::new(if old { &chunk.removed } else { &chunk.added });
            UnmarkedSteps::of(Script::of(chunk)).on(
                old,
                lines.whole(line),
                lines.content(line).len(),
            )
        };
        let changed = |code: &[Range<usize>], ending: bool| Unmarked {
            code: code.to_vec(),
            ending,
        };
        let place = |at: usize| changed(std::slice::from_ref(&(at..at)), false);
        let spaced = chunk(&[
            (Same, "a", "a"),
            (Whitespace, "  ", " "),
            (Same, "b", "b"),
            (Whitespace, "\r\n", "\n"),
            (Same, "c", "c"),
            (Whitespace, "\n", ""),
        ]);
        assert_eq!(
            on(&spaced, true, 0),
            changed(std::slice::from_ref(&(2..3)), true)
        );
        assert_eq!(on(&spaced, true, 1), changed(&[], true));
        assert_eq!(
            on(&spaced, false, 0),
            changed(std::slice::from_ref(&(2..2)), true)
        );
        assert_eq!(on(&spaced, false, 1), changed(&[], true));
        let indented = chunk(&[
            (Same, "a", "a"),
            (Whitespace, "\n  ", "\n    "),
            (Same, "b\n", "b\n"),
        ]);
        assert_eq!(on(&indented, true, 0), Unmarked::default());
        assert_eq!(on(&indented, true, 1), place(2));
        assert_eq!(on(&indented, false, 0), Unmarked::default());
        assert_eq!(
            on(&indented, false, 1),
            changed(std::slice::from_ref(&(2..4)), false)
        );
        let deleted = chunk(&[
            (Changed, "obsolete\n", ""),
            (Same, "alpha gamma\n", "alpha gamma\n"),
        ]);
        assert_eq!(on(&deleted, false, 0), Unmarked::default());
        // A line split in two: the old line changed where it broke, not at its ending.
        let split = chunk(&[
            (Same, "key:", "key:"),
            (Whitespace, "", "\n"),
            (Same, "value and more\n", "value and more\n"),
        ]);
        assert_eq!(on(&split, true, 0), place(4));
        let trailing = chunk(&[(Same, "alpha beta", "alpha beta"), (Whitespace, "", " ")]);
        assert_eq!(on(&trailing, true, 0), place(10));
        assert_eq!(
            on(&trailing, false, 0),
            changed(std::slice::from_ref(&(10..11)), false)
        );
    }

    /// A deletion across lines shows both versions; a line deleted whole is a removed line of
    /// its own, beside lines that show once.
    #[test]
    fn deleted_lines_show_removed() {
        let second = indoc! {"
            ,
                 second"};
        let across = chunk(&[
            (Same, "call(first", "call(first"),
            (Changed, second, ""),
            (Same, ");\n", ");\n"),
        ]);
        assert_eq!(
            shapes(&across),
            ["- call(first[,]", "- [     second]);", "+ call(first);"]
        );
        let whole = chunk(&[
            (Same, "a(", "a("),
            (Changed, "", "b"),
            (Same, ");\n", ");\n"),
            (Changed, "gone();", ""),
            (Layout, "\n", ""),
            (Same, "c();\n", "c();\n"),
        ]);
        assert_eq!(shapes(&whole), ["~ a([b]);", "- gone();", "~ c();"]);
    }
}
