# 14. Only background work reaches the engine

**Status:** accepted · **Date:** 2026-11-27

## Context

The UI thread of review-tui and review-gui only draws, maps input to model calls and runs
effects; it never blocks. Until now that held by habit: the model kept the review, the watch on
the working tree and the language servers in fields any model code could reach, so a blocking
call compiled on the UI thread, and several had crept in. Reading trust took the log's lock as a
capture showed, granting and revoking trust appended to the log in the key handler, a new head
stopped and waited for the language servers, and the watch and the servers waited for git,
threads and processes as they were dropped.

Trust guards running the reviewed code. A language server reads the workspace's build
configuration, which can name any program as a `rustc` wrapper, and with its builds on it runs
build scripts and proc macros, which can run anything and write anywhere the reviewer can. Its
writes were safe because they were synchronous: a revocation stopped the servers under the lock a
launch holds while it reads the stored grant. Moving trust off the UI thread must keep that: no
server starts on code the reviewer did not trust, and none keeps running once the window says a
revocation took effect.

Previews read and process whole files. A changed image is decoded and fitted, and a changed PDF
has each version's page text extracted and diffed and its page pairs rendered, in review-tui
the one beside its text and in review-gui's page viewer those in view. Each takes far longer
than a frame on a large file,
and the reviewer keeps moving between files, pages and through the viewer meanwhile.

Background work is finite or it waits. The finite kind, such as opening and verifying the
review, analyses, texts, highlights, previews and captures, runs until it is done and
competes for the machine's cores; after a change of the analysis format, verifying a
100-revision review replays its history for a minute. The kind that waits, for the working
tree to change, a language server or `gh` to answer, holds a thread for as long as that
takes. Saves and the engine's stop must never wait behind anything, since quitting waits for
them.

Where a server runs decides what it can do and what a grant means. It needs the code on disk.
The reviewer reviews the checkout, a branch's working tree against its base, with their own and
agents' edits arriving through the live sync; pull requests that are not checked out are not
reviewed in practice. rust-analyzer is useful only with its builds on, in the project's own build
state.

## Decision

- **One engine handle, private to background work.** `review_ui::model::engine` holds the review,
  the checkout's review that holds the trust in it, the watch and the language servers. The
  model can neither look into the handle nor clone it: all it can do is queue a job that runs
  with the engine's parts, through the existing effects, whose outcome comes back as plain data,
  or hand the handle to the job that stops it. The wait for the working tree to change holds only
  the watch's waiter, which holds the watch weakly, so no wait keeps the engine alive. The
  opening job assembles the handle. The title and paint read a plain copy of `ReviewMeta`.
- **Each job holds the review it reads.** A job holds the engine's parts from when it is queued
  until it ends, and with them the review, whose lease
  ([ADR 4](0004-a-working-tree-review-follows-the-disk-and-records-what-is-marked.md)) keeps
  every snapshot the job reads, such as a capture the window no longer shows, from being
  compacted away; nothing else pins what a window shows.
- **A front end can only start a job.** A job is opaque: its one public operation runs it in the
  background and hands its completion back, so no front end can run it in place on the UI
  thread. Both apps run every job that way, a wait for the working tree included, so there is
  one effect for jobs.
