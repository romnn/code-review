//! Fitting one row of ranked pieces to its room, once, so a front end draws what comes back.
//!
//! Where a row runs short, its pieces make way by one list of ranks: the piece of the last
//! rank first, and of pieces of one rank the last to show. A piece makes way as its [`Cut`]
//! says: cut where enough of it stays and dropped otherwise, or dropped whole.
//!
//! Text is measured as the front end draws it, by the width function it passes: in cells in a
//! terminal, and as shaped in a window, where a fallback font draws a wide character narrower
//! or wider than two cells.

use super::Piece;
use super::display::{display_width, ellipsize_end, ellipsize_start};
use crate::scroll::{float, whole};

/// How a piece makes way when its row runs short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cut {
    /// Cut at its end, as a message is.
    End,
    /// Cut at its start, as an innermost scope keeps its end.
    Start,
    /// Dropped whole, as a notice whose key and number must show whole or not at all.
    Drop,
}

/// A piece of a row, its rank and its width: of two pieces, the one of the greater rank makes
/// way first.
#[derive(Debug, Clone)]
pub(crate) struct Part<R> {
    pub(crate) piece: Piece,
    pub(crate) rank: R,
    /// The width its text takes as the front end draws it, which [`fit`] keeps as it cuts it.
    pub(crate) width: f32,
}

impl<R> Part<R> {
    /// `piece` of `rank`, measured by `width`.
    pub(crate) fn new(piece: Piece, rank: R, width: &dyn Fn(&str) -> f32) -> Self {
        Self {
            width: width(&piece.text),
            piece,
            rank,
        }
    }
}

/// Fits `parts` to their row, where `overflow` says how far they run past its end, from their
/// widths: while they do, the part of the greatest rank, and of one rank the last, makes way as
/// `cut` says for its rank, and a part cut is measured again by `width`.
///
/// A cut keeps the share of the part's cells that its width less the overflow is of its width,
/// two cells at least, or the part is dropped; every pass shortens a part by a cell at least,
/// so the loop ends however the front end's widths round.
pub(crate) fn fit<R: Ord + Copy>(
    parts: &mut Vec<Part<R>>,
    width: &dyn Fn(&str) -> f32,
    cut: impl Fn(R) -> Cut,
    overflow: impl Fn(&[Part<R>]) -> f32,
) {
    loop {
        let over = overflow(parts);
        if over <= 0.0 {
            break;
        }
        let Some((last, part)) = parts
            .iter_mut()
            .enumerate()
            .max_by_key(|(index, part)| (part.rank, *index))
        else {
            break;
        };
        let cells = display_width(&part.piece.text);
        let kept = if part.width > 0.0 {
            whole(float(cells) * (part.width - over) / part.width)
        } else {
            0
        }
        .min(cells.saturating_sub(1));
        let text = match cut(part.rank) {
            Cut::Start if kept >= 2 => ellipsize_start(&part.piece.text, kept),
            Cut::End if kept >= 2 => ellipsize_end(&part.piece.text, kept),
            Cut::Start | Cut::End | Cut::Drop => {
                parts.remove(last);
                continue;
            }
        };
        part.width = width(&text);
        part.piece.text = text;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::Hsla;
    use crate::paint::display::cells;

    /// A measure where a wide character takes a cell and a half, as a fallback font may draw
    /// it, and any other a cell.
    fn narrow_wide(text: &str) -> f32 {
        text.chars()
            .map(|glyph| match display_width(&glyph.to_string()) {
                2 => 1.5,
                _ => 1.0,
            })
            .sum()
    }

    /// Measured as drawn, wide characters narrower than two cells leave a cut part more of
    /// its text than cells would, and the row it is cut for still fits.
    #[test]
    fn a_cut_is_measured_as_drawn() {
        let parts = |text: &str| {
            vec![Part::new(
                Piece::new(text, Hsla::default()),
                0,
                &narrow_wide,
            )]
        };
        let fitted = |width: &dyn Fn(&str) -> f32, budget: f32| {
            let mut parts = parts(&"漢字".repeat(10));
            fit(
                &mut parts,
                width,
                |_| Cut::End,
                |parts| parts.iter().map(|part| part.width).sum::<f32>() - budget,
            );
            parts.swap_remove(0)
        };
        let drawn = fitted(&narrow_wide, 16.0);
        assert_eq!(drawn.width, narrow_wide(&drawn.piece.text));
        assert!(drawn.width <= 16.0, "{}", drawn.width);
        assert_eq!(drawn.piece.text, "漢字漢字漢字漢字漢字…");
        let in_cells = fitted(&cells, 16.0);
        assert_eq!(in_cells.piece.text, "漢字漢字漢字漢…");
    }
}
