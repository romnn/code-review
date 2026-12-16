# 7. A hunk shows its review state in its bar

**Status:** accepted · **Date:** 2026-11-22

## Context

In the file view a hunk shows only by its lines and a bar along its left edge. Only the selected
hunk and hunks the reviewer had decided on had a bar, in the theme's accent for the selected open
hunk. A line shown once (`~`,
[ADR 6](0006-a-hunk-shows-its-code-once-with-the-tokens-that-changed.md)) is neither removed nor
added, so without a line color of its own a hunk of such lines looked the same whether approved
or not. Whether code still needed the reviewer was therefore hard to see, and so was which hunk
the keys act on once it was approved. The accent is blue in most themes and close to the green
of approved in several, such as Rosé Pine and Nightfox.

## Decision

- **Every hunk has a bar in its state's color,** as the files tree colors the same states: the
  theme's neutral text color while it still needs the reviewer, green once approved, red once
  flagged. The open color is neutral, so no theme's hues make open code read as approved. The
  selected hunk's bar is solid across the frame; the others' is narrower, in the same color,
  so a flagged hunk's bar is one red whether it is selected or not.
- **The selected hunk shows in the gutter and the band:** its line numbers are in the text color,
  the others' quiet, and once approved it sits on a brighter gray than the other approved hunks.
- **A line shown once has a soft line color until approved,** of the modified kind, neither red
  nor green and softer than a removed or added line's, so open code shows wherever it is.
- **A display hunk reads as one diff, each unit's state on its own rows.** Units the engine puts
  in one display hunk (`Changes::display_hunk_of`, changes within three lines of each other) show
  no header row between them, whatever kind of change each is, reformatting, a rewrap of
  comments, an unproven whitespace change or a change since review: a rewritten statement cut
  into edits and re-indented lines is one diff, not a run of identical headers. Each unit's rows
  keep its own bar, band and line colors, and are its own hunk for the keys, so nothing
  borrows a neighbour's state. A line proven formatting-only is signed `≈` in quiet ink, apart
  from an edit's `~`, `−` and `+` without color too, by the proof for the comparison shown, never
  by approval. The diff's header names the selected unit's kind. A header row stands only where
  no code says it: above a folded unit, or above a unit alone in its display hunk whose kind its
  tag says. Reformatting that shares its display hunk with another unit's code that shows does
  not fold when approved, since its fold would put a header in the middle of that code; once
  nothing else there shows, it folds again.
- **Approved deleted text is gray,** not red, so nothing in an approved hunk still reads as a
  change to review; the gray tint still marks a deleted space.
- **review-gui marks each open or flagged hunk on the diff's scrollbar track** in its state's
  color, so what is left of a long diff shows without scrolling to it.

## Consequences

- Open and approved code differ in every theme by brightness, not by hue alone, and approved
  is green in every theme, Rosé Pine's too, whose palette has no green
  ([ADR 16](0016-meanings-keep-their-color-and-tints-derive-from-them.md)).
- A terminal shows the bar as a whole cell in the selected hunk and five eighths of a cell in
  the others.

## References

- `crates/review-ui/src/paint/code.rs` (`Frame`, `ruler`, `gutter`, `marks_layer`, `cell_ink`)
- `crates/review-ui/src/rows/mod.rs` (`Folds::is_folded`, `section_rows`)
- `crates/review-ui/src/paint/palette.rs` (`hunk_solid`, `selected_band`, `edited_line`)
- `crates/review-gui/src/app/render.rs` (the ruler)
- PLAN.md, "Views" and "Diff styles"
