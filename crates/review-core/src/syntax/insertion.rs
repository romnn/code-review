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
//!   parent, lying in the inserted lines, of a list the insertion table names.
//!   The rest of the inserted lines is whitespace between tokens as the language defines it:
//!   tree-sitter takes other characters for extras too.
//!
//! An insertion must not change what the retained code means either, though no retained node
//! moves: a directive, a docstring, a `yield` that makes a function a generator, a `global` that
//! rebinds a name, a macro that defines items, or a comment such as `// @ts-ignore` that reaches
//! the line after it.
//! A list of such dangers never ends, so the run's members come from an allowlist instead:
//!
//! - in a block, statements that are each one plain call: the callee a name, other than a
//!   direct `eval` and the like, or a chain of accesses to names, and every argument, keyword
//!   arguments' values included, a name, such an access, a literal without code in it, or
//!   another plain call, with nothing else anywhere in it;
//! - in a JSX tag, attributes, each with the comments right before it, so the run never ends
//!   in a comment.
//!
//! Nothing is inserted right after a retained comment or Rust attribute, which would then belong
//! to the inserted code, nor before or among a block's leading strings, a JavaScript directive
//! prologue or a Python docstring.
//! A literal is compared by its text, so nothing is inserted inside a string, and a Rust macro's
//! token tree is no list the table names, so nothing is inserted in it either.
//! Positions are checked on tokens only, so a Python block may start at a statement inserted
//! first in it.
//! Neither half suffices alone: an inserted wrapper passes the first, and a second, distant edit
//! defeats the image of every line.
//! A link the proof grants still needs its lines placed alike, as every link does.

use std::ops::Range;

use super::Language;
use super::placement::{Pair, Placed, Syntax, charge};

/// A list an insertion may add items to without changing what the code around them is.
#[derive(Debug)]
pub(super) struct Insertable {
    /// The list's kind.
    pub(super) parent: &'static str,
    /// What an insertion may add to it.
    members: Members,
    /// The kinds of its children besides comments that belong to what follows them, such as
    /// Rust attributes: nothing may be inserted right after one.
    attaching: &'static [&'static str],
}

/// What an insertion may add to a list: an allowlist of shapes that cannot change what the
/// code around them means.
#[derive(Debug)]
enum Members {
    /// Statements that are each one plain call, in a grammar's shapes.
    Calls(&'static Calls),
    /// A JSX tag's attributes, each with the comments right before it.
    Attributes,
}

/// A grammar's shapes of a statement that is one plain call, which cannot change the mode,
/// generator-ness or binding scope of the code around it: the callee a name or a chain of
/// accesses to names, every argument a name, such an access, a literal without code in it, or
/// another plain call, and nothing else anywhere in it.
#[derive(Debug)]
struct Calls {
    /// The call's kind; its callee is its `function` field and its arguments its `arguments`.
    call: &'static str,
    /// The kind of a call's argument list.
    arguments: &'static str,
    /// The kinds of an access, an object, `.` or `::` and a name.
    access: &'static [&'static str],
    /// The kinds of a name.
    names: &'static [&'static str],
    /// The names a callee may not be, as calling them can change what the code around means,
    /// such as a direct `eval`.
    forbidden: &'static [&'static str],
    /// The kinds of a literal argument.
    literals: &'static [&'static str],
    /// The kinds of the code a literal may hold, such as a template's substitutions, which an
    /// argument may not hold.
    substitutions: &'static [&'static str],
    /// The kind of a keyword argument, a name, `=` and a value.
    keyword: Option<&'static str>,
    /// The kinds of the strings whose statements, first in a block, have a role of their own: a
    /// JavaScript directive prologue, such as `"use strict";`, or a Python docstring.
    prologue: &'static [&'static str],
}

