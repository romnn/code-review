//! Colors as themes store them: HSLA, with the sRGB conversions themes mix and measure in, and
//! Oklab, the perceptual space the palette makes colors lighter or darker in.
//!
//! The types and conversions are ported from gpui-pre 0.3.9 (`src/color.rs`) and compute the
//! same bits, so a front end that draws with gpui converts field by field without changing a
//! color; review-gui's tests check the port against gpui.

/// A color in sRGB with alpha, each channel from 0 to 1.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rgba {
    /// Red.
    pub r: f32,
    /// Green.
    pub g: f32,
    /// Blue.
    pub b: f32,
    /// Alpha: 0 is transparent, 1 opaque.
    pub a: f32,
}

/// A color as hue, saturation, lightness and alpha, each from 0 to 1.
///
/// Two colors are equal when every field is bit for bit the same, as `f32::total_cmp` compares
/// them, so equality is reflexive even for NaN.
#[derive(Debug, Clone, Copy, Default)]
pub struct Hsla {
    /// Hue, a fraction of the full turn.
    pub h: f32,
    /// Saturation.
    pub s: f32,
    /// Lightness.
    pub l: f32,
    /// Alpha: 0 is transparent, 1 opaque.
    pub a: f32,
}

impl PartialEq for Hsla {
    fn eq(&self, other: &Self) -> bool {
        self.h
            .total_cmp(&other.h)
            .then(self.s.total_cmp(&other.s))
            .then(self.l.total_cmp(&other.l).then(self.a.total_cmp(&other.a)))
            .is_eq()
    }
}

impl Eq for Hsla {}

impl Hsla {
    /// The color in sRGB.
    #[must_use]
    pub fn to_rgb(self) -> Rgba {
        self.into()
    }

    /// The color with alpha `a`.
    #[must_use]
    pub fn alpha(self, a: f32) -> Self {
        Self { a, ..self }
    }

    /// The color's lightness in Oklab, from 0 for black to 1 for white.
    #[must_use]
    pub fn lightness(self) -> f32 {
        Oklab::from(self).l
    }

    /// The color made lighter or darker to the Oklab lightness `lightness`, its hue kept: a
    /// shade of it, as if mixed with black, when darker, and a tint, as if mixed with white,
    /// when lighter, so its chroma shrinks with the way it goes and it stays in its color
    /// family. A tint of a vivid color that sRGB cannot show keeps less chroma, never another
    /// hue or lightness. Its alpha is kept.
    #[must_use]
    pub fn with_lightness(self, lightness: f32) -> Self {
        let lab = Oklab::from(self);
        let lightness = lightness.clamp(0.0, 1.0);
        // The share of its chroma the color keeps: what is left of its way to black or white.
        let kept = if lightness < lab.l {
            lightness / lab.l
        } else if lab.l < 1.0 {
            (1.0 - lightness) / (1.0 - lab.l)
        } else {
            0.0
        };
        let at = |share: f32| Oklab {
            l: lightness,
            a: lab.a * share,
            b: lab.b * share,
        };
        // A shade always fits sRGB; where a tint does not, the most of its chroma that fits, to
        // within a hundredth of it.
        let (mut fits, mut over) = (0.0_f32, kept);
        if at(kept).in_gamut() {
            fits = kept;
        } else {
            for _ in 0..8 {
                let middle = f32::midpoint(fits, over);
                if at(middle).in_gamut() {
                    fits = middle;
                } else {
                    over = middle;
                }
            }
        }
        let Rgba { r, g, b, .. } = at(fits).to_rgb();
        Rgba { r, g, b, a: self.a }.into()
    }

    /// `other` laid over this color as far as `other`'s alpha reaches, keeping this color's
    /// alpha: gpui's `Hsla::blend`, which text highlights use where two of them set a color.
    #[must_use]
    pub fn blend(self, other: Self) -> Self {
        if other.a >= 1.0 {
            other
        } else if other.a <= 0.0 {
            self
        } else {
            self.to_rgb().blend(other.to_rgb()).into()
        }
    }
}

