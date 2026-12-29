# Changelog

## Unreleased

## v0.6.0

- **Breaking:** a review nobody opened for 60 days is removed, its marks and notes included. The days
  count from when an app of this version first finds the review closed. To keep reviews longer, set
  `keep_days` under `[review]` in `~/.config/code-review/config.toml` to another number, or to
  `"forever"`.
- **Space approves in three more places.** On a folder while `O` or `/` hides files, it approves the
  files that show. In a JSON, TOML or YAML file's data view it approves the whole file, also while
  moves are folded. In the whole file (`=`) it approves the hunk at the cursor, also off screen. In
  each it used to refuse.
- **A review opens without waiting for GitHub.** Until `gh` said which branch the pull request
  targets, `Space` did nothing, up to 10 seconds on a bad connection. A branch you reviewed before now
  opens compared with the branch it targeted then, and follows when that changed.
- **Closed reviews share packs of unchanged files.** Each review kept a copy of all the repository's
  files. On Linux and macOS, the cleanup now lets reviews nobody opened for a day share those, also
  across clones; one directory of 49 reviews went from 3.7 to 1.1 GB.

## v0.5.1

- **Space counts on the first press.** In the whole file (`=`), on a `Cargo.lock`'s packages, on a
  hunk you folded and on one off screen, `Space` first showed the code and only approved when pressed
  again. It now approves at once. In the desktop app, holding it down no longer takes the approval
  back.
- **Finished reviews give their disk space back.** `cr` cleaned up after a review only when you opened
  that review again. Now each start of an app does it for every review nobody opened for a day, in the
  background.
- **A branch that follows `main` finds its pull request.** After `git switch -c topic origin/main` and
  a push without `-u`, `cr` refused the pull request `gh` found and compared with the default branch.

## v0.5.0

- **The terminal app's log says when and where.** Each line of `review-tui.log` starts with its time
  and the checkout, pull request or range it is about, since every window writes to the same file.
- **Reviews open in a partial clone.** After `git clone --filter=blob:none`, most reviews failed with
  `object … is missing from the repository`. `cr` now gets the missing files from the remote, into the
  review's own data, and leaves your clone as it is.
