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

/// The contrast the files tree's cursor holds against the files pane on a light theme, a pale
/// gray: a clear but gentle step, since a band as dark as [`CURSOR_CONTRAST`] would be a heavy
/// slate behind the names' dark inks, and the accent bar and the bold name mark the row; pale
/// enough that the selection and the flash, light blues, show on it at [`OVERLAY_CONTRAST`].
const LIGHT_CURSOR_CONTRAST: f32 = 1.25;

/// The contrast the shown file's band holds against the files pane on a light theme, softer
/// than [`LIGHT_CURSOR_CONTRAST`].
const LIGHT_SHOWN_CURSOR_CONTRAST: f32 = 1.15;

/// The least contrast the shown file's band holds against the files pane in xterm's 256 colors,
/// where its gray, and the cursor's two ramp steps beyond it, may give up
/// [`SHOWN_CURSOR_CONTRAST`] and [`CURSOR_CONTRAST`] so the review states' inks keep their
/// hues and the selection and the flash show on them: with the bar and the bold name still
/// marking the row.
const INDEXED_SHOWN_CURSOR_CONTRAST: f32 = 1.4;

/// The contrast a files tree band in xterm's 256 colors holds against the selection and the
/// copy's flash where a gray allows it, so either shows laid over the band.
const OVERLAY_CONTRAST: f32 = 1.3;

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
    /// The files tree's cursor: the accent at 3:1 against the files pane, on a light theme a
    /// pale gray a gentle step darker than the pane.
    pub cursor: Hsla,
    /// The files tree's row of the shown file while the tree lacks the keys: the accent at 2:1
    /// against the files pane, on a light theme a paler gray than the cursor's.
    pub shown_cursor: Hsla,
    /// A files tree row under the pointer: the files pane a step toward the text, on a light
    /// theme halfway to the shown file's pale band, fainter than either of the tree's bands.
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
    /// The review states' inks on the files tree's cursor in xterm's 256 colors, chosen
    /// together ([`Self::progress_ink`]).
    cursor_inks: Option<BandInks>,
    /// The review states' inks on the shown file's band, likewise.
    shown_inks: Option<BandInks>,
}

/// The review states' inks on one of the files tree's bands in xterm's 256 colors, a file's
/// and a folder's, chosen in [`INK_ORDER`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BandInks {
    files: [(Progress, Hsla); 5],
    folders: [(Progress, Hsla); 5],
}

impl BandInks {
    /// The ink of a file's or `folder`'s name in review state `progress`.
    fn get(&self, progress: Progress, folder: bool) -> Option<Hsla> {
        let inks = if folder { &self.folders } else { &self.files };
        inks.iter()
            .find(|(state, _)| *state == progress)
            .map(|&(_, ink)| ink)
    }
}

/// The order the review states' inks on a band are chosen in 256 colors, each skipping the
/// entries those before it took: the open state, the theme's text, keeps its own, then the
/// states that ask the most of the reviewer.
const INK_ORDER: [Progress; 5] = [
    Progress::Open,
    Progress::Flagged,
    Progress::Changed,
    Progress::Partial,
    Progress::Done,
];

