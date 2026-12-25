//! A formatting proof for Markdown paragraph reflow in ordinary HTML rendering.
//!
//! The block grammar identifies paragraphs and the inline grammar separates prose from markup.
//! The proof preserves bytes outside paragraphs and inside inline markup.
//! Raw HTML can change how a renderer treats whitespace, so a document containing it proves
//! nothing.

use std::ops::Range;

use tree_sitter::{Node, Parser, Tree};

use crate::syntax::{Word, push_field};
use crate::text::generic_tokens;

/// Which soft breaks of a paragraph a canonical form takes for spaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Breaks {
    /// A break before a word: the rule of the per-chunk proof, whose results analyses keep.
    BeforeWords,
    /// Also a break before an opening parenthesis, which opens no block: the rule of the proof
    /// that a change since review is only a rewrap.
    AlsoBeforeParentheses,
}

/// Returns the source with proven paragraph soft breaks represented as spaces, those that
/// `breaks` takes.
pub(crate) fn canonical(source: &str, tree: &Tree, breaks: Breaks) -> Option<Vec<u8>> {
    let mut canonical = Canonical::of(source);
    each_paragraph(source, tree, |paragraph| canonical.push(paragraph, breaks))?;
    canonical.finish()
}

/// The words of each paragraph of the document `tree` holds whose line breaks a rewrap may move,
/// as bytes of `source`, or `None` where the proof reads nothing of the document.
pub(crate) fn paragraphs(source: &str, tree: &Tree) -> Option<Vec<Vec<Word>>> {
    let mut paragraphs = Vec::new();
    each_paragraph(source, tree, |paragraph| {
        paragraphs.extend(paragraph.alone_words());
        Some(())
    })?;
    Some(paragraphs)
}

/// The document's [`canonical`] form, with [`Breaks::BeforeWords`], and its [`paragraphs`], in
/// one walk.
pub(crate) fn read(source: &str, tree: &Tree) -> Option<(Vec<u8>, Vec<Vec<Word>>)> {
    let mut canonical = Canonical::of(source);
    let mut paragraphs = Vec::new();
    each_paragraph(source, tree, |paragraph| {
        paragraphs.extend(paragraph.alone_words());
        canonical.push(paragraph, Breaks::BeforeWords)
    })?;
    Some((canonical.finish()?, paragraphs))
}

/// A paragraph of a document: its `inline` node, its text without continuations, and the inline
/// grammar's tree of that text.
struct Inline<'a> {
    source: &'a str,
    node: Node<'a>,
    body: &'a str,
    root: Node<'a>,
}

/// Calls `visit` with each paragraph of the document `tree` holds, in order; `None` when the
/// document has a parse error or raw HTML, which may render its whitespace, or `visit` returns
/// `None`.
fn each_paragraph(
    source: &str,
    tree: &Tree,
    mut visit: impl FnMut(&Inline<'_>) -> Option<()>,
) -> Option<()> {
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_md::INLINE_LANGUAGE.into())
        .ok()?;
    for node in nodes(root) {
        if node.kind() == "html_block" {
            return None;
        }
        if node.kind() != "inline" {
            continue;
        }
        let body = without_continuations(source, node)?;
        let inline = parser.parse(&body, None)?;
        let root = inline.root_node();
        if root.has_error() || nodes(root).any(|node| node.kind() == "html_tag") {
            return None;
        }
        if node
            .parent()
            .is_some_and(|parent| parent.kind() == "paragraph")
        {
            visit(&Inline {
                source,
                node,
                body: &body,
                root,
            })?;
        }
    }
    Some(())
}

/// A document's canonical form being collected paragraph by paragraph: the bytes so far, and how
/// far into the source they reach.
struct Canonical<'s> {
    source: &'s str,
    output: Vec<u8>,
    copied: usize,
}

impl<'s> Canonical<'s> {
    fn of(source: &'s str) -> Self {
        Self {
            source,
            output: Vec::with_capacity(source.len()),
            copied: 0,
        }
    }

    /// Adds the source before `paragraph` as it is, and the paragraph with the soft breaks
    /// `breaks` takes represented as spaces.
    fn push(&mut self, paragraph: &Inline<'_>, breaks: Breaks) -> Option<()> {
        let before = self.source.get(self.copied..paragraph.node.start_byte())?;
        push_field(&mut self.output, b's', before.as_bytes());
        let canonical = canonical_paragraph(paragraph.body, paragraph.root, breaks)?;
        push_field(&mut self.output, b'p', &canonical);
        self.copied = paragraph.node.end_byte();
        Some(())
    }

    /// Adds the source after the last paragraph as it is.
    fn finish(mut self) -> Option<Vec<u8>> {
        push_field(
            &mut self.output,
            b's',
            self.source.get(self.copied..)?.as_bytes(),
        );
        Some(self.output)
    }
}

