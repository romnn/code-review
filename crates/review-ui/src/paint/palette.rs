//! The window's colors by role, from the theme and the diff style.

use review_core::{ChangeKind, FileTone};

use crate::color::{Hsla, rgb, xterm};
use crate::config::Background;
use crate::look;
use crate::model::Model;
use crate::rows::Badge;
use crate::state::Progress;
use crate::theme::{self, Theme};

/// What a hunk asks of the reviewer, which colors its header and, while selected, its bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HunkTone {
    /// Something in it still needs the reviewer: the theme's neutral open color.
    Open,
    /// All of it is approved: green.
    Approved,
    /// Some of it is flagged: red.
    Flagged,
}

impl HunkTone {
    /// The tone of a hunk whose units have `badges`.
    #[must_use]
    pub fn of(badges: &[Badge]) -> Self {
        match super::annotation::badges_glyph(badges).0 {
            Badge::Flagged => Self::Flagged,
            Badge::Accepted | Badge::Auto => Self::Approved,
            Badge::Unreviewed | Badge::Seen | Badge::Changed => Self::Open,
        }
    }
}

/// One step of lightness in Oklab, the unit every color the palette derives is made in: a base
/// color made lighter or darker by a few steps keeps its hue, so it stays in its color family,
/// and a step is small enough that text keeps reading on it.
pub const STEP: f32 = 0.05;

/// How many steps a moved line and a line changed in place lie from the editor's background, in
/// the move's and the modified color: as clear as a removed or an added line.
const LINE_STEPS: f32 = 2.0;

/// How many steps a changed word's mark lies beyond what it stands on.
const MARK_STEPS: f32 = 1.0;

/// How many steps the selection lies from the editor's background, in the accent: beyond the
/// line backgrounds, so selected code stands out from them as from unchanged code.
const SELECTION_STEPS: f32 = 4.0;

/// How many steps the copy's flash lies from the editor's background, in the accent: a step
/// beyond the selection, so it shows as more than the selection.
const FLASH_STEPS: f32 = 5.0;

/// The most steps [`readable`] takes a color: the whole way from black to white.
const READABLE_STEPS: usize = 20;

/// The most steps [`Palette::indexed`] takes a derived fill further, until it shows as another
/// of xterm's colors than those it must stand apart from.
const APART_STEPS: usize = 8;

/// How many steps the files tree's cursor lies from the files pane.
const CURSOR_STEPS: f32 = 1.0;

/// How far the selected approved hunk's band moves from the band toward the raised gray, a
/// step brighter than the other approved hunks'.
const SELECTED_BAND_SHARE: f32 = 0.5;

