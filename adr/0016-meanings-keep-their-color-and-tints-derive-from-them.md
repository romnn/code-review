# 16. Meanings keep their color in every theme, and tints and marks derive from them

**Status:** accepted · **Date:** 2026-12-01

## Context

A theme file names each meaning in its own slot: `[ui] note`, `[review]` open, done, flagged and
changed, `[kind]` added, modified, deleted, renamed, moved, type and quiet, and `[diff]` line
backgrounds, plain text colors and signs. Nothing held a meaning to one color across themes.
Modified files were blue in most themes but yellow in GitHub's; changed-since-reviewed was
orange in some and purple in others; Rosé Pine colored added code and approved files a teal,
since its palette has no green; Terafox's green was a teal and its move a pink; Solarized's
olive green and blue looked alike as letters.

The painter also needs colors no theme names: a changed word's mark, a moved line, a line
changed in place, the soft style's lines, the selection, the copy's flash, the files tree's
cursor and the signs on their lines. Hand-picking them in every theme multiplies what each theme
must maintain. Deriving them by mixing toward the surface, searching for a contrast or fitting
a gamut turned hues (a moved line in Terafox read blue, an added word under the flash cyan),
rewrote syntax colors under the selection, and still left text unreadable under the flash.

## Decision

- **Every meaning has one color family in every theme:** added and approved green, removed,
  deleted and flagged red, modified blue, changed since reviewed orange, a note and partly
  reviewed yellow, renamed cyan and moved purple. Each slot is the theme's own palette color of
  that name, as is. A slot moves away from it only where the palette's color reads as another
  name (a teal green, a pink red, a peach yellow, a periwinkle violet), where it misses its
  contrast floor, or where two letters would look alike, and then as little as it must, its
  chroma kept; where a palette has no color of the name, such as Rosé Pine's green and orange,
  the theme file makes one at the palette's lightness and chroma. The theme file says so in a
  comment beside each such slot.
- **Floors:** the files tree's letters, review states and a note show at 3:1 on what they stand
  on, and plain red and green text reads at 4.5:1. A yellow at 3:1 on a light theme is the
  deepest gold that still reads yellow, never brown.
- **Letters stay apart at their size.** A, M and D are told apart by a distance in Oklab
  weighted as small marks are seen, which lose most of their blue and yellow and some of their
  red and green: Solarized's blue and olive, apart in hue, look alike there. Renamed's cyan lies
  between green and blue, so in the themes that keep all three at one lightness it stays the
  theme's cyan rather than turn murky.
- **Every fill that carries a meaning is a theme color made lighter or darker by a few fixed
  steps.** A step
  is 0.05 of Oklab lightness (`paint::palette::STEP`), toward the text color: lighter on a dark
  theme, darker on a light one. A color made darker is a shade of it, as if mixed with black,
  and one made lighter a tint, as if mixed with white (`Hsla::with_lightness`), so its hue is
  kept and it never leaves its family; a tint sRGB cannot show at full chroma keeps less of
  it, never another hue. There is no other rule:
  - a moved line is the move's purple and a line changed in place the modified blue, 2 steps
    from the editor's background;
  - a changed word's mark is `[kind]`'s deleted red or added green 1 step beyond the line it
    stands on, and an inserted token on a line changed in place, a hunk's or a move's, 1 step
    beyond an added line;
  - the part of a progress bar approved automatically is the bar's fill 2.5 steps toward the
    background, the one fill made quieter rather than stronger, so the bar still reads full
    and the share stays apart from the fill, also in 256 colors;
  - the selection is the accent 4 steps from the editor's background, beyond the line
    backgrounds, so selected code stands out from them as from unchanged code, and the copy's
    flash the accent a step further; a mark or find match under either is it a step nearer
    the background, so all of it reads as selected;
  - the files tree's bands are the one fill set by contrast rather than by a count of steps,
    since a fixed count reads strongly in some themes and not at all in others. On a dark
    theme the cursor is the accent stepped from the files pane until it reads at 3:1 against
    it, WCAG's floor for a control's state, and the row of the file whose diff shows the
    accent at 2:1 while the diff has the keys. On a light theme both are pale neutral grays, a
    gentle step darker than the pane, the cursor at 1.25:1 and the shown file's band at 1.15:1,
    since a band at 3:1 there is a heavy slate behind the names' dark inks: the accent bar and
    the bold name mark the row, the names keep their colors on it, an open name reads at
    4.5:1, and the selection and the flash, light blues, show on it at 1.3:1. Where a theme
    sets its own selection that a pale band would hide, the band moves in lightness, still a
    neutral gray, to the nearest that shows it at 1.3:1, the cursor darker but short of 2:1
    against the pane and the shown file's band paler but at least 1.05:1, so the shown file's
    band stays the softer; a band with no such gray stays as it is. A terminal of 256
    colors takes a neutral gray for each, since the names on a band carry the review states'
    colors and a colored band only competes with them. Of xterm's grays, the cube's six and the
    ramp's 24, between the pane and the text, the cursor is the one nearest its 24-bit band in
    Oklab lightness with room under it for the shown file's band, and that band the gray under
    it nearest its own, two ramp steps from the cursor and one from the pane. Of the bands and
    the editor's overlays, whichever is pinned comes first and the other shows on it at 1.3:1:
    a light theme's pale bands are pinned near their 24-bit grays, so the selection and the
    flash then keep off them, while a dark theme's bands lie at the overlays' own lightness, so
    the overlays come first, as they would be with no files tree, and the bands take the
    nearest of the grays that show them. A theme's own selection is pinned too, and the bands
    keep off its entry. Bands kept in the accent's hue were rejected: they left only saturated
    entries, louder than the theme's own muted bands, and the reds, oranges and yellows of the
    names too few entries that read on them.
    The row's inks read at 3:1 on its band, made lighter or darker toward the theme's
    text where they do not, so they read on the selection laid over it too; in 256 colors
    each takes, of the entries that read at 3:1 on that side of the band and keep its color's
    hue, within an eighth of the circle, or are grays, the nearest in Oklab, so a muted color
    such as a light theme's open name takes a gray rather than a saturated violet. The nearest
    entry to a lifted ink can fall just below the floor, and the terminal would step it to
    white. On a band the review states' inks are chosen together, the open state first, then
    flagged, changed, partly reviewed and approved, each passing over the entries the states
    before it took while it can, then standing 20 degrees in hue from the inks of the states
    before it whose colors stand that far apart, so changed's orange stays apart from flagged's
    red, an approved green does not turn khaki beside a partly reviewed yellow, and states the
    theme tells apart stay apart. That row also carries the accent as a bar at its left edge,
    so it is found by its shape as well as its color, and a row under the pointer is the pane
    a step toward the text, fainter than either band;
  - the soft style moves the line backgrounds halfway back to the editor's in lightness, and
    the bold style a hunk not selected 0.35 of the way.

  Signs and the plain style's red and green are the theme's own; where a theme file's plain
  red or green would read below 4.5:1 on the editor's background, it is made to read there.
  Chrome that carries no meaning, such as the selected approved hunk's band, mixes the
  theme's grays as before.
