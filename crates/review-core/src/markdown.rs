//! A formatting proof for Markdown paragraph reflow in ordinary HTML rendering.
//!
//! The block grammar identifies paragraphs and the inline grammar separates prose from markup.
//! The proof preserves bytes outside paragraphs and inside inline markup.
//! Raw HTML can change how a renderer treats whitespace, so a document containing it proves
//! nothing.

use std::ops::Range;

use tree_sitter::{Node, Parser, Tree};

use crate::syntax::push_field;

/// Returns the source with proven paragraph soft breaks represented as spaces.
pub(crate) fn canonical(source: &str, tree: &Tree) -> Option<Vec<u8>> {
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_md::INLINE_LANGUAGE.into())
        .ok()?;
    let mut output = Vec::with_capacity(source.len());
    let mut copied = 0;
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
            push_field(
                &mut output,
                b's',
                source.get(copied..node.start_byte())?.as_bytes(),
            );
            push_field(&mut output, b'p', &paragraph(&body, root)?);
            copied = node.end_byte();
        }
    }
    push_field(&mut output, b's', source.get(copied..)?.as_bytes());
    Some(output)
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
fn paragraph(source: &str, root: Node<'_>) -> Option<Vec<u8>> {
    let mut output = Vec::with_capacity(source.len());
    let mut copied = 0;
    let mut cursor = root.walk();
    for markup in root.named_children(&mut cursor) {
        let prose = soft_breaks(source, copied..markup.start_byte())?;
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
        &soft_breaks(source, copied..source.len())?,
    );
    Some(output)
}

/// Normalizes a single break followed by a word, retaining indentation and hard break markers.
fn soft_breaks(source: &str, range: Range<usize>) -> Option<Vec<u8>> {
    let mut output = Vec::new();
    let mut copied = range.start;
    for (offset, _) in source.get(range.clone())?.match_indices('\n') {
        let newline = range.start + offset;
        let before = source.get(..newline)?;
        let before = before.strip_suffix('\r').unwrap_or(before);
        let follows_word = before
            .chars()
            .next_back()
            .is_some_and(|character| !character.is_whitespace() && character != '\\');
        let next = source.get(newline + 1..)?.chars().next();
        if before.len() >= copied && follows_word && next.is_some_and(char::is_alphabetic) {
            output.extend_from_slice(source.get(copied..before.len())?.as_bytes());
            output.push(b' ');
            copied = newline + 1;
        }
    }
    output.extend_from_slice(source.get(copied..range.end)?.as_bytes());
    Some(output)
}
