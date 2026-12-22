# 17. A data file's changes show by path, and approve what they show whole

**Status:** accepted · **Date:** 2026-12-04

## Context

A data file's diff is a diff of its lines, which says little about its data. Moving a JSON
document's entries one level deeper re-indents every line of them, and a reworded string inside
reads as one line among many; a reordered object reads as lines removed and added. A reviewer
of a changelog, a configuration, a manifest or a fixture wants to know which values changed,
and where in the data they are.

review-core compares two versions of a JSON, a TOML or a YAML document by path
(`structure::diff_json`, `structure::diff_toml`, `structure::diff_yaml`): values whose tokens are
equal are unchanged however they are laid out, each change is an addition, a removal, a
replacement, a key reorder or, in JSON, a move at a JSON Pointer path with each side's bytes, and a
document it cannot read exactly is a fallback with a reason. Review state lives on the units of the
text diff, which rarely match the data's changes: one unit may hold several of them, and one
changed value may span several units.

JSON gives each value one stretch of its source. TOML does not: it resolves a value's path from
its key and the table its declaration is under, so one table may be declared in several
stretches of a file, as a manifest's `[workspace]` and, after `[patch.crates-io]`,
`[workspace.dependencies]` are, or as dotted keys `a.x = 1` and, after `b = 2`, `a.y = 3` are.
And TOML can spell the same data otherwise: a dotted key for a header, an inline table for a
table, a trailing comma, a comment.

YAML gives each value one stretch, as JSON does, but differs otherwise. A file is a stream of
documents, a Kubernetes manifest often several, which nothing in a document names, and a document
may itself be a sequence. Its layout is its structure: indentation, `-` and `:` say what holds
what. Its parser reports no comments. And a document can make its data depend on more than the
text at a path: an anchor shares a value with its aliases, a merge key `<<` copies another
mapping's members, a tag or a directive changes how a value is read, a plain key such as `012`
or `true` is no string to a loader, and a template, such as a Helm chart's, is YAML only once
rendered, though a GitHub workflow's `${{ }}` is plain YAML text.

## Decision

- **`d` shows a JSON, TOML or YAML file's changes by path in place of its text, and `d` again
  its text.** It works on one file's diff, in the files or the diff, for a file named as JSON,
  TOML or YAML (`.yaml`, `.yml`) whose versions are both regular files and that the
  highlighter's detection does not name a template, such as a Helm chart's
  `templates/deployment.yaml` or a chezmoi shared template; on anything else the status line
  says why and nothing changes. It stays on for that file, by display path, for the session.
- **A `Cargo.lock`'s data view lists its packages, not its paths, in place of its text in
  either view, and shows until the reviewer turns it off.** A lockfile's text is noise, a rule
  per hunk, while what a reviewer checks there is which packages moved to which versions and
  which came or went. Its versions are read as TOML, as below, and the records of its `package`
  array of tables pair by what Cargo names a package by, never by their indices, which are
  positions: one package added near the top moves every record after it
  (`structure::diff_cargo_lock`). Records with the same name, source and version pair first,
  and one whose other members differ is a change naming them, `serde 1.0.217 · checksum
  changed`, so a package republished at its version never reads as nothing. For one name and
  source, the records left pair as a version move, `serde 1.0.216 → 1.0.217`, only when exactly
  one is left on each side: `{1, 2}` becoming `{2, 3}` is `1 → 3`, and `{1, 2}` becoming
  `{3, 4}` two removals and two additions, since nothing says which became which. A package
  without a source, a workspace member or a path dependency, never moves: Cargo records no path,
  so two records of one name may be different packages. Every other record is an addition,
  `+ foo 0.3.1`, or a removal, `− bar 2.0.0`: a renamed package, or a Git package whose pinned
  commit changed, which is part of its source. A name that comes from more than one source
  across both versions shows each row's source. A lockfile added or deleted lists every package
  as added or removed, its missing version read as empty. Only the formats whose package data
  the records hold are read: those Cargo marks with `version = 3` or `4`, and the unmarked one
  before them, but not its first, which keeps a package in `[root]` and checksums in
  `[metadata]`, so a change there would list no package.
