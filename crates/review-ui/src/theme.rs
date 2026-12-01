//! Themes as data: semantic colors for the window, the review states, change kinds, the diff and
//! syntax, read from TOML files. The built-in themes live in `themes/`, each citing the palette
//! it comes from; more can be dropped into `$XDG_CONFIG_HOME/code-review/themes/`.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::color::{Hsla, Oklab, Rgba, rgb};
use crate::syntax::Tone;

/// The built-in themes, the default first.
const BUILT_IN: &[&str] = &[
    include_str!("../themes/carbonfox.toml"),
    include_str!("../themes/tokyonight-night.toml"),
    include_str!("../themes/nightfox.toml"),
    include_str!("../themes/nordfox.toml"),
    include_str!("../themes/terafox.toml"),
    include_str!("../themes/duskfox.toml"),
    include_str!("../themes/one-dark.toml"),
    include_str!("../themes/catppuccin-mocha.toml"),
    include_str!("../themes/rose-pine.toml"),
    include_str!("../themes/github-dark.toml"),
    include_str!("../themes/catppuccin-latte.toml"),
    include_str!("../themes/rose-pine-dawn.toml"),
    include_str!("../themes/one-light.toml"),
    include_str!("../themes/github-light.toml"),
    include_str!("../themes/solarized-light.toml"),
];

/// The note color of a theme file without one: One Dark's yellow.
const NOTE: u32 = 0x00e5_c07b;

/// The default theme's name.
pub const DEFAULT: &str = "carbonfox";

/// A theme file as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    name: String,
    title: Option<String>,
    ui: BTreeMap<String, String>,
    review: BTreeMap<String, String>,
    kind: BTreeMap<String, String>,
    diff: BTreeMap<String, String>,
    #[serde(default)]
    syntax: BTreeMap<String, String>,
}

/// The window's colors, by role.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ui {
    /// The code's background.
    pub background: Hsla,
    /// The files pane and the bars.
    pub panel: Hsla,
    /// The surface our own annotations sit on: hunk headers, notes, gaps.
    pub band: Hsla,
    /// A selected row.
    pub raised: Hsla,
    /// Thin dividers and borders.
    pub hairline: Hsla,
    /// Text.
    pub text: Hsla,
    /// Secondary text, such as annotations.
    pub dim: Hsla,
    /// The quietest text.
    pub faint: Hsla,
    /// The accent, such as a selected hunk header.
    pub accent: Hsla,
    /// Selected text.
    pub selection: Hsla,
    /// Find matches.
    pub find: Hsla,
    /// Errors.
    pub error: Hsla,
    /// Notes: a yellow, as notes are; a theme file that leaves it out gets [`NOTE`].
    pub note: Hsla,
}

/// Review states' colors.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Review {
    /// Still needs the reviewer.
    pub open: Hsla,
    /// Partly reviewed: some of it approved, the rest still open. A theme file that leaves it
    /// out gets its note yellow, as lazygit marks a partly staged file.
    pub partial: Hsla,
    /// Approved.
    pub done: Hsla,
    /// Flagged for a closer look.
    pub flagged: Hsla,
    /// Changed since it was reviewed.
    pub changed: Hsla,
}

/// Change kinds' colors, apart from review states.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Kind {
    /// An added file.
    pub added: Hsla,
    /// A modified file.
    pub modified: Hsla,
    /// A deleted file.
    pub deleted: Hsla,
    /// A renamed file.
    pub renamed: Hsla,
    /// Moved code.
    pub moved: Hsla,
    /// A type change, such as a file becoming a symlink.
    pub type_change: Hsla,
    /// Formatting-only and generated files.
    pub quiet: Hsla,
}

