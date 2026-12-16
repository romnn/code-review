//! Insertions: proof that a file's newer version is its older one with items inserted in one
//! place, the code around them where it was.
//!
//! Text alone cannot show that code around inserted lines stays where it was: inserting
//! `function later() {` above two calls and `}` below them, or `}` and `function extracted() {`
//! between two, moves the calls into another function while every line around them stays.
//! So the proof has two parts:
//!
//! - **One cut.** Compared as exact lines, terminators included, the newer version is the older
//!   one with lines inserted at exactly one place.
//!   With `n` older lines, a common prefix of `p` lines and a common suffix of `s`, the places
//!   that fit are `n - s` to `p`, and there must be one.
//!   Every older line then has an exact image in the newer version.
//! - **One run of items.** The two syntax trees, both without parse errors, are walked together.
//!   Every node of the older tree matches a node of the newer one in order under the matched
//!   parent, of the same kind and field, and every token, literal and comment has the same text
//!   at the image of its place.
//!   The newer tree holds exactly one more run of consecutive complete children of one matched
//!   parent, lying in the inserted lines, which the insertion table lets an insertion add to
//!   that parent: statements of a block, or attributes of a JSX tag, which comments may come
//!   with.
//!   A run is never all comments, and never follows a child that belongs to what follows it, a
//!   comment or a Rust attribute, which would then belong to the inserted code; a Rust attribute
//!   is never inserted, as it would belong to the code after it.
//!   The rest of the inserted lines hold no token.
//!
//! A literal is compared by its text, so nothing is inserted inside a string, and a Rust macro's
//! token tree is no list the table names, so nothing is inserted in it either.
//! Positions are checked on tokens only, so a Python block may start at a statement inserted
//! first in it.
//! Neither half suffices alone: an inserted wrapper passes the first, and a second, distant edit
//! defeats the image of every line.

use std::ops::Range;

use super::Language;
use super::placement::{Pair, Placed, Syntax, charge};

/// A list an insertion may add items to without changing what the code around them is.
#[derive(Debug)]
pub(super) struct Insertable {
    /// The list's kind.
    pub(super) parent: &'static str,
    /// The kinds of the items the omission table leaves out of the list that belong to what
    /// follows them, such as Rust attributes: none of them may be inserted, and nothing may be
    /// inserted right after one.
    pub(super) attaching: &'static [&'static str],
    /// Whether comments may come with the items inserted, as beside a JSX tag's attributes.
    pub(super) comments: bool,
}

impl Insertable {
    /// Marks `child`, a child of this list of kind `kind`, as one an insertion may add, or as
    /// one that belongs to what follows it.
    pub(super) fn mark(&self, child: &mut Syntax, kind: &str) {
        child.attaching = child.comment || self.attaching.contains(&kind);
        child.insertable = if child.comment {
            self.comments
        } else {
            child.item && !child.attaching
        };
    }
}

const RUST: &[Insertable] = &[
    // The statements of a block; an attribute belongs to the statement after it.
    Insertable {
        parent: "block",
        attaching: &["attribute_item", "inner_attribute_item"],
        comments: false,
    },
];

const PYTHON: &[Insertable] = &[
    // The statements of a block.
    Insertable {
        parent: "block",
        attaching: &[],
        comments: false,
    },
];

/// The lists of JavaScript, TypeScript and TSX, which the TypeScript and TSX grammars share.
const ECMASCRIPT: &[Insertable] = &[
    // The statements of a block.
    Insertable {
        parent: "statement_block",
        attaching: &[],
        comments: false,
    },
];

/// The lists only the TSX grammar, which JavaScript and TSX use, has kinds for.
const JSX: &[Insertable] = &[
    // A tag's attributes, each with the comments that explain it.
    Insertable {
        parent: "jsx_opening_element",
        attaching: &[],
        comments: true,
    },
    Insertable {
        parent: "jsx_self_closing_element",
        attaching: &[],
        comments: true,
    },
];

