//! The tool's own rows in the diff: hunk headers, the rules of unchanged lines left out and of
//! folded hunks, notes, moves and one-line descriptions.
//!
//! They sit on the band without a gutter, in muted colors, so they never read as code.

use review_core::UnitId;

use super::{Palette, Piece, Weight};
use crate::color::Hsla;
use crate::model::Model;
use crate::rows::{Badge, Note, Row, RowKind};
use crate::state;

/// One of the tool's own rows, as it draws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Annotation {
    /// Air between hunks: nothing.
    Spacer,
    /// Lines left out: a hairline rule interrupted by what it hides, such as
    /// `15 unchanged lines` for unchanged lines, which show more when it is pressed, or
    /// `2 lines reformatted only · auto-approved` for a folded hunk, which it opens when pressed.
    Gap {
        /// What it hides.
        label: Piece,
        /// The rule's color.
        rule: Hsla,
        /// The code cells the rule starts after where code starts: none for unchanged lines,
        /// and for a folded hunk the indentation of the first line it hides, which the front
        /// end reduces as far as it must to keep the label in the row and moves with the code
        /// as it pans.
        indent: usize,
    },
    /// A hunk's header.
    Header(HunkHeader),
    /// A note: italic yellow text with a yellow bar along its left, on the band, so it never
    /// reads as code.
    Note {
        /// The note.
        text: Piece,
        /// Who wrote it or what it is about, after it.
        tag: Option<Piece>,
        /// The bar's color.
        accent: Hsla,
        /// The block's background.
        background: Hsla,
    },
    /// A file's path in a folder's diff: a heading flush with the diff's own header above, from
    /// the row's left edge rather than where code starts, which never moves with the code.
    File {
        /// The path, in bold.
        path: Piece,
        /// The row's background.
        background: Hsla,
    },
    /// A move, a collapsed unit or a description: one quiet line on the band.
    Line {
        /// The line.
        text: Piece,
        /// What Enter does on it, after it.
        hint: Option<Piece>,
        /// The line's background.
        background: Hsla,
    },
}

/// The cells of space before a hunk header's location and tag, which set them apart as
/// asides.
pub const TAG_GAP_CELLS: u16 = 4;

/// A hunk's header, above its code: one quiet line with its state glyph, the scopes around it,
/// where it is when no scope names it, and what kind of change it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkHeader {
    /// The line's background: the editor's own, the same whether the hunk is selected or not,
    /// beside the bar along its left edge.
    pub background: Hsla,
    /// The review state's glyph, in the sign column.
    pub glyph: Piece,
    /// The scopes around the hunk, such as `impl Ledger › fn apply`, in bold.
    pub scope: Option<Scope>,
    /// The lines it covers, such as `L27–29`: quiet text on the header's own background,
    /// [`TAG_GAP_CELLS`] apart from the scopes before it, as the tag is.
    pub location: Option<Piece>,
    /// What kind of change it is, such as `(reformatted only)`: an italic aside in the faint
    /// color, last on the line and [`TAG_GAP_CELLS`] apart from what comes before it.
    pub tag: Option<Piece>,
}

/// A hunk's scopes, split so the innermost reads brightest: the outer ones faint and cut first
/// when space runs out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// The outer scopes with the separator after them, such as `impl Ledger › `.
    pub outer: Option<Piece>,
    /// The innermost scope, such as `fn apply`.
    pub inner: Piece,
}

/// How one of the tool's own rows moves with the diff's code, in code cells: as far as the
/// code moved, but no further than the row runs past its room, so a row that fits never moves
/// and where a hunk is and where a move goes stay in view while the code pans.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NotePan {
    /// How far the row's text has moved left.
    pub shift: f64,
    /// Whether some of the row is still cut at its room's right edge, where the clip marker
    /// shows.
    pub cut: bool,
}

impl NotePan {
    /// How a row that runs `overflow` code cells past its room moves once the code has moved
    /// `offset` cells left.
    #[must_use]
    pub fn new(offset: f64, overflow: f64) -> Self {
        let shift = offset.min(overflow);
        Self {
            shift,
            cut: shift < overflow,
        }
    }
}

/// How one of the tool's own rows moves with the diff's code now, when what the front end
/// draws of it, unmoved, reaches `reach` past where code starts in a list `width` wide.
/// Both are in pixels in review-gui and cells in review-tui.
///
/// Both front ends draw every one of the tool's own rows by it. How far the code can pan
/// comes from [`Note::width`], an upper bound of every row's reach, so the pan always reaches
/// the end of every row; the row itself moves and shows its marker only by what it really
/// runs past, so one that fits never moves or shows the marker.
#[must_use]
pub fn note_pan(model: &Model, width: f32, reach: f32) -> NotePan {
    let overflow = model.sizes().reach_overflow(width, reach);
    NotePan::new(model.diff_text().offset(), overflow)
}

