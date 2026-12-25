# 6. A hunk shows its code once, with the tokens that changed

**Status:** accepted · **Date:** 2026-11-21

## Context

A hunk shows its removed lines above its added lines, and marks the words that changed on lines
it pairs in order. A change that wraps code in a call, renames an identifier or re-indents a
block therefore shows every line it touched twice, though few tokens changed. This hunk from
agentmux takes twelve rows:

```diff
-    ThreadItem::Reasoning(Box::new(ReasoningThreadItem {
-        content: Some(Vec::new()),
-        id: id.to_owned(),
-        summary: Some(summary.iter().map(|&line| line.to_owned()).collect()),
-    }))
+    item(ThreadItemVariant::Reasoning(Box::new(
+        ReasoningThreadItem {
+            content: Some(Vec::new()),
+            id: id.to_owned(),
+            summary: Some(summary.iter().map(|&line| line.to_owned()).collect()),
+        },
+    )))
```

Aligned token by token, ignoring whitespace, it inserts `item(`, a `,` and a `)` and replaces
`ThreadItem` with `ThreadItemVariant`; everything else is the same code laid out anew. The engine
already computes that alignment for every chunk (`changed_token_ranges`, over the tree-sitter
leaves of the formatting proof's languages and generic tokens otherwise), and the formatting
proof already decides, gap by gap, when two layouts of the same tokens are equivalent. The view
keeps only highlighted ranges, which are off by default (`[diff] token_emphasis`), and shows
lines.

Aligning lines byte for byte made it worse. A re-indented line never matched its old version,
so the alignment anchored on whatever unchanged line it found instead. When a JSON changelog
moved its `unreleased` entries one level deeper into a new release, the one line both versions
shared, `"releases": [`, split the change into every entry removed above it and every entry
added below it, which move detection then paired as moves with edits that showed each line
twice. Code that may have stayed in its region of the file is never part of a move, but the
byte-exact chunks decided what had stayed.

A tree diff, such as difftastic's or GumTree's (see prior-work.md, "Diff engines"), would add
little to the display over a token alignment, chiefly which of two equal brackets is the new one,
and neither is usable as a library. What it could add later is a name for an edit, such as
"wrapped in `item(…)`".

## Decision

The unified layout shows a hunk as one copy of its code, aligned token by token, with what
changed marked in place. The engine computes the alignment, review-ui decides how to draw it,
and the front ends paint it.

- **Lines align by their code.** A file's chunks are cut from an alignment of its lines by their
  code, without the whitespace around it, and by the kind of their line ending
  (`text::align_lines`). Code that is only re-indented keeps its place, and each run of it is a
  chunk of its own, which the formatting proof judges like any other, so a proven re-indent is
  reformatting and folds. A run of only blank lines and brackets joins the chunks beside it,
  since such lines mark no place. Chunks slide only across lines equal byte for byte, and where
  chunks touch, the byte-exact diff of their lines wins when it changes no more lines, a
  re-indented line counting once and a line removed and another added twice, so an exact match
  is never given up for one that only trims alike. A review keeps the alignment it started with,
  recorded first in its log (`Event::Aligned`): its marks, notes and partial approvals name chunks
  by their exact lines, which another alignment would cut differently, so a review an earlier
  version stored keeps aligning lines as that version did, and a binary that predates the
  alignment a log records fails to read the log rather than marking chunks the review does not
  cut. Interdiffs, the runs a partial approval takes, the line
  maps of correspondence and a move's inner diff, which `cr show` prints, stay byte-exact.

- **A diff takes time that grows with the file, not with its edits.** The histogram algorithm
  cuts code well, but counts everything left on both sides anew for every stretch it matches, so
  a data file or a bundle with 40,000 edits took minutes.
  Lines and tokens are first split at those each side has once, in the order both have them,
  and each gap between those again (`text::split_at_unique`); the histogram algorithm runs only
  within the gaps.
  The Myers algorithm over the whole file is as fast, but pairs lone braces and blank lines of
  unrelated code.
  Of 3,411 files changed in this repository's history, 3,301 are cut exactly as before, and the
  others into as many changed lines.
  Reviews that recorded the alignment before this one keep it.

- **The alignment is the engine's.** review-core keeps, for every chunk, its whitespace-blind
  token diff as an edit script (`Chunk::edits`): steps that are the same text, layout, changed
  tokens, a whitespace change or a comment's rewrap, each with its byte spans on both sides, so
  every byte of both sides is accounted for in order. A whitespace change is a step of its own, never folded into
  the tokens beside it, so a Python dedent beside a rename is never read as the rename alone.
  The highlighted ranges kept before derive from it. Replacing one word by another stays a
  replacement in the script; review-ui marks only what differs, a word's added or lost part
  (`ThreadItem` to `ThreadItemVariant` reads as `Variant` added) or, in one line's code such as a
  comment or a string, the words that differ, whitespace included, and the whole change where the
  two share no word of letters or digits. The marks cover every byte a change replaced.
- **Layout is decided by the formatting proof, gap by gap.** A changed gap between two kept
  tokens (a line break, indentation, spacing) is layout, drawn as the new code has it and not
  marked, only when the proof's own rule for that gap says the two are equivalent: its wrap
  sites, its touching-token check (so `tokens!(+` and `-)` on two lines against `tokens!(+-)` is
  an edit), comments, literals, Python's indentation and Go's semicolon insertion, judged with
  both whole files, and only where no line ending changes kind. A run of whole lines inserted or
  deleted is one change, from its first line's indentation through its last line's break, when
  the line breaks before it that the other side's gap has too and the indentation after it make
  up that gap; blank lines before it that only its side has are part of the change. A line
  break only the new side has, beside or inside changed tokens, shows as it is, so it is layout
  where the proof shows breaking the line there means nothing; one only the old side has shows as
  nothing, the tokens around it touching, so it is layout only where the proof shows they may
  touch too. Every other whitespace change is an edit and shows, as do a changed line ending and
  a missing final newline. In a language the proof does not support, or where either file has a
  parse error, no gap is layout and every token compares by its text. Tokens pair by what the
  proof compares of them, so two it compares alike whose text differs are layout too: a plain
  string whose quotes changed (PLAN.md, "Commas and other punctuation"). Such a string joins its
  old line and its new line as kept code does, so a line that holds nothing else shows once.
- **Prose compares word by word.** A comment is one token, and a Markdown paragraph's gaps
  have no keys, so a paragraph rewrapped with one word changed would show both wrappings in
  full. Where a chunk holds words of one paragraph of prose on each side and of no other,
  cutting none, and the two have the same separator, the ending of every line, the last one's
  included, and the margin before every line's words, its script compares them word by word
  (`analysis/prose.rs`); its proofs, whether it changes only whitespace, the moves and the
  correspondence read the file's tokens as before. Parsing a file finds its paragraphs
  (`ParsedFile::paragraphs`), never the chunk's lines: a Markdown paragraph outside any list or
  quote, or a paragraph of a group of line comments that the rewrap proof reads as prose, the
  group's text read as Markdown. Their words are the prose's words and punctuation, each inline
  construct, such as a link or a code span, one word. A paragraph with a hard line break is
  none, nor are block comments, Go's comments, whose directives tools read line by line, and
  comments in a Rust macro's tokens, which the macro reads line by line. Between two words
  both versions keep, or before words they replace, a space and a soft line break put for each
  other are layout in Markdown, whose soft-break rule makes them equivalent, and a rewrap in a
  comment (`EditKind::Rewrap`), which is no proven formatting: a comment only rewrapped stays
  `Proof::Rewrap`, and one with a word changed stays unproven. Any other gap between a
  comment's words is its text, and a line break only one version has, among words it inserted
  or deleted, is never a rewrap. Anything else, such as a code block or a list among the
  comments, a marker, margin or line ending that changes, or a paragraph break that comes or
  goes, leaves the chunk's tokens as they are, so it shows as before.
- **What shows once, and what shows twice.** Lines go together where kept code joins an old line
  to a new one, where a blank line is kept whole, equal byte for byte at the same place among
  the line breaks of a step that changes no code, or where one change or whitespace change
  touches them, in groups no edit crosses. A
  group shows once, each new line in its new layout, numbered in the head file, with a `~`, or a
  quiet `≈` where its unit is proven formatting-only or its group changed only its layout (a
  rewrap, like layout, ties no lines, but it is no layout), and the
  line color of its review state ([ADR 7](0007-a-hunk-shows-its-review-state-in-its-bar.md)),
  when nothing that changed in it would hide: no change in it removes a line ending it does not put
  back between the same blank and non-blank lines, as inside a multi-line string, or inserts one
  after code on its line, which then ends where the old line went on, since no mark on a line
  can show one; it has no whitespace change but a re-indent; and each
  deletion was made by one change on one old line that kept some of its code, has a place on one
  of the group's new lines, is at most 32 characters, and takes no more of its line than the code
  the line keeps; each new line holds deleted text at one place at most, apart from lost
  indentation, where what it deleted and what it inserted from there take 32 characters at most
  together; and every mark starts and ends between whole characters, so a deleted accent never
  joins the letter before it. A line reworded in several places, such as a sentence in a JSON
  string, would interleave its two versions word by word, deleted and marked words running
  together so that neither reads; it shows old above new instead, even where that costs a short
  correction made at two places, such as `40` to `55` twice in one assertion, its compact form.
  Insertions elsewhere on the line are part of the new line as written and do not count. Inserted tokens are marked in green, and a deletion shows
  where it stood, in red on a stronger red, in gray once its hunk is approved (ADR 7), and
  struck out only for a reviewer who turns `[view] strikethrough` on, since a line through
  text makes it harder to read and the mark already says it is gone. It is
  never copied, found, or painted over by a find match or a selection. Any other group shows its
  old lines above its new ones. A line no kept code joins shows as a removed or an added line of
  its own, as does a line of a group shown once that keeps no code and deletes nothing, unless it
  is a blank line kept whole, which shows once. The
  lines between two groups shown once, such groups and lines of their own, form one block, old
  above new, so a rewrite whose few kept words tie its lines into small groups reads as its old
  code and then its new code; a blank line kept whole inside such a block stays in it rather than
  splitting it. The hunk above shows once, in seven rows: the call opened and
  closed, two chunks shown once, around the re-indented fields, reformatting of their own.
  A re-indent, a whitespace change between the same line breaks where one side's indentation
  starts with the other's, shows on its line: the indentation it gained marked as inserted, and
  the indentation it lost shown deleted before the code, however long, since it is no code. So a
  Python or YAML block re-indented where it stands reads once, with what its indentation
  changed marked. Indentation in tabs against spaces, a line broken or joined, and a changed
  line ending still show both versions.
- **The marks are the edit.** In the one-copy view the inserted and deleted marks are drawn
  whatever `[diff] token_emphasis` says; the option keeps governing word marks on old and new
  lines, and is on by default.
- **Marks say only what the line color cannot.** A removed or an added line marks the words it
  changed only when some of its code, not whitespace alone, stays outside them, counted before
  the line wraps. A line new or gone whole marks nothing: its sign and color already say that
  all of it changed, so a block of new lines replacing one reads as plain new code, while an
  edited line, such as `Ok(Expectation {` becoming `Self {`, marks what changed. review-core
  counts the code a line keeps (`kept_code`) for every row that shows a chunk's lines. In the
  unified and side-by-side rows the words are first narrowed to what differs, so a reworded
  comment, one token, keeps its other words, and a line shown in two versions that pairs with a
  line of the other version (below) marks only the words that differ from it and keeps the code
  those leave; the rows of a chunk beside a move count the chunk's own token spans, so there
  such a comment marks nothing. Which groups show once is decided first, from every word each
  line changed, so a line deleted whole never reads as one that keeps code.
- **Lines shown in two versions pair by how alike they are.** The old and new lines of each
  group, and of each stretch between groups, pair once for every surface (`rows/pairs.rs`). The
  lines the script keeps whole, equal byte for byte, are anchors and always pair. Between two
  anchors one monotone alignment chooses the pairs whose similarities add up to the most,
  against leaving lines unpaired, which costs nothing. Lines are compared by their words,
  trimmed of whitespace, as a weighted Dice coefficient in which words of letters and digits
  weigh four times what punctuation weighs. A pair the script links, kept code joining its two
  lines, may pair however little the two share, so `Ok(Expectation {` still pairs with `Self {`
  by their brace; lines it does not link pair only when at least half alike. Alignments that
  score alike are told apart by how many pairs sit beside an anchor or another pair, then by
  how close the pairs keep to the diagonals of the anchors around them, then by a fixed order.
  The table cells and the word comparisons of one script are capped; a stretch past what is left
  keeps its anchors and leaves its other lines unpaired, rather than pairing them in order,
  which would set every line after an insertion against the wrong one. So a line inserted into
  a group of edited lines faces nothing, and each edited line its old version. Marks narrow to
  the words that differ from a line's partner from one word alignment per pair, which a pair
  equal byte for byte skips and whose cells one script caps too, past which a pair keeps its
  script's marks; every other step walks each group's lines once, so a long move with a few
  edits costs about its length. A similarity threshold for every pair was rejected: it would
  drop the brace-only matches that tie an edited line to its old version.
- **A mark is a step beyond its line.** It is the deleted or added file color at one step of
  lightness beyond the line's background, as the diff style and a soft unselected hunk leave
  it ([ADR 16](0016-meanings-keep-their-color-and-tints-derive-from-them.md)), so it reads as
  the line's own red or green, stronger. The code on it keeps its colors where they read
  there as well as on the editor's background, counted up to 3:1; the front end makes one
  that would not, such as a dim comment, lighter or darker, its hue kept, until it does. Deleted text stands on a removed line's mark.
- **Nothing changed is hidden.** Two checks hold: the edit script accounts for every byte of both
  sides in order, and, for every chunk of every demo revision, reading its rows back gives both
  sides byte for byte but the proven layout and a comment's rewraps (leaving out what a line
  shown once inserted gives the old side, and leaving out what it deleted the new), while every
  whitespace change but a re-indent shows both versions.