/// The insertion table of `language`'s grammar: the lists an insertion may add items to.
///
/// It is read narrowly: every list it names is also in the omission table, whose entry decides
/// which children are items, and a list it does not name takes no insertion.
/// Go is not named, as its statements end in tokens of their list rather than of their own.
pub(super) fn insertable(language: Language) -> impl Iterator<Item = &'static Insertable> {
    let (table, jsx): (&[Insertable], &[Insertable]) = match language {
        Language::Rust => (RUST, &[]),
        Language::Python => (PYTHON, &[]),
        Language::JavaScript | Language::Tsx => (ECMASCRIPT, JSX),
        Language::TypeScript => (ECMASCRIPT, &[]),
        Language::Go | Language::Json | Language::Toml | Language::Markdown => (&[], &[]),
    };
    table.iter().chain(jsx)
}

/// Where lines were inserted into a file's older version to make its newer one, at a place the
/// two versions' lines tell apart from every other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Insertion {
    /// The older line the inserted lines go before, or the older line count at the end.
    cut: usize,
    /// How many lines were inserted.
    lines: usize,
    /// The byte the inserted lines start at, in both versions.
    at: usize,
    /// How many bytes were inserted.
    bytes: usize,
}

impl Insertion {
    /// The insertion that turns `older` into `newer`, when lines were inserted at exactly one
    /// place, as exact lines with their terminators tell, or `None`.
    pub(crate) fn between(older: &str, newer: &str) -> Option<Self> {
        let lines = |text| str::split_inclusive(text, '\n');
        let older_count = lines(older).count();
        let inserted = lines(newer)
            .count()
            .checked_sub(older_count)
            .filter(|&inserted| inserted > 0)?;
        let prefix = lines(older)
            .zip(lines(newer))
            .take_while(|(older, newer)| older == newer)
            .count();
        let suffix = lines(older)
            .rev()
            .zip(lines(newer).rev())
            .take_while(|(older, newer)| older == newer)
            .count();
        // Cut `cut` fits when the older lines before it start the newer version, `cut <= prefix`,
        // and those from it end it, `older_count - cut <= suffix`.
        (older_count - suffix == prefix).then(|| Self {
            cut: prefix,
            lines: inserted,
            at: lines(older).take(prefix).map(str::len).sum(),
            bytes: newer.len() - older.len(),
        })
    }

    /// Where the older version's zero-based `lines` stand in the newer version, or `None` when
    /// the inserted lines fall among them, or for an insertion point, when it is the cut, which
    /// could stand before or after the inserted lines.
    pub(crate) fn project(&self, lines: Range<usize>) -> Option<Range<usize>> {
        let shifted = |lines: Range<usize>| lines.start + self.lines..lines.end + self.lines;
        if lines.is_empty() {
            return match lines.start.cmp(&self.cut) {
                std::cmp::Ordering::Less => Some(lines),
                std::cmp::Ordering::Equal => None,
                std::cmp::Ordering::Greater => Some(shifted(lines)),
            };
        }
        if lines.end <= self.cut {
            Some(lines)
        } else if lines.start >= self.cut {
            Some(shifted(lines))
        } else {
            None
        }
    }

    /// Where byte `byte` of the older version, the start of a token, stands in the newer one.
    fn byte(&self, byte: usize) -> usize {
        if byte < self.at {
            byte
        } else {
            byte + self.bytes
        }
    }

    /// Whether the newer version's `bytes`, which are not empty, lie in the inserted lines.
    fn holds(&self, bytes: &Range<usize>) -> bool {
        !bytes.is_empty() && self.at <= bytes.start && bytes.end <= self.at + self.bytes
    }
}

impl Pair<'_> {
    /// Whether the newer tree is the older one with one run of complete items inserted by
    /// `insertion`, paying `budget` a unit for each pair of nodes and each child the walk looks
    /// at and for each byte of text it compares (see the module docs).
    pub(crate) fn inserts(&self, insertion: &Insertion, budget: &mut usize) -> bool {
        lockstep(&self.older, &self.newer, insertion, budget).is_some()
    }
}

