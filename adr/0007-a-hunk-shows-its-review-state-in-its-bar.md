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
  theme's neutral text color while it still needs the reviewer, orange once it changed since it
  was reviewed and needs the reviewer again, green once approved, red once flagged. The open color is neutral, so no theme's hues make open code read as approved. The
  selected hunk's bar is solid across the frame; the others' is narrower, in the same color,
  so a flagged hunk's bar is one red whether it is selected or not.
- **A hunk's bar is capped at its first and last rows,** short of the row's edge, so where one
  hunk ends and the next starts shows where both bars have one color and no header parts them,
  as in a display hunk of several units, and the selected hunk's heavier bar shows exactly the
  rows the next Space marks. A one-row hunk's bar is capped at both ends, a shape of its own.
  The rows are those that carry the hunk (`Row::hunk`), counted on screen after wrapping, every
  piece of a wrapped line in its hunk, so a bar cut by the viewport's edge runs on there rather
  than looking capped. Unchanged context carries a unit but no hunk, so context between a header
  that stands at its block's start and the code it heads has no bar, and the header's bar is
  capped on its own. A fold row is its unit's one row, and a move's row is a row of the hunk it
  belongs to. Side by side, a paired row has one bar.
- **A hunk is on screen when its code is** (`Model::hunk_rows`, the rows that carry it from its
  code's first to its last, a fold row its one row): Space refuses a hunk of which the viewport
  shows only context or a header standing apart above it, and shows its code instead, the
  reading line selects no hunk there, and a key that goes to a hunk shows its code. So Space
  never marks a hunk with none of its marked rows in view.
- **A data view's selected entry has a plain bar,** neutral and uncapped, since an entry is no
  extent of Space's: Space approves every change the view shows whole, which its hint in the
  bottom bar says (`approve shown changes`).
- **A row approved automatically shows `A` beside its bar,** on every row of a hunk whose state
  is approved automatically, a mark still saving included, since such a hunk shares the green of
  one the reviewer approved. Reopening it takes the `A` away while its lines keep the `≈` of the
  proof, which says the code changed only its formatting, not that anyone approved it. The cap,
  the stroke's weight and the `A` are shapes, so they read in grayscale and in a terminal's 256
  colors. More contrast alone, such as a brighter selected hunk, would leave neighbours of one
  color joined and an automatic approval reading as the reviewer's. The footer's count names
  the mark: `3 auto-approved (A)`.
- **The selected hunk shows in the gutter and the band:** its line numbers are in the text color,
  the others' quiet, and once approved it sits on a brighter gray than the other approved hunks.
- **A line shown once has a soft line color until approved,** of the modified kind, neither red
  nor green and softer than a removed or added line's, so open code shows wherever it is.
- **A display hunk reads as one diff, each unit's state on its own rows.** Units the engine puts
  in one display hunk (`Changes::display_hunks`, changes within three lines of each other) show
  no header row between them, whatever kind of change each is, reformatting, a rewrap of
  comments, an unproven whitespace change or a change since review: a rewritten statement cut
  into edits and re-indented lines is one diff, not a run of identical headers. Each unit's rows
  keep its own bar, band and line colors, and are its own hunk for the keys, so nothing
  borrows a neighbour's state, and a change since review keeps its orange bar beside new
  changes. A line proven formatting-only is signed `≈` in quiet ink, apart from an edit's `~`,
  `−` and `+` without color too, by the proof for the comparison shown, never by approval. The
  diff's header names the selected unit's kind and, for a change since review, why it shows as
  it does. A header row stands only where a block starts, after a rule that leaves lines out
  or at the file's top, whose rows, as laid out, are all one unit's, alone in its display hunk,
  whose code shows and whose kind its tag says; without the file's text, which leaves out the
  lines between hunks, each such unit's rows are a block of their own. Anywhere else a header
  would split adjacent lines or head another unit's rows, so such a unit's bar and the diff's
  header carry its kind, as within a display hunk. A change without lines, such as a mode
  change, has no header: it says what it is in a row of its own above its entries, so no header
  of its stands above another unit's code. A unit that only removes
  lines proven formatting-only shows them quietly, signed `≈`, so every unit that shows has a
  row for the keys.
- **A folded unit is a fold row, not a header.** It draws as the rule of unchanged lines left
  out does, starting at the indentation of the first line it hides (its head lines, or the
  removed ones of a unit that only removes), tabs expanded as the code shows them and moved with
  the code as it pans, and names what it hides: `── 2 lines reformatted only · auto-approved ──`,
  `── 3 lines accepted ──`, or both counts of a unit that replaces some lines with fewer or
  more, `── 40 lines → 1 line to review ──`, so it never claims less than Space marks. The
  layout gives where its lines are, how many and their kind; its state, as a header's
  `auto-approved`, is drawn from the review state its bar and `A` show, a mark still saving
  included (`Note::rule_label`, `Note::header_tag`), so a fold reopened in a folder's diff reads
  so at once, before its rows are laid out again. It stands for those lines
  alone and claims nothing about the code after it, so an edit below a folded approved unit
  never reads as approved. Enter, `za` and a click open it in place, in a folder's diff too,
  Space marks its unit, and the selection and the pill show it as any hunk. Where its
  indentation leaves too little room for its label it starts further left, so the label fits,
  and a label longer than the pane pans with the code, cut with the clip marker, as a note
  does.
- **A noise file's change is a rule until the reviewer expands it.** A change in a generated
  file, a lockfile or a snapshot draws at its place as a folded unit's rule does, along its own
  bar, and names where it is, what kind of file it is in and what it hides:
  `L14 · snapshot · 1 added line hidden · ⏎ shows the code`, both counts of a change that
  replaces some lines with fewer or more, and for a change that only removes lines their
  numbers in the base, said to be the base's, `base L21–22`, as a folded unit's row leads with
  them too. It stands for its lines alone, so it has no header and no context of its own
  in the hunks view and ends the block as a fold row does; the file view shows the lines around
  it as ordinary context. Enter or a click shows its code in place, under its header where it
  starts a block, and Enter again hides it, the hunk selected throughout; neither changes where
  it stands. It is no fold: `za`, Space and a file whose hunks all fold work as for any hunk,
  and once approved it folds as approved hunks do, its fold row winning until the reviewer opens
  it. A `Cargo.lock` alone lists its packages' changes, rows of no hunk and without bars, in
  the hunks view in place of its rules and in the file view above its text
  ([ADR 17](0017-a-data-files-changes-show-by-path.md)).
- **Each file section decides once what each unit shows,** in one pass over its display hunks:
  its fold row, a noise change's rule, or its body, and the rows, the headers and the keys follow
  that one decision. A unit folds when the reviewer folded it, or when it is approved and
  approved hunks fold, unless it is reformatting in a display hunk whose code shows for its own
  sake: a unit that still needs the reviewer, or one the reviewer opened, whose body, as the
  rows lay it out, holds a line of code, which a move folded into its rows or a noise change's
  rule does not. Its fold would put a rule in the middle of that code; once nothing there shows
  for its own sake, it folds again.
- **The unchanged lines between two changes are laid out from both of them,** and the headers
  from the blocks that makes. A hunk whose code shows claims a few of them as context, up to
  the next change, a rule claims none, and the lines no hunk claims are a gap, or show whole
  where a gap would hide only a few; between two rules, or a rule and the file's edge, they
  show nothing. Enter on a gap shows more of its lines next to the hunk after it, or at the
  file's end next to the one before, whether that hunk is a rule or shows its code, and every
  line that shows is context of the hunk beside it whose code shows. Where short stretches
  join several hunks' rows into one block, their bars say whose each row is, and no header
  shows.
- **Approved deleted text is gray,** not red, so nothing in an approved hunk still reads as a
  change to review; the gray tint still marks a deleted space.
- **review-gui marks each open or flagged hunk on the diff's scrollbar track** in its state's
  color, so what is left of a long diff shows without scrolling to it.

## Consequences

- Open and approved code differ in every theme by brightness, not by hue alone, and approved
  is green in every theme, Rosé Pine's too, whose palette has no green
  ([ADR 16](0016-meanings-keep-their-color-and-tints-derive-from-them.md)).
- A terminal shows the bar as a whole cell in the selected hunk and its left half in the
  others, a capped end as the half of the cell next to the hunk (`▄` and `▀`, `▖` and `▘`), and a
  one-row hunk's as `■` or `▮`, as no block element is short at both ends; its frame is two
  cells, the bar's and the `A`'s. A window stops a capped end a quarter of a row short and
  keeps a code cell for the `A` a grid step past the bar, so it never touches the selected
  hunk's.

## References

- `crates/review-ui/src/paint/code.rs` (`Frame`, `Cap`, `Bar`, `ruler`, `gutter`, `marks_layer`,
  `cell_ink`)
- `crates/review-tui/src/draw/diff.rs` (`frame_bar`, `bar_glyph`)
- `crates/review-ui/src/rows/mod.rs` (`SectionShows`, `Layout::is_folded`, `headed`,
  `noise_rule`, `section_rows`, `Note::rule_label`, `Note::header_tag`)
- `crates/review-ui/src/model/mod.rs` (`hunk_rows`)
- `crates/review-ui/src/paint/palette.rs` (`hunk_solid`, `selected_band`, `edited_line`)
- `crates/review-gui/src/app/render.rs` (`frame_bar`, the ruler)
- PLAN.md, "Views" and "Diff styles"
