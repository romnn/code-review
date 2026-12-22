# 8. Long lines wrap onto screen rows that own no text

**Status:** accepted · **Date:** 2026-11-23

## Context

The diff lays out each line of code as one row, and a line wider than its room is cut at the
right edge with a `…` and read by panning sideways. A file of prose, such as a prompt in TOML or
Markdown whose paragraphs are single lines of several hundred characters, then shows only the
start of each paragraph, and panning reads one paragraph at a time.

Wrapping makes how many rows a line takes depend on the diff's width. Selections, find matches,
copying and the reviewer's place all name text by row, so if a wrapped piece were a row of its
own, a resize would change what they mean.

## Decision

- **`w` wraps long lines of code onto as many rows as they need,** in the diff and in either
  layout, and `w` again cuts them as before. `[diff] wrap` remembers it, and the settings list
  offers it. The whole file as a buffer does not wrap, and keeps `w` as a word motion.
- **Each logical row keeps its line whole.** A run of unchanged lines takes one entry backed
  by the shared file text. It ends where the owner or the correspondence to base or reviewed
  lines changes. Both layouts count every line in the run, including empty lines. Pairing and
  spacing move the run as a whole. For drawing and hit testing the model returns the
  line's borrowed text, the visible byte ranges and each side's line number in one lookup.
  It adds the offset within the run to each side's first line number.
- **Screen rows are a projection of logical rows.** Only lines that wrap need stored pieces.
  Between them each logical row takes one screen row. The file text indexes the maximum width
  of complete blocks of lines, so projecting a run skips blocks that fit. Selections and matches
  name rows and bytes of their whole lines. Scrolling, hunk ranges, the ruler and pointer
  navigation count screen rows. A front end hands the model a screen row and a byte of the
  piece it drew, and `Model::diff_pos` turns that into a place in the text.
- **A width change only lays the screen rows out again,** keeping the same byte of the same line
  at the top, so a selection, the current match and the search's place survive a resize.
- **A line breaks after the last space that fits and otherwise as far as it fits, never inside a
  cluster,** so a tab, an escaped control character or an emoji is never split. A cluster wider
  than the room takes a row alone and keeps the clip marker. A piece after the first has no line
  number and a dim `↪` in the sign column. In a pair, a side whose line ended on an earlier
  piece shows only its background.
- **Wrapped code never pans;** the tool's own rows, such as a long note or a symlink's target,
  still pan as far as they run past their room.
- **A data view always wraps,** whatever `w` says, so a long value shows whole: it lists values
  apart from their lines, where panning would hide the end of one
  ([ADR 17](0017-a-data-files-changes-show-by-path.md)).
- **A cut never hides a change silently.** A line cut at its room's right edge ends in a quiet
  `…`; when the cut hides a change (a changed word, an edited line's deleted text, a move's
  edit, a whitespace change or a changed line ending), the `…` stands on the mark of the nearest
  hidden change, in the text color. While the code is panned past a change, a `…` on its mark
  covers the line's first cell too; panning past only unchanged code shows none, since the
  reviewer moved every line at once. The changes are the edit script's own, not what the look
  paints, so a change shows this way even where no mark is drawn: a removed or an added line's
  changed words, and the steps of its script no mark shows, a whitespace change other than a
  re-indent and a change of line endings, each trimmed of what its two versions share at either
  end. A changed line ending stands on the ending's marker, `␍` or the missing newline's, or on
  the code's last character where the ending shows none; only a changed ending does, so a space
  added at the end of a file without a final newline stands on the code's last character, never
  on the unchanged `⊘ no newline at end of file`. A change that takes no bytes of one version,
  such as a space only the other has, stands on the character after its place, or before it at
  the code's end; lines inserted or deleted whole change no line the other version keeps, so
  they leave no place there. A comment's rewrap is no such change: its words are the same and
  its every line is signed changed, as
  [ADR 6](0006-a-hunk-shows-its-code-once-with-the-tokens-that-changed.md) shows reflowed
  prose, so a line break it moved past the edge leaves the `…` quiet. What decides is the bytes
  a front end drew whole, after keeping the markers' cells free: the terminal counts its
  glyphs, a cut wide glyph or a tab cut inside its cells showing as blanks, and the window
  measures the glyphs it laid out against its clip, since a code font need not give every
  character one width, counting a character it drew only part of, such as an expanded tab, as
  cut whole. `Changes::clips` decides, for each screen row and each half of a pair, and both
  front ends draw what it says. A line that is changed whole, an added or removed line that
  keeps no code, keeps the quiet `…`, since its color already says all of it changed.
  In the window, the diff's vertical scrollbar and hunk ruler have their own lane beside the
  code. The marker uses the code's bounds in the frame drawing it, including after a resize.
  Showing the hidden text instead, by panning or wrapping on its own, would move the code the
  reviewer reads; a marker keeps the grid still and says where to look.

## Consequences

- The window uses the widths of code it has drawn to extend its pan limit when glyph advances
  exceed the cell estimate. It keeps the widest full-width line and widest half as they scroll
  out of view, for the current rows and font. The estimate still covers rows it has yet to draw.
- `Layout::row_on_screen` resolves a scroll position to its line. `Layout::first_on_screen`
  takes a logical row back to its first piece. The file's width index lets the model find
  the widest visible line and skip blocks that fit without laying out their lines.
- A piece is a byte of one cell's text, so it carries over to other rows only when the line
  found there is the very same line: the same text of the same line of the same file, on the
  same side (`same_start`); otherwise the line shows from its first piece. Rewrapping keeps it
  on the same rows. A file's remembered place and a live update keep rows alone.

## References

- `crates/review-ui/src/rows/wrap.rs` (`project`, `ScreenRow`, `WrapRoom`)
- `crates/review-ui/src/paint/display.rs` (`DisplayLine::wrap`, `DisplayLine::source`)
- `crates/review-ui/src/model/layout.rs` (`wrap_room`, `follow_wrap`, `code_offset`)
- `crates/review-ui/src/model/select.rs` (`diff_pos`, `diff_shown`)
- `crates/review-ui/src/paint/code.rs` (`code_cell`, `Changes::clips`)
- `crates/review-ui/src/rows/once.rs` (`UnmarkedSteps`, the changes no mark shows)
- PLAN.md, "Views"