/// How many code cells after where code starts a gap's rule starts now, for a rule `indent`
/// code cells deep: moved left as far as the code has moved, `offset` cells, and no further
/// right than `room` code cells, which leave its lead and label room in the row.
///
/// Both front ends place a gap's rule by it, review-gui in pixels a code cell wide and
/// review-tui in cells.
#[must_use]
pub fn gap_indent(indent: usize, offset: f64, room: f32) -> f32 {
    (crate::scroll::float(indent) - crate::scroll::narrow(offset))
        .min(room)
        .max(0.0)
}

/// Diff row `row`, one of the tool's own rows showing `note`.
#[must_use]
pub fn annotation(model: &Model, palette: &Palette, row: &Row, note: &Note) -> Annotation {
    match note.kind {
        RowKind::Spacer => Annotation::Spacer,
        // A gap names the scopes of the hunk after it, where the code's flow breaks anyway; a
        // folded hunk stands only for the lines it hides, at their indentation, in the state
        // its frame shows.
        RowKind::Gap | RowKind::Fold => Annotation::Gap {
            label: Piece::new(
                note.rule_label(row.hunk.and_then(|hunk| model.hunk_badge(hunk))),
                palette.faint,
            ),
            rule: palette.hairline,
            indent: note.indent,
        },
        RowKind::Header => Annotation::Header(hunk_header(model, palette, row, note)),
        RowKind::Note => Annotation::Note {
            text: Piece::new(note.text.clone(), palette.note).italicized(),
            tag: note
                .tag
                .as_ref()
                .map(|tag| Piece::new(tag.clone(), palette.dim)),
            accent: palette.note,
            background: palette.band,
        },
        // A data file's entry leads with its path, what kind of change it is and Enter's text
        // after it, quietly; a move, or a summary of them, in the color of moves, and a split
        // container, whose values are entries of their own, quietly too.
        RowKind::DataPath | RowKind::DataMoved | RowKind::DataGroup | RowKind::DataContainer => {
            let text = match note.kind {
                RowKind::DataMoved | RowKind::DataGroup => {
                    Piece::new(note.text.clone(), palette.moved).weighted(Weight::Bold)
                }
                RowKind::DataContainer => Piece::new(note.text.clone(), palette.dim),
                _ => Piece::new(note.text.clone(), palette.text).weighted(Weight::Bold),
            };
            Annotation::Line {
                text,
                hint: Some(Piece::new(
                    [note.tag.as_deref(), note.hint()]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · "),
                    palette.faint,
                )),
                background: palette.band,
            }
        }
        // A lockfile's package reads quietly, as plain text with Enter's text after it.
        RowKind::Package => Annotation::Line {
            text: Piece::new(note.text.clone(), palette.text),
            hint: note.hint().map(|hint| Piece::new(hint, palette.faint)),
            background: palette.band,
        },
        // A file's path in a folder's diff stands out from the quiet lines within its section.
        RowKind::FileHeader => Annotation::File {
            path: Piece::new(note.text.clone(), palette.text).weighted(Weight::Bold),
            background: palette.band,
        },
        _ => {
            let color = match note.kind {
                RowKind::Moved => palette.moved,
                _ => palette.dim,
            };
            Annotation::Line {
                text: Piece::new(note.text.clone(), color),
                hint: note.hint().map(|hint| Piece::new(hint, palette.faint)),
                background: palette.band,
            }
        }
    }
}

/// The glyph of a hunk's state, and the badge whose color it takes.
#[must_use]
pub fn badges_glyph(badges: &[Badge]) -> (Badge, &'static str) {
    let all = |wanted: fn(Badge) -> bool| !badges.is_empty() && badges.iter().copied().all(wanted);
    if badges.contains(&Badge::Flagged) {
        (Badge::Flagged, "!")
    } else if badges.contains(&Badge::Changed) {
        (Badge::Changed, "↻")
    } else if all(|badge| badge == Badge::Auto) {
        (Badge::Auto, "✓")
    } else if all(state::is_approved) {
        (Badge::Accepted, "✓")
    } else if badges.iter().copied().any(state::is_approved) {
        (Badge::Unreviewed, "◐")
    } else {
        (Badge::Unreviewed, "○")
    }
}

