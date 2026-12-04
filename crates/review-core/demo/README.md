# The demo pull request

`cr --demo`, `review-gui --demo` and `review-tui --demo` open a built-in pull request: a small
multi-language project whose branch is force-pushed twice. It is the shared fixture for manual
checks, the QA scripts, the screenshots and many tests. `crates/review-core/src/demo.rs` builds
it.

## The trees

Each directory under `trees/` is the full file tree of one commit:

| Tree     | Parent   | Commit                                                          |
| -------- | -------- | --------------------------------------------------------------- |
| `base-1` |          | the base branch when the pull request is opened                 |
| `head-1` | `base-1` | the pull request's first version                                |
| `base-2` | `base-1` | the base branch after an unrelated change landed                |
| `head-2` | `base-2` | the pull request rebased onto `base-2`, with a new change on it |
| `head-3` | `base-2` | the pull request pushed again, taking part of that change back  |

The pull request has three revisions, one per force-push, each a pair of trees that
`manifest.json` lists under `revisions`: `base-1` and `head-1`, `base-2` and `head-2`, then
`base-2` and `head-3`. The demo repository's `main` branch points at a revision's base and its
`feature` branch at its head.

`--demo` opens revision 1, and `--demo-revision N` pushes the pull request forward to revision
N, keeping your marks. Between revisions, units carry over unchanged, change, appear, and
return to an earlier form, so each revision shows how review progress follows the code.

Each file is there for its language or file type, and most also for moving through a
review: the pull request changes them in several small places, a few lines apart or far apart,
adding, removing and replacing lines, some on a file's first or last line. Only files that are
new in the pull request show as one added hunk: the moves' targets `src/format.rs` and
`src/hash.rs`, the new migration, `tools/notify.rb`, `web/view.tsx`, `web/views/item.ejs` and
`deploy/chart/Chart.yaml`. `bin/demo` also becomes executable, a change of its own beside its
edits. `server.go` has twenty small changes over 318 lines, one new function taller than a terminal,
and `scheduler.rs` is the long one: 98 changes over 1248 lines, a pull request that adds
cancellation and per-queue limits to a job scheduler, for moving and scrolling through a
long file. Two of its changes re-indent code where it stands, which is never a move:
`line_error` leaves `mod config` for the top level as the module's closing brace moves above it,
and `occupancy_line` ends up in `mod worker` as that module's brace moves below it, where rustfmt
wraps one of its lines anew; each re-indent is reformatting of its own between the brace removed
and the brace added. In `tools/stats.py`, `def main():` moves above `spread`, which re-indents
into `main` where it stands; in Python that makes it a function of `main`, so its syntax tree
changes and the re-indent is a change to review, each line shown once with the indentation it
gained marked. Both sort
after every other file but the root's, so most tree rows the QA scripts click stay where they
are.

`web/images/` holds the changed images, a few hundred bytes each, drawn with ImageMagick without
antialiasing or metadata: `chart.png` keeps its size while one bar grows and turns orange, so
its changed pixels show; `logo.png` doubles from 32 to 64 pixels; `badge.png` is new; and
`spinner.gif`, a still image in the base, becomes a two-frame animation whose first frame is
that image, so only first frames are compared and they show no difference, as each says. They sort after
every other directory's files but `web/`'s, so the tree rows the QA scripts click stay where they
are.

`web/manual.pdf` is a changed PDF, a few kilobytes of uncompressed PDF written out by a script,
Helvetica text and a blue rule on each page, no metadata: the head rewrites the text of page 2,
inserts a page 4, and swaps the last two pages, so the page navigator shows a text change, an
added page and two reordered pages, while the other pages read "extracted text identical". Its
bytes are all ASCII, which the engine still makes one binary unit, as it does any PDF that would
otherwise be text. It sorts with `web/`'s files,
after the ones the QA scripts click.

Snapshots duplicate the files a commit does not change, but each one reads and edits as plain
files. A file the pull request adds is therefore in every `head-*` tree. Edit its copies in
`head-2` and `head-3` only where those revisions should change it.

## The other files

- `manifest.json`: the commits, their parents and messages, the entries a plain file cannot
  express (executable modes, symlinks, binary content), and the revisions.
- `pr.json`: the pull request's number, title, body and branches.
- `walkthrough.json`: the walkthrough for revision 1, its units chosen by path and text.
- `marks.json`: marks and notes made on revision 1, so revision 2 has units that carry over.

## Building

The demo is built under `target/demo/` with `git fast-import`, using a fixed identity and fixed
dates, so its commit IDs are the same on every machine. `tests/acceptance/demo.rs` pins
`head-1`'s: a change to `base-1` or `head-1` changes it, and the failing test prints every ref
with its new ID.
