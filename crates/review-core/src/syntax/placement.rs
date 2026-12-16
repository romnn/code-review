//! Placement keys: where a range of lines stands in its file's syntax.
//!
//! A unit carries its review state only where its code stayed where it was reviewed.
//! Its text, its context lines and its footprint all travel with it when the code moves into
//! another function, so the evidence of place comes from the syntax outside its lines.
//!
//! The **partial nodes** of a range of lines are the nodes that overlap it without lying inside
//! it: every construct around it, and every construct that starts or ends in it.
//! The range's **key** records its partial nodes in pre-order, each with:
//!
//! - its kind and its field in its parent;
//! - where its first token stands under the line map between the two versions of the file: the
//!   kept line it is on, mapped to the newer version, and its column, or the index of the
//!   changed region it is in.
//!   A changed region tells nodes apart only when no other child of the same parent with the
//!   same kind, and a first child of the same kind, starts in it, else the range has no key.
//!   A node whose first token is inside the range, or starts an item the omission table leaves
//!   out, such as the first statement of a Python block, has no place, and neither has the root;
//! - its own syntax: each child outside the range, whole, leaves by their exact text without the
//!   whitespace between them, but for comments and the children the language's omission table
//!   leaves out there and in every own child: items that stand beside the code without enclosing
//!   or naming it, such as the other statements of a block, and commas.
//!   A child not left out is kept, so a missing entry only reopens more.
//!
//! An empty range, an insertion point, has the keys of the line above it and the line below it,
//! where the file has them.
//! Two ranges are placed alike when their keys are equal.
//! A Markdown document with a Setext heading, which does not enclose its section, gives no key.
//! A tree with parse errors gives no key through a construct the parser made up, or one with a
//! made-up child that starts before the range ends, as code moved in a half-edited file would
//! show: an error inside another statement or after the range leaves the key alone.
//! A revision whose file parses again is then proven against the tree the error left, so a
//! move the recovered tree hid reopens there.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU16;
use std::ops::Range;

use super::insertion::{Insertable, insertable};
use super::{Language, push_field, tree};
use crate::text::{LineMap, Place};

/// Children that a key leaves out of its node's own syntax: they stand beside the reviewed code,
/// so an edit to them moves nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Omission {
    /// The node's unfielded children are independent items, but for the kinds named, and its
    /// anonymous unfielded children are punctuation.
    Items {
        parent: &'static str,
        except: &'static [&'static str],
    },
    /// The node's children in this field are independent items.
    Field {
        parent: &'static str,
        field: &'static str,
    },
    /// The node's `,` children.
    Commas { parent: &'static str },
}

impl Omission {
    fn parent(self) -> &'static str {
        match self {
            Self::Items { parent, .. } | Self::Field { parent, .. } | Self::Commas { parent } => {
                parent
            }
        }
    }

    /// Whether this entry leaves out a child of kind `kind`, named or anonymous, in field
    /// `field`.
    fn omits(self, kind: &str, named: bool, field: Option<&str>) -> bool {
        match self {
            Self::Items { except, .. } => field.is_none() && (!named || !except.contains(&kind)),
            Self::Field { field: omitted, .. } => field == Some(omitted),
            Self::Commas { .. } => !named && kind == ",",
        }
    }
}

const RUST: &[Omission] = &[
    // Its unfielded children are items and statements, none inside another.
    Omission::Items {
        parent: "source_file",
        except: &[],
    },
    // Its unfielded children are statements and the tail expression; its label names it.
    Omission::Items {
        parent: "block",
        except: &["label"],
    },
    // Its unfielded children are the items of an `impl`, `trait`, `mod` or `extern` body.
    Omission::Items {
        parent: "declaration_list",
        except: &[],
    },
    // Its unfielded children are a struct's fields and their attributes.
    Omission::Items {
        parent: "field_declaration_list",
        except: &[],
    },
    // Its unfielded children are an enum's variants and their attributes.
    Omission::Items {
        parent: "enum_variant_list",
        except: &[],
    },
    // Its unfielded children are match arms, each with its own pattern.
    Omission::Items {
        parent: "match_block",
        except: &[],
    },
    // Its unfielded children are the paths a `use` imports.
    Omission::Items {
        parent: "use_list",
        except: &[],
    },
    // Its unfielded children are the fields a struct expression sets.
    Omission::Items {
        parent: "field_initializer_list",
        except: &[],
    },
    // A comma after the last parameter changes nothing.
    Omission::Commas {
        parent: "parameters",
    },
    // A comma after the last argument changes nothing.
    Omission::Commas {
        parent: "arguments",
    },
    // A comma after an arm whose value is a block changes nothing; rustfmt drops it.
    Omission::Commas {
        parent: "match_arm",
    },
];

const PYTHON: &[Omission] = &[
    // Its children are statements, none inside another.
    Omission::Items {
        parent: "module",
        except: &[],
    },
    // Its unfielded children are statements; a `match` block's cases are fielded.
    Omission::Items {
        parent: "block",
        except: &[],
    },
    // Its unfielded children are key-value pairs and splats.
    Omission::Items {
        parent: "dictionary",
        except: &[],
    },
    // Its unfielded children are elements and splats.
    Omission::Items {
        parent: "list",
        except: &[],
    },
    // A comma after the last parameter changes nothing.
    Omission::Commas {
        parent: "parameters",
    },
    // A comma after the last argument changes nothing.
    Omission::Commas {
        parent: "argument_list",
    },
];

/// The entries of JavaScript, TypeScript and TSX, which the TypeScript and TSX grammars share.
const ECMASCRIPT: &[Omission] = &[
    // Its unfielded children are statements.
    Omission::Items {
        parent: "program",
        except: &[],
    },
    // Its unfielded children are statements.
    Omission::Items {
        parent: "statement_block",
        except: &[],
    },
    // Its unfielded children are members; their decorators are fielded.
    Omission::Items {
        parent: "class_body",
        except: &[],
    },
    // Its unfielded children are `case` and `default` clauses.
    Omission::Items {
        parent: "switch_body",
        except: &[],
    },
    // Its unfielded children are properties, methods and spreads.
    Omission::Items {
        parent: "object",
        except: &[],
    },
    // Its unfielded children are elements and spreads.
    Omission::Items {
        parent: "array",
        except: &[],
    },
    // Its unfielded children are a type's members.
    Omission::Items {
        parent: "object_type",
        except: &[],
    },
    // Its unfielded children are an interface's members.
    Omission::Items {
        parent: "interface_body",
        except: &[],
    },
    // A case's statements are its `body` field; its value is another field.
    Omission::Field {
        parent: "switch_case",
        field: "body",
    },
    // A `default` clause's statements are its `body` field.
    Omission::Field {
        parent: "switch_default",
        field: "body",
    },
    // A comma after the last parameter changes nothing.
    Omission::Commas {
        parent: "formal_parameters",
    },
    // A comma after the last argument changes nothing.
    Omission::Commas {
        parent: "arguments",
    },
];

/// The entries only the TSX grammar, which JavaScript and TSX use, has kinds for.
const JSX: &[Omission] = &[
    // Its unfielded children are the element's children; its tags are fielded.
    Omission::Items {
        parent: "jsx_element",
        except: &[],
    },
    // A tag's attributes are its `attribute` field; its name is another field.
    Omission::Field {
        parent: "jsx_opening_element",
        field: "attribute",
    },
    // A tag's attributes are its `attribute` field; its name is another field.
    Omission::Field {
        parent: "jsx_self_closing_element",
        field: "attribute",
    },
];

const GO: &[Omission] = &[
    // Its unfielded children are the package clause, imports, declarations and statements.
    Omission::Items {
        parent: "source_file",
        except: &[],
    },
    // Its unfielded children are statements.
    Omission::Items {
        parent: "statement_list",
        except: &[],
    },
    // Its unfielded children are cases; its initializer and value are fielded.
    Omission::Items {
        parent: "expression_switch_statement",
        except: &[],
    },
    // Its unfielded children are cases; its initializer, alias and value are fielded.
    Omission::Items {
        parent: "type_switch_statement",
        except: &[],
    },
    // Its unfielded children are communication cases.
    Omission::Items {
        parent: "select_statement",
        except: &[],
    },
    // Its unfielded children are a struct's fields.
    Omission::Items {
        parent: "field_declaration_list",
        except: &[],
    },
    // Its unfielded children are a composite literal's elements.
    Omission::Items {
        parent: "literal_value",
        except: &[],
    },
    // Its unfielded children are the packages an `import` names.
    Omission::Items {
        parent: "import_spec_list",
        except: &[],
    },
    // A comma after the last parameter changes nothing.
    Omission::Commas {
        parent: "parameter_list",
    },
    // A comma after the last argument changes nothing.
    Omission::Commas {
        parent: "argument_list",
    },
];

const JSON: &[Omission] = &[
    // Its children are top-level values.
    Omission::Items {
        parent: "document",
        except: &[],
    },
    // Its unfielded children are pairs.
    Omission::Items {
        parent: "object",
        except: &[],
    },
    // Its unfielded children are elements.
    Omission::Items {
        parent: "array",
        except: &[],
    },
];

