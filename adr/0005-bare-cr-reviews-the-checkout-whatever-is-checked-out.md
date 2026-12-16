# 5. Bare `cr` reviews the checkout, whatever is checked out

**Status:** accepted · **Date:** 2026-11-28

## Context

`cr` without a target has to open some review of the checkout, and the work in a checkout keeps
changing under it: edits, commits, branches, pull requests, renames and merges.
A review chosen once, when `cr` opens, cannot follow that (see "Rejected alternatives").

The reviewer wants one window that stays open for hours across many pull requests: it shows
uncommitted and committed work alike, knows the branch and its pull request, and empties once
the work has landed.

## Decision

- **Bare `cr` opens the checkout review, and nothing else.**
  There is one per working tree, keyed by its path and a clone id: a random id that cr keeps in
  its data directory, bound to the resolved path of the clone's common git directory for good.
  Linked worktrees share their clone's id, and a clone at another path has another.
  **Nothing but an explicit drop makes a checkout's review unreachable:** the id of a path is
  never replaced, whatever the directory there looks like now, so a reboot or remount that
  renumbers the device, a build of cr that reads the creation time otherwise, and a clone made
  anew or restored at the path all continue the review, whose marks carry only along
  correspondences.
  Trust stays with the directory instead: a grant records the inode and creation time (on
  Windows the file index) of the common git directory the review was opened on, read with
  `statx` on Linux in every build, and holds only while that directory is there, so a clone
  made anew at the path waits for a grant of its own.
  Earlier versions kept the device, inode and creation time in the binding and bound a new id
  when they changed; a binding this version writes leaves them out, so an earlier version fails
  to read it and refuses the checkout, rather than opening another review of it or trusting a
  grant made for another directory.
  The clone is checked before every capture, save and use of trust, finding the checkout's
  common git directory anew each time: when a worktree path is another clone's worktree now,
  even while the first clone is still there, or a clone made anew took the place of the one
  the window opened on, the window stops its language servers and the review and says so;
  opened again, a clone made anew continues the review.
  Bindings are made one at a time, so of two first opens at once, the second takes the first's
  id.
  An earlier version kept the id as a ref in the clone. Only the first binding of a path, one
  that was never bound, keeps that id, and only when a review of a checkout with it is stored,
  that review's checkout is still a worktree of this very clone, resolved read-only, and no
  binding holds the id yet.
  So a copy of the clone, which carries the ref too, gets an id of its own: at another path
  whichever is opened first, and with a worktree at the review's own path once the clone was
  bound. The ref itself is only read.
  Opening that review by its key binds the clone as opening the checkout does.
  Its history holds only captures of the disk, recorded when something is marked
  ([ADR 4](0004-a-working-tree-review-follows-the-disk-and-records-what-is-marked.md)) or when
  a command prints it.
- **Pull requests and ranges named explicitly are snapshot reviews:** pushed heads,
  never live, with histories of their own.
  For a pull request, Git advertises the pushed head and the target branch tip in one exchange.
  If both tips match the last recording, its pinned snapshots can be reused. Otherwise a full,
  ungrafted clone can supply the objects for those exact tips and their merge base.
  When those objects are unavailable locally, a fetch goes into a transient repository of cr's
  own that reads the clone's
  configuration as the clone reads it, running in the checkout, with explicit refspecs, `--no-write-fetch-head --refmap=`, and no tags,
  submodules or maintenance; its ends are imported into the review's archive and the rest of
  what it fetched goes with it
  ([ADR 4](0004-a-working-tree-review-follows-the-disk-and-records-what-is-marked.md)).
  A reopened PR shows its saved revision and approvals while the sync runs in the background.
  A reviewer can read the saved revision during sync. Marks wait until sync finishes, since it
  may record a newer revision.
  Commands without `--review` act on the checkout review.
- **A key is never reopened for a different target.**
  A `--worktree` review is keyed `<checkout>:<base>..WORKTREE`, which a range ending at a branch
  named `WORKTREE` would share, so opening one over the other fails with `KeyConflict`, checked
  under `review.lock`.
- **The subject is observed on every capture:** the branch, the real
  `HEAD`, the branch's pull request from a bounded background lookup, and the base.
  Revisions record the branch, `HEAD` and pull request number as labels.
