//! The terminal's colors: 24-bit where the terminal says it shows them, else the nearest of
//! xterm's 256.
//!
//! Every color reaching the terminal is opaque: translucent ones are composited over what is
//! under them first (see [`review_ui::paint::composite`]), as a window blends them.

use std::sync::LazyLock;

use ratatui::style::Color;
use review_ui::color::{Hsla, Oklab, Rgba, rgb};
use review_ui::paint::composite;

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
            Self::Indexed => Color::Indexed(nearest_indexed([red, green, blue])),
        }
    }
}

/// `color` laid over the opaque `below`, opaque.
#[must_use]
pub fn over(below: Rgba, color: Hsla) -> Rgba {
    composite(below, color)
}

/// The channel levels of xterm's 6×6×6 color cube.
const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];

/// xterm's colors from 16 to 255, the color cube's and the gray ramp's, in order, as Oklab.
static XTERM: LazyLock<Vec<Oklab>> = LazyLock::new(|| {
    let cube = CUBE.iter().flat_map(|&red| {
        CUBE.iter()
            .flat_map(move |&green| CUBE.iter().map(move |&blue| [red, green, blue]))
    });
    // The gray ramp runs from 8 to 238 in steps of 10.
    let ramp = (0..24_u8).map(|step| [8 + step * 10; 3]);
    cube.chain(ramp)
        .map(|[red, green, blue]| {
            Oklab::from(rgb((u32::from(red) << 16)
                | (u32::from(green) << 8)
                | u32::from(blue)))
        })
        .collect()
});

/// The xterm color, from 16 to 255, that looks nearest to `rgb`: the color cube's or the gray
/// ramp's nearest in Oklab, where equal distances look about equally different, so a dark tint
/// keeps apart from the gray beside it as far as the palette allows.
fn nearest_indexed(rgb: [u8; 3]) -> u8 {
    let [red, green, blue] = rgb;
    let wanted = Oklab::from(self::rgb(
        (u32::from(red) << 16) | (u32::from(green) << 8) | u32::from(blue),
    ));
    let distance = |color: &Oklab| {
        (color.l - wanted.l).powi(2) + (color.a - wanted.a).powi(2) + (color.b - wanted.b).powi(2)
    };
    let nearest = XTERM
        .iter()
        .enumerate()
        .min_by(|(_, one), (_, other)| distance(one).total_cmp(&distance(other)))
        .map_or(0, |(index, _)| index);
    #[expect(
        clippy::cast_possible_truncation,
        reason = "an index into xterm's 240 colors, so 16 more fits a byte"
    )]
    let index = 16 + nearest as u8;
    index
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

    /// Colors on the cube map to their cube entry, grays to the ramp, and nothing maps into
    /// the first sixteen.
    #[test]
    fn indexed_colors_are_the_nearest() {
        assert_eq!(nearest_indexed([0, 0, 0]), 16);
        assert_eq!(nearest_indexed([255, 255, 255]), 231);
        assert_eq!(nearest_indexed([255, 0, 0]), 196);
        assert_eq!(nearest_indexed([95, 135, 175]), 16 + 36 + 2 * 6 + 3);
        assert_eq!(nearest_indexed([128, 128, 128]), 244);
        assert_eq!(nearest_indexed([0x16, 0x16, 0x16]), 233);
        for value in 0..=255 {
            assert!(nearest_indexed([value, value / 2, 255 - value]) >= 16);
        }
    }

    /// In a terminal of 256 colors, as it shows them, every built-in theme in every diff style
    /// keeps the editor, removed lines and added lines three colors, moved lines, lines
    /// changed in place, the selection and the flash apart from the editor, and the text
    /// reading on every one of them: at 2.5:1, as the nearest of xterm's colors can cost the
    /// text and what it stands on a little of the 3:1 they have in 24-bit color.
    #[test]
    fn indexed_lines_stay_apart_and_readable() {
        use review_ui::look;
        use review_ui::paint::Palette;
        use review_ui::theme::{self, LEGIBLE, contrast};
        let shown = |color: Hsla| {
            let index = nearest_indexed(color.to_rgb().to_bytes());
            (index, Hsla::from(XTERM[usize::from(index - 16)].to_rgb()))
        };
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for style in look::styles(&std::collections::BTreeMap::new()) {
                let palette = Palette::indexed(theme, None, None, style.background);
                let editor = shown(palette.background);
                let mut fills = vec![("selection", palette.selection), ("flash", palette.copied)];
                if style.background != review_ui::config::Background::None {
                    fills.extend([
                        ("removed line", palette.removed_line),
                        ("added line", palette.added_line),
                        ("moved line", palette.moved_line),
                        ("edited line", palette.edited_line),
                    ]);
                }
                for (what, fill) in &fills {
                    let fill = shown(*fill);
                    if fill.0 == editor.0 {
                        failures.push(format!(
                            "{} {}: {what} is the editor's",
                            theme.name, style.name
                        ));
                    }
                    let ratio = contrast(shown(palette.readable(palette.text, fill.1)).1, fill.1);
                    if ratio < LEGIBLE - 0.5 {
                        failures.push(format!(
                            "{} {}: text on {what} {ratio:.2}",
                            theme.name, style.name
                        ));
                    }
                }
                if style.background != review_ui::config::Background::None
                    && shown(palette.removed_line).0 == shown(palette.added_line).0
                {
                    failures.push(format!(
                        "{} {}: removed and added lines alike",
                        theme.name, style.name
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }
}
