# 13. The opened review and each capture show with the next frame, and a key acts on what the last frame showed

**Status:** accepted · **Date:** 2026-11-28

## Context

A live review shows each capture of the working tree in place of the snapshot on screen
([ADR 4](0004-a-working-tree-review-follows-the-disk-and-records-what-is-marked.md)). A capture
that lands whenever its job finishes lets a key handled after it, before the next frame, act on
code the reviewer has not seen. Coding agents edit and run git in the checkout all the time, so
whatever prevents that must not refuse Space on code the reviewer has read.

Both apps draw their first frame at once and open the review behind it, since opening can take
seconds: finding the repository, its locks, a confirmed capture and the whole history. The
opened review lands as a job's outcome, just as a capture does, and review-tui handles it in
the same batch as the keys typed while it opened.

Reading the whole history is what makes opening slow: every revision's analysis and the
correspondences between them, decoded from the cache, or computed again after the analysis
format changed. A checkout review of 100 revisions took about 3 s to show, and about a minute
after a format bump, while its file list and the changes of the revision on screen need one
snapshot pair. Carried marks, notes and partial approvals need the whole chain, so until it is
read no unit may show as reviewed.

## Decision

- **The checkout's review shows its last recorded revision at once, its review state pending.**
  The pending view reads nothing derived: the log's last complete revision record, and that
  revision's analysis when the cache holds it in this version's format, or else the files one
  comparison of its trees in the archive finds, renames not looked for, while a job builds the
  revision's ordered diff.
  It shows the actual files and restores the selection saved with the review.
  The ordered changes show as their files are prepared.
  The files pane says "Last recorded revision · checking review state". The first file comes with
  its text, read with the analysis. A file whose text is still being read waits for that text so
  its diff lays out with context. The initial view withholds reviewed totals, automatic approval,
  folds by review state and changes since review. The file
  header keeps the place of the meter it withholds, blank and as wide as the meter that shows
  there once the review is verified, so nothing in the header moves then. A review without a
  recorded revision shows its panes empty, with no card, until it is verified.
- **Only the verified review takes marks.** The pending view is a display of its own, never a
  `Snapshot`, and only a snapshot has a view of the review's history, which the review keys'
  target lookup needs, so keys, clicks and the buffer alike find nothing to mark there and say
  the review state is still being checked; `R` records nothing either. A key on the pending view
  records nothing and is never replayed once the review shows, and a key held down from it acts
  on nothing the verified review shows until it is pressed again.
- **The model waits for two jobs, and then the confirmed capture runs.** One job reads the
  history, as opening did before, reading on from what the pending view read of the log, so
  records appended meanwhile show and a log replaced meanwhile ends the review over the
  pending view.
  After a cache miss it starts once the revision's ordered diff has landed, and takes those
  units without waiting for move and copy detection.
  The first lookup of the branch's
  pull request ([ADR 5](0005-bare-cr-reviews-the-checkout-whatever-is-checked-out.md)) starts as
  the opened checkout reaches the model, for the branch the opener read. Neither job waits for
  the other. A branch reviewed before has the pull request found then, which quitting saved, so
  the model queues the confirmed capture on top of the history as soon as that is replayed,
  compared with the base the branch had: `gh` can take seconds, and a review key pressed
  meanwhile would do nothing. The lookup's news, such as a retarget, then reaches the view as it
  does in an open window, and the header says so when `gh` could not answer. For a branch nothing is known of, the capture waits for the lookup too,
  so the first view that takes marks is on the base it decides and does not jump to it from the
  default branch. A capture that finds the checkout on
  another branch or upstream than the lookup was for is dropped, that branch is looked up, and
  the capture is taken again. While git is busy in the checkout or cr's data is full, the
  capture verifies the last recorded revision, which then takes marks. During a Git operation
  the header says that the last recorded revision shows, and the bottom bar names its branch. With nothing recorded yet, an
  opening that finds Git busy or the checkout changing waits and retries until it can capture
  the checkout. Other failures say why over the pending view, which stays.
  The replay and the capture run behind what the reviewer looks
  at, in the background lane of the app's pool
  ([ADR 14](0014-only-background-work-reaches-the-engine.md)), and the lookup, which waits for
  `gh`, on a thread of its own. A lookup that lands with other news before that capture shows,
  as a retarget, has the capture taken again, and only the newest capture asked for shows; one that
  finds the checkout detached looks up the branch the capture finds.
- **The model presents moves and copies through one slot for the shown diff.**
  The initial checkout view can show an ordered diff while the log is still being verified.
  It withholds approvals and keeps review keys inactive.
  The verified view takes marks as soon as its unit history is ready, including while move and
  copy detection is running.
  Move folds wait for that evidence, and folds based on generated files and approvals still apply.
  The bar says “finding moves and copies…” while the shown diff awaits evidence.
  It uses a shorter complete label when space is tight.
  Completion publishes to the model's slot with the next frame and invalidates layouts prepared
  without its annotation key.
  The request is keyed by the exact prepared diff.
  Verification of the same diff keeps that request and its result.
  Saves and their readback use unit evidence and the log.
  A read failure leaves the code visible, the bar says “move analysis unavailable”, and refresh
  retries detection.
  CLI commands use sealed analyses, which are what the analysis caches store.
