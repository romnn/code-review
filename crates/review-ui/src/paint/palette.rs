//! The window's colors by role, from the theme and the diff style.

use review_core::{ChangeKind, FileTone};

use crate::color::{Hsla, rgb};
use crate::config::Background;
use crate::look;
use crate::model::Model;
use crate::rows::Badge;
use crate::state::Progress;
use crate::theme::{self, Shade, Theme};

/// How far a decided hunk's header moves from the band toward its solid color.
const HEADER_TINT: f32 = 0.22;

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

/// A shade for dark themes and one for light ones, where the same chroma shows stronger.
#[derive(Debug, Clone, Copy)]
struct Shades {
    dark: Shade,
    light: Shade,
}

/// Moved lines: as clear as a removed or an added line, but with less chroma, so the move's
/// color stays behind the edits it carries.
const MOVED: Shades = Shades {
    dark: Shade {
        lift: 0.09,
        chroma: 0.05,
    },
    light: Shade {
        lift: 0.08,
        chroma: 0.06,
    },
};

/// A line changed in place: softer than a removed or an added line, since most of its code is
/// unchanged.
const EDITED: Shades = Shades {
    dark: Shade {
        lift: 0.09,
        chroma: 0.07,
    },
    light: Shade {
        lift: 0.05,
        chroma: 0.09,
    },
};

/// Moved lines in the soft style: quieter than bold's, as the soft style's faded removed and
/// added lines are.
const SOFT_MOVED: Shades = Shades {
    dark: Shade {
        lift: 0.05,
        chroma: 0.03,
    },
    light: Shade {
        lift: 0.04,
        chroma: 0.025,
    },
};

/// A line changed in place in the soft style: still clear, since it has no other color than
/// its tint and its marks.
const SOFT_EDITED: Shades = Shades {
    dark: Shade {
        lift: 0.065,
        chroma: 0.055,
    },
    light: Shade {
        lift: 0.045,
        chroma: 0.075,
    },
};

/// A changed word on its line, and deleted text on a line changed in place: a step beyond the
/// line, toward its own hue.
const MARK: Shades = Shades {
    dark: Shade {
        lift: 0.14,
        chroma: 0.045,
    },
    light: Shade {
        lift: 0.09,
        chroma: 0.035,
    },
};

/// Behind a note: a quiet wash of the note's yellow over the band, so it reads yellow or
/// cream, never olive or brown.
const NOTE: Shades = Shades {
    dark: Shade {
        lift: 0.03,
        chroma: 0.01,
    },
    light: Shade {
        lift: 0.0,
        chroma: 0.04,
    },
};

/// Selected text, in place of its line's color: a step from the background a little toward the
/// accent's hue, apart from every tint that carries meaning, such as the blue of a line changed
/// in place, so it never reads as one.
const SELECTION: Shades = Shades {
    dark: Shade {
        lift: 0.26,
        chroma: 0.03,
    },
    light: Shade {
        lift: 0.2,
        chroma: 0.03,
    },
};