/// The colors of the window, by role, from the theme and the configured diff colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// The editor's background, behind code.
    pub background: Hsla,
    /// Panes' and bars' background.
    pub surface: Hsla,
    /// Behind the rows of a hunk and the tool's own rows.
    pub band: Hsla,
    /// Behind the rows of the selected hunk once approved: a step brighter than the band.
    pub selected_band: Hsla,
    /// A step above the band: hunk headers, the cursor's row, chips.
    pub raised: Hsla,
    /// Rules and borders.
    pub hairline: Hsla,
    /// Text that matters.
    pub text: Hsla,
    /// Quieter text.
    pub dim: Hsla,
    /// The quietest text: line numbers, details, hints.
    pub faint: Hsla,
    /// The selected hunk, focus and keys.
    pub accent: Hsla,
    /// A note's text and bar: a yellow, so a note never reads as code.
    pub note: Hsla,
    /// A text selection, in place of the line's own color: the theme's `[ui] selection`, or
    /// the accent some steps from the editor's background.
    pub selection: Hsla,
    /// What a copy just copied, likewise: the accent further from the editor's background
    /// than the selection, so the flash reads as more than it.
    pub copied: Hsla,
    /// The files tree's cursor: the raised gray a step from the files pane.
    pub cursor: Hsla,
    /// A find match, translucent.
    pub find: Hsla,
    /// Failures.
    pub error: Hsla,
    /// Review state: nothing reviewed yet.
    pub open: Hsla,
    /// Review state: partly reviewed.
    pub partial: Hsla,
    /// Review state: approved.
    pub accepted: Hsla,
    /// Review state: flagged.
    pub flagged: Hsla,
    /// Review state: changed since reviewed.
    pub changed: Hsla,
    /// Moved code.
    pub moved: Hsla,
    /// Collapsed and merged things, such as a merged pull request.
    pub collapsed: Hsla,
    /// Change kind: added file.
    pub kind_added: Hsla,
    /// Change kind: modified file.
    pub kind_modified: Hsla,
    /// Change kind: deleted file.
    pub kind_deleted: Hsla,
    /// Change kind: renamed file.
    pub kind_renamed: Hsla,
    /// Change kind: type change.
    pub kind_type: Hsla,
    /// Change kind: formatting-only or generated, and the tags of quiet hunks.
    pub kind_quiet: Hsla,
    /// A removed line's background, after the diff style's muting.
    pub removed_line: Hsla,
    /// An added line's background, likewise.
    pub added_line: Hsla,
    /// A formatting-only line's background.
    pub quiet_line: Hsla,
    /// A moved line's background: the move's color some steps from the editor's background,
    /// after the diff style's muting.
    pub moved_line: Hsla,
    /// A line changed in place's background: the modified color as many steps from it, after
    /// the diff style's muting.
    pub edited_line: Hsla,
    /// A removed line's text, in a style without syntax colors.
    pub removed_text: Hsla,
    /// An added line's text, likewise.
    pub added_text: Hsla,
    /// The `−` sign and the removed line count.
    pub removed_sign: Hsla,
    /// The `+` sign and the added line count.
    pub added_sign: Hsla,
    /// A moved line's `−` or `+`: the move's color.
    pub moved_sign: Hsla,
    /// Whether the theme is light, so a step darkens rather than lightens.
    pub light: bool,
    /// Whether the palette is a terminal's of xterm's 256 colors ([`Self::indexed`]).
    pub indexed: bool,
}

impl Palette {
    /// The palette of the look on screen.
    #[must_use]
    pub fn of(model: &Model) -> Self {
        Self::new(
            model.theme(),
            model.settings.removed,
            model.settings.added,
            model.look().style.background,
        )
    }

    /// The palette of `theme`, with the configured line backgrounds when there are any.
    ///
    /// Every fill it does not take from the theme as is, it derives from a theme color by a few
    /// [`STEP`]s of lightness, toward the text color: lighter on a dark theme and darker on a
    /// light one. The soft style moves line backgrounds halfway back to the editor's in
    /// lightness. The plain style's red and green are made to read at 4.5:1 on the editor's
    /// background, which a built-in theme's already do.
    #[must_use]
    pub fn new(
        theme: &Theme,
        removed: Option<u32>,
        added: Option<u32>,
        background: Background,
    ) -> Self {
        let light = theme.light();
        let step = |base: Hsla, from: Hsla, steps: f32| stepped(light, base, from, steps);
        let editor = theme.ui.background;
        let muted = |line: Hsla| match background {
            Background::None | Background::Bold => line,
            Background::Muted => back(line, editor, look::MUTED_SHARE),
        };
        let line =
            |hex: Option<u32>, fallback: Hsla| muted(hex.map_or(fallback, |hex| rgb(hex).into()));
        Self {
            background: editor,
            surface: theme.ui.panel,
            band: theme.ui.band,
            selected_band: theme::mix(theme.ui.band, theme.ui.raised, SELECTED_BAND_SHARE),
            raised: theme.ui.raised,
            hairline: theme.ui.hairline,
            text: theme.ui.text,
            dim: theme.ui.dim,
            faint: theme.ui.faint,
            accent: theme.ui.accent,
            note: theme.ui.note,
            selection: theme
                .ui
                .selection
                .unwrap_or_else(|| step(theme.ui.accent, editor, SELECTION_STEPS)),
            copied: step(theme.ui.accent, editor, FLASH_STEPS),
            cursor: step(theme.ui.raised, theme.ui.panel, CURSOR_STEPS),
            find: theme.ui.find.alpha(0.45),
            error: theme.ui.error,
            open: theme.review.open,
            partial: theme.review.partial,
            accepted: theme.review.done,
            flagged: theme.review.flagged,
            changed: theme.review.changed,
            moved: theme.kind.moved,
            collapsed: theme.kind.quiet,
            kind_added: theme.kind.added,
            kind_modified: theme.kind.modified,
            kind_deleted: theme.kind.deleted,
            kind_renamed: theme.kind.renamed,
            kind_type: theme.kind.type_change,
            kind_quiet: theme.kind.quiet,
            removed_line: line(removed, theme.diff.removed_line),
            added_line: line(added, theme.diff.added_line),
            quiet_line: theme.diff.quiet_line,
            moved_line: muted(step(theme.kind.moved, editor, LINE_STEPS)),
            edited_line: muted(step(theme.kind.modified, editor, LINE_STEPS)),
            removed_text: lift(theme.diff.removed_text, editor, theme::CODE, |color| color),
            added_text: lift(theme.diff.added_text, editor, theme::CODE, |color| color),
            removed_sign: theme.diff.removed_sign,
            added_sign: theme.diff.added_sign,
            moved_sign: theme.kind.moved,
            light,
            indexed: false,
        }
    }