impl Inline<'_> {
    /// The words of this paragraph as bytes of the source, where it stands alone, outside a list
    /// or a quote, and holds no hard line break, which keeps its line.
    /// Its words are its prose's words and punctuation and each inline construct whole, as the
    /// canonical form keeps it, and the gap before a word is soft where it is a space or a soft
    /// break the per-chunk proof takes for one.
    fn alone_words(&self) -> Option<Vec<Word>> {
        let paragraph = self.node.parent()?;
        // A paragraph outside a list or a quote has no continuations, so its text is the source's.
        let alone = paragraph
            .parent()
            .is_some_and(|parent| matches!(parent.kind(), "section" | "document"))
            && self.source.get(self.node.byte_range()) == Some(self.body);
        let at = self.node.start_byte();
        let words = alone.then(|| words(self.body, self.root)).flatten()?;
        Some(
            words
                .into_iter()
                .map(|word| Word {
                    bytes: at + word.bytes.start..at + word.bytes.end,
                    soft: word.soft,
                })
                .collect(),
        )
    }
}

/// The words of the paragraph whose text is `text` and inline tree `root`, as
/// [`Inline::alone_words`] gives them, as bytes of `text`, or `None` where it holds a hard line
/// break.
fn words(text: &str, root: Node<'_>) -> Option<Vec<Word>> {
    let mut words: Vec<Range<usize>> = Vec::new();
    let prose = |words: &mut Vec<Range<usize>>, range: Range<usize>| {
        let start = range.start;
        let tokens = generic_tokens(text.get(range).unwrap_or_default());
        words.extend(
            tokens
                .into_iter()
                .map(|token| start + token.start..start + token.end),
        );
    };
    let mut copied = 0;
    let mut cursor = root.walk();
    for markup in root.named_children(&mut cursor) {
        if markup.kind() == "hard_line_break" {
            return None;
        }
        prose(&mut words, copied..markup.start_byte());
        if !markup.byte_range().is_empty() {
            words.push(markup.byte_range());
        }
        copied = markup.end_byte();
    }
    prose(&mut words, copied..text.len());
    // A space, or a line break alone that the proof's rule takes for one.
    let soft = |before: &Range<usize>, after: &Range<usize>| {
        let gap = before.end..after.start;
        match text.get(gap.clone()) {
            Some(" ") => true,
            Some("\n" | "\r\n") => is_soft(text, gap, Breaks::BeforeWords),
            _ => false,
        }
    };
    Some(
        words
            .iter()
            .enumerate()
            .map(|(at, word)| Word {
                bytes: word.clone(),
                soft: at
                    .checked_sub(1)
                    .and_then(|before| words.get(before))
                    .is_some_and(|before| soft(before, word)),
            })
            .collect(),
    )
}

/// Where a list that an insertion appends items to starts, and the rows of the headings it
/// stands under, outermost first.
pub(crate) struct AppendedItems {
    pub list: tree_sitter::Point,
    pub headings: Vec<usize>,
}

/// The unordered list the bytes `inserted` of `source` append whole items to, each holding
/// nothing but its marker and paragraphs, whose links name their targets inline; the list
/// starts before them.
///
/// No nested list, code, HTML, image or reference comes along, whose meaning lies elsewhere. A
/// document with a Setext heading proves nothing, since such a heading stands beside the
/// section it names rather than enclosing it.
pub(crate) fn appended_items(source: &str, inserted: Range<usize>) -> Option<AppendedItems> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_md::LANGUAGE.into()).ok()?;
    let tree = parser.parse(source, None)?;
    let root = tree.root_node();
    if root.has_error() || nodes(root).any(|node| node.kind() == "setext_heading") {
        return None;
    }
    let mut item = root.named_descendant_for_byte_range(inserted.start, inserted.start)?;
    while item.kind() != "list_item" || item.start_byte() != inserted.start {
        item = item.parent()?;
    }
    let list = item.parent().filter(|list| list.kind() == "list")?;
    if list.start_byte() >= inserted.start {
        return None;
    }
    let mut inline = Parser::new();
    inline
        .set_language(&tree_sitter_md::INLINE_LANGUAGE.into())
        .ok()?;
    let mut at = Some(item);
    while let Some(node) = at.filter(|node| node.start_byte() < inserted.end) {
        if node.kind() != "list_item"
            || node.end_byte() > inserted.end
            || !plain_item(source, node, &mut inline)
        {
            return None;
        }
        if node.end_byte() == inserted.end {
            let mut headings: Vec<usize> = std::iter::successors(list.parent(), Node::parent)
                .filter(|node| node.kind() == "section")
                .filter_map(|section| section.named_child(0))
                .filter(|heading| heading.kind() == "atx_heading")
                .map(|heading| heading.start_position().row)
                .collect();
            headings.reverse();
            return Some(AppendedItems {
                list: list.start_position(),
                headings,
            });
        }
        at = node.next_named_sibling();
    }
    None
}