- **One pool runs the finite work, what the reviewer looks at first.** The app has one pool of
  worker threads, one per core and two at least, which starts a worker only when a job finds
  every worker busy. Each job names its lane as it is queued, and a worker takes the oldest job
  of the most urgent lane: `Selected`, what the reviewer looks at (the opened review, the
  analysis of the revision on screen, the selected file's text, highlights and preview, a
  data view's read, keyed by both blobs as a preview's is, a picker's search); then `Shown`, the rest of what shows (the other files' texts, a few at a
  time and one read after another, their highlights, captures of the working tree and the
  watch's start, readings of trust); then `Background`, what checks or fetches behind it (the
  review's verification, move and copy completion, fetches), which never takes the last worker. So a replay of the
  whole history never keeps what shows waiting for a worker: at worst it waits for another
  job that shows to end. A job that waits outside the app (for the working tree, a language
  server, or `gh` looking up a pull request, one at a time), the cleanup of the other reviews as an
  app starts, a save, the jobs that stop the
  engine or end the review in the window, a revocation, and the watch on the grant, which
  must stop the servers within its interval, each run on a thread of their own, which nothing
  in the pool holds back.
  The pool cancels nothing; a job that a newer request may supersede checks for itself whether
  it is still wanted, as a picker's search does before it lists the tree and again before it
  matches. The selected file's text, as a preview, has one read outstanding at a time, which
  reads the blob the selected file wants as it starts, whatever a read of the other files'
  claimed: moving across files while it waits retargets it, and the selected file never waits
  for a read of others. It looks the blob's size up first, so an oversized one, such as a
  large asset's, holds it only for that lookup, never while git streams its bytes.
- **Move and copy completion keeps one running job and the latest diff wanted.**
  The model's existing capture and frame publication path supplies the latest prepared diff to
  the pool.
  A superseded job checks at blob and detector boundaries.
  An index build continues while the latest diff needs the same base tree, and stops when the
  base becomes obsolete.
  Capture preparation and save readback use the ordered units without acquiring the index lock.
  A detector encountering another builder or a contended index slot scans independently.
  It reads candidate origin blobs after releasing the slot.
- **Nothing that blocks is dropped on the UI thread.** As the app quits, the job that stops the
  engine closes the language servers' owner for good, stopping them, and lets go of the watch, and
  quitting waits for it as it waits for saves. A job still running keeps the review, and a capture
  the watch, until it ends, so the stop never waits for it. The watch starts outside its slot's lock
  and is installed under it. The job that ends the review in a window whose log or clone was
  replaced and the job that stops the engine both close the slot for good under the same lock, so a
  watch that finishes starting after that is dropped by the job that started it. Its start, and each
  change it saw, lands only while the review goes on in the window and the engine is not stopping,
  so a late one arms no wait and no capture. Wherever the last holder of anything that blocks lets
  go of it, as when the model is dropped, a job never runs or a review opens after the app closed,
  it is dropped on a thread of its own.
- **The driver takes no input once the app closes.** From the moment the engine starts to stop,
  `Driver::update`, the one way a front end changes the model, runs nothing and returns nothing,
  so no key, click, scroll or layout acts and nothing it would change goes unsaved; no capture
  shows either. Jobs' and timers' completions keep landing through `Driver::complete`, which is
  how the engine's stop lands and the app quits.
- **Previews are jobs too, keyed by what they read.** One job reads both versions of a changed opaque
  file: a PDF's page text and page sizes, paired and diffed, keeping both versions' bytes, or
  else, where the front end shows images, both images decoded and fitted for their comparison.
  Another renders a page pair from the bytes the read kept into the image comparison's rasters,
  at one fixed resolution: in review-tui the pair the navigator selects while the reviewer
  shows the pages, and in review-gui, which shows a PDF's pages only in its page viewer, a pair
  in the viewer's view. Each is keyed by both blobs, a render by
  both page indices as well, and lands only while its key still shows, the selected file's pair
  or a pair in the viewer's view, so a late result never shows under another file or page. One
  read and one render run at a time, the viewer's renders in the comparison's one slot; the key
  shown when a job ends starts next. The comparison keeps one result. The viewer keeps the
  renders it showed last, never more than its bounds in count and bytes, the least recently in
  view going first and never one in view: a render that does not fit beside those in view is
  not kept, its pair showing a placeholder. What a pair's pixels showed and how many bytes its
  render took stay known after its render goes, and it renders again only once it fits beside
  the renders in view, so no pair renders again only to be refused. review-gui draws a page at its render's own size, never a grown copy. A job whose key no longer shows, as once the
  reviewer moved on while it waited for a worker or scrolled it out of the viewer, stops at its
  next boundary. The same cancellation handle interrupts running pdfium calls at Wasmtime's
  epoch checks. Cancelled work and superseded successes are discarded.
  The most recent 64 terminal PDF failures, including reports from superseded jobs, are kept
  by blob pair. A file read error shows during the current visit, and revisiting retries it.
  The first PDF job compiles pdfium-wasm's module once per process, with the disk cache disabled.
  Each document opens in its own instance, with 256 MiB of linear memory and ten seconds to
  finish. The blob size is checked before reading it and the page count before extraction.
  The sandbox bounds the UTF-16 data copied to the host and then counts the decoded characters
  against the per-page and remaining document limits. The viewer takes row heights from the
  page sizes measured during extraction. A PDF that exceeds a bound, is encrypted or breaks in
  the sandbox shows a reason on its file row. Renders use the bundled Droid Sans Fallback font
  for CJK text whose font the PDF does not embed.
- **Language servers run only in the checkout, on the code on disk.** A server runs in the
  checkout's working tree, its current directory and workspace root, with rust-analyzer's builds
  on and the project's own target directory. It is the one exception to cr writing nothing into
  the reviewed repository
  ([ADR 4](0004-a-working-tree-review-follows-the-disk-and-records-what-is-marked.md)): once the
  reviewer trusts the checkout, the server builds there, writing `target/` as the reviewer's own
  Cargo would; cr's own commands still write nothing there. Go to definition runs only where what
  shows is the code on disk: the newest revision of a review of the working tree, the checkout's
  review or one opened with `--worktree`. A review of a range or a pull request, or an older
  revision, says so before it asks for trust: check out the branch and review it there.
- **One grant per checkout and clone.** The checkout's review holds it, keyed by the working tree
  and the clone, as a `trust` event of scope `in_checkout` in its log. It covers whatever the
  checkout holds after later edits and branch switches, until it is revoked, and only while the
  checkout is the same clone. A `--worktree` review shares it: the opening job binds the
  checkout's review of the clone there then. The question asks afresh for running in place, and
  says that build scripts, proc macros and the workspace's configuration can run any program
  and write in the checkout. Decisions recorded for tools running in copies of the code, of the
  whole review, one snapshot or the checkout's copies, stay readable in the log and grant
  nothing.
- **A lookup checks the disk before the question and after the answer.** One preflight runs
  before the trust question on an untrusted checkout and again as the lookup starts, since the
  disk may change while the question is open: the tree of the head the last frame showed must
  be a capture of the working tree taken now, with every filter off, recording and pinning
  nothing, refused while git is busy (`Review::tree_on_disk`); the capture takes the path every
  capture takes, writing what it needs into an object database of its own that reads the
  archive of the checkout's review and goes with it, so it adds nothing to the archive and
  nothing to the checkout. The file asked about must have a language server configured and hold
  on disk the text on screen, so the cursor's line and column name the same bytes, which a file
  git keeps at its staged version under a filter, or one a sparse checkout leaves off disk, need
  not. So code that is not on disk is refused before any server is asked, and on an untrusted
  checkout before the trust question, so the reviewer never grants trust for a lookup that
  cannot run; the question opens only if no other key came since the `g d` that asked for it,
  so it never covers an overlay opened meanwhile. Once answered, the tree is checked again, and
  an answer is dropped when the disk, the view or the trust changed while it ran. A definition
  in a file of the snapshot on screen must hold on disk the text of its blob there, found by
  that one path in the snapshot's tree and compared line by line before anything is built from
  it; one elsewhere, such as in the standard library, opens as read from disk. It opens in the
  buffer on screen only when that buffer shows the same text.
- **A server outlives the captures and holds no text of the client's.** It keeps the index it
  built while the reviewer and agents edit. Each question opens the file with its text, which is
  its text on disk, and closes it once answered, so the server reads every file from disk again,
  through its own watch on the files, and never keeps text the file no longer has.
- **Trust shows as one state, `Checking`, `Denied` or `Granted`,** which is `Checking` while a
  decision is under way, and then nothing starts; only the decision's outcome ends it, so a
  reading or the watch on the grant that lands meanwhile changes nothing shown. While trust is
  read again, the last reading stays, a grant shown dimmed as no longer current; a lookup
  meanwhile relies on the owner's admission, which reads the stored grant itself.
- **One owner holds a language server's whole life.** The engine's `Servers` hold the one set of
  servers running in the checkout, and only their transitions, under their one lock, start a
  server, hand it to a lookup or stop one: a lookup's admission, which launches a server into the
  set, and every operation that finds trust denied, closes the set or retires a server, which
  takes servers out of the set and stops them before it returns. The lock is held for those and
  for the readings of trust and the decisions they act on, never across a handshake or a
  request.
- **The owner is open or closed for good.** Any job that finds what the review was read from
  replaced, the log or the clone, closes it as the job ends, before its outcome lands: a capture, a
  mark, a fetch, the verification or a lookup. The outcome then ends the review in the window
  whatever shows, even a verification superseded meanwhile. One reading of the outcome decides both,
  so the window never goes on with an owner its job closed. The job that ends the review in the
  window closes it before it lets go of the watch, and the job that stops the engine as the app
  quits closes it too. A closed owner stops every server and admits nothing again, whatever
  generation a lookup carries. A view that is not the checkout's code, such as an older revision,
  stops the servers without closing it.
- **One trust generation orders what counts.** The window and the owner share one counter. The
  window moves it on with every decision, every other snapshot that shows, the end of the review
  in the window and the quit; the owner moves it on itself wherever it finds trust denied, by a
  reading, a lookup, the watch on the grant or a revocation, and as it closes, in the same
  locked operation and before it stops any server, so every lookup or reading asked before
  counts for nothing, whatever it was asked for. A reading or a lookup's answer lands only in the
  generation it holds in: for a grant, the one from before it was read, or for a denial, the one
  the owner moved on to, so the window still shows the denial and its message, and an answer
  from before a revocation never lands, even after trust is granted again.
- **A lookup is admitted by the owner alone.** Under the lock, before it finds or launches a
  server, a lookup is refused once the owner closed or its generation no longer lasts, before
  the stored grant is read, which may wait for another writer; then it is refused as denied when
  trust is vetoed here or the stored grant no longer applies, as in another clone, and refused
  if its generation moved on meanwhile. A launched server is in the set before the lock is
  released; the handshake and the request run outside it. Once the server answered, the owner
  reads the stored grant again, whatever generation the lookup was asked in: gone, as when
  another window revoked it meanwhile, it is a denial found there, and the answer is dropped. A
  server whose handshake failed, or whose input or output broke, leaves the set, and the next
  lookup launches another; one that found nothing or failed a request stays.
- **Stopping a server closes its gate, asks it to exit, then kills its process group.** A
  server's process belongs to the owner alone; lookups ask it through a client whose messages
  pass one gate on the server's input. The stop closes the gates of every server it stops
  first, so no lookup's message reaches any of them afterwards, and a lookup waiting on one
  fails at once as stopped; from then on the stop alone writes. A server whose handshake
  ended, its `initialized` notification queued and noted under the gate's one lock, gets a
  `shutdown` request, and once its answer came, which the thread reading its
  output hands to the stop whoever holds the client, an `exit` notification and the end of its
  input; one still in its handshake gets only the end of its input, since `shutdown` before
  `initialize` is answered breaks the protocol. The stop waits for the server to exit, two
  seconds at most for the answer and the exit together, so a server stops what it started
  itself, as rust-analyzer stops the commands it runs in process groups of their own; a broken
  input or output, or the deadline passing, goes straight on. Then it kills the server's process
  group, which holds the server and what it started there and left running, such as Cargo,
  build scripts and proc macros, and reaps the server. Once it returns, the server and every
  process of its group are gone; a process the server started outside its group and did not
  stop itself is out of reach. The server is reaped only after its group is killed, so no other
  group that takes its id is ever signalled. Dropping a server stops nothing; only an owner
  dropped without its stop, as when the app went before its engine's job ran, stops what it
  held, on a thread of its own.
- **A decision on trust is a save,** queued with the marks in their one ordered queue, which
  quitting waits for; once the app waits to quit, it takes no new one. One is under way at most,
  since trust is being checked until it is recorded, and the save queue keeps the snapshot on
  screen meanwhile. Its job records it and reads the trust that applies after it in the owner.
  A revocation takes effect at the key press all the same: a job of its own, apart from the save
  queue, vetoes trust in the owner and stops every server, so no lookup exchanges another
  message with them while marks queued before it are saved; only once it took effect does the
  revocation join the save queue to be recorded, and quitting waits for both, so the status line
  says the revocation took effect only once none runs, and one transition alone revokes. The
  veto keeps trust denied here, whatever the log says, until a grant is recorded here, so a
  revocation that cannot be recorded leaves the window untrusted, and it stops a quit the
  reviewer waits for, as a failed mark does.
- **Every snapshot that shows has its trust read again by the owner.** A capture or `R` shows
  the new diff at once, with the trust last read until the reading lands.
- **The watch on the grant wakes every 30 seconds while the review is open with a checkout.**
  Each wake asks the owner to read the grant only if a server is in the set, and an empty set
  reads nothing; the next wake follows either way, so a server that starts long after the lookup
  was asked is watched all the same. It reads the grant and the clone through the checkout's
  review bound as the window opened, so it covers a `--worktree` review too, and runs whether
  the window follows the disk or not, an overlay holds captures back or git is busy. So a
  revocation in another window, or another clone at the checkout's path, stops this window's
  servers within 30 seconds and the time they take to exit. While the app waits to quit, a wake
  starts no read and only arms the next, which a quit that a failure stops goes on with; a read
  that started before may still finish before the engine's stop takes the owner's lock to close
  it. The wake ends for good once the owner closed or the engine
  stopped, and never keeps the app from quitting.

## Consequences

- No code on the UI thread compiles that blocks on the engine or runs a job in place; the module
  boundary and the opaque job are the checks, the latter with a `compile_fail` doctest.
- Quitting waits for one more job, which stops the servers and the watch.
- A job queued on a capture keeps the review open until it ends, so another open neither
  compacts the archive nor drops the review meanwhile.
- A changed binary file is read once, to learn whether it is a PDF and, if not, to decode it,
  and a PDF's text diff needs no image support, so terminals without graphics show it too.
  Stepping through pages renders each pair only when it shows, and the viewer renders only the
  pairs in view; nothing is prefetched, and nothing is kept beyond the comparison's last result
  and the viewer's few renders of the PDF it shows.
- review-gui runs jobs in the model's pool as review-tui does, rather than on gpui's background
  executor; the pool bounds how many finite jobs run at once to the cores, and highlighting
  bounds its own share of them.
- On a machine with fewer cores than the work, the selected file's text, preview and
  highlights run before queued texts of other files, captures and the review's verification,
  and one worker is always left for them; on one with more, the pool changes nothing, since
  every job finds a worker at once.
- Stepping past PDFs or pages, or scrolling the viewer, faster than they read or render reads
  and renders only what shows, at the cost of reading again a file left and come back to before
  its read ended, and of rendering again a pair scrolled back to once its render went.
- A front end changes the model only through `Driver::update`, whose value is `None` once the
  app closes, and hands it completions only through `Driver::complete`.
- The bottom bar keeps the trust last read for the moment a reading takes after every capture,
  a grant dimmed, so its width never changes; it says `checking trust` only while a decision is
  recorded.
- `Ctrl+T` asks the trust question or answers at once with "Revoking trust…", and says the
  outcome once the job confirms it; `g d` and `Ctrl+T` say trust is being checked while it is.
- Go to definition is unavailable for pull requests that are not checked out, ranges and older
  revisions; their reviews read the code from git objects as before. Nothing is copied: no data
  directory grows by a copy of the sources per snapshot, and the read-only copies older versions
  left go when an open has their review to itself, and as the demo rebuilds
  ([ADR 4](0004-a-working-tree-review-follows-the-disk-and-records-what-is-marked.md)).
- rust-analyzer builds in the checkout's target directory, so its builds share the project's
  build state and its lock with the reviewer's own Cargo runs.
- A lookup reads the working tree's tree twice, each as long as a capture's look at it takes,
  and while captures keep showing, as while an agent edits, an answer for a snapshot no longer
  on screen is dropped; the server keeps its index for the next question.
- The server reads the files it is not asked about through its own watch on them, so an answer
  within moments of an edit of another file may still be about that file as it was; the window
  shows the edit only once its capture lands, which takes longer.
- A revocation, a quit or a replaced clone waits up to two seconds for each server that ignores
  the request to exit, under the owner's lock.
- A failed revocation leaves the grant stored, so the checkout is trusted again when the review
  opens anew; the status line says so.
- Out of reach still: another window's revocation landing within milliseconds of this window's
  launch, which only the stored grant checked under the lock catches; a process a server started
  outside its process group and did not stop when asked to exit; and the terminal's frames and
  clipboard writes on review-tui's main loop.
- A lookup that finds trust denied while the reviewer moved to another buffer stops the servers,
  but its answer does not land, so the window shows the denial once trust is next read or
  another lookup finds it.

## Rejected alternatives

- **Language servers in read-only copies of each reviewed snapshot.** They worked for any review,
  pull requests and older revisions included, but each copied the sources of a snapshot tree into
  the review's data and kept it forever, read-only copies broke plain deletion, rust-analyzer had
  to run with builds off and index from scratch so as not to build in them, and a grant per
  snapshot or per pull request promised a boundary the server, which reads build inputs outside
  the tree, could not keep. Most of the races trust and the servers had to close lived on those
  paths, for reviews the reviewer does not do.
- **Restarting the servers whenever the code changes.** It would never answer about stale text,
  but rust-analyzer indexing a large workspace again after every edit is unusable; opening only
  the file asked about, for the question alone, leaves every other file to the server's reading
  of the disk at no such cost.
- **Keeping the files asked about open, and sending each again when it changed.** The server
  treats an open file's text as the client's and ignores the disk for it, so a file asked about
  earlier and edited since answered with its old text when another file's question led into it.
- **A background owner thread per window, taking data-only commands.** It would cover races
  between windows and reap servers at exit, at several times the size: a command enum, its
  replies and a close handshake, for races that only an asynchronous rewrite introduces.
- **Holding the review's lock across a server's spawn.** It would serialize launches across
  windows, but a lock held across a process spawn in review-core stalls every other writer of
  the review, marks included.
- **A resettable flag that a revocation sets and a launch reads.** Whoever resets it can let a
  stale launch through; a generation that only moves on cannot.
- **A floor of the owner's own beside the window's epoch.** Each side had to reconcile the
  other's counter, and a denial found for a lookup the window had moved past was dropped with
  the server still running; one generation that the operation finding the denial moves on
  leaves nothing to reconcile.
- **A server that stops as it leaves the set, or a second handle that stops it.** Dropping a map
  entry hid a wait for a process, and a stop through a handle the lookup did not hold raced the
  lookup's own writes; a gate both share, which the owner's explicit stop closes first, leaves
  one writer once the stop begins.
- **Retiring servers in a job of its own after a denial.** Retirement decided by a last-use epoch
  that reuse rewrites drew a race in two review rounds running: a process from before a denial
  survived it once a lookup reused it, and a late retirement stopped a server started after a new
  grant. Stopping the servers in the operation that finds the denial leaves nothing to run late.
- **A scheduler of dependent jobs, or an async runtime.** Each job is one closure that runs to
  its end; the few that follow another, such as the verification after the analysis it takes,
  are queued by the outcome of the first, so the pool needs no graph, and review-core stays
  synchronous.
- **Cancelling the history's verification between revisions.** Nothing supersedes it while
  the window shows the review: it runs once per opening, and quitting ends the process, so a
  check between revisions would never stop anything.
- **Prefetching the pages around those shown, or caching renders across files.** Each render
  takes a moment the reviewer barely notices, while memory for every page of a large PDF would
  not be bounded by what shows.
- **Rendering the viewer's pages at the resolution of each zoom.** Text would stay sharp at any
  zoom, but every zoom step and resize would render the view again and each zoom keep renders
  of its own; one fixed resolution lets zooming, resizing and the tint reuse each render, at the
  cost of softer pages at large zooms.
- **A closed `Input` enum that every reviewer action goes through.** Gating the driver, already
  the only way a front end changes the model, covers every present and future input the same,
  without moving every input method behind an enum.

## References

- `crates/review-ui/src/model/engine.rs` (`Engine`, `Parts`, `WatchSlot`, `Servers`, `Waiting`)
- `crates/review-ui/src/model/effects.rs` (`Job`, `Driver`), `crates/review-ui/src/model/pool.rs`
  (`Pool`, `Lane`)
- `crates/review-ui/src/model/trust.rs`
- `crates/review-ui/src/model/buffer.rs` (`go_to_definition`, `look_up`, `find_definition`)
- `crates/review-ui/src/lsp.rs` (`LanguageServer`, `Client`, `stop`)
- `crates/review-core/src/review/trust.rs` (`Review::trusted`, `Review::checkout_review`,
  `Review::tree_on_disk`)
- `crates/review-ui/src/model/quit.rs`
- `crates/review-ui/src/model/marks.rs` (`Save`)
- `crates/review-ui/src/model/compare.rs` (`Running`), `crates/review-ui/src/model/pages.rs`,
  `crates/review-ui/src/model/viewer.rs` (`Kept`), `crates/review-ui/src/images/mod.rs`,
  `crates/review-ui/src/pdf/`
