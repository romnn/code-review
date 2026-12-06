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

/// The stretches a data view's row renders for a TOML or YAML value that is `before` in `old`
/// and `after` in `new`, either missing for an addition or a removal.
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
    old: &str,
    before: Option<&Location>,
    new: &str,
    after: Option<&Location>,
) -> Rendered {
    let stretches = |source: &str, location: Option<&Location>, whole_line: bool| {
        location.map_or_else(Vec::new, |location| {
            location
                .fragments
                .iter()
                .map(|fragment| stretch(source, fragment, whole_line))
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
        old: stretches(old, before, false),
        new: stretches(new, after, false),
    };
    if before.is_some() && after.is_some() && alike(&plain) {
        return Rendered {
            old: stretches(old, before, true),
            new: stretches(new, after, true),
        };
    }
    plain
}

/// The stretch of `source` a row renders for `fragment`: from the start of its line when
/// `whole_line` or when only indentation comes before it there, through its end.
fn stretch(source: &str, fragment: &Range<usize>, whole_line: bool) -> Range<usize> {
    let start = fragment.start.min(source.len());
    let line = source
        .get(..start)
        .and_then(|before| before.rfind('\n'))
        .map_or(0, |newline| newline + 1);
    let indented = source
        .get(line..start)
        .is_some_and(|indent| indent.trim_start_matches([' ', '\t']).is_empty());
    if whole_line || indented {
        line..fragment.end
    } else {
        fragment.clone()
    }
}
