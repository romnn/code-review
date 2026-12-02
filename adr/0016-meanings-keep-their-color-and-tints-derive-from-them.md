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
- **Every other color is a theme color made lighter or darker by a few fixed steps.** A step
  is 0.05 of Oklab lightness (`paint::palette::STEP`), toward the text color: lighter on a dark
  theme, darker on a light one. A color made darker is a shade of it, as if mixed with black,
  and one made lighter a tint, as if mixed with white (`Hsla::with_lightness`), so its hue is
  kept, it stays in sRGB, and it never leaves its family. There is no other rule:
  - a moved line is the move's purple and a line changed in place the modified blue, 2 steps
    from the editor's background;
  - a changed word's mark is `[kind]`'s deleted red, added green or the move's purple 1 step
    beyond the line it stands on, and an inserted token on a line changed in place 1 step
    beyond an added line;
  - a sign is the theme's sign color, or the move's, 11 steps from the editor's background,
    which reads at 4.5:1 on its line;
  - the selection is the accent 4 steps from the editor's background, beyond the line
    backgrounds, so selected code stands out from them as from unchanged code, and the copy's
    flash the accent a step further; a mark or find match under either is it a step nearer
    the background, so all of it reads as selected;
  - the files tree's cursor is the raised gray 1 step from the files pane, and the letters,
    names and states on it are their colors 1 step further, so they read there as well as on
    the pane;
  - the soft style moves the line backgrounds halfway back to the editor's in lightness, and
    the bold style a hunk not selected 0.35 of the way.
- **A theme's color is rewritten only where it would not read.** Syntax colors, the plain
  style's red and green and the text keep the theme's colors wherever they read at 3:1, as every
  one does on the editor's background, where they are never touched. On a line background, a
  mark, the selection or the flash, one that would read below 3:1, such as a dim comment, is
  made lighter or darker toward the text color a step at a time, its hue kept, until it reads
  (`Palette::readable`). main did the same for syntax colors with a contrast search; this is
  the same rule in steps.
- **A note stands on the band,** its yellow on its text and bar. A band of the note's yellow
  would turn olive or brown on a dark theme, and a gray step from the band either takes a light
  theme's gold, already at its 3:1 floor, below it or lands on the editor's own background.
- **A theme file may set `[ui] selection`,** which replaces the derived selection; no built-in
  theme does, and no other derived color can be set.
- **A terminal of 256 colors** maps each color to the nearest of xterm's in Oklab and draws the
  soft style and a hunk not selected as bold, since its palette holds no softer tints.
- **A hunk's bar is one color per state,** selected or not
  ([ADR 7](0007-a-hunk-shows-its-review-state-in-its-bar.md)).
- **The plain style is main's:** red and green text from the `*_text` slots and no line
  backgrounds.

## Consequences

- A theme maintains only its named colors; changing a meaning's color moves every mark, line,
  sign and overlay made from it.
- A comment that is dim on the editor's background reads at 3:1 on a changed line or the
  selection, a little brighter there than on unchanged code.
- Under the selection a changed word shows as a darker or lighter selection, not in its red or
  green, so all of the selection reads as selected.
- A theme file can still color a meaning off its family; `theme::tests` holds the built-in
  themes to their families, floors and letter distances, `paint::palette::tests` sweeps every
  theme in every diff style for derived colors in their base's family, inks at their floors,
  lines and marks apart, and code readable on every derived background, and the model's tests
  measure what is painted: marked words, the selection and the flash in the diff and the
  file's buffer, and the files tree's cursor. review-tui's tests do the same for the colors a
  256-color terminal shows.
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
- **A note band a gray step from the band.** Toward the text it takes the light themes' gold
  from 3.0 to 2.6:1; away from it, it lands on the editor's own background, 0.0–1.5 apart in
  GitHub Light and the dark themes, so it no longer reads as a band.

## References

- `crates/review-ui/src/color.rs` (`Hsla::with_lightness`)
- `crates/review-ui/src/paint/palette.rs` (`STEP` and the step counts, `Palette::new`,
  `Palette::indexed`, `mark`, `readable`, `cursor_ink`, and its tests; `readable_layer` in
  `paint/code.rs`)
- `crates/review-ui/src/theme.rs` (`meanings_keep_their_colors`, `meanings_reach_their_floors`,
  `letters_stay_apart`)
- `crates/review-ui/src/model/tests.rs` (`marked_words_stay_readable`,
  `selection_and_flash_keep_code_readable`,
  `the_buffer_keeps_syntax_colors_under_the_selection`, `the_tree_reads_on_its_cursor`)
- `crates/review-tui/src/color.rs` (`nearest_indexed`, `indexed_lines_stay_apart_and_readable`)
- `crates/review-ui/themes/`