- **A move pairs a line of its own.** A witness is a line of code whose trimmed text occurs
  exactly once in each tree's eligible blobs, those up to 8 MiB with no NUL byte in their first
  8,000 bytes. Every move, plain or with edits, pairs at least one. Within those blobs a block
  that pairs a witness exists once in the base and once in the head, since a second occurrence
  of the block would repeat the witness. There is no copy, surviving origin, second destination
  or second source within that domain, and that follows from the block and
  the two trees alone, never from which other candidates were found, pruned or searched. A block
  is ambiguous when it has no line of its own; a stretch of it that also occurs elsewhere, such
  as a common `Ok(())`, is no rival, and rides with the block's witnesses by contiguity, as
  brackets and blank lines do. So a block moved to two places, or from two, a block a file the
  change leaves alone also holds in any indentation, and a block made only of lines that each
  occur elsewhere, though unique as a whole, are no moves: they show removed and added, with
  copy notes. A block with a line of its own folds even beside a near rival, such as a partial
  fan-out or an exact copy beside an edited one, and the rival shows in full. A rejected design proved instead that no
  rival pairing came within one pair of the best selection, by searching a candidate set pruned
  by design, with capped anchors, one chain per core, indivisible runs and trims: every round
  that widened the search found more rivals, as real lines are not unique. Requiring every line
  to be unique is sound but folds 22% of five-line blocks and 2% of twenty-line ones in this
  repository, where at least one unique line folds 90% and 96%.