    /// [`Self::new`]'s palette for a terminal of xterm's 256 colors, which hold no tints
    /// softer than the bold style's line backgrounds: the soft style's lines and those of a
    /// hunk not selected show as bold ones, and a derived fill that would show as the same
    /// xterm color as one it must stand apart from is taken further, a step at a time, so
    /// lines, marks, the selection and the flash stay apart there.
    #[must_use]
    pub fn indexed(
        theme: &Theme,
        removed: Option<u32>,
        added: Option<u32>,
        background: Background,
    ) -> Self {
        let background = match background {
            Background::Muted => Background::Bold,
            background => background,
        };
        let mut palette = Self {
            indexed: true,
            ..Self::new(theme, removed, added, background)
        };
        let mut fills = vec![palette.background, palette.removed_line, palette.added_line];
        for fill in [
            &mut palette.moved_line,
            &mut palette.edited_line,
            &mut palette.selection,
            &mut palette.copied,
        ] {
            *fill = apart(palette.light, *fill, &fills);
            fills.push(*fill);
        }
        palette
    }

    /// `base` made `steps` steps lighter or darker than `from`, toward the text color.
    #[must_use]
    pub fn step(&self, base: Hsla, from: Hsla, steps: f32) -> Hsla {
        stepped(self.light, base, from, steps)
    }

    /// `color` drawn on the opaque `behind` in 24-bit color, as [`readable`] makes it read
    /// against this palette's editor background.
    #[must_use]
    pub fn readable(&self, color: Hsla, behind: Hsla) -> Hsla {
        readable(color, behind, self.background, |color| color)
    }

    /// `color` drawn on the opaque `behind` in 24-bit color, made lighter or darker as
    /// [`readable`] does until it reads at 3:1 there, whatever it reads on the editor: the
    /// files tree's letters, names and states, which hold that floor on the files pane.
    #[must_use]
    pub fn legible(&self, color: Hsla, behind: Hsla) -> Hsla {
        lift(color, behind, theme::LEGIBLE, |color| color)
    }

    /// `line` in a hunk the bold style shows softer, while another is selected: part of the
    /// way back to the editor's background in lightness, its hue kept; as it is in a terminal
    /// of 256 colors.
    #[must_use]
    pub fn soften(&self, line: Hsla) -> Hsla {
        if self.indexed {
            line
        } else {
            back(line, self.background, look::UNSELECTED_SHARE)
        }
    }

    /// The mark behind a changed word on `line`, or behind deleted text: `hue`, the removed or
    /// added file's color or the move's, a step beyond the line, so a changed word reads as the
    /// line's own red or green, stronger.
    #[must_use]
    pub fn mark(&self, line: Hsla, hue: Hsla) -> Hsla {
        let mark = self.step(hue, line, MARK_STEPS);
        if self.indexed {
            apart(self.light, mark, &[line])
        } else {
            mark
        }
    }