impl Rgba {
    /// `other` laid over this color as far as `other`'s alpha reaches, channel by channel in
    /// sRGB, keeping this color's alpha: gpui's `Rgba::blend`.
    #[must_use]
    pub fn blend(self, other: Self) -> Self {
        if other.a >= 1.0 {
            other
        } else if other.a <= 0.0 {
            self
        } else {
            Self {
                r: (self.r * (1.0 - other.a)) + (other.r * other.a),
                g: (self.g * (1.0 - other.a)) + (other.g * other.a),
                b: (self.b * (1.0 - other.a)) + (other.b * other.a),
                a: self.a,
            }
        }
    }

    /// The relative luminance, as WCAG defines it.
    #[must_use]
    pub fn luminance(self) -> f32 {
        0.2126 * linear(self.r) + 0.7152 * linear(self.g) + 0.0722 * linear(self.b)
    }

    /// The red, green and blue channels as bytes, rounded to the nearest, as an 8-bit surface
    /// stores them.
    #[must_use]
    pub fn to_bytes(self) -> [u8; 3] {
        [self.r, self.g, self.b].map(|channel| {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "the channel is clamped to 0..=1, so the rounded product fits a byte"
            )]
            let byte = (channel.clamp(0.0, 1.0) * 255.0).round() as u8;
            byte
        })
    }
}

/// The opaque color of a `0xrrggbb` number; bits above the low 24 are ignored.
#[must_use]
pub fn rgb(hex: u32) -> Rgba {
    let [_, r, g, b] = hex.to_be_bytes().map(|byte| f32::from(byte) / 255.0);
    Rgba { r, g, b, a: 1.0 }
}

impl From<Hsla> for Rgba {
    fn from(color: Hsla) -> Self {
        let Hsla {
            h: hue,
            s: saturation,
            l: lightness,
            a: alpha,
        } = color;

        let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
        let second = chroma * (1.0 - ((hue * 6.0) % 2.0 - 1.0).abs());
        let match_value = lightness - chroma / 2.0;
        let high = chroma + match_value;
        let middle = second + match_value;
        let low = match_value;

        // The sixth of the hue circle the hue falls in; gpui's saturating cast sends NaN to 0.
        #[expect(
            clippy::cast_possible_truncation,
            reason = "the sector is floored and saturates exactly as gpui's conversion does"
        )]
        let sector = (hue * 6.0).floor() as i32;
        let (red, green, blue) = match sector {
            0 | 6 => (high, middle, low),
            1 => (middle, high, low),
            2 => (low, high, middle),
            3 => (low, middle, high),
            4 => (middle, low, high),
            _ => (high, low, middle),
        };

        Self {
            r: red.clamp(0., 1.),
            g: green.clamp(0., 1.),
            b: blue.clamp(0., 1.),
            a: alpha,
        }
    }
}

impl From<Rgba> for Hsla {
    #[expect(
        clippy::float_cmp,
        reason = "the exact comparisons are gpui's, and the port must compute the same bits"
    )]
    fn from(color: Rgba) -> Self {
        let Rgba {
            r: red,
            g: green,
            b: blue,
            a: alpha,
        } = color;

        let max = red.max(green.max(blue));
        let min = red.min(green.min(blue));
        let delta = max - min;

        #[expect(
            clippy::manual_midpoint,
            reason = "gpui computes the lightness this way, and the port must compute the same bits"
        )]
        let lightness = (max + min) / 2.0;
        let saturation = if lightness == 0.0 || lightness == 1.0 {
            0.0
        } else if lightness < 0.5 {
            delta / (2.0 * lightness)
        } else {
            delta / (2.0 - 2.0 * lightness)
        };

        let hue = if delta == 0.0 {
            0.0
        } else if max == red {
            ((green - blue) / delta).rem_euclid(6.0) / 6.0
        } else if max == green {
            ((blue - red) / delta + 2.0) / 6.0
        } else {
            ((red - green) / delta + 4.0) / 6.0
        };

        Self {
            h: hue,
            s: saturation,
            l: lightness,
            a: alpha,
        }
    }
}