- **The text accounts for what changed outside the packages.** The rows are quiet, one per
  package in the order of their names, then one counting the text units that change the
  lockfile outside these packages: each that changes a line outside the listed packages'
  records, or has no lines, such as a mode change (`Changes::units_changing_outside`). A
  record is its declarations, apart where another table splits it, each with the blank lines
  next to it, which Cargo writes between records; a comment between records is the lockfile's
  own. So a comment deleted from the header counts, and one edited inside a listed record
  belongs to it. A change of layout alone, which holds no data, lists no package. A lockfile
  whose packages are the same shows its text under a line saying so, the read classed as a
  fallback once it completes, and one in a format not read, without a name and a version as
  strings for every package, or listing a package twice shows it under why.
- **Enter on a package shows its text there; the packages mark nothing.** Each row is a stop for
  `j` and `k`, and Find searches them, a match selecting its row as a click does. Enter shows
  the text at the first hunk that changes what changed of the package, its members that differ
  or the record only one version has, in the new version and then in the old one, and shows the
  first line of it that hunk changes, with as much of the hunk as fits, as a search match
  shows, so a package deep in a tall hunk, as the last of many added together, is on screen
  when the text is; on the count, at the first hunk it counts. Showing the text turns the
  packages off for that file, as `d`
  does, in either view; `d` shows them again, and switching the view keeps the selected
  package. A package's checksum, source and dependencies stay folded, and one unit may hold
  several packages' changes, so the packages show no unit whole and mark nothing: a review key
  on them shows the text instead, at the selected package's hunk in the diff and where the text
  was left from the files, where the keys mark as on any text.
- **Enter shows the code of the hunk it shows the text at, from any data view,** unfolding it
  where the reviewer folded it or it folds as approved, and expanding a noise file's rule, so
  the hunk it lands on shows what it changes.
- **A TOML document is read by a conforming parser into a tree whose values know their
  fragments.** toml_edit settles whether a version is valid TOML 1.1, a key or table defined
  twice, a dotted key extending a table a header defined or a bad escape among what it refuses,
  and resolves which table each declaration belongs to; a pass over toml_parser's events finds
  where each dotted key starts and where the comments are, which its tables do not keep. Each
  value carries the stretches of source that declare it, its fragments: a JSON value its one
  span, its key through its value when it is a member; a TOML scalar, array or inline table its
  declaration, its key, dotted parts included, through its value; a TOML table its header, if it
  has one, and its members' fragments, wherever they are, those apart only by whitespace and
  comments joined; an array of tables its elements, each a table under its own header. Path
  comparison and ordered-array alignment are shared, and a table's members are in the order of
  their first declarations. A TOML scalar compares by its whole spelling, so `'x'` and `"x"`,
  `1_000` and `1000`, or a date in another form differ, and a key-value pair whose key is
  spelled otherwise is replaced, as a JSON member is; a table compares by its members, so the
  same data under a header, under dotted keys or in an inline table is the same, and only the
  text shows how it is spelled. Equal text under different tables is different data: paths
  decide.