    /// What a mark or a find match shows as under `overlay`, the selection or the flash: the
    /// overlay a step nearer the editor's background, so all of it reads as selected.
    #[must_use]
    pub fn under(&self, overlay: Hsla) -> Hsla {
        let under = self.step(overlay, overlay, -1.0);
        if self.indexed {
            apart(!self.light, under, &[overlay])
        } else {
            under
        }
    }

    /// The tint behind the selection: the flash's while it is what a copy just copied.
    #[must_use]
    pub fn selection_tint(&self, model: &Model) -> Hsla {
        if model.flashes() {
            self.copied
        } else {
            self.selection
        }
    }

    /// The color of a file's change tone.
    #[must_use]
    pub fn tone(&self, tone: FileTone) -> Hsla {
        match tone {
            FileTone::Added => self.kind_added,
            FileTone::Modified => self.kind_modified,
            FileTone::Deleted => self.kind_deleted,
            FileTone::Renamed => self.kind_renamed,
            FileTone::Moved => self.moved,
            FileTone::TypeChanged => self.kind_type,
            FileTone::FormattingOnly | FileTone::Generated => self.kind_quiet,
        }
    }

    /// The color of a change kind's letter: its kind's alone, whatever else the file's change
    /// or review state is.
    #[must_use]
    pub fn kind(&self, kind: ChangeKind) -> Hsla {
        match kind {
            ChangeKind::Added => self.kind_added,
            ChangeKind::Modified => self.kind_modified,
            ChangeKind::Deleted => self.kind_deleted,
            ChangeKind::Renamed => self.kind_renamed,
            ChangeKind::TypeChanged => self.kind_type,
        }
    }

    /// The color of a review progress.
    #[must_use]
    pub fn progress(&self, progress: Progress) -> Hsla {
        match progress {
            Progress::Open => self.open,
            Progress::Partial => self.partial,
            Progress::Done => self.accepted,
            Progress::Flagged => self.flagged,
            Progress::Changed => self.changed,
        }
    }

    /// The color of a hunk badge.
    #[must_use]
    pub fn badge(&self, badge: Badge) -> Hsla {
        match badge {
            Badge::Unreviewed => self.open,
            Badge::Seen | Badge::Accepted => self.accepted,
            // Approval without a mark reads quieter than the reviewer's own.
            Badge::Auto => self.accepted.alpha(0.6),
            Badge::Flagged => self.flagged,
            Badge::Changed => self.changed,
        }
    }

    /// The solid color of a hunk of `tone`: its bar, its mark on the ruler and its header's
    /// tint, as the files tree colors the same states. Open is the theme's neutral color, so it
    /// never reads as approved or flagged, whatever hues the theme gives those.
    #[must_use]
    pub fn hunk_solid(&self, tone: HunkTone) -> Hsla {
        match tone {
            HunkTone::Open => self.open,
            HunkTone::Approved => self.accepted,
            HunkTone::Flagged => self.flagged,
        }
    }
}

/// `base` at the lightness `steps` [`STEP`]s from `from`'s: lighter on a dark theme and darker
/// on a `light` one.
fn stepped(light: bool, base: Hsla, from: Hsla, steps: f32) -> Hsla {
    let toward = if light { -STEP } else { STEP };
    base.with_lightness(from.lightness() + toward * steps)
}

/// `fill` taken further a step at a time, toward the text color of a `light` theme or not,
/// until it shows as another of xterm's colors than every one of `others`.
fn apart(light: bool, fill: Hsla, others: &[Hsla]) -> Hsla {
    let taken: Vec<u8> = others.iter().map(|other| xterm(other.to_rgb())).collect();
    let mut fill = fill;
    for _ in 0..APART_STEPS {
        if !taken.contains(&xterm(fill.to_rgb())) {
            break;
        }
        fill = stepped(light, fill, fill, 1.0);
    }
    fill
}

/// `color` as it reads on the opaque `behind`, both as `shown` gives the color a surface shows
/// for them (the color itself in 24-bit color, the nearest of xterm's in a terminal of 256):
/// as it is when it reads there at least as well as it does on the editor's background
/// `editor`, counted up to 3:1, as every color of a theme does on that background; else made
/// lighter or darker, away from `behind`, a step at a time with its hue kept, until it does,
/// such as a dim comment on a changed line, a mark or the selection.
#[must_use]
pub fn readable(color: Hsla, behind: Hsla, editor: Hsla, shown: impl Fn(Hsla) -> Hsla) -> Hsla {
    let floor = theme::contrast(shown(color), shown(editor)).min(theme::LEGIBLE);
    lift(color, behind, floor, shown)
}