- **Candidates and the selection.** Detection starts from the chunks the review's alignment cut
  and sets aside every line that may have stayed: in one region of a file, a line of code whose
  trimmed text that region both removes and adds, and every line of a chunk proven only
  reformatted. A candidate is a whole block, one span of removed lines and one of added lines
  with ordered runs of trimmed-equal lines inside them. One maximal run is seeded through each
  witness, and then every run through a line of code within sixteen lines of a run found, on
  both sides, whatever its lines hold, so finding them is linear. A block bridges the runs of
  one pair of chunks across gaps of at most sixteen lines on either side, enough for a changelog
  entry inserted into a moved list, and never across a line that may have stayed; where two
  runs overlap at their edges, the later run gives up its first lines. From each run, bridging
  follows only the bridges that reach on from it, and a dynamic program, whose state is the run,
  the lines given up entering it, the paired-line count capped at what the density test
  needs, and whether the chain pairs a witness, finds for each core the qualifying chain that
  pairs a witness and the most lines of code. The last bridge fixes the core, which excludes
  brackets and blank lines at the ends. Only a finished block must have three removed lines,
  twenty tokens and four in five lines equal. The selection is the set of whole blocks with
  disjoint cores that pairs the most lines of code, fewer blocks, then more paired lines, then
  the first found winning a tie; how far code moved counts for nothing. Blocks compete only
  within a conflict component, searched exactly, every block included and excluded in turn:
  sixteen blocks a component at most, and a million states for the revision. A component past
  either bound keeps its code removed and added, and a revision whose runs or bridges outgrow
  their bounds shows no move at all; exhaustion only ever shows more code, as no fold rests on
  the search being complete. The brackets and blank lines at a block's two ends compete for
  nothing; once chosen, each block takes back those of its ends no other chosen block took. A
  selected block that is one run equal byte for byte, or proven only reformatted, with no line
  that may have stayed, is a plain move and folds; any other is a move with edits, an
  annotation that marks nothing reviewed: acknowledging refuses it, and its target shows the
  diff of its two whole spans, so which internal chain stood for it never changes what shows.
  An assignment of removed runs to added ones, such as Kuhn-Munkres, was rejected, as it cannot
  let two overlapping blocks' outer neighbours coexist while excluding the one between them; so
  was choosing the longest run first, which commits to part of the evidence before weighing the
  whole.