- **A slow, missing or failing `gh` delays only the first view of a branch nothing is known of.**
  The pending view stays navigable until the lookup's 10-second timeout. One that `gh` could not
  answer, missing, not logged in, failing, timed out or naming a pull request the branch does
  not pull, and a branch git cannot read to look up, let the capture compare with the default
  branch, which the header says: `PR base unavailable · using origin/main`. A repository without a GitHub remote, or a branch without
  a pull request or commits, needs no word and no lookup. A later lookup says
  `Checking PR base…` in the bar's slot while it runs; one that finds the pull request
  captures again, the view on screen marked `updating…` and still taking marks, and what
  changed is said as that capture shows, from what it and the one before were of.
- **The bottom bar says what the verification does.** While the history is replayed, the
  bar's left side says `Checking review state 37/100`: the revisions the replay finished out of
  all it reads, the log's last revision number until the replay first reports. Each revision's
  analysis counts as it is replayed, so after a change of the analysis format the count is the
  analyses done. It reports only what the replay measured, as plain text whose count is padded
  to the total's width, so its width never changes while it counts, and the revision before it
  makes way when room runs out. Then it says `Checking PR base…` while the lookup is
  outstanding and `Comparing checkout…` while the capture runs, each within the room kept for
  the count. It shows with the frames drawn anyway and with a tick four times a second while
  the replay runs, never a frame per revision.
- **A key resolves against the last presented frame.** One record holds the keyboard context,
  field identities, capture, and the subjects and operands the frame showed. A key that opens,
  folds, copies, searches, or marks uses those operands. Applying it checks that its destination
  still applies. Relative movement uses the presented navigator and advances its pending
  position for every press. Enter after movement in the same batch still opens the hunk or file
  the frame showed.
  Enter in either picker follows the same rule and does nothing until the selected result for the
  current query appears in a presented frame. Opening another overlay closes the picker.
- **The front end publishes the record at its presentation boundary.** The terminal publishes
  after flushing its output and ending the synchronized update. The desktop schedules a platform
  draw before GPUI can present changed targets. The callback forces that draw, and the following
  callback confirms its record. Draws inside input dispatch cannot confirm a record or advance
  layout. On a fullscreen transition where the compositor changes buffer format, GPUI can drop
  a frame without submitting it, and that frame's targets count as shown until the next frame
  replaces it.
- **The opened review and each capture prepare their view for the next platform draw.** The
  opened review, verification, pending analysis, and captures wait for that turn, keeping the
  selected file. Input between preparing and presenting the frame still sees the prior record.
  A key on empty panes or on the pending view has no mark target and is never replayed on the
  verified review. A completed save updates the model when it lands.
- **The opened review shows whatever the reviewer is in the middle of.** The pending view and
  a capture wait while marks are saved or an overlay, drag, or search being typed is
  under way. A review that opens after the app closed never shows, and its engine stops on a
  thread of its own as it is dropped ([ADR 14](0014-only-background-work-reaches-the-engine.md)).
- **The panes are there from the first frame, and fill as the review lands.** The first frame
  lays out the files pane and the diff pane with their headers, empty, where the review will
  show: the files pane's progress lines only their labels, the file header without a file.
  The file tree fills in when the review opens, then the diff; no card stands in for them,
  neither while the review opens nor while the pending view waits for its analysis, since
  opening is quick enough that a card only flashes. What goes on is on the status line,
  "Opening…" and then the pending view's "Checking…", and on the
  bottom bar in text of one width, "opening…" beside a spinner, then the count of the
  revisions replayed and what the confirmed capture waits for. Only the key that quits shows
  before the review does, as review keys do nothing yet; an overlay opened meanwhile, such as
  the settings, shows its own keys.
  The cards that say something stay: a review that could not be opened, a checkout or log
  replaced, nothing to review and a file to pick. review-tui exits with an error once the
  reviewer quits a review that could not be opened; quitting while the review still opens is
  no failure.
  Nothing on the way holds a key or a frame back for the terminal: review-tui asks it nothing
  ([ADR 12](0012-every-key-a-terminal-sends-is-a-press.md)).
- **No timer and no busy git refuses a review key.** A capture on screen takes marks while the
  next one is under way: a mark names the snapshot and units it was made on, and the engine
  records exactly that; a later capture carries it only along the usual correspondences, so code
  that changed since shows as still to review. The busy checks around a capture stay, and the
  overview says what git is doing; a checkout replaced by another clone, or a review's log
  replaced, still stops marks.