/// What a copy just copied, likewise: a stronger step toward the accent's hue, so it reads as
/// more than the selection.
const FLASH: Shades = Shades {
    dark: Shade {
        lift: 0.34,
        chroma: 0.08,
    },
    light: Shade {
        lift: 0.28,
        chroma: 0.08,
    },
};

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
    /// Behind a note: a quiet wash of the note's yellow over the band.
    pub note_band: Hsla,
    /// A text selection, in place of the line's own color.
    pub selection: Hsla,
    /// What a copy just copied, likewise: the accent, so the flash reads as more than the
    /// selection in every theme.
    pub copied: Hsla,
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
    /// A moved line's background: a step from the editor's toward the move's color, with
    /// less chroma than a changed line's, after the diff style's muting.
    pub moved_line: Hsla,
    /// A line changed in place's background: a quiet step from the editor's toward the
    /// modified color, after the diff style's muting.
    pub edited_line: Hsla,
    /// A removed line's text, in a style without syntax colors.
    pub removed_text: Hsla,
    /// An added line's text, likewise.
    pub added_text: Hsla,
    /// The `−` sign and the removed line count: the theme's, made lighter or darker to read at
    /// 4.5:1 on a removed line.
    pub removed_sign: Hsla,
    /// The `+` sign and the added line count, likewise on an added line.
    pub added_sign: Hsla,
    /// A moved line's `−` or `+`: the move's color, lifted to stay legible on its line.
    pub moved_sign: Hsla,
    /// Whether the theme is light, so tints darken rather than lighten.
    pub light: bool,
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
    /// Muted line backgrounds are mixed toward the editor background here.
    /// Everything that tints a line reads these final backgrounds, so lifting syntax colors to
    /// stay legible measures against them.
    #[must_use]
    pub fn new(
        theme: &Theme,
        removed: Option<u32>,
        added: Option<u32>,
        background: Background,
    ) -> Self {
        let light = theme.light();
        // The soft style fades lines halfway back to the editor's background, their hue kept,
        // never so far that a line stops showing.
        let muted = |color: Hsla| match background {
            Background::None | Background::Bold => color,
            Background::Muted => theme::fade(color, theme.ui.background, look::MUTED_SHARE),
        };
        let line =
            |hex: Option<u32>, fallback: Hsla| muted(hex.map_or(fallback, |hex| rgb(hex).into()));
        let shade = |shades: Shades| if light { shades.light } else { shades.dark };
        let step = |surface, hue, shades| {
            theme::tint(
                surface,
                hue,
                shade(shades),
                theme::LEGIBLE,
                theme.ui.text,
                theme.ui.background,
            )
        };
        // A moved line and a line changed in place step from the editor's background toward
        // their color, so they keep its warmth or coolness, by a quieter shade of their own in
        // the soft style, which a fade could take below what still shows.
        let tint = |hue, bold, soft| match background {
            Background::None | Background::Bold => step(theme.ui.background, hue, bold),
            Background::Muted => step(theme.ui.background, hue, soft),
        };
        let removed_line = line(removed, theme.diff.removed_line);
        let added_line = line(added, theme.diff.added_line);
        let moved_line = tint(theme.kind.moved, MOVED, SOFT_MOVED);
        let edited_line = tint(theme.kind.modified, EDITED, SOFT_EDITED);
        let ink_on =
            |color: Hsla, behind: Hsla| theme::legible(color, behind, theme.ui.text, theme::CODE);
        // A sign stands on its line, or on the editor in a style without line backgrounds.
        let sign = |color: Hsla, line: Hsla| {
            let behind = match background {
                Background::None => theme.ui.background,
                Background::Muted | Background::Bold => line,
            };
            ink_on(color, behind)
        };
        Self {
            background: theme.ui.background,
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
            note_band: step(theme.ui.band, theme.ui.note, NOTE),
            // The selection steps from the gray of the background, so its cast never draws it
            // toward a line changed in place.
            selection: step(theme::gray(theme.ui.background), theme.ui.accent, SELECTION),
            copied: step(theme.ui.background, theme.ui.accent, FLASH),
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
            removed_line,
            added_line,
            quiet_line: theme.diff.quiet_line,
            moved_line,
            edited_line,
            removed_text: ink_on(theme.diff.removed_text, theme.ui.background),
            added_text: ink_on(theme.diff.added_text, theme.ui.background),
            removed_sign: sign(theme.diff.removed_sign, removed_line),
            added_sign: sign(theme.diff.added_sign, added_line),
            moved_sign: sign(theme.kind.moved, moved_line),
            light,
        }
    }

    /// `line` in a hunk the bold style shows softer, while another is selected: part of the
    /// way back to the editor's background, its hue kept.
    #[must_use]
    pub fn soften(&self, line: Hsla) -> Hsla {
        theme::fade(line, self.background, look::UNSELECTED_SHARE)
    }

    /// The mark behind a changed word on a line of background `line`, or behind deleted text:
    /// a step beyond the line toward `hue`, a removed or an added line's, so the mark is the
    /// same red or green one step stronger.
    #[must_use]
    pub fn mark(&self, line: Hsla, hue: Hsla) -> Hsla {
        let shade = if self.light { MARK.light } else { MARK.dark };
        theme::tint(line, hue, shade, theme::LEGIBLE, self.text, self.background)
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

    /// The header of a hunk of `tone` that is not selected: the raised gray, or once the
    /// reviewer has decided on it, the band tinted dark toward its solid color.
    #[must_use]
    pub fn hunk_header(&self, tone: HunkTone) -> Hsla {
        match tone {
            HunkTone::Open => self.raised,
            tone => theme::mix(self.band, self.hunk_solid(tone), HEADER_TINT),
        }
    }

    /// The colors of the text of a hunk header of `tone` that is not selected: as they are, or
    /// once the reviewer has decided on it, its solid color, lifted toward the text color
    /// where it would not read, quieter parts softened.
    #[must_use]
    pub fn on_header(&self, tone: HunkTone) -> Self {
        match tone {
            HunkTone::Open => *self,
            tone => {
                let ink = theme::legible(
                    self.hunk_solid(tone),
                    self.hunk_header(tone),
                    self.text,
                    theme::LEGIBLE,
                );
                Self {
                    text: ink,
                    dim: ink,
                    faint: ink.alpha(0.7),
                    ..*self
                }
            }
        }
    }

    /// The colors of a selected hunk header's text on its solid color `solid`: one ink that
    /// reads on it, with quieter parts softened rather than tinted.
    #[must_use]
    pub fn on(&self, solid: Hsla) -> Self {
        let ink = if theme::contrast(self.background, solid) > theme::contrast(self.text, solid) {
            self.background
        } else {
            self.text
        };
        let soft = ink.alpha(0.75);
        Self {
            text: ink,
            dim: ink,
            faint: soft,
            kind_quiet: soft,
            open: ink,
            partial: ink,
            accepted: ink,
            flagged: ink,
            changed: ink,
            ..*self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// Selected, a hunk is solid blue, green or red; otherwise its header is the raised gray,
    /// or once decided a dark green or red with text in the same color.
    #[test]
    fn hunk_headers_are_colored_by_tone() {
        let (themes, _) = theme::all(None);
        for theme in &themes {
            header_colors(
                &Palette::new(theme, None, None, Background::Bold),
                &theme.name,
            );
        }
    }

    fn header_colors(palette: &Palette, theme: &str) {
        let palette = *palette;
        assert_eq!(palette.hunk_solid(HunkTone::Open), palette.open);
        assert_eq!(palette.hunk_solid(HunkTone::Approved), palette.accepted);
        assert_eq!(palette.hunk_solid(HunkTone::Flagged), palette.flagged);
        assert_eq!(palette.hunk_header(HunkTone::Open), palette.raised);
        assert_eq!(palette.on_header(HunkTone::Open), palette);
        for tone in [HunkTone::Approved, HunkTone::Flagged] {
            let header = palette.hunk_header(tone);
            assert_ne!(header, palette.raised, "{tone:?}");
            assert_ne!(header, palette.hunk_solid(tone), "{tone:?}");
            let ink = palette.on_header(tone).text;
            assert!(
                crate::theme::contrast(ink, header) >= 3.0,
                "{tone:?} reads on its header in {theme}"
            );
        }
    }

    /// Runs `checks` on the palette of every built-in theme in every built-in diff style, with
    /// a way to report a value under its floor, and fails with every value that fell short.
    fn sweep(checks: impl Fn(&Palette, Background, &mut dyn FnMut(&str, f32, f32))) {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for style in look::styles(&std::collections::BTreeMap::new()) {
                let palette = Palette::new(theme, None, None, style.background);
                checks(&palette, style.background, &mut |what, value, floor| {
                    if value < floor {
                        failures.push(format!(
                            "{} {}: {what} {value:.2} < {floor}",
                            theme.name, style.name
                        ));
                    }
                });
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

    /// Every ink reads at 4.5:1 on what it stands on in every theme and diff style, the signs on
    /// their lines and plain red and green text; and files' letters and states and a note show
    /// at 3:1.
    #[test]
    fn inks_read_in_every_theme_and_style() {
        use theme::contrast;
        sweep(|palette, style, check| {
            let signs = [
                ("−", palette.removed_sign, palette.removed_line),
                ("+", palette.added_sign, palette.added_line),
                ("moved", palette.moved_sign, palette.moved_line),
            ];
            for (sign, color, line) in signs {
                check(
                    sign,
                    contrast(color, behind(palette, style, line)),
                    theme::CODE,
                );
            }
            for (what, color) in [
                ("removed text", palette.removed_text),
                ("added text", palette.added_text),
            ] {
                check(what, contrast(color, palette.background), theme::CODE);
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
            ] {
                check(what, contrast(color, palette.surface), theme::LEGIBLE);
            }
            check(
                "note",
                contrast(palette.note, palette.note_band),
                theme::LEGIBLE,
            );
        });
    }

    /// Line tints stand clearly apart from the editor and from each other in every theme, a
    /// little less in the soft style: red and green most, the move's purple, which also has its
    /// own sign and the note naming its other end, a little less, and a line changed in place
    /// and a reformatted one, which carry less meaning, least.
    #[test]
    fn lines_stand_apart_in_every_theme_and_style() {
        use theme::distance;
        sweep(|palette, style, check| {
            let floor = match style {
                Background::None => return,
                Background::Bold => 4.5,
                Background::Muted => 2.5,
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
            check("edited line", distance(edited, editor), 3.4);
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

    /// In every theme and diff style, changed words stand apart from their line, the note's
    /// band from the band, and the selection and the flash from what they cover, from each
    /// other and from a line changed in place; and the text reads at 3:1 on every one of them.
    #[test]
    fn marks_and_overlays_show_in_every_theme_and_style() {
        use theme::{contrast, distance};
        sweep(|palette, style, check| {
            let behind = |line| behind(palette, style, line);
            let mut tints = vec![("note band", palette.note_band)];
            for (what, line, hue) in [
                (
                    "removed",
                    behind(palette.removed_line),
                    palette.removed_line,
                ),
                ("added", behind(palette.added_line), palette.added_line),
                ("edited", palette.added_line, palette.added_line),
            ] {
                let mark = palette.mark(line, hue);
                check(&format!("{what} mark"), distance(mark, line), 4.5);
                tints.extend([(what, line), (what, mark)]);
            }
            tints.push(("moved", behind(palette.moved_line)));
            tints.push(("reformatted", behind(palette.quiet_line)));
            // The selection and the flash stand apart from the editor, from each other and
            // from a line changed in place, and a changed word's mark shows on both.
            let (selection, flash) = (palette.selection, palette.copied);
            check("selection", distance(selection, palette.background), 5.0);
            check("flash from selection", distance(flash, selection), 5.0);
            check(
                "selection from edited line",
                distance(selection, behind(palette.edited_line)),
                5.0,
            );
            for (what, overlay) in [("selection", selection), ("flash", flash)] {
                for (sign, line) in [("−", palette.removed_line), ("+", palette.added_line)] {
                    let mark = palette.mark(overlay, palette.mark(behind(line), line));
                    check(
                        &format!("{sign} mark on {what}"),
                        distance(mark, overlay),
                        4.0,
                    );
                    tints.push((what, mark));
                }
                tints.push((what, overlay));
            }
            for (what, tint) in tints {
                check(
                    &format!("text on {what}"),
                    contrast(palette.text, tint),
                    theme::LEGIBLE,
                );
            }
        });
    }
}