/// The channel levels of xterm's 6×6×6 color cube.
const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];

/// One of xterm's colors from 16 to 255, with what the palette compares it by.
#[derive(Debug, Clone, Copy)]
pub(crate) struct XtermEntry {
    /// Its index, from 16 to 255.
    pub(crate) index: u8,
    /// Its sRGB color.
    pub(crate) rgb: Rgba,
    /// Its color in Oklab.
    pub(crate) lab: Oklab,
    /// Its relative luminance, as WCAG defines it.
    pub(crate) luminance: f32,
}

/// xterm's colors from 16 to 255, the color cube's and the gray ramp's, in order.
static XTERM: std::sync::LazyLock<Vec<XtermEntry>> = std::sync::LazyLock::new(|| {
    let cube = CUBE.iter().flat_map(|&red| {
        CUBE.iter()
            .flat_map(move |&green| CUBE.iter().map(move |&blue| [red, green, blue]))
    });
    // The gray ramp runs from 8 to 238 in steps of 10.
    let ramp = (0..24_u8).map(|step| [8 + step * 10; 3]);
    (16..=255)
        .zip(cube.chain(ramp))
        .map(|(index, [red, green, blue])| {
            let color = rgb(u32::from_be_bytes([0, red, green, blue]));
            XtermEntry {
                index,
                rgb: color,
                lab: Oklab::from(color),
                luminance: color.luminance(),
            }
        })
        .collect()
});

/// xterm's colors from 16 to 255, in order.
pub(crate) fn xterm_entries() -> &'static [XtermEntry] {
    &XTERM
}

/// The xterm color, from 16 to 255, that looks nearest to `color`: the color cube's or the
/// gray ramp's nearest in Oklab, where equal distances look about equally different. The first
/// sixteen are left out, since each terminal's theme redefines them.
#[must_use]
pub fn xterm(color: Rgba) -> u8 {
    xterm_except(color, &[]).unwrap_or(16)
}

/// The nearest xterm color whose index is absent from `reserved`.
pub(crate) fn xterm_except(color: Rgba, reserved: &[u8]) -> Option<u8> {
    xterm_matching(color, reserved, |_| true)
}

/// The nearest unreserved xterm color whose Oklab value passes `accepts`.
pub(crate) fn xterm_matching(
    color: Rgba,
    reserved: &[u8],
    accepts: impl Fn(Oklab) -> bool,
) -> Option<u8> {
    let wanted = Oklab::from(color);
    let distance = |shown: &Oklab| {
        (shown.l - wanted.l).powi(2) + (shown.a - wanted.a).powi(2) + (shown.b - wanted.b).powi(2)
    };
    XTERM
        .iter()
        .filter(|entry| !reserved.contains(&entry.index) && accepts(entry.lab))
        .min_by(|one, other| distance(&one.lab).total_cmp(&distance(&other.lab)))
        .map(|entry| entry.index)
}

/// The sRGB color of xterm's color `index`, from 16 to 255; black for the first sixteen,
/// which [`xterm`] never gives.
#[must_use]
pub fn xterm_rgb(index: u8) -> Rgba {
    xterm_entry(index).map_or(rgb(0), |entry| entry.rgb)
}

/// xterm's color `index`, from 16 to 255; none for the first sixteen, which [`xterm`] never
/// gives.
pub(crate) fn xterm_entry(index: u8) -> Option<&'static XtermEntry> {
    index
        .checked_sub(16)
        .and_then(|at| XTERM.get(usize::from(at)))
}

/// A color in [Oklab], Björn Ottosson's perceptual space.
///
/// It has a lightness from 0 to 1 and two opponent axes, green to red and blue to yellow, so
/// that equal distances look about equally different whatever the hue.
///
/// [Oklab]: https://bottosson.github.io/posts/oklab/
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Oklab {
    /// Lightness.
    pub l: f32,
    /// Green (negative) to red (positive).
    pub a: f32,
    /// Blue (negative) to yellow (positive).
    pub b: f32,
}

