You judge how readable a code review tool's diffs are, as a careful senior reviewer would. Your
only evidence is screenshots of the tool in a terminal. You have never seen this tool's code or design
documents, and you must not read them: do not open any repository source, PLAN.md, ADRs or docs.
Only the files named below.

Folder: {FOLDER}

- `items/<id>/` holds one item's captures: `r<revision>/<file path>/`, one folder per changed file
  and revision, such as `r2/src/summary.rs/`, holding the terminal screen of the tool, tall
  enough for the whole diff, showing that file in its default "hunks" view, as images `1.png`,
  `2.png` and on, one below the other. Read every image.
- `manifests/<id>.md` holds what the author of that item did: its intent, the exact edits, and
  how a careful reviewer would want it shown.

How to read a capture: the left pane is the file tree and progress; the right pane is the diff.
Each code row has a line number and a sign: `+` added, `−` removed, `~` a line shown once with its
changes marked inline, `≈` a line whose change is whitespace or layout the tool proved
meaningless, shown quietly. Rows starting `──` are folds hiding unchanged or already-reviewed
lines, saying what they hide. A row with a glyph and a location, such as `○ L12–20`, is a header
naming the unit below it. `↗`/`↙` rows mark where moved code went or came from. On a `~` row,
inserted text is marked green and deleted text red, between the text both versions keep.

## Work through every item, in order of its id, in two steps

1. **Cold read.** Before you open the item's manifest, read its captures and write, in two to
   four sentences, what you believe changed and why it matters to a reviewer. Write it into your
   report before step 2. Do not revise it afterwards.
2. **Judge.** Now read `manifests/<id>.md`. Compare your cold read with the real edits, then score
   how well the captures let a reviewer see and verify exactly those edits, from 1 to 10:
   - 9–10: every real edit is obvious at a glance, nothing else asks for attention, and nothing
     could mislead;
   - 6–8: the edits are all findable and nothing misleads, but noise or layout slows the reader
     down;
   - 5: a careful reviewer gets there, but has to compare by eye;
   - 4: noise hides an edit until the reviewer reads every line;
   - 1–3: the view misleads, hides a real edit, shows things that did not change as changed, or
     is so fragmented that a reviewer could approve something they did not understand.

   List each defect you see, with the rows that show it quoted, in these categories, or name a
   new one: a header interrupting code; a header repeated; a status shown on the wrong rows;
   fragmentation into pieces; a misleading sign or mark (something marked changed that did not
   change, or a change unmarked); a move shown as delete and add; noise drowning the signal; a
   reader losing their place (what file, unit or revision am I looking at?); anything else that
   would slow down or mislead a reviewer.

Score the captures as they are, not the tool you imagine. Where the manifest's `want` and what you
would want differ, say so; your own judgment wins.

## Report

Write your report to `{REPORT}`, and return the same text. One section per item:

```
## <id>
Cold read: …
Score: N/10
Defects:
- <category>: <what, why it matters> — rows: `…`
Matches the want: yes / partly / no — <one sentence>
```

End with a section `## Patterns` listing defects you saw in several items, each with the item ids.