- **The base is what the checkout is built on.** While the branch's pull request is open, it is
  the pull request's base branch on the remote of its base repository, unless the checkout
  holds newer history of that remote's default branch, as its `<remote>/HEAD` names it, never
  one guessed by name: `HEAD`'s merge base with each is unique
  and the default branch's strictly descends from the other's, as once the branch was rebased
  onto the default branch after its own base was squash-merged there. Then the base is the
  default branch, and the header, the title, the overview and `cr`'s output say so
  (`#7 feat/b · against origin/main · PR targets feat/a`). On equal or diverged histories, or
  where ancestry cannot tell, the pull request's base branch stays, and the overview says when
  the histories diverged. Both branches' tips are read before and after the capture, which is
  discarded when either moved, appeared or went, and the choice is made from those pinned
  commits.
  Without an open pull request, or while its base branch is not available locally, which the
  subject says, the base is the remote default branch; else the local default branch; else,
  on an unborn or unrelated `HEAD`, the empty tree. The snapshot base is its merge base with
  the capture, so a retarget that leaves that pair as it was changes the label, not the
  revision.
- **Review state follows the branch.**
  Revision numbers still follow observation order.
  A checkout capture continues the last recorded revision of its branch, even if other branches
  have been recorded since.
  A branch without a recorded revision or a detached HEAD continues from the latest recording,
  so creating or renaming the branch in the checkout can carry its unchanged edits.
  The branch selects the earlier revision to compare with.
  Each unit still needs an unchanged correspondence to keep its mark.
  Captures of different branches get separate revisions even when both snapshot IDs match, so
  a mark on one branch leaves the previous revision of the other branch alone.
  Existing logs use the branch labels already recorded. When an older version recorded two
  branches at identical snapshots under one label, that label is the only one available.