- **The base tree is the evidence, read whole.** When there are witnesses or copy origins to
  look for, analysis reads the pinned base tree in one pass: every blob no larger than the 8 MiB cap on
  diffed blobs, by the size `git ls-tree -l` lists before any content is read, so a larger one
  is never streamed, and of those every one without a NUL byte in its first 8000 bytes, whatever
  its path. The lines that may be witnesses, those removed once and added once in the revision,
  are counted there by trimmed text, decoded line by line, with saturating counters. A base
  count of one means no unchanged file holds the line. Only those possible witnesses need
  counting in the head blob of every changed entry under the same rule. The domain depends
  on the trees alone, never on the order of reading or
  on the reviewed tree's attributes, which `git grep` would apply, as a `-diff` attribute hides
  its matches. When git cannot read the tree, the revision shows no moves and no copies.
- **A copy is a note.** A run of added lines that no move brings in and that may not have
  stayed, of three lines, twenty tokens and a line of code at least, whose exact lines, line
  endings included, the eligible base blobs hold once, notes where above its lines when the
  origin has a UTF-8 path. It reads "↙ copied from src/a.rs:3–9" in both front ends through
  review-ui's rows and in `cr show`. Every eligible path counts toward uniqueness. The origin is a
  place in the base, which needs no review unit. A copy carries no review state and has no ID;
  its lines stay added code to review. A block moved to two places is no move, and each place
  notes the origin, which the base holds once.