/// How much of its review state's color a folder's name takes over what it stands on: a little
/// quieter than a file's.
const FOLDER_SHARE: f32 = 0.8;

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
        // The tree's bands: on a dark theme the accent a step from the files pane, lifted until
        // it reads at its floor against the pane; on a light one a pale gray a gentle step
        // darker than the pane, so the names on it keep their colors.
        let band = |floor: f32, light_floor: f32| {
            if light {
                pale_gray(theme.ui.panel, light_floor)
            } else {
                let start = step(theme.ui.accent, theme.ui.panel, 1.0);
                lift(start, theme.ui.panel, floor, |color| color)
            }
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
            cursor: band(CURSOR_CONTRAST, LIGHT_CURSOR_CONTRAST),
            shown_cursor: band(SHOWN_CURSOR_CONTRAST, LIGHT_SHOWN_CURSOR_CONTRAST),
            hover: if light {
                theme::mix(
                    theme.ui.panel,
                    band(SHOWN_CURSOR_CONTRAST, LIGHT_SHOWN_CURSOR_CONTRAST),
                    0.5,
                )
            } else {
                step(theme.ui.panel, theme.ui.panel, 1.0)
            },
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
            cursor_inks: None,
            shown_inks: None,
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
        if palette.light {
            palette.reserve_pale_bands();
            palette.reserve_editor(theme);
        } else {
            palette.reserve_editor(theme);
            palette.reserve_tree();
        }
        palette.cursor_inks = Some(palette.band_inks(palette.cursor));
        palette.shown_inks = Some(palette.band_inks(palette.shown_cursor));
        palette
    }

    /// Reserves the editor's derived fills in xterm's 256 colors: its lines, then its
    /// overlays apart from every fill the editor shows beside them, as they are with no files
    /// tree on a dark theme. On a light theme, whose pale tree bands come first
    /// ([`Self::reserve_pale_bands`]), the selection and the flash also stand at
    /// [`OVERLAY_CONTRAST`] from both bands and the flash from the selection, so either shows
    /// laid over a band.
    fn reserve_editor(&mut self, theme: &Theme) {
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
        let bands = if self.light {
            used.extend([self.cursor, self.shown_cursor].map(fill_index));
            vec![self.cursor, self.shown_cursor]
        } else {
            Vec::new()
        };
        if theme.ui.selection.is_none() {
            self.selection = reserve_overlay(
                self.selection,
                &mut used,
                [self.background],
                &surfaces,
                Some(&bands),
            );
        }
        let beside: Vec<Hsla> = if self.light {
            bands.iter().copied().chain([self.selection]).collect()
        } else {
            Vec::new()
        };
        self.copied = reserve_overlay(
            self.copied,
            &mut used,
            [self.selection],
            &surfaces,
            Some(&beside),
        );
        self.selection_mark =
            reserve_overlay(self.selection_mark, &mut used, [self.selection], &[], None);
        self.copied_mark = reserve_overlay(
            self.copied_mark,
            &mut used,
            [self.copied, self.selection_mark],
            &[],
            None,
        );
    }

    /// Reserves a dark theme's files tree bands in xterm's 256 colors, after the editor's, each a
    /// gray ([`Self::tree_gray`]): the cursor, then the shown file's band softer than it, nearer
    /// the pane, and two steps of the gray ramp from it.
    fn reserve_tree(&mut self) {
        let cursor = self.tree_gray(self.cursor, None);
        self.shown_cursor = self.tree_gray(self.shown_cursor, Some(cursor));
        self.cursor = cursor;
    }

    /// Reserves a light theme's files tree bands in xterm's 256 colors, before the editor's
    /// overlays, which then show on them. The cursor is a gray nearer the pane than the
    /// theme's text with room for the shown file's band paler than it ([`paler_gray`]);
    /// of those where every review state's ink keeps its hue and flagged's and changed's stand
    /// [`APART_HUE`] apart, as on a pale gray, it is the one nearest the theme's own band in
    /// Oklab lightness, else the palest of those where the most of that holds
    /// ([`Self::inks_kept`]). The shown file's band is the paler gray under it.
    fn reserve_pale_bands(&mut self) {
        let surface: Hsla = xterm_rgb(fill_index(self.surface)).into();
        let text = self.text.lightness();
        let wanted = Oklab::from(fill_bytes(self.cursor)).l;
        let candidates: Vec<(Hsla, Hsla, usize)> = CUBE_GRAYS
            .into_iter()
            .chain(232..=255)
            .map(|index| -> Hsla { xterm_rgb(index).into() })
            .filter(|gray| gray.lightness() < surface.lightness() && gray.lightness() > text)
            .filter_map(|gray| Some((gray, paler_gray(gray, surface)?, self.inks_kept(gray))))
            .collect();
        let most = candidates.iter().map(|&(_, _, kept)| kept).max();
        let all = self.inks_possible();
        let off = |gray: Hsla| (gray.lightness() - wanted).abs();
        let chosen = if most == Some(all) {
            candidates
                .iter()
                .filter(|&&(_, _, kept)| kept == all)
                .min_by(|one, other| off(one.0).total_cmp(&off(other.0)))
        } else {
            candidates
                .iter()
                .filter(|&&(_, _, kept)| Some(kept) == most)
                .max_by(|one, other| one.0.lightness().total_cmp(&other.0.lightness()))
        };
        if let Some(&(cursor, shown, _)) = chosen {
            self.cursor = cursor;
            self.shown_cursor = shown;
        }
    }

    /// How much of what a band owes the review states' inks holds on `band` in 256 colors: one
    /// for each state with a hue whose file ink keeps it, and one where flagged's and changed's
    /// inks stand [`APART_HUE`] apart, as their colors do.
    fn inks_kept(&self, band: Hsla) -> usize {
        let inks = self.band_inks(band).files;
        let ink = |progress| {
            inks.iter()
                .find(|&&(state, _)| state == progress)
                .map(|&(_, ink)| ink)
        };
        let kept = inks
            .iter()
            .filter(|&&(progress, ink)| {
                let base = Oklab::from(self.progress(progress));
                base.chroma() >= HUED && in_hue(ink.into(), base)
            })
            .count();
        let apart = match (ink(Progress::Flagged), ink(Progress::Changed)) {
            (Some(flagged), Some(changed)) if self.flagged_and_changed_apart() => {
                !within_hue(flagged.into(), changed.into(), APART_HUE)
            }
            _ => false,
        };
        kept + usize::from(apart)
    }

    /// The most [`Self::inks_kept`] can count.
    fn inks_possible(&self) -> usize {
        let hued = INK_ORDER
            .iter()
            .filter(|&&progress| Oklab::from(self.progress(progress)).chroma() >= HUED)
            .count();
        hued + usize::from(self.flagged_and_changed_apart())
    }

    /// Whether flagged's and changed's colors stand [`APART_HUE`] apart, so their inks should.
    fn flagged_and_changed_apart(&self) -> bool {
        !within_hue(self.flagged.into(), self.changed.into(), APART_HUE)
    }

    /// The xterm gray for the files tree's band `band`, since the names on a band carry the
    /// review states' colors and a colored band competes with them. It may take a gray that
    /// is not the selection's or the copy flash's entry and lies between the files pane and the
    /// theme's text in lightness: the cursor one that leaves room for the shown file's band, and
    /// the shown file's band one that reads at [`INDEXED_SHOWN_CURSOR_CONTRAST`] against the pane
    /// as the terminal shows it, softer than the `cursor` and two steps of the gray ramp from it. Of those it is the
    /// one nearest `band` in Oklab lightness among the grays where the most review states' inks
    /// keep their hues ([`Self::inked_states`]), as a light theme's band lightened toward its
    /// pane is where a mid gray leaves its yellow none, and of those the grays at
    /// [`OVERLAY_CONTRAST`] from the selection and the flash, so either shows laid over it,
    /// wherever such grays are; `band` where it may take no gray.
    fn tree_gray(&self, band: Hsla, cursor: Option<Hsla>) -> Hsla {
        let surface: Hsla = xterm_rgb(fill_index(self.surface)).into();
        let pane = theme::luminance(surface);
        let overlays = [self.selection, self.copied];
        let taken = overlays.map(fill_index);
        let against = |gray: Hsla| theme::luminance_contrast(theme::luminance(gray), pane);
        let text = self.text.lightness();
        let level = |gray: Hsla| gray.to_rgb().to_bytes()[0];
        let grays = || {
            CUBE_GRAYS
                .into_iter()
                .chain(232..=255)
                .filter(|index| !taken.contains(index))
                .map(|index| -> Hsla { xterm_rgb(index).into() })
                .filter(move |&gray| {
                    (gray.lightness() - surface.lightness()) * (text - gray.lightness()) > 0.0
                })
        };
        // The shown file's band under `cursor`: softer than it, two ramp steps toward the pane.
        let under = |cursor: Hsla, gray: Hsla| {
            against(gray) >= INDEXED_SHOWN_CURSOR_CONTRAST - 0.005
                && against(gray) < against(cursor)
                && level(gray).abs_diff(level(cursor)) >= 2 * RAMP_STEP
        };
        let may = grays().filter(|&gray| {
            cursor.map_or_else(
                || grays().any(|shown| under(gray, shown)),
                |cursor| under(cursor, gray),
            )
        });
        let shows = |gray: Hsla| {
            overlays
                .iter()
                .all(|&overlay| theme::contrast(gray, overlay) >= OVERLAY_CONTRAST - 0.005)
        };
        let prefers = |gray: Hsla| (self.inked_states(gray), shows(gray));
        let wanted = Oklab::from(fill_bytes(band)).l;
        let off = |gray: Hsla| (gray.lightness() - wanted).abs();
        may.into_iter()
            .max_by(|&one, &other| {
                prefers(one)
                    .cmp(&prefers(other))
                    .then(off(other).total_cmp(&off(one)))
            })
            .unwrap_or(band)
    }

    /// How many review states with a hue have an xterm entry in their hue to ink a name on
    /// `band` with ([`Self::ink_reads`]).
    fn inked_states(&self, band: Hsla) -> usize {
        INK_ORDER
            .iter()
            .filter(|&&progress| {
                let reads = self.ink_reads(band, self.ink_floor(progress));
                let base = Oklab::from(self.progress(progress));
                base.chroma() >= HUED
                    && xterm_matching(base.to_rgb(), &[], |shown| {
                        reads(shown) && in_hue(shown, base)
                    })
                    .is_some()
            })
            .count()
    }

    /// The review states' inks on `band` in 256 colors, a file's and a folder's, each the
    /// nearest entry to its ink in 24-bit color that [`Self::ink_reads`] there, in its state's
    /// hue where it has one, chosen in [`INK_ORDER`] so a state skips the entries the states
    /// before it took while another in its hue is free.
    fn band_inks(&self, band: Hsla) -> BandInks {
        let inks = |share: f32| {
            let mut taken: Vec<(Hsla, Hsla)> = Vec::new();
            INK_ORDER.map(|progress| {
                let color = self.progress(progress);
                let opaque = super::composite(band.to_rgb(), color.alpha(share)).into();
                let entries: Vec<u8> = taken.iter().map(|&(_, ink)| fill_index(ink)).collect();
                // The hues of the states before it whose colors stand apart from its own.
                let away: Vec<Oklab> = taken
                    .iter()
                    .filter(|&&(other, _)| !within_hue(other.into(), color.into(), APART_HUE))
                    .map(|&(_, ink)| Oklab::from(ink))
                    .filter(|ink| ink.chroma() >= HUED)
                    .collect();
                let floor = self.ink_floor(progress);
                let ink = self.lifted_ink(opaque, band, floor);
                let ink = self.indexed_ink(color, ink, band, floor, &entries, &away);
                taken.push((color, ink));
                (progress, ink)
            })
        };
        BandInks {
            files: inks(1.0),
            folders: inks(FOLDER_SHARE),
        }
    }

    /// The contrast a review state's ink holds on what it stands on, 3:1, and on a light theme,
    /// whose pale bands give text room, 4.5:1 for an open name, the theme's text, as text reads.
    fn ink_floor(&self, progress: Progress) -> f32 {
        if self.light && progress == Progress::Open {
            theme::CODE
        } else {
            theme::LEGIBLE
        }
    }

    /// Whether an xterm entry can ink a files tree name on the opaque `behind` in 256 colors:
    /// it reads at `floor` there as the terminal shows it, on the side of it toward the theme's
    /// text, so it reads on the selection and the flash laid over a band too.
    fn ink_reads(&self, behind: Hsla, floor: f32) -> impl Fn(Oklab) -> bool {
        let behind: Hsla = xterm_rgb(fill_index(behind)).into();
        let lighter = self.text.lightness() >= behind.lightness();
        let (lightness, luminance) = (behind.lightness(), theme::luminance(behind));
        move |shown: Oklab| {
            (shown.l >= lightness) == lighter
                && theme::luminance_contrast(shown.luminance(), luminance) >= floor - 0.005
        }
    }

    /// The xterm entry inking `ink`, made from `base`, on the opaque `behind`: the nearest that
    /// [`Self::ink_reads`] there, in the hue of `base` where it has one, and else a gray, never
    /// another hue while a gray reads, preferring one absent from `taken` and [`APART_HUE`] from
    /// the hues `away`, the inks of states whose colors stand apart; where entries within
    /// [`CLOSE_HUE`] read, the nearest of them with hue weighed double ([`closest_hue`]), so the
    /// states' inks stand as far apart in hue as their colors; `ink` where none reads.
    fn indexed_ink(
        &self,
        base: Hsla,
        ink: Hsla,
        behind: Hsla,
        floor: f32,
        taken: &[u8],
        away: &[Oklab],
    ) -> Hsla {
        let reads = self.ink_reads(behind, floor);
        let gray = |shown: Oklab| shown.chroma() < HUED && reads(shown);
        let wanted = fill_bytes(ink);
        let lab = Oklab::from(base);
        let close = |shown: Oklab| reads(shown) && within_hue(shown, lab, CLOSE_HUE);
        let apart = |shown: Oklab| {
            away.iter()
                .all(|&other| !within_hue(shown, other, APART_HUE))
        };
        let hued = lab.chroma() >= HUED;
        let target = Oklab::from(wanted);
        // In its hue, first apart from the states before it, then free of their entries, then
        // shared.
        let in_hue = |taken: &[u8], keep: &dyn Fn(Oklab) -> bool| {
            hued.then(|| closest_hue(target, taken, |shown| close(shown) && keep(shown)))
                .flatten()
                .or_else(|| in_hue_matching(ink, base, taken, |shown| reads(shown) && keep(shown)))
        };
        in_hue(taken, &apart)
            .or_else(|| in_hue(taken, &|_| true))
            .or_else(|| in_hue(&[], &|_| true))
            .or_else(|| xterm_matching(wanted, taken, gray))
            .or_else(|| xterm_matching(wanted, &[], gray))
            .or_else(|| xterm_matching(wanted, &[], &reads))
            .map_or(ink, |index| xterm_rgb(index).into())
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
    /// 3:1 on `behind` as the terminal shows it, on its side toward the theme's text, and in
    /// `color`'s hue where it has one: the nearest entry to the ink can fall just below the
    /// floor, and the terminal would then step it to a gray or white.
    #[must_use]
    pub fn tree_ink(&self, color: Hsla, behind: Hsla) -> Hsla {
        let ink = self.lifted_ink(color, behind, theme::LEGIBLE);
        if self.indexed {
            self.indexed_ink(color, ink, behind, theme::LEGIBLE, &[], &[])
        } else {
            ink
        }
    }

    /// The ink of the name of a file, or a `folder`'s a little quieter, in review state
    /// `progress`, on a files tree row with the opaque fill `band` or on the files pane:
    /// [`Self::tree_ink`] of its state's color, reading at [`Self::ink_floor`], and on one of the
    /// tree's bands in 256 colors
    /// the entry chosen with the other states' inks, so states the theme tells apart stay
    /// apart where xterm has the entries.
    #[must_use]
    pub fn progress_ink(&self, progress: Progress, folder: bool, band: Option<Hsla>) -> Hsla {
        let inks = match band {
            Some(band) if band == self.cursor => self.cursor_inks,
            Some(band) if band == self.shown_cursor => self.shown_inks,
            _ => None,
        };
        if let Some(ink) = inks.and_then(|inks| inks.get(progress, folder)) {
            return ink;
        }
        let color = self.progress(progress);
        let share = if folder { FOLDER_SHARE } else { 1.0 };
        let behind: Hsla = band
            .map_or(self.surface.to_rgb(), |band| {
                super::composite(self.surface.to_rgb(), band)
            })
            .into();
        let opaque = super::composite(behind.to_rgb(), color.alpha(share)).into();
        let floor = self.ink_floor(progress);
        let ink = self.lifted_ink(opaque, behind, floor);
        if self.indexed {
            self.indexed_ink(color, ink, behind, floor, &[], &[])
        } else {
            ink
        }
    }

    /// [`Self::tree_ink`] in 24-bit color, reading at `floor`.
    fn lifted_ink(&self, color: Hsla, behind: Hsla, floor: f32) -> Hsla {
        let reads = |ink: Hsla| theme::contrast(ink, behind) >= floor - 0.005;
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
        lift(color, behind, floor, |color| color)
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

/// How far in hue, in radians, a files tree ink or an overlay in 256 colors may stand from its
/// color and still read as that color: an eighth of the circle.
const SAME_HUE: f32 = std::f32::consts::FRAC_PI_4;

/// How much more chroma, in Oklab, an overlay in 256 colors may show than in 24-bit color: a
/// little, so a soft blue selection does not turn a vivid one.
const CALM_CHROMA: f32 = 0.02;

/// How far in hue, in radians, an overlay's entry in 256 colors may turn for a [`STEP`] nearer
/// in lightness: hue comes first.
const HUE_PER_STEP: f32 = std::f32::consts::PI / 36.0;

/// How far apart in hue, in radians, two review states' inks in 256 colors stand where their
/// colors do, such as flagged's red and changed's orange.
const APART_HUE: f32 = std::f32::consts::PI / 9.0;

/// How far in hue, in radians, a files tree ink in 256 colors stands from its color where an
/// entry that near reads: a twelfth of the circle, so a green does not turn khaki beside a
/// yellow while a green reads.
const CLOSE_HUE: f32 = std::f32::consts::FRAC_PI_6;

/// Whether `color` shows the hue of `base`: it shows a hue, within [`SAME_HUE`] of `base`'s.
fn in_hue(color: Oklab, base: Oklab) -> bool {
    within_hue(color, base, SAME_HUE)
}

/// Whether `color` shows a hue within `turn` radians of `base`'s.
fn within_hue(color: Oklab, base: Oklab, turn: f32) -> bool {
    let hue = |lab: Oklab| lab.b.atan2(lab.a);
    let apart = (hue(color) - hue(base)).abs();
    let apart = apart.min(std::f32::consts::TAU - apart);
    color.a.hypot(color.b) >= HUED && apart <= turn
}

/// The xterm entry absent from `used` that `accepts` nearest to `wanted` in Oklab with its
/// difference in hue counted twice, so of entries as near it takes the one of `wanted`'s hue.
fn closest_hue(wanted: Oklab, used: &[u8], accepts: impl Fn(Oklab) -> bool) -> Option<u8> {
    let distance = |lab: Oklab| {
        let (chroma, wanted_chroma) = (lab.chroma(), wanted.chroma());
        let turn = lab.b.atan2(lab.a) - wanted.b.atan2(wanted.a);
        let hue = 2.0 * (chroma * wanted_chroma).sqrt() * (turn / 2.0).sin();
        (lab.l - wanted.l).powi(2) + (chroma - wanted_chroma).powi(2) + 4.0 * hue.powi(2)
    };
    (16..=255)
        .filter(|index| !used.contains(index))
        .map(|index| (index, Oklab::from(xterm_rgb(index))))
        .filter(|&(_, lab)| accepts(lab))
        .min_by(|&(_, one), &(_, other)| distance(one).total_cmp(&distance(other)))
        .map(|(index, _)| index)
}

/// The nearest xterm entry to `wanted` absent from `used` whose Oklab value `reads`, in the hue
/// of `base` where it has one.
fn in_hue_matching(
    wanted: Hsla,
    base: Hsla,
    used: &[u8],
    reads: impl Fn(Oklab) -> bool,
) -> Option<u8> {
    let base = Oklab::from(base);
    let hued = base.chroma() >= HUED;
    xterm_matching(fill_bytes(wanted), used, |shown| {
        reads(shown) && (!hued || in_hue(shown, base))
    })
}

/// The grays of xterm's color cube, from black to white; the gray ramp, 232 to 255, holds the
/// rest.
const CUBE_GRAYS: [u8; 6] = [16, 59, 102, 145, 188, 231];

/// How far apart the gray ramp's entries lie, in sRGB levels.
const RAMP_STEP: u8 = 10;

/// The shown file's band under a light theme's cursor `cursor` in 256 colors: the darkest
/// gray two steps of the gray ramp paler than it and a step darker than the pane `surface`.
fn paler_gray(cursor: Hsla, surface: Hsla) -> Option<Hsla> {
    let level = |gray: Hsla| u16::from(gray.to_rgb().to_bytes()[0]);
    let step = u16::from(RAMP_STEP);
    CUBE_GRAYS
        .into_iter()
        .chain(232..=255)
        .map(|index| -> Hsla { xterm_rgb(index).into() })
        .filter(|&gray| {
            level(gray) >= level(cursor) + 2 * step && level(surface) >= level(gray) + step
        })
        .min_by_key(|&gray| level(gray))
}

/// The neutral gray darker than the light `pane` that reads at `contrast` against it.
fn pale_gray(pane: Hsla, contrast: f32) -> Hsla {
    let luminance = (theme::luminance(pane) + 0.05) / contrast - 0.05;
    // A gray's Oklab lightness is the cube root of its luminance.
    Oklab {
        l: luminance.max(0.0).cbrt(),
        a: 0.0,
        b: 0.0,
    }
    .to_rgb()
    .into()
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

/// Reserves an overlay that stands apart from existing fills, and at [`OVERLAY_CONTRAST`] from
/// the fills it `shows_on`, keeping to its 24-bit color ([`calm`]) where that leaves it apart:
/// the selection and the flash, which have `shows_on`, nearest in hue ([`calm_overlay`]), the
/// marks under them the nearest such entry.
/// If the palette is crowded, give its closest neighbors priority.
fn reserve_overlay<const N: usize>(
    fill: Hsla,
    used: &mut Vec<u8>,
    neighbors: [Hsla; N],
    surfaces: &[f32],
    shows_on: Option<&[Hsla]>,
) -> Hsla {
    let color = fill_bytes(fill);
    let base = Oklab::from(color);
    let by_hue = shows_on.is_some();
    let shows_on = shows_on.unwrap_or_default();
    let neighbors = neighbors.map(|fill| indexed_lightness(fill_index(fill)));
    let shows = |shown: Oklab| {
        let shown: Hsla = shown.to_rgb().into();
        shows_on
            .iter()
            .all(|&fill| theme::contrast(shown, fill) >= OVERLAY_CONTRAST - 0.005)
    };
    let floors = |shown: Oklab| {
        separated(shown.l, &neighbors) && separated(shown.l, surfaces) && shows(shown)
    };
    let keeping = |accepts: &dyn Fn(Oklab) -> bool| {
        if by_hue {
            calm_overlay(base, used, accepts)
        } else {
            xterm_matching(color, used, |shown| calm(shown, base) && accepts(shown))
        }
    };
    let index = keeping(&floors)
        .or_else(|| xterm_matching(color, used, floors))
        .or_else(|| keeping(&|shown| separated(shown.l, &neighbors)))
        .or_else(|| visible_index(color, used, &neighbors));
    if let Some(index) = index {
        used.push(index);
        xterm_rgb(index).into()
    } else {
        reserve_fill(fill, used)
    }
}

/// Whether an overlay's entry `shown` keeps to `base`, its 24-bit color: within [`SAME_HUE`] of
/// its hue or a gray, with at most [`CALM_CHROMA`] more chroma, so a soft blue selection does
/// not turn a vivid teal.
fn calm(shown: Oklab, base: Oklab) -> bool {
    shown.chroma() <= base.chroma() + CALM_CHROMA && (shown.chroma() < HUED || in_hue(shown, base))
}

/// The entry for the selection or the flash of 24-bit color `base` absent from `used` that
/// `accepts` and keeps to `base` ([`calm`]): the nearest in hue first, five degrees of it
/// weighed as a [`STEP`] of lightness, then in lightness, a gray counted as far in hue as
/// [`SAME_HUE`].
fn calm_overlay(base: Oklab, used: &[u8], accepts: impl Fn(Oklab) -> bool) -> Option<u8> {
    let hue = |lab: Oklab| lab.b.atan2(lab.a);
    let score = |lab: Oklab| {
        let turn = if lab.chroma() < HUED {
            SAME_HUE
        } else {
            let apart = (hue(lab) - hue(base)).abs();
            apart.min(std::f32::consts::TAU - apart)
        };
        turn / HUE_PER_STEP + (lab.l - base.l).abs() / STEP
    };
    (16..=255)
        .filter(|index| !used.contains(index))
        .map(|index| (index, Oklab::from(xterm_rgb(index))))
        .filter(|&(_, lab)| calm(lab, base) && accepts(lab))
        .min_by(|&(_, one), &(_, other)| score(one).total_cmp(&score(other)))
        .map(|(index, _)| index)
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

    /// In every built-in theme and diff style, in 24-bit color and in xterm's 256: on a dark
    /// theme the files tree's cursor reads at 3:1 against the files pane as the terminal shows
    /// it and the shown file's band at 2:1, in 256 colors both at 1.4:1; on a light theme both
    /// are pale neutral grays, at 1.25:1 and 1.15:1 in 24-bit color, the shown file's band a
    /// ramp step from the pane in 256 colors, an open name reads on both at 4.5:1, and the
    /// selection and the flash show on both at 1.3:1. The shown file's band is softer than the cursor, nearer the pane, in 256 colors
    /// two steps of the gray ramp from it, and in 24-bit color a hovered row is fainter than
    /// either, so no other row looks selected.
    #[test]
    fn the_tree_bands_hold_their_floors() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for background in BACKGROUNDS {
                for palette in [
                    Palette::new(theme, None, None, background),
                    Palette::indexed(theme, None, None, background),
                ] {
                    let mode = if palette.indexed { "256" } else { "24-bit" };
                    let surface: Hsla = if palette.indexed {
                        xterm_rgb(fill_index(palette.surface)).into()
                    } else {
                        palette.surface
                    };
                    let against = |color: Hsla| contrast(color, surface);
                    let (cursor, shown) = (against(palette.cursor), against(palette.shown_cursor));
                    let hover = against(palette.hover);
                    let level = |band: Hsla| band.to_rgb().to_bytes()[0];
                    let mut fail = |what: &str| {
                        failures.push(format!(
                            "{} {background:?} {mode}: {what}: cursor {cursor:.2}, shown \
                             {shown:.2}, hover {hover:.2}",
                            theme.name
                        ));
                    };
                    let floors = match (palette.light, palette.indexed) {
                        (false, false) => Some((CURSOR_CONTRAST, SHOWN_CURSOR_CONTRAST)),
                        (false, true) => {
                            Some((INDEXED_SHOWN_CURSOR_CONTRAST, INDEXED_SHOWN_CURSOR_CONTRAST))
                        }
                        (true, false) => Some((LIGHT_CURSOR_CONTRAST, LIGHT_SHOWN_CURSOR_CONTRAST)),
                        (true, true) => None,
                    };
                    if floors.is_some_and(|(cursor_floor, shown_floor)| {
                        cursor < cursor_floor - 0.01 || shown < shown_floor - 0.01
                    }) {
                        fail("floor");
                    }
                    if palette.light
                        && !palette.indexed
                        && ((cursor - LIGHT_CURSOR_CONTRAST).abs() > 0.02
                            || (shown - LIGHT_SHOWN_CURSOR_CONTRAST).abs() > 0.02)
                    {
                        fail("light bands not their gentle steps");
                    }
                    if cursor <= shown {
                        fail("shown band not softer");
                    }
                    if palette.indexed
                        && level(palette.cursor).abs_diff(level(palette.shown_cursor))
                            < 2 * RAMP_STEP
                    {
                        fail("bands under two ramp steps apart");
                    }
                    if palette.light {
                        if palette.indexed
                            && level(surface).abs_diff(level(palette.shown_cursor)) < RAMP_STEP
                        {
                            fail("shown band under a ramp step from the pane");
                        }
                        let neutral = |band: Hsla| Oklab::from(band).chroma() < 0.005;
                        if !(neutral(palette.cursor) && neutral(palette.shown_cursor)) {
                            fail("bands not neutral grays");
                        }
                        for band in [palette.cursor, palette.shown_cursor] {
                            let shown_ink = |color: Hsla| -> Hsla {
                                if palette.indexed {
                                    xterm_rgb(fill_index(color)).into()
                                } else {
                                    color
                                }
                            };
                            for folder in [false, true] {
                                let open = palette.progress_ink(Progress::Open, folder, Some(band));
                                if contrast(shown_ink(open), shown_ink(band)) < CODE - 0.01 {
                                    fail("an open name under 4.5:1");
                                }
                            }
                            let overlays = [palette.selection, palette.copied];
                            if overlays
                                .iter()
                                .any(|&overlay| contrast(overlay, band) < OVERLAY_CONTRAST - 0.01)
                            {
                                fail("an overlay does not show on a band");
                            }
                        }
                    }
                    if !palette.indexed && hover >= shown {
                        fail("hover");
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// The dark themes' bands in 24-bit color stay as they are: the accent stepped from the
    /// files pane to its floor.
    #[test]
    fn dark_bands_keep_their_colors() {
        let (themes, _) = theme::all(None);
        let expected = [
            ("carbonfox", 0x005d_6572, 0x0040_4958),
            ("tokyonight-night", 0x005b_6577, 0x004d_566a),
            ("nightfox", 0x005e_6976, 0x0041_4d5d),
            ("nordfox", 0x0071_7a83, 0x0053_5e68),
            ("terafox", 0x005c_6a70, 0x003f_4f55),
            ("duskfox", 0x005a_6a71, 0x003c_4f56),
            ("one-dark", 0x0066_7888, 0x0046_5c6e),
            ("catppuccin-mocha", 0x005f_6877, 0x0042_4c5d),
            ("rose-pine", 0x0067_7173, 0x004a_5557),
            ("github-dark", 0x0055_6a89, 0x0036_4e72),
        ];
        for (name, cursor, shown) in expected {
            let theme = themes.iter().find(|theme| theme.name == name).unwrap();
            let palette = Palette::new(theme, None, None, Background::Bold);
            assert_eq!(fill_bytes(palette.cursor), rgb(cursor), "{name} cursor");
            assert_eq!(fill_bytes(palette.shown_cursor), rgb(shown), "{name} shown");
        }
    }

    /// In every light built-in theme and diff style in xterm's 256 colors, the cursor is a
    /// gray between the pane and the text with room for the shown file's band, the darkest
    /// gray two ramp steps paler and a ramp step from the pane: of those where every review
    /// state's ink keeps its hue and flagged's and changed's stand 20 degrees apart, the one
    /// nearest the theme's pale band, else the palest where the most of that holds.
    #[test]
    fn indexed_light_bands_keep_the_inks_hues() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        let grays: Vec<Hsla> = CUBE_GRAYS
            .into_iter()
            .chain(232..=255)
            .map(|index| xterm_rgb(index).into())
            .collect();
        for theme in themes.iter().filter(|theme| theme.light()) {
            for background in BACKGROUNDS {
                let full = Palette::new(theme, None, None, background);
                let palette = Palette::indexed(theme, None, None, background);
                let surface: Hsla = xterm_rgb(fill_index(palette.surface)).into();
                let level = |gray: Hsla| i32::from(gray.to_rgb().to_bytes()[0]);
                let paler = |cursor: Hsla| {
                    grays
                        .iter()
                        .copied()
                        .filter(|&gray| {
                            level(gray) >= level(cursor) + 20 && level(surface) >= level(gray) + 10
                        })
                        .min_by_key(|&gray| level(gray))
                };
                let kept = |band: Hsla| {
                    let inks = palette.band_inks(band).files;
                    let ink = |progress| {
                        inks.iter()
                            .find(|&&(state, _)| state == progress)
                            .unwrap()
                            .1
                    };
                    let hues = inks
                        .iter()
                        .filter(|&&(progress, ink)| {
                            let color = palette.progress(progress);
                            hued(color) && in_family(ink, color)
                        })
                        .count();
                    let apart = turn(palette.flagged, palette.changed) >= 20.0
                        && hued(ink(Progress::Flagged))
                        && turn(ink(Progress::Flagged), ink(Progress::Changed)) >= 20.0;
                    hues + usize::from(apart)
                };
                let all = states(&palette)
                    .iter()
                    .filter(|&&(_, color)| hued(color))
                    .count()
                    + usize::from(turn(palette.flagged, palette.changed) >= 20.0);
                let candidates: Vec<(Hsla, usize)> = grays
                    .iter()
                    .copied()
                    .filter(|&gray| {
                        gray.lightness() < surface.lightness()
                            && gray.lightness() > palette.text.lightness()
                            && paler(gray).is_some()
                    })
                    .map(|gray| (gray, kept(gray)))
                    .collect();
                let most = candidates.iter().map(|&(_, kept)| kept).max().unwrap();
                let wanted = Oklab::from(fill_bytes(full.cursor)).l;
                let expected = if most == all {
                    candidates
                        .iter()
                        .filter(|&&(_, kept)| kept == all)
                        .min_by(|one, other| {
                            (one.0.lightness() - wanted)
                                .abs()
                                .total_cmp(&(other.0.lightness() - wanted).abs())
                        })
                } else {
                    candidates
                        .iter()
                        .filter(|&&(_, kept)| kept == most)
                        .max_by(|one, other| one.0.lightness().total_cmp(&other.0.lightness()))
                }
                .unwrap()
                .0;
                if fill_index(palette.cursor) != fill_index(expected)
                    || Some(fill_index(palette.shown_cursor)) != paler(expected).map(fill_index)
                {
                    failures.push(format!(
                        "{} {background:?}: cursor {:?} shown {:?}, expected {expected:?}",
                        theme.name, palette.cursor, palette.shown_cursor
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every dark built-in theme and diff style in xterm's 256 colors, each of the files
    /// tree's bands is a gray between the pane and the text, neither the selection's or the flash's
    /// entry, leaving room under it for the shown file's band for the cursor, and reading at
    /// 1.4:1, softer than the cursor and two ramp steps from it, for the shown file's band. Of those it prefers one that leaves the most review states with a hue
    /// an ink in their hue, then one at 1.3:1 from the selection and the flash, and among the
    /// preferred it is the nearest in Oklab lightness to the theme's own band.
    #[test]
    fn indexed_bands_are_the_preferred_grays() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        let grays: Vec<u8> = CUBE_GRAYS.into_iter().chain(232..=255).collect();
        for theme in themes.iter().filter(|theme| !theme.light()) {
            for background in BACKGROUNDS {
                let full = Palette::new(theme, None, None, background);
                let palette = Palette::indexed(theme, None, None, background);
                let surface: Hsla = xterm_rgb(fill_index(palette.surface)).into();
                let against = |gray: Hsla| contrast(gray, surface);
                let overlays = [palette.selection, palette.copied];
                let level = |band: Hsla| band.to_rgb().to_bytes()[0];
                let inked = |band: Hsla| {
                    states(&palette)
                        .iter()
                        .filter(|&&(_, color)| {
                            hued(color)
                                && ink_entries(band, palette.text, color)
                                    .iter()
                                    .any(|&index| in_family(xterm_rgb(index).into(), color))
                        })
                        .count()
                };
                let prefers = |gray: Hsla| {
                    let shows = overlays
                        .iter()
                        .all(|&overlay| contrast(gray, overlay) >= OVERLAY_CONTRAST - 0.005);
                    (inked(gray), shows)
                };
                let grays_between: Vec<Hsla> = grays
                    .iter()
                    .filter(|&&index| !overlays.map(fill_index).contains(&index))
                    .map(|&index| -> Hsla { xterm_rgb(index).into() })
                    .filter(|&gray| {
                        (gray.lightness() - surface.lightness())
                            * (palette.text.lightness() - gray.lightness())
                            > 0.0
                    })
                    .collect();
                let under = |cursor: Hsla, gray: Hsla| {
                    against(gray) >= INDEXED_SHOWN_CURSOR_CONTRAST - 0.005
                        && against(gray) < against(cursor)
                        && level(gray).abs_diff(level(cursor)) >= 2 * RAMP_STEP
                };
                for (band, wanted, cursor) in [
                    (palette.cursor, full.cursor, None),
                    (
                        palette.shown_cursor,
                        full.shown_cursor,
                        Some(palette.cursor),
                    ),
                ] {
                    let allowed: Vec<Hsla> = grays_between
                        .iter()
                        .copied()
                        .filter(|&gray| match cursor {
                            None => grays_between.iter().any(|&shown| under(gray, shown)),
                            Some(cursor) => under(cursor, gray),
                        })
                        .collect();
                    let Some(best) = allowed.iter().map(|&gray| prefers(gray)).max() else {
                        continue;
                    };
                    let wanted = Oklab::from(fill_bytes(wanted)).l;
                    let off = |gray: Hsla| (gray.lightness() - wanted).abs();
                    let nearest = allowed
                        .iter()
                        .filter(|&&gray| prefers(gray) == best)
                        .map(|&gray| off(gray))
                        .fold(f32::INFINITY, f32::min);
                    if !grays.contains(&fill_index(band))
                        || prefers(band) != best
                        || off(band) > nearest + 1e-6
                    {
                        failures.push(format!(
                            "{} {background:?}: {band:?} {:?} {:.4}, best {best:?} {nearest:.4}",
                            theme.name,
                            prefers(band),
                            off(band)
                        ));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every built-in theme and diff style in xterm's 256 colors, the selection, the flash
    /// and the marks under them stay within an eighth of the circle of their own hue or turn
    /// gray, and show no more than 0.02 more chroma than in 24-bit color, so a soft blue does
    /// not turn a vivid one nor a teal gray a pink.
    #[test]
    fn indexed_overlays_stay_calm() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for background in BACKGROUNDS {
                let full = Palette::new(theme, None, None, background);
                let palette = Palette::indexed(theme, None, None, background);
                for (what, shown, base) in [
                    ("selection", palette.selection, full.selection),
                    (
                        "selection mark",
                        palette.selection_mark,
                        full.selection_mark,
                    ),
                    ("flash", palette.copied, full.copied),
                    ("flash mark", palette.copied_mark, full.copied_mark),
                ] {
                    let (lab, base) = (Oklab::from(shown), Oklab::from(fill_bytes(base)));
                    let gray = lab.chroma() < HUED;
                    if lab.chroma() > base.chroma() + 0.02 + 1e-4
                        || !(gray || turn(shown, base.to_rgb().into()) <= 45.0)
                    {
                        failures.push(format!(
                            "{} {background:?}: {what} {shown:?} from {:?}",
                            theme.name,
                            Hsla::from(base.to_rgb())
                        ));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every built-in theme and diff style in xterm's 256 colors, the selection and the flash
    /// each take, of the entries that keep to their 24-bit color and stand a step of lightness
    /// from the editor's fills and from what they lie on, the nearest in hue first, five
    /// degrees weighed as a step of lightness, then in lightness: a slate blue rather than a
    /// teal or a violet.
    #[test]
    fn indexed_selection_and_flash_take_the_nearest_hue() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        let hue = |lab: Oklab| lab.b.atan2(lab.a).to_degrees();
        for theme in &themes {
            for background in BACKGROUNDS {
                let fills = match background {
                    Background::Muted => Background::Bold,
                    background => background,
                };
                let full = Palette::new(theme, None, None, fills);
                let palette = Palette::indexed(theme, None, None, background);
                let mut used: Vec<u8> = [
                    full.background,
                    full.band,
                    full.selected_band,
                    full.removed_line,
                    full.added_line,
                    full.quiet_line,
                    palette.moved_line,
                    palette.edited_line,
                    full.surface,
                    full.raised,
                ]
                .map(fill_index)
                .into();
                let surfaces: Vec<f32> =
                    used.iter().map(|&index| indexed_lightness(index)).collect();
                // A light theme's pale bands come first, and its overlays show on them.
                let bands = if palette.light {
                    used.extend([palette.cursor, palette.shown_cursor].map(fill_index));
                    vec![palette.cursor, palette.shown_cursor]
                } else {
                    Vec::new()
                };
                let flash_shows_on: Vec<Hsla> = if palette.light {
                    bands.iter().copied().chain([palette.selection]).collect()
                } else {
                    Vec::new()
                };
                for (what, shown, base, beside, shows_on) in [
                    (
                        "selection",
                        palette.selection,
                        full.selection,
                        palette.background,
                        bands.clone(),
                    ),
                    (
                        "flash",
                        palette.copied,
                        full.copied,
                        palette.selection,
                        flash_shows_on.clone(),
                    ),
                ] {
                    let base = Oklab::from(fill_bytes(base));
                    let score = |lab: Oklab| {
                        let turn = if lab.chroma() < HUED {
                            45.0
                        } else {
                            let apart = (hue(lab) - hue(base)).rem_euclid(360.0);
                            apart.min(360.0 - apart)
                        };
                        turn / 5.0 + (lab.l - base.l).abs() / STEP
                    };
                    let beside = indexed_lightness(fill_index(beside));
                    let best = (16..=255)
                        .filter(|index| !used.contains(index))
                        .map(|index| Oklab::from(xterm_rgb(index)))
                        .filter(|&lab| {
                            let gray = lab.chroma() < HUED;
                            lab.chroma() <= base.chroma() + 0.02
                                && (gray || turn(lab.to_rgb().into(), base.to_rgb().into()) <= 45.0)
                                && (lab.l - beside).abs() >= STEP
                                && surfaces.iter().all(|&fill| (lab.l - fill).abs() >= STEP)
                                && shows_on.iter().all(|&fill| {
                                    contrast(lab.to_rgb().into(), fill) >= OVERLAY_CONTRAST - 0.005
                                })
                        })
                        .map(score)
                        .fold(f32::INFINITY, f32::min);
                    let chosen = score(Oklab::from(shown));
                    if best.is_finite() && chosen > best + 1e-4 {
                        failures.push(format!(
                            "{} {background:?}: {what} {shown:?} scores {chosen:.2}, best {best:.2}",
                            theme.name
                        ));
                    }
                    used.push(fill_index(shown));
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every built-in theme and diff style in xterm's 256 colors, on either band, a flagged
    /// and a changed name's inks stand at least 20 degrees apart in hue, a red against an
    /// orange, wherever their colors do and an entry in changed's hue reads at 3:1 on the band
    /// that far from flagged's ink, which is chosen first.
    #[test]
    fn flagged_and_changed_inks_differ() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for background in BACKGROUNDS {
                let palette = Palette::indexed(theme, None, None, background);
                if turn(palette.flagged, palette.changed) < 20.0 {
                    continue;
                }
                for band in [palette.cursor, palette.shown_cursor] {
                    for folder in [false, true] {
                        let ink = |progress| palette.progress_ink(progress, folder, Some(band));
                        let (flagged, changed) = (ink(Progress::Flagged), ink(Progress::Changed));
                        let entries = |color: Hsla| -> Vec<Hsla> {
                            ink_entries(band, palette.text, color)
                                .into_iter()
                                .map(|index| xterm_rgb(index).into())
                                .filter(|&entry| in_family(entry, color))
                                .collect()
                        };
                        // Changed is chosen after flagged and moves away from its ink.
                        let possible = entries(palette.changed)
                            .iter()
                            .any(|&other| turn(flagged, other) >= 20.0);
                        if possible
                            && !(hued(flagged) && hued(changed) && turn(flagged, changed) >= 20.0)
                        {
                            failures.push(format!(
                                "{} {background:?} folder {folder}: {flagged:?} and {changed:?}",
                                theme.name
                            ));
                        }
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every built-in theme and diff style in xterm's 256 colors, on either band, a partly
    /// reviewed and an approved file's inks stand at least a twelfth of the circle apart in hue
    /// wherever their 24-bit inks stand an eighth apart, so approved stays green beside the
    /// yellow rather than turning khaki.
    #[test]
    fn partial_and_done_inks_keep_their_hues_apart() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for background in BACKGROUNDS {
                let full = Palette::new(theme, None, None, background);
                let palette = Palette::indexed(theme, None, None, background);
                for (band, full_band) in [
                    (palette.cursor, full.cursor),
                    (palette.shown_cursor, full.shown_cursor),
                ] {
                    for folder in [false, true] {
                        let ink = |palette: &Palette, band: Hsla, progress| {
                            palette.progress_ink(progress, folder, Some(band))
                        };
                        let (partial, done) = (
                            ink(&palette, band, Progress::Partial),
                            ink(&palette, band, Progress::Done),
                        );
                        let apart_in_full = turn(
                            ink(&full, full_band, Progress::Partial),
                            ink(&full, full_band, Progress::Done),
                        );
                        if hued(partial)
                            && hued(done)
                            && apart_in_full >= 45.0
                            && turn(partial, done) < 30.0
                        {
                            failures.push(format!(
                                "{} {background:?} folder {folder}: {partial:?} and {done:?} \
                                 {:.0} degrees apart",
                                theme.name,
                                turn(partial, done)
                            ));
                        }
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// The diff styles' backgrounds, each a palette of its own in 256 colors.
    const BACKGROUNDS: [Background; 3] = [Background::None, Background::Muted, Background::Bold];

    /// Within an eighth of the circle of `base`'s hue, measured here on its own.
    fn in_family(color: Hsla, base: Hsla) -> bool {
        Oklab::from(color).chroma() >= 0.03 && turn(color, base) <= 45.0
    }

    /// Whether `color` has a hue, as the palette counts one.
    fn hued(color: Hsla) -> bool {
        Oklab::from(color).chroma() >= HUED
    }

    /// The xterm entries an ink of `base` may take on the opaque `band` in 256 colors: those
    /// that read at 3:1 on it on its side toward `text`, in the hue of `base` where any is, and
    /// otherwise the grays.
    fn ink_entries(band: Hsla, text: Hsla, base: Hsla) -> Vec<u8> {
        let toward_text = text.lightness() >= band.lightness();
        let reading: Vec<u8> = (16..=255)
            .filter(|&index| {
                let entry: Hsla = xterm_rgb(index).into();
                (entry.lightness() >= band.lightness()) == toward_text
                    && contrast(entry, band) >= LEGIBLE - 0.005
            })
            .collect();
        let of = |keep: &dyn Fn(Hsla) -> bool| -> Vec<u8> {
            reading
                .iter()
                .copied()
                .filter(|&index| keep(xterm_rgb(index).into()))
                .collect()
        };
        let in_hue = of(&|entry| in_family(entry, base));
        if hued(base) && !in_hue.is_empty() {
            in_hue
        } else {
            of(&|entry| !hued(entry))
        }
    }

    /// The review states with their colors, in the order the palette chooses their inks.
    fn states(palette: &Palette) -> [(Progress, Hsla); 5] {
        INK_ORDER.map(|progress| (progress, palette.progress(progress)))
    }

    /// In every built-in theme and diff style, in 24-bit color and in xterm's 256, a file's and
    /// a folder's ink in each review state, and the change kind's, on either band reads at 3:1
    /// there in the colors the terminal shows, so its pass leaves it as it is, and still does
    /// under the selection and the copy's flash laid over it, as that pass makes text read. In
    /// 256 colors a review state's ink keeps its state's hue wherever an entry of that hue
    /// reads at 3:1 on the band's side toward the text, rather than turning white or gray.
    #[test]
    fn tree_inks_read_on_their_band_and_the_selection() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        let quantized = |color: Hsla| -> Hsla { xterm_rgb(fill_index(color)).into() };
        for theme in &themes {
            for background in BACKGROUNDS {
                for palette in [
                    Palette::new(theme, None, None, background),
                    Palette::indexed(theme, None, None, background),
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
                        let mut inks = Vec::new();
                        for (progress, color) in states(&palette) {
                            for folder in [false, true] {
                                let ink = palette.progress_ink(progress, folder, Some(band));
                                inks.push((ink, Some(color)));
                            }
                        }
                        let kind = palette.kind_modified;
                        inks.push((palette.tree_ink(kind, band), None));
                        for (ink, state) in inks {
                            let on_band = shown(ink);
                            let mut reads = vec![contrast(on_band, shown(band))];
                            for overlay in [palette.selection, palette.copied] {
                                let read = readable(ink, overlay, editor, shown);
                                reads.push(contrast(shown(read), shown(overlay)));
                            }
                            if reads.iter().any(|&read| read < LEGIBLE - 0.01) {
                                failures.push(format!(
                                    "{} {background:?} {mode}: {on_band:?} on band, selection, \
                                     flash {reads:.2?}",
                                    theme.name
                                ));
                            }
                            let Some(color) = state.filter(|_| palette.indexed) else {
                                continue;
                            };
                            if hued(color)
                                && !in_family(on_band, color)
                                && ink_entries(band, palette.text, color)
                                    .iter()
                                    .any(|&index| in_family(xterm_rgb(index).into(), color))
                            {
                                failures.push(format!(
                                    "{} {background:?}: {color:?} shows as {on_band:?} on {band:?}",
                                    theme.name
                                ));
                            }
                        }
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every built-in theme and diff style in xterm's 256 colors, on either band, two review
    /// states whose files' or folders' inks the 24-bit palette keeps apart take one entry only
    /// where the later of them, in the order the palette chooses them, has no other entry it
    /// may take free of the states before it.
    #[test]
    fn tree_inks_stay_apart_where_xterm_has_room() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for background in BACKGROUNDS {
                let full = Palette::new(theme, None, None, background);
                let palette = Palette::indexed(theme, None, None, background);
                for (band, full_band) in [
                    (palette.cursor, full.cursor),
                    (palette.shown_cursor, full.shown_cursor),
                ] {
                    for folder in [false, true] {
                        let inks = states(&palette).map(|(progress, color)| {
                            let ink = palette.progress_ink(progress, folder, Some(band));
                            let full = full.progress_ink(progress, folder, Some(full_band));
                            (fill_index(ink), full, color)
                        });
                        for (later, &(entry, full_ink, color)) in inks.iter().enumerate() {
                            let before: Vec<u8> =
                                inks[..later].iter().map(|&(entry, _, _)| entry).collect();
                            let shares = inks[..later].iter().any(|&(other, other_full, _)| {
                                other == entry && distance(other_full, full_ink) >= 2.0
                            });
                            let free = ink_entries(band, palette.text, color)
                                .into_iter()
                                .any(|index| !before.contains(&index));
                            if shares && free {
                                failures.push(format!(
                                    "{} {background:?} folder {folder}: {color:?} shares {entry}",
                                    theme.name
                                ));
                            }
                        }
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every built-in theme and diff style in xterm's 256 colors, neither of the files tree's
    /// bands takes the selection's or the flash's entry. On a dark theme the editor's overlays,
    /// the selection, the copy's flash and the marks under them, take the entries they take
    /// with no files tree; on a light theme, whose pale bands come first, the selection and the
    /// flash stand at 1.3:1 from both bands and the flash from the selection, so either shows
    /// laid over a band.
    #[test]
    fn indexed_overlays_ignore_the_tree_bands() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for background in BACKGROUNDS {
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
                editor.reserve_editor(theme);
                let overlays = |palette: &Palette| {
                    [
                        palette.selection,
                        palette.selection_mark,
                        palette.copied,
                        palette.copied_mark,
                    ]
                };
                if !palette.light && overlays(&palette) != overlays(&editor) {
                    failures.push(format!("{} {background:?}: overlays moved", theme.name));
                }
                let bands = [palette.cursor, palette.shown_cursor];
                for (overlay, beside) in [
                    (palette.selection, vec![bands[0], bands[1]]),
                    (palette.copied, vec![bands[0], bands[1], palette.selection]),
                ] {
                    if palette.light
                        && beside
                            .iter()
                            .any(|&fill| contrast(overlay, fill) < OVERLAY_CONTRAST - 0.01)
                    {
                        failures.push(format!(
                            "{} {background:?}: {overlay:?} does not show",
                            theme.name
                        ));
                    }
                }
                for band in [palette.cursor, palette.shown_cursor] {
                    for overlay in [palette.selection, palette.copied] {
                        if fill_index(band) == fill_index(overlay) {
                            failures.push(format!(
                                "{} {background:?}: {band:?} is the entry of {overlay:?}",
                                theme.name
                            ));
                        }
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