- **A key answers the messages the last frame showed, as it acts on what that frame showed.**
  The status line keeps the outcome of the reviewer's last action through captures, until
  their first input after a frame showed it. Until then a refused mark and a failure stay
  whatever else is said, so neither the keys of one batch nor a capture or a save that lands
  before the next frame hides one. A frame records which messages its row showed, as it records
  which code it drew: one that the row had no room for, or that an overlay hid, is still to be
  seen.
  What the row said about how the capture stood, such as that more is left to review above,
  ends with the next key and once another capture shows, since it may no longer hold; the
  header's progress, derived from what shows, tells how the new one stands. A capture says
  nothing of what the window shows itself: edits, another branch, base or pull request, a base
  out of reach, or nothing to review. A refresh the reviewer asked for always answers,
  `Updated` or `Up to date`, since what changed may be out of view.

## Consequences

- Saves, watch events and timers land as soon as they finish.
  The opened review, its verification, new captures and move annotations wait for the next frame.
- The capture is taken once the history is read and the pull request looked up, so the
  verified review shows the working tree as it is then rather than as it was when the replay
  began.
- Both front ends keep room for the verification count in the bottom bar.
  When move detection is also pending, the 30-cell terminal label fits both through compact text.
- On a scratch review of 100 revisions over 200 files and 3,313 units, the first frame that can
  be navigated shows 50 ms after start, warm or after a change of the analysis format, where
  the review used to show after 0.6 s warm and 24 s after a format change; after the format
  change the selected file's changes show at 0.35 s.
  Verification of the unit history and the current capture gates review keys.
  The move pass runs independently of that gate.
- Opening still maintains the review when nothing else has it open, compacting the archive
  when due, and moves a review an earlier version kept into its archive, before the pending
  view shows.
- While the review state is checked, the whole file opens as in the verified review, but the
  overview, the pickers and go to definition read the verified review and say they wait for it.
  A whole file open when the verified review shows opens again from it, or the diff shows
  while it has not read the file; a verified review with nothing to review clears the pending
  view's rows.
- A front end must show what waits where it draws, and the model tests draw a frame in `settle`.
- The panes keep their places from the first frame on, a width set by the reviewer included;
  a files pane fitted to its tree, the default, widens once when the tree lands if its names
  need more than the narrowest fit.
- A mark may queue while another mark is saving. Distinct provisional captures can share the
  next revision number. If an earlier mark records one of those captures first, the engine can
  refuse a mark on the other capture because the recorded tip advanced.

## Rejected alternatives

- **The opening job waiting for the pull request's lookup, or the verification job waiting for
  it in the background.** The first delays the first frame by a `gh` round trip; the second
  holds a worker while it waits, and on a pool of two, where background work takes one worker,
  would wait for a lookup queued behind it.

- **A history of the last recorded revision alone, its units new, as the pending view.** It
  gave pending units real-looking states that counted and folded as review state does, and a
  `Snapshot` whose view reached the writer: its empty log prefix matched every log, and
  recording a mark on a recorded revision checks only that it is the last one. A list of
  actions the pending view refused had to name every action that could reach a write.
- **A persisted summary of the standings, read at opening.** It would have to be invalidated by
  the exact log prefix and both proof formats, and a format bump would invalidate it exactly
  when opening needs it.

- **Refusing review keys on a hunk that changed in the last capture,** for a second and while a
  key pressed before the change keeps repeating, **and every mark while git is busy in the
  checkout.** Both guess at time, not at what showed: with coding agents editing and running
  git in the checkout, they kept refusing Space on code the reviewer had read, and the next
  capture's status line replaced the refusal before it could be read.

## References

- `crates/review-ui/src/model/live.rs` (`offer`, `publish`, `publishes`, `live_refusal`)
- `crates/review-ui/src/model/said.rs` (`Said`, `Kind`), `crates/review-ui/src/model/mod.rs`
  (`Model::answer_frame`)
- `crates/review-ui/src/model/mod.rs` (`Model::offer_opened`, `Model::show_opened`,
  `Model::sidebar_shown`)
- `crates/review-ui/src/model/pending.rs` (`Pending`, `Progress`, `replay`, `confirm`,
  `Model::confirm_opening`, `Model::show_arrived`), `crates/review-ui/src/model/pulls.rs`
  (`Pulls::settled`, `Pulls::unknown`),
  `crates/review-ui/src/model/marks.rs` (`review_target`), `crates/review-ui/src/rows/mod.rs`
  (`Source`)
- `crates/review-core/src/review/mod.rs` (`Review::last_recorded`, `Review::cached_analysis`,
  `Review::analyze_recorded`, `Review::changed_files`, `Review::history_reporting`),
  `crates/review-core/src/view.rs` (`Changes`)
- `crates/review-ui/src/paint/bars.rs` (`bar_hints`, `checking_label`),
  `crates/review-ui/src/paint/header.rs` (`no_file`)
- `crates/review-tui/src/app.rs` (`App::render`), `crates/review-tui/tests/terminal.rs`
- `crates/review-gui/src/app/mod.rs` (`schedule_frame`)