/// `color` made lighter or darker, away from the opaque `behind`, a step at a time with its hue
/// kept, until it reads at `floor` on it as `shown` shows them; as it is when it already does.
fn lift(color: Hsla, behind: Hsla, floor: f32, shown: impl Fn(Hsla) -> Hsla) -> Hsla {
    let behind = shown(behind);
    let white: Hsla = rgb(0x00ff_ffff).into();
    let black: Hsla = rgb(0).into();
    // Away from what it stands on, whichever theme it belongs to.
    let toward = if theme::contrast(white, behind) >= theme::contrast(black, behind) {
        STEP
    } else {
        -STEP
    };
    let mut color = color;
    for _ in 0..READABLE_STEPS {
        if theme::contrast(shown(color), behind) >= floor - 0.005 {
            break;
        }
        color = color.with_lightness(color.lightness() + toward);
    }
    color
}

/// `line` moved `share` of the way back to `background` in lightness, its hue kept.
fn back(line: Hsla, background: Hsla, share: f32) -> Hsla {
    let lightness = line.lightness();
    line.with_lightness(lightness + (background.lightness() - lightness) * share)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{Oklab, xterm_rgb};
    use crate::theme::{CODE, LEGIBLE, contrast};

    /// A hunk is flagged once any of it is, approved once all of it is, by a mark or
    /// automatically, and otherwise still needs the reviewer.
    #[test]
    fn a_hunk_takes_the_tone_of_what_it_asks() {
        assert_eq!(
            HunkTone::of(&[Badge::Accepted, Badge::Auto]),
            HunkTone::Approved
        );
        assert_eq!(
            HunkTone::of(&[Badge::Accepted, Badge::Flagged]),
            HunkTone::Flagged
        );
        assert_eq!(
            HunkTone::of(&[Badge::Accepted, Badge::Unreviewed]),
            HunkTone::Open
        );
        assert_eq!(HunkTone::of(&[Badge::Changed]), HunkTone::Open);
        assert_eq!(HunkTone::of(&[]), HunkTone::Open);
    }

    /// How different two colors look: their distance in Oklab, times 100, so that about 2 is
    /// the least difference anyone notices.
    fn distance(one: Hsla, other: Hsla) -> f32 {
        let (one, other) = (Oklab::from(one), Oklab::from(other));
        100.0
            * (one.l - other.l)
                .hypot(one.a - other.a)
                .hypot(one.b - other.b)
    }

    /// How far, in degrees, `color`'s hue in Oklab turns from `base`'s.
    fn turn(color: Hsla, base: Hsla) -> f32 {
        let (one, other) = (Oklab::from(color), Oklab::from(base));
        let turned = (one.b.atan2(one.a) - other.b.atan2(other.a))
            .to_degrees()
            .rem_euclid(360.0);
        turned.min(360.0 - turned)
    }

    /// In every built-in theme and diff style: the inks reach their floors on the surfaces they
    /// always stand on; lines, marks, the selection and the flash stand apart from what they
    /// cover and from each other; and every fill the palette derives keeps the hue of the theme
    /// color it derives from.
    #[test]
    fn palettes_keep_their_colors_apart_and_in_family() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for style in look::styles(&std::collections::BTreeMap::new()) {
                let mut check = |what: &str, value: f32, floor: f32| {
                    if value < floor {
                        failures.push(format!(
                            "{} {}: {what} {value:.2} < {floor}",
                            theme.name, style.name
                        ));
                    }
                };
                let palette = Palette::new(theme, None, None, style.background);
                let lines = style.background != Background::None;
                for (what, color) in [
                    ("removed text", palette.removed_text),
                    ("added text", palette.added_text),
                ] {
                    check(what, contrast(color, palette.background), CODE);
                }
                for color in [
                    palette.accepted,
                    palette.flagged,
                    palette.partial,
                    palette.changed,
                    palette.kind_added,
                    palette.kind_modified,
                    palette.kind_deleted,
                    palette.kind_renamed,
                    palette.moved,
                    palette.kind_type,
                ] {
                    check("letter", contrast(color, palette.surface), LEGIBLE);
                }
                check("note", contrast(palette.note, palette.band), LEGIBLE);
                let floor = if style.background == Background::Muted {
                    2.4
                } else {
                    4.5
                };
                let editor = palette.background;
                let (removed, added) = (palette.removed_line, palette.added_line);
                let (moved, edited) = (palette.moved_line, palette.edited_line);
                if lines {
                    check("removed line", distance(removed, editor), floor);
                    check("added line", distance(added, editor), floor);
                    check("removed from added", distance(removed, added), floor);
                    check("moved line", distance(moved, editor), floor * 0.85);
                    check("moved from removed", distance(moved, removed), floor * 0.6);
                    check("moved from added", distance(moved, added), floor * 0.6);
                    check("edited line", distance(edited, editor), floor * 0.85);
                    check("edited from moved", distance(edited, moved), floor * 0.4);
                }
                let behind = |line: Hsla| if lines { line } else { editor };
                let marks = [
                    (behind(removed), palette.kind_deleted),
                    (behind(added), palette.kind_added),
                    (behind(moved), palette.moved),
                    (palette.added_line, palette.kind_added),
                ];
                for (line, hue) in marks {
                    let mark = palette.mark(line, hue);
                    check("mark", distance(mark, line), 3.5);
                    check("mark keeps its hue", 6.0 - turn(mark, hue), 0.0);
                    check("mark chroma", Oklab::from(mark).chroma(), 0.008);
                }
                let (selection, flash) = (palette.selection, palette.copied);
                check("selection", distance(selection, editor), 9.0);
                check("flash", distance(flash, editor), 9.0);
                check("flash from selection", distance(flash, selection), 4.5);
                if style.background == Background::Bold {
                    check(
                        "selection from edited line",
                        distance(selection, edited),
                        3.0,
                    );
                }
                for overlay in [selection, flash] {
                    check(
                        "under an overlay",
                        distance(palette.under(overlay), overlay),
                        3.0,
                    );
                    check(
                        "overlay keeps its hue",
                        6.0 - turn(overlay, theme.ui.accent),
                        0.0,
                    );
                }
                for (fill, base) in [(moved, palette.moved), (edited, palette.kind_modified)] {
                    check("line keeps its hue", 6.0 - turn(fill, base), 0.0);
                    check("line chroma", Oklab::from(fill).chroma(), 0.008);
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every built-in theme and diff style in xterm's 256 colors, every fill shows as
    /// another color than those it must stand apart from: lines, marks on their lines, and the
    /// selection and the flash.
    #[test]
    fn indexed_palettes_keep_their_fills_apart() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for style in look::styles(&std::collections::BTreeMap::new()) {
                let lines = style.background != Background::None;
                let indexed = Palette::indexed(theme, None, None, style.background);
                let index = |color: Hsla| xterm(color.to_rgb());
                let mut apart = |what: &str, fill: Hsla, others: &[Hsla]| {
                    if others.iter().any(|other| index(*other) == index(fill)) {
                        failures.push(format!(
                            "{} {}: {what} shows as {} in 256 colors",
                            theme.name,
                            style.name,
                            index(fill)
                        ));
                    }
                };
                let base = [indexed.background, indexed.removed_line, indexed.added_line];
                if lines {
                    apart("removed line", indexed.removed_line, &[indexed.background]);
                    apart("added line", indexed.added_line, &base[..2]);
                    apart("moved line", indexed.moved_line, &base);
                    let moved = [indexed.moved_line];
                    apart(
                        "edited line",
                        indexed.edited_line,
                        &[&base[..], &moved].concat(),
                    );
                }
                let fills = [&base[..], &[indexed.moved_line, indexed.edited_line]].concat();
                apart("selection", indexed.selection, &fills);
                apart(
                    "flash",
                    indexed.copied,
                    &[&fills[..], &[indexed.selection]].concat(),
                );
                for (line, hue) in [
                    (indexed.removed_line, indexed.kind_deleted),
                    (indexed.added_line, indexed.kind_added),
                    (indexed.moved_line, indexed.moved),
                    (indexed.background, indexed.kind_deleted),
                ] {
                    apart("mark", indexed.mark(line, hue), &[line]);
                }
                for overlay in [indexed.selection, indexed.copied] {
                    apart("under an overlay", indexed.under(overlay), &[overlay]);
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// [`readable`] leaves a color that reads as well on what it stands on as on the editor's
    /// background, counted up to 3:1, as it is; makes any other read that well, away from what
    /// it stands on and with its hue kept; and does so on the colors a terminal of 256 shows.
    #[test]
    fn readable_colors_reach_their_floor_and_keep_what_reads() {
        let (themes, _) = theme::all(None);
        let quantized = |color: Hsla| -> Hsla { xterm_rgb(xterm(color.to_rgb())).into() };
        let mut failures = Vec::new();
        for theme in &themes {
            let palette = Palette::new(theme, None, None, Background::Bold);
            let editor = palette.background;
            let inks: Vec<Hsla> = theme
                .syntax
                .values()
                .copied()
                .chain([
                    palette.text,
                    palette.removed_text,
                    palette.note,
                    palette.faint,
                ])
                .collect();
            let fills = [
                palette.removed_line,
                palette.added_line,
                palette.moved_line,
                palette.edited_line,
                palette.selection,
                palette.copied,
                palette.mark(palette.removed_line, palette.kind_deleted),
                palette.mark(palette.added_line, palette.kind_added),
                palette.raised,
                // A theme's own selection as light as can be, on a dark theme too.
                rgb(0x00ff_ffff).into(),
                rgb(0).into(),
            ];
            for ink in &inks {
                for fill in fills {
                    for (shown, how) in [(None, "24-bit"), (Some(quantized), "256")] {
                        let show = |color: Hsla| shown.map_or(color, |shown| shown(color));
                        let floor = contrast(show(*ink), show(editor)).min(LEGIBLE);
                        let result = readable(*ink, fill, editor, show);
                        let read = contrast(show(result), show(fill));
                        if contrast(show(*ink), show(fill)) >= floor && result != *ink {
                            failures
                                .push(format!("{} {how}: {ink:?} reads but changed", theme.name));
                        }
                        if read < floor - 0.01
                            && contrast(show(rgb(0).into()), show(fill))
                                .max(contrast(show(rgb(0x00ff_ffff).into()), show(fill)))
                                >= floor
                        {
                            failures.push(format!(
                                "{} {how}: {ink:?} on {fill:?} reads at {read:.2} < {floor:.2}",
                                theme.name
                            ));
                        }
                        if Oklab::from(*ink).chroma() >= 0.03
                            && Oklab::from(result).chroma() >= 0.03
                            && turn(result, *ink) > 6.0
                        {
                            failures.push(format!("{} {how}: {ink:?} turns its hue", theme.name));
                        }
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// A theme file's `[ui] selection` replaces the derived selection, the flash stays the
    /// accent's; its signs stay as it sets them, and plain red and green too dim on its
    /// background are made to read at 4.5:1 there.
    #[test]
    fn a_theme_file_keeps_what_it_sets() {
        let (themes, _) = theme::all(None);
        let mut theme = themes[0].clone();
        let derived = Palette::new(&theme, None, None, Background::Bold);
        let own: Hsla = rgb(0x0052_5253).into();
        let sign: Hsla = rgb(0x00ff_aaaa).into();
        let dim: Hsla = rgb(0x0060_2020).into();
        theme.ui.selection = Some(own);
        theme.diff.removed_sign = sign;
        theme.diff.removed_text = dim;
        let palette = Palette::new(&theme, None, None, Background::Bold);
        assert_eq!(palette.selection, own);
        assert_ne!(derived.selection, own);
        assert_eq!(palette.copied, derived.copied);
        assert_eq!(palette.removed_sign, sign);
        assert!(contrast(dim, palette.background) < CODE);
        assert!(contrast(palette.removed_text, palette.background) >= CODE - 0.01);
    }
}