const TOML: &[Omission] = &[
    // Its children are top-level pairs and tables; a table holds the pairs below its header up
    // to the next one, so the tables stay.
    Omission::Items {
        parent: "document",
        except: &["table", "table_array_element"],
    },
    // Its unfielded children are its header's key, which names it, and its pairs.
    Omission::Items {
        parent: "table",
        except: &["bare_key", "dotted_key", "quoted_key"],
    },
    // Its unfielded children are its header's key, which names it, and its pairs.
    Omission::Items {
        parent: "table_array_element",
        except: &["bare_key", "dotted_key", "quoted_key"],
    },
    // Its unfielded children are values.
    Omission::Items {
        parent: "array",
        except: &[],
    },
    // Its unfielded children are pairs.
    Omission::Items {
        parent: "inline_table",
        except: &[],
    },
];

const MARKDOWN: &[Omission] = &[
    // Its unfielded children are front matter and sections.
    Omission::Items {
        parent: "document",
        except: &[],
    },
    // Its unfielded children are its heading, which it is the section of, its blocks and its
    // subsections.
    Omission::Items {
        parent: "section",
        except: &["atx_heading"],
    },
    // Its unfielded children are list items.
    Omission::Items {
        parent: "list",
        except: &[],
    },
];

/// The omission table of `language`'s grammar.
fn omissions(language: Language) -> impl Iterator<Item = &'static Omission> {
    let (table, jsx): (&[Omission], &[Omission]) = match language {
        Language::Rust => (RUST, &[]),
        Language::Python => (PYTHON, &[]),
        Language::JavaScript | Language::Tsx => (ECMASCRIPT, JSX),
        Language::TypeScript => (ECMASCRIPT, &[]),
        Language::Go => (GO, &[]),
        Language::Json => (JSON, &[]),
        Language::Toml => (TOML, &[]),
        Language::Markdown => (MARKDOWN, &[]),
    };
    table.iter().chain(jsx)
}

/// What each node of a [`Placed`] tree costs the budget while the tree is held: its record, its
/// place among its parent's own children, and the parser's handle on it while the tree is built.
const NODE_BYTES: usize =
    size_of::<Syntax>() + size_of::<usize>() + size_of::<tree_sitter::Node<'static>>();

/// A node of a [`Placed`] tree.
#[derive(Debug)]
pub(super) struct Syntax {
    pub(super) kind: u16,
    /// Its field in its parent, or 0.
    pub(super) field: u16,
    /// A comment, which no key holds.
    pub(super) comment: bool,
    /// A named child the omission table leaves out of its parent: an item beside the code, whose
    /// first token says nothing of where its parent stands.
    pub(super) item: bool,
    /// A child that an insertion may add to its parent, a list the insertion table names, as
    /// that list's allowlist takes it: a plain call statement, or a JSX attribute or comment.
    pub(super) insertable: bool,
    /// A child of such a list that belongs to what follows it, such as a comment or a Rust
    /// attribute, so nothing may be inserted right after it.
    pub(super) attaching: bool,
    /// A statement of such a list that is only a string, which first in the list has a role of
    /// its own, such as a directive or a docstring.
    pub(super) prologue: bool,
    /// Compared by its text: a leaf, or a literal, whose children are not walked.
    pub(super) opaque: bool,
    pub(super) bytes: Range<usize>,
    /// Whether the parser made it up to recover from an error: what is there may belong
    /// elsewhere.
    broken: bool,
    /// Where its first broken child starts, if it has one: a key of a range that ends after
    /// that cannot go through it, since what the parser made up may have hidden a construct
    /// opened around the range. Tokens after the range cannot open one.
    broken_child: Option<usize>,
    /// Its children, which follow one another in the tree's nodes.
    pub(super) children: Range<usize>,
    /// Where its children that are neither comments nor left out are listed in the tree's own
    /// children.
    own: Range<usize>,
}

/// What a node's kind is to a key.
struct Kind {
    /// Compared whole, by its text: a string, a number and the like, as the language's lexical
    /// table lists them.
    literal: bool,
    /// A comment, which no key holds.
    comment: bool,
    /// The omission table's entries for its children.
    rules: Vec<Omission>,
    /// The insertion table's entry for its children, if it names the kind.
    insertable: Option<&'static Insertable>,
}

impl Kind {
    /// What each kind of `language`'s grammar `grammar` is to a key under the omission table
    /// `entries`, by kind id, looked up by name once rather than for every node.
    fn all(
        language: Language,
        grammar: &tree_sitter::Language,
        entries: impl IntoIterator<Item = Omission>,
    ) -> Vec<Self> {
        let table = language.table();
        let entries: Vec<Omission> = entries.into_iter().collect();
        (0..grammar.node_kind_count())
            .map(|id| {
                let name = u16::try_from(id)
                    .ok()
                    .and_then(|id| grammar.node_kind_for_id(id))
                    .unwrap_or_default();
                Self {
                    literal: table.literals.contains(&name),
                    comment: table.comments.contains(&name),
                    rules: entries
                        .iter()
                        .copied()
                        .filter(|entry| entry.parent() == name)
                        .collect(),
                    insertable: insertable(language).find(|list| list.parent == name),
                }
            })
            .collect()
    }
}

/// What tells a node from its siblings where a changed region cannot: its kind and the kind of
/// its first child.
/// An anchored item starts before the range, so its first child is in the key, as its own syntax
/// or as a partial node, and a sibling of another shape cannot have the same key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Shape {
    kind: u16,
    first: Option<u16>,
}

/// How a node lies to a range of bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Relation {
    Before,
    Inside,
    /// Overlapping it without lying inside it.
    Partial,
    After,
}

impl Syntax {
    fn relation(&self, range: &Range<usize>) -> Relation {
        if range.start <= self.bytes.start && self.bytes.end <= range.end {
            Relation::Inside
        } else if self.bytes.end <= range.start {
            Relation::Before
        } else if self.bytes.start >= range.end {
            Relation::After
        } else {
            Relation::Partial
        }
    }
}

/// A file's syntax tree, flattened for placement keys and the insertion proof.
///
/// Its nodes are in breadth-first order, so each node's children follow one another and a key
/// finds those that overlap its range by binary search.
pub(super) struct Placed<'a> {
    pub(super) language: Language,
    pub(super) text: &'a str,
    /// Whether the tree has no parse error.
    pub(super) clean: bool,
    /// Where each line starts, and then the text's end.
    starts: Vec<usize>,
    pub(super) nodes: Vec<Syntax>,
    /// Each node's children that are neither comments nor left out, by node.
    own: Vec<usize>,
    /// For each parent node a key has looked at, the shapes and changed regions that two or more
    /// of its children start in.
    /// It holds for the one place function the tree's keys take.
    crowded: HashMap<usize, HashSet<(Shape, usize)>>,
    /// What the tree holds of the budget that paid for it, to be paid back once it is dropped.
    held: usize,
}

/// The trees of the older and newer version of a file, built together: a pair holds both trees
/// or none.
pub(crate) struct Pair<'a> {
    pub(super) older: Placed<'a>,
    pub(super) newer: Placed<'a>,
}

impl<'a> Pair<'a> {
    /// Builds the trees of `older` and `newer`, both in `language`, paying `budget` as
    /// [`Placed::new`] does, or `None` when either cannot be built, the older tree's nodes then
    /// paid back.
    pub(crate) fn new(
        language: Language,
        older: &'a str,
        newer: &'a str,
        budget: &mut usize,
    ) -> Option<Self> {
        let older = Placed::new(language, older, budget)?;
        let Some(newer) = Placed::new(language, newer, budget) else {
            *budget += older.held;
            return None;
        };
        Some(Self { older, newer })
    }

    /// What the pair holds of the budget that paid for it, to be paid back once it is dropped.
    pub(crate) fn held(&self) -> usize {
        self.older.held + self.newer.held
    }

    /// Whether lines `older` of the older version and lines `newer` of the newer one, zero-based,
    /// are placed alike under the line map `map` between the versions, paying `budget` for their
    /// keys.
    pub(crate) fn alike(
        &mut self,
        older: Range<usize>,
        newer: Range<usize>,
        map: &LineMap,
        budget: &mut usize,
    ) -> bool {
        let Some(older_key) = self.older.key(older, &|line| map.older_place(line), budget) else {
            return false;
        };
        self.newer.key(newer, &|line| map.newer_place(line), budget) == Some(older_key)
    }
}

impl<'a> Placed<'a> {
    /// Parses `text` as `language`, paying `budget` for the text, or `None` when `budget` cannot
    /// pay or the text is Markdown with a Setext heading.
    ///
    /// The tree also holds [`Placed::held`] of `budget` until it is dropped, for every node it may
    /// hold, which must fit before any is built and is taken only with the tree.
    /// A tree with parse errors keys the ranges whose constructs no error breaks: see
    /// [`Syntax::broken`] and [`Syntax::broken_child`].
    fn new(language: Language, text: &'a str, budget: &mut usize) -> Option<Self> {
        Self::with(language, text, omissions(language).copied(), budget)
    }