- **A YAML file is read as an ordered list of its documents, and only the YAML whose data is its
  text.** saphyr-parser's pull parser settles whether a version is valid YAML 1.2 and reports each
  node with its span, one event at a time, so the depth and value bounds stop a version before the
  parser reads on; its spans count characters, turned into byte offsets once per version. A
  one-document file is a list of one, so paths start at a document's index, such as
  `/0/spec/replicas`, and a sequence in the first document starts at `/0/0`. Documents pair as a
  PDF's pages do: those with equal data anchor each other in order, through the bounded alignment
  arrays use, and between two anchors, or before the first or after the last, the documents left
  pair by position where both versions have as many, each pair compared by path, so a value changed
  in one document of a manifest shows at its path, such as `/1/spec/replicas`. Where the versions
  leave different numbers of documents there, as around a document added or removed, or the ends of
  a reorder the alignment does not keep, those documents are removed or added whole. A pair by
  position compares its documents by path, as any two values at one path are compared, even when
  they describe unrelated things; which of its hunks approve still depends on coverage. Documents
  pair by no identity, such as a Kubernetes `kind` and `metadata.name`, and by no move. An
  explicitly empty document still takes a slot. A document reads block and flow mappings and
  sequences, keys that are strings under the YAML 1.2 Core schema, so `on` and `yes` are keys while
  `012`, `0o12`, `.inf`, `~`, `true` and numbers are not, matched by their decoded text, and
  scalars, which compare by their whole spelling and by what they decode to: a block scalar's `|2-`
  moved deeper with its key decodes otherwise, though its text from `|` is the same. A value's
  fragment holds what makes it what it is: a member's key through its value, a block sequence
  element from its `-`, a flow collection from its opening bracket through its closing one, empty
  or not, a block collection from its first entry through the end of its last, a quoted scalar
  through its closing quote, a block scalar its header, indentation and lines through its last line
  with content, and a document from its `---` through its `...` where it has them. The parser's
  spans are not all exact, so each comes from the source around the events, and between two things
  read the source may hold only whitespace, comments and the indicators expected there, `:`, `-`, a
  flow collection's `,` and document markers; a `#` there starts a comment only at a line's start
  or after whitespace, as approval reads comments too, and `?` an explicit key only before
  whitespace, so `?probe` is a plain key; anything else falls back, so every byte of a version
  is inside a value or one of those.
- **The review keys in a data view act on every unit it shows whole.** Its rows belong to no
  hunk, so no bars, badges, ruler marks or hunk headers show. Space, `!` and `u`, in
  the diff or on its file in the files, approve, flag or reset at once all the units of the file
  whose every change the view shows, as on a file in the files, and the status line says how
  many hunks it leaves to the text. A unit is shown whole when its chunk's lines are those
  of the versions read, it changes no whitespace the formatting proof cannot judge, such as a
  line ending, and then by its format's rule (`Changes::units_shown`). In JSON either it
  changes tokens, none of them inside an edit the view hides, or it only lays its text out anew
  inside a shown edit's key and value or the whitespace around them, as a value moved deeper is
  re-indented. The comparison accounts for every token that differs: one inside an edit
  changed there, and any other belongs to a value both versions have unchanged at the same
  path, in the same order among the values around it, which the text diff only moved. In TOML,
  which can say the same data in other words, the rule is positive: every byte the chunk
  changes, token or whitespace, lies inside a visible edit's fragments, or in the whitespace
  around one with a comma that must part it from its neighbor in an array or an inline table,
  never an optional trailing comma, and none lies inside a comment or a hidden edit's fragments.
  So a changed comment keeps its unit open even inside an array the view shows, and a rewrite
  with no entry, such as a trailing comma or a dotted key for a header, stays open. A changed
  byte on a line with a comment the visible fragments leave out, a change that holds or touches
  a trailing comma across whitespace and comments, kept or not, as the parser reads commas,
  never one inside a string or a comment, a carriage return, or a change
  that reaches the end of a version without a final line break, even through a stretch empty
  there, needs the text too, since the
  view's rows show none of them. YAML takes TOML's rule, but its layout
  is its structure, so each row counts only the source it renders or accounts for, found once
  from the reader's fragments, and nothing widens what another row counted. A changed value
  counts the stretch its row renders on each side, the very stretch the rows read
  (`structure::rendered`), with any indentation or `-` it shows before the value on its first
  line, and the line break right after it, never the one a row adds. An added or removed value
  counts the same on its side, and in a flow collection a comma the reader confirmed parts it
  from a neighbor, at either edge on that edge's line, with the spaces between: after it, the
  spaces before the next value on its line, or else the line break right after it; before it, a
  comma ending the line before only with that line break, and only when the value before it ends
  on that line and nothing but this value's own indentation follows it, so `[one,two]` becoming
  `[one,\n  three,two]` shows whole and the same with a blank line before `three`, or with the
  comma on a line of its own, does not. A key reorder, whose row names only keys, pairs its kept
  members by key and counts each one's fragment where it is spelled alike in both versions, and
  its stretch of its line, its indentation, a comma that starts the line before it, a comma after
  it there and its line break, only where all of that reads the same, so a swap of intact lines,
  in a block or a flow mapping, shows whole, and one that also re-indents leaves the indentation
  to the text. No
  formatting proof judges YAML, so a change of whitespace alone counts as any other change does,
  inside what the rows show, but whitespace that ends a line, in any changed stretch, needs the
  text. A blank line, a line re-indented outside every shown
  fragment, or a `---` of a document that does not show whole needs the text, and so does an
  empty document's marker, which holds no data its consumers agree on: some read a null
  document, others none. Its parser reports no comments, so a change on any line with a `#` that
  may start one, at a line's start or after whitespace, needs the text, even inside a shown
  fragment, where it may be text of a string, as in `script: |- # old` becoming
  `script: >- # new`. A key reorder shows a kept member's fragments only where its
  text is the same in both versions, since it shows only the order, and hidden it hides every
  kept member's fragments, even where a visible replacement covers the same bytes. The edits a view hides are the key
  reorders the reviewer hid. While a summary of moves is folded the keys mark nothing and say
  so, since it hides where each value went, which the text may say only through an ancestor's
  key. Every other unit, a unit that is not
  a chunk among them, is listed after the entries under `Shown only in the text view`, each
  with its lines and whether it is still open, a stop for `j` and `k` where Enter shows its
  hunk in the text. Each key acts on one press: no repeat of a held key acts, whatever shows
  next ([ADR 11](0011-a-held-review-key-acts-only-on-what-its-press-began-on.md)). `gA` refuses
  while the view shows, since it would approve the units the view leaves to the text, and a
  review buffer, which shows no hunks while its file's diff shows the data, marks nothing.