/// Whether a list item is a plain bullet: an unordered marker and paragraphs of prose and
/// inline links.
fn plain_item(source: &str, item: Node<'_>, inline: &mut Parser) -> bool {
    let mut cursor = item.walk();
    let children: Vec<_> = item.named_children(&mut cursor).collect();
    children.into_iter().all(|child| match child.kind() {
        "list_marker_minus" | "list_marker_plus" | "list_marker_star" | "block_continuation" => {
            true
        }
        "paragraph" => source
            .get(child.byte_range())
            .and_then(|paragraph| inline.parse(paragraph, None))
            .is_some_and(|tree| {
                let root = tree.root_node();
                !root.has_error()
                    && !nodes(root).any(|node| {
                        matches!(
                            node.kind(),
                            "image"
                                | "html_tag"
                                | "full_reference_link"
                                | "collapsed_reference_link"
                                | "shortcut_link"
                        )
                    })
            }),
        _ => false,
    })
}

fn nodes(root: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let mut pending = vec![root];
    std::iter::from_fn(move || {
        let node = pending.pop()?;
        let mut cursor = node.walk();
        let children: Vec<_> = node.named_children(&mut cursor).collect();
        pending.extend(children.into_iter().rev());
        Some(node)
    })
}

/// Removes the list indentation and quote markers the block grammar assigned to continuations.
fn without_continuations(source: &str, node: Node<'_>) -> Option<String> {
    let mut body = String::new();
    let mut copied = node.start_byte();
    let mut cursor = node.walk();
    for continuation in node
        .named_children(&mut cursor)
        .filter(|child| child.kind() == "block_continuation")
    {
        body.push_str(source.get(copied..continuation.start_byte())?);
        copied = continuation.end_byte();
    }
    body.push_str(source.get(copied..node.end_byte())?);
    Some(body)
}

/// Keeps each inline construct whole, with soft breaks normalized in the prose around it.
fn canonical_paragraph(source: &str, root: Node<'_>, breaks: Breaks) -> Option<Vec<u8>> {
    let mut output = Vec::with_capacity(source.len());
    let mut copied = 0;
    let mut cursor = root.walk();
    for markup in root.named_children(&mut cursor) {
        let prose = soft_breaks(source, copied..markup.start_byte(), breaks)?;
        push_field(&mut output, b't', &prose);
        push_field(&mut output, b'k', markup.kind().as_bytes());
        push_field(
            &mut output,
            b'm',
            source.get(markup.byte_range())?.as_bytes(),
        );
        copied = markup.end_byte();
    }
    push_field(
        &mut output,
        b't',
        &soft_breaks(source, copied..source.len(), breaks)?,
    );
    Some(output)
}

/// Normalizes a single break followed by a word, or by an opening parenthesis where `breaks`
/// says so, retaining indentation and hard break markers.
fn soft_breaks(source: &str, range: Range<usize>, breaks: Breaks) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    let mut copied = range.start;
    for (offset, _) in source.get(range.clone())?.match_indices('\n') {
        let newline = range.start + offset;
        let before = source.get(..newline)?;
        let before = before.strip_suffix('\r').unwrap_or(before);
        if before.len() >= copied && is_soft(source, before.len()..newline + 1, breaks) {
            output.extend_from_slice(source.get(copied..before.len())?.as_bytes());
            output.push(b' ');
            copied = newline + 1;
        }
    }
    output.extend_from_slice(source.get(copied..range.end)?.as_bytes());
    Some(output)
}

/// Whether the line break `gap` of the paragraph `text` is a soft break that `breaks` takes for a
/// space: it follows a word, not whitespace, a backslash or a line that marks a block, and a
/// word follows it, or an opening parenthesis where `breaks` says so.
fn is_soft(text: &str, gap: Range<usize>, breaks: Breaks) -> bool {
    let (Some(before), Some(after)) = (text.get(..gap.start), text.get(gap.end..)) else {
        return false;
    };
    let follows_word = before
        .chars()
        .next_back()
        .is_some_and(|character| !character.is_whitespace() && character != '\\');
    let opens = after.chars().next().is_some_and(|character| {
        character.is_alphabetic() || (breaks == Breaks::AlsoBeforeParentheses && character == '(')
    });
    follows_word && opens && !before.lines().next_back().is_some_and(marks_block)
}

/// Whether a line, which the grammar reads as prose of a paragraph, marks a block to a renderer
/// that extends Markdown, so that text joined to it unmakes the block or becomes part of its
/// title.
fn marks_block(line: &str) -> bool {
    let line = line.trim();
    // GitHub's alerts and Obsidian's callouts, `[!WARNING]`, but not the link `[!WARNING](…)`.
    let alert = line
        .strip_prefix("[!")
        .and_then(|marker| marker.split_once(']'))
        .is_some_and(|(kind, rest)| {
            kind.chars().all(char::is_alphabetic) && !rest.starts_with(['(', '['])
        });
    // A footnote's definition, `[^1]:`.
    let footnote = line.starts_with("[^") && line.ends_with("]:");
    // A container of Docusaurus or Pandoc, `:::danger`, or an admonition of MkDocs, `!!! note`.
    let container = line.starts_with(":::") || line.starts_with("!!!");
    // A tag of Liquid, Hugo or Kramdown: `{% note %}`, `{{< note >}}` or `{: .note }`.
    let tag = ["{%", "{{", "{:"].iter().any(|open| line.starts_with(open)) && line.ends_with('}');
    alert || footnote || container || tag
}
