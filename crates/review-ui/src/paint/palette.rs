//! The window's colors by role, from the theme and the diff style.

use review_core::FileTone;

use crate::color::{Hsla, rgb};
use crate::config::Background;
use crate::look;
use crate::model::Model;
use crate::rows::Badge;
use crate::state::Progress;
use crate::theme::{self, Theme};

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

/// How far a note's background moves from the band toward the note's yellow.
const NOTE_TINT: f32 = 0.08;

/// How far a moved line's background moves from the move's color toward the editor's
/// background, so it is about as strong as a changed line's.
const MOVED_LINE_SHARE: f32 = 0.75;

/// How far the selected approved hunk's band moves from the band toward the raised gray, a
/// step brighter than the other approved hunks'.
const SELECTED_BAND_SHARE: f32 = 0.5;

/// How far a line changed in place moves from the modified color toward the editor's
/// background: softer than a removed or an added line, since most of its code is unchanged.
const EDITED_LINE_SHARE: f32 = 0.8;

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
    /// Behind a note: the band tinted toward the note's yellow.
    pub note_band: Hsla,
    /// A text selection, translucent.
    pub selection: Hsla,
    /// What a copy just copied, translucent: the accent, so the flash reads as more than the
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
    /// A moved line's background: the move's color as faint as a changed line's, after the
    /// diff style's muting.
    pub moved_line: Hsla,
    /// A line changed in place's background: the modified color, soft, after the diff style's
    /// muting.
    pub edited_line: Hsla,
    /// A removed line's text, in a style without syntax colors.
    pub removed_text: Hsla,
    /// An added line's text, likewise.
    pub added_text: Hsla,
    /// The `−` sign and the removed line count: the theme's, lifted to stay legible on a
    /// removed line.
    pub removed_sign: Hsla,
    /// The `+` sign and the added line count, likewise on an added line.
    pub added_sign: Hsla,
    /// A moved line's `−` or `+`: the move's color, lifted to stay legible on its line.
    pub moved_sign: Hsla,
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
        let line = |hex: Option<u32>, fallback: Hsla| {
            let color = hex.map_or(fallback, |hex| rgb(hex).into());
            match background {
                Background::None | Background::Bold => color,
                Background::Muted => theme::mix(color, theme.ui.background, look::MUTED_SHARE),
            }
        };
        let moved_line = line(
            None,
            theme::mix(theme.kind.moved, theme.ui.background, MOVED_LINE_SHARE),
        );
        let removed_line = line(removed, theme.diff.removed_line);
        let added_line = line(added, theme.diff.added_line);
        // A sign stands on its line, or on the editor in a style without line backgrounds.
        let sign = |color: Hsla, line: Hsla| {
            let behind = match background {
                Background::None => theme.ui.background,
                Background::Muted | Background::Bold => line,
            };
            theme::legible(color, behind, theme.ui.text)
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
            note_band: theme::mix(theme.ui.band, theme.ui.note, NOTE_TINT),
            selection: theme.ui.selection.alpha(0.6),
            copied: theme.ui.accent.alpha(0.4),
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
            edited_line: line(
                None,
                theme::mix(theme.kind.modified, theme.ui.background, EDITED_LINE_SHARE),
            ),
            removed_text: theme.diff.removed_text,
            added_text: theme.diff.added_text,
            removed_sign: sign(theme.diff.removed_sign, removed_line),
            added_sign: sign(theme.diff.added_sign, added_line),
            moved_sign: theme::legible(theme.kind.moved, moved_line, theme.ui.text),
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
                let ink = theme::legible(self.hunk_solid(tone), self.hunk_header(tone), self.text);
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

    /// The `−` and `+` signs keep a contrast of 3:1 or better on what their line stands on, in
    /// every theme and diff style: the line's background, or the editor's in a style without
    /// line backgrounds.
    #[test]
    fn signs_are_legible_on_their_lines() {
        let (themes, _) = theme::all(None);
        let mut illegible = Vec::new();
        for theme in &themes {
            for style in look::styles(&std::collections::BTreeMap::new()) {
                let palette = Palette::new(theme, None, None, style.background);
                let behind = |line| match style.background {
                    Background::None => palette.background,
                    Background::Muted | Background::Bold => line,
                };
                let signs = [
                    ("−", palette.removed_sign, palette.removed_line),
                    ("+", palette.added_sign, palette.added_line),
                ];
                for (sign, color, line) in signs {
                    let ratio = theme::contrast(color, behind(line));
                    if ratio < 3.0 {
                        illegible.push(format!("{} {} {sign}: {ratio:.2}", theme.name, style.name));
                    }
                }
            }
        }
        assert!(illegible.is_empty(), "{illegible:#?}");
    }
}