/// Whether `units` are all chunks of text, so their header's text is only where they are.
fn all_chunks(model: &Model, units: &[UnitId]) -> bool {
    model.view().is_some_and(|view| {
        !units.is_empty()
            && units.iter().all(|&unit| {
                view.unit(unit)
                    .ok()
                    .and_then(|record| record.chunk())
                    .is_some()
            })
    })
}

/// The header of the hunk that `row` heads.
fn hunk_header(model: &Model, palette: &Palette, row: &Row, note: &Note) -> HunkHeader {
    let units = row
        .hunk
        .and_then(|hunk| model.rows.hunks.get(hunk))
        .map(|hunk| vec![hunk.unit])
        .unwrap_or_default();
    let state = row.hunk.and_then(|hunk| model.hunk_badge(hunk));
    let (badge, glyph) = badges_glyph(state.as_slice());
    // Every header is plain, as the file view's code is, and the same whether its hunk is
    // selected or not: the glyph says its state, and the bar along its left edge marks it.
    let background = palette.background;
    // What the hunk changes leads: the scopes around it, innermost brightest.
    // Where it is matters only when no scope names it, since the gutter numbers the head lines
    // that show; a file unit's text says what changed, so it stays.
    let lines_only = all_chunks(model, &units);
    let scope = note
        .scope
        .as_deref()
        .map(|scope| scope_title(scope, palette));
    let location = (scope.is_none() || !lines_only).then(|| note.text.clone());
    let location_color = if scope.is_some() && lines_only {
        palette.faint
    } else {
        palette.dim
    };
    let location = location.map(|text| Piece::new(text, location_color));
    let tag = note
        .header_tag(state)
        .map(|tag| Piece::new(format!("({tag})"), palette.faint).italicized());
    HunkHeader {
        background,
        glyph: Piece::new(glyph, palette.badge(badge)),
        scope,
        location,
        tag,
    }
}

/// A hunk header's scopes, such as `impl Ledger › fn apply`, split so the innermost reads
/// brightest.
fn scope_title(scope: &str, palette: &Palette) -> Scope {
    let (outer, inner) = match scope.rsplit_once(" › ") {
        Some((outer, inner)) => (Some(format!("{outer} › ")), inner),
        None => (None, scope),
    };
    Scope {
        outer: outer.map(|outer| Piece::new(outer, palette.faint).weighted(Weight::Bold)),
        inner: Piece::new(inner, palette.text).weighted(Weight::Bold),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A flag or a change since review wins over approval, and a partly approved hunk shows
    /// half a circle.
    #[test]
    fn hunk_glyphs_name_what_needs_the_reviewer() {
        assert_eq!(badges_glyph(&[]), (Badge::Unreviewed, "○"));
        assert_eq!(
            badges_glyph(&[Badge::Accepted, Badge::Flagged]),
            (Badge::Flagged, "!")
        );
        assert_eq!(
            badges_glyph(&[Badge::Seen, Badge::Changed]),
            (Badge::Changed, "↻")
        );
        assert_eq!(
            badges_glyph(&[Badge::Seen, Badge::Accepted]),
            (Badge::Accepted, "✓")
        );
        assert_eq!(
            badges_glyph(&[Badge::Accepted, Badge::Unreviewed]),
            (Badge::Unreviewed, "◐")
        );
        // Approval without a mark keeps its own, quieter color, until a mark joins it.
        assert_eq!(badges_glyph(&[Badge::Auto]), (Badge::Auto, "✓"));
        assert_eq!(
            badges_glyph(&[Badge::Auto, Badge::Accepted]),
            (Badge::Accepted, "✓")
        );
        assert_eq!(
            badges_glyph(&[Badge::Auto, Badge::Unreviewed]),
            (Badge::Unreviewed, "◐")
        );
    }

    /// The innermost scope stands apart from the outer ones, which keep the separator.
    #[test]
    fn scopes_split_at_the_innermost() {
        let (themes, _) = crate::theme::all(None);
        let Some(theme) = themes.first() else {
            panic!("built-in themes");
        };
        let palette = Palette::new(theme, None, None, crate::config::Background::Bold);
        let scope = scope_title("impl Ledger › fn apply", &palette);
        assert_eq!(
            scope.outer.map(|outer| outer.text),
            Some("impl Ledger › ".to_owned())
        );
        assert_eq!(scope.inner.text, "fn apply");
        assert_eq!(scope.inner.color, palette.text);
        let alone = scope_title("fn main", &palette);
        assert_eq!(alone.outer, None);
        assert_eq!(alone.inner.color, palette.text);
    }
}