impl Insertable {
    /// Marks `child`, the syntax of `node`, a child of this list in `text`, as one an insertion
    /// may add, one that belongs to what follows it, or a statement of a string that has a role
    /// of its own first in the list.
    pub(super) fn mark(&self, child: &mut Syntax, node: tree_sitter::Node<'_>, text: &str) {
        child.attaching = child.comment || self.attaching.contains(&node.kind());
        match self.members {
            Members::Calls(calls) => {
                child.insertable = !child.comment && calls.plain_statement(node, text);
                child.prologue = calls.opens_prologue(node);
            }
            Members::Attributes => {
                child.insertable = child.comment || node.kind() == "jsx_attribute";
            }
        }
    }
}

/// What a node of a plain call must be where it stands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    /// The callee of the statement's call or of a call among its arguments.
    Callee,
    /// The object of an access.
    Object,
    /// An argument, or the statement's call.
    Argument,
}

impl Calls {
    /// Whether `node`, in `text`, is an expression statement of one plain call.
    ///
    /// The walk is iterative, as the statements of retained code go through it too.
    fn plain_statement(&self, node: tree_sitter::Node<'_>, text: &str) -> bool {
        if node.kind() != "expression_statement" {
            return false;
        }
        let mut cursor = node.walk();
        let mut expression = None;
        for child in node.children(&mut cursor) {
            let lone = if child.is_named() {
                expression.replace(child).is_none()
            } else {
                child.kind() == ";"
            };
            if !lone {
                return false;
            }
        }
        let Some(call) = expression.filter(|call| call.kind() == self.call) else {
            return false;
        };
        let mut pending = vec![(call, Role::Argument)];
        while let Some((node, role)) = pending.pop() {
            let kind = node.kind();
            let plain = if kind == self.call {
                role == Role::Argument && self.push_call(node, &mut pending)
            } else if self.names.contains(&kind) {
                role != Role::Callee
                    || node
                        .utf8_text(text.as_bytes())
                        .is_ok_and(|name| !self.forbidden.contains(&name))
            } else if self.access.contains(&kind) {
                self.push_access(node, &mut pending)
            } else {
                role == Role::Argument && self.literal(node)
            };
            if !plain {
                return false;
            }
        }
        true
    }

    /// Whether `call` has only a callee and an argument list of arguments and keyword
    /// arguments, which go to `pending`.
    fn push_call<'t>(
        &self,
        call: tree_sitter::Node<'t>,
        pending: &mut Vec<(tree_sitter::Node<'t>, Role)>,
    ) -> bool {
        let (Some(callee), Some(arguments)) = (
            call.child_by_field_name("function"),
            call.child_by_field_name("arguments"),
        ) else {
            return false;
        };
        if call.child_count() != 2 || arguments.kind() != self.arguments {
            return false;
        }
        pending.push((callee, Role::Callee));
        let mut cursor = arguments.walk();
        for argument in arguments.children(&mut cursor) {
            if !argument.is_named() {
                if !matches!(argument.kind(), "(" | ")" | ",") {
                    return false;
                }
            } else if Some(argument.kind()) == self.keyword {
                let (Some(name), Some(value)) = (argument.named_child(0), argument.named_child(1))
                else {
                    return false;
                };
                if argument.child_count() != 3 || !self.names.contains(&name.kind()) {
                    return false;
                }
                pending.push((value, Role::Argument));
            } else {
                pending.push((argument, Role::Argument));
            }
        }
        true
    }

    /// Whether `access` is an object, `.` or `::` and a name, its object going to `pending`.
    fn push_access<'t>(
        &self,
        access: tree_sitter::Node<'t>,
        pending: &mut Vec<(tree_sitter::Node<'t>, Role)>,
    ) -> bool {
        let (Some(object), Some(separator), Some(name)) =
            (access.child(0), access.child(1), access.child(2))
        else {
            return false;
        };
        if access.child_count() != 3
            || separator.is_named()
            || !matches!(separator.kind(), "." | "::")
            || !self.names.contains(&name.kind())
        {
            return false;
        }
        pending.push((object, Role::Object));
        true
    }

    /// Whether `node` is a literal that holds no code.
    fn literal(&self, node: tree_sitter::Node<'_>) -> bool {
        if !self.literals.contains(&node.kind()) {
            return false;
        }
        let mut cursor = node.walk();
        let mut pending = vec![node];
        while let Some(node) = pending.pop() {
            if self.substitutions.contains(&node.kind()) {
                return false;
            }
            pending.extend(node.children(&mut cursor));
        }
        true
    }