/// Walks `older` and `newer` together under `insertion`, `None` where they differ otherwise.
fn lockstep(
    older: &Placed<'_>,
    newer: &Placed<'_>,
    insertion: &Insertion,
    budget: &mut usize,
) -> Option<()> {
    if !older.clean || !newer.clean {
        return None;
    }
    let mut skipped = false;
    let mut pending = vec![(0, 0)];
    while let Some((older_node, newer_node)) = pending.pop() {
        charge(budget, 1)?;
        let (old, new) = (older.nodes.get(older_node)?, newer.nodes.get(newer_node)?);
        if (old.kind, old.field, old.opaque) != (new.kind, new.field, new.opaque) {
            return None;
        }
        if old.opaque {
            let text = older.text.get(old.bytes.clone())?;
            charge(budget, text.len())?;
            let same = newer.text.get(new.bytes.clone()) == Some(text)
                && new.bytes.start == insertion.byte(old.bytes.start);
            if !same {
                return None;
            }
            continue;
        }
        let (old_children, new_children) = (old.children.clone(), new.children.clone());
        let extra = new_children.len().checked_sub(old_children.len())?;
        let mut run = new_children.start..new_children.start;
        if extra > 0 {
            if skipped {
                return None;
            }
            skipped = true;
            let siblings = newer.nodes.get(new_children.clone())?;
            charge(budget, siblings.len())?;
            let first = siblings
                .iter()
                .position(|child| insertion.holds(&child.bytes))?;
            let items = siblings.get(first..first + extra)?;
            // The run is every child in the inserted lines, each one the list takes, not all
            // comments, and not right after a child that belongs to what follows it.
            let after = siblings.get(first + extra);
            let before = first.checked_sub(1).and_then(|index| siblings.get(index));
            let eligible = items
                .iter()
                .all(|child| insertion.holds(&child.bytes) && child.insertable)
                && !items.iter().all(|child| child.comment)
                && !after.is_some_and(|child| insertion.holds(&child.bytes))
                && !before.is_some_and(|child| child.attaching);
            if !eligible {
                return None;
            }
            run = new_children.start + first..new_children.start + first + extra;
        }
        let kept = new_children.filter(|child| !run.contains(child));
        pending.extend(old_children.zip(kept));
    }
    skipped.then_some(())
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    /// Whether `newer` is `older` with one run of items inserted, by both halves of the proof.
    fn inserts(language: Language, older: &str, newer: &str) -> bool {
        let Some(insertion) = Insertion::between(older, newer) else {
            return false;
        };
        let mut budget = usize::MAX;
        Pair::new(language, older, newer, &mut budget)
            .is_some_and(|pair| pair.inserts(&insertion, &mut budget))
    }

    /// `text` with the whole lines `lines` inserted before its first line that contains `before`.
    fn inserted(text: &str, before: &str, lines: &str) -> String {
        let at = text
            .split_inclusive('\n')
            .take_while(|line| !line.contains(before))
            .map(str::len)
            .sum();
        let (head, tail) = text.split_at(at);
        format!("{head}{lines}{tail}")
    }

    #[test]
    fn lines_inserted_at_one_place_have_one_cut() {
        let older = indoc! {"
            a
            b
            c
        "};
        let insertion = Insertion {
            cut: 1,
            lines: 2,
            at: 2,
            bytes: 4,
        };
        let newer = inserted(
            older,
            "b",
            indoc! {"
            x
            y
        "},
        );
        assert_eq!(Insertion::between(older, &newer), Some(insertion));
        // Lines before the cut stay, those after it move down, and the cut itself, an insertion
        // point, could stand on either side of the inserted lines.
        assert_eq!(insertion.project(0..1), Some(0..1));
        assert_eq!(insertion.project(1..3), Some(3..5));
        assert_eq!(insertion.project(0..2), None);
        assert_eq!(insertion.project(0..0), Some(0..0));
        assert_eq!(insertion.project(1..1), None);
        assert_eq!(insertion.project(2..2), Some(4..4));
    }

    #[test]
    fn lines_that_fit_several_places_or_none_have_no_cut() {
        let calls = indoc! {"
            start();
            tick();
            end();
        "};
        let repeated = indoc! {"
            start();
            tick();
            reset();
            tick();
            end();
        "};
        let blank = indoc! {"
            a();

            b();
        "};
        let blanks = indoc! {"
            a();

            audit();

            b();
        "};
        let edited = indoc! {"
            start();
            audit();
            tick();
            stop();
        "};
        let wrapped = indoc! {"
            begin();
            start();
            tick();
            done();
            end();
        "};
        // A repeated line fits on either side of the inserted one, and so does one blank line
        // becoming two around a call.
        assert_eq!(Insertion::between(calls, repeated), None);
        assert_eq!(Insertion::between(blank, blanks), None);
        // An edit beside the insertion, or lines inserted at two places, fit nowhere.
        assert_eq!(Insertion::between(calls, edited), None);
        assert_eq!(Insertion::between(calls, wrapped), None);
        // Nothing inserted, or only the last line's end added, is no insertion either.
        assert_eq!(Insertion::between(calls, calls), None);
        let unterminated = calls.trim_end();
        assert_eq!(Insertion::between(unterminated, calls), None);
    }

    #[test]
    fn a_statement_inserted_in_a_block_keeps_the_code_around_it() {
        let older = indoc! {"
            function main() {
              a();
              b();
            }
        "};
        let newer = inserted(older, "b();", "  audit();\n");
        assert!(inserts(Language::JavaScript, older, &newer));
        assert!(inserts(Language::TypeScript, older, &newer));
    }

    #[test]
    fn a_statement_inserted_first_in_a_python_block_keeps_the_code_around_it() {
        let older = indoc! {"
            def main():
                a()
                b()
        "};
        let newer = inserted(older, "a()", "    audit()\n");
        assert!(inserts(Language::Python, older, &newer));
    }

    #[test]
    fn a_function_closed_and_opened_between_calls_moves_them() {
        let older = indoc! {"
            function main() {
              a();
              b();
            }
        "};
        let newer = inserted(
            older,
            "b();",
            indoc! {"
            }
            function extracted() {
        "},
        );
        assert!(Insertion::between(older, &newer).is_some());
        assert!(!inserts(Language::JavaScript, older, &newer));
    }

    #[test]
    fn a_rust_attribute_never_comes_with_an_insertion() {
        let older = indoc! {"
            fn main() {
                setup();
                #[allow(unused)]
                validate();
            }
        "};
        // An attribute above an approved statement now applies to it.
        let attribute = inserted(older, "validate();", "    #[cfg(test)]\n");
        assert!(!inserts(Language::Rust, older, &attribute));
        // A statement right after an attribute takes the attribute from the approved one.
        let taken = inserted(older, "validate();", "    audit();\n");
        assert!(!inserts(Language::Rust, older, &taken));
        // A statement anywhere else in the block keeps the code around it.
        let elsewhere = inserted(older, "#[allow", "    audit();\n");
        assert!(inserts(Language::Rust, older, &elsewhere));
    }

    #[test]
    fn a_jsx_attribute_with_its_comment_keeps_the_tag_around_it() {
        let older = indoc! {r#"
            const view = (
              <Button
                kind="primary"
                onClick={save}
              />
            );
        "#};
        let newer = inserted(
            older,
            "onClick",
            indoc! {"
                // Keeps the dialog open while saving.
                disabled={saving}
        "},
        );
        assert!(inserts(Language::JavaScript, older, &newer));
        assert!(inserts(Language::Tsx, older, &newer));
        // TypeScript without JSX has no tags.
        assert!(!inserts(Language::TypeScript, older, &newer));
        // A comment alone is no attribute.
        let comment = inserted(older, "onClick", "    // Saves.\n");
        assert!(!inserts(Language::JavaScript, older, &comment));
    }

    #[test]
    fn a_line_inserted_in_a_string_or_a_macro_changes_it() {
        let older = indoc! {r#"
            fn main() {
                let text = "
                one
                ";
                items![
                    two,
                ];
            }
        "#};
        let string = inserted(older, "one", "    three\n");
        assert!(!inserts(Language::Rust, older, &string));
        let tokens = inserted(older, "two", "        three(),\n");
        assert!(!inserts(Language::Rust, older, &tokens));
    }

    #[test]
    fn a_parse_error_proves_no_insertion() {
        let older = indoc! {"
            function main() {
              a();
              b();
            }
        "};
        let newer = inserted(older, "b();", "  audit(;\n");
        assert!(!inserts(Language::JavaScript, older, &newer));
    }
}