- **A move's ID is bound to its evidence.** It is `m<revision>.<twelve hexadecimal digits>`,
  such as `m3.4f9a2c1b7e0d`, the digits a SHA-256 of the snapshot pair, the full evidence of the
  units at the move's two ends in that order, the lines it takes of each and its kind. An ID
  names the one move of its revision with that evidence, or none, so an ID printed before an
  analysis is computed again marks another block only if that block's digest shares the ID's
  48-bit prefix. The ordinal IDs earlier versions printed,
  such as `m3-0002`, are refused with a word to run `cr show` again, and mark nothing.
- **One view for every comparison of two versions.** A chunk that a move touches still shows
  line for line, and a formatting-only one shows its new lines once, quietly, both versions side
  by side. A move with edits shows its edits as a hunk shows its own, from an edit script the
  engine builds for it (`Move::edits`) once moves are found and plain moves proven, over the
  exact source and target lines, line endings included. Its tokens and gap keys come from the
  base file the lines leave and the head file they enter, each parsed in the language its own
  path names, never the language the file has at the head, so a file renamed from `.txt` to
  `.json` is not read as JSON before the rename; where the two ends are not in one language the
  proof supports, where either file has a parse error, or where the revision's parse budget has
  run out before both its files were parsed, no gap is layout; the first file past the budget
  ends the parsing, and no file is read after it, while a later move whose two files were both
  parsed before still has its gaps proven. The gaps are judged one by one, so a move that
  renames something can still have its other gaps proven layout. The gap before the first
  token starts before the lines on each side, after different code, so its two keys are not
  compared whole: it is layout where the lines start with as many line breaks and both keys say
  the same of the indentation, that it means nothing, as in Rust or inside Python's brackets, or
  that it is the same bytes. Lines moved out of Python's brackets into statements at column zero
  show their first dedent like the others, and a move from or to a file's first token, whose gap
  the proof keeps byte for byte, shows its first line's indentation changed. A moved Rust block
  re-indented with a few words changed shows each line once with only those words marked; a
  Python function moved into a class keeps its new indentation marked, since Python reads it. The
  script is a display hint only: it never makes a move plain or acknowledgeable, and the units,
  moves and their IDs stay what move detection made them.
  The move's note still says how far a move re-indented its code, every line alike, from a
  comparison of its two runs of lines line by line. What changed since a review
  ([ADR 9](0009-a-hunk-changed-since-it-was-reviewed-shows-what-changed-on-top-of-it.md)) takes
  the same script between the reviewed and the current version; it compares snippets, so its
  whitespace is never layout. `SideDiff` keeps its lines for `cr show`. A data file's changed
  values in its data view are chunks of the same script, in no file
  ([ADR 17](0017-a-data-files-changes-show-by-path.md)).