    /// Whether `node` is a statement of only a string, which first in a block has a role of its
    /// own: a string, a concatenation or a parenthesized one, whatever comments are beside it.
    fn opens_prologue(&self, node: tree_sitter::Node<'_>) -> bool {
        let mut node = node;
        let mut statement = true;
        loop {
            let mut cursor = node.walk();
            let mut lone = node
                .named_children(&mut cursor)
                .filter(|child| !child.is_extra());
            let (Some(inner), None) = (lone.next(), lone.next()) else {
                return false;
            };
            let wraps = if statement {
                node.kind() == "expression_statement"
            } else {
                node.kind() == "parenthesized_expression"
            };
            if !wraps {
                return false;
            }
            if self.prologue.contains(&inner.kind()) {
                return true;
            }
            node = inner;
            statement = false;
        }
    }
}

const RUST_CALLS: Calls = Calls {
    call: "call_expression",
    arguments: "arguments",
    access: &["field_expression", "scoped_identifier"],
    names: &["identifier", "self", "field_identifier"],
    forbidden: &[],
    literals: &[
        "string_literal",
        "raw_string_literal",
        "char_literal",
        "integer_literal",
        "float_literal",
        "boolean_literal",
    ],
    substitutions: &[],
    keyword: None,
    prologue: &[],
};

const PYTHON_CALLS: Calls = Calls {
    call: "call",
    arguments: "argument_list",
    access: &["attribute"],
    names: &["identifier"],
    forbidden: &["eval", "exec", "super"],
    literals: &[
        "string",
        "concatenated_string",
        "integer",
        "float",
        "true",
        "false",
        "none",
    ],
    substitutions: &["interpolation"],
    keyword: Some("keyword_argument"),
    prologue: &["string", "concatenated_string"],
};

const ECMASCRIPT_CALLS: Calls = Calls {
    call: "call_expression",
    arguments: "arguments",
    access: &["member_expression"],
    names: &["identifier", "this", "property_identifier"],
    forbidden: &["eval"],
    literals: &[
        "string",
        "template_string",
        "number",
        "true",
        "false",
        "null",
        "undefined",
    ],
    substitutions: &["template_substitution"],
    keyword: None,
    prologue: &["string"],
};

const RUST: &[Insertable] = &[
    // The statements of a block; an attribute belongs to the statement after it.
    Insertable {
        parent: "block",
        members: Members::Calls(&RUST_CALLS),
        attaching: &["attribute_item", "inner_attribute_item"],
    },
];

const PYTHON: &[Insertable] = &[
    // The statements of a block, a string first in a function's or class's its docstring.
    Insertable {
        parent: "block",
        members: Members::Calls(&PYTHON_CALLS),
        attaching: &[],
    },
];

/// The lists of JavaScript, TypeScript and TSX, which the TypeScript and TSX grammars share.
const ECMASCRIPT: &[Insertable] = &[
    // The statements of a block, strings first in a function's its directive prologue.
    Insertable {
        parent: "statement_block",
        members: Members::Calls(&ECMASCRIPT_CALLS),
        attaching: &[],
    },
];

/// The lists only the TSX grammar, which JavaScript and TSX use, has kinds for.
const JSX: &[Insertable] = &[
    // A tag's attributes, each with the comments that explain it.
    Insertable {
        parent: "jsx_opening_element",
        members: Members::Attributes,
        attaching: &[],
    },
    Insertable {
        parent: "jsx_self_closing_element",
        members: Members::Attributes,
        attaching: &[],
    },
];

/// The insertion table of `language`'s grammar: the lists an insertion may add items to.
///
/// It is read narrowly: every list it names is also in the omission table, each takes only its
/// allowlist's members, and a list it does not name takes no insertion.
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