- **`K` hides a data view's key reorders, or shows them,** for that file, for the session. A
  line says how many it hides, and the units that make them need the text, so hiding a
  reorder never approves it.
- **Enter shows the text at the selected entry's hunk.** A key reorder leads to the first unit
  that deletes or inserts the own text of a kept key whose order changed against another key,
  an edit of changed tokens covering a byte of it, looking through those keys in the new order
  and then in the old one, first those spelled alike in both versions and then those respelled
  with other escapes, whose text also changes where they stay, so in each version a key
  respelled in place leads to its own hunk only when no key spelled alike does there; only
  when no unit does
  is it the first that changes one of those keys' lines (`Changes::first_unit_showing`). So the hunk shows
  keys the text diff moved, whichever those are, and never a value edited beside a key that
  kept its place; a TOML key is the part of its key or header that first names the member. A moved member leads first to the unit that deletes or inserts its key's own
  text, where it went and then where it was, as when only the key was renamed
  (`Changes::first_unit_changing`). Any other entry, and a move whose key no unit changes,
  leads to the first unit that changes the lines of what it changed, its value or a key spelled
  with other escapes, or for a TOML value the lines of its declarations, run by run in the
  file's order, in the new version and then in the old one, which alone has what a change only
  removed (`Changes::first_unit_touching`). An entry that so leads to no unit leads
  to the first that changes any of its lines. A move that still leads nowhere, its lines kept
  by the text diff as for entries moved between sibling arrays at one indent, leads to the
  first unit that deletes or inserts a bracket of the array or object it went into, then of the
  one it came from, never to one that only changes a bracket's line for something else, and
  then to the first that deletes or inserts that array's or object's own key, as when two
  arrays only swapped names. The text
  shows at that hunk, the first of the entry's lines it changes in view, revealed as a jump is
  ([ADR 11](0011-a-held-review-key-acts-only-on-what-its-press-began-on.md)), so a held key
  marks nothing it did not begin on. Each entry's lines and keys are found as the data is read,
  and Enter looks each up against the file's sorted chunks by binary search, and a key's bytes
  against its chunk's edits by another, so it stays prompt on the largest document. `d` from
  the data view shows the text at the place it was left, which a capture that keeps the file's
  data keeps too.