- **Marks belong to review units.**
  Identical base and head entries keep every mark, including ones on repeated edits.
  If the base file changed, a text chunk can keep its mark when both paths and modes agree,
  the changes and their context are byte-for-byte equal, and the footprints map one-to-one
  with a unique unchanged base line anchoring the match.
  An insertion also needs the base lines between its closest unique anchors to map without gaps.
  At a shared gap a complete JSON array element can carry at an anchored edge of the upstream
  insertion when its parent array maps and the element includes a unique line in each head.
  So can whole items appended to an unordered Markdown list, such as an index both sides add
  entries to, when the list and the headings it stands under map; only plain items with inline
  links and no image or HTML qualify, since an ordered list renumbers and a reference can point
  elsewhere, and only under ATX headings, since a Setext heading does not enclose its section.
  An arbitrary insertion can change meaning at the edge, such as an attribute that would now
  attach to an upstream declaration.
  Whole-file units still use the full base entry as evidence.
  **Text proves no place:** a unit's lines, context and footprint travel with it, so in a
  language with a syntax tree a chunk also keeps its mark, or shows what changed on top of it,
  only where its lines are placed alike: the syntax outside them, which does not travel with
  them, is the same where they stand.
  Each construct around the lines, and each that starts or ends in them, gives its kind, its own
  syntax outside them, which leaves out only the items a per-language table shows stand beside
  the code, such as the other statements of its block, and where its first token stands along
  the head's line map.
  A unit that a rebase replayed on a changed base needs its base lines placed alike too.
  Code moved into another function, table or section with its context therefore reopens and
  shows whole, while edits elsewhere and a formatter's edits keep marks.
  **Lines inserted in one place leave the marks around them** where they are proven to leave
  the code around them in place and its meaning alone, in a file whose base, head path, mode
  and language stay: the newer head is the older one with lines inserted at exactly one place,
  as exact lines tell, and the two syntax trees, both without parse errors, match node for
  node, every token at the image of its place, but for one run of children of a block or a JSX
  tag in those lines.
  The run's members come from an allowlist, as a list of what can change retained code's
  meaning without moving it never ends (a directive, a docstring, a `yield`, a `global`, a
  macro, a `// @ts-ignore`): in a block, statements of one plain call whose callee is a name
  or a chain of accesses to names, never a direct `eval`, and whose arguments are names,
  accesses, literals without code in them or other plain calls; in a JSX tag, attributes, each
  with the comments right before it.
  Nothing is inserted right after a retained comment or Rust attribute, nor before or among a
  directive prologue or docstring.
  Then the units beside the run keep their marks though their context changed, and so do the
  pieces of an approved change it cuts, where they are placed alike as every link must be, so
  only the inserted lines need review; what an inserted call does when it runs is its line's
  to review.
  A parse error proves nothing about the constructs it breaks before the unit, so the unit
  reopens; one inside another statement or after the unit leaves its key alone. Languages
  without a syntax tree keep the rule of the text.
  See [Carrying state across revisions](../PLAN.md#carrying-state-across-revisions) and its
  "Placement".
- **A capture is taken only when git is not busy** (a lock, a merge, a rebase, a cherry-pick, a
  revert, a bisect or unmerged entries), and is discarded when `HEAD`, the base or the index
  moved while it ran. A capture the watcher saw change while it ran is never markable.
- **Nothing runs on the reviewer's behalf without a grant.**
  Every git command runs with hooks and fsmonitor off and writes nothing into the reviewed
  repository; captures run with filters off, and a filtered file keeps its staged version.
  No checkout is trusted by default. The checkout review holds one grant for its working tree
  and clone, which covers later edits and branch switches until revoked and which the status
  bar shows; a `--worktree` review shares the grant of the clone it opened in, and a named range
  or pull request, whose code is not on disk, has none
  ([ADR 14](0014-only-background-work-reaches-the-engine.md)).
- **CLI references name their review**: unit ids print as `u1-0000@<tag>`, and a mutation with a
  tag of another review, or a bare id without `--review`, is refused.

## Consequences

- One `cr` window follows clean `main`, edits, commits, branches, pull requests, renames and
  merges without restarting; after the work lands and `main` is pulled, it is empty.
- Unpushed commits on `main` stay in the diff until the remote-tracking ref has them, so a squash
  merged locally shows until fetched. Without a remote, a commit to the local default branch
  lands its work at once and leaves the diff.
- Switching back to a branch resumes its review automatically.
  After a rebase, its unchanged units stay reviewed and its new or changed units still need
  review.
  Renaming a branch while a different branch is being reviewed can leave the renamed branch
  without a matching recorded label. In that case the capture compares against the latest
  recording.
- Approvals of earlier reviews are not imported: the checkout review starts without marks, and
  earlier reviews stay openable with `--review`.
- Edits elsewhere in a base file can leave reviewed hunks green.
  Repeated context or a changed base path, mode or hunk footprint can still reopen the hunk.
  The same rule applies when finding the pull request changes the selected base.
  Units the new base already holds leave the diff, and their marks stay in the history.
- A parse error before approved code that breaks a construct around it, such as a function
  header half written above it, reopens the code, and a revision recorded with the error keeps
  it open.
  A renamed function or a changed guard reopens the code under it.
  Moves among siblings, such as statements reordered or a `return` inserted above, stay out of
  reach: placement proves which constructs own the code, not its order among their other
  children.
  Owners inside one changed unit, such as a new file approved whole and then split into
  functions, are left to [#257](https://github.com/romnn/code-review/issues/257).
  A block used as a Rust `if` guard is compared without its items, so a changed call in it does
  not reopen the code the guard runs.
  An interpolated string is compared as text, so code moved between its interpolations keeps
  its mark.
  Two constructs of one kind rewritten so that each changed region holds one opener can be paired
  wrongly, so code moved from one to the other keeps its mark.
- Lines inserted inside approved code reopen it when the file has another edit in the same
  revision, however distant, when they fit more than one place, as one blank line becoming a
  call between two blank lines does, when they hold anything but plain calls in a block or
  attributes in a JSX tag, such as a declaration or an assignment, in Go, whose terminators
  belong to their list, and when a call is appended or prepended to a body approved code fills
  whole, whose placement key then changes.
- A pull request into a long-lived branch, such as `release/1.2`, cut from older history of
  the default branch than the checkout has, is compared with the default branch, labeled; the
  pull request's own diff is `cr <number>`'s.
- A changed file under a filter, such as LFS, shows only once staged.
- A collision-proof key format would make `KeyConflict` impossible by construction, but needs a
  migration of stored keys; the runtime check is enough for a branch literally named `WORKTREE`.
- A clone moved to another path, or copied, is another clone.
  A clone made anew at the same path continues the review: its snapshots are in the archive,
  and marks carry only along correspondences.
  A filesystem that keeps no creation time may give it the inode of the one it replaced, and
  FAT the directory entry; then the trust continues on it too.
- Grants made before grants recorded their directory hold nowhere, so each checkout asks for
  trust once after upgrading.
- An earlier version of cr refuses a checkout once this version has opened it.
- Reviews earlier versions stranded under ids they bound before stay stored under their keys;
  nothing attaches them to their checkout again.
- The `refs/code-review/clone-id` an earlier version wrote stays in the clone until the
  reviewer removes it.

## Rejected alternatives

- **A clone made anew at the same path gets a new id, and so a new review.** It kept a new
  clone from continuing the old one's review, but the filesystem's account of a directory
  changes while the directory stays: device numbers are not stable across boots, and std reads
  the creation time only on glibc, so a reboot or a switch between builds stranded every
  checkout's review (#221). Marks carry only along correspondences, so continuing the review is
  safe; only trust needs the directory, and failing it asks for a grant again.

- **Carrying on the evidence of the text alone,** a unit's lines, its context lines and its
  footprint: all three travel with the code, so approved code extracted into another function
  with its context kept its approval (#250).
  Mapping the first line of each node around the unit along the line map was not enough either:
  a function's name alone on its own line changes with every first line kept, and a line that
  ends one function and starts the next lies in the file's root alone.

- **Reopening every approved change that lines are inserted inside,** as earlier versions did:
  an attribute and its comment added inside an approved dedent made the reviewer approve the
  whole dedent again (#246).
  Removing the inserted lines and parsing again was rejected as the proof: it shows the rest
  is the older head, not that the inserted lines left it in place, so it misses `}` and
  `function extracted() {` inserted between two calls.

- **The open pull request's base branch always wins.** It matches what GitHub shows, but a
  branch rebased onto the default branch while its pull request still targeted its old,
  squash-merged base was compared with where that base forked, so every commit the default
  branch gained since showed as the branch's work, with nothing to say why (#25).
- **The nearer base by commit count or diff size, or `git merge-base HEAD <pull request base>
  <default branch>`.** Counts rank histories that diverged, a smaller diff can hide work, and
  the three-way merge base loses which branch it came from, so the choice could not be
  explained.

- **The clone id as a ref in the clone**, `refs/code-review/clone-id`, created once: every
  worktree saw it and a new clone lacked it, but making it wrote a blob and a ref into the
  reviewed repository, which cr no longer writes to.

- **Choosing a review once, when `cr` opens:** the review last opened for this checkout and
  branch, else the branch's open pull request, else, on a branch with uncommitted changes, the
  working tree against the default branch under a key that names no branch, else
  `<default branch>..<branch>`.
  A pull request review records only pushed heads, so a reviewer who approved every hunk of a
  pull request in its checkout and then edited it saw everything stay green, even after
  reopening.
  A clean default branch did not open at all, and nothing followed a branch switch, a new pull
  request, a rename or a merge without restarting `cr`.

## References

- `crates/review-core/src/review/mod.rs` (`Review::open`),
  `crates/review-core/src/review/checkout.rs` (`Review::open_checkout`, `Review::subject`,
  `Review::choose_base`, `Ancestry`)
- `crates/review-core/src/review/live.rs` (`Review::live_history`, `Capture`, sessions)
- `crates/review-core/src/correspond.rs` (the carry rules, `Placements`)
- `crates/review-core/src/syntax/placement.rs` (placement keys and the omission table)
- `crates/review-core/src/syntax/insertion.rs` (the insertion proof and the insertion table)
- `crates/review-core/src/review/clone.rs` (the clone id)
- `crates/review-core/src/git/` (the command boundary, filters, `Repo::busy`, `FetchRepo`)
- `crates/review-core/tests/acceptance/checkout.rs`