- **Side by side keeps both versions,** each column its own side's text and line ending,
  numbered in its own file, marked from the same alignment, each group and each stretch between
  groups on its own. A line stands beside the line it pairs with, and a line that pairs with none
  faces padding. A move's edits show the source's lines on the left and the target's on the
  right, the lines the move kept in its color in both columns. It is the layout for reading the
  old code whole, so the one-copy view has no setting of its own.
- **A stored review's state does not change.** It keeps its alignment, and with it its units,
  marks, notes, partial approvals and correspondences; only how a hunk's lines are drawn
  changes.

## Consequences

- Wrapping, renaming and re-indenting read as what they are, in about half the rows. An in-place
  re-indent in Rust, such as the demo's `occupancy_line`, is reformatting of its own between the
  module's brace removed above it and added below it, and a JSON block nested one level deeper
  is a few runs of reformatting between the edits made inside it, which the reviewer approves
  one by one.
- A review an earlier version stored keeps its chunks until it is dropped; only a new review
  takes a new alignment, so a file with very many edits stays slow in an old one. A wrap is
  three units where it was one.
- Deleted code is read in its mark inside a line where it is short, and as removed lines
  otherwise. Where "short" ends is tuned with screenshots of the demo and real pull requests.
- The analysis format changes (13, 16 for the alignment, 17 for the moves' scripts, 18 for
  moves chosen together, their evidence and the copies, 19 for witnesses, 20 for witnessed
  chain selection and copy origins counted at every path, 24 for prose compared word by word,
  26 for quotes compared as the proof compares them, and 28 for diffs split at what is unique),
  and cached analyses and the
  correspondences between them are recomputed, each with the alignment its review recorded. The edit script is larger than the highlighted ranges it
  replaces.
