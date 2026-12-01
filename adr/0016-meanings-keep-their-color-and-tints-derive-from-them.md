# 16. Meanings keep their color in every theme, and tints and marks derive from them

**Status:** accepted · **Date:** 2026-12-01

## Context

A theme file names each meaning in its own slot: `[ui] note`, `[review]` open, done, flagged and
changed, `[kind]` added, modified, deleted, renamed, moved, type and quiet, and `[diff]` line
backgrounds, plain text colors and signs. Nothing held a meaning to one color across themes.
Modified files were blue in most themes but yellow in GitHub's; changed-since-reviewed was
orange in some and purple in others; Rosé Pine colored added code and approved files a teal,
since its palette has no green, and gave modified files renamed's cyan; Terafox's green was a
teal and its move a pink; Solarized's olive green and blue looked alike as letters. Overlays had
constants of their own, an sRGB share or an alpha, so a changed word's mark, a note's band, the
selection and the copy's flash were as strong as each theme's colors happened to make them.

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
- **Syntax colors are the theme's own, and fixed.** On a tint, a syntax color too close to it
  turns only lighter or darker until it reads at 3:1, its hue kept (`theme::legible`, in Oklab).
- **Line tints are the theme's own,** `[diff] removed_line` and `added_line`, a calm wash in the
  theme's warmth that reads clearly red or green. The soft style fades them toward the editor's
  background with their hue kept and never so far that a line stops showing (`theme::fade`), and
  the bold style fades the other hunks' lines less far while one is selected.
- **Everything else steps from a surface toward a meaning's color** (`theme::tint`): a fixed
  `Shade` per role, a share of the way from the background's lightness toward the text's and a
  fixed chroma of the meaning's hue, keeping the surface's own color but for what lies opposite
  that hue, so a warm theme stays warm. Dark and light themes have a shade each. The roles are a
  moved line, a line changed in place (the modified color, as before), a changed word's mark,
  one step beyond its line toward the line's own red or green, the note's band, a quiet wash of
  its yellow, and the selection and the copy's flash, toward the accent. The selection steps
  from the gray of the background, so it never reads as a line changed in place, and a changed
  word under it shows as a mark's step beyond it, so it never mixes with a red or green line.
- **Signs read at 4.5:1** on their line, their hue kept.
- **A hunk's bar is one color per state,** selected or not
  ([ADR 7](0007-a-hunk-shows-its-review-state-in-its-bar.md)).
- **The plain style is main's:** red and green text from the `*_text` slots and no line
  backgrounds.

## Consequences

- A theme file can still color a meaning off its family; `theme::tests` holds the built-in
  themes to their families, floors and letter distances, and `paint::palette::tests` sweeps
  every theme in every diff style for signs and text at their floors, lines apart from the
  editor and from each other, marks apart from their line, and the selection and the flash
  apart from what they cover.
- The meanings no longer follow each palette's naming where it names a teal green or a pink red.

## References

- `crates/review-ui/src/theme.rs` (`legible`, `tint`, `fade`, `meanings_keep_their_colors`,
  `meanings_reach_their_floors`, `letters_stay_apart`)
- `crates/review-ui/src/paint/palette.rs` (the shades, `Palette::new`, `mark`, and the tests
  `inks_read_in_every_theme_and_style`, `lines_stand_apart_in_every_theme_and_style` and
  `marks_and_overlays_show_in_every_theme_and_style`)
- `crates/review-ui/themes/`