- **`cr` can be built with libgit2 instead of running `git`.** `cargo install … --features libgit2`
  builds it in. It is off by default, and the [guide](docs/guide.md#building-from-source) lists what
  libgit2 cannot read.
- **A mark no longer follows a rename that is only a guess.** When two files went away that have the
  same lines in another order, and a new one has them too, `cr` took the one git named for certain.
  Such a rename now reopens what you reviewed.
- **A push to a fork is noticed.** `cr` looked only at the default remote, so a push to another one, or
  to a branch of another name that yours follows, did not make it look up the pull request again.
- **Opening a pull request downloads only what your clone lacks.** `cr` downloaded the repository's
  whole history whenever it did not have the pull request's latest commit, again after every push, and
  failed with `object … is missing` in a partial clone. A shallow clone still takes it all.
- **Files with tens of thousands of edits open in seconds.** Regenerated data and rebuilt bundles took
  a minute or more. A review you started earlier stays slow on such a file: it keeps cutting its hunks
  as before, so that your marks stay.
- **A double click counts when the app is slow.** The terminal app timed a press when it got to it,
  so a slow redraw between two presses split a double click into two single ones. It now goes by
  when the presses came.
- **`cr` works with git 2.34 and newer.** It failed with `unknown option` on a git before 2.40, such
  as that of Ubuntu 22.04 or Debian 12. It now uses the options the installed git has, and says
  which version to install when that is too old.
- **The PDF sandbox has wasmtime's latest security fixes.** wasmtime 51.0.2, which runs it, fixes
  RUSTSEC-2026-0691, RUSTSEC-2026-0692 and RUSTSEC-2026-0693.
- **Space in the whole file never approves lines you have not seen.** The view `=` opens shows the
  new version only, yet Space there approved hunks that remove or replace lines. It now opens such
  a hunk in the diff instead, where you can approve it.
- **A broken Markdown alert is no longer approved as reformatting.** Joining `[!WARNING]` with the
  text on the next line turns GitHub's warning box into a plain quote, and the same goes for
  containers such as `:::danger`. Such a change now stays open for review.
- **`cr`'s commands show control characters as codes.** An escape sequence in reviewed code, a path
  or a note could erase lines of `cr show`'s output on a terminal or write to the clipboard, and a
  line break in a file name could add a line to what `cr export` and `cr walkthrough prompt` tell
  an agent. They now print as the apps show them, such as `^[[2K`, `^J` or `<U+202E>`; `--json`
  has reviewed text as it is.
- **`cr export` keeps a flag after a reformatting.** A flagged or accepted hunk that was only
  reformatted since was missing from the export, though `cr status` and the apps counted it.
- **Breaking:** `--file` reads a path from the directory `cr` runs in, as git does, so `src/`, `./src`
  and `../src` work in `cr mark` and `cr show`. In a subdirectory of the reviewed repository, give the
  path from there; elsewhere, as with `--review`, it still counts from the repository's root.
  `cr show --file` also takes a directory, and fails when nothing changed there instead of printing an
  empty review.
- **A partial clone's remote is found.** After `git clone --filter=blob:none`, `cr` did not see the
  remote, so it looked up no pull request, and with a second remote it compared with the local
  default branch, which hid unpushed commits.
- **A note stays when its hunk goes.** A note disappeared from the apps and `cr show` as soon as its
  hunk split, merged with another or went away. It now shows at the top of its file's diff as
  outdated, and in the overview and `cr show`, also once the file has no changes left. In
  `cr show --json` it is under `outdated_notes`.
- **A unit ID copied with `Y` keeps naming its hunk.** In a review of the checkout, the copied ID
  could come to mean another hunk once the working tree changed, so an agent's note or approval
  landed on code nobody meant. Copying now records what is on screen first, as marking does, and
  the ID has the review's tag, as `cr`'s commands take it.
- **The desktop app shows control characters as codes everywhere.** A commit message, a pull request's
  title, description or label, or a branch name could hide or reorder its own text there, unlike in the
  terminal app.
- **Search and the commit list do not depend on your git configuration.** With `grep.column` a match
  started with its column, with `submodule.recurse` a search listed matches in submodules, which do
  not open, and with `log.showSignature` a commit showed its signature check instead of its ID.
- **A pull request shows its title and state as of the last sync.** They were those of the sync
  before, so a merged pull request still said "open".
- **A merged pull request shows its changes.** One that landed with a merge commit opened empty, a
  review under way lost its hunks at the next sync, and one whose base branch was deleted did not
  open.
- **A checkout opens in spite of a file git cannot read,** or a folder just made a repository with
  `git init`. Everything else is reviewed, and the review names what is missing, also as `unreadable` in
  `cr`'s JSON. It now names the files of a folder you may not enter too, which showed their staged
  version, or not at all, without a word.
- **A file whose name is not UTF-8 can be reviewed,** under its escaped name, as in `men\xfc.txt`. One such
  file kept the whole review from opening.
- **A folder you may not enter no longer slows the live view down.** One such folder turned the file
  watch off, so every edit showed up to 5 seconds late.
- **A log file written all the time costs next to nothing.** Every write to an ignored file in a watched
  folder ran several git commands over the whole index.
- **The overview's revisions follow the checkout.** They stayed as they were when the window opened.
- **Approving many hunks at once is instant.** `Space` on a folder, `gA` and `cr mark` with
  `--committed`, `--file` or `--category` waited for the disk once per hunk, 12 seconds for 5,000 on a
  fast one, and could end with part of them marked.
- **`cr show | head` ends quietly.** A command whose reader stopped reading ended in a crash report.

## v0.4.1

- **The status line is quiet.** It no longer narrates what the window already shows, such as that
  a hunk was approved, that a file is done and which one is next, or that the last hunk is
  selected, and what it still says takes a few words: `Not marked: still checking`,
  `Copied 3 lines`, `Fetching…`. A message ends with the first key after it showed, and until then
  nothing hides a mark that was not taken or a failure, whatever else happens meanwhile. The
  number of reviewed hunks shows there as `20/302 hunks` only while the files pane is hidden, and
  the automatically approved ones no longer do, as the files pane's meter shows them. That a pull
  request's base is missing from the checkout, or that only the last recorded revision can show,
  now stands in the header for as long as it holds.
- **Changed images show quickly over ssh.** `cr` sends each version to the terminal as a small PNG
  of at most 128 KiB instead of its raw pixels, which took up to 2.7 MiB. A screenshot takes 30 to
  80 KiB; a photograph shows a little softer where it would take more.
- **Quitting twice no longer hides that a mark was not saved.** Two quick presses of `q`, as a slow
  connection delivers them, left before the failure ever showed. Now it shows first, and the next
  `q` leaves.
- **Both versions of a changed image show at the same scale** in the terminal, so the same spot sits
  at the same place in each. The head could show a cell larger.
- **A change of a single pixel shows.** `o` tints a spot of the screen for every changed pixel of
  an image, large enough to find however small the image shows. A change of a few pixels blended
  into the ones around it before, and only the count told of it.
- **The hunk indicator is plain colored text.** `hunk 1/3` under the diff shows in the color of the
  hunk's review state, without the colored background it had, and starts under the file's name.
- **A new file moved after you accepted it says so.** When a later revision moves a file it adds,
  with the same contents and mode, its header and `cr show` name the file you reviewed, such as
  `same as revision 1's src/format.ts · new path`, instead of claiming no sure match. It stays
  open, since nothing else asks about the new path, and one Space accepts it.
- **A cut line says when it hides a change no mark shows.** The `…` at the edge of a line too
  long for its room stands on a change's color when the text it hides changed its whitespace,
  other than a re-indent, or its line ending, such as `CRLF` to `LF` or a final newline added or
  dropped, as it already did for changed words.
- **A `Cargo.lock` reads as its packages' version moves.** In either view its change shows in
  place of its text as one quiet row per package, `serde 1.0.216 → 1.0.217`, `+ foo 0.3.1`,
  `− bar 2.0.0`, or `serde 1.0.217 · checksum changed` for a package changed at the same
  version, paired by name and source rather than by place, then how many hunks change the
  lockfile outside these packages, such as its own version; checksums and dependency lists stay
  folded. An added or deleted lockfile lists every package as added or removed. Find searches
  the rows, Enter on one shows the text at that package's hunk, its code shown, and `d` turns
  the rows off or on. The packages mark nothing, so a review key on them shows the text, where
  the hunks mark; a lockfile whose packages are the same, or that cannot be read, shows its
  text under why.
- **A hunk's bar shows where it ends and whether you approved it.** Each hunk's bar stops short
  at its first and last rows, a one-row hunk's at both ends, so hunks of one color that touch,
  such as the edits and re-indented lines of one rewritten statement, still read apart, and the
  selected hunk's bar spans exactly what Space marks. A row approved automatically shows `A`
  beside its bar, until you reopen it. The bar's room is a cell wider for the `A`. Space no
  longer marks a hunk whose header or leading context is all that shows; it shows the hunk's
  code first.
- **A blank line added before new lines reads as part of them.** Lines added where only the new
  version has them, after a new blank line, show as one insertion with that blank line, so the line
  before keeps its own line break and Python and Go no longer show a whitespace change there.
- **A formatter's quotes are formatting.** A change of a plain string's quotes in JavaScript,
  TypeScript or Python, such as `'./money'` to `"./money"`, as prettier and black make it, is
  proven formatting, so a formatter's run shows quiet and the one real edit in it stands out;
  beside a real edit in one hunk the quotes are not marked. A string with an escape, a quote or a
  prefix, a docstring, a JSX attribute or a string in type syntax keeps its quotes. Semicolons and
  parentheses a formatter adds still show as edits.
- **A change in a generated file, a lockfile or a snapshot is one rule until expanded.** It
  stands at its place as a folded hunk does, naming where it is and what it hides, such as
  `L14 · snapshot · 1 added line hidden · ⏎ shows the code`, without the unchanged lines around
  it, which read as the change before; Enter or a click shows its code in place and Enter hides
  it again. A run of them reads as a list, and the file view shows the file's lines around them.
  A hunk's header no longer stands above another hunk's lines where a few unchanged lines join
  the two, a change without lines, such as a mode change, says what it is in a row above its
  entries rather than in a header, and lines revealed in a gap show next to the change after it
  whether or not its code shows. Lines a change only removes are named by their base lines,
  such as `base L21–22`, hidden or folded.
- **The unified view numbers the new file only.** A removed line no longer shows its old number in
  the column that numbers the new lines, so the numbers in a hunk never repeat or run backwards;
  side by side still numbers each side in its own file.
- **A fold of approved code says where it is.** The row that stands for a folded hunk names the
  lines it hides and the scopes around them, such as `L7 · 1 line accepted · fn daily_summary`,
  as a fold of unchanged lines names its scope.
- **A rewrapped paragraph reads once, only its changed words marked.** A line comment, such as a
  doc comment, or a Markdown paragraph outside a list or a quote, rewrapped with a few words
  changed shows once, in its new wrapping, with only those words marked, rather than both
  wrappings in full; a word that only moved to another line is no change. A comment only
  rewrapped shows once as changed lines, never as a reformatting. Block comments, Go's comments,
  doc comments inside a Rust macro, and paragraphs whose code blocks, lists, hard line breaks,
  markers or line endings change still show both versions.
- **A line break or line ending removed inside a string or comment shows.** A change that
  removes a line break or changes a line's ending, as a blank line deleted from a raw string or
  a comment whose CRLF became LF, shows the old lines above the new ones; before, it left no
  trace.
- **Lines that only changed their layout read quiet beside a real edit.** Lines the diff shows
  once whose every change is layout the proof shows means nothing, such as the fields gofmt
  re-aligns around a new one, are signed `≈` and drawn quietly, as a proven reformatting is, so
  the real edit stands out.
- **Approving a change saves in milliseconds.** Saving the approval of one change, or of what
  the commits hold with `gA`, extends the history the window shows by the records the review's
  log gained since, instead of deriving every revision again under the lock, and marks and notes
  parse only those records. On a review of 142 revisions, approving a change saved in 3 ms
  instead of 250 ms.
- **The static Linux builds allocate with mimalloc.** The `cr` binaries in the archives without
  `_gnu` in their names use mimalloc in place of musl's own allocator, which serializes
  allocations across threads.

## v0.4.0

- **tmux configuration is highlighted as tmux.** `.tmux.conf`, `tmux.conf` and `.conf` files in a
  `tmux` folder, chezmoi's `dot_tmux.conf` among them, take tmux's grammar in place of Bash's,
  which misread its format strings and keys; the shell commands they run are still Bash.
- **The selected hunk's place shows under the code.** `hunk 4/9` sits at the code view's
  bottom-left corner, on the status line, whose message moves to the line's right end, so the
  key hints have the whole bottom row. The message no longer repeats what the window shows: it
  names no revision, which the bottom bar and the newer revision's notice name, and the line
  follows it with how many hunks were approved automatically, and how many were reviewed only
  while the files pane is hidden, so `Up to date. Revision 2 · 12 of 12 hunks reviewed · 3
  auto-approved` reads `Up to date. 3 auto-approved` beside the files pane.
- **Breaking:** highlighting comes from [illumine](https://github.com/romnn/illumine), the library
  it was extracted into, with the same languages, tones and theme colors. A build from prepared
  grammar sources now reads them from `ILLUMINE_GRAMMARS_DIR`, an absolute path, in place of
  `CODE_REVIEW_GRAMMARS_DIR`, and prepares them with illumine's `task grammars:fetch -- --into
  <dir>`, as code-review's own `grammars:*` tasks are gone. A language name written in quotes
  is no longer read as that language: a Justfile's recipes under `set shell := ["bash", …]` stay
  plain, as does a Markdown fence labelled `'sql'`; without a `set shell` line recipes are still
  highlighted as Bash.
- The diff's header shows the selected hunk's status at the right of its second row, under
  the line counts, with the scopes alone under the path: what kind of change the hunk is and
  the file's details, each in italics in the color of what it means, such as orange for
  `changed since revision 1`, purple for `moved code` and cyan for a rename. A narrow header
  gives up the file's details, then the scopes, then why the hunk needs review before what it
  asks of the reviewer, such as `shown whole`, says `unified` while side by side does not fit,
  and a hunk reopened with the code it had reads `same as revision 1 · reopened in between`.
- In a folder's diff, the header names the file whose code is at the top of the diff, whether
  the files or the diff have the keys, and follows it as the diff scrolls, so code whose own
  file header scrolled off above still says which file it is in. The selected hunk's status
  stays on its second row wherever the hunk is, after the hunk's path within the folder when
  that is another file, and its scopes show while the hunk is in the file at the top. The
  folder's file count, line counts and meter no longer show in the header; the tree marks the
  folder and its progress. In any diff, the header tells of the selected hunk only while the
  diff has the keys; while the files have them, it tells of the file alone.
- In a repository with no remote, `cr` on the default branch reviews every unpushed commit
  against the empty tree, rather than only the changes not yet committed. Other branches still
  compare with the default branch.
- `cr --worktree`, `--worktree HEAD` or `--worktree <branch>` in a repository with no commits
  yet reviews the working tree against the empty tree, as plain `cr` does, instead of failing
  with "invalid review target".
- A tagged hunk, such as one saying `no sure match to revision 1 · shown whole`, no longer
  puts its header between two adjacent lines when the unchanged lines before it show whole: a
  header row stands only right after a gap or a fold row, or at the file's top, and elsewhere
  the hunk's bar and the diff's header say what kind of change it is.
- A rewritten statement reads as one diff: changes within three lines of each other show no
  header rows between them, whether they are edits, lines only re-indented, rewrapped comments
  or changes since review, and re-indented lines among edits that still show no longer fold
  away when approved. A line proven formatting-only is signed `≈` rather than `~`, so it reads
  apart from an edit without color too, a change since review keeps an orange bar, and the
  diff's header names the selected hunk's kind. A folded hunk is no longer a header but a
  fold row like the rule of unchanged lines, at the indentation of the lines it hides, such as
  `── 2 lines reformatted only · auto-approved ──` or `── 40 lines → 1 line to review ──`,
  so an edit after it never reads as part of it; Enter, `za` or a click opens it in place, in a
  folder's diff too, and a label longer than the pane pans with the code.
- Approved code that moves into another function, block, table or section together with the
  lines around it needs review again, and a change since review that moved shows whole rather
  than as a delta, in Rust, Python, JavaScript, TypeScript, Go, JSON, TOML and Markdown: where
  code stands is read from the syntax around it, so edits elsewhere and a formatter's edits still
  keep marks. In those languages a file that no longer parses keeps no marks across a change to
  it, and a renamed function or changed condition reopens the approved code inside it.
- `[review] auto_approve_comment_rewraps = true`, off by default and also in the settings list,
  approves a hunk that only moves where a comment's lines break, its words in the same order,
  as formatting-only hunks are, against the base and since a review. Its hunk says
  `comments rewrapped · auto-approved` or `comments rewrapped since revision N`. Only comments
  that read as prose rewrap; directives, lists, code and other structured comments stay exact.
  `--no-auto-approve` turns it off too.
- `d` twice in a data file comes back to the search match the reviewer was on, not only to its
  hunk, so `n` goes on to the next match.
- A review that opens at a hunk stays on its change once the review state is checked, also when
  the checked view shows the change as its changes since review rather than whole.
- An approved change that a later commit only reformats, such as a Markdown paragraph rewrapped or
  a call a formatter joins onto one line, counts as reviewed with its earlier verdict where
  formatting-only changes are approved automatically (the default), and its hunk says
  `reformatted since revision N`. With `auto_approve_formatting = false` it still shows what
  changed.
- A formatter's edit inside an approved change that re-indents code, such as joining one call in
  a block whose wrapper was removed, no longer reopens the whole change: the re-indented lines it
  left as they were keep their approval, and only the reformatted lines need review.
- The file header takes two rows: the whole path on the first, whenever its row can hold it,
  and the selected hunk's scopes, label and the file's details on the second, instead of
  shortening the path to make room for them beside it.
- A file or folder opens at its first hunk that needs review, as after changes to a file
  approved before: a file left at a hunk approved since comes back at the first open one
  rather than there, and a folder's diff no longer opens at its top.
- An approved insertion or deletion beside another change of the same hunk, and that change, no
  longer reopen when a commit or a rebase changes their file elsewhere.
- A hunk reopened because its match to the reviewed change is uncertain now says so, as "no sure
  match to revision N", instead of saying that the target branch moved or that it changed.
- Approved items of a Markdown list, such as entries the branch added to an index, keep their
  marks after a rebase onto a target that added entries of its own at the same place.
- The files pane's hunks bar reads full at 100% when some hunks were approved automatically:
  their share is a quieter tone of the bar's fill rather than one close to its empty track.
- Reviewing large files with small edits uses less memory and lays out the diff faster after
  marks, folds and updates, in both unified and side-by-side layouts.
- Opening a review again lands at the hunk it was quit on in a large file too, rather than at
  the file's first hunk that needs review.
- A formatter breaking a list onto several lines and adding a trailing comma, or joining it and
  removing one, is reformatting only: in Rust parameters, arguments, arrays and struct literals,
  JavaScript and TypeScript arguments, parameters, objects and arrays, and Python arguments,
  lists and dictionaries. A comma that can change meaning stays a change to review: in a Rust
  item under an attribute other than a bare `cfg`, in a macro, in a tuple or a subscript, and
  next to a comment. Cached analyses are recomputed once.
- A machine busy with other work no longer leaves a large file plain: highlighting's two-second
  budget counts the CPU time it spends, not the time it waits. A file whose highlighting still
  runs out of time says "highlighting stopped early: CPU budget" in its header.
- The desktop app fits the diff header and the status line to their text as it draws it, so
  text in a fallback font, such as Chinese or Japanese, no longer leaves the status short of the
  line's right end or runs it into the newer revision's notice.

## v0.3.0

- **Breaking:** a reboot or remount that renumbers the disk, or switching between the musl and
  glibc builds of `cr`, no longer opens every checkout's review empty. A checkout keeps its review
  for good, and a clone made anew at the same path continues it. `cr` asks for trust in each
  checkout once more after upgrading, and again whenever the clone there is made anew. An
  earlier version of `cr` refuses a checkout once this version has opened it, instead of opening
  an empty review: quit every running `cr` before upgrading, and upgrade every `cr` you run.

- Review shortcuts use the targets from the last presented frame. Repeated navigation keys
  in one batch all move, and Enter opens the displayed hunk, file, or picker result.
  The engine can refuse a queued mark if another provisional capture takes its revision number
  first.

- Opening a long review whose analyses are not cached yet replays its history about twice as
  fast, analyzing upcoming revisions' files in parallel within a fixed memory budget.

- PDF previews extract text and render pages faster, and the `cr` binary is smaller.

- Search in a folder diff keeps review actions on the matched file through layout changes and
  captures. An off-screen hunk must appear in a frame before a review key can mark it.

- A folder showing one changed file uses that file's own view, folds, spacing and diff actions.
  Consecutive lines read without extra blank rows between hunks.

- **Breaking:** PDF previews now use pdfium-wasm on every release target, with memory and time
  limits and cancellation. Build with the default features for PDF support. Remove
  `--features pdf-rust` and any `--no-default-features` used to select it. You can also remove
  `PDFIUM_LIB_DIR` and the prebuilt pdfium setup.

- Reviews open and update before move and copy detection finishes.
  The status bar says “finding moves and copies…” while move folds are pending.
  Recaptures reuse an in-memory base index.

- **Faster startup, live updates and scrolling on large working-tree reviews.** Unchanged files
  reuse their pre-move evidence across captures while keeping full move detection and formatting
  proofs, correspondences reuse unchanged-file links and cached pairs, continuous edits skip
  superseded work while still publishing bounded checkpoints, startup combines archive imports
  and keeps one validated provisional analysis slot, large diff layouts move off the UI thread,
  background terminal updates coalesce to 16 ms frames, and background highlighting batches files
  per blob reader.
- **Moves are chosen together, and never guessed.** A block moved with an entry inserted into
  it, or with a few lines edited, is one move with edits, the new lines shown once, instead of
  several moves; two short runs around an inserted line make one move. Moves are weighed against
  each other as a whole rather than longest first, and a move shows only when it pairs a line of
  its own, one that occurs once before the change and once after it. The count covers blobs up
  to 8 MiB with no NUL byte in their first 8,000 bytes. Within those blobs, a block moved to two
  places, from two, or whose code an unchanged file also holds, shows removed and added in
  full. Added code with one exact origin in those base blobs shows a note such as
  "copied from src/a.rs:3–9" when the origin has a UTF-8 path, and stays code to review.
  Several moves out of or into one hunk each fold to their own line, and Enter on that hunk
  follows each in turn. Cached analyses are computed again.
- **Breaking:** move IDs carry their evidence. `cr show` prints a move as `m3.4f9a2c1b7e0d`
  rather than `m3-0002`, and `cr mark` refuses the old form, which may name another move after
  an analysis is computed again. Run `cr show` again and pass the move ID it prints.

## v0.2.0

- **A moved block shows its edits as a hunk does.** A block that moved, was re-indented and had
  a few words changed shows each line once where it arrived, only those words marked, instead of
  every line twice; Python keeps a re-indent visible, since it reads indentation. Edited lines
  shown old above new pair with the line most like them, so a line inserted among them no longer
  sets every later line against the wrong one, side by side too, where a line with no such
  partner faces an empty side. Cached analyses are computed again.
- **PDFs preview in the Linux release.** On Linux, the Homebrew cask now installs a `cr` that
  embeds pdfium, so a changed PDF shows its page text diff and rendered pages as it does on
  macOS and Windows. It needs glibc 2.28 or newer, and its archives on the releases page end in
  `_gnu`. The static Linux binaries, which run anywhere, read and render PDFs too, with the
  pure-Rust hayro, and a `cr` built without PDF support says so on a PDF's row instead of calling
  it binary content.
- **hellnah policies highlight their conditions.** In a `.toml` file of a `hellnah` folder,
  each `when` value is highlighted as the CEL expression it is, rather than as one flat string.
  CEL files (`.cel`) are highlighted too.
- **Deleted text is no longer struck through.** The deleted words of a line shown once keep
  their red mark, and a deleted file in the files pane its `D`, without a line through them,
  which was harder to read. `[view] strikethrough = true`, or `Deleted text` in the settings list
  (`T`), turns it back on.
- **See a JSON, TOML or YAML file's changes by path.** Press `d` on a changed JSON, TOML or
  YAML file to list each changed value under its path, such as `/entries/2/title`, with only its
  changed words marked, so re-indenting shows nothing. A TOML or YAML value shows the lines that
  declare it, such as `version = "0.1.1"`, even for a TOML table declared in several places, as
  a workspace's dependencies often are. A YAML path starts at its document, such as
  `/1/spec/replicas` in the second document of a Kubernetes manifest; a document added,
  removed or moved among others shows whole. A YAML file with an anchor, a merge key, a tag or
  a key that is no string keeps its text, saying why, and a template, such as a Helm chart's,
  has no data view. Enter shows the entry's hunk in the text, and `d` shows the text again.
  Space there approves every hunk whose changes the view shows whole, once every summary of
  moves is expanded; hunks with a change it cannot show, such as reformatting elsewhere, in TOML
  a comment or a trailing comma, or in YAML a line with a comment, stay open and are listed under
  `Shown only in the text view`. `K` hides key reorders, which then leaves their hunks to the
  text instead of approving them.
- **See moved JSON entries as moves.** In the data view, an entry moved unchanged to another
  path, such as from `/unreleased` into a new release, shows once with both paths instead of
  removed and added, and all of them between the same two places fold into one line such as
  `10 entries moved from /unreleased to /releases/0/entries`; Enter shows them. Only an entry
  that occurs once in each version pairs, so an edited entry, or one with a copy elsewhere,
  still shows as removed and added.
- **Re-indented code stays where it is.** New reviews align lines by their code, so nesting a
  block one level deeper shows only the edits made inside it. Re-indenting is proven
  reformatting where the language ignores indentation. In Python and YAML it shows once, with
  the indentation change marked. Existing reviews keep their hunks and every mark.
- **The bottom bar says which hunk is selected.** A pill at its right end reads `hunk 4/9`,
  filled in the color of that hunk's review state. It counts a folder's hunks across its files,
  names the hunk under the cursor in the whole file, and shows the file's hunk count in the
  tree. Key hints make way for it on a narrow screen.
- **A line reworded in several places shows old above new.** A sentence rewritten word by word,
  such as a changelog string in JSON, no longer shows as one line with struck and marked words
  running together. A line shows once only where it holds old text at one place.
- **The selected file stands out in the files tree.** Its row has an accent bar at the left
  edge, on an accent tint that is stronger while the tree has the keys.
- **The files tree's bands are neutral grays.** On light themes the selected file's row is a
  pale gray rather than a heavy slate, in 24-bit color and in 256, so names keep their colors
  on it, and a theme's own selection still shows on it. In 256-color terminals every theme's
  bands are grays near its own, a file's review state keeps its color on them while an open
  name stays as muted as the theme's text, the selection and the copy's flash stay calm blues
  or grays with the flash always a step brighter and the text on them keeping its color, and
  a changed word's mark keeps its red or green or turns gray, never brown.

## v0.1.0

- **Breaking:** `cr` and `cr open` now default to reviewing the checkout. The terminal review
  follows edits and branch switches. Pass a pull request number or URL to review it.
- **Breaking:** Review commands use the IDs printed by `cr show`. Scripts using bare IDs must
  supply `--review`, and file and category marks require `--revision`.
- **Breaking:** The `cr worktree` subcommand has been removed. Press `=` to browse the full file
  in an open review.
- **Breaking:** The default diff shows the whole file around its changes. Press `v` to see separate
  hunks again. Use `|` to switch between unified and side-by-side layouts and `S` to cycle styles.
- **Navigate and approve changes faster.** Review whole folders, hide fully reviewed files,
  wrap long lines and approve the checkout's committed changes in one step.
- **Focus on what's changed since approval.** Review new edits to approved hunks on their own,
  keep approvals for identifiable edits after a rebase and auto-approve proven Markdown prose
  reflow.
- **Compare changed images and PDFs.** Supported terminals show both versions side by side.
  PDF builds also show a page-by-page text diff.
- **Review storage stays outside the reviewed repository.** Existing reviews migrate on first
  open, and `cr drop` removes saved reviews.
- **Select and copy text throughout the review.** Use the mouse in diffs, lists and overlays.
- **Saved pull request reviews reopen before syncing.**

## v0.0.5

- **The file pane fits its tree.** It adjusts automatically as files change.
- **Deep folder trees are easier to scan.** Single-child folder chains collapse into one row,
  and long names shorten in the middle so file extensions remain visible.

## v0.0.4

- **Working-tree reviews update live.** Edits appear as files change, and the review keeps your
  place.
- **File navigation is more responsive.** Diffs appear as you move through the tree, with syntax
  highlighting loading in the background.

## v0.0.3

- **Breaking:** The `cr` binary now opens the terminal app and replaces `review-tui` in releases.
  Subcommands still drive reviews from scripts.
- **Review uncommitted work against the default branch.** With no pull request to open, `cr`
  automatically includes local edits.
- **Syntax highlighting covers common file types and templates.** A template highlights both
  its template syntax and the language it generates.

## v0.0.2

- **Review GitHub pull requests and local diffs with `review-tui`.** Browse changes in a file
  tree with unified or side-by-side diffs.
- **Keep hunk approvals and notes across revisions.** Code moves are shown with their edits,
  and changes proven to be formatting only are auto-approved.
- **Use the separate `cr` CLI for scripts.** Inspect review progress, mark changes and export
  flagged or annotated hunks as Markdown or JSON.