- **Readability is decided once, on the colors that reach the screen.** The painter hands the
  front ends the theme's colors; each front end decides, glyph by glyph, on the background
  that glyph actually ends up on (its line, a mark, the selection, the flash, the cursor's
  row, a hover fill), with the text between styled runs included: a color that reads there
  at least as well as it does on the editor's background, counted up to 3:1, stays as the
  theme gives it, so nothing on the editor's own background ever changes, even a comment some
  themes keep below 3:1 there. Any other is made lighter or darker a step at a time, away
  from that background whatever theme it belongs to, its hue kept, until it does
  (`paint::readable`). Away from the background means on the side of it the color stands
  on, lighter or darker, while that side can read, so a light gold on a gray-blue flash gets
  lighter rather than brown. review-tui does it in `Painter::finish`, over the finished frame
  and on the colors the terminal shows, to every glyph of text but those under a veil and
  graphics a draw function marks as such (a hunk's bar, a rule, a theme's swatch), which keep
  their colors. review-gui does it piece by piece, where it draws each: a line's runs as it
  turns them into text, a sign, a number, a clip marker, the whole-file buffer's marker and
  number on their line, and a piece of text on a row the selection takes part of, against
  the selection's tint. The files tree's letters, names and states hold 3:1 on every fill a
  row has in 24-bit color (`Palette::legible`), under the pointer's hover fill too, and on
  the selection's tint where a selection takes part of the row. main lifted syntax colors on tints, marks
  and the selection to 3:1 with a contrast search, before the selection and the terminal's
  colors were known.
- **A note stands on the band,** its yellow on its text and bar. A band of the note's yellow
  would turn olive or brown on a dark theme, and a gray step from the band either takes a light
  theme's gold, already at its 3:1 floor, below it or lands on the editor's own background.
- **A theme file may set `[ui] selection`,** which replaces the derived selection; no built-in
  theme does, and no other derived color can be set.
- **A terminal of 256 colors** uses the nearest xterm entries in Oklab
  (`color::xterm`) and draws the soft style and unselected hunks with the bold fills.
  `Palette::indexed` reserves the entries of fixed fills using the exact RGB bytes that
  reach the terminal, and the derived lines take the nearest free ones. The front ends resolve
  a palette once and keep it while the theme, the diff style's fills, the configured colors
  and the terminal's colors stay as they are (`PaletteCache`). The selection, the flash and
  the marks under them keep the editor's cues: the selection a step of lightness toward the
  text from the editor's background, the flash a step beyond the selection, and each mark a
  step nearer the background than its overlay, the flash's a step beyond the selection's.
  Each also keeps the theme's text on its side, white reading at 3:1 on a dark theme's
  overlay and black on a light one's, so the terminal's pass that makes text read lifts it
  further rather than turning light text dark, and the selection leaves a step beyond it for
  a flash that does; where xterm has no blue that light, the flash is a gray, as `#949494` in
  Catppuccin Mocha. The selection and the flash also stand a step from the editor's fills and
  show on the bands as above, and each overlay a step from those beside it. Of the entries
  that do, each takes one within an eighth of the circle of its own hue
  or a gray, with no more than 0.02 more chroma than in 24-bit color, so a soft blue
  selection does not turn a vivid teal: the nearest in hue first, five degrees weighed as a
  step of lightness, then in lightness, a slate blue rather than a teal. Where no entry does
  all of that, the one that misses the fewest of those neighbors takes its place, and the cues
  go last. A changed word takes an entry other than its actual row fill's, the other
  mark's and the overlays', in its own hue or a gray, a step of lightness from its row and
  from the marks under the overlays where its hue has room, so a word partly selected shows
  where the selection ends and a red mark never turns brown. Explicit theme and user fills
  keep their own nearest entries, so a pair of fixed colors can still share one. Text is
  made to read on the colors the terminal actually shows.
