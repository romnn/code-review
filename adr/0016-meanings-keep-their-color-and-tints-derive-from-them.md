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
  - a changed word's mark is `[kind]`'s deleted red, added green or the move's purple 1 step
    beyond the line it stands on, and an inserted token on a line changed in place 1 step
    beyond an added line;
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
    4.5:1, and the selection and the flash, light blues, show on it at 1.3:1. A terminal of 256
    colors takes a neutral gray for each, since the names on a band carry the review states'
    colors and a colored band only competes with them, of xterm's grays, the cube's six and
    the ramp's 24, between the pane and the text. On a dark theme, after the editor's
    overlays and not their entries, the shown file's band reads at 1.4:1 against the pane,
    softer than the cursor and two ramp steps from it, and the cursor leaves it that room;
    each band is the one nearest in Oklab lightness to the theme's own band among the grays
    that leave the most review states an ink in their hue, and of those the grays at 1.3:1
    from the selection and the flash. On a light theme the bands come first: the cursor is the
    gray nearest the theme's pale band among those where every review state's ink keeps its
    hue and flagged's and changed's stand 20 degrees apart, else the palest where the most of
    that holds, and the shown file's band the darkest gray two ramp steps paler and a step
    from the pane; the selection and the flash then take entries at 1.3:1 from both bands,
    the flash at 1.3:1 from the selection too. Bands kept in the accent's hue were rejected: they left only
    saturated entries, louder than the theme's own muted bands, and the reds, oranges and
    yellows of the names too few entries that read on them.
    The row's inks read at 3:1 on its band, made lighter or darker toward the theme's
    text where they do not, so they read on the selection laid over it too; in 256 colors
    each takes the nearest entry that reads at 3:1 on that side of the band, in its color's
    hue where xterm has one, within an eighth of the circle, and else a gray; where entries
    within a twelfth of the circle read it takes the nearest of those with hue weighed
    double, so an approved green does not turn khaki beside a partly reviewed yellow. The
    nearest entry to a lifted ink can fall just below the floor, and the terminal would step
    it to white. On a band the review states' inks are chosen together, the open state first,
    then flagged, changed, partly reviewed and approved, each standing 20 degrees in hue from
    the inks of the states before it whose colors stand that far apart, then passing over the
    entries those took, while it can, so changed's orange stays apart from flagged's red and
    states the theme tells apart stay apart. That row also
    carries the accent as a bar at its left edge, so it is found by its shape as well as its
    color, and a row under the pointer is the pane a step toward the text, fainter than either
    band;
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
  reach the terminal. Derived line, cursor, selection and copy fills take the nearest entry
  that keeps them distinguishable where they can meet; the selection, the flash and the marks
  under them stay within an eighth of the circle of their own hue or turn gray, with no more
  than 0.02 more chroma than in 24-bit color, where that keeps them apart, so a soft blue
  selection does not turn a vivid teal or a teal-gray flash a pink. The selection and the
  flash take the nearest such entry in hue first, five degrees weighed as a step of
  lightness, then in lightness, a slate blue rather than a teal; the marks the nearest. On a
  dark theme the editor's fills and overlays are reserved first, as they would be with no
  files tree, and the tree's bands then avoid only the entries of the overlays laid over
  them, the selection and the flash, so a band never moves an overlay and either still shows
  on it as another color; a light theme's pale bands come first instead, and the selection
  and the flash show on them. A changed word takes a different
  entry from its actual row fill and the selection over it. The overlays and the marks
  under them prefer a step of lightness separation where xterm has room for it. Explicit
  theme and user fills keep their own nearest entries, so a pair of fixed colors can still
  share one. Text is made to read on the colors the terminal actually shows.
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
  each other, and for readable colors reaching their floor in 24-bit color and in 256. The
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

## References

- `crates/review-ui/src/color.rs` (`Hsla::with_lightness`, `xterm`)
- `crates/review-ui/src/paint/palette.rs` (`STEP` and the step counts, `Palette::new`,
  `Palette::indexed`, `mark`, `under`, `readable`, `legible`, and its tests)
- `crates/review-tui/src/draw/painter.rs` (`Painter::finish`) and `color.rs` (`Colors::text`)
- `crates/review-gui/src/app/ink.rs` (`readable_runs`) and `render.rs`'s files tree rows
- `crates/review-ui/src/theme.rs` (`meanings_keep_their_colors`, `meanings_reach_their_floors`,
  `letters_stay_apart`)
- `crates/review-ui/src/model/tests.rs` (`marked_words_show_on_marks_in_the_themes_colors`,
  `selection_and_flash_change_only_backgrounds`,
  `the_buffer_keeps_syntax_colors_under_the_selection`, `the_tree_reads_on_every_fill`)
- `crates/review-tui/src/app.rs` (`every_glyph_reads_where_it_is_drawn`)
- `crates/review-ui/themes/`
