# 15. A folder's diff takes the keys across its files, the tree cursor staying on the folder

**Status:** accepted · **Date:** 2026-11-29

## Context

On a folder, the diff shows every change of the files the tree shows of it, as lazygit shows a
folder's diff: each file under its path, always in the hunks view, a file whose hunks all fold
folding to its path. The tree keeps the preview on exactly those files, which a folder's mark
relies on: Space on the folder in the tree marks the files its diff shows.

The diff used to take no keys there: Tab, `0` or a click opened the file under the reading line,
so reviewing a folder of many files meant opening a file, stepping through its hunks, going back
to the tree, moving to the next file, and again. The folder's rows are one layout with one hunk
list, so the diff's keys can act on them as they act on one file's.

## Decision

- **Whatever gives the diff the keys on a folder focuses the folder's diff,** Tab, `0`, a click
  in it or hiding the files pane alike, and the tree cursor stays on the folder, folded or not.
  The diff shows a folder as long as the tree cursor is on it and the tree or the diff has the
  keys; there is no other mode.
- **The diff's keys act on the folder's one hunk list:** `j`/`k` step through every hunk of its
  files in tree order, across the file separators, `]`/`[` to the next and previous hunk to
  review, and both stop at the folder's ends; `[diff] cross_files` does not leave the folder.
  Space, `!` and `u` act on the selected hunk, and an approval moves on to the next hunk that
  needs review in the folder, across files, coming around from its start. The hunk to move on to
  is found by identity in the rows the approval lays out again, since a file done folds to its
  path and drops its hunks.
- **Every hunk a key acts on is one the diff shows, of a file the tree shows of the folder,**
  checked when a key marks it: the preview stays on exactly those files after every update, a
  filter's hidden files never show, and the selected hunk must be on screen, as in a file's diff
  ([ADR 13](0013-a-capture-shows-with-the-next-frame-and-keys-act-on-the-last.md)).
- **The header names the selected hunk's file and scope** while the diff has the keys, as a
  file's diff names its own, and the folder, its file count and meter while the tree has them.
  The tree's progress counts each approval as it is made.
- **`=` and Enter open the selected hunk's file,** `=` as the whole file at the hunk, Enter in
  its own diff with the hunk selected at the same place on screen; the buffer acts on one file.
  Enter still follows a move and expands a collapsed unit first, as its hints say, and opens the
  file where a file's diff would fold or unfold the hunk.

## Consequences

- Enter in a folder's diff no longer folds a hunk; `z a` still does.
- `n`/`N` in a folder's diff go on from the folder, as from the tree cursor.
- A folder's diff can be marked hunk by hunk under `O` or a filter, which still refuse marking
  the folder whole, since they hide some of its files.

## Rejected alternatives

- **The folder's diff as the tree's alone, opening one file for the diff's keys.** It kept the
  diff's keys on one file, but made a folder of many files a round trip through the tree per
  file.

## References

- `crates/review-ui/src/model/preview.rs` (`Model::sync_folder_preview`,
  `Model::open_from_folder`)
- `crates/review-ui/src/model/marks.rs` (`review_target`, `hunks_after`, `after_approval`)
- `crates/review-ui/src/paint/header.rs` (`file_header`)