    /// [`Self::new`] with the omission table `entries`.
    fn with(
        language: Language,
        text: &'a str,
        entries: impl IntoIterator<Item = Omission>,
        budget: &mut usize,
    ) -> Option<Self> {
        charge(budget, text.len())?;
        let tree = tree(language, text)?;
        let root = tree.root_node();
        let held = root
            .descendant_count()
            .checked_mul(NODE_BYTES)
            .filter(|&held| held <= *budget)?;
        let kinds = Kind::all(language, &tree.language(), entries);
        let kind = |node: tree_sitter::Node<'_>| kinds.get(usize::from(node.kind_id()));
        let syntax = |node: tree_sitter::Node<'_>, field: Option<NonZeroU16>, item| {
            let (literal, comment) =
                kind(node).map_or((false, false), |kind| (kind.literal, kind.comment));
            let comment = comment || node.is_extra();
            Syntax {
                kind: node.kind_id(),
                field: field.map_or(0, NonZeroU16::get),
                comment,
                item,
                insertable: false,
                attaching: false,
                prologue: false,
                opaque: literal || comment || node.child_count() == 0,
                broken: node.is_error() || node.is_missing(),
                broken_child: None,
                bytes: node.byte_range(),
                children: 0..0,
                own: 0..0,
            }
        };
        // Breadth first, so the children of each node are appended together.
        let mut found = vec![root];
        let mut nodes = vec![syntax(root, None, false)];
        let mut own = Vec::new();
        let mut cursor = root.walk();
        let mut next = 0;
        while let Some(&node) = found.get(next) {
            if language == Language::Markdown && node.kind() == "setext_heading" {
                return None;
            }
            let rules = kind(node).map_or(&[][..], |kind| kind.rules.as_slice());
            let list = kind(node).and_then(|kind| kind.insertable);
            let (first, first_own) = (found.len(), own.len());
            cursor.reset(node);
            let opaque = nodes.get(next).is_none_or(|parent| parent.opaque);
            if !opaque && cursor.goto_first_child() {
                loop {
                    let child = cursor.node();
                    let omitted = !rules.is_empty() && {
                        let field = cursor.field_name();
                        rules
                            .iter()
                            .any(|entry| entry.omits(child.kind(), child.is_named(), field))
                    };
                    let mut child_syntax =
                        syntax(child, cursor.field_id(), omitted && child.is_named());
                    if let Some(list) = list {
                        list.mark(&mut child_syntax, child, text);
                    }
                    if !child_syntax.comment && !omitted {
                        own.push(found.len());
                    }
                    nodes.push(child_syntax);
                    found.push(child);
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
            let broken_child = nodes.get(first..).and_then(|children| {
                children
                    .iter()
                    .find(|child| child.broken)
                    .map(|child| child.bytes.start)
            });
            if let Some(parent) = nodes.get_mut(next) {
                parent.broken_child = broken_child;
                parent.children = first..found.len();
                parent.own = first_own..own.len();
            }
            next += 1;
        }
        let mut starts: Vec<usize> = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(at, _)| at + 1))
            .collect();
        if starts.last() != Some(&text.len()) {
            starts.push(text.len());
        }
        charge(budget, held)?;
        Some(Self {
            language,
            text,
            clean: !root.has_error(),
            starts,
            nodes,
            own,
            crowded: HashMap::new(),
            held,
        })
    }

    /// The key of the zero-based `lines`, where `place` says where each line of this file
    /// stands, or `None` when the lines are not this file's, a changed region cannot tell a
    /// partial node from a sibling, or `budget` cannot pay for every step of the walk and every
    /// byte of text it records.
    ///
    /// Every key of one tree must take the same `place`.
    fn key(
        &mut self,
        lines: Range<usize>,
        place: &dyn Fn(usize) -> Place,
        budget: &mut usize,
    ) -> Option<Vec<u8>> {
        let line_count = self.starts.len().saturating_sub(1);
        let mut key = |lines: Range<usize>| {
            let range = *self.starts.get(lines.start)?..*self.starts.get(lines.end)?;
            Walk {
                placed: &mut *self,
                range,
                place,
                budget: &mut *budget,
                key: Vec::new(),
                steps: Vec::new(),
            }
            .run()
        };
        if !lines.is_empty() {
            return key(lines);
        }
        // An insertion point: the lines on either side of it, where the file has them.
        let gap = lines.start;
        let mut joined = Vec::new();
        if let Some(above) = gap.checked_sub(1) {
            push_field(&mut joined, b'a', &key(above..gap)?);
        }
        if gap < line_count {
            push_field(&mut joined, b'b', &key(gap..gap + 1)?);
        }
        Some(joined)
    }

    /// The line byte `byte` is on.
    fn row(&self, byte: usize) -> usize {
        self.starts
            .partition_point(|&start| start <= byte)
            .saturating_sub(1)
    }

    /// Whether another child of `parent` of the shape of its child `node` starts in changed
    /// region `region`, so the region cannot tell them apart, under `place`.
    fn crowded(
        &mut self,
        parent: usize,
        node: usize,
        region: usize,
        place: &dyn Fn(usize) -> Place,
        budget: &mut usize,
    ) -> Option<bool> {
        if !self.crowded.contains_key(&parent) {
            let children = self.nodes.get(self.nodes.get(parent)?.children.clone())?;
            charge(budget, children.len())?;
            let (mut seen, mut twice) = (HashSet::new(), HashSet::new());
            for child in children.iter().filter(|child| !child.comment) {
                if let Place::Rewritten(region) = place(self.row(child.bytes.start)) {
                    let start = (self.shape(child), region);
                    if !seen.insert(start) {
                        twice.insert(start);
                    }
                }
            }
            self.crowded.insert(parent, twice);
        }
        let start = (self.shape(self.nodes.get(node)?), region);
        Some(
            self.crowded
                .get(&parent)
                .is_some_and(|twice| twice.contains(&start)),
        )
    }

    /// The shape of `node`.
    fn shape(&self, node: &Syntax) -> Shape {
        let first = self
            .nodes
            .get(node.children.clone())
            .and_then(<[Syntax]>::first);
        Shape {
            kind: node.kind,
            first: first.map(|first| first.kind),
        }
    }
}

/// One key's walk over a [`Placed`] tree, from the root down its partial nodes, in pre-order.
struct Walk<'w, 'a> {
    placed: &'w mut Placed<'a>,
    /// The bytes of the lines keyed.
    range: Range<usize>,
    place: &'w dyn Fn(usize) -> Place,
    budget: &'w mut usize,
    key: Vec<u8>,
    /// What is left to record, the next step last.
    steps: Vec<Step>,
}

/// One step of a [`Walk`].
#[derive(Debug, Clone, Copy)]
enum Step {
    /// A partial node, with its parent.
    Partial { node: usize, parent: Option<usize> },
    /// A child outside the range, recorded whole.
    Own(usize),
    /// The end of a node's children.
    Close,
}

impl Walk<'_, '_> {
    fn run(mut self) -> Option<Vec<u8>> {
        if self.placed.nodes.first()?.relation(&self.range) == Relation::Partial {
            self.steps.push(Step::Partial {
                node: 0,
                parent: None,
            });
        }
        while let Some(step) = self.steps.pop() {
            charge(self.budget, 1)?;
            match step {
                Step::Partial { node, parent } => self.partial(node, parent)?,
                Step::Own(node) => self.own(node)?,
                Step::Close => self.key.push(b')'),
            }
        }
        Some(self.key)
    }

    /// Records a child outside the range: its text when it is opaque, else its own children.
    fn own(&mut self, node: usize) -> Option<()> {
        let syntax = self.placed.nodes.get(node)?;
        if syntax.opaque {
            let text = self.placed.text.get(syntax.bytes.clone())?;
            charge(self.budget, text.len())?;
            self.key.push(b't');
            push_kind(&mut self.key, syntax);
            push_field(&mut self.key, b'x', text.as_bytes());
        } else {
            self.key.push(b'o');
            push_kind(&mut self.key, syntax);
            self.steps.push(Step::Close);
            let own = self.placed.own.get(syntax.own.clone())?;
            self.steps
                .extend(own.iter().rev().map(|&child| Step::Own(child)));
        }
        Some(())
    }