/// The diff's colors.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Diff {
    /// A removed line's background.
    pub removed_line: Hsla,
    /// An added line's background.
    pub added_line: Hsla,
    /// Reformatted lines: present, but without emphasis.
    pub quiet_line: Hsla,
    /// Removed text in the plain style.
    pub removed_text: Hsla,
    /// Added text in the plain style.
    pub added_text: Hsla,
    /// The `−` sign of a removed line.
    pub removed_sign: Hsla,
    /// The `+` sign of an added line.
    pub added_sign: Hsla,
}

/// A complete theme.
#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    /// The name the configuration and the settings list use.
    pub name: String,
    /// The name shown, such as `Tokyo Night`; the name when the file gives none.
    pub title: String,
    /// The window's colors.
    pub ui: Ui,
    /// Review states' colors.
    pub review: Review,
    /// Change kinds' colors.
    pub kind: Kind,
    /// The diff's colors.
    pub diff: Diff,
    /// Syntax colors by highlight tone; a missing tone keeps the text color.
    pub syntax: BTreeMap<String, Hsla>,
}

impl Theme {
    /// Parses a theme file.
    ///
    /// # Errors
    ///
    /// Returns a description of what is wrong: bad TOML, a missing role or a bad color.
    pub fn parse(text: &str) -> Result<Self, String> {
        let file: File = toml::from_str(text).map_err(|err| err.message().to_owned())?;
        let get = |section: &BTreeMap<String, String>, table: &str, key: &str| {
            let value = section
                .get(key)
                .ok_or_else(|| format!("[{table}] {key} is missing"))?;
            color(value)
                .ok_or_else(|| format!("[{table}] {key} = {value:?} is not a #rrggbb color"))
        };
        let ui = |key| get(&file.ui, "ui", key);
        let review = |key| get(&file.review, "review", key);
        let kind = |key| get(&file.kind, "kind", key);
        let diff = |key| get(&file.diff, "diff", key);
        let mut syntax = BTreeMap::new();
        for (key, value) in &file.syntax {
            let parsed = color(value)
                .ok_or_else(|| format!("[syntax] {key} = {value:?} is not a #rrggbb color"))?;
            syntax.insert(key.clone(), parsed);
        }
        let note = if file.ui.contains_key("note") {
            ui("note")?
        } else {
            rgb(NOTE).into()
        };
        Ok(Self {
            title: file.title.clone().unwrap_or_else(|| file.name.clone()),
            name: file.name.clone(),
            ui: Ui {
                background: ui("background")?,
                panel: ui("panel")?,
                band: ui("band")?,
                raised: ui("raised")?,
                hairline: ui("hairline")?,
                text: ui("text")?,
                dim: ui("dim")?,
                faint: ui("faint")?,
                accent: ui("accent")?,
                selection: ui("selection")?,
                find: ui("find")?,
                error: ui("error")?,
                note,
            },
            review: Review {
                open: review("open")?,
                partial: if file.review.contains_key("partial") {
                    review("partial")?
                } else {
                    note
                },
                done: review("done")?,
                flagged: review("flagged")?,
                changed: review("changed")?,
            },
            kind: Kind {
                added: kind("added")?,
                modified: kind("modified")?,
                deleted: kind("deleted")?,
                renamed: kind("renamed")?,
                moved: kind("moved")?,
                type_change: kind("type")?,
                quiet: kind("quiet")?,
            },
            diff: Diff {
                removed_line: diff("removed_line")?,
                added_line: diff("added_line")?,
                quiet_line: diff("quiet_line")?,
                removed_text: diff("removed_text")?,
                added_text: diff("added_text")?,
                removed_sign: diff("removed_sign")?,
                added_sign: diff("added_sign")?,
            },
            syntax,
        })
    }

    /// Whether the theme is light: dark text on a light background.
    #[must_use]
    pub fn light(&self) -> bool {
        luminance(self.ui.text) < luminance(self.ui.background)
    }