impl Oklab {
    /// The opaque sRGB color, each channel clamped to the gamut.
    #[must_use]
    pub fn to_rgb(self) -> Rgba {
        let encode = |linear: f32| {
            let linear = linear.clamp(0.0, 1.0);
            if linear <= 0.003_130_8 {
                linear * 12.92
            } else {
                1.055 * linear.powf(1.0 / 2.4) - 0.055
            }
        };
        let [r, g, b] = self.linear().map(encode);
        Rgba { r, g, b, a: 1.0 }
    }

    /// Whether sRGB shows the color as it is, each linear channel within a rounding error of
    /// 0 to 1.
    fn in_gamut(self) -> bool {
        self.linear()
            .iter()
            .all(|channel| (-1e-4..=1.0 + 1e-4).contains(channel))
    }

    /// The linear sRGB channels, unclamped.
    fn linear(self) -> [f32; 3] {
        let l = self.l + 0.396_337_78 * self.a + 0.215_803_76 * self.b;
        let m = self.l - 0.105_561_346 * self.a - 0.063_854_17 * self.b;
        let s = self.l - 0.089_484_18 * self.a - 1.291_485_5 * self.b;
        let (l, m, s) = (l.powi(3), m.powi(3), s.powi(3));
        [
            4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s,
            -1.268_438 * l + 2.609_757_4 * m - 0.341_319_38 * s,
            -0.004_196_086_3 * l - 0.703_418_6 * m + 1.707_614_7 * s,
        ]
    }

    /// The chroma: how far the color is from the gray of its lightness.
    #[must_use]
    pub fn chroma(self) -> f32 {
        self.a.hypot(self.b)
    }
}

impl From<Rgba> for Oklab {
    fn from(color: Rgba) -> Self {
        let (red, green, blue) = (linear(color.r), linear(color.g), linear(color.b));
        // The responses of the long, medium and short cones.
        let long = (0.412_221_46 * red + 0.536_332_55 * green + 0.051_445_995 * blue).cbrt();
        let medium = (0.211_903_5 * red + 0.680_699_5 * green + 0.107_396_96 * blue).cbrt();
        let short = (0.088_302_46 * red + 0.281_718_85 * green + 0.629_978_7 * blue).cbrt();
        Self {
            l: 0.210_454_26 * long + 0.793_617_8 * medium - 0.004_072_047 * short,
            a: 1.977_998_5 * long - 2.428_592_2 * medium + 0.450_593_7 * short,
            b: 0.025_904_037 * long + 0.782_771_77 * medium - 0.808_675_77 * short,
        }
    }
}

/// An sRGB channel, from 0 to 1, as linear light.
fn linear(channel: f32) -> f32 {
    if channel <= 0.040_45 {
        channel / 12.92
    } else {
        ((channel + 0.055) / 1.055).powf(2.4)
    }
}

