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
- **The diff cursor chooses the place to show.** Reviewer navigation names a hunk, a line in a
  file, or the file itself. A line in unchanged code resolves to the nearest hunk of that file,
  if one exists.
- **The header names the file whose code is at the top of the diff,** whichever pane has the
  keys: the file of the topmost row in view, so code whose own file header scrolled off above
  still says which file it is in. While the diff has the keys, when a hunk is selected for the
  reviewer, its second row tells of that hunk wherever it is: its status, such as that it
  changed since review, and its file's details, after the hunk's path within the folder when
  the hunk is in another file. The path tells apart files of one name, makes way last of all
  and is cut at its start, keeping the file's name, so the status never shows without it. The
  hunk's scopes show only while it is in the file at the top, under whose path they would
  otherwise read as that file's. While the tree has the keys, the second row tells of the file
  at the top alone, its details, as no hunk is selected then for the reviewer. The folder's name, file count, line counts and
  meter do not show in the header; the tree marks the folder whose diff shows, with its
  progress. Naming the folder while the tree had the keys and the cursor's file once the diff
  had them was rejected: what the header named then depended on the pane with the keys rather
  than on the code under it, and left code whose file header had scrolled off without its file.
  Leaving out a hunk in another file was rejected too: a hunk landing below the previous file's
  tail lost its warning while it showed, ready to mark, and a change since review has no header
  row of its own to say it.
- **A diff mark requires the presented frame to show the selected hunk and at least one of its
  rows.** A mark key on a selected hunk outside that frame's viewport reveals it. Another press
  can mark it once presented, even if an earlier mark is still saving
  ([ADR 13](0013-a-capture-shows-with-the-next-frame-and-keys-act-on-the-last.md)).
- **In a multi-file diff, `=` and Enter open the selected hunk's file.** The whole file opens
  at the hunk with `=`, or its own diff opens with Enter. With no hunk selected the keys say
  so. Enter still follows a move, expands a collapsed unit and opens a fold row in place first.
- **The last navigation wins.** A newer navigation replaces an earlier destination waiting
  for layout. Manual scrolling hands the cursor to the file at the reading line, selecting
  its nearest visible hunk when one shows. A rebuild resolves the existing place again.
  Across captures, a hunk follows an unchanged link and a line follows the same blob on
  its side. A surviving file can stay selected without a hunk.

## Consequences

- Enter in a multi-file diff opens the file, except on a fold row, which it opens in place as
  `z a` does.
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