- **A hunk's bar is one color per state,** selected or not
  ([ADR 7](0007-a-hunk-shows-its-review-state-in-its-bar.md)).
- **The plain style is main's:** red and green text from the `*_text` slots and no line
  backgrounds.

## Consequences

- A theme maintains only its named colors; changing a meaning's color moves every mark, line,
  sign and overlay made from it.
- A comment that is dim on the editor's background reads at least as well on a changed line,
  a mark or the selection, a little brighter there than on unchanged code.
- Under the selection a changed word shows as a darker or lighter selection, not in its red or
  green, so all of the selection reads as selected.
- A theme file can still color a meaning off its family; `theme::tests` holds the built-in
  themes to their families, floors and letter distances, and `paint::palette::tests` sweeps
  every theme in every diff style for derived fills in their base's family and apart from
  each other, for readable colors reaching their floor in 24-bit color and in 256, and in 256
  for the editor's cues, the bands' floors and grays, and the inks' and marks' hues. The
  model's tests check that the painter keeps the theme's colors under marks, the selection
  and the flash and that the files tree reads on every fill; review-tui's tests check every
  glyph of text in rendered frames, in 24-bit color each at its own color's floor and in 256
  at the theme's weakest text's, and verify distinct fills in rendered indexed frames.
  review-gui's tests check the runs it draws a line of code in.
- The meanings no longer follow each palette's naming where it names a teal green or a pink red.

## Alternatives

- **Tints mixed from a surface toward a meaning's hue, with a contrast search that lifted the
  text on them.** It turned hues, rewrote syntax colors under the selection, and gave no simple
  account of any one color.
- **A derived note band of the note's yellow.** Brown on dark themes.
- **Hand-picked marks, tints and overlays per theme.** Eight more colors in each of fifteen
  themes to keep in step.
- **Marks in the plain text colors.** Some themes' plain greens, such as Nordfox's sage, turn
  olive when made darker.
- **A gray selection 2 steps from the background, and no rewritten colors.** It barely showed
  in Rosé Pine Dawn, and comments on it and on changed lines fell to 1.0–2.1:1.
- **Readability decided by the painter, before the selection, the cursor's row, a hover fill
  and the terminal's colors are known.** A note's gold kept its color on the selection at
  1.45–1.73:1, a GitHub Dark comment read at 3.35:1 before the terminal's colors and 2.32
  after, and colors that read in 256 were changed for 24-bit reasons.
- **Signs 11 steps from the background.** They replaced a theme file's own sign even where it
  read.
- **A note band a gray step from the band.** Toward the text it takes the light themes' gold
  from 3.0 to 2.6:1; away from it, it lands on the editor's own background, 0.0–1.5 apart in
  GitHub Light and the dark themes, so it no longer reads as a band.
- **The bands, or the overlays, first in every theme of 256 colors.** Overlays first turned
  Catppuccin Latte's pale cursor a slate `#6c6c6c` to show its light blue selection; bands
  first pushed One Dark's selection to a pale `#87afd7`, on which selected text turns dark.
- **Marks under the overlays that keep clear of every changed word's mark, so that the marks
  never move.** In a dark theme the changed words' marks fill the lightness the overlays'
  marks need, so each changed word keeps a step from them instead, in its own hue or a gray.

## References

- `crates/review-ui/src/color.rs` (`Hsla::with_lightness`, `xterm`)
- `crates/review-ui/src/paint/palette.rs` (`STEP` and the step counts, `Palette::new`,
  `Palette::indexed`, `PaletteCache`, `mark`, `distinct_mark`, `readable`, `legible`, and its
  tests)
- `crates/review-tui/src/draw/painter.rs` (`Painter::finish`) and `color.rs` (`Colors::text`)
- `crates/review-gui/src/app/ink.rs` (`readable_runs`) and `render.rs`'s files tree rows
- `crates/review-ui/src/theme.rs` (`meanings_keep_their_colors`, `meanings_reach_their_floors`,
  `letters_stay_apart`)
- `crates/review-ui/src/model/tests.rs` (`marked_words_show_on_marks_in_the_themes_colors`,
  `selection_and_flash_change_only_backgrounds`,
  `the_buffer_keeps_syntax_colors_under_the_selection`, `the_tree_reads_on_every_fill`)
- `crates/review-tui/src/app.rs` (`every_glyph_reads_where_it_is_drawn`)
- `crates/review-ui/themes/`