impl From<Hsla> for Oklab {
    fn from(color: Hsla) -> Self {
        color.to_rgb().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pure colors survive the round trip through HSLA, and grays have no saturation.
    #[test]
    fn round_trips_pure_colors() {
        for hex in [
            0x00ff_0000,
            0x0000_ff00,
            0x0000_00ff,
            0x00ff_ffff,
            0x0000_0000,
        ] {
            let color = rgb(hex);
            assert_eq!(Hsla::from(color).to_rgb(), color, "{hex:#08x}");
        }
        let gray = Hsla::from(rgb(0x0080_8080));
        assert_eq!(gray.s, 0.0);
        assert_eq!(gray.h, 0.0);
    }

    /// Blending lays the upper color over the lower one by the upper one's alpha and keeps the
    /// lower one's alpha; an opaque or transparent upper color replaces or leaves it.
    #[test]
    fn blends_by_the_upper_alpha() {
        let black = rgb(0);
        let white = rgb(0x00ff_ffff);
        let half = black.blend(Rgba { a: 0.5, ..white });
        assert_eq!(
            half,
            Rgba {
                r: 0.5,
                g: 0.5,
                b: 0.5,
                a: 1.0
            }
        );
        assert_eq!(black.blend(white), white);
        assert_eq!(black.blend(Rgba { a: 0.0, ..white }), black);
        assert_eq!(half.to_bytes(), [128, 128, 128]);
        assert_eq!(white.to_bytes(), [255, 255, 255]);
    }

    /// Oklab round-trips sRGB colors, white is lightness 1 without chroma, and black 0.
    #[test]
    fn oklab_round_trips() {
        for hex in [
            0x00ee_5396,
            0x0025_be6a,
            0x0016_1616,
            0x00ff_ffff,
            0x0078_a9ff,
        ] {
            let color = rgb(hex);
            assert_eq!(
                Oklab::from(color).to_rgb().to_bytes(),
                color.to_bytes(),
                "{hex:#08x}"
            );
        }
        let white = Oklab::from(rgb(0x00ff_ffff));
        assert!(
            (white.l - 1.0).abs() < 1e-3 && white.chroma() < 1e-3,
            "{white:?}"
        );
        assert!(Oklab::from(rgb(0)).l.abs() < 1e-6);
    }

    /// A color made lighter or darker reaches the lightness asked for, keeps its hue, and its
    /// chroma shrinks toward black or white.
    #[test]
    fn lightness_keeps_the_hue() {
        for hex in [
            0x00fa_4d56,
            0x0025_be6a,
            0x0078_a9ff,
            0x00f1_c21b,
            0x00be_95ff,
        ] {
            let color = Hsla::from(rgb(hex));
            let lab = Oklab::from(color);
            let hue = lab.b.atan2(lab.a);
            for lightness in [0.2, 0.35, 0.9, 0.97] {
                let shown = Oklab::from(color.with_lightness(lightness));
                assert!(
                    (shown.l - lightness).abs() < 0.01,
                    "{hex:#08x} at {lightness}"
                );
                assert!(
                    shown.chroma() <= lab.chroma() + 1e-3,
                    "{hex:#08x} at {lightness}"
                );
                let turned = (shown.b.atan2(shown.a) - hue).abs().to_degrees();
                assert!(turned < 3.0, "{hex:#08x} at {lightness} turns {turned:.1}°");
            }
        }
        let gray = Hsla::from(rgb(0x0080_8080)).with_lightness(0.3);
        assert!(Oklab::from(gray).chroma() < 1e-3);
        // A tint sRGB cannot show at full chroma keeps less of it, never another lightness or
        // hue.
        let red = Hsla::from(rgb(0x00ff_0000));
        let lab = Oklab::from(red);
        let tint = Oklab::from(red.with_lightness(0.8));
        assert!((tint.l - 0.8).abs() < 0.005, "{tint:?}");
        let turned = (tint.b.atan2(tint.a) - lab.b.atan2(lab.a))
            .abs()
            .to_degrees();
        assert!(turned < 1.0, "turns {turned:.1}°");
    }

    /// Colors on xterm's cube map to their cube entry, grays to the ramp, and nothing maps into
    /// the first sixteen.
    #[test]
    fn xterm_colors_are_the_nearest() {
        assert_eq!(xterm(rgb(0)), 16);
        assert_eq!(xterm(rgb(0x00ff_ffff)), 231);
        assert_eq!(xterm(rgb(0x00ff_0000)), 196);
        assert_eq!(xterm(rgb(0x005f_87af)), 16 + 36 + 2 * 6 + 3);
        assert_eq!(xterm(rgb(0x0080_8080)), 244);
        assert_eq!(xterm(rgb(0x0016_1616)), 233);
        assert_eq!(xterm_rgb(196), rgb(0x00ff_0000));
        for value in 0..=255_u32 {
            assert!(xterm(rgb((value << 16) | ((value / 2) << 8) | (255 - value))) >= 16);
        }
    }
}