    /// Records partial node `node`, a child of `parent`, and queues its children: its own
    /// syntax before the range, the children that straddle the range's start and its end, and
    /// its own syntax after it.
    fn partial(&mut self, node: usize, parent: Option<usize>) -> Option<()> {
        let syntax = self.placed.nodes.get(node)?;
        if syntax
            .broken_child
            .is_some_and(|start| start < self.range.end)
        {
            return None;
        }
        self.key.push(b'(');
        push_kind(&mut self.key, syntax);
        let (children, own) = (syntax.children.clone(), syntax.own.clone());
        self.anchor(node, parent)?;

        let range = &self.range;
        let nodes = &self.placed.nodes;
        let relation = |child: usize| nodes.get(child).map(|syntax| syntax.relation(range));
        let siblings = nodes.get(children.clone())?;
        let first = children.start
            + siblings.partition_point(|child| child.relation(range) == Relation::Before);
        let end = children.start
            + siblings.partition_point(|child| child.relation(range) != Relation::After);
        let own = self.placed.own.get(own)?;
        let own_first = own.partition_point(|&child| relation(child) == Some(Relation::Before));
        let own_end = own.partition_point(|&child| relation(child) != Some(Relation::After));
        // Of the children that overlap the range, only the first and the last can straddle an
        // end of it; those between lie inside.
        let left = (first < end && relation(first) == Some(Relation::Partial)).then_some(first);
        let right =
            (first + 1 < end && relation(end - 1) == Some(Relation::Partial)).then(|| end - 1);

        self.steps.push(Step::Close);
        let after = own.get(own_end..)?.iter().rev();
        self.steps.extend(after.map(|&child| Step::Own(child)));
        if let Some(right) = right {
            self.steps.push(Step::Partial {
                node: right,
                parent: Some(node),
            });
        }
        if let Some(left) = left {
            self.steps.push(Step::Partial {
                node: left,
                parent: Some(node),
            });
        }
        let before = own.get(..own_first)?.iter().rev();
        self.steps.extend(before.map(|&child| Step::Own(child)));
        Some(())
    }

    /// Records where partial node `node`, a child of `parent`, stands: where its first token is,
    /// unless that is inside the range or starts an item left out of it, or it is the root.
    fn anchor(&mut self, node: usize, parent: Option<usize>) -> Option<()> {
        let Some(parent) = parent else {
            self.key.push(b'-');
            return Some(());
        };
        let nodes = &self.placed.nodes;
        let syntax = nodes.get(node)?;
        // Below the root, a node starts at its first token.
        let start = syntax.bytes.start;
        let first = nodes.get(syntax.children.clone())?.first();
        if start >= self.range.start || first.is_some_and(|child| child.item) {
            self.key.push(b'-');
            return Some(());
        }
        let row = self.placed.row(start);
        match (self.place)(row) {
            Place::Kept(line) => {
                let column = start.saturating_sub(*self.placed.starts.get(row)?);
                self.key.push(b'k');
                self.key.extend_from_slice(&line.to_le_bytes());
                self.key.extend_from_slice(&column.to_le_bytes());
            }
            Place::Rewritten(region) => {
                if self
                    .placed
                    .crowded(parent, node, region, self.place, self.budget)?
                {
                    return None;
                }
                self.key.push(b'r');
                self.key.extend_from_slice(&region.to_le_bytes());
            }
        }
        Some(())
    }
}

/// Takes `cost` from `budget`, or `None` when it cannot pay it.
pub(super) fn charge(budget: &mut usize, cost: usize) -> Option<()> {
    *budget = budget.checked_sub(cost)?;
    Some(())
}

