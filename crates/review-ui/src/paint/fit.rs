//! Fitting one row of ranked pieces to its room, once, so a front end draws what comes back.
//!
//! Where a row runs short, its pieces make way by one list of ranks: the piece of the last
//! rank first, and of pieces of one rank the last to show. A piece makes way as its [`Cut`]
//! says: cut where enough of it stays and dropped otherwise, dropped whole, or never.

use super::display::{display_width, ellipsize_end, ellipsize_start};
use super::{Piece, Room};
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
    /// Kept whole: the row is left too wide rather than cut it, as the hunk's place is.
    Keep,
}

/// A piece of a row and its rank: of two pieces, the one of the greater rank makes way first.
#[derive(Debug, Clone)]
pub(crate) struct Part<R> {
    pub(crate) piece: Piece,
    pub(crate) rank: R,
}

/// Fits `parts` to their row, where `overflow` says how far they run past its end in `room`'s
/// unit: while they do, the part of the greatest rank, and of one rank the last, makes way as
/// `cut` says for its rank.
///
/// A cut keeps two cells at least, or the part is dropped; every pass shortens a part by a cell
/// at least, so the loop ends whatever the rounding of a fractional cell width.
pub(crate) fn fit<R: Ord + Copy>(
    parts: &mut Vec<Part<R>>,
    room: Room,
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
        let text = &part.piece.text;
        let cells = whole((text_width(text, room) - over) / room.cell)
            .min(display_width(text).saturating_sub(1));
        match cut(part.rank) {
            Cut::Keep => break,
            Cut::Start if cells >= 2 => part.piece.text = ellipsize_start(text, cells),
            Cut::End if cells >= 2 => part.piece.text = ellipsize_end(text, cells),
            Cut::Start | Cut::End | Cut::Drop => {
                parts.remove(last);
            }
        }
    }
}

/// The width `text` takes in `room`'s unit.
pub(crate) fn text_width(text: &str, room: Room) -> f32 {
    float(display_width(text)) * room.cell
}
