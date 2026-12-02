//! The terminal's colors: 24-bit where the terminal says it shows them, else the nearest of
//! xterm's 256.
//!
//! Every color reaching the terminal is opaque: translucent ones are composited over what is
//! under them first (see [`review_ui::paint::composite`]), as a window blends them.

use ratatui::style::Color;
use review_ui::color::{Hsla, Rgba, xterm, xterm_rgb};
use review_ui::paint::{composite, readable};

/// How the terminal shows colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Colors {
    /// 24-bit color.
    TrueColor,
    /// The 256 colors of xterm's palette; the review uses its color cube and gray ramp, never
    /// the first sixteen, which each terminal's own theme redefines.
    Indexed,
}

impl Colors {
    /// The colors a terminal shows, from its `COLORTERM`: 24-bit when that says `truecolor` or
    /// `24bit`.
    #[must_use]
    pub fn from_colorterm(colorterm: Option<&str>) -> Self {
        match colorterm.map(str::to_ascii_lowercase).as_deref() {
            Some("truecolor" | "24bit") => Self::TrueColor,
            _ => Self::Indexed,
        }
    }

    /// The terminal's color for the opaque `color`.
    #[must_use]
    pub fn of(self, color: Rgba) -> Color {
        let [red, green, blue] = color.to_bytes();
        match self {
            Self::TrueColor => Color::Rgb(red, green, blue),
            Self::Indexed => Color::Indexed(xterm(color)),
        }
    }

    /// The color the terminal shows for the opaque `color`.
    #[must_use]
    pub fn shown(self, color: Rgba) -> Rgba {
        match self {
            Self::TrueColor => color,
            Self::Indexed => xterm_rgb(xterm(color)),
        }
    }

    /// The terminal's colors of text in the opaque `fg` on the opaque `bg`, with the text made
    /// to read on the background as the terminal shows them both, against the editor's
    /// background `editor` ([`readable`]): as it is where it already does.
    #[must_use]
    pub fn text(self, fg: Rgba, bg: Rgba, editor: Rgba) -> (Color, Color) {
        let shown = |color: Hsla| -> Hsla { self.shown(color.to_rgb()).into() };
        let fg = readable(fg.into(), bg.into(), editor.into(), shown);
        (self.of(fg.to_rgb()), self.of(bg))
    }
}

/// `color` laid over the opaque `below`, opaque.
#[must_use]
pub fn over(below: Rgba, color: Hsla) -> Rgba {
    composite(below, color)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only `truecolor` and `24bit` mean 24-bit color; anything else gets the 256 colors.
    #[test]
    fn colorterm_decides() {
        assert_eq!(Colors::from_colorterm(Some("truecolor")), Colors::TrueColor);
        assert_eq!(Colors::from_colorterm(Some("24bit")), Colors::TrueColor);
        assert_eq!(Colors::from_colorterm(Some("TrueColor")), Colors::TrueColor);
        assert_eq!(Colors::from_colorterm(Some("yes")), Colors::Indexed);
        assert_eq!(Colors::from_colorterm(None), Colors::Indexed);
    }
}