    /// The color of a syntax tone, or `None` for the text color.
    #[must_use]
    pub fn syntax(&self, tone: Tone) -> Option<Hsla> {
        let key = match tone {
            Tone::Plain => return None,
            Tone::Keyword => "keyword",
            Tone::Function => "function",
            Tone::Type => "type",
            Tone::String => "string",
            Tone::Constant => "constant",
            Tone::Comment => "comment",
            Tone::Parameter => "parameter",
            Tone::Attribute => "attribute",
            Tone::Operator => "operator",
            Tone::Punctuation => "punctuation",
            Tone::Property => "property",
            Tone::Special => "special",
            Tone::Tag => "tag",
            Tone::Escape => "escape",
            Tone::Heading => "heading",
            Tone::Emphasis => "emphasis",
            Tone::Strong => "strong",
            Tone::Link => "link",
            Tone::Raw => "raw",
            Tone::List => "list",
            Tone::Quote => "quote",
            Tone::Inserted => "inserted",
            Tone::Deleted => "deleted",
        };
        self.syntax.get(key).copied()
    }
}

/// The least contrast ratio text keeps on a tinted line: WCAG's for large text, enough for
/// code that is meant to be read but may stay quieter than the rest.
pub const LEGIBLE: f32 = 3.0;

/// The least contrast ratio of signs, plain red and green text and words on a changed word's
/// mark: WCAG's for text.
pub const CODE: f32 = 4.5;

/// `color` made lighter or darker, its hue and chroma kept as far as the gamut allows, just
/// enough to have a contrast ratio of at least `floor` against `behind`: toward white where
/// `text` is lighter than `behind`, as on a dark theme, and toward black where it is darker.
#[must_use]
pub fn legible(color: Hsla, behind: Hsla, text: Hsla, floor: f32) -> Hsla {
    if contrast(color, behind) >= floor {
        return color;
    }
    let start = Oklab::from(color);
    let end = if luminance(text) > luminance(behind) {
        1.0
    } else {
        0.0
    };
    let at = |share: f32| -> Hsla {
        let Rgba { r, g, b, .. } = Oklab {
            l: start.l + (end - start.l) * share,
            ..start
        }
        .fitted();
        Rgba {
            r,
            g,
            b,
            a: color.a,
        }
        .into()
    };
    // The least share that reaches the floor, to within a few thousandths of the way; all the
    // way when none does.
    let (mut low, mut high) = (0.0_f32, 1.0_f32);
    for _ in 0..12 {
        let middle = f32::midpoint(low, high);
        if contrast(at(middle), behind) >= floor {
            high = middle;
        } else {
            low = middle;
        }
    }
    at(high)
}

/// How far a tint moves a surface, in Oklab.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shade {
    /// The change of lightness, as a share of the way from the background's lightness to the
    /// text's: lighter on a dark theme and darker on a light one, and in proportion to the
    /// theme's range, so text keeps reading on the tint.
    pub lift: f32,
    /// The chroma added in the hue.
    pub chroma: f32,
}

/// The chroma in Oklab of a color as vivid as a tint's full strength asks for.
const VIVID: f32 = 0.15;

/// The share of a tint's chroma a theme's palest colors keep.
const PASTEL: f32 = 0.75;

