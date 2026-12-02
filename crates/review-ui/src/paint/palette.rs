//! The window's colors by role, from the theme and the diff style.

use review_core::{ChangeKind, FileTone};

use crate::color::{Hsla, rgb};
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

/// How many steps a sign lies from the editor's background, in its color: far enough to read
/// at 4.5:1 on its line, which lies a few steps from the background itself.
const SIGN_STEPS: f32 = 11.0;

/// How many steps the selection lies from the editor's background, in the accent: beyond the
/// line backgrounds, so selected code stands out from them as from unchanged code.
const SELECTION_STEPS: f32 = 4.0;

/// How many steps the copy's flash lies from the editor's background, in the accent: a step
/// beyond the selection, so it shows as more than the selection.
const FLASH_STEPS: f32 = 5.0;

/// The most steps [`Palette::readable`] takes a color: the whole way from black to white.
const READABLE_STEPS: usize = 20;

/// How many steps the files tree's cursor lies from the files pane, and the inks on it beyond
/// their own, so they keep reading on it.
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
    /// The `−` sign and the removed line count: the theme's sign color some steps from the
    /// editor's background.
    pub removed_sign: Hsla,
    /// The `+` sign and the added line count, likewise.
    pub added_sign: Hsla,
    /// A moved line's `−` or `+`: the move's color, likewise.
    pub moved_sign: Hsla,
    /// Whether the theme is light, so a step darkens rather than lightens.
    pub light: bool,
    /// Whether the bold style shows the lines of a hunk not selected softer, when the look
    /// asks for it: not in a terminal of 256 colors, which have no softer tints to show.
    pub softens: bool,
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
    /// Everything it does not take from the theme as is, it derives from a theme color by a
    /// few [`STEP`]s of lightness, toward the text color: lighter on a dark theme and darker on
    /// a light one. The soft style moves line backgrounds halfway back to the editor's in
    /// lightness.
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
            removed_text: theme.diff.removed_text,
            added_text: theme.diff.added_text,
            removed_sign: step(theme.diff.removed_sign, editor, SIGN_STEPS),
            added_sign: step(theme.diff.added_sign, editor, SIGN_STEPS),
            moved_sign: step(theme.kind.moved, editor, SIGN_STEPS),
            light,
            softens: true,
        }
    }

    /// [`Self::new`]'s palette for a terminal of xterm's 256 colors, which hold no tints
    /// softer than the bold style's line backgrounds: the soft style's lines and those of a
    /// hunk not selected show as bold ones, so they stay apart from the editor and from each
    /// other there.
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
        Self {
            softens: false,
            ..Self::new(theme, removed, added, background)
        }
    }

    /// `base` made `steps` steps lighter or darker than `from`, toward the text color.
    #[must_use]
    pub fn step(&self, base: Hsla, from: Hsla, steps: f32) -> Hsla {
        stepped(self.light, base, from, steps)
    }

    /// `color` as it reads on `behind`: as it is when it reads at 3:1, as every theme color
    /// does on the editor's background, or else made lighter or darker toward the text color a
    /// step at a time, its hue kept, until it does, such as a dim comment on a changed line, a
    /// mark or the selection.
    #[must_use]
    pub fn readable(&self, color: Hsla, behind: Hsla) -> Hsla {
        let mut shown = color;
        for _ in 0..READABLE_STEPS {
            if theme::contrast(shown, behind) >= theme::LEGIBLE {
                break;
            }
            shown = self.step(shown, shown, 1.0);
        }
        shown
    }

    /// `color` on the files tree's cursor: as many steps beyond its own as the cursor is beyond
    /// the files pane.
    #[must_use]
    pub fn cursor_ink(&self, color: Hsla) -> Hsla {
        self.step(color, color, CURSOR_STEPS)
    }

    /// `line` in a hunk the bold style shows softer, while another is selected: part of the
    /// way back to the editor's background in lightness, its hue kept.
    #[must_use]
    pub fn soften(&self, line: Hsla) -> Hsla {
        if self.softens {
            back(line, self.background, look::UNSELECTED_SHARE)
        } else {
            line
        }
    }

    /// The mark behind a changed word on `line`, or behind deleted text: `hue`, the removed or
    /// added file's color or the move's, a step beyond the line, so a changed word reads as the
    /// line's own red or green, stronger.
    #[must_use]
    pub fn mark(&self, line: Hsla, hue: Hsla) -> Hsla {
        self.step(hue, line, MARK_STEPS)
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

/// `line` moved `share` of the way back to `background` in lightness, its hue kept.
fn back(line: Hsla, background: Hsla, share: f32) -> Hsla {
    let lightness = line.lightness();
    line.with_lightness(lightness + (background.lightness() - lightness) * share)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::Oklab;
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

    /// Runs `checks` on the palette of every built-in theme in every built-in diff style, with
    /// a way to report a value under its floor, and fails with every value that fell short.
    fn sweep(checks: impl Fn(&Theme, &Palette, Background, &mut dyn FnMut(&str, f32, f32))) {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for style in look::styles(&std::collections::BTreeMap::new()) {
                let palette = Palette::new(theme, None, None, style.background);
                checks(
                    theme,
                    &palette,
                    style.background,
                    &mut |what, value, floor| {
                        if value < floor {
                            failures.push(format!(
                                "{} {}: {what} {value:.2} < {floor}",
                                theme.name, style.name
                            ));
                        }
                    },
                );
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// What a line of `background` is drawn on in a diff style of `style`: the editor where the
    /// style draws no line backgrounds.
    fn behind(palette: &Palette, style: Background, line: Hsla) -> Hsla {
        match style {
            Background::None => palette.background,
            Background::Muted | Background::Bold => line,
        }
    }

    /// The backgrounds the palette derives, by name, as the diff style draws them, each with
    /// the theme color it derives from: the lines, the marks on them, under the selection and
    /// the flash too, the selection, the flash and the files tree's cursor.
    fn derived(palette: &Palette, style: Background) -> Vec<(&'static str, Hsla, Hsla)> {
        let behind = |line| behind(palette, style, line);
        let (removed, added) = (behind(palette.removed_line), behind(palette.added_line));
        let moved = behind(palette.moved_line);
        let removed_mark = palette.mark(removed, palette.kind_deleted);
        let added_mark = palette.mark(added, palette.kind_added);
        let mut derived = vec![
            ("removed mark", removed_mark, palette.kind_deleted),
            ("added mark", added_mark, palette.kind_added),
            (
                "moved removed mark",
                palette.mark(moved, palette.kind_deleted),
                palette.kind_deleted,
            ),
            (
                "moved added mark",
                palette.mark(moved, palette.kind_added),
                palette.kind_added,
            ),
            (
                "moved kept mark",
                palette.mark(moved, palette.moved),
                palette.moved,
            ),
            (
                "inserted mark",
                palette.mark(palette.added_line, palette.kind_added),
                palette.kind_added,
            ),
            ("selection", palette.selection, palette.accent),
            ("flash", palette.copied, palette.accent),
            ("cursor", palette.cursor, palette.raised),
        ];
        if style != Background::None {
            derived.extend([
                ("moved line", palette.moved_line, palette.moved),
                ("edited line", palette.edited_line, palette.kind_modified),
            ]);
        }
        for (what, overlay) in [("selection", palette.selection), ("flash", palette.copied)] {
            derived.push((what, palette.step(overlay, overlay, -1.0), palette.accent));
        }
        derived
    }

    /// Every ink reads at 4.5:1 on what it stands on in every theme and diff style, the signs on
    /// their lines and plain red and green text; and files' letters and states show at 3:1 on
    /// the files pane and on its cursor, and a note on its band.
    #[test]
    fn inks_read_in_every_theme_and_style() {
        sweep(|_, palette, style, check| {
            let signs = [
                ("−", palette.removed_sign, palette.removed_line),
                ("+", palette.added_sign, palette.added_line),
                ("moved", palette.moved_sign, palette.moved_line),
            ];
            for (sign, color, line) in signs {
                check(sign, contrast(color, behind(palette, style, line)), CODE);
            }
            for (what, color) in [
                ("removed text", palette.removed_text),
                ("added text", palette.added_text),
            ] {
                check(what, contrast(color, palette.background), CODE);
            }
            for (what, color) in [
                ("approved", palette.accepted),
                ("flagged", palette.flagged),
                ("partly reviewed", palette.partial),
                ("changed", palette.changed),
                ("added file", palette.kind_added),
                ("modified file", palette.kind_modified),
                ("deleted file", palette.kind_deleted),
                ("renamed file", palette.kind_renamed),
                ("moved file", palette.moved),
                ("type change", palette.kind_type),
            ] {
                check(what, contrast(color, palette.surface), LEGIBLE);
                check(
                    &format!("{what} on the cursor"),
                    contrast(palette.cursor_ink(color), palette.cursor),
                    LEGIBLE,
                );
            }
            check("note", contrast(palette.note, palette.band), LEGIBLE);
        });
    }

    /// Line tints stand clearly apart from the editor and from each other in every theme, a
    /// little less in the soft style: red and green most, the move's purple, which also has its
    /// own sign and the note naming its other end, a little less, and a line changed in place,
    /// which carries less meaning, least.
    #[test]
    fn lines_stand_apart_in_every_theme_and_style() {
        sweep(|_, palette, style, check| {
            let floor = match style {
                Background::None => return,
                Background::Bold => 4.5,
                Background::Muted => 2.4,
            };
            let editor = palette.background;
            let (removed, added) = (palette.removed_line, palette.added_line);
            let (moved, edited) = (palette.moved_line, palette.edited_line);
            check("removed line", distance(removed, editor), floor);
            check("added line", distance(added, editor), floor);
            check(
                "removed line from added line",
                distance(removed, added),
                floor,
            );
            check("moved line", distance(moved, editor), floor * 0.85);
            check(
                "moved line from removed line",
                distance(moved, removed),
                floor * 0.6,
            );
            check(
                "moved line from added line",
                distance(moved, added),
                floor * 0.6,
            );
            check("edited line", distance(edited, editor), floor * 0.85);
            check(
                "edited line from removed line",
                distance(edited, removed),
                floor * 0.6,
            );
            check(
                "edited line from moved line",
                distance(edited, moved),
                floor * 0.4,
            );
        });
    }

    /// In every theme and diff style, changed words stand apart from their line, and the
    /// selection and the flash from what they cover, from each other and from a bold line
    /// changed in place; and the text reads at 3:1 on every one of them.
    #[test]
    fn marks_and_overlays_show_in_every_theme_and_style() {
        sweep(|_, palette, style, check| {
            let behind = |line| behind(palette, style, line);
            for (what, line, hue) in [
                (
                    "removed",
                    behind(palette.removed_line),
                    palette.kind_deleted,
                ),
                ("added", behind(palette.added_line), palette.kind_added),
                ("moved", behind(palette.moved_line), palette.moved),
                ("inserted", palette.added_line, palette.kind_added),
            ] {
                check(
                    &format!("{what} mark"),
                    distance(palette.mark(line, hue), line),
                    3.5,
                );
            }
            let (selection, flash) = (palette.selection, palette.copied);
            check("selection", distance(selection, palette.background), 9.0);
            check("flash", distance(flash, palette.background), 4.5);
            check("flash from selection", distance(flash, selection), 4.5);
            // A soft line changed in place is as faint as the selection.
            if style == Background::Bold {
                check(
                    "selection from edited line",
                    distance(selection, palette.edited_line),
                    3.0,
                );
            }
            for overlay in [selection, flash] {
                let marked = palette.step(overlay, overlay, -1.0);
                check("mark on overlay", distance(marked, overlay), 3.0);
            }
            for (what, tint, _) in derived(palette, style) {
                check(
                    &format!("text on {what}"),
                    contrast(palette.readable(palette.text, tint), tint),
                    LEGIBLE - 0.01,
                );
            }
        });
    }

    /// Every color the palette derives keeps the hue of the theme color it derives from, so it
    /// stays in that color's family, and one that carries a meaning keeps enough chroma to
    /// show it.
    #[test]
    fn derived_colors_keep_their_family() {
        /// The most a derived color's hue turns from its base's, in degrees.
        const TURN: f32 = 6.0;
        /// The least chroma of a derived color whose base has a meaning to show.
        const CHROMA: f32 = 0.008;
        let hue = |color: Hsla| {
            let lab = Oklab::from(color);
            (lab.b.atan2(lab.a).to_degrees(), lab.chroma())
        };
        sweep(|theme, palette, style, check| {
            let mut derived = derived(palette, style);
            for color in [
                theme.review.done,
                theme.review.flagged,
                theme.review.partial,
                theme.review.changed,
                theme.kind.added,
                theme.kind.modified,
                theme.kind.deleted,
                theme.kind.renamed,
                theme.kind.moved,
            ] {
                derived.push(("cursor ink", palette.cursor_ink(color), color));
            }
            for line in [theme.diff.removed_line, theme.diff.added_line] {
                derived.push(("softer line", palette.soften(line), line));
            }
            let meaning = [
                palette.kind_deleted,
                palette.kind_added,
                palette.moved,
                palette.kind_modified,
            ];
            for (what, color, base) in derived {
                let ((shown, chroma), (wanted, base_chroma)) = (hue(color), hue(base));
                if base_chroma >= 0.03 {
                    let turned = (shown - wanted + 540.0).rem_euclid(360.0) - 180.0;
                    check(&format!("{what} keeps its hue"), TURN - turned.abs(), 0.0);
                }
                if meaning.contains(&base) {
                    check(&format!("{what} chroma"), chroma, CHROMA);
                }
            }
        });
    }

    /// On every background the palette derives, every syntax color, the text and the plain
    /// style's red and green read at 3:1 as [`Palette::readable`] shows them, which leaves a
    /// color that reads as it is and keeps the hue of one it changes.
    #[test]
    fn code_reads_on_derived_backgrounds() {
        sweep(|theme, palette, style, check| {
            let inks = theme
                .syntax
                .iter()
                .map(|(tone, color)| (tone.as_str(), *color))
                .chain([
                    ("text", palette.text),
                    ("removed text", palette.removed_text),
                    ("added text", palette.added_text),
                ]);
            for (ink, color) in inks {
                for (what, tint, _) in derived(palette, style) {
                    let shown = palette.readable(color, tint);
                    check(
                        &format!("{ink} on {what}"),
                        contrast(shown, tint),
                        LEGIBLE - 0.01,
                    );
                    if contrast(color, tint) >= LEGIBLE {
                        check(
                            &format!("{ink} that reads on {what} stays"),
                            f32::from(u8::from(shown == color)),
                            1.0,
                        );
                    }
                    let (from, to) = (Oklab::from(color), Oklab::from(shown));
                    if from.chroma() >= 0.03 {
                        let turned = (to.b.atan2(to.a) - from.b.atan2(from.a))
                            .to_degrees()
                            .rem_euclid(360.0);
                        check(
                            &format!("{ink} on {what} keeps its hue"),
                            6.0 - turned.min(360.0 - turned),
                            0.0,
                        );
                    }
                }
            }
        });
    }

    /// A theme file's `[ui] selection` replaces the derived selection; the flash stays the
    /// accent's.
    #[test]
    fn a_theme_may_set_its_selection() {
        let (themes, _) = theme::all(None);
        let mut theme = themes[0].clone();
        let derived = Palette::new(&theme, None, None, Background::Bold);
        let own: Hsla = rgb(0x0052_5253).into();
        theme.ui.selection = Some(own);
        let palette = Palette::new(&theme, None, None, Background::Bold);
        assert_eq!(palette.selection, own);
        assert_ne!(derived.selection, own);
        assert_eq!(palette.copied, derived.copied);
    }
}
