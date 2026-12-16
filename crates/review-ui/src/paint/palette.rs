//! The window's colors by role, from the theme and the diff style.

use std::ops::Range;
use std::sync::Arc;

use review_core::{ChangeKind, FileTone};

use crate::color::{
    Hsla, Oklab, Rgba, XtermEntry, rgb, xterm, xterm_entries, xterm_entry, xterm_except,
    xterm_matching, xterm_rgb,
};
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
    /// It changed since it was reviewed and still needs the reviewer: the changed state's
    /// color, orange, so its rows say so where no header row does.
    Changed,
}

impl HunkTone {
    /// The tone of a hunk whose units have `badges`.
    #[must_use]
    pub fn of(badges: &[Badge]) -> Self {
        match super::annotation::badges_glyph(badges).0 {
            Badge::Flagged => Self::Flagged,
            Badge::Accepted | Badge::Auto => Self::Approved,
            Badge::Changed => Self::Changed,
            Badge::Unreviewed | Badge::Seen => Self::Open,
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

/// How many [`STEP`]s quieter than its fill a progress bar draws the part approved
/// automatically.
const AUTO_APPROVED_STEPS: f32 = 2.5;

/// The most steps [`readable`] takes a color: the whole way from black to white.
const READABLE_STEPS: usize = 20;

/// The contrast the files tree's cursor holds against the files pane, in the accent's hue:
/// WCAG's floor for a control's state, so the row is found at a glance.
const CURSOR_CONTRAST: f32 = 3.0;

/// The contrast the files tree's row of the shown file holds against the files pane while the
/// tree lacks the keys: softer than the cursor, and stronger than a hovered row a step from the
/// pane, so the row stays marked but quieter.
const SHOWN_CURSOR_CONTRAST: f32 = 2.0;

/// The contrast the files tree's cursor holds against the files pane on a light theme, a pale
/// gray: a clear but gentle step, since a band as dark as [`CURSOR_CONTRAST`] would be a heavy
/// slate behind the names' dark inks, and the accent bar and the bold name mark the row.
const LIGHT_CURSOR_CONTRAST: f32 = 1.25;

/// The contrast the shown file's band holds against the files pane on a light theme, softer
/// than [`LIGHT_CURSOR_CONTRAST`].
const LIGHT_SHOWN_CURSOR_CONTRAST: f32 = 1.15;

/// The least contrast a light theme's band holds against the files pane where it moves off a
/// theme's own selection: still a gentle step darker than the pane.
const LIGHT_BAND_STEP: f32 = 1.05;

/// The contrast the selection and the copy's flash hold against both of the files tree's bands
/// in xterm's 256 colors, so either shows laid over a band.
const OVERLAY_CONTRAST: f32 = 1.3;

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
/// and a folder's, in [`INK_ORDER`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BandInks {
    files: [Hsla; 5],
    folders: [Hsla; 5],
}

impl BandInks {
    /// The ink of a file's or `folder`'s name in review state `progress`.
    fn get(&self, progress: Progress, folder: bool) -> Option<Hsla> {
        let inks = if folder { &self.folders } else { &self.files };
        let at = INK_ORDER.iter().position(|&state| state == progress)?;
        inks.get(at).copied()
    }
}

/// The order the review states' inks on a band are chosen in 256 colors, each keeping away from
/// the entries those before it took: the open state, the theme's text, keeps its own, then the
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

/// The palette of the look on screen, kept between frames and resolved again only when what it
/// is made of changes: the theme, the diff style's fills, the configured line colors, or
/// whether the terminal shows 256 colors.
#[derive(Debug, Default)]
pub struct PaletteCache {
    resolved: Option<Resolved>,
}

/// A palette and what it was resolved from.
#[derive(Debug)]
struct Resolved {
    theme: Arc<Theme>,
    removed: Option<u32>,
    added: Option<u32>,
    background: Background,
    indexed: bool,
    palette: Palette,
}

impl PaletteCache {
    /// The palette of the look `model` shows: [`Palette::of`], or in a terminal of xterm's 256
    /// colors when `indexed`, [`Palette::indexed`] of the same look.
    pub fn palette(&mut self, model: &Model, indexed: bool) -> Palette {
        let look = model.look();
        let (removed, added) = (model.settings.removed, model.settings.added);
        let background = look.style.background;
        let current = self.resolved.as_ref().filter(|resolved| {
            Arc::ptr_eq(&resolved.theme, &look.theme)
                && resolved.removed == removed
                && resolved.added == added
                && resolved.background == background
                && resolved.indexed == indexed
        });
        if let Some(resolved) = current {
            return resolved.palette;
        }
        let palette = if indexed {
            Palette::indexed(&look.theme, removed, added, background)
        } else {
            Palette::new(&look.theme, removed, added, background)
        };
        self.resolved = Some(Resolved {
            theme: Arc::clone(&look.theme),
            removed,
            added,
            background,
            indexed,
            palette,
        });
        palette
    }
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
        // The tree's bands: on a dark theme the accent a step from the files pane, lifted until
        // it reads at its floor against the pane; on a light one a pale gray a gentle step
        // darker than the pane, so the names on it keep their colors, moved where a theme's own
        // selection would not show on it.
        let pane = theme.ui.panel;
        let band = |floor: f32, light_floor: f32, range: Range<f32>| {
            if light {
                let band = pale_gray(pane, light_floor);
                theme
                    .ui
                    .selection
                    .map_or(band, |selection| clear_of(band, selection, pane, range))
            } else {
                let start = step(theme.ui.accent, pane, 1.0);
                lift(start, pane, floor, |color| color)
            }
        };
        // A light cursor moving off the selection stays stronger than the shown file's band and
        // softer than a dark theme's shown band, short of a heavy slate; the shown file's band
        // stays softer than the cursor.
        let cursor = band(
            CURSOR_CONTRAST,
            LIGHT_CURSOR_CONTRAST,
            LIGHT_SHOWN_CURSOR_CONTRAST..SHOWN_CURSOR_CONTRAST,
        );
        let shown_cursor = band(
            SHOWN_CURSOR_CONTRAST,
            LIGHT_SHOWN_CURSOR_CONTRAST,
            LIGHT_BAND_STEP..theme::contrast(cursor, pane),
        );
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
            cursor,
            shown_cursor,
            hover: if light {
                theme::mix(theme.ui.panel, shown_cursor, 0.5)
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
    ///
    /// Fixed fills keep their nearest entries and the derived lines take the nearest free ones.
    /// Then come the files tree's bands ([`Self::reserve_bands`]) and the editor's overlays
    /// ([`Self::reserve_overlays`]), whichever is pinned first and the other showing on it, and
    /// last the review states' inks on each band ([`Self::band_inks`]).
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
        let mut used: Vec<_> = [
            palette.background,
            palette.band,
            palette.selected_band,
            palette.removed_line,
            palette.added_line,
            palette.quiet_line,
        ]
        .map(fill_index)
        .into();
        let selection = theme.ui.selection.map(|_| palette.selection);
        used.extend(selection.map(fill_index));
        palette.moved_line = reserve_fill(palette.moved_line, &mut used);
        palette.edited_line = reserve_fill(palette.edited_line, &mut used);
        used.extend([palette.surface, palette.raised].map(fill_index));
        if palette.light {
            // A light theme's pale bands are pinned near their 24-bit grays, so they come first
            // and the overlays show on them.
            palette.reserve_bands(selection.as_slice());
            let bands = [palette.cursor, palette.shown_cursor];
            palette.reserve_overlays(selection.is_none(), &bands, &mut used);
        } else {
            // A dark theme's bands lie at the overlays' own lightness, so the overlays come
            // first, as near their 24-bit colors as they would be with no files tree, and the
            // bands show them.
            palette.reserve_overlays(selection.is_none(), &[], &mut used);
            palette.reserve_bands(&[palette.selection, palette.copied]);
        }
        palette.cursor_inks = Some(palette.band_inks(palette.cursor));
        palette.shown_inks = Some(palette.band_inks(palette.shown_cursor));
        palette
    }

    /// Reserves the files tree's bands in xterm's 256 colors, as neutral grays, since the names
    /// on a band carry the review states' colors and a colored band competes with them.
    ///
    /// Each lies between the files pane and the theme's text, takes none of the `overlays`'
    /// entries, and, where a gray allows it, shows them laid over it at [`OVERLAY_CONTRAST`].
    /// The cursor is, of those, the gray nearest its 24-bit band in Oklab lightness that leaves
    /// room under it for the shown file's band, and that band the gray under it nearest its
    /// own: nearer the pane, two steps of the gray ramp from the cursor and one from the pane.
    fn reserve_bands(&mut self, overlays: &[Hsla]) {
        let Some(pane) = fill_entry(self.surface) else {
            return;
        };
        let overlays: Vec<&XtermEntry> = overlays.iter().copied().filter_map(fill_entry).collect();
        let text = self.text.lightness();
        let between = |low: f32, value: f32, high: f32| (value - low) * (high - value) > 0.0;
        let level = |entry: &XtermEntry| entry.rgb.to_bytes()[0];
        let grays = || {
            xterm_entries().iter().filter(|entry| {
                let [red, green, blue] = entry.rgb.to_bytes();
                red == green
                    && green == blue
                    && between(pane.lab.l, entry.lab.l, text)
                    && overlays.iter().all(|overlay| overlay.index != entry.index)
            })
        };
        let under = |cursor: &XtermEntry, shown: &XtermEntry| {
            between(pane.lab.l, shown.lab.l, cursor.lab.l)
                && level(cursor).abs_diff(level(shown)) >= 2 * RAMP_STEP
                && level(pane).abs_diff(level(shown)) >= RAMP_STEP
        };
        let hidden = |gray: &XtermEntry| {
            overlays
                .iter()
                .filter(|overlay| contrast_of(gray, overlay) < OVERLAY_CONTRAST - 0.005)
                .count()
        };
        // Of the grays that show the most overlays, the nearest to `band` in lightness.
        let best = |band: Hsla| {
            let wanted = Oklab::from(fill_bytes(band)).l;
            move |one: &&XtermEntry, other: &&XtermEntry| {
                let off = |gray: &XtermEntry| (gray.lab.l - wanted).abs();
                hidden(one)
                    .cmp(&hidden(other))
                    .then(off(one).total_cmp(&off(other)))
            }
        };
        let Some(cursor) = grays()
            .filter(|cursor| grays().any(|shown| under(cursor, shown)))
            .min_by(best(self.cursor))
        else {
            return;
        };
        let Some(shown) = grays()
            .filter(|shown| under(cursor, shown))
            .min_by(best(self.shown_cursor))
        else {
            return;
        };
        self.cursor = cursor.rgb.into();
        self.shown_cursor = shown.rgb.into();
    }

    /// Reserves the editor's overlays in xterm's 256 colors: the selection, unless the theme
    /// sets its own, the copy's flash, and the marks under them.
    ///
    /// Each takes, of the entries that neither `used` nor the `bands` hold and that keep to its
    /// 24-bit color ([`calm`]), the nearest in hue ([`calm_score`]) among those that keep the
    /// editor's cues: the selection a step toward the text from the editor's background, the
    /// flash a step beyond the selection, and each mark a step nearer the background than its
    /// overlay, the flash's a step beyond the selection's.
    /// Each also keeps the theme's text on its side, white reading at 3:1 on a dark theme's
    /// overlay and black on a light one's, so the terminal's pass that makes text read lifts the
    /// text further rather than turning light text dark or dark text light, and the selection
    /// leaves a step beyond it for a flash that does.
    /// The selection and the flash also stand a step of lightness from each fill `used` holds
    /// and show on the `bands` at [`OVERLAY_CONTRAST`], and each overlay a step from those it
    /// lies beside, as its cues put it where they hold.
    /// Where no entry does all of that, the one that misses the fewest of those neighbors takes
    /// the place, and the cues are given up last.
    fn reserve_overlays(&mut self, derive_selection: bool, bands: &[Hsla], used: &mut Vec<u8>) {
        let fills: Vec<f32> = used.iter().copied().map(indexed_lightness).collect();
        let bands: Vec<&XtermEntry> = bands.iter().copied().filter_map(fill_entry).collect();
        used.extend(bands.iter().map(|band| band.index));
        let lightness = |fill: Hsla| indexed_lightness(fill_index(fill));
        let toward = if self.light { -1.0 } else { 1.0 };
        let editor = lightness(self.background);
        // How far an entry lies from the editor's background toward the text.
        let depth = |lab: Oklab| (lab.l - editor) * toward;
        let shown_depth = |fill: Hsla| (lightness(fill) - editor) * toward;
        // White on a dark theme, black on a light one: what the theme's text is lifted toward.
        let end = if self.light { 0.0 } else { 1.0 };
        let keeps_text =
            |entry: &XtermEntry| theme::luminance_contrast(end, entry.luminance) >= theme::LEGIBLE;
        // How many of an entry's cues fail: the bounds on its depth, and the text's side.
        let broken = |entry: &XtermEntry, least: f32, most: f32| {
            let depth = depth(entry.lab);
            [depth >= least, depth <= most, keeps_text(entry)]
                .into_iter()
                .filter(|&kept| !kept)
                .count()
        };
        // The deepest a flash that keeps the text on its side can lie, which the selection
        // leaves a step of room under.
        let flash_base = Oklab::from(fill_bytes(self.copied));
        let room = xterm_entries()
            .iter()
            .filter(|entry| {
                !used.contains(&entry.index) && calm(entry.lab, flash_base) && keeps_text(entry)
            })
            .map(|entry| depth(entry.lab))
            .fold(f32::NEG_INFINITY, f32::max);
        // How many of the lightnesses `beside` an entry stands less than a step from.
        let crowded = |entry: &XtermEntry, beside: &[f32]| {
            beside
                .iter()
                .filter(|&&fill| (entry.lab.l - fill).abs() < STEP)
                .count()
        };
        let missed = |entry: &XtermEntry| {
            let bands = bands
                .iter()
                .filter(|band| contrast_of(entry, band) < OVERLAY_CONTRAST - 0.005)
                .count();
            crowded(entry, &fills) + bands
        };
        if derive_selection {
            self.selection = reserve_overlay(self.selection, used, |entry| Fit {
                broken_cues: broken(entry, STEP, room - STEP),
                missed: missed(entry),
            });
        }
        let selection = shown_depth(self.selection);
        let selected = [lightness(self.selection)];
        self.copied = reserve_overlay(self.copied, used, |entry| Fit {
            broken_cues: broken(entry, selection + STEP, f32::INFINITY),
            missed: missed(entry) + crowded(entry, &selected),
        });
        self.selection_mark = reserve_overlay(self.selection_mark, used, |entry| Fit {
            broken_cues: broken(entry, STEP, selection - STEP),
            missed: crowded(entry, &selected),
        });
        let (mark, flash) = (shown_depth(self.selection_mark), shown_depth(self.copied));
        let beside = [self.copied, self.selection_mark].map(lightness);
        self.copied_mark = reserve_overlay(self.copied_mark, used, |entry| Fit {
            broken_cues: broken(entry, mark + STEP, flash - STEP),
            missed: crowded(entry, &beside),
        });
    }

    /// The review states' inks on `band` in 256 colors, a file's and a folder's, chosen in
    /// [`INK_ORDER`] so each keeps away from the entries the states before it took
    /// ([`Self::ink_entry`]).
    fn band_inks(&self, band: Hsla) -> BandInks {
        let inks = |share: f32| {
            let mut taken: Vec<Taken> = Vec::new();
            INK_ORDER.map(|progress| {
                let color = self.progress(progress);
                let opaque = super::composite(band.to_rgb(), color.alpha(share)).into();
                let floor = self.ink_floor(progress);
                let ink = self.lifted_ink(opaque, band, floor);
                match self.ink_entry(color, ink, band, floor, &taken) {
                    Some(entry) => {
                        taken.push(Taken { color, entry });
                        entry.rgb.into()
                    }
                    None => ink,
                }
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

    /// The xterm entry for a files tree ink near `ink`, in 24-bit color, made from `base`, on the
    /// opaque `behind`, where any entry reads.
    ///
    /// It reads at `floor` there as the terminal shows it, on the side toward the theme's
    /// text, so it reads on the selection and the flash laid over a band too, and keeps the hue
    /// of `base` or is a gray.
    /// Of those it is the nearest to `ink` in Oklab, so a muted color takes a muted entry and a
    /// gray a gray, preferring one no state before it has `taken`, then one [`APART_HUE`] from
    /// the inks of those whose colors stand that far from `base`.
    fn ink_entry(
        &self,
        base: Hsla,
        ink: Hsla,
        behind: Hsla,
        floor: f32,
        taken: &[Taken],
    ) -> Option<&'static XtermEntry> {
        let behind = fill_entry(behind)?;
        let lighter = self.text.lightness() >= behind.lab.l;
        let base = Oklab::from(base);
        let hued = base.chroma() >= HUED;
        let wanted = Oklab::from(fill_bytes(ink));
        let apart: Vec<Oklab> = taken
            .iter()
            .filter(|other| !within_hue(Oklab::from(other.color), base, APART_HUE))
            .map(|other| other.entry.lab)
            .filter(|lab| lab.chroma() >= HUED)
            .collect();
        // Whether an entry is one a state before it took, and whether it fails to stand apart
        // in hue from the inks it should, as a gray, which has no hue, does.
        let crowds = |entry: &XtermEntry| {
            let near = |other: &Oklab| within_hue(entry.lab, *other, APART_HUE);
            (
                taken.iter().any(|other| other.entry.index == entry.index),
                !apart.is_empty() && (entry.lab.chroma() < HUED || apart.iter().any(near)),
            )
        };
        xterm_entries()
            .iter()
            .filter(|entry| {
                (entry.lab.l >= behind.lab.l) == lighter
                    && contrast_of(entry, behind) >= floor - 0.005
                    && (entry.lab.chroma() < HUED
                        || (hued && within_hue(entry.lab, base, SAME_HUE)))
            })
            .min_by(|one, other| {
                crowds(one)
                    .cmp(&crowds(other))
                    .then(distance(one.lab, wanted).total_cmp(&distance(other.lab, wanted)))
            })
    }

    /// `base` made `steps` steps lighter or darker than `from`, toward the text color.
    #[must_use]
    pub fn step(&self, base: Hsla, from: Hsla, steps: f32) -> Hsla {
        stepped(self.light, base, from, steps)
    }

    /// The part of a progress bar filled with `fill` that was approved automatically: the fill
    /// a few steps toward the background, so it keeps the fill's hue and the bar still reads
    /// full, yet stands apart from what the reviewer approved.
    #[must_use]
    pub fn auto_approved(&self, fill: Hsla) -> Hsla {
        self.step(fill, fill, -AUTO_APPROVED_STEPS)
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
    /// In a terminal of 256 colors it is the xterm entry [`Self::ink_entry`] gives for that
    /// ink: the nearest entry to the ink can fall just below the floor, and the terminal would
    /// then step it to a gray or white.
    #[must_use]
    pub fn tree_ink(&self, color: Hsla, behind: Hsla) -> Hsla {
        self.indexed_ink(
            color,
            self.lifted_ink(color, behind, theme::LEGIBLE),
            behind,
            theme::LEGIBLE,
        )
    }

    /// The ink of the name of a file, or a `folder`'s a little quieter, in review state
    /// `progress`, on a files tree row with the opaque fill `band` or on the files pane:
    /// [`Self::tree_ink`] of its state's color, reading at [`Self::ink_floor`], and on one of the
    /// tree's bands in 256 colors the entry chosen with the other states' inks, so states the
    /// theme tells apart stay apart where xterm has the entries.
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
        self.indexed_ink(color, self.lifted_ink(opaque, behind, floor), behind, floor)
    }

    /// `ink`, made from `color`, as a terminal of 256 colors shows it on `behind` at `floor`
    /// ([`Self::ink_entry`]), or as it is in 24-bit color.
    fn indexed_ink(&self, color: Hsla, ink: Hsla, behind: Hsla, floor: f32) -> Hsla {
        if !self.indexed {
            return ink;
        }
        self.ink_entry(color, ink, behind, floor, &[])
            .map_or(ink, |entry| entry.rgb.into())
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

    /// A mark distinct from its row's fill, the other mark if present, and selection fills, in
    /// its own hue or a gray, so a red mark never turns brown.
    ///
    /// It stands a step of lightness from its row's fill and from the marks under the selection
    /// and the flash where its hue has room, so a word partly selected shows where the
    /// selection ends.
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
        let base = Oklab::from(color);
        let family = |shown: Oklab| {
            shown.chroma() < HUED || (base.chroma() >= HUED && within_hue(shown, base, SAME_HUE))
        };
        xterm_matching(color, &beside, |shown| {
            family(shown) && separated(shown.l, &contrasts)
        })
        .or_else(|| xterm_matching(color, &beside, family))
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
            HunkTone::Changed => self.changed,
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

/// How far apart the gray ramp's entries lie, in sRGB levels.
const RAMP_STEP: u8 = 10;

/// How far apart the hues of `one` and `other` lie, in radians, up to half the circle.
fn hue_turn(one: Oklab, other: Oklab) -> f32 {
    let apart = (one.b.atan2(one.a) - other.b.atan2(other.a)).abs();
    apart.min(std::f32::consts::TAU - apart)
}

/// Whether `color` shows a hue within `turn` radians of `base`'s.
fn within_hue(color: Oklab, base: Oklab, turn: f32) -> bool {
    color.chroma() >= HUED && hue_turn(color, base) <= turn
}

/// An entry a review state's ink took on a band, which the states after it keep away from.
struct Taken {
    /// The state's color.
    color: Hsla,
    entry: &'static XtermEntry,
}

/// How well an entry fits an overlay's place, the least first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Fit {
    /// How many of the overlay's cues it breaks: how far toward the text from the editor's
    /// background it lies, at least and at most, and whether the theme's text keeps its side.
    broken_cues: usize,
    /// How many of the overlay's neighbors it does not show against.
    missed: usize,
}

/// The neutral gray darker than the light `pane` that reads at `contrast` against it.
fn pale_gray(pane: Hsla, contrast: f32) -> Hsla {
    neutral((pane.to_rgb().luminance() + 0.05) / contrast - 0.05)
}

/// The neutral gray of the relative luminance `luminance`.
fn neutral(luminance: f32) -> Hsla {
    // A gray's Oklab lightness is the cube root of its luminance.
    Oklab {
        l: luminance.max(0.0).cbrt(),
        a: 0.0,
        b: 0.0,
    }
    .to_rgb()
    .into()
}

/// A light theme's pale `band`, or where a theme's own `selection` laid over it shows at less
/// than [`OVERLAY_CONTRAST`], the neutral gray nearest it in lightness that shows it at that,
/// darker than the `pane` and reading against it within the band's `range`; `band` where no
/// such gray is.
fn clear_of(band: Hsla, selection: Hsla, pane: Hsla, range: Range<f32>) -> Hsla {
    if theme::contrast(band, selection) >= OVERLAY_CONTRAST - 0.005 {
        return band;
    }
    let (selection, pane) = (selection.to_rgb().luminance(), pane.to_rgb().luminance());
    let wanted = band.lightness();
    let off = |gray: &Hsla| (gray.lightness() - wanted).abs();
    // The grays at the contrast from the selection, darker and lighter than it.
    [
        (selection + 0.05) / OVERLAY_CONTRAST - 0.05,
        (selection + 0.05) * OVERLAY_CONTRAST - 0.05,
    ]
    .into_iter()
    .filter(|&luminance| {
        let against = theme::luminance_contrast(luminance, pane);
        (0.0..pane).contains(&luminance) && range.contains(&against)
    })
    .map(neutral)
    .min_by(|one, other| off(one).total_cmp(&off(other)))
    .unwrap_or(band)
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

/// The xterm entry a terminal shows `fill` in.
fn fill_entry(fill: Hsla) -> Option<&'static XtermEntry> {
    xterm_entry(fill_index(fill))
}

fn indexed_lightness(index: u8) -> f32 {
    Oklab::from(xterm_rgb(index)).l
}

/// The WCAG contrast ratio of two xterm entries.
fn contrast_of(one: &XtermEntry, other: &XtermEntry) -> f32 {
    theme::luminance_contrast(one.luminance, other.luminance)
}

/// The squared distance of two colors in Oklab.
fn distance(one: Oklab, other: Oklab) -> f32 {
    (one.l - other.l).powi(2) + (one.a - other.a).powi(2) + (one.b - other.b).powi(2)
}

fn separated(lightness: f32, beside: &[f32]) -> bool {
    beside
        .iter()
        .all(|&other| (lightness - other).abs() >= STEP)
}

/// Reserves an overlay of the 24-bit color `fill`: of the entries absent from `used` that keep
/// to it ([`calm`]), the one `fit` finds fits best, and of those the nearest in hue
/// ([`calm_score`]).
fn reserve_overlay(fill: Hsla, used: &mut Vec<u8>, fit: impl Fn(&XtermEntry) -> Fit) -> Hsla {
    let base = Oklab::from(fill_bytes(fill));
    let best = xterm_entries()
        .iter()
        .filter(|entry| !used.contains(&entry.index) && calm(entry.lab, base))
        .min_by(|one, other| {
            fit(one)
                .cmp(&fit(other))
                .then(calm_score(one.lab, base).total_cmp(&calm_score(other.lab, base)))
        });
    // The grays keep to every color and outnumber the fills `used` holds, so one fits.
    best.map_or(fill, |entry| {
        used.push(entry.index);
        entry.rgb.into()
    })
}

/// Whether an overlay's entry `shown` keeps to `base`, its 24-bit color: within [`SAME_HUE`] of
/// its hue or a gray, with at most [`CALM_CHROMA`] more chroma, so a soft blue selection does
/// not turn a vivid teal.
fn calm(shown: Oklab, base: Oklab) -> bool {
    shown.chroma() <= base.chroma() + CALM_CHROMA
        && (shown.chroma() < HUED || within_hue(shown, base, SAME_HUE))
}

/// How far an overlay's entry `shown` lies from `base`, its 24-bit color: in hue first, five
/// degrees of it weighed as a [`STEP`] of lightness, a gray counted as far as [`SAME_HUE`],
/// then in lightness.
fn calm_score(shown: Oklab, base: Oklab) -> f32 {
    let turn = if shown.chroma() < HUED {
        SAME_HUE
    } else {
        hue_turn(shown, base)
    };
    turn / HUE_PER_STEP + (shown.l - base.l).abs() / STEP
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
    /// automatically, changed since reviewed while it needs the reviewer again, and otherwise
    /// still needs the reviewer.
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
        assert_eq!(HunkTone::of(&[Badge::Changed]), HunkTone::Changed);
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

    /// The diff styles' backgrounds, each a palette of its own in 256 colors.
    const BACKGROUNDS: [Background; 3] = [Background::None, Background::Muted, Background::Bold];

    /// `color` as `palette` reaches the screen: the xterm entry a terminal of 256 colors shows
    /// it in, or itself in 24-bit color.
    fn shown(palette: &Palette, color: Hsla) -> Hsla {
        if palette.indexed {
            xterm_rgb(fill_index(color)).into()
        } else {
            color
        }
    }

    /// Whether `color` has a hue, as the palette counts one.
    fn hued(color: Hsla) -> bool {
        Oklab::from(color).chroma() >= HUED
    }

    /// Whether `color` shows `base`'s hue: it has a hue within an eighth of the circle of it.
    fn in_hue(color: Hsla, base: Hsla) -> bool {
        hued(color) && turn(color, base) <= 45.0
    }

    /// The xterm entries that read at `floor` on the opaque `band` on its side toward `text`,
    /// where a files tree ink may stand.
    fn reading(band: Hsla, text: Hsla, floor: f32) -> Vec<Hsla> {
        let toward_text = text.lightness() >= band.lightness();
        (16..=255)
            .map(|index| -> Hsla { xterm_rgb(index).into() })
            .filter(|&entry| {
                (entry.lightness() >= band.lightness()) == toward_text
                    && contrast(entry, band) >= floor - 0.005
            })
            .collect()
    }

    /// In every built-in theme, in 24-bit color and in xterm's 256, the part of a progress bar
    /// approved automatically stands apart from the track, so a complete bar reads full, and
    /// from the fill, so it shows how much was approved automatically.
    #[test]
    fn the_part_approved_automatically_reads_filled_and_apart() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for palette in [
                Palette::new(theme, None, None, Background::Bold),
                Palette::indexed(theme, None, None, Background::Bold),
            ] {
                for fill in [palette.accepted, palette.accent] {
                    let auto = shown(&palette, palette.auto_approved(fill));
                    let track = contrast(auto, shown(&palette, palette.hairline));
                    let apart = contrast(auto, shown(&palette, fill));
                    if track < 1.25 || apart < 1.1 {
                        failures.push(format!(
                            "{} indexed {}: {track:.2} from the track, {apart:.2} from the fill",
                            theme.name, palette.indexed
                        ));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every built-in theme, in 24-bit color and in xterm's 256, text on each of a hunk's
    /// solid colors reads at 4.5:1.
    #[test]
    fn ink_reads_on_every_hunk_color() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for palette in [
                Palette::new(theme, None, None, Background::Bold),
                Palette::indexed(theme, None, None, Background::Bold),
            ] {
                for tone in [
                    HunkTone::Open,
                    HunkTone::Approved,
                    HunkTone::Flagged,
                    HunkTone::Changed,
                ] {
                    let fill = palette.hunk_solid(tone);
                    let ink =
                        contrast(shown(&palette, palette.ink_on(fill)), shown(&palette, fill));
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

    /// In every built-in theme and diff style, in 24-bit color and in xterm's 256, the files
    /// tree's bands hold their floors against the files pane as the screen shows it.
    ///
    /// On a dark theme in 24-bit color the cursor reads at 3:1 and the shown file's band at 2:1;
    /// on a light one both are pale neutral grays, at 1.25:1 and 1.15:1.
    /// In 256 colors both are neutral grays between the pane and the theme's text, within three
    /// steps of lightness of their 24-bit bands, two ramp steps apart, and the shown file's band
    /// a ramp step from the pane.
    /// The shown file's band is always softer than the cursor, and in 24-bit color a hovered
    /// row fainter than either, so no other row looks selected.
    #[test]
    fn the_tree_bands_hold_their_floors() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        let neutral = |band: Hsla| Oklab::from(band).chroma() < 0.005;
        let level = |band: Hsla| band.to_rgb().to_bytes()[0];
        for theme in &themes {
            for background in BACKGROUNDS {
                let full = Palette::new(theme, None, None, background);
                for palette in [full, Palette::indexed(theme, None, None, background)] {
                    let surface = shown(&palette, palette.surface);
                    let against = |color: Hsla| contrast(color, surface);
                    let (cursor, shown_band) = (palette.cursor, palette.shown_cursor);
                    let mut fail = |what: &str| {
                        failures.push(format!(
                            "{} {background:?} indexed {}: {what}: cursor {:.2}, shown {:.2}",
                            theme.name,
                            palette.indexed,
                            against(cursor),
                            against(shown_band)
                        ));
                    };
                    if against(cursor) <= against(shown_band) {
                        fail("shown band not softer");
                    }
                    if (palette.light || palette.indexed)
                        && !(neutral(cursor) && neutral(shown_band))
                    {
                        fail("bands not neutral grays");
                    }
                    match (palette.indexed, palette.light) {
                        (false, false) => {
                            if against(cursor) < CURSOR_CONTRAST - 0.01
                                || against(shown_band) < SHOWN_CURSOR_CONTRAST - 0.01
                            {
                                fail("under the floor");
                            }
                        }
                        (false, true) => {
                            if (against(cursor) - LIGHT_CURSOR_CONTRAST).abs() > 0.02
                                || (against(shown_band) - LIGHT_SHOWN_CURSOR_CONTRAST).abs() > 0.02
                            {
                                fail("light bands not their gentle steps");
                            }
                        }
                        (true, _) => {
                            let text = palette.text.lightness();
                            let between = |band: Hsla| {
                                (band.lightness() - surface.lightness()) * (text - band.lightness())
                                    > 0.0
                            };
                            let near = |band: Hsla, wanted: Hsla| {
                                (band.lightness() - Oklab::from(fill_bytes(wanted)).l).abs()
                                    <= 3.0 * STEP
                            };
                            if !(between(cursor) && between(shown_band)) {
                                fail("bands not between the pane and the text");
                            }
                            if !(near(cursor, full.cursor) && near(shown_band, full.shown_cursor)) {
                                fail("bands far from their 24-bit bands");
                            }
                            if level(cursor).abs_diff(level(shown_band)) < 2 * RAMP_STEP {
                                fail("bands under two ramp steps apart");
                            }
                            if level(surface).abs_diff(level(shown_band)) < RAMP_STEP {
                                fail("shown band under a ramp step from the pane");
                            }
                        }
                    }
                    if !palette.indexed && against(palette.hover) >= against(shown_band) {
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

    /// In every built-in theme and diff style in xterm's 256 colors, the editor's overlays keep
    /// the cues they give in 24-bit color and stay calm.
    ///
    /// The selection lies at least a step of lightness from the editor's background toward the
    /// text, the flash a step beyond the selection, and the mark under each a step nearer the
    /// background than its overlay, still a step off it, the flash's a step beyond the
    /// selection's, so copying never darkens what is copied nor lightens a mark over its flash.
    /// The selection and the flash stand a step of lightness from each of the editor's fills,
    /// take neither of the files tree's bands' entries, and show on both bands at 1.3:1.
    /// Each of the four stays within an eighth of the circle of its 24-bit hue or turns gray,
    /// with no more than 0.02 more chroma, so a soft blue does not turn a vivid one.
    #[test]
    fn indexed_overlays_keep_the_editors_cues() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for background in BACKGROUNDS {
                let full = Palette::new(theme, None, None, background);
                let palette = Palette::indexed(theme, None, None, background);
                let show = |color: Hsla| shown(&palette, color);
                let toward = if palette.light { -1.0 } else { 1.0 };
                let editor = show(palette.background).lightness();
                let depth = |color: Hsla| (show(color).lightness() - editor) * toward / STEP;
                let (selection, flash) = (depth(palette.selection), depth(palette.copied));
                let (selection_mark, flash_mark) =
                    (depth(palette.selection_mark), depth(palette.copied_mark));
                let within =
                    |value: f32, low: f32, high: f32| (low - 1e-3..=high + 1e-3).contains(&value);
                let mut fail = |what: &str| {
                    failures.push(format!(
                        "{} {background:?}: {what}: steps selection {selection:.1}, mark \
                         {selection_mark:.1}, flash {flash:.1}, mark {flash_mark:.1}",
                        theme.name
                    ));
                };
                if selection < 1.0 - 1e-3 {
                    fail("selection not a step toward the text");
                }
                if flash < selection + 1.0 - 1e-3 {
                    fail("flash not a step beyond the selection");
                }
                if !within(selection_mark, 1.0, selection - 1.0) {
                    fail("selection's mark not a step nearer the background");
                }
                if !within(flash_mark, selection_mark + 1.0, flash - 1.0) {
                    fail("flash's mark out of place");
                }
                let fills = [
                    palette.background,
                    palette.band,
                    palette.selected_band,
                    palette.removed_line,
                    palette.added_line,
                    palette.quiet_line,
                    palette.moved_line,
                    palette.edited_line,
                    palette.raised,
                    palette.surface,
                ];
                let bands = [palette.cursor, palette.shown_cursor];
                for overlay in [palette.selection, palette.copied] {
                    if bands.map(fill_index).contains(&fill_index(overlay)) {
                        fail("an overlay takes a band's entry");
                    }
                    let lightness = show(overlay).lightness();
                    if fills
                        .iter()
                        .any(|&fill| (show(fill).lightness() - lightness).abs() < STEP - 1e-4)
                    {
                        fail("an overlay within a step of an editor's fill");
                    }
                    if bands
                        .iter()
                        .any(|&band| contrast(show(overlay), show(band)) < OVERLAY_CONTRAST - 0.01)
                    {
                        fail("an overlay does not show on a band");
                    }
                }
                for (overlay, base) in [
                    (palette.selection, full.selection),
                    (palette.selection_mark, full.selection_mark),
                    (palette.copied, full.copied),
                    (palette.copied_mark, full.copied_mark),
                ] {
                    let base: Hsla = fill_bytes(base).into();
                    let calm = Oklab::from(overlay).chroma()
                        <= Oklab::from(base).chroma() + CALM_CHROMA + 1e-4
                        && (!hued(overlay) || turn(overlay, base) <= 45.0);
                    if !calm {
                        fail(&format!("{overlay:?} not calm beside {base:?}"));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// A theme's own selection shows laid over the files tree's bands, in 24-bit color and in
    /// xterm's 256, where they would otherwise hide it.
    ///
    /// With a light gray selection on Catppuccin Latte the pale bands move off it: in 24-bit
    /// color the cursor to a darker gray and the shown file's band to a paler one, both at
    /// 1.3:1 from it; in 256 colors the cursor at 1.3:1 too, and the shown file's band, which a
    /// ramp step from the pane leaves no gray that far, on an entry of its own.
    /// The shown file's band stays softer than the cursor.
    /// Where a band has no gray that shows the selection within its gentle step from the pane,
    /// as Latte's shown file's band under its own cursor gray `#d1d1d1`, it stays as it is.
    /// A dark theme's bands already show its selection.
    #[test]
    fn a_theme_selection_shows_on_the_tree_bands() {
        let (themes, _) = theme::all(None);
        // A theme, its own selection, and whether the shown file's band shows it in 24-bit color.
        let cases = [
            ("catppuccin-latte", 0x00c6_c6c6, true),
            ("catppuccin-latte", 0x00d1_d1d1, false),
            ("one-dark", 0x003e_4452, true),
        ];
        let mut failures = Vec::new();
        for (name, selection, shown_shows) in cases {
            let mut theme = themes
                .iter()
                .find(|theme| theme.name == name)
                .unwrap()
                .clone();
            let unset = Palette::new(&theme, None, None, Background::Bold);
            theme.ui.selection = Some(rgb(selection).into());
            for background in BACKGROUNDS {
                for palette in [
                    Palette::new(&theme, None, None, background),
                    Palette::indexed(&theme, None, None, background),
                ] {
                    let show = |color: Hsla| shown(&palette, color);
                    let shows = |band: Hsla| contrast(show(band), show(palette.selection));
                    let mut fail = |what: &str| {
                        failures.push(format!(
                            "{name} {selection:06x} {background:?} indexed {}: {what}: cursor \
                             {:.2}, shown {:.2}",
                            palette.indexed,
                            shows(palette.cursor),
                            shows(palette.shown_cursor)
                        ));
                    };
                    let entry = fill_index(palette.selection);
                    if palette.indexed
                        && [palette.cursor, palette.shown_cursor]
                            .iter()
                            .any(|&band| fill_index(band) == entry)
                    {
                        fail("a band takes the selection's entry");
                    }
                    if shows(palette.cursor) < OVERLAY_CONTRAST - 0.01 {
                        fail("the cursor hides the selection");
                    }
                    let against = |band: Hsla| contrast(show(band), show(palette.surface));
                    if against(palette.shown_cursor) >= against(palette.cursor) {
                        fail("the shown file's band not softer than the cursor");
                    }
                    let shown_band = palette.shown_cursor;
                    if !palette.indexed
                        && if shown_shows {
                            shows(shown_band) < OVERLAY_CONTRAST - 0.01
                        } else {
                            shown_band != unset.shown_cursor
                        }
                    {
                        fail("the shown file's band hides the selection or moved for nothing");
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every built-in theme and diff style in xterm's 256 colors, the terminal's pass that
    /// makes text read keeps the theme's text and syntax colors on their side of the
    /// selection, the flash and the marks under them, as it did with main's overlays: it may
    /// lift a color further from an overlay, but never turns light text dark on a dark theme
    /// nor dark text light on a light one, so copying never flips what is copied.
    #[test]
    fn indexed_overlays_keep_the_text_on_its_side() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for background in BACKGROUNDS {
                let palette = Palette::indexed(theme, None, None, background);
                let show = |color: Hsla| shown(&palette, color);
                let inks: Vec<Hsla> = theme
                    .syntax
                    .values()
                    .copied()
                    .chain([palette.text])
                    .collect();
                for overlay in [
                    palette.selection,
                    palette.selection_mark,
                    palette.copied,
                    palette.copied_mark,
                ] {
                    let behind = show(overlay).lightness();
                    let side = |color: Hsla| show(color).lightness() >= behind;
                    for &ink in &inks {
                        let read = readable(ink, overlay, palette.background, show);
                        if side(read) != side(ink) {
                            failures.push(format!(
                                "{} {background:?}: {ink:?} turns {read:?} on {overlay:?}",
                                theme.name
                            ));
                        }
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every built-in theme and diff style, in 24-bit color and in xterm's 256, a file's and
    /// a folder's ink in each review state, and the change kind's, on either band reads at 3:1
    /// there in the colors the screen shows, an open name on a light theme's pale band at
    /// 4.5:1, so its pass leaves it as it is, and still at 3:1 under the selection and the
    /// copy's flash laid over it, as that pass makes text read.
    ///
    /// In 256 colors each state's ink keeps its state's hue or is a gray: every state but the
    /// open one, the theme's text, keeps its hue wherever an entry in it reads on the band's
    /// side toward the text, and the open state stays as muted as its color, so a near-gray
    /// text never turns a saturated violet.
    #[test]
    fn tree_inks_read_on_their_band_and_the_selection() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for background in BACKGROUNDS {
                for palette in [
                    Palette::new(theme, None, None, background),
                    Palette::indexed(theme, None, None, background),
                ] {
                    let show = |color: Hsla| shown(&palette, color);
                    let editor = palette.background;
                    for band in [palette.cursor, palette.shown_cursor] {
                        let mut inks = Vec::new();
                        for progress in INK_ORDER {
                            for folder in [false, true] {
                                let ink = palette.progress_ink(progress, folder, Some(band));
                                inks.push((ink, Some(progress)));
                            }
                        }
                        inks.push((palette.tree_ink(palette.kind_modified, band), None));
                        for (ink, progress) in inks {
                            let floor =
                                progress.map_or(LEGIBLE, |progress| palette.ink_floor(progress));
                            let on_band = contrast(show(ink), show(band));
                            let mut reads = vec![on_band];
                            for overlay in [palette.selection, palette.copied] {
                                let read = readable(ink, overlay, editor, show);
                                reads.push(contrast(show(read), show(overlay)));
                            }
                            if on_band < floor - 0.01
                                || reads.iter().any(|&read| read < LEGIBLE - 0.01)
                            {
                                failures.push(format!(
                                    "{} {background:?} indexed {}: {ink:?} on band, \
                                     selection, flash {reads:.2?}",
                                    theme.name, palette.indexed
                                ));
                            }
                            let Some(progress) = progress.filter(|_| palette.indexed) else {
                                continue;
                            };
                            let color = palette.progress(progress);
                            let entries = reading(show(band), palette.text, floor);
                            let keeps = in_hue(ink, color)
                                || !hued(ink)
                                    && (progress == Progress::Open
                                        || !hued(color)
                                        || !entries.iter().any(|&entry| in_hue(entry, color)));
                            let muted = progress != Progress::Open
                                || Oklab::from(ink).chroma()
                                    <= Oklab::from(color).chroma() + CALM_CHROMA;
                            if !(keeps && muted) {
                                failures.push(format!(
                                    "{} {background:?}: {progress:?} {color:?} shows as {ink:?} \
                                     on {band:?}",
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

    /// In every built-in theme and diff style in xterm's 256 colors, on either band, the
    /// review states' inks stay apart where xterm leaves room: a state chosen after another
    /// stands 20 degrees in hue from its ink wherever their colors stand that far apart, a red
    /// against an orange, and takes an entry of its own wherever their 24-bit inks differ,
    /// unless no entry of its hue or gray that reads on the band allows it.
    #[test]
    fn tree_inks_keep_their_states_apart() {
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
                        let inks = INK_ORDER.map(|progress| {
                            let ink = palette.progress_ink(progress, folder, Some(band));
                            (
                                progress,
                                ink,
                                full.progress_ink(progress, folder, Some(full_band)),
                            )
                        });
                        for (later, &(progress, ink, full_ink)) in inks.iter().enumerate() {
                            let color = palette.progress(progress);
                            let family: Vec<Hsla> =
                                reading(band, palette.text, palette.ink_floor(progress))
                                    .into_iter()
                                    .filter(|&entry| !hued(entry) || in_hue(entry, color))
                                    .collect();
                            for &(other, other_ink, other_full) in &inks[..later] {
                                let apart = turn(palette.progress(other), color) >= 20.0;
                                let turned = |entry: Hsla| {
                                    hued(entry) && hued(other_ink) && turn(entry, other_ink) >= 20.0
                                };
                                if apart
                                    && hued(other_ink)
                                    && !turned(ink)
                                    && family.iter().any(|&entry| turned(entry))
                                {
                                    failures.push(format!(
                                        "{} {background:?} folder {folder}: {progress:?} {ink:?} \
                                         near {other:?} {other_ink:?}",
                                        theme.name
                                    ));
                                }
                                let taken: Vec<u8> = inks[..later]
                                    .iter()
                                    .map(|&(_, ink, _)| fill_index(ink))
                                    .collect();
                                if fill_index(ink) == fill_index(other_ink)
                                    && distance(full_ink, other_full) >= 2.0
                                    && family
                                        .iter()
                                        .any(|&entry| !taken.contains(&fill_index(entry)))
                                {
                                    failures.push(format!(
                                        "{} {background:?} folder {folder}: {progress:?} shares \
                                         {other:?}'s {ink:?}",
                                        theme.name
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// In every built-in theme and diff style in xterm's 256 colors, a changed word's mark, on
    /// each fill it can stand on, keeps its 24-bit hue or turns gray, never another hue, so a
    /// removed word's red never turns brown.
    ///
    /// It takes none of its row's, the other mark's or the overlays' entries, and stands a step
    /// of lightness from its row and from the marks under the selection and the flash wherever
    /// an entry of its hue or a gray does, so a word partly selected shows where the selection
    /// ends.
    #[test]
    fn indexed_marks_keep_their_hue_and_stand_apart() {
        let (themes, _) = theme::all(None);
        let mut failures = Vec::new();
        for theme in &themes {
            for background in BACKGROUNDS {
                let palette = Palette::indexed(theme, None, None, background);
                let show = |color: Hsla| shown(&palette, color);
                let overlays = [
                    palette.selection,
                    palette.selection_mark,
                    palette.copied,
                    palette.copied_mark,
                ]
                .map(fill_index);
                let marks = [
                    (palette.removed_line, palette.kind_deleted),
                    (palette.added_line, palette.kind_added),
                    (palette.moved_line, palette.moved),
                    (palette.background, palette.kind_deleted),
                    (palette.background, palette.kind_added),
                    (palette.background, palette.moved),
                    (palette.background, palette.faint),
                ];
                let behinds = [
                    palette.edited_line,
                    palette.quiet_line,
                    palette.background,
                    palette.band,
                    palette.selected_band,
                ];
                for (line, hue) in marks {
                    for behind in behinds.into_iter().chain([line]) {
                        let fill = palette.mark(line, hue);
                        let base: Hsla = fill_bytes(fill).into();
                        let family =
                            |entry: Hsla| !hued(entry) || (hued(base) && in_hue(entry, base));
                        let word = palette.distinct_mark(
                            palette.mark(palette.added_line, palette.kind_added),
                            behind,
                            None,
                        );
                        for beside in [None, Some(word)] {
                            let mark = palette.distinct_mark(fill, behind, beside);
                            let avoided: Vec<u8> = [fill_index(behind)]
                                .into_iter()
                                .chain(beside.map(fill_index))
                                .chain(overlays)
                                .collect();
                            let spaced = |entry: Hsla| {
                                [behind, palette.selection_mark, palette.copied_mark]
                                    .iter()
                                    .all(|&fill| {
                                        (entry.lightness() - show(fill).lightness()).abs() >= STEP
                                    })
                            };
                            let room = (16..=255)
                                .filter(|index| !avoided.contains(index))
                                .map(|index| -> Hsla { xterm_rgb(index).into() })
                                .any(|entry| family(entry) && spaced(entry));
                            let mut fail = |what: &str| {
                                failures.push(format!(
                                    "{} {background:?}: {base:?} on {behind:?} shows as \
                                     {mark:?}: {what}",
                                    theme.name
                                ));
                            };
                            if !family(mark) {
                                fail("another hue");
                            }
                            if avoided.contains(&fill_index(mark)) {
                                fail("a neighbor's entry");
                            }
                            if room && !spaced(mark) {
                                fail("within a step of its row or an overlay's mark");
                            }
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
