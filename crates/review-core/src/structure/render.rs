//! What a data view's row renders of a TOML or YAML value, which approving from the view
//! counts as shown.
//!
//! The rows and the approval read the same stretches from here, so a byte counts as shown only
//! where a row puts it on the screen.

use std::ops::Range;

use super::Location;

/// The stretches of each version's source that a data view's row renders for one value, one
/// for each of its fragments, in order; none for the version that lacks the value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rendered {
    /// The old version's stretches.
    pub old: Vec<Range<usize>>,
    /// The new version's stretches.
    pub new: Vec<Range<usize>>,
}

/// Where each line of a text starts, to find the line of a byte in one search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineStarts(Vec<usize>);

impl LineStarts {
    /// The line starts of `text`.
    #[must_use]
    pub fn of(text: &str) -> Self {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(at, _)| at + 1));
        Self(starts)
    }

    /// The zero-based line that holds byte `byte`.
    #[must_use]
    pub fn line(&self, byte: usize) -> usize {
        self.0
            .partition_point(|&start| start <= byte)
            .saturating_sub(1)
    }

    /// Where the zero-based line `line` starts, if the text has it.
    #[must_use]
    pub fn start(&self, line: usize) -> Option<usize> {
        self.0.get(line).copied()
    }

    /// Where the line that holds byte `byte` starts.
    #[must_use]
    pub fn start_of(&self, byte: usize) -> usize {
        self.start(self.line(byte)).unwrap_or(0)
    }

    /// The zero-based lines that hold a byte of `bytes`, the line of its start when it is
    /// empty.
    #[must_use]
    pub fn spanned(&self, bytes: &Range<usize>) -> Range<usize> {
        let first = self.line(bytes.start);
        let last = self.line(bytes.end.saturating_sub(1).max(bytes.start));
        first..last + 1
    }
}

/// The stretches a data view's row renders for a TOML or YAML value that is `before` in `old`
/// and `after` in `new`, either missing for an addition or a removal, each version with its
/// [`LineStarts`].
///
/// Each fragment renders from the start of its line when only indentation comes before it
/// there, and else from its own start, through its end, never dedented: the lines of a TOML
/// multi-line string or a YAML block scalar are its content, and YAML's indentation is its
/// structure.
/// A changed value whose stretches read alike in both versions renders each from the start of
/// its first line instead, so what changed it before it there shows, such as the indentation
/// that sets apart the lines of a block scalar under `- run: |2-`.
#[must_use]
pub fn rendered(
    (old, old_lines): (&str, &LineStarts),
    before: Option<&Location>,
    (new, new_lines): (&str, &LineStarts),
    after: Option<&Location>,
) -> Rendered {
    let stretches =
        |(source, lines): (&str, &LineStarts), location: Option<&Location>, whole_line: bool| {
            location.map_or_else(Vec::new, |location| {
                location
                    .fragments
                    .iter()
                    .map(|fragment| stretch(source, lines, fragment, whole_line))
                    .collect()
            })
        };
    let alike = |rendered: &Rendered| {
        rendered.old.len() == rendered.new.len()
            && rendered
                .old
                .iter()
                .zip(&rendered.new)
                .all(|(before, after)| old.get(before.clone()) == new.get(after.clone()))
    };
    let plain = Rendered {
        old: stretches((old, old_lines), before, false),
        new: stretches((new, new_lines), after, false),
    };
    if before.is_some() && after.is_some() && alike(&plain) {
        return Rendered {
            old: stretches((old, old_lines), before, true),
            new: stretches((new, new_lines), after, true),
        };
    }
    plain
}

/// The stretch of `source`, whose lines start at `lines`, a row renders for `fragment`: from
/// the start of its line when `whole_line` or when only indentation comes before it there,
/// through its end.
///
/// It reads back from `fragment` only to the first byte that is no indentation, so the
/// fragments of a long line cost no more than the line.
fn stretch(
    source: &str,
    lines: &LineStarts,
    fragment: &Range<usize>,
    whole_line: bool,
) -> Range<usize> {
    let start = fragment.start.min(source.len());
    let line = lines.start_of(start);
    let indented = source
        .as_bytes()
        .get(line..start)
        .is_some_and(|indent| indent.iter().rev().all(|byte| matches!(byte, b' ' | b'\t')));
    if whole_line || indented {
        line..fragment.end
    } else {
        fragment.clone()
    }
}