/// Whether `language`'s insertion table names any list, so an insertion proof can succeed.
pub(crate) fn takes_insertions(language: Language) -> bool {
    insertable(language).next().is_some()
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
            // The run is every child in the inserted lines, each one the list's allowlist takes,
            // ending in no comment, which would belong to what follows, and not right after a
            // child that belongs to what follows it.
            let after = siblings.get(first + extra);
            let before = first.checked_sub(1).and_then(|index| siblings.get(index));
            let eligible = items
                .iter()
                .all(|child| insertion.holds(&child.bytes) && child.insertable)
                && items.last().is_some_and(|child| !child.comment)
                && !after.is_some_and(|child| insertion.holds(&child.bytes))
                && !before.is_some_and(|child| child.attaching);
            // No run stands before or among a block's leading strings: as no inserted statement
            // is a string, the newer block has as many only where the run follows them all.
            let olds = older.nodes.get(old_children.clone())?;
            let leading = |children: &[Syntax]| {
                children
                    .iter()
                    .filter(|child| child.item && !child.comment)
                    .take_while(|child| child.prologue)
                    .count()
            };
            charge(budget, olds.len())?;
            if !eligible
                || leading(olds) != leading(siblings)
                || !trivia_around(newer, items, insertion, budget)?
            {
                return None;
            }
            run = new_children.start + first..new_children.start + first + extra;
        }
        let kept = new_children.filter(|child| !run.contains(child));
        pending.extend(old_children.zip(kept));
    }
    skipped.then_some(())
}