/// Records a node's field and kind.
fn push_kind(key: &mut Vec<u8>, syntax: &Syntax) {
    key.extend_from_slice(&syntax.field.to_le_bytes());
    key.extend_from_slice(&syntax.kind.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use indoc::{formatdoc, indoc};

    use super::*;
    use crate::text::{LineMap, split_lines};

    /// The keys of the line holding `reviewed`, or of the gap before it when `gap`, in `older`
    /// and in `newer`, under the line map between them and omission table `entries`.
    fn keys_with(
        language: Language,
        entries: &[Omission],
        older: &str,
        newer: &str,
        gap: bool,
    ) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
        let map = LineMap::new(&split_lines(older), &split_lines(newer));
        let lines = |text: &str| {
            let line = text
                .lines()
                .position(|line| line.contains("reviewed"))
                .unwrap_or_else(|| panic!("no reviewed line in {text:?}"));
            if gap { line..line } else { line..line + 1 }
        };
        let mut budget = usize::MAX;
        let mut key = |text: &str, place: &dyn Fn(usize) -> Place| {
            Placed::with(language, text, entries.iter().copied(), &mut budget)
                .unwrap_or_else(|| panic!("{language:?} has no tree for {text:?}"))
                .key(lines(text), place, &mut budget)
        };
        (
            key(older, &|line| map.older_place(line)),
            key(newer, &|line| map.newer_place(line)),
        )
    }

    /// [`Placed::new`] with a budget nothing exhausts.
    fn parsed(language: Language, text: &str) -> Option<Placed<'_>> {
        let mut budget = usize::MAX;
        Placed::new(language, text, &mut budget)
    }

    /// Whether the line holding `reviewed` is placed alike in `older` and `newer`.
    fn alike(language: Language, older: &str, newer: &str) -> bool {
        let entries: Vec<Omission> = omissions(language).copied().collect();
        let (older, newer) = keys_with(language, &entries, older, newer, false);
        older.is_some() && older == newer
    }

    /// The name of an entry in [`FIXTURES`].
    fn label(entry: Omission) -> String {
        match entry {
            Omission::Items { parent, .. } => parent.to_owned(),
            Omission::Field { parent, field } => format!("{parent}/{field}"),
            Omission::Commas { parent } => format!("{parent},"),
        }
    }

    /// For an omission entry by its [`label`], two versions of a file that differ only in a
    /// child the entry leaves out, outside the line holding `reviewed`, inside a node the entry
    /// is for.
    struct Fixture {
        languages: &'static [Language],
        entry: &'static str,
        older: &'static str,
        newer: &'static str,
    }

    const RUST_ONLY: &[Language] = &[Language::Rust];
    const PYTHON_ONLY: &[Language] = &[Language::Python];
    /// The TSX grammar, which JavaScript and TSX use, and the TypeScript grammar.
    const ECMASCRIPT_GRAMMARS: &[Language] = &[Language::JavaScript, Language::TypeScript];
    const TSX_GRAMMAR: &[Language] = &[Language::JavaScript];
    const GO_ONLY: &[Language] = &[Language::Go];
    const JSON_ONLY: &[Language] = &[Language::Json];
    const TOML_ONLY: &[Language] = &[Language::Toml];
    const MARKDOWN_ONLY: &[Language] = &[Language::Markdown];

    const FIXTURES: &[Fixture] = &[
        Fixture {
            languages: RUST_ONLY,
            entry: "source_file",
            older: indoc! {"
                fn other() {}
                fn main() {
                    reviewed();
                }
            "},
            newer: indoc! {"
                fn changed() {}
                fn main() {
                    reviewed();
                }
            "},
        },
        Fixture {
            languages: RUST_ONLY,
            entry: "block",
            older: indoc! {"
                fn main() {
                    other();
                    reviewed();
                }
            "},
            newer: indoc! {"
                fn main() {
                    changed();
                    reviewed();
                }
            "},
        },
        Fixture {
            languages: RUST_ONLY,
            entry: "declaration_list",
            older: indoc! {"
                impl Type {
                    fn other() {}
                    fn main() {
                        reviewed();
                    }
                }
            "},
            newer: indoc! {"
                impl Type {
                    fn changed() {}
                    fn main() {
                        reviewed();
                    }
                }
            "},
        },
        Fixture {
            languages: RUST_ONLY,
            entry: "field_declaration_list",
            older: indoc! {"
                struct Type {
                    other: u32,
                    reviewed: u32,
                }
            "},
            newer: indoc! {"
                struct Type {
                    changed: u32,
                    reviewed: u32,
                }
            "},
        },
        Fixture {
            languages: RUST_ONLY,
            entry: "enum_variant_list",
            older: indoc! {"
                enum Kind {
                    Other,
                    Reviewed(reviewed),
                }
            "},
            newer: indoc! {"
                enum Kind {
                    Changed,
                    Reviewed(reviewed),
                }
            "},
        },
        Fixture {
            languages: RUST_ONLY,
            entry: "match_block",
            older: indoc! {"
                fn main() {
                    match value {
                        1 => other(),
                        _ => reviewed(),
                    }
                }
            "},
            newer: indoc! {"
                fn main() {
                    match value {
                        1 => changed(),
                        _ => reviewed(),
                    }
                }
            "},
        },
        Fixture {
            languages: RUST_ONLY,
            entry: "use_list",
            older: indoc! {"
                use crate::{
                    other,
                    reviewed,
                };
            "},
            newer: indoc! {"
                use crate::{
                    changed,
                    reviewed,
                };
            "},
        },
        Fixture {
            languages: RUST_ONLY,
            entry: "field_initializer_list",
            older: indoc! {"
                fn main() {
                    Type {
                        other: 1,
                        reviewed: 2,
                    };
                }
            "},
            newer: indoc! {"
                fn main() {
                    Type {
                        changed: 1,
                        reviewed: 2,
                    };
                }
            "},
        },
        Fixture {
            languages: RUST_ONLY,
            entry: "parameters,",
            older: indoc! {"
                fn main(
                    reviewed: u32,
                    other: u32
                ) {}
            "},
            newer: indoc! {"
                fn main(
                    reviewed: u32,
                    other: u32,
                ) {}
            "},
        },
        Fixture {
            languages: RUST_ONLY,
            entry: "arguments,",
            older: indoc! {"
                fn main() {
                    call(
                        reviewed(),
                        other
                    );
                }
            "},
            newer: indoc! {"
                fn main() {
                    call(
                        reviewed(),
                        other,
                    );
                }
            "},
        },
        Fixture {
            languages: RUST_ONLY,
            entry: "match_arm,",
            older: indoc! {"
                fn main() {
                    match value {
                        _ => {
                            reviewed();
                        },
                    }
                }
            "},
            newer: indoc! {"
                fn main() {
                    match value {
                        _ => {
                            reviewed();
                        }
                    }
                }
            "},
        },
        Fixture {
            languages: PYTHON_ONLY,
            entry: "module",
            older: indoc! {"
                other()
                def main():
                    reviewed()
            "},
            newer: indoc! {"
                changed()
                def main():
                    reviewed()
            "},
        },
        Fixture {
            languages: PYTHON_ONLY,
            entry: "block",
            older: indoc! {"
                def main():
                    other()
                    reviewed()
            "},
            newer: indoc! {"
                def main():
                    changed()
                    reviewed()
            "},
        },
        Fixture {
            languages: PYTHON_ONLY,
            entry: "dictionary",
            older: indoc! {r#"
                value = {
                    "other": 1,
                    "reviewed": 2,
                }
            "#},
            newer: indoc! {r#"
                value = {
                    "changed": 1,
                    "reviewed": 2,
                }
            "#},
        },
        Fixture {
            languages: PYTHON_ONLY,
            entry: "list",
            older: indoc! {"
                value = [
                    other,
                    reviewed,
                ]
            "},
            newer: indoc! {"
                value = [
                    changed,
                    reviewed,
                ]
            "},
        },
        Fixture {
            languages: PYTHON_ONLY,
            entry: "parameters,",
            older: indoc! {"
                def main(
                    reviewed,
                    other
                ):
                    pass
            "},
            newer: indoc! {"
                def main(
                    reviewed,
                    other,
                ):
                    pass
            "},
        },
        Fixture {
            languages: PYTHON_ONLY,
            entry: "argument_list,",
            older: indoc! {"
                call(
                    reviewed(),
                    other
                )
            "},
            newer: indoc! {"
                call(
                    reviewed(),
                    other,
                )
            "},
        },
        Fixture {
            languages: ECMASCRIPT_GRAMMARS,
            entry: "program",
            older: indoc! {"
                other();
                function main() {
                  reviewed();
                }
            "},
            newer: indoc! {"
                changed();
                function main() {
                  reviewed();
                }
            "},
        },
        Fixture {
            languages: ECMASCRIPT_GRAMMARS,
            entry: "statement_block",
            older: indoc! {"
                function main() {
                  other();
                  reviewed();
                }
            "},
            newer: indoc! {"
                function main() {
                  changed();
                  reviewed();
                }
            "},
        },
        Fixture {
            languages: ECMASCRIPT_GRAMMARS,
            entry: "class_body",
            older: indoc! {"
                class Type {
                  other() {}
                  main() {
                    reviewed();
                  }
                }
            "},
            newer: indoc! {"
                class Type {
                  changed() {}
                  main() {
                    reviewed();
                  }
                }
            "},
        },
        Fixture {
            languages: ECMASCRIPT_GRAMMARS,
            entry: "switch_body",
            older: indoc! {"
                switch (value) {
                  case 1:
                    other();
                    break;
                  case 2:
                    reviewed();
                }
            "},
            newer: indoc! {"
                switch (value) {
                  case 3:
                    other();
                    break;
                  case 2:
                    reviewed();
                }
            "},
        },
        Fixture {
            languages: ECMASCRIPT_GRAMMARS,
            entry: "object",
            older: indoc! {"
                value = {
                  other: 1,
                  reviewed: 2,
                };
            "},
            newer: indoc! {"
                value = {
                  changed: 1,
                  reviewed: 2,
                };
            "},
        },
        Fixture {
            languages: ECMASCRIPT_GRAMMARS,
            entry: "array",
            older: indoc! {"
                value = [
                  other,
                  reviewed,
                ];
            "},
            newer: indoc! {"
                value = [
                  changed,
                  reviewed,
                ];
            "},
        },
        Fixture {
            languages: ECMASCRIPT_GRAMMARS,
            entry: "object_type",
            older: indoc! {"
                type Type = {
                  other: number;
                  reviewed: number;
                };
            "},
            newer: indoc! {"
                type Type = {
                  changed: number;
                  reviewed: number;
                };
            "},
        },
        Fixture {
            languages: ECMASCRIPT_GRAMMARS,
            entry: "interface_body",
            older: indoc! {"
                interface Type {
                  other: number;
                  reviewed: number;
                }
            "},
            newer: indoc! {"
                interface Type {
                  changed: number;
                  reviewed: number;
                }
            "},
        },
        Fixture {
            languages: ECMASCRIPT_GRAMMARS,
            entry: "switch_case/body",
            older: indoc! {"
                switch (value) {
                  case 1:
                    other();
                    reviewed();
                }
            "},
            newer: indoc! {"
                switch (value) {
                  case 1:
                    changed();
                    reviewed();
                }
            "},
        },
        Fixture {
            languages: ECMASCRIPT_GRAMMARS,
            entry: "switch_default/body",
            older: indoc! {"
                switch (value) {
                  default:
                    other();
                    reviewed();
                }
            "},
            newer: indoc! {"
                switch (value) {
                  default:
                    changed();
                    reviewed();
                }
            "},
        },
        Fixture {
            languages: ECMASCRIPT_GRAMMARS,
            entry: "formal_parameters,",
            older: indoc! {"
                function main(
                  reviewed,
                  other
                ) {}
            "},
            newer: indoc! {"
                function main(
                  reviewed,
                  other,
                ) {}
            "},
        },
        Fixture {
            languages: ECMASCRIPT_GRAMMARS,
            entry: "arguments,",
            older: indoc! {"
                call(
                  reviewed(),
                  other
                );
            "},
            newer: indoc! {"
                call(
                  reviewed(),
                  other,
                );
            "},
        },
        Fixture {
            languages: TSX_GRAMMAR,
            entry: "jsx_element",
            older: indoc! {"
                const view = (
                  <div>
                    <Other />
                    <Reviewed reviewed />
                  </div>
                );
            "},
            newer: indoc! {"
                const view = (
                  <div>
                    <Changed />
                    <Reviewed reviewed />
                  </div>
                );
            "},
        },
        Fixture {
            languages: TSX_GRAMMAR,
            entry: "jsx_opening_element/attribute",
            older: indoc! {r#"
                const view = (
                  <div
                    other="1"
                    reviewed="2"
                  >
                    text
                  </div>
                );
            "#},
            newer: indoc! {r#"
                const view = (
                  <div
                    changed="1"
                    reviewed="2"
                  >
                    text
                  </div>
                );
            "#},
        },
        Fixture {
            languages: TSX_GRAMMAR,
            entry: "jsx_self_closing_element/attribute",
            older: indoc! {r#"
                const view = (
                  <div
                    other="1"
                    reviewed="2"
                  />
                );
            "#},
            newer: indoc! {r#"
                const view = (
                  <div
                    changed="1"
                    reviewed="2"
                  />
                );
            "#},
        },
        Fixture {
            languages: GO_ONLY,
            entry: "source_file",
            older: indoc! {"
                package main

                func other() {}

                func main() {
                \treviewed()
                }
            "},
            newer: indoc! {"
                package main

                func changed() {}

                func main() {
                \treviewed()
                }
            "},
        },
        Fixture {
            languages: GO_ONLY,
            entry: "statement_list",
            older: indoc! {"
                package main

                func main() {
                \tother()
                \treviewed()
                }
            "},
            newer: indoc! {"
                package main

                func main() {
                \tchanged()
                \treviewed()
                }
            "},
        },
        Fixture {
            languages: GO_ONLY,
            entry: "expression_switch_statement",
            older: indoc! {"
                package main

                func main() {
                \tswitch value {
                \tcase 1:
                \t\tother()
                \tcase 2:
                \t\treviewed()
                \t}
                }
            "},
            newer: indoc! {"
                package main

                func main() {
                \tswitch value {
                \tcase 3:
                \t\tother()
                \tcase 2:
                \t\treviewed()
                \t}
                }
            "},
        },
        Fixture {
            languages: GO_ONLY,
            entry: "type_switch_statement",
            older: indoc! {"
                package main

                func main() {
                \tswitch value.(type) {
                \tcase int:
                \t\tother()
                \tcase string:
                \t\treviewed()
                \t}
                }
            "},
            newer: indoc! {"
                package main

                func main() {
                \tswitch value.(type) {
                \tcase float64:
                \t\tother()
                \tcase string:
                \t\treviewed()
                \t}
                }
            "},
        },
        Fixture {
            languages: GO_ONLY,
            entry: "select_statement",
            older: indoc! {"
                package main

                func main() {
                \tselect {
                \tcase <-first:
                \t\tother()
                \tcase <-second:
                \t\treviewed()
                \t}
                }
            "},
            newer: indoc! {"
                package main

                func main() {
                \tselect {
                \tcase <-third:
                \t\tother()
                \tcase <-second:
                \t\treviewed()
                \t}
                }
            "},
        },
        Fixture {
            languages: GO_ONLY,
            entry: "field_declaration_list",
            older: indoc! {"
                package main

                type Type struct {
                \tOther    int
                \treviewed int
                }
            "},
            newer: indoc! {"
                package main

                type Type struct {
                \tChanged  int
                \treviewed int
                }
            "},
        },
        Fixture {
            languages: GO_ONLY,
            entry: "literal_value",
            older: indoc! {"
                package main

                var value = []int{
                \tother,
                \treviewed,
                }
            "},
            newer: indoc! {"
                package main

                var value = []int{
                \tchanged,
                \treviewed,
                }
            "},
        },
        Fixture {
            languages: GO_ONLY,
            entry: "import_spec_list",
            older: indoc! {r#"
                package main

                import (
                    "other"
                    "reviewed"
                )
            "#},
            newer: indoc! {r#"
                package main

                import (
                    "changed"
                    "reviewed"
                )
            "#},
        },
        Fixture {
            languages: GO_ONLY,
            entry: "parameter_list,",
            older: indoc! {"
                package main

                func main(
                \treviewed int,
                \tother int,
                ) {
                }
            "},
            newer: indoc! {"
                package main

                func main(
                \treviewed int,
                \tother int) {
                }
            "},
        },
        Fixture {
            languages: GO_ONLY,
            entry: "argument_list,",
            older: indoc! {"
                package main

                func main() {
                \tcall(
                \t\treviewed(),
                \t\tother,
                \t)
                }
            "},
            newer: indoc! {"
                package main

                func main() {
                \tcall(
                \t\treviewed(),
                \t\tother)
                }
            "},
        },
        Fixture {
            languages: JSON_ONLY,
            entry: "document",
            older: indoc! {r#"
                {
                  "reviewed": 1
                }
                "other"
            "#},
            newer: indoc! {r#"
                {
                  "reviewed": 1
                }
                "changed"
            "#},
        },
        Fixture {
            languages: JSON_ONLY,
            entry: "object",
            older: indoc! {r#"
                {
                  "other": 1,
                  "reviewed": 2
                }
            "#},
            newer: indoc! {r#"
                {
                  "changed": 1,
                  "reviewed": 2
                }
            "#},
        },
        Fixture {
            languages: JSON_ONLY,
            entry: "array",
            older: indoc! {r#"
                [
                  "other",
                  "reviewed"
                ]
            "#},
            newer: indoc! {r#"
                [
                  "changed",
                  "reviewed"
                ]
            "#},
        },
        Fixture {
            languages: TOML_ONLY,
            entry: "document",
            older: indoc! {"
                other = 1
                [table]
                reviewed = 2
            "},
            newer: indoc! {"
                changed = 1
                [table]
                reviewed = 2
            "},
        },
        Fixture {
            languages: TOML_ONLY,
            entry: "table",
            older: indoc! {"
                [table]
                other = 1
                reviewed = 2
            "},
            newer: indoc! {"
                [table]
                changed = 1
                reviewed = 2
            "},
        },
        Fixture {
            languages: TOML_ONLY,
            entry: "table_array_element",
            older: indoc! {"
                [[table]]
                other = 1
                reviewed = 2
            "},
            newer: indoc! {"
                [[table]]
                changed = 1
                reviewed = 2
            "},
        },
        Fixture {
            languages: TOML_ONLY,
            entry: "array",
            older: indoc! {r#"
                value = [
                  "other",
                  "reviewed",
                ]
            "#},
            newer: indoc! {r#"
                value = [
                  "changed",
                  "reviewed",
                ]
            "#},
        },
        Fixture {
            languages: TOML_ONLY,
            entry: "inline_table",
            older: indoc! {r#"
                value = { list = [
                  "reviewed",
                ], other = 1 }
            "#},
            newer: indoc! {r#"
                value = { list = [
                  "reviewed",
                ], changed = 1 }
            "#},
        },
        Fixture {
            languages: MARKDOWN_ONLY,
            entry: "document",
            older: indoc! {"
                # One

                other

                # Two

                reviewed
            "},
            newer: indoc! {"
                # Uno

                other

                # Two

                reviewed
            "},
        },
        Fixture {
            languages: MARKDOWN_ONLY,
            entry: "section",
            older: indoc! {"
                # Title

                other

                reviewed
            "},
            newer: indoc! {"
                # Title

                changed

                reviewed
            "},
        },
        Fixture {
            languages: MARKDOWN_ONLY,
            entry: "list",
            older: indoc! {"
                - other
                - reviewed
            "},
            newer: indoc! {"
                - changed
                - reviewed
            "},
        },
    ];

    /// The languages whose omission tables the fixtures cover: every grammar once.
    const LANGUAGES: &[Language] = &[
        Language::Rust,
        Language::Python,
        Language::JavaScript,
        Language::TypeScript,
        Language::Go,
        Language::Json,
        Language::Toml,
        Language::Markdown,
    ];

    /// For a kind an [`Omission::Items`] entry keeps, two versions of a file that differ only in
    /// a child of that kind, outside the line holding `reviewed`, inside a node the entry is for.
    struct Kept {
        language: Language,
        parent: &'static str,
        kind: &'static str,
        older: &'static str,
        newer: &'static str,
    }

    const KEPT: &[Kept] = &[
        Kept {
            language: Language::Rust,
            parent: "block",
            kind: "label",
            older: indoc! {"
                fn main() {
                    'outer: {
                        reviewed();
                    }
                }
            "},
            newer: indoc! {"
                fn main() {
                    'inner: {
                        reviewed();
                    }
                }
            "},
        },
        Kept {
            language: Language::Toml,
            parent: "document",
            kind: "table",
            older: indoc! {"
                [one]
                other = 1
                [table]
                reviewed = 2
            "},
            newer: indoc! {"
                [uno]
                other = 1
                [table]
                reviewed = 2
            "},
        },
        Kept {
            language: Language::Toml,
            parent: "document",
            kind: "table_array_element",
            older: indoc! {"
                [[one]]
                other = 1
                [table]
                reviewed = 2
            "},
            newer: indoc! {"
                [[uno]]
                other = 1
                [table]
                reviewed = 2
            "},
        },
        Kept {
            language: Language::Toml,
            parent: "table",
            kind: "bare_key",
            older: indoc! {"
                [table]
                reviewed = 1
            "},
            newer: indoc! {"
                [renamed]
                reviewed = 1
            "},
        },
        Kept {
            language: Language::Toml,
            parent: "table",
            kind: "dotted_key",
            older: indoc! {"
                [table.one]
                reviewed = 1
            "},
            newer: indoc! {"
                [table.uno]
                reviewed = 1
            "},
        },
        Kept {
            language: Language::Toml,
            parent: "table",
            kind: "quoted_key",
            older: indoc! {r#"
                ["one"]
                reviewed = 1
            "#},
            newer: indoc! {r#"
                ["uno"]
                reviewed = 1
            "#},
        },
        Kept {
            language: Language::Toml,
            parent: "table_array_element",
            kind: "bare_key",
            older: indoc! {"
                [[table]]
                reviewed = 1
            "},
            newer: indoc! {"
                [[renamed]]
                reviewed = 1
            "},
        },
        Kept {
            language: Language::Toml,
            parent: "table_array_element",
            kind: "dotted_key",
            older: indoc! {"
                [[table.one]]
                reviewed = 1
            "},
            newer: indoc! {"
                [[table.uno]]
                reviewed = 1
            "},
        },
        Kept {
            language: Language::Toml,
            parent: "table_array_element",
            kind: "quoted_key",
            older: indoc! {r#"
                [["one"]]
                reviewed = 1
            "#},
            newer: indoc! {r#"
                [["uno"]]
                reviewed = 1
            "#},
        },
        Kept {
            language: Language::Markdown,
            parent: "section",
            kind: "atx_heading",
            older: indoc! {"
                # Title

                reviewed
            "},
            newer: indoc! {"
                # Renamed

                reviewed
            "},
        },
    ];

    /// Every kind an entry keeps among the items it leaves out has a fixture whose versions are
    /// placed alike only without that kind kept: the fixture holds a node of the entry's kind
    /// with such a child, which names it.
    #[test]
    fn every_kept_kind_is_exercised_by_its_fixture() {
        for &language in LANGUAGES {
            let table: Vec<Omission> = omissions(language).copied().collect();
            for (index, &entry) in table.iter().enumerate() {
                let Omission::Items { parent, except } = entry else {
                    continue;
                };
                for &kind in except {
                    let fixture = KEPT
                        .iter()
                        .find(|fixture| {
                            (fixture.language, fixture.parent, fixture.kind)
                                == (language, parent, kind)
                        })
                        .unwrap_or_else(|| panic!("{language:?} {parent} {kind} has no fixture"));
                    let (older, newer) =
                        keys_with(language, &table, fixture.older, fixture.newer, false);
                    assert!(
                        older.is_some() && newer.is_some() && older != newer,
                        "{language:?} {parent} {kind}: placed alike"
                    );
                    let others: Vec<&str> = except
                        .iter()
                        .copied()
                        .filter(|&other| other != kind)
                        .collect();
                    let others: &'static [&'static str] = others.leak();
                    let mut without = table.clone();
                    if let Some(slot) = without.get_mut(index) {
                        *slot = Omission::Items {
                            parent,
                            except: others,
                        };
                    }
                    let (older, newer) =
                        keys_with(language, &without, fixture.older, fixture.newer, false);
                    assert!(
                        older.is_some() && older == newer,
                        "{language:?} {parent} {kind}: the fixture needs no kept kind"
                    );
                }
            }
        }
        assert_eq!(
            KEPT.len(),
            LANGUAGES
                .iter()
                .flat_map(|&language| omissions(language))
                .map(|entry| match entry {
                    Omission::Items { except, .. } => except.len(),
                    Omission::Field { .. } | Omission::Commas { .. } => 0,
                })
                .sum::<usize>(),
            "every fixture is for a kept kind"
        );
    }

    /// Every entry of every omission table has a fixture whose versions are placed alike with
    /// the table and not without the entry: the fixture holds a node of the entry's kind with a
    /// child the entry leaves out, so the grammar has the shape the entry relies on.
    #[test]
    fn every_omission_is_exercised_by_its_fixture() {
        for &language in LANGUAGES {
            let table: Vec<Omission> = omissions(language).copied().collect();
            for (index, &entry) in table.iter().enumerate() {
                let label = label(entry);
                let fixture = FIXTURES
                    .iter()
                    .find(|fixture| fixture.entry == label && fixture.languages.contains(&language))
                    .unwrap_or_else(|| panic!("{language:?} {label} has no fixture"));
                let (older, newer) =
                    keys_with(language, &table, fixture.older, fixture.newer, false);
                assert!(
                    older.is_some() && older == newer,
                    "{language:?} {label}: not placed alike with its entry"
                );
                let without: Vec<Omission> = table
                    .iter()
                    .enumerate()
                    .filter(|&(other, _)| other != index)
                    .map(|(_, &entry)| entry)
                    .collect();
                let (older, newer) =
                    keys_with(language, &without, fixture.older, fixture.newer, false);
                assert_ne!(
                    older, newer,
                    "{language:?} {label}: the fixture needs no entry"
                );
            }
        }
        // Every fixture is for an entry its languages have.
        for fixture in FIXTURES {
            for &language in fixture.languages {
                assert!(
                    omissions(language).any(|&entry| label(entry) == fixture.entry),
                    "{language:?} has no entry {}",
                    fixture.entry
                );
            }
        }
    }

    /// Code moved into another function with the lines around it is placed elsewhere, in every
    /// language: the function's own syntax, or where it stands, differs.
    #[test]
    fn code_moved_into_another_function_is_placed_elsewhere() {
        let cases = [
            (
                Language::Rust,
                indoc! {"
                    fn main() {
                        reviewed();
                    }
                    fn other() {
                    }
                "},
                indoc! {"
                    fn main() {
                    }
                    fn other() {
                        reviewed();
                    }
                "},
            ),
            (
                Language::Python,
                indoc! {"
                    def main():
                        reviewed()
                    def other():
                        pass
                "},
                indoc! {"
                    def main():
                        pass
                    def other():
                        reviewed()
                "},
            ),
            (
                Language::JavaScript,
                indoc! {"
                    function main() {
                      reviewed();
                    }
                    function other() {
                    }
                "},
                indoc! {"
                    function main() {
                    }
                    function other() {
                      reviewed();
                    }
                "},
            ),
            (
                Language::Go,
                indoc! {"
                    package main

                    func main() {
                    \treviewed()
                    }

                    func other() {
                    }
                "},
                indoc! {"
                    package main

                    func main() {
                    }

                    func other() {
                    \treviewed()
                    }
                "},
            ),
        ];
        for (language, older, newer) in cases {
            assert!(!alike(language, older, newer), "{language:?}");
        }
    }

    /// Data moved into another object, table or section with the lines around it is placed
    /// elsewhere.
    #[test]
    fn data_moved_into_another_table_is_placed_elsewhere() {
        let cases = [
            (
                Language::Json,
                indoc! {r#"
                    {
                      "one": {
                        "reviewed": 1
                      },
                      "two": {
                      }
                    }
                "#},
                indoc! {r#"
                    {
                      "one": {
                      },
                      "two": {
                        "reviewed": 1
                      }
                    }
                "#},
            ),
            (
                Language::Toml,
                indoc! {"
                    [one]
                    reviewed = 1
                    [two]
                "},
                indoc! {"
                    [one]
                    [two]
                    reviewed = 1
                "},
            ),
            (
                Language::Markdown,
                indoc! {"
                    # One

                    reviewed

                    # Two
                "},
                indoc! {"
                    # One

                    # Two

                    reviewed
                "},
            ),
        ];
        for (language, older, newer) in cases {
            assert!(!alike(language, older, newer), "{language:?}");
        }
    }

    /// Two guards that read alike are told apart by where each starts along the line map: on
    /// another line that stays, or in another changed region.
    #[test]
    fn guards_that_read_alike_are_told_apart_by_where_they_start() {
        let calls = indoc! {"
            c1();
            c2();
            c3();
            reviewed();
            d1();
            d2();
            d3();
        "};
        let older = formatdoc! {"
            function main() {{
              if (ready) {{
                x();
              }}
              if (ready) {{
            {calls}  }}
            }}
        "};
        // The calls under the first guard, which now holds the second.
        let newer = |guard: &str| {
            formatdoc! {"
                function main() {{
                  {guard} {{
                    x();
                  {guard} {{
                  }}
                {calls}  }}
                }}
            "}
        };
        // The first lines of both guards stay.
        assert!(!alike(Language::JavaScript, &older, &newer("if (ready)")));
        // A formatter rewrites both, in changed regions of their own.
        assert!(!alike(Language::JavaScript, &older, &newer("if ( ready )")));
    }

    /// What a construct around the range is, and what it holds outside the range, are part of
    /// the key: a `switch`'s value, a TOML table turned into an array of tables, and the `catch`
    /// of a `try` the range opens.
    #[test]
    fn the_constructs_around_a_range_are_keyed_whole() {
        let switch = |value: &str| {
            formatdoc! {"
                package main

                func main() {{
                \tswitch {value} {{
                \tcase 1:
                \t\tc1()
                \t\tc2()
                \t\tc3()
                \t\treviewed()
                \t}}
                }}
            "}
        };
        assert!(!alike(Language::Go, &switch("first"), &switch("second")));
        let table = indoc! {"
            [job]
            reviewed = 1
        "};
        let array = indoc! {"
            [[job]]
            reviewed = 1
        "};
        assert!(!alike(Language::Toml, table, array));
        let opened = |error: &str| {
            formatdoc! {"
                function main() {{
                  reviewed(); try {{
                    run();
                  }} catch ({error}) {{}}
                }}
            "}
        };
        assert!(!alike(
            Language::JavaScript,
            &opened("parse"),
            &opened("network")
        ));
    }

    /// A formatter that wraps a function's header, with a trailing comma, or a condition leaves
    /// the code inside where it was: its first line is in one changed region on both sides, and
    /// whitespace and that comma are no part of a key.
    #[test]
    fn a_wrapped_header_leaves_its_body_in_place() {
        let older = indoc! {"
            function main(first, second) {
              if (first && second) {
                reviewed();
              }
            }
        "};
        let newer = indoc! {"
            function main(
              first,
              second,
            ) {
              if (
                first &&
                second
              ) {
                reviewed();
              }
            }
        "};
        assert!(alike(Language::JavaScript, older, newer));
    }

    /// Two siblings of one kind that start in one changed region cannot be told apart by it,
    /// so a range in either has no key, though the lines around the range map and the region
    /// holds both blocks' first lines on each side; siblings in two regions keep their keys.
    #[test]
    fn a_changed_region_tells_apart_only_one_sibling_of_a_kind() {
        let block = |header: &str, body: &str| {
            formatdoc! {"
                  {header} {{
                {body}  }}
            "}
        };
        let calls = indoc! {"
                c1();
                c2();
                c3();
                reviewed();
                d1();
                d2();
                d3();
        "};
        let fallback = "    fallback();\n";
        let file = |first: &str, second: &str| {
            formatdoc! {"
                function main() {{
                {first}{second}}}
            "}
        };
        let older = file(&block("if (ready)", calls), &block("if (ready)", fallback));
        let newer = file(
            &block("if ( ready )", fallback),
            &block("if ( ready )", calls),
        );
        assert!(!alike(Language::JavaScript, &older, &newer));

        // Two functions whose headers a formatter wraps, each in a region of its own.
        let function = |name: &str, header: &str, body: &str| {
            formatdoc! {"
                function {name}({header}) {{
                {body}}}
            "}
        };
        let older = [
            function("first", "a, b", fallback),
            function("second", "a, b", calls),
        ]
        .concat();
        let wrapped = indoc! {"

              a,
              b,
            "};
        let newer = [
            function("first", wrapped, fallback),
            function("second", wrapped, calls),
        ]
        .concat();
        assert!(alike(Language::JavaScript, &older, &newer));
    }

    /// An insertion point has the keys of the lines on either side of it, so a deletion at the
    /// end of a Python block moved under another function is placed elsewhere, and at the start
    /// of a file only the line below counts.
    #[test]
    fn an_insertion_point_is_keyed_by_its_neighbors() {
        let entries: Vec<Omission> = omissions(Language::Python).copied().collect();
        let gap =
            |older: &str, newer: &str| keys_with(Language::Python, &entries, older, newer, true);
        let older = indoc! {"
            def main():
                first()
            reviewed()
        "};
        let moved = indoc! {"
            def other():
                first()
            reviewed()
        "};
        let (older_key, moved_key) = gap(older, moved);
        assert!(older_key.is_some() && moved_key.is_some());
        assert_ne!(older_key, moved_key);
        let edited = indoc! {"
            def main():
                first()
            reviewed()
            more()
        "};
        let (older_key, edited_key) = gap(older, edited);
        assert!(older_key.is_some() && older_key == edited_key);
        // At the start of a file only the line below counts.
        let list = indoc! {"
            reviewed = [
                1,
            ]
        "};
        let (older_key, newer_key) = gap(list, list);
        assert!(older_key.is_some() && older_key == newer_key);
        let tuple = indoc! {"
            reviewed = (
                1,
            )
        "};
        let (list_key, tuple_key) = gap(list, tuple);
        assert_ne!(list_key, tuple_key);
    }

    /// A parse error breaks only the keys whose constructs it breaks before the range ends:
    /// not one inside another statement or after the range.
    #[test]
    fn a_parse_error_breaks_only_the_keys_it_reaches() {
        let main = indoc! {"
            function main() {
              c1();
              reviewed();
              d1();
            }
        "};
        // The key of the line of `reviewed();`, each line kept where it is.
        let key = |text: &str| {
            let mut placed = parsed(Language::JavaScript, text).unwrap();
            let line = text
                .lines()
                .position(|line| line.contains("reviewed"))
                .unwrap();
            placed.key(line..line + 1, &Place::Kept, &mut usize::MAX.clone())
        };
        let clean = key(main).unwrap();
        assert_eq!(
            key(&main.replace("c1();", "c1(;")).as_ref(),
            Some(&clean),
            "inside another statement"
        );
        let after = formatdoc! {"
            {main}function broken( {{
        "};
        assert_eq!(key(&after).as_ref(), Some(&clean), "after the range");
        let string = main.replace(
            "  c1();",
            indoc! {r#"
              "abc
              c1();"#},
        );
        assert_eq!(
            key(&string),
            None,
            "a made-up statement above it in its block"
        );
        let header = formatdoc! {"
            function broken( {{
            {main}"};
        assert_eq!(key(&header), None, "a made-up construct around it");
        let unclosed = formatdoc! {"
            function other() {{
              x();
            {main}"};
        assert_ne!(
            key(&unclosed).as_ref(),
            Some(&clean),
            "an unclosed function around it"
        );
    }

    /// A Markdown document with a Setext heading has no keys.
    #[test]
    fn a_tree_that_proves_nothing_has_no_keys() {
        let setext = indoc! {"
            Title
            =====

            reviewed
        "};
        assert!(parsed(Language::Markdown, setext).is_none());
        let atx = indoc! {"
            # Title

            reviewed
        "};
        assert!(parsed(Language::Markdown, atx).is_some());
    }

    /// A key the budget cannot pay for whole is none.
    #[test]
    fn a_key_past_the_budget_is_none() {
        let text = indoc! {"
            fn main() {
                reviewed();
            }
        "};
        let mut placed = parsed(Language::Rust, text).unwrap();
        let mut budget = 1;
        assert_eq!(placed.key(1..2, &Place::Kept, &mut budget), None);
        let mut budget = usize::MAX;
        assert!(placed.key(1..2, &Place::Kept, &mut budget).is_some());
        // A key that records no text still pays for each step of its walk.
        let array = indoc! {r#"
            [
              "reviewed"
            ]
        "#};
        let mut placed = parsed(Language::Json, array).unwrap();
        let mut budget = 1;
        assert_eq!(placed.key(1..2, &Place::Kept, &mut budget), None);
    }

    /// An opening bracket places its construct: code moved from one nested array into the next,
    /// whose items and punctuation the omission table leaves out, is placed elsewhere.
    #[test]
    fn an_opening_bracket_places_its_construct() {
        let json = |first: &str, second: &str| {
            formatdoc! {"
                [
                  [
                    1{first}
                  ],
                  [
                    2{second}
                  ]
                ]
            "}
        };
        let moved = indoc! {r#"
            ,
                "reviewed""#};
        assert!(!alike(Language::Json, &json(moved, ""), &json("", moved)));
        let python = |first: &str, second: &str| {
            formatdoc! {"
                values = [
                    [
                        1,
                {first}    ],
                    [
                        2,
                {second}    ],
                ]
            "}
        };
        let moved = "        reviewed,\n";
        assert!(!alike(
            Language::Python,
            &python(moved, ""),
            &python("", moved)
        ));
    }

    /// A tree is paid for before it is built, node by node: a long array whose text the budget
    /// can pay for, but not its nodes, is never built.
    #[test]
    fn a_tree_the_budget_cannot_hold_is_never_built() {
        let text = format!("[{}0]", "0,".repeat(10_000));
        let mut budget = text.len() * 2;
        assert!(Placed::new(Language::Json, &text, &mut budget).is_none());
        let mut budget = usize::MAX;
        let placed = Placed::new(Language::Json, &text, &mut budget).unwrap();
        assert_eq!(usize::MAX - budget, text.len() + placed.held);
        assert!(placed.held >= 20_000 * size_of::<Syntax>());
    }

    /// A Markdown file with a Setext heading pays for its text but takes nothing for its nodes,
    /// so several of them leave enough for a later file's tree.
    #[test]
    fn a_tree_refused_takes_nothing_for_its_nodes() {
        let setext = indoc! {"
            Title
            =====

            reviewed
        "};
        let later = indoc! {"
            # Title

            reviewed
        "};
        let mut unbounded = usize::MAX;
        assert!(Placed::new(Language::Markdown, later, &mut unbounded).is_some());
        let cost = usize::MAX - unbounded;
        let files = 20;
        let mut budget = setext.len() * files + cost;
        for _ in 0..files {
            let before = budget;
            assert!(Placed::new(Language::Markdown, setext, &mut budget).is_none());
            assert_eq!(before - budget, setext.len());
        }
        assert!(Placed::new(Language::Markdown, later, &mut budget).is_some());
    }

    /// A pair holds both trees or none: when the newer tree cannot be built, the older one's
    /// nodes are paid back, and only the two texts stay paid for.
    #[test]
    fn a_pair_whose_newer_tree_fails_pays_back_the_older() {
        let older = indoc! {"
            # Title

            reviewed
        "};
        let newer = indoc! {"
            Title
            =====

            reviewed
        "};
        let mut budget = usize::MAX;
        assert!(Pair::new(Language::Markdown, older, newer, &mut budget).is_none());
        assert_eq!(usize::MAX - budget, older.len() + newer.len());
    }

    /// A key looks nowhere among the root's children for where the root stands, so the keys of
    /// a file that opens with many comments take no time for them.
    #[test]
    fn the_comments_that_open_a_file_cost_its_keys_nothing() {
        let comments = 100_000;
        let text = formatdoc! {"
            {comments}fn main() {{
                reviewed();
            }}
        ", comments = "// note\n".repeat(comments)};
        let started = std::time::Instant::now();
        let mut placed = parsed(Language::Rust, &text).unwrap();
        let mut budget = usize::MAX;
        for line in 0..comments {
            assert!(
                placed
                    .key(line..line + 1, &Place::Kept, &mut budget)
                    .is_some()
            );
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "took {:?}",
            started.elapsed()
        );
    }

    /// The walk down a deep tree is iterative and does constant work per partial node: a line
    /// in the middle of a long left-deep sum, every line one term, has a key at once.
    #[test]
    fn deep_trees_key_in_linear_time() {
        let terms = 25_000;
        let text = formatdoc! {"
            const SUM: u64 = 0
            {terms}    ;
        ", terms = "    + 1\n".repeat(terms)};
        let started = std::time::Instant::now();
        let mut placed = parsed(Language::Rust, &text).unwrap();
        let line = terms / 2;
        let mut budget = usize::MAX;
        assert!(
            placed
                .key(line..line + 1, &Place::Kept, &mut budget)
                .is_some()
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "took {:?}",
            started.elapsed()
        );
    }
}