/// `surface` tinted toward the hue of `hue` by `shade`, on a theme whose `text` stands on
/// `background`: how moved lines, lines changed in place and changed words' marks are made, so
/// a tint is as visible in every theme and every hue, and as colorful as `hue` is, within
/// bounds. The tint keeps the surface's own color but for what lies opposite `hue`, so a
/// background's warmth stays and a mark steps beyond its line's color. A tint that would leave
/// the text below a contrast of `floor` steps only as far in lightness as keeps it there, so no
/// tint hides the text on it.
#[must_use]
pub fn tint(
    surface: Hsla,
    hue: Hsla,
    shade: Shade,
    floor: f32,
    text: Hsla,
    background: Hsla,
) -> Hsla {
    let base = Oklab::from(surface);
    let toward = Oklab::from(hue);
    let chroma = toward.chroma();
    let (a, b) = if chroma > f32::EPSILON {
        (toward.a / chroma, toward.b / chroma)
    } else {
        (0.0, 0.0)
    };
    // A pastel theme's tints are as much quieter as its colors, down to a floor that keeps
    // their hue.
    let chroma = shade.chroma * (chroma / VIVID).clamp(PASTEL, 1.0);
    // The part of the surface's own color that lies opposite the hue goes, the rest stays.
    let opposite = (base.a * a + base.b * b).min(0.0);
    let (own_a, own_b) = (base.a - opposite * a, base.b - opposite * b);
    let range = Oklab::from(text).l - Oklab::from(background).l;
    let at = |share: f32| -> Hsla {
        Oklab {
            l: base.l + shade.lift * range * share,
            a: own_a + a * chroma,
            b: own_b + b * chroma,
        }
        .fitted()
        .into()
    };
    if contrast(text, at(1.0)) >= floor || contrast(text, at(0.0)) < floor {
        return at(1.0);
    }
    // The largest share of the step in lightness that keeps the text readable; the chroma,
    // which hardly moves the contrast, stays whole.
    let (mut low, mut high) = (0.0_f32, 1.0_f32);
    for _ in 0..12 {
        let middle = f32::midpoint(low, high);
        if contrast(text, at(middle)) >= floor {
            low = middle;
        } else {
            high = middle;
        }
    }
    at(low)
}

/// `color` without any hue: the gray of its lightness.
#[must_use]
pub fn gray(color: Hsla) -> Hsla {
    let Rgba { r, g, b, .. } = Oklab {
        a: 0.0,
        b: 0.0,
        ..Oklab::from(color)
    }
    .to_rgb();
    Rgba {
        r,
        g,
        b,
        a: color.a,
    }
    .into()
}

/// The least a faded color keeps from the background, in [`distance`]'s units: a faded line
/// stays clearly a line.
const FADED: f32 = 4.0;

/// `color` moved `share` of the way back to `background` in Oklab: its lightness toward the
/// background's and its chroma toward none, its hue kept, so a softer line keeps its meaning's
/// hue on any background. It stops short where it would come closer to the background than
/// [`FADED`], so a quiet tint, such as a line changed in place, softens less than a strong one
/// and never fades away.
#[must_use]
pub fn fade(color: Hsla, background: Hsla, share: f32) -> Hsla {
    let apart = distance(color, background);
    let share = share.min(1.0 - FADED / apart).max(0.0);
    let (lab, behind) = (Oklab::from(color), Oklab::from(background));
    let Rgba { r, g, b, .. } = Oklab {
        l: lab.l + (behind.l - lab.l) * share,
        a: lab.a * (1.0 - share),
        b: lab.b * (1.0 - share),
    }
    .fitted();
    Rgba {
        r,
        g,
        b,
        a: color.a,
    }
    .into()
}

/// How different two colors look: their distance in Oklab, times 100, so that about 2 is the
/// least difference anyone notices.
#[must_use]
pub fn distance(one: Hsla, other: Hsla) -> f32 {
    let (one, other) = (Oklab::from(one), Oklab::from(other));
    100.0
        * (one.l - other.l)
            .hypot(one.a - other.a)
            .hypot(one.b - other.b)
}

/// `from` moved `share` of the way to `to`, channel by channel in sRGB, keeping `from`'s alpha.
#[must_use]
pub fn mix(from: Hsla, to: Hsla, share: f32) -> Hsla {
    let (from, to) = (from.to_rgb(), to.to_rgb());
    let channel = |a: f32, b: f32| a + (b - a) * share;
    Rgba {
        r: channel(from.r, to.r),
        g: channel(from.g, to.g),
        b: channel(from.b, to.b),
        a: from.a,
    }
    .into()
}

/// The WCAG contrast ratio of two colors, from 1 to 21.
#[must_use]
pub fn contrast(one: Hsla, other: Hsla) -> f32 {
    let (one, other) = (luminance(one), luminance(other));
    (one.max(other) + 0.05) / (one.min(other) + 0.05)
}

