# 15. A folder's diff takes the keys across its files, the tree cursor staying on the folder

**Status:** accepted · **Date:** 2026-11-29

## Context

On a folder, the diff shows every change of the files the tree shows of it, as lazygit shows a
folder's diff. With several files, each file appears under its path, always in the hunks view,
a file whose hunks all fold folding to its path. The tree keeps the preview on exactly the
files it shows. Space on the folder in the tree marks those files.

The diff used to take no keys there: Tab, `0` or a click opened the file under the reading line,
so reviewing a folder of many files meant opening a file, stepping through its hunks, going back
to the tree, moving to the next file, and again. The folder's rows are one layout with one hunk
list, so the diff's keys can act on them as they act on one file's.

## Decision

- **The tree cursor is the one owner of what the diff shows:** the folder it is on, or the
  file. Whatever gives the diff the keys on a folder focuses the folder's diff, Tab, `0`, a
  click in it or hiding the files pane alike, and the tree cursor stays on the folder, folded or
  not; there is no other mode. A capture or an `R` switch to a newer revision keeps the cursor
  on the folder while the folder is still there, and a cursor that has to leave it takes the
  diff along to the file it lands on, never back to a file shown before the folder.
  A review buffer opens one file from the folder's diff. The folder's diff waits behind any
  other buffer. A capture restores a review buffer only when the diff still shows that file
  on its own.
- **A folder showing one file uses that file's own diff,** including its view, folds and spacing.
  Its diff and buffer keys act on the file. The folder stays under the tree cursor and keeps
  its review scope in the tree.
- **Under `O`, the files the tree shows of the folder the cursor is on stay while it is on
  it,** done or not, as a file approved under the cursor stays, so approving the folder's last
  hunk leaves the reviewer on it rather than pulling the next file under their keys. What stays
  comes from the cursor and the tree alone, never from the diff, so every way the cursor leaves
  lets the files go and every refresh of the tree under it keeps them.
- **In a multi-file diff the keys act on the folder's one hunk list:** `j`/`k` step through every hunk of its
  files in tree order, across the file separators, `]`/`[` to the next and previous hunk to
  review, and both stop at the folder's ends; `[diff] cross_files` does not leave the folder.
  Space, `!` and `u` act on the selected hunk, and an approval moves on to the next hunk that
  needs review in the folder, across files, coming around from its start. The hunk to move on to
  is found by its unit and line in the rows the approval lays out again, since a file done folds
  to its path and drops its hunks. What is left to review comes from the review state: a file
  whose hunks the reviewer folded away still needs review, and the status line says so.
- **Every hunk a key acts on is one the diff shows, of a file the tree shows of the folder,**
  checked when a key marks it: the preview stays on exactly those files after every update, a
  filter's hidden files never show, and the selected hunk must be on screen, as in a file's diff
  ([ADR 13](0013-a-capture-shows-with-the-next-frame-and-keys-act-on-the-last.md)).
- **The header names the selected hunk's file and scope** while the diff has the keys, as a
  file's diff names its own, and the folder, its file count and meter while the tree has them.
  The tree's progress counts each approval as it is made.
- **In a multi-file diff, `=` and Enter open the selected hunk's file,** `=` as the whole file at the hunk, Enter in
  its own diff with the hunk selected at the same place on screen; with no hunk selected they
  say so, so the viewport never picks a file. A file whose text is still being read opens at
  the hunk once it lands, unless the keys moved to another mode meanwhile, so the opening never
  takes them back. Enter still follows a move and expands a collapsed unit first, as its
  hints say, and opens the file where a file's diff would fold or unfold the hunk.

## Consequences

- Enter in a multi-file diff opens the file; `z a` still does.
- `n` in a multi-file diff goes on to the file after the folder's files,
  and `N` to the file before the folder.
- A folder's diff can be marked hunk by hunk under `O` or a filter, which still refuse marking
  the folder whole, since they hide some of its files.

## Rejected alternatives

- **The folder's diff as the tree's alone, opening one file for the diff's keys.** It kept the
  diff's keys on one file, but made a folder of many files a round trip through the tree per
  file.

## References

- `crates/review-ui/src/model/preview.rs` (`Model::sync_folder_preview`,
  `Model::open_from_folder`, `Model::land_opening`)
- `crates/review-ui/src/model/marks.rs` (`review_target`, `hunks_after`, `after_approval`,
  `switch_revision`), `crates/review-ui/src/model/tree.rs` (`held_files`, `folded_open_file`),
  `crates/review-ui/src/model/live.rs` (`keep_place`)
- `crates/review-ui/src/paint/header.rs` (`file_header`)
