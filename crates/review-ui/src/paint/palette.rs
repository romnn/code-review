//! The window's colors by role, from the theme and the diff style.

use review_core::{ChangeKind, FileTone};

use crate::color::{Hsla, Oklab, Rgba, rgb, xterm, xterm_except, xterm_matching, xterm_rgb};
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

/// The contrast the files tree's cursor holds against the files pane, in the accent's hue:
/// WCAG's floor for a control's state, so the row is found at a glance.
const CURSOR_CONTRAST: f32 = 3.0;

/// The contrast the files tree's row of the shown file holds against the files pane while the
/// tree lacks the keys: softer than the cursor, and stronger than a hovered row a step from the
/// pane, so the row stays marked but quieter.
const SHOWN_CURSOR_CONTRAST: f32 = 2.0;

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
    selection_mark: Hsla,
    /// What a copy just copied, likewise: the accent further from the editor's background
    /// than the selection, so the flash reads as more than it.
    pub copied: Hsla,
    copied_mark: Hsla,
    /// The files tree's cursor: the accent at 3:1 against the files pane.
    pub cursor: Hsla,
    /// The files tree's row of the shown file while the tree lacks the keys: the accent at 2:1
    /// against the files pane.
    pub shown_cursor: Hsla,
    /// A files tree row under the pointer: the files pane a step toward the text, fainter than
    /// either of the tree's bands.
    pub hover: Hsla,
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
        let selection = theme
            .ui
            .selection
            .unwrap_or_else(|| step(theme.ui.accent, editor, SELECTION_STEPS));
        let copied = step(theme.ui.accent, editor, FLASH_STEPS);
        // The tree's bands: the accent a step from the files pane, lifted until it reads at its
        // floor against the pane.
        let band = |floor: f32| {
            let start = step(theme.ui.accent, theme.ui.panel, 1.0);
            lift(start, theme.ui.panel, floor, |color| color)
        };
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
            selection,
            selection_mark: step(selection, selection, -1.0),
            copied,
            copied_mark: step(copied, copied, -1.0),
            cursor: band(CURSOR_CONTRAST),
            shown_cursor: band(SHOWN_CURSOR_CONTRAST),
            hover: step(theme.ui.panel, theme.ui.panel, 1.0),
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
    /// softer than the bold style's line backgrounds.
    /// Derived fills take distinct palette entries where they can be seen together.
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
        let used = palette.reserve_editor(theme);
        palette.reserve_tree(theme, used);
        palette
    }

    /// Reserves the editor's derived fills in xterm's 256 colors: its lines, then its
    /// overlays apart from every fill the editor shows beside them, as they are with no files
    /// tree; returns every entry the editor's fills take, for [`Self::reserve_tree`].
    fn reserve_editor(&mut self, theme: &Theme) -> Vec<u8> {
        let mut used: Vec<_> = [
            self.background,
            self.band,
            self.selected_band,
            self.removed_line,
            self.added_line,
            self.quiet_line,
        ]
        .map(fill_index)
        .into();
        if theme.ui.selection.is_some() {
            used.push(fill_index(self.selection));
        }
        self.moved_line = reserve_fill(self.moved_line, &mut used);
        self.edited_line = reserve_fill(self.edited_line, &mut used);
        used.extend([self.surface, self.raised].map(fill_index));
        let surfaces: Vec<_> = used.iter().copied().map(indexed_lightness).collect();
        if theme.ui.selection.is_none() {
            self.selection =
                reserve_overlay(self.selection, &mut used, [self.background], &surfaces);
        }
        self.selection_mark =
            reserve_overlay(self.selection_mark, &mut used, [self.selection], &[]);
        self.copied = reserve_overlay(self.copied, &mut used, [self.selection], &surfaces);
        self.copied_mark = reserve_overlay(
            self.copied_mark,
            &mut used,
            [self.copied, self.selection_mark],
            &[],
        );
        used
    }

    /// Reserves the files tree's bands in xterm's 256 colors around the entries in `used`,
    /// the editor's fills and overlays, so the selection and the copy's flash laid over a band
    /// show on it: the cursor the stronger of the two.
    fn reserve_tree(&mut self, theme: &Theme, mut used: Vec<u8>) {
        let surface = xterm_rgb(fill_index(self.surface)).into();
        self.shown_cursor = reserve_band(
            self.shown_cursor,
            theme.ui.accent,
            surface,
            SHOWN_CURSOR_CONTRAST,
            &mut used,
        );
        self.cursor = reserve_band(
            self.cursor,
            theme.ui.accent,
            surface,
            CURSOR_CONTRAST,
            &mut used,
        );
        if theme::contrast(self.cursor, surface) < theme::contrast(self.shown_cursor, surface) {
            std::mem::swap(&mut self.cursor, &mut self.shown_cursor);
        }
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

    /// Text on the solid `fill`, such as the hunk pill's: the theme's background or its text,
    /// whichever reads better there, made lighter or darker until it reads at 4.5:1, in the
    /// colors a terminal of 256 shows them in for an indexed palette.
    #[must_use]
    pub fn ink_on(&self, fill: Hsla) -> Hsla {
        let indexed = self.indexed;
        let shown = move |color: Hsla| -> Hsla {
            if indexed {
                xterm_rgb(fill_index(color)).into()
            } else {
                color
            }
        };
        let ink = if theme::contrast(shown(self.background), shown(fill))
            >= theme::contrast(shown(self.text), shown(fill))
        {
            self.background
        } else {
            self.text
        };
        lift(ink, fill, theme::CODE, shown)
    }

    /// A files tree ink on the opaque `behind`: `color` where it reads at 3:1 there, and
    /// otherwise made lighter or darker toward the theme's text a step at a time until it
    /// does, so on a band it also reads on the selection laid over it, which text reads on;
    /// as [`Self::legible`] makes it where that side never reaches the floor.
    ///
    /// In a terminal of 256 colors it is the nearest xterm entry to that ink that reads at
    /// 3:1 on `behind` as the terminal shows it, on the same side of `behind`, lighter or
    /// darker, and in `color`'s hue where it has one ([`nearest_in_hue`]): the nearest entry
    /// to the ink can fall just below the floor, and the terminal would then step it to a
    /// gray or white.
    #[must_use]
    pub fn tree_ink(&self, color: Hsla, behind: Hsla) -> Hsla {
        let ink = self.lifted_ink(color, behind);
        if !self.indexed {
            return ink;
        }
        let lighter = ink.lightness() >= behind.lightness();
        let behind: Hsla = xterm_rgb(fill_index(behind)).into();
        let reads = |shown: Oklab| {
            (shown.l >= behind.lightness()) == lighter
                && reads_legibly(shown.to_rgb().into(), behind)
        };
        nearest_in_hue(ink, color, &[], reads).map_or(ink, |index| xterm_rgb(index).into())
    }

    /// [`Self::tree_ink`] in 24-bit color.
    fn lifted_ink(&self, color: Hsla, behind: Hsla) -> Hsla {
        let reads = |ink: Hsla| reads_legibly(ink, behind);
        if reads(color) {
            return color;
        }
        let toward = if self.text.lightness() >= behind.lightness() {
            STEP
        } else {
            -STEP
        };
        let mut ink = color;
        for _ in 0..READABLE_STEPS {
            ink = ink.with_lightness(ink.lightness() + toward);
            if reads(ink) {
                return ink;
            }
        }
        self.legible(color, behind)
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
        self.step(hue, line, MARK_STEPS)
    }

    /// The selection or copy flash over a marked word or find match.
    #[must_use]
    pub(super) fn marked_selection(&self, flashing: bool) -> Hsla {
        if flashing {
            self.copied_mark
        } else {
            self.selection_mark
        }
    }

    /// A mark distinct from its row's fill, the other mark if present, and selection fills.
    #[must_use]
    pub(super) fn distinct_mark(&self, fill: Hsla, behind: Hsla, other: Option<Hsla>) -> Hsla {
        if !self.indexed {
            return fill;
        }
        let behind = fill_index(behind);
        let selected = fill_index(self.selection_mark);
        let flashed = fill_index(self.copied_mark);
        let beside = [
            behind,
            other.map_or(behind, fill_index),
            fill_index(self.selection),
            selected,
            fill_index(self.copied),
            flashed,
        ];
        let contrasts = [behind, selected, flashed].map(indexed_lightness);
        let color = fill_bytes(fill);
        visible_index(color, &beside, &contrasts)
            .or_else(|| xterm_except(color, &beside))
            .map_or(fill, |index| xterm_rgb(index).into())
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
    // On the side of `behind` it stands on, lighter or darker, while white or black there
    // reads at the floor, so a light gold on a gray-blue gets lighter rather than brown.
    let lighter = shown(color).lightness() >= behind.lightness();
    let reaches = |end: Hsla| theme::contrast(end, behind) >= floor;
    let up = if lighter {
        reaches(white)
    } else {
        !reaches(black)
    };
    let toward = if up { STEP } else { -STEP };
    let mut color = color;
    for _ in 0..READABLE_STEPS {
        if theme::contrast(shown(color), behind) >= floor - 0.005 {
            break;
        }
        color = color.with_lightness(color.lightness() + toward);
    }
    color
}

/// The least chroma, in Oklab, of a color that shows a hue rather than a gray.
const HUED: f32 = 0.03;

/// How far in hue, in radians, a files tree band or ink in 256 colors may stand from the color
/// it stands for and still read as that color: an eighth of the circle.
const BAND_HUE: f32 = std::f32::consts::FRAC_PI_4;

/// Whether `color` shows the hue of `base`: it shows a hue, within [`BAND_HUE`] of `base`'s.
fn in_hue(color: Oklab, base: Oklab) -> bool {
    let hue = |lab: Oklab| lab.b.atan2(lab.a);
    let apart = (hue(color) - hue(base)).abs();
    let apart = apart.min(std::f32::consts::TAU - apart);
    color.a.hypot(color.b) >= HUED && apart <= BAND_HUE
}

/// Whether the files tree's `ink` reads at 3:1 on the opaque `behind`.
fn reads_legibly(ink: Hsla, behind: Hsla) -> bool {
    theme::contrast(ink, behind) >= theme::LEGIBLE - 0.005
}

/// The nearest xterm entry to `wanted` absent from `used` whose Oklab value `reads`, in the hue
/// of `base` where it has one, since the nearest entry can be a gray or another hue; the
/// nearest that reads where none shows that hue.
fn nearest_in_hue(
    wanted: Hsla,
    base: Hsla,
    used: &[u8],
    reads: impl Fn(Oklab) -> bool,
) -> Option<u8> {
    let base = Oklab::from(base);
    let hued = base.a.hypot(base.b) >= HUED;
    let wanted = fill_bytes(wanted);
    xterm_matching(wanted, used, |shown| {
        reads(shown) && (!hued || in_hue(shown, base))
    })
    .or_else(|| xterm_matching(wanted, used, &reads))
}

/// The xterm entry for the files tree's band `band`, reserved in `used`: the nearest free one
/// that reads at `floor` against the pane `surface` as the terminal shows it, in the hue of
/// `accent` ([`nearest_in_hue`]).
fn reserve_band(band: Hsla, accent: Hsla, surface: Hsla, floor: f32, used: &mut Vec<u8>) -> Hsla {
    let reads = |shown: Oklab| theme::contrast(shown.to_rgb().into(), surface) >= floor;
    let Some(index) = nearest_in_hue(band, accent, used, reads) else {
        return band;
    };
    used.push(index);
    xterm_rgb(index).into()
}

/// `line` moved `share` of the way back to `background` in lightness, its hue kept.
fn back(line: Hsla, background: Hsla, share: f32) -> Hsla {
    let lightness = line.lightness();
    line.with_lightness(lightness + (background.lightness() - lightness) * share)
}

/// The opaque RGB bytes the terminal stores before converting them to xterm colors.
fn fill_bytes(fill: Hsla) -> Rgba {
    let [red, green, blue] = fill.to_rgb().to_bytes();
    rgb(u32::from_be_bytes([0, red, green, blue]))
}

fn fill_index(fill: Hsla) -> u8 {
    xterm(fill_bytes(fill))
}

fn indexed_lightness(index: u8) -> f32 {
    Oklab::from(xterm_rgb(index)).l
}

/// The nearest unreserved fill at least a step from each neighboring lightness.
fn visible_index(color: Rgba, used: &[u8], beside: &[f32]) -> Option<u8> {
    xterm_matching(color, used, |shown| separated(shown.l, beside))
}

fn separated(lightness: f32, beside: &[f32]) -> bool {
    beside
        .iter()
        .all(|&other| (lightness - other).abs() >= STEP)
}

/// Reserves an overlay that stands apart from existing fills.
/// If the palette is crowded, give its closest neighbors priority.
fn reserve_overlay<const N: usize>(
    fill: Hsla,
    used: &mut Vec<u8>,
    neighbors: [Hsla; N],
    surfaces: &[f32],
) -> Hsla {
    let color = fill_bytes(fill);
    let neighbors = neighbors.map(|fill| indexed_lightness(fill_index(fill)));
    let index = xterm_matching(color, used, |shown| {
        separated(shown.l, &neighbors) && separated(shown.l, surfaces)
    })
    .or_else(|| visible_index(color, used, &neighbors));
    if let Some(index) = index {
        used.push(index);
        xterm_rgb(index).into()
    } else {
        reserve_fill(fill, used)
    }
}

/// Reserves the nearest available index and returns the exact RGB color of that entry.
fn reserve_fill(fill: Hsla, used: &mut Vec<u8>) -> Hsla {
    let Some(index) = xterm_except(fill_bytes(fill), used) else {
        return fill;
    };
    used.push(index);
    xterm_rgb(index).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{Oklab, xterm, xterm_rgb};
    use crate::theme::{CODE, LEGIBLE, contrast};

    /// Named fills keep their configured colors when derived fills compete for an index.
    #[test]
    fn indexed_fills_preserve_theme_and_diff_overrides() {
        let (themes, _) = theme::all(None);
        let mut theme = themes
            .into_iter()
            .find(|theme| theme.name == "one-dark")
            .unwrap();
        let initial = Palette::new(&theme, None, None, Background::Bold);
        let removed = Some(0x00ff_ffff);
        let added = Some(0x0028_5538);
        for selection in [
            None,
            Some(initial.moved_line),
            Some(rgb(0x00ff_ffff).into()),
        ] {
            theme.ui.selection = selection;
            let original = Palette::new(&theme, removed, added, Background::Bold);
            let indexed = Palette::indexed(&theme, removed, added, Background::Muted);
            assert_eq!(indexed.removed_line, original.removed_line);
            assert_eq!(indexed.added_line, original.added_line);
            assert_eq!(indexed.quiet_line, original.quiet_line);
            if selection.is_some() {
                assert_eq!(indexed.selection, original.selection);
            }
            assert_ne!(
                fill_index(indexed.moved_line),
                fill_index(indexed.selection)
            );
            let lightness = |fill| indexed_lightness(fill_index(fill));
            for (one, other) in [
                (indexed.selection, indexed.selection_mark),
                (indexed.selection, indexed.copied),
                (indexed.selection_mark, indexed.copied_mark),
                (indexed.copied, indexed.copied_mark),
            ] {
                assert!((lightness(one) - lightness(other)).abs() >= STEP);
            }
        }
    }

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

    /// In every built-in theme, in 24-bit color and in xterm's 256, text on each of a hunk's
    /// solid colors reads at 4.5:1.
    #[test]
    fn ink_reads_on_every_hunk_color() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        let shown = |color: Hsla| -> Hsla { xterm_rgb(fill_index(color)).into() };
        for theme in &themes {
            for palette in [
                Palette::new(theme, None, None, Background::Bold),
                Palette::indexed(theme, None, None, Background::Bold),
            ] {
                for tone in [HunkTone::Open, HunkTone::Approved, HunkTone::Flagged] {
                    let fill = palette.hunk_solid(tone);
                    let ink = palette.ink_on(fill);
                    let ink = if palette.indexed {
                        contrast(shown(ink), shown(fill))
                    } else {
                        contrast(ink, fill)
                    };
                    if ink < CODE - 0.01 {
                        failures.push(format!(
                            "{} {tone:?} indexed {}: {ink:.2}",
                            theme.name, palette.indexed
                        ));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every built-in theme, in 24-bit color and in xterm's 256: the files tree's cursor
    /// reads at 3:1 against the files pane, the shown file's softer band at 2:1, both keep the
    /// accent's hue in 256 colors rather than turning gray or another hue, and a hovered row is
    /// fainter than either, so no other row looks selected.
    #[test]
    fn the_tree_bands_hold_their_floors() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for (mode, palette) in [
                ("24-bit", Palette::new(theme, None, None, Background::Bold)),
                ("256", Palette::indexed(theme, None, None, Background::Bold)),
            ] {
                let surface = if palette.indexed {
                    xterm_rgb(fill_index(palette.surface)).into()
                } else {
                    palette.surface
                };
                let against = |color: Hsla| contrast(color, surface);
                let (cursor, shown) = (against(palette.cursor), against(palette.shown_cursor));
                let hover = against(palette.hover);
                let accent = Oklab::from(theme.ui.accent);
                // Within an eighth of the circle of the accent's hue, measured here on its own.
                let in_accent = |color: Hsla| {
                    let lab = Oklab::from(color);
                    let turn = |lab: Oklab| lab.b.atan2(lab.a).to_degrees();
                    let apart = (turn(lab) - turn(accent)).rem_euclid(360.0);
                    lab.a.hypot(lab.b) >= 0.03 && apart.min(360.0 - apart) <= 45.0
                };
                let gray = palette.indexed
                    && accent.a.hypot(accent.b) >= HUED
                    && !(in_accent(palette.cursor) && in_accent(palette.shown_cursor));
                if cursor < CURSOR_CONTRAST - 0.01
                    || shown < SHOWN_CURSOR_CONTRAST - 0.01
                    || cursor <= shown
                    || hover >= shown
                    || gray
                {
                    failures.push(format!(
                        "{} {mode}: cursor {cursor:.2}, shown {shown:.2}, hover {hover:.2}",
                        theme.name
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every built-in theme, in 24-bit color and in xterm's 256, a files tree ink on either
    /// band reads at 3:1 there in the colors the terminal shows, so its pass leaves it as it
    /// is, and still does on the selection laid over it, as that pass makes text read; in 256
    /// colors a review state's ink keeps its state's hue wherever an entry of that hue reads at
    /// 3:1 on the band's side toward the text, rather than turning white or gray.
    #[test]
    fn tree_inks_read_on_their_band_and_the_selection() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        let quantized = |color: Hsla| -> Hsla { xterm_rgb(fill_index(color)).into() };
        // Within an eighth of the circle of `base`'s hue, measured here on its own.
        let in_family = |color: Hsla, base: Hsla| {
            let chroma = |color: Hsla| Oklab::from(color).chroma();
            chroma(color) >= 0.03 && turn(color, base) <= 45.0
        };
        for theme in &themes {
            for palette in [
                Palette::new(theme, None, None, Background::Bold),
                Palette::indexed(theme, None, None, Background::Bold),
            ] {
                let mode = if palette.indexed { "256" } else { "24-bit" };
                let shown = |color: Hsla| {
                    if palette.indexed {
                        quantized(color)
                    } else {
                        color
                    }
                };
                let editor = palette.background;
                for band in [palette.cursor, palette.shown_cursor] {
                    let toward_text = palette.text.lightness() >= band.lightness();
                    let readable_in_hue = |base: Hsla| {
                        (16..=255).any(|index| {
                            let entry: Hsla = xterm_rgb(index).into();
                            (entry.lightness() >= band.lightness()) == toward_text
                                && contrast(entry, band) >= LEGIBLE
                                && in_family(entry, base)
                        })
                    };
                    for color in [
                        palette.open,
                        palette.partial,
                        palette.accepted,
                        palette.flagged,
                        palette.changed,
                        palette.text,
                        palette.kind_modified,
                    ] {
                        let ink = palette.tree_ink(color, band);
                        let on_band = shown(ink);
                        let selected = readable(ink, palette.selection, editor, shown);
                        let (band_reads, selection_reads) = (
                            contrast(on_band, shown(band)),
                            contrast(shown(selected), shown(palette.selection)),
                        );
                        if band_reads < LEGIBLE - 0.01 || selection_reads < LEGIBLE - 0.01 {
                            failures.push(format!(
                                "{} {mode}: band {band_reads:.2}, selection {selection_reads:.2}",
                                theme.name
                            ));
                        }
                        if palette.indexed
                            && Oklab::from(color).chroma() >= HUED
                            && !in_family(on_band, color)
                            && readable_in_hue(color)
                        {
                            failures.push(format!(
                                "{} {mode}: {color:?} shows as {on_band:?} on {band:?}",
                                theme.name
                            ));
                        }
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every built-in theme and diff style in xterm's 256 colors, the editor's overlays, the
    /// selection, the copy's flash and the marks under them, take the entries they take with no
    /// files tree, and the tree's bands take none of them, so an overlay laid over a band shows
    /// on it.
    #[test]
    fn indexed_overlays_ignore_the_tree_bands() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for background in [Background::None, Background::Muted, Background::Bold] {
                let palette = Palette::indexed(theme, None, None, background);
                // As `Palette::indexed` draws the soft style: with the bold style's fills.
                let shown = match background {
                    Background::Muted => Background::Bold,
                    background => background,
                };
                let mut editor = Palette {
                    indexed: true,
                    ..Palette::new(theme, None, None, shown)
                };
                let _ = editor.reserve_editor(theme);
                let overlays = |palette: &Palette| {
                    [
                        palette.selection,
                        palette.selection_mark,
                        palette.copied,
                        palette.copied_mark,
                    ]
                };
                if overlays(&palette) != overlays(&editor) {
                    failures.push(format!("{} {background:?}: overlays moved", theme.name));
                }
                let overlays = overlays(&palette).map(fill_index);
                for band in [palette.cursor, palette.shown_cursor] {
                    if overlays.contains(&fill_index(band)) {
                        failures.push(format!(
                            "{} {background:?}: band {band:?} is an overlay's entry",
                            theme.name
                        ));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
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
                for (overlay, marked) in [
                    (selection, palette.marked_selection(false)),
                    (flash, palette.marked_selection(true)),
                ] {
                    check("under an overlay", distance(marked, overlay), 3.0);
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

    /// [`readable`] takes a color further on its own side of what it stands on when that side
    /// can read: nordfox's gold on its flash gets lighter, not brown.
    #[test]
    fn readable_colors_keep_their_side() {
        let gold: Hsla = rgb(0x00f7_c863).into();
        let flash: Hsla = rgb(0x0062_7c95).into();
        let editor: Hsla = rgb(0x002e_3440).into();
        let read = readable(gold, flash, editor, |color| color);
        assert!(read.lightness() > gold.lightness(), "{read:?}");
        assert!(contrast(read, flash) >= LEGIBLE - 0.01, "{read:?}");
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