- A paragraph rewrapped with a few words changed reads once, those words marked, and a comment
  only rewrapped reads once with nothing marked, signed as changed lines. Parsing a file reads
  each group of line comments that reads as prose as a Markdown document too, and the parse
  cache keeps the paragraphs. A paragraph two chunks share, cut by a line both versions keep,
  compares within each, and two words replaced across a line break, which no line shows once,
  show both versions.
- A moved block with an entry inserted into it is one move with edits, the entry shown once as
  new. The edit script aligns tokens without regard to lines, so the inserted entry's first
  brackets can stand with the entry after it, as any hunk's can.
- Code that went to two places, or came from two, or that a file the change leaves alone also
  holds, shows removed and added in full. A block made only of lines that each occur elsewhere,
  about 4% of twenty-line blocks here, no longer moves. A repetitive change whose blocks compete
  past the bounds shows no moves rather than some.
- Move IDs printed before IDs carried their evidence stop working, and `cr mark` says to run
  `cr show` again.
- Analysing a revision reads every text blob of the base tree when a chunk has a side as long
  as a move, a full pass on each such capture; `crates/review-core/tests/acceptance/perf.rs`
  holds the bounds to account on a diff of a thousand repeated blocks moved across files, on
  4,100 records moved in reverse order, on a move whose 20 records each arrive twice, on 8,000
  edited records, and on records after a million blank lines.
- A switch between unified and side by side, or back to a file left in the other layout, finds
  the reader's line by its key, since the two build different rows. Side by side, each line is
  found at the row that shows it, and a unit lands at the first row of its run, where a line
  inserted above the first pair may stand.
- A move's edits need no line or word alignment of their own in review-ui; the one-copy rows
  and the pairing share one word split (`rows/words.rs`).
- Side by side, a rewrite whose lines share little takes a row for each old line and each new
  line, rather than setting unrelated lines beside each other.
- The token diff breaks ties without regard to lines: deleting a statement next to an edited
  one that ends alike, such as two lines ending in `);`, can align the edit across both, and
  that group then shows its old lines above its new ones.
- Naming edits from a tree diff stays open.

## References

- `crates/review-core/src/text.rs` (`align_lines`, the alignment chunks are cut from)
- `crates/review-core/src/review/mod.rs` (`aligned`, the alignment a review keeps for its life)
- `crates/review-core/src/analysis/edits.rs` (the edit script)
- `crates/review-core/src/analysis/prose.rs` (a chunk's paragraphs compared word by word)
- `crates/review-core/src/syntax/mod.rs` and `crates/review-core/src/markdown.rs`
  (`ParsedFile::paragraphs` and `markdown::paragraphs`, the paragraphs of prose of a file)
- `crates/review-core/src/analysis/mod.rs` (`kept_code`, what decides whether a line marks)
- `crates/review-core/src/analysis/build.rs` (`chunks`, each chunk's tokens and proof)
- `crates/review-core/src/syntax/mod.rs` (leaf tokens, gap keys, wrap sites, the touching check)
- `crates/review-core/src/analysis/build.rs` (`move_edits`, a move's script)
- `crates/review-ui/src/rows/once.rs` (groups, what shows once, the marks)
- `crates/review-ui/src/rows/pairs.rs` (lines paired by how alike they are)
- `crates/review-ui/src/paint/code.rs` (`marks_layer`)
- `crates/review-core/src/analysis/moves/` (what counts as a move: witnesses, the blocks and the
  selection)
- `crates/review-core/src/analysis/copies.rs` (the base-tree evidence: witness counts and copies)
- `crates/review-core/src/ids.rs` (`MoveId`, bound to a move's evidence)
- `crates/review-ui/src/rows/moves.rs` (the re-indent a move's note names)
- `crates/review-cli/src/render.rs` (`SideDiff` in `cr show --json`)
- PLAN.md, "Format-independent classification" and "Move detection"
