//! What a move's note says of a move that only re-indented its code: how far, by the same amount
//! on every line.
//!
//! Such a move shows each line once, in its new indentation, and its note says how far it moved
//! in: the reviewer sees the code where it now is and is told what changed on every line.
//! The engine makes such a move plain where a syntax tree proves that formatting is all it
//! changed; where it cannot, as in Python, the note still names the re-indent.

use review_core::split_line_ending;

/// How many columns deeper the move of `source` to `target` indented every line of its code,
/// fewer when negative, a tab as four: `None` unless the two have as many lines, each the same
/// but for its indentation and with the same line ending, and every line that is not blank
/// moved by the same amount, not zero.
///
/// The two are compared line by line, as the move is a run of lines on each side.
pub(super) fn reindent(source: &str, target: &str) -> Option<isize> {
    if source.split_inclusive('\n').count() != target.split_inclusive('\n').count() {
        return None;
    }
    let mut shift = None;
    for (old, new) in source
        .split_inclusive('\n')
        .zip(target.split_inclusive('\n'))
    {
        let (old, new) = (split_line_ending(old), split_line_ending(new));
        if old.ending != new.ending || old.content.trim_start() != new.content.trim_start() {
            return None;
        }
        if old.content.trim().is_empty() {
            continue;
        }
        let by = width(indent(new.content)) - width(indent(old.content));
        if *shift.get_or_insert(by) != by {
            return None;
        }
    }
    shift.filter(|&by| by != 0)
}

/// The leading whitespace of `text`.
fn indent(text: &str) -> &str {
    text.get(..text.len() - text.trim_start().len())
        .unwrap_or_default()
}

/// How wide leading whitespace is, a tab as one level of four.
fn width(indent: &str) -> isize {
    indent
        .chars()
        .map(|space| if space == '\t' { 4 } else { 1 })
        .sum()
}

#[cfg(test)]
mod tests {
    use indoc::indoc;

    use super::*;

    /// A block re-indented as a whole is named re-indented by how far, blank lines aside.
    #[test]
    fn a_block_shifted_as_one_is_reindented() {
        let source = indoc! {"
            fn a() {

                b();
            }
        "};
        let target = source
            .lines()
            .map(|line| format!("    {line}\n"))
            .collect::<Vec<_>>()
            .concat();
        assert_eq!(reindent(source, &target), Some(4));
        assert_eq!(reindent(&target, source), Some(-4));
        assert_eq!(reindent("\tx\n", "x\n"), Some(-4));
    }

    /// An uneven re-indent, an edit, a changed line ending or a line more is no re-indent.
    #[test]
    fn anything_else_is_no_reindent() {
        let source = indoc! {"
            if a:
                b()
            c()
        "};
        let uneven = indoc! {"
            if a:
                b()
                c()
        "};
        assert_eq!(reindent(source, uneven), None);
        let two = indoc! {"
            a
            b
        "};
        let edited = indoc! {"
              a
              c
        "};
        assert_eq!(reindent(two, edited), None);
        let crlf = ["  a\r\n", "  b\n"].concat();
        assert_eq!(reindent(two, &crlf), None);
        assert_eq!(reindent("a\n", &edited.replace('c', "b")), None);
        assert_eq!(reindent("a\n", "a\n"), None);
    }
}