- **Each entry is a header naming its path, then its values as a chunk in no file.** The header
  says the kind and each version's lines, such as `changed · L41 → L57`, and that Enter shows
  the text. Each version's JSON value is cut from its file and dedented to its first line, so a
  value moved deeper reads as it did, and the two are compared as any changed lines are, through
  the engine's edit script: a short reword shows once with its words marked, a longer one old
  above new, an added or removed value whole
  ([ADR 6](0006-a-hunk-shows-its-code-once-with-the-tokens-that-changed.md)). A TOML or YAML
  value shows its fragments as the file spells them, each from the start of its line when only
  indentation comes before it there, and never dedented, since a multi-line string's or a block
  scalar's lines are its content, YAML's indentation is its structure, and a change of their
  indentation must show; a changed YAML value whose fragments read alike in both versions shows
  from the start of its first line, so the indentation or `-` before it that changed what it
  decodes to, as for a block scalar under `- run: |2-`, shows too; a value declared in several
  places shows each run as a snippet of its own, its header naming each version's first run,
  such as `added · L1–5`, and each later run under a line naming its own, such as `⋯ L12–20`.
  A key spelled
  with other escapes shows its whole member, key and value, and so does an added or removed
  member whose key is spelled with escapes, such as one left beside a move that split the
  object holding it. A key reorder names the kept keys in
  both orders, each a quoted JSON string, so no two keys read alike. Versions with the same data show one line saying so and that the
  text diff shows the source's changes, a layout or, in TOML, another spelling of the same
  data. `j` and `k` step through the entries as through hunks.
- **A JSON value moved unchanged shows once, as a move, only on exact evidence.** A value removed at
  one path and added at another pairs only when its tokens occur as a value exactly once in
  each whole version, unchanged values counted, and one end was removed or added whole; the
  match is confirmed token by token, never by hash alone. Anything less certain, such as an
  entry edited while it moved, one with a second copy, or values inside a replacement, stays a
  removal and an addition. So does a value removed and added at the same typed path, which
  changed its place only among the values around it, and a member whose key is spelled with
  escapes at one end and otherwise at the other, since a path names a key decoded and that
  spelling would show nowhere. A move's header names both paths, such as `/unreleased/3 →
  /releases/0/entries/4`, and shows no value. A removed or added container that moves split
  shows as a quiet header, `added · contains moved entries`, followed by its other values, so
  every changed value still shows once and no moved one twice; a key spelled with escapes
  shows on that header as its version spells it, since its path names the key decoded. All the moves between the same
  two containers, told apart by their typed paths, fold under one summary, such as
  `10 entries moved from /unreleased to /releases/0/entries`, however the values added or
  removed among them break their run: it stands where the first of them is in the new version,
  every other entry keeps its place around it, and expanded it lists all its moves in the new
  version's order. Enter expands and folds it, kept for the session for each file, for the
  pair of blobs it was expanded in; `j` and `k` step over it folded as over one entry. Pairing
  has a budget of its
  own, and the edits it makes count towards the comparison's bound on what its edits hold;
  past either, the changes show without moves.
- **A document the comparison cannot read shows its text, under why.** A JSON comment or
  syntax error, a version that is not valid TOML, named by its first error's line, a YAML
  version that does not parse or holds an anchor or an alias, a merge key `<<` unquoted (a
  quoted `"<<"` is an ordinary key), any explicit tag, `!!binary` and the Core schema's own
  among them, a directive, a complex key, a key that is no string or a repeated key, named with
  its line, a version too large or not UTF-8, or a comparison past its bounds keeps the text and
  every key that marks it, with a line above it naming the reason and the file header saying
  so.
- **The data is read in the background and shows with the next frame.** A job on the
  `Selected` lane reads both blobs within the text blob ceiling and compares them in the format
  the file's name says, keyed by the blobs and that format, so two files with the same blobs in
  two formats never share a result, one at a time, keeping one result
  ([ADR 14](0014-only-background-work-reaches-the-engine.md)). It lands only while its pair is
  still the one the selected file shows, and its rows replace the text in the turn that draws
  the next frame
  ([ADR 13](0013-a-capture-shows-with-the-next-frame-and-keys-act-on-the-last.md)). Until then
  the text shows, and the status line says the data is read once that lasts.
- **The data view always wraps,** so a long value shows whole
  ([ADR 8](0008-long-lines-wrap-onto-screen-rows-that-own-no-text.md)).

## Consequences

- A data file's changes read by meaning, and approving from them approves only lines whose
  every change they show; what they leave to the text stays open and listed.
- The data view shows no layout, so whitespace that comes with a changed token is approved with
  it, such as a blank line inserted beside an added member: JSON gives whitespace no meaning,
  and a unit that only lays its text out away from every change still needs the text.
- A TOML unit approves only what its entries' fragments show, so a respelling of the same data,
  a reworded comment, or a comment beside a changed value in the same unit leaves the unit to
  the text, and so does a member a key reorder moved whose text changed too. So does an edit
  beside an array's or an inline table's trailing comma, such as an element appended to a
  multi-line array that keeps one, since the rows cannot show which comma is left trailing.
- A TOML or YAML value that moved shows as removed where it was and added where it is.
- Two YAML documents that pair by position compare by path even when they describe unrelated
  things, such as a service replaced by a config map between the same neighbors: the entries
  list their differences, from which a reviewer reads the replacement.
- A YAML unit approves only what its fragments show, so a blank line added beside a member, a
  re-indented line, a comment beside a change, or a `#` inside a string on a changed line leaves
  the unit to the text. A block scalar's fragment ends with its last line holding anything but
  whitespace, so a change only in what the lines of whitespace after it decode to, such as
  under a `+` header, shows as changed with the same lines, and leaves its unit to the text.