/// The relative luminance of a color, as WCAG defines it.
fn luminance(color: Hsla) -> f32 {
    let rgb = color.to_rgb();
    let linear = |channel: f32| {
        if channel <= 0.040_45 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(rgb.r) + 0.7152 * linear(rgb.g) + 0.0722 * linear(rgb.b)
}

/// Parses a `#rrggbb` color.
fn color(text: &str) -> Option<Hsla> {
    let digits = text.strip_prefix('#')?;
    (digits.len() == 6).then_some(())?;
    u32::from_str_radix(digits, 16)
        .ok()
        .map(|hex| rgb(hex).into())
}

/// Every theme: the built-in ones, then those in `user_dir`, which replace a built-in theme of
/// the same name. Returns the problems with user themes alongside.
#[must_use]
pub fn all(user_dir: Option<&Path>) -> (Vec<Theme>, Vec<String>) {
    let mut themes: Vec<Theme> = BUILT_IN
        .iter()
        .filter_map(|text| Theme::parse(text).ok())
        .collect();
    let mut problems = Vec::new();
    let mut paths: Vec<_> = user_dir
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "toml")
        })
        .collect();
    paths.sort();
    for path in paths {
        let parsed = std::fs::read_to_string(&path)
            .map_err(|err| err.to_string())
            .and_then(|text| Theme::parse(&text));
        match parsed {
            Ok(theme) => match themes.iter_mut().find(|known| known.name == theme.name) {
                Some(known) => *known = theme,
                None => themes.push(theme),
            },
            Err(err) => problems.push(format!("theme {}: {err}", path.display())),
        }
    }
    (themes, problems)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Background;
    use crate::paint::Palette;

    /// A partly reviewed file is the theme's note yellow unless the theme says otherwise, as
    /// lazygit marks a partly staged file.
    #[test]
    fn partly_reviewed_defaults_to_the_note_yellow() {
        let carbonfox = Theme::parse(BUILT_IN[0]).unwrap();
        assert_eq!(carbonfox.review.partial, carbonfox.ui.note);
        let own = BUILT_IN[0].replace(
            "[review]\n",
            indoc::indoc! {r##"
                [review]
                partial = "#ff8800"
            "##},
        );
        let own = Theme::parse(&own).unwrap();
        assert_eq!(own.review.partial, Hsla::from(rgb(0x00ff_8800)));
    }

    /// Every built-in theme parses and colors every syntax tone but plain, and names no tone
    /// that does not exist.
    #[test]
    fn built_in_themes_are_complete() {
        assert_eq!(BUILT_IN.len(), 15);
        for text in BUILT_IN {
            let theme = Theme::parse(text).unwrap();
            for tone in Tone::ALL.into_iter().filter(|tone| *tone != Tone::Plain) {
                assert!(
                    theme.syntax(tone).is_some(),
                    "{} lacks {tone:?}",
                    theme.name
                );
            }
            assert_eq!(
                theme.syntax.len(),
                Tone::ALL.len() - 1,
                "{} colors something other than the syntax tones",
                theme.name
            );
        }
        let (themes, problems) = all(None);
        assert_eq!(
            themes.first().map(|theme| theme.name.as_str()),
            Some(DEFAULT)
        );
        assert_eq!(problems, Vec::<String>::new());
    }

    /// Every built-in theme's syntax colors, lifted where needed, stay readable on its
    /// removed and added lines, bold or muted, and its text on its background.
    #[test]
    fn syntax_stays_readable_on_tinted_lines() {
        for text in BUILT_IN {
            let theme = Theme::parse(text).unwrap();
            assert!(
                contrast(theme.ui.text, theme.ui.background) >= 4.5,
                "{} text",
                theme.name
            );
            // Annotations are muted, never unreadable.
            for surface in [theme.ui.background, theme.ui.band, theme.ui.panel] {
                assert!(
                    contrast(theme.ui.dim, surface) >= LEGIBLE,
                    "{} dim on {surface:?}: {}",
                    theme.name,
                    contrast(theme.ui.dim, surface)
                );
            }
            // Bold lines and soft ones, as the palette tints them.
            for style in [Background::Bold, Background::Muted] {
                let palette = Palette::new(&theme, None, None, style);
                for tint in [palette.removed_line, palette.added_line] {
                    for color in theme.syntax.values() {
                        let shown = legible(*color, tint, theme.ui.text, LEGIBLE);
                        assert!(
                            contrast(shown, tint) >= LEGIBLE - 0.01
                                || contrast(theme.ui.text, tint) < LEGIBLE,
                            "{}: {color:?} on {tint:?}",
                            theme.name
                        );
                    }
                }
            }
        }
    }

    /// A band of Oklab hue, in degrees, around the middle of what anyone calls a color, short of
    /// the borders where one would hesitate between two names: red short of pink and orange,
    /// yellow short of orange and lime, green short of olive and teal, and so on.
    type Band = (&'static str, f32, f32);
    const RED: Band = ("red", 0.0, 36.0);
    const ORANGE: Band = ("orange", 38.0, 72.0);
    const YELLOW: Band = ("yellow", 74.0, 112.0);
    const GREEN: Band = ("green", 122.0, 165.0);
    const CYAN: Band = ("cyan", 181.0, 239.0);
    const BLUE: Band = ("blue", 241.0, 279.0);
    const PURPLE: Band = ("purple", 282.0, 335.0);

    /// Every built-in theme colors each meaning clearly as the color it is everywhere: green
    /// added and approved, red removed and flagged, orange changed since reviewed, yellow a
    /// note, blue modified, cyan renamed and purple moved, never a gray.
    #[test]
    fn meanings_keep_their_colors() {
        /// The least chroma of a color that carries meaning, so a gray never passes for one.
        const CHROMA: f32 = 0.045;
        let mut strays = Vec::new();
        for text in BUILT_IN {
            let theme = Theme::parse(text).unwrap();
            let (review, kind, diff) = (&theme.review, &theme.kind, &theme.diff);
            let meanings = [
                ("note", theme.ui.note, YELLOW),
                ("done", review.done, GREEN),
                ("flagged", review.flagged, RED),
                ("changed", review.changed, ORANGE),
                ("added", kind.added, GREEN),
                ("modified", kind.modified, BLUE),
                ("deleted", kind.deleted, RED),
                ("renamed", kind.renamed, CYAN),
                ("moved", kind.moved, PURPLE),
                ("removed text", diff.removed_text, RED),
                ("added text", diff.added_text, GREEN),
                ("removed sign", diff.removed_sign, RED),
                ("added sign", diff.added_sign, GREEN),
            ];
            for (meaning, color, (band, from, to)) in meanings {
                let lab = Oklab::from(color);
                let degrees = lab.b.atan2(lab.a).to_degrees().rem_euclid(360.0);
                if !(from..=to).contains(&degrees) || lab.chroma() < CHROMA {
                    let chroma = lab.chroma();
                    strays.push(format!(
                        "{} {meaning}: {degrees:.0}° {chroma:.3}, not {band}",
                        theme.name
                    ));
                }
            }
        }
        assert!(strays.is_empty(), "{strays:#?}");
    }

    /// Every built-in theme's file letters and review states show at 3:1 on the files pane, its
    /// note at 3:1 on the band, and its plain red and green text reads at 4.5:1.
    #[test]
    fn meanings_reach_their_floors() {
        let mut short = Vec::new();
        for text in BUILT_IN {
            let theme = Theme::parse(text).unwrap();
            let (ui, review, kind, diff) = (&theme.ui, &theme.review, &theme.kind, &theme.diff);
            let floors = [
                ("note", ui.note, ui.band, LEGIBLE),
                ("partly reviewed", review.partial, ui.panel, LEGIBLE),
                ("done", review.done, ui.panel, LEGIBLE),
                ("flagged", review.flagged, ui.panel, LEGIBLE),
                ("changed", review.changed, ui.panel, LEGIBLE),
                ("added", kind.added, ui.panel, LEGIBLE),
                ("modified", kind.modified, ui.panel, LEGIBLE),
                ("deleted", kind.deleted, ui.panel, LEGIBLE),
                ("renamed", kind.renamed, ui.panel, LEGIBLE),
                ("moved", kind.moved, ui.panel, LEGIBLE),
                ("type", kind.type_change, ui.panel, LEGIBLE),
                ("removed text", diff.removed_text, ui.background, CODE),
                ("added text", diff.added_text, ui.background, CODE),
            ];
            for (meaning, color, behind, floor) in floors {
                let ratio = contrast(color, behind);
                if ratio < floor - 0.01 {
                    short.push(format!("{} {meaning}: {ratio:.2}:1", theme.name));
                }
            }
        }
        assert!(short.is_empty(), "{short:#?}");
    }

    /// Every built-in theme's letters A, M, D and R stay clearly apart at the size of a letter,
    /// unlike solarized's blue and olive, which look alike there.
    #[test]
    fn letters_stay_apart() {
        /// The least distance between two letters in `small`'s units.
        const APART: f32 = 0.09;
        /// The themes whose renamed cyan stays its own although it is closer than [`APART`] to
        /// their green or blue: cyan lies between the two, and these themes keep all three at
        /// one lightness, so only a move far enough to make their cyan murky would pass.
        const CLOSE_CYAN: &[&str] = &["catppuccin-latte", "catppuccin-mocha", "solarized-light"];
        // How far apart two colors look at the size of a letter, in Oklab: small marks lose
        // most of their blue and yellow and some of their red and green, so letters of one
        // lightness are told apart by little more than it.
        let small = |one: Hsla, other: Hsla| {
            let (one, other) = (Oklab::from(one), Oklab::from(other));
            (one.l - other.l)
                .hypot(0.6 * (one.a - other.a))
                .hypot(0.3 * (one.b - other.b))
        };
        let blue: Hsla = rgb(0x0026_8bd2).into();
        let olive: Hsla = rgb(0x0085_9900).into();
        assert!(small(blue, olive) < APART, "solarized's blue and olive");
        let mut close = Vec::new();
        for text in BUILT_IN {
            let theme = Theme::parse(text).unwrap();
            let kind = &theme.kind;
            let letters = [
                ("A", kind.added),
                ("M", kind.modified),
                ("D", kind.deleted),
                ("R", kind.renamed),
            ];
            for (at, (one, first)) in letters.iter().enumerate() {
                for (other, second) in &letters[at + 1..] {
                    if *other == "R" && CLOSE_CYAN.contains(&theme.name.as_str()) {
                        continue;
                    }
                    let apart = small(*first, *second);
                    if apart < APART {
                        close.push(format!("{} {one} and {other}: {apart:.3}", theme.name));
                    }
                }
            }
        }
        assert!(close.is_empty(), "{close:#?}");
    }

    /// A user theme replaces a built-in one of the same name, and a broken one is reported.
    #[test]
    fn user_themes_replace_and_report() {
        let dir = tempfile::tempdir().unwrap();
        let carbon = BUILT_IN[0].replace("#161616", "#000000");
        std::fs::write(dir.path().join("mine.toml"), carbon).unwrap();
        std::fs::write(dir.path().join("broken.toml"), "name = \"x\"\n").unwrap();
        let (themes, problems) = all(Some(dir.path()));
        assert_eq!(themes.len(), 15);
        assert_eq!(themes[0].ui.background, rgb(0x0000_0000).into());
        assert_eq!(problems.len(), 1, "{problems:?}");
    }
}
