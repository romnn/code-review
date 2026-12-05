# 17. A data file's changes show by path, and approve what they show whole

**Status:** accepted · **Date:** 2026-12-04

## Context

A data file's diff is a diff of its lines, which says little about its data. Moving a JSON
document's entries one level deeper re-indents every line of them, and a reworded string inside
reads as one line among many; a reordered object reads as lines removed and added. A reviewer
of a changelog, a configuration or a fixture wants to know which values changed, and where in
the data they are.

review-core compares two versions of a JSON document by path (`structure::diff_json`): values
whose tokens are equal are unchanged however they are laid out, each change is an addition, a
removal, a replacement, a key reorder or a move at a JSON Pointer path with each side's bytes,
and a document it cannot read exactly is a fallback with a reason. Review state lives on the units
of the text diff, which rarely match the data's changes: one unit may hold several of them, and
one changed value may span several units.

## Decision

- **`d` shows a JSON file's changes by path in place of its text, and `d` again its text.** It
  works on one file's diff, in the files or the diff, for a file named as JSON whose versions
  are both regular files; on anything else the status line says why and nothing changes. It
  stays on for that file, by display path, for the session.
- **The review keys in a data view act on every unit it shows whole.** Its rows belong to no
  hunk, so no bars, badges, ruler marks or hunk headers show. Space, `!` and `u`, in
  the diff or on its file in the files, approve, flag or reset at once all the units of the file
  whose every change the view shows, as on a file in the files, and the status line says how
  many hunks it leaves to the text. A unit is shown whole when its chunk's lines are those
  of the versions read, it changes no whitespace the formatting proof cannot judge, such as a
  line ending, and either it changes tokens, none of them inside an edit the view hides, or it
  only lays its text out anew inside a shown edit's key and value or the whitespace around
  them, as a value moved deeper is re-indented (`Changes::units_shown`). The comparison
  accounts for every token that differs: one inside an edit changed there, and any other
  belongs to a value both versions have unchanged at the same path, in the same order among
  the values around it, which the text diff only moved. The edits a view hides are the key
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
  kept its place. A moved member leads first to the unit that deletes or inserts its key's own
  text, where it went and then where it was, as when only the key was renamed
  (`Changes::first_unit_changing`). Any other entry, and a move whose key no unit changes,
  leads to the first unit that changes the lines of what it changed, its value or a key spelled
  with other escapes, in the new version and then in the old one, which alone has what a
  change only removed (`Changes::first_unit_touching`). An entry that so leads to no unit leads
  to the first that changes any of its lines. A move that still leads nowhere, its lines kept
  by the text diff as for entries moved between sibling arrays at one indent, leads to the
  first unit that deletes or inserts a bracket of the array or object it went into, then of the
  one it came from, never to one that only changes a bracket's line for something else, and
  then to the first that deletes or inserts that array's or object's own key, as when two
  arrays only swapped names. The text
  shows at that hunk, revealed as a jump is
  ([ADR 11](0011-a-held-review-key-acts-only-on-what-its-press-began-on.md)), so a held key
  marks nothing it did not begin on. Each entry's lines and keys are found as the data is read,
  and Enter looks each up against the file's sorted chunks by binary search, and a key's bytes
  against its chunk's edits by another, so it stays prompt on the largest document. `d` from
  the data view shows the text at the place it was left, which a capture that keeps the file's
  data keeps too.
- **Each entry is a header naming its path, then its values as a chunk in no file.** The header
  says the kind and each version's lines, such as `changed · L41 → L57`, and that Enter shows
  the text. Each version's value is cut from its file and dedented to its first line, so a value
  moved deeper reads as it did, and the two are compared as any changed lines are, through the
  engine's edit script: a short reword shows once with its words marked, a longer one old above
  new, an added or removed value whole
  ([ADR 6](0006-a-hunk-shows-its-code-once-with-the-tokens-that-changed.md)). A key spelled
  with other escapes shows its whole member, key and value, and so does an added or removed
  member whose key is spelled with escapes, such as one left beside a move that split the
  object holding it. A key reorder names the kept keys in
  both orders, each a quoted JSON string, so no two keys read alike. Versions with the same data show one line saying only the
  layout changed. `j` and `k` step through the entries as through hunks.
- **A value moved unchanged shows once, as a move, only on exact evidence.** A value removed at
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
- **A document the comparison cannot read shows its text, under why.** A comment, a syntax
  error, a version too large or not UTF-8, or a comparison past its bounds keeps the text and
  every key that marks it, with a line above it naming the reason and the file header saying
  so.
- **The data is read in the background and shows with the next frame.** A job on the
  `Selected` lane reads both blobs within the text blob ceiling and compares them, keyed by the
  blobs, one at a time, keeping one result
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
- An added member's place among the object's other members shows only as its line, since a
  key reorder lists the kept keys alone; RFC 8259 gives an object's members no order.
- A live review that captures a new version of the file shows its text until the new version's
  data is read, never the old data under the new text.
- An entry edited while it moved shows as a removal and an addition, until an identity key
  can pair it (#181). So does a move between two values that each lie inside a larger removed
  or added one, such as an entry moved out of a removed object into another added one: pairing
  it would pair the values around it by what they share, a guess at which became which.

## Rejected alternatives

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

- `crates/review-core/src/structure/mod.rs` (`diff_json`),
  `crates/review-core/src/structure/coverage.rs`, `crates/review-core/src/view.rs`
  (`units_shown`),
  `crates/review-core/src/structure/moves.rs`, `crates/review-core/src/view.rs`
  (`first_unit_showing`, `first_unit_changing`, `first_unit_touching`)
- `crates/review-ui/src/model/data.rs` (`Model::toggle_data`, `Model::jump_to_text`,
  `Model::show_arrived_data`, `Model::toggle_key_order`), `crates/review-ui/src/model/marks.rs`
  (`Model::review_target`)
- `crates/review-ui/src/rows/data.rs` (`data_entries`, `section`)
- `crates/review-ui/src/paint/annotation.rs`, `crates/review-ui/src/paint/code.rs`
  (`Frame::Entry`)