/// Whether the inserted bytes of `newer` that the run `items` leaves, before, between and after
/// its children, are all whitespace between tokens in its language, as tree-sitter takes
/// characters a language rejects for extras, paying `budget` a unit for each byte.
fn trivia_around(
    newer: &Placed<'_>,
    items: &[Syntax],
    insertion: &Insertion,
    budget: &mut usize,
) -> Option<bool> {
    let mut gaps = Vec::with_capacity(items.len() + 1);
    let mut start = insertion.at;
    for item in items {
        gaps.push(start..item.bytes.start);
        start = item.bytes.end;
    }
    gaps.push(start..insertion.at + insertion.bytes);
    let mut trivia = true;
    for gap in gaps {
        let text = newer.text.get(gap)?;
        charge(budget, text.len())?;
        trivia &= text
            .chars()
            .all(|character| newer.language.is_trivia(character));
    }
    Some(trivia)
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

    /// Asserts which of `statements`, each inserted before `end(x)` in `older` indented by `by`,
    /// carry: plain calls are the only statements an insertion adds, as a call changes nothing
    /// of what the code around it means, but for what it does when it runs, which its line
    /// shows.
    fn assert_calls(language: Language, older: &str, by: &str, statements: &[(&str, bool)]) {
        for &(statement, carries) in statements {
            let lines: String = statement
                .lines()
                .flat_map(|line| [by, line, "\n"])
                .collect();
            let newer = inserted(older, "end(x)", &lines);
            assert_eq!(
                inserts(language, older, &newer),
                carries,
                "{language:?}: {newer}"
            );
        }
    }

    #[test]
    fn only_plain_calls_are_inserted_in_javascript() {
        let older = indoc! {"
            function main(x) {
              start(x);
              end(x);
            }
        "};
        let statements = [
            (r#"audit(state.count, "ok");"#, true),
            ("log(fmt(x), `done`);", true),
            ("this.audit(x);", true),
            (r#"eval("var x");"#, false),
            ("let y = 1;", false),
            ("void 0;", false),
            ("log(() => 0);", false),
            ("log(`${x = 1}`);", false),
            ("log(...x);", false),
        ];
        assert_calls(Language::JavaScript, older, "  ", &statements);
        assert_calls(Language::TypeScript, older, "  ", &statements);
    }

    #[test]
    fn only_plain_calls_are_inserted_in_python() {
        let older = indoc! {"
            def main(x):
                start(x)
                end(x)
        "};
        let guard = indoc! {"
            if False:
                global x
        "};
        let statements = [
            (r#"audit(state.count, "ok")"#, true),
            ("log(fmt(x), level=None)", true),
            ("yield 1", false),
            ("f((yield))", false),
            ("f(x := 1)", false),
            ("f(lambda: 0)", false),
            (r#"f(f"{(yield)}")"#, false),
            ("global x", false),
            (guard, false),
        ];
        assert_calls(Language::Python, older, "    ", &statements);
    }

    #[test]
    fn only_plain_calls_are_inserted_in_rust() {
        let older = indoc! {"
            fn main() {
                start(x);
                end(x);
            }
        "};
        let statements = [
            (r#"audit(state.count, "ok");"#, true),
            ("state.log(fmt(x));", true),
            (r#"println!("x");"#, false),
            ("let y = 1;", false),
            ("audit(&x);", false),
            ("audit(|| 0);", false),
        ];
        assert_calls(Language::Rust, older, "    ", &statements);
    }

    /// A tag takes inserted attributes, each with the comments right before it, so no inserted
    /// comment reaches retained code, as a `// @ts-ignore` reaches the line after it.
    #[test]
    fn an_inserted_jsx_run_is_attributes_each_after_its_comments() {
        let older = indoc! {"
            const view = (
              <Button
                kind={1}
                // Saves the form.
                onClick={123}
              />
            );
        "};
        let ignore = indoc! {"
                disabled={true}
                // @ts-ignore
        "};
        // Before a retained attribute, before the comment above one, and before the tag's end.
        for before in ["onClick", "Saves", "/>"] {
            let newer = inserted(older, before, ignore);
            assert!(!inserts(Language::Tsx, older, &newer), "{newer}");
        }
        // A spread is no attribute.
        let spread = inserted(older, "/>", "    {...rest}\n");
        assert!(!inserts(Language::Tsx, older, &spread));
        // An attribute after its comments carries.
        let explained = inserted(
            older,
            "/>",
            indoc! {"
                // @ts-ignore
                disabled={true}
        "},
        );
        assert!(inserts(Language::Tsx, older, &explained));
    }

    /// No statement is inserted before or among a block's leading strings, whose role, a
    /// directive or a docstring, depends on where they stand.
    #[test]
    fn a_prologue_keeps_its_place() {
        let plain = indoc! {"
            function main() {
              a();
            }
        "};
        let strict = indoc! {r#"
            function main() {
              "use strict" /* for the calls */;
              a();
            }
        "#};
        // A directive added first changes the mode of the approved code after it, and so do
        // a statement and a string that demote one.
        let added = inserted(plain, "a();", "  'use strict';\n");
        assert!(!inserts(Language::JavaScript, plain, &added));
        let displaced = inserted(strict, "use strict", "  audit();\n");
        assert!(!inserts(Language::JavaScript, strict, &displaced));
        let demoted = inserted(
            strict,
            "use strict",
            indoc! {r#"
              "other";
              void 0;
        "#},
        );
        assert!(!inserts(Language::JavaScript, strict, &demoted));
        let after = inserted(strict, "a();", "  audit();\n");
        assert!(inserts(Language::JavaScript, strict, &after));

        let documented = indoc! {r#"
            def main():
                ("Runs the job.")
                start()
        "#};
        let displaced = inserted(documented, "Runs the job", "    audit()\n");
        assert!(!inserts(Language::Python, documented, &displaced));
        let after = inserted(documented, "start()", "    audit()\n");
        assert!(inserts(Language::Python, documented, &after));
    }

    #[test]
    fn a_character_the_language_rejects_beside_inserted_items_proves_nothing() {
        let older = indoc! {"
            def main():
                start()
                end()
        "};
        // Tree-sitter takes a word joiner for an extra; Python rejects the file.
        let newer = inserted(older, "end()", "    \u{2060}audit()\n");
        let Some(insertion) = Insertion::between(older, &newer) else {
            panic!("no cut in {newer:?}");
        };
        let mut budget = usize::MAX;
        let Some(pair) = Pair::new(Language::Python, older, &newer, &mut budget) else {
            panic!("no trees for {newer:?}");
        };
        assert!(pair.newer.clean);
        assert!(!pair.inserts(&insertion, &mut budget));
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