- Known limitations: Enter on a key reorder of a TOML table only headers or dotted keys
  declare, such as the parent `a` of `[a.b]` and `[a.c]`, looks for a hunk that changes a kept
  key where it is first named, which may be another table's header, so it can land on an
  unrelated edit. And every edit holds a list of fragments, empty for JSON, so a huge JSON
  comparison reaches its bound on what its edits hold a little earlier than its edits alone
  would.
- An added member's place among the object's other members shows only as its line, since a
  key reorder lists the kept keys alone; RFC 8259 gives an object's members no order.
- A live review that captures a new version of the file shows its text until the new version's
  data is read, never the old data under the new text.
- An entry edited while it moved shows as a removal and an addition, until an identity key
  can pair it (#181). So does a move between two values that each lie inside a larger removed
  or added one, such as an entry moved out of a removed object into another added one: pairing
  it would pair the values around it by what they share, a guess at which became which.

## Rejected alternatives

- **Giving a TOML table one contiguous span, and falling back to the text for a table split
  across a file.** Real manifests split tables: a workspace's `[workspace.dependencies]` often
  follows `[patch.crates-io]`, and dotted keys interleave, so the view would refuse the files
  it is most wanted for.
- **Reading TOML with the tree-sitter grammar the formatting proof uses.** It accepts what TOML
  forbids, a key defined twice or a table defined again, whose data is ambiguous, and leaves
  resolving tables to the reader; a conforming parser settles both.
- **Applying JSON's rule to TOML: every changed token accounted for by the comparison.** TOML
  spells the same data in ways the comparison finds equal, so a trailing comma or a dotted key
  for a header would be approved unseen, and it has comments, which no entry shows.
- **Pairing TOML moves now.** A moved TOML table's fragments may lie in several places on each
  side, and the split containers moves need are JSON's brackets; moves for TOML wait until a
  move can show its fragments.
- **Reading a one-document YAML file as its document and a file of several as a list.** It
  conflates a sequence with a stream: `[a, b]` and the two documents `--- a` and `--- b` would
  read alike, and a second document added would move every path of the first.
- **Reading the YAML Core schema's tags and falling back only on the others.** A tag says how a
  value is read, `!!str 1` a string where `1` is a number and `!!binary` bytes, so the text at a
  path would no longer say what the data is; and an allowlist would have to keep up with what
  each loader makes of each tag.
- **Scanning a YAML file for `{{` to find a template.** A GitHub workflow's `if: ${{ github.ref
  == 'refs/heads/main' }}` is valid YAML text, and a template need not hold `{{` on every
  version; the highlighter's detection already names templates by their paths.
- **Widening a YAML fragment over a whitelist of separators around it,** whitespace, `-`, `:`
  and document markers, as TOML's widens over whitespace and separating commas. YAML's
  indentation, `-`, `:` and markers are its structure, so a change there changes what holds
  what; they count only where a row shows them.

- **Showing a `Cargo.lock` by path.** Its packages are elements of one array, whose indices are
  positions, so an alignment that pairs a lone changed element in place compares unrelated
  packages, and a package added near the top shows every record after it as changed.
- **Showing a lockfile's packages above its text in the file view.** The keys then act on a
  package or on a hunk by where the cursor is, and the files' keys cannot tell which shows, so
  two things own what a key marks; the packages take the text's place in both views, as every
  data view does.
- **Finding the changes outside the packages by their data.** Comparing the lockfile's other
  members and its comments by value misses a comment deleted of two alike and counts one edited
  inside a package; the text's own units, read against the records' lines, miss neither.
- **Approving from a lockfile's packages.** A row leaves its package's checksum, source and
  dependencies folded, so marking its hunks from it would count unseen lines as reviewed.
- **Approving one entry at a time.** An entry rarely matches a unit: one unit may hold several
  entries, and one entry's value may span several units, so approving an entry would approve
  lines of entries the reviewer had not yet read, or need a review state of its own beside the
  units'.
- **Requiring every changed token to lie inside a shown edit.** The text diff moves tokens of
  unchanged values when it aligns lines its own way, such as an emptied array's closing bracket
  and the key after it, so the units of a restructured file would never show whole, though
  the comparison proves those values unchanged.
- **Approving while a summary of moves is folded,** or vetoing only the units that change a
  folded move's own tokens. The summary names how many values moved, not which went where,
  such as two values swapped on the way, and the text may carry a move's path in an ancestor's
  key alone, which no span of the move takes in.
- **Looking only for the keys a reorder moved,** the fewest that explain it: those outside a
  longest run of keys in the same order in both versions. The text diff aligns lines on its
  own, so it may keep such a key's line and move the keys around it instead, such as `a, c, b`
  becoming `b, a, c` where `b` holds a long array; no hunk then changes the key looked for.
- **Pairing moved entries by similarity.** Two near-identical sources can each match one
  edited destination, and a best match can pick the wrong one, so an entry would read as moved
  from where it never was.
- **Folding only consecutive moves between the same containers.** A reworded or new entry
  among the released ones breaks the run, so one release read as several summaries and lone
  moves between them, though every one of them went the same way.
- **Folding re-indented lines in the text diff instead.** The text diff already shows a
  re-indent as reformatting where the language allows it, but it still reads by lines, so a
  reorder or a moved key reads as unrelated lines.

## References

- `crates/review-core/src/structure/mod.rs` (`diff_json`, `diff_toml`, `diff_yaml`),
  `crates/review-core/src/structure/lockfile.rs` (`diff_cargo_lock`),
  `crates/review-core/src/view.rs` (`Changes::units_changing_outside`),
  `crates/review-core/src/structure/tree.rs` (`Document::fragments`),
  `crates/review-core/src/structure/toml.rs`, `crates/review-core/src/structure/yaml.rs`,
  `crates/review-core/src/structure/compare.rs` (`Comparison::documents`),
  `crates/review-core/src/structure/coverage.rs`, `crates/review-core/src/view.rs`
  (`units_shown`),
  `crates/review-core/src/structure/moves.rs`, `crates/review-core/src/view.rs`
  (`first_unit_showing`, `first_unit_changing`, `first_unit_touching`)
- `crates/review-ui/src/model/data.rs` (`Model::toggle_data`, `Model::jump_to_text`,
  `Model::show_arrived_data`, `Model::toggle_key_order`), `crates/review-ui/src/model/marks.rs`
  (`Model::review_target`)
- `crates/review-ui/src/rows/data.rs` (`data_entries`, `fragment_entry`, `section`),
  `crates/review-ui/src/rows/packages.rs`,
  `crates/review-ui/src/model/data.rs` (`Model::show_package_text`, `Model::packages_refusal`)
- `crates/review-ui/src/syntax/mod.rs` (`is_template`)
- `crates/review-ui/src/paint/annotation.rs`, `crates/review-ui/src/paint/code.rs`
  (`Frame::Entry`)
