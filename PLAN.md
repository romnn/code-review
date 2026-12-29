# Plan

A fast, native desktop tool for reviewing large, often AI-written diffs and GitHub pull requests.
It remembers what you have already reviewed down to the hunk, across pushes and force-pushes,
walks you through a change in a sensible order, and keeps reformatting and moved code from
drowning the real edits. See [prior-work.md](prior-work.md) for the survey this plan builds on.

We build the review engine once and put two light front ends on it:

- **review-gui**: a standalone desktop app on `gpui` and `gpui-component`, copying the GPL Zed
  code it needs.
- **review-tui**: the same review in a terminal, with the same keys, configuration and behavior.

Both draw a model that knows no UI toolkit, `review-ui`. An earlier plan also built the review
into a fork of Zed and kept whichever front end proved easier to grow; the fork was dropped
because a whole editor is far too heavy to ship for this, and the two apps do the job as well.

No web stack and no JavaScript: everything is Rust.

## Goals

1. **Seen state per hunk that survives pushes.** After a push, rebase or force-push, only new or
   changed hunks are unreviewed; changed hunks show what changed since you last reviewed them.
2. **Format-independent diff.** Changes that provably only touch whitespace, indentation or line
   wrapping are classified as formatting-only and hidden behind a visible count; real edits inside
   reformatted code are highlighted. Proven formatting-only units count as approved automatically
   (see "Approving reformatting automatically").
3. **Move detection.** Code moved within or across files is shown as one line, "moved from
   `a.rs:120-160`"; moves with edits show their edits.
4. **Guided walkthrough.** An ordered list of steps, each showing its own hunks and why it matters.
   Walkthroughs are validated against every revision: each review unit is covered exactly once.
5. **Private annotations.** Accept, flag or annotate hunks; notes follow their hunk across
   revisions and fall back to the file when the hunk disappears.
6. **Agent round trip.** Export accepted, flagged and annotated hunks as numbered Markdown or JSON
   to hand back to Claude or Codex; agents can also drive the CLI.
7. **Code browsing with LSP** at the reviewed revision: go to definition, find references, hover.
8. **Fast on huge diffs and live on pushes.** Virtualized rendering, analysis off the UI thread, and
   a banner on new pushes instead of a reload.

The overriding safety rule: **the tool must never make a reviewer believe they reviewed code they
did not.** Whenever identity, equivalence or a move is ambiguous, it reopens the code or shows it
in full rather than guessing.

## Non-goals for the MVP

- Posting comments to GitHub (export only; posting comes after the MVP).
- Multi-user or server features; review state is local to one reviewer.
- A tree diff (difftastic's or GumTree's) and names for edits such as "wrapped in a call". Hunks
  show their code once, token by token, where the formatting proof shows the layout means
  nothing ([ADR 6](adr/0006-a-hunk-shows-its-code-once-with-the-tokens-that-changed.md)), but
  the token diff aligns flat tokens, not trees.
- AI walkthrough generation inside the app (the CLI emits a prompt and imports the result).

## Concepts

- **Review**: what is being reviewed, identified by a stable key. Either a GitHub PR
  (`github.com/owner/repo#123@<git-common-dir>`) or a local range in a repository
  (`<repo>:<base-ref>..<head-ref>`, or the working tree against a ref for reviewing an agent's
  uncommitted turn). A PR review is keyed per clone because its snapshots are pinned in that
  clone's object store: opening the same PR from another clone starts a separate review instead
  of reading history whose objects that clone lacks. Worktrees of one clone share its common git
  directory and therefore its review.
- **Snapshot**: an immutable commit. Either a real commit, or a synthetic commit capturing the
  working tree (see "Snapshots of uncommitted work").
- **Revision**: one observed version of a review with `(base, head)` snapshot IDs, where
  `base` is the merge base of the target and the head. Revisions are numbered from 1 in
  observation order. An observation is deduplicated against the last recording if both snapshots
  match and, for the checkout review, the branch matches too. Returning to an earlier snapshot
  pair creates another revision and reuses the content-addressed analysis.
  Every command and front end defaults to the current revision.
- **Review unit**: the atomic unit of review state, local to one revision. Either a **chunk** (a
  maximal run of changed lines in one file with zero context lines) or a **file unit** for a change
  that is not a line change: mode change, type change, submodule update, binary or oversized
  content, empty-file addition or deletion, or a rename. File units are produced independently of
  chunks, so a file whose text and mode both change has both, and a type change (for example a
  symlink replaced by a regular file) keeps chunks for every side that is a regular text file,
  diffed against an empty other side. File units show the values that changed: modes, symlink
  targets (escaped losslessly, with `\xNN` for bytes that are not UTF-8) and submodule commits.
  Every changed tree entry yields at least one review unit, so progress and walkthrough coverage
  cannot miss a change.
- **Unit and move IDs**: `u<revision>-<index>`, such as `u3-0007`, local to one revision, its
  index zero-based and written with at least four digits, so the first unit of revision 1 is
  `u1-0000`; and `m<revision>.<evidence>`, such as `m3.4f9a2c1b7e0d`, twelve hexadecimal digits
  of the SHA-256 of the move's evidence: the snapshot pair, the full evidence of the units at its
  two ends in that order, the lines it takes of each and its kind. A move ID names the one move
  of its revision whose evidence digest starts with those digits, or none; the ordinal form
  earlier versions printed,
  `m3-0002`, is refused with a word to run `cr show` again.
  `cr` qualifies them with the review's tag, the first eight hex digits of the SHA-256 of its key
  (`ReviewKey::tag`), as `u3-0007@3fa2b1c0`, and revisions as `3@3fa2b1c0`.
- **Hunk**: the display unit. Units within a few lines of each other are shown together, like a
  unified-diff hunk. A hunk is reviewed when all its units are.
- **Correspondence**: a mapping between the units of two revisions, computed from positions in
  both snapshots and confirmed by content (see "Carrying state across revisions"). Review state
  moves between revisions only along an unambiguous correspondence.
- **Mark**: a reviewer's verdict on a unit at a revision: `seen`, `accepted`, `flagged`, or
  `unseen`, which explicitly requires review again and stops inheritance from earlier marks. A mark
  records the unit's full evidence (both sides of the change, paths, modes, object IDs) and the
  revision it was made on. Verdicts, including move acknowledgements, go only on units of the
  current revision, checked under the lock; with revisions in observation order, review state then
  always flows forward in time and an older verdict can never overtake a newer one. Notes may go on
  any revision.
- **Note**: free text attached to a unit at a revision, carried along correspondences.
- **Walkthrough**: ordered steps over the units of the revision it was written for, carried to
  later revisions through correspondences.

## Engine design

### Git access

Shell out to the `git` CLI rather than linking a git library: it supports every repository layout
users have (partial clones, worktrees, alternates), matches what `git diff` shows, and keeps the
engine's dependency tree small enough to embed in another application without version conflicts.
The installed git may be years old, so the engine asks it for its version and uses the options
that version has, from git 2.34 on. A build with the `libgit2` feature, off by default, has
libgit2 built in instead ([ADR 18](adr/0018-the-engine-asks-git-through-one-trait.md)). The git
layer produces verified immutable inputs; everything
after it is pure analysis over object IDs.

cr writes nothing into the reviewed repository: no object, ref, lock, index file or date
([ADR 4](adr/0004-a-working-tree-review-follows-the-disk-and-records-what-is-marked.md)). Two
kinds of git command run:

- `Repo` only observes the reviewed repository and exports objects from it: refs, `HEAD`,
  configuration, merge bases, and packs of an explicit list of objects (`git pack-objects`).
- Every command that writes runs against a `PrivateRepo`, a bare repository cr owns in its data
  directory: each review's archive (`reviews/<key>/archive/`), which holds every snapshot the
  review recorded or shows with all it reaches, under their own object IDs, and transient
  repositories that fetches land in. Every git command drops each `GIT_*` variable cr inherited
  or an embedder set but those that say how git reaches a remote (`GIT_SSH*`, `GIT_SSL_*`,
  `GIT_ASKPASS`, `GIT_PROXY_COMMAND`, `GIT_EXEC_PATH`, `GIT_ALLOW_PROTOCOL`) and, for the
  reviewed repository's commands, which configuration files it reads (`GIT_CONFIG_GLOBAL`,
  `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_COUNT` and its keys and values). A
  private repository's commands read the clone's configuration instead, as `git config --list
  --includes` reads it in the clone, passed as command-scope configuration with no global or
  system file read again, without the keys that describe the clone's own repository, its
  includes, the hooks configuration defines, its filter drivers and `core.fsyncObjectFiles`,
  and with cr's own settings after it: no garbage collection, maintenance or reflogs, and, on
  the commands that write, every command on a copy of the index among them, since expanding a
  sparse index writes trees, objects, packs and refs synced to disk in batches. They run as `git
  -C` in the checkout, or the git directory of a bare clone, so a relative path in the clone's
  configuration means what it means there. The archive copies the clone's `info/attributes`
  when it opens. The reviewed repository's commands read no index (`GIT_INDEX_FILE` names no
  file): git reads one even to compare trees or look up attributes in a commit, and dates a
  split index's shared file anew as it does. Objects reach it
  from the reviewed repository only through `PrivateRepo::import`, which lists what it lacks of
  the roots' closure there, packs exactly that in the reviewed repository and indexes the pack;
  a pack shows as a whole, so a commit or tree in the archive always has all it reaches. A
  private repository never has the reviewed one as an alternate: git dates an object it finds
  through one anew whenever it writes an equal one. The data directory must resolve outside the
  checkout and its git directories.

- A long-lived `git cat-file --batch` process reads blobs, of the review's archive.
- `git diff-tree -r -z --raw -M <base> <head>` lists changed entries with modes, object IDs and
  rename detection.
- GitHub PR metadata (target branch, head) comes from `gh pr view <n> --json ...`.
- Fetches land in a transient private repository that reads the clone's configuration and runs
  in the checkout, so remotes resolve and are reached as there, into its `refs/code-review/*`,
  never `FETCH_HEAD`, and snapshot identity is taken from the fetched objects, not from an
  earlier observation. Every fetch passes `--no-write-fetch-head --refmap=` so a remote's
  configured refspecs never update remote-tracking refs, and never recurses into submodules or
  runs maintenance. Only the snapshots a review records are imported from it into the archive;
  the repository and the rest of its history go once they are.
- Every git command runs with `core.hooksPath=/dev/null`, `core.fsmonitor=false` and
  `GIT_NO_REPLACE_OBJECTS=1`: no hook or monitor the configuration names runs, and object IDs
  mean their own content. No filter driver runs in a private repository, since the clone's
  `filter.*` settings never reach one. A path whose `filter` attribute is set in the working
  tree's, the index's or `HEAD`'s
  attributes is not captured from disk: it keeps its staged entry, and the capture lists the
  ones that differ so a front end can say they are captured once staged.
- Every recorded snapshot is pinned in its review's archive under `refs/snap/<object-id>`, named
  by its own object ID, so pinning is idempotent: a ref that already exists holds the same object
  by construction. A force-push or GC in the reviewed repository cannot lose a snapshot the
  archive holds, and a crash after pinning leaves only a harmless extra pin. The target a base
  was computed from is only a label of the revision, and is not kept.
- `git merge-base --all` computes the base, read-only in the reviewed repository; a synthetic
  capture's history is its parent's, the `HEAD` it was taken on. Several merge bases are
  reported to the user and the first is used and imported. A pull request's merge base is found
  in the transient repository its ends were fetched into, with their whole history. A shallow
  clone without the merge base is deepened from `origin` for local reviews: the history it holds
  of the target and the head and its shallow boundary are copied into a transient repository,
  which is deepened with `--deepen`, wanting the target and the boundary commits but never the
  head, which may be a synthetic working-tree capture or an unpublished commit; wants the remote
  does not know are dropped one by one. When it cannot find a merge base, the review fails with
  an explicit error. The review of a checkout never deepens: a fetch has no deadline, and the
  capture is what the window waits on. Without a merge base in a shallow clone, it compares with
  the empty tree and says the history is shallow (`BaseRef::Shallow`), never that the histories
  are unrelated.
- Only an explicit fetch, and `gh`, reach a remote: every other git command runs with an empty
  `GIT_ALLOW_PROTOCOL`, which lets it use no transport whatever git's version and
  configuration, and every git command with `GIT_NO_LAZY_FETCH=1`. A front end can forbid those
  to prompt (`Repo::forbid_prompts`), which runs them without the terminal or the console and
  asks no askpass helper; review-tui does, since a prompt would draw on the terminal it draws
  on.
- Partial clones: git never fetches an object on its own while the engine reads one. An import that
  finds objects missing lists all the snapshot lacks and fetches them at once from the remote the
  clone names as their source, into a transient repository and from there into the archive, so the
  clone stays as it is. Without that remote the review fails and says so (`Error::PartialClone`). In a
  whole clone, an import during which it collected an object fails with the object it misses.
  Once imported, a snapshot stays readable in the archive whatever the reviewed repository does,
  for analysis and browsing alike.

### Snapshots of uncommitted work

To review an agent's uncommitted turn, capture the working tree without touching the user's
repository: a private git directory stands in for the worktree's, with a detached `HEAD`, a copy
of the user's index (which keeps git's stat cache and sparse-checkout entries, and the index's
date, so git still rereads files as new as the index whose stat cannot show an edit; `git
read-tree HEAD` when there is no index), the shared index a split index is based on, and copies
of the sparse-checkout patterns, `info/exclude` and `info/attributes`, and its commands read the
clone's configuration as the clone reads it. Git writes while it reads an index, dating a split
index's shared file anew and writing the trees of a sparse index's directories, so every command
that reads the copy runs there with the review's archive as its only object database, the watch's
ignore queries included, one copy per walk of the tree. The objects of `HEAD`, then every object
the copied index names, are imported before any command could expand a sparse index: the listing
runs with `sparse.expectFilesOutsideOfPatterns`, so git expands nothing while it reads, and fails
on anything git reports, since git drops a directory it cannot expand without a word. Then the
changed paths (tracked and untracked files,
respecting `.gitignore`) are staged, and `git write-tree` and `git commit-tree` with a fixed
identity and date produce a synthetic snapshot commit in the archive, pinned like any other; a
working tree with nothing beyond `HEAD` is captured as `HEAD` itself. Staged and unstaged
changes are captured together. Two captures of
different contents are two revisions; a capture identical to the current revision deduplicates.
A review that follows the working tree shows captures without recording them until one is
marked (see "Live updates"). A working tree with an unborn `HEAD`, or one with no default branch
to compare with, is compared with a fixed commit of the empty tree, made the same way every
time.
Whether a working tree has uncommitted changes is decided by the same capture: its tree against
`HEAD`'s, so the two can never disagree.

### Line diff and units

For each changed entry, diff old and new blobs line by line with imara-diff (Histogram). Each
change region with zero context becomes a chunk. Lines align by their code, without the
whitespace around it, so each run of re-indented code is a chunk of its own; a review stored
before keeps aligning them byte for byte
([ADR 6](adr/0006-a-hunk-shows-its-code-once-with-the-tokens-that-changed.md)). Path, mode, type and opaque-content changes become
file units (see "Review unit"), identified by their old and new paths, modes, types and object IDs;
an entry can have both chunks and file units.

### Format-independent classification

Formatting-only is a claim that two pieces of code are equivalent, so it is only made when it can
be proven, and is never used as identity. Three review rounds found new holes in the previous
canonical form, which normalized every gap between tree nodes and then patched exceptions (a
blacklist). This section specifies its replacement, a conservative canonical form in which every
normalization is positively justified. It is implemented in `review-core/src/syntax/mod.rs` as
`ANALYSIS_FORMAT` 9. Every syntax token is kept, by its text, but two that "Commas and other
punctuation" justifies: optional trailing commas, and plain strings, which it records by value.
Beyond those, the form normalizes whitespace, never other punctuation.

#### What equivalent means

Two sources are equivalent when every conforming implementation of the language accepts both or
neither and gives them the same meaning, except for source positions: line and column numbers
(`line!()`, `column!()`, `Location::caller`, proc-macro span positions, Python tracebacks and
`co_firstlineno`, stack traces, debug info) and source-text reflection (`inspect.getsource`,
`Function.prototype.toString`) may differ. Every reformatting changes those, so no formatter
preserves them. Documentation tools are out of scope too, except that comments stay verbatim.

The carve-out has a plain limit: code that branches on its own source positions or reflected
source text, such as a test asserting `line!()` or a function printing its own source, can
behave differently after a reformatting the proof accepts. That is accepted and documented, not
detected.

#### The proof

- Supported languages are parsed with tree-sitter on the **whole** old and new blobs. A parse with
  any `ERROR` or `MISSING` node proves nothing. Grammar acceptance is evidence that the structure
  matches, never proof that the source is valid: every lexical rule the proof relies on comes from
  the language's specification, not from the grammar.
- A **file** is formatting-only when the canonical forms (below) of both sides are equal.
- A **chunk** of a file with real changes, whose tokens are unchanged but for optional trailing
  commas (the `whitespace_only` hint compares every token), is formatting-only when two hybrids keep the canonical forms: the old file with only
  this chunk applied must canonicalize like the old file, and the new file with only this chunk
  reverted like the new file. Requiring both proves the chunk a pure reformat in the old file and
  beside every other change in the new one; another chunk that opens a string around it breaks
  the second comparison. Both proofs use the same canonical form. A parse error in any of the four
  trees leaves the chunk unproven. Each candidate parses two hybrids about the file's size, and past
  64 MiB of hybrids per file the remaining candidates stay unproven.
- `Unit::formatting_only` carries either proof, `FileChange::formatting_only` the whole-file one.
  Changing the canonical form bumps `ANALYSIS_FORMAT`.
- Unproven chunks keep a token-level diff that highlights what really changed. Nothing is hidden.

#### The canonical form

The canonical form is lossless by default: every byte of the source belongs to exactly one item,
and only items positively classified as trivia are normalized.

1. **Items.** The serializer walks the tree in source order and emits node kinds, field names and
   nesting as today, and for the bytes:
   - a **token**: a leaf whose kind the language's lexical table (below) classifies as an
     identifier, keyword, punctuator or operator, recorded with its exact text;
   - an **opaque literal**: a node of a kind the table lists as literal (strings and their
     interpolations, characters, numbers, regular expressions, template literals, JSX text, TOML
     quoted keys and dates, comments), recorded with its exact bytes, hidden children included,
     but a plain string, recorded by its value (see "Commas and other punctuation");
   - a **prefix**: the bytes before the first item, recorded exactly (a JavaScript or Rust
     hashbang must start at byte 0);
   - a **gap**: the bytes between two adjacent items.
2. **Unclassified means significant.** A leaf kind the table does not classify, and every gap next
   to one, is recorded byte for byte. A gap inside an opaque literal does not exist: it is part of
   the literal. This is what makes hidden grammar content, such as the whitespace inside a TOML
   quoted key, impossible to drop: the quote leaves are not tokens, so the gap between them is
   exact.
3. **Trivia alphabet.** Each language lists the bytes that are whitespace between its tokens. A
   gap is trivia only if it lies between two classified items and holds only bytes from that list;
   any other byte (a vertical tab in JSON, a no-break space in Python) makes it exact.
4. **Line breaks and touching.** A trivia gap records two things. Whether it holds a line break
   (how many and how much horizontal whitespace are never recorded), unless the gap is a **wrap
   site** of the language (below). And whether it is empty, so the two items touch, unless the
   language shows that touching cannot matter there (*separable* gaps, below). Touching is kept
   by default because some languages read touching tokens as one lexeme or forbid them: Rust's
   `1custom` is one suffixed literal to a macro, and TypeScript rejects `1as number`. Gaps next
   to a comment are never wrap sites: a line comment ends at a break, JavaScript's `-->` comment
   must start a line, and Go and JavaScript treat a comment containing a break as a break. Next
   to a comment, whether there is a break and whether there are two or more (a blank line) is
   recorded. The gap before a Go directive comment (`//line`, `/*line`, `//go:`, `//export`,
   `//extern`, `// +build`) is exact, since a directive's place on its line is part of its
   meaning; a cgo preamble's distance to `import "C"` is kept by the comment rule. Python's
   encoding declaration counts only on line 1 or 2, which the exact prefix and the comment rule
   keep.
   After an unclassified item, the rest of the file is exact even when it is empty.
5. **Indentation.** Python records the exact indentation bytes of every logical line (below).
6. **Completeness check.** For each pinned grammar, a test enumerates every terminal kind the
   grammar's `node-types.json` lists and fails unless the lexical table classifies it as token,
   literal, comment, structure or deliberately unclassified. A grammar upgrade that adds a kind
   turns the test red instead of silently normalizing it.
7. **Linear cost.** The context a gap is judged in (the node whose children it separates, the
   enclosing JSX name, the parent kind) is carried down the walk, so no gap looks up through
   its ancestors; a 25,000-term left-deep expression serializes in a fraction of a second.

Separable gaps, where touching is not recorded, are only three classes. The grammars split
sequences that the real lexers merge or reject (Go reads `a<-b` as a receive, JavaScript reads
`<!--` as a comment, Rust rejects `0x1.0` and reserves `foo#bar`), so touching next to other
punctuation is never assumed harmless:

- **A bracket `( ) [ ] { }` on either side.** A bracket is a one-character token in every
  supported language, and no longer token contains one outside a literal, which is opaque, so
  whitespace next to it can neither join it to a neighbour nor split a neighbour. Rust
  (Reference, "Delimiters"): brackets reach a macro as a `Group` without spacing; punctuation
  before a bracket still keeps its touching, since its own `Spacing` reaches the macro. Python
  (Language Reference, "Delimiters"), JavaScript and TypeScript (ECMA-262, "Punctuators"; a
  template's `${` and `}` belong to the opaque template literal) and Go (specification,
  "Operators and punctuation"): brackets are one-character tokens. TOML 1.0.0: whitespace inside
  arrays and inline tables and around a header's key "is ignored"; the `[[` and `]]` of array
  tables are tokens of their own and keep touching.
- **A chain link in Rust, JavaScript and TypeScript:** a `.` (and `?.` in JavaScript and
  TypeScript) right after an identifier, `self`, `Self`, `super`, `crate` or `this`, where
  rustfmt and prettier break chains. An identifier is a maximal token, so a following `.`
  cannot join it. Rust (Reference, "Identifiers", "Reserved prefixes"): the only characters
  that make a touching identifier lex differently are `#`, `"` and `'`, and `proc_macro::Ident`
  carries no spacing. ECMA-262 ("Punctuators", "Names and Keywords"): after an
  `IdentifierName`, `.` is always the punctuator, and `?.` is the `OptionalChainingPunctuator`
  unless a digit follows, which the unchanged tokens show; only a numeric literal followed by
  `.` lexes differently, and literals are excluded. Python and Go do not get it: black wraps
  inside brackets, and gofmt keeps the dot at the end of the line.
- **JSON, every gap** (RFC 8259, section 2): whitespace is insignificant around the structural
  characters, every gap is next to one, and JSON has no comments or operators that touching
  could form.

The cost: spacing normalization next to operators and commas (`f(a,b)` to `f(a, b)`, `x=y+1` to
`x = y + 1`) stays unproven, and so does a `.` after a literal or other punctuation.

#### Per language

Each wrap site carries a one-line justification from the specification; a language or construct
without one stays unproven.

**Rust** (The Rust Reference, "Whitespace" and "Tokens").
- Alphabet: Pattern_White_Space (U+0009–U+000D, U+0020, U+0085, U+200E, U+200F, U+2028,
  U+2029); line break: LF.
- Wrap sites: every gap between two non-comment tokens. *The Reference: "all forms of
  whitespace serve only to separate tokens in the grammar, and have no semantic significance."*
- Touching: whether a punctuation token (any non-delimiter punctuator, with the `'` of lifetimes
  and labels and the `$` of metavariables counted as punctuation) touches the **next token of
  any kind** is recorded everywhere, inside and outside macros. *`proc_macro::Punct::spacing` is
  `Joint` when the next character is punctuation, and attribute macros receive whole items, so
  any punctuation may reach a macro; `stringify!` prints spacing from the same information.*
  The one exception is the closing delimiter of a list that takes an optional trailing comma
  (see "Commas and other punctuation"): no attribute or macro sees that list or its last element,
  and the comma may come or go before it, so `Option<usize>)` and `Option<usize>,\n)` compare
  alike.
  This one rule replaces today's special cases for lifetimes, metavariables, `$x:frag` bindings
  and tuple-index chains. Delimiters `()[]{}` are groups, not punctuation, so `vec![\n1, 2\n]`
  still reflows. rustfmt leaves adjacency alone when it rewraps formatted code, but changes it
  when it normalizes unformatted code (`b+-1` to `b + -1`, `r=&&x` to `r = &&x`); those
  formatting passes stay unproven.
- Literals: strings, raw strings, byte strings, C strings, characters, numbers, comments (doc
  comments included), the hashbang.

**Go** (The Go Programming Language Specification, "Semicolons", "Tokens").
- Alphabet: space, tab, CR, LF; line break: LF.
- Wrap sites:
  - a gap whose preceding token is **not** an identifier, a basic literal, one of the keywords
    `break`, `continue`, `fallthrough`, `return`, or one of `++ -- ) ] }`. *The lexer inserts a
    semicolon after exactly those tokens when a line ends, so a line break anywhere else
    produces the same token stream.* Identifiers are lexical: `nil`, `true`, `false` and `iota`
    are identifiers whatever node kind the grammar gives them, and so trigger insertion;
  - a gap before the `}` closing a block, a struct's field list, an interface, a switch or a
    select. *"A semicolon may be omitted before a closing `}`," so one inserted there changes
    nothing.* A composite literal's `}` is not one of these.

  This keeps breaks after a comma, an opening delimiter or a binary operator and before a block's
  closing brace, and rejects `g(1\n+ 2)`, `func f(x\nint)` and `[]int{1\n}`.
- Touching: recorded except next to a bracket (separable gaps above); a break after an
  identifier inserts a semicolon in Go, so chains get no exception here.
- Literals: interpreted and raw strings and runes, all opaque, and numbers; comments.

**Python** (The Python Language Reference, "Lexical analysis").
- Alphabet: space, tab, form feed; line breaks: LF, CR, CRLF.
- Wrap sites: gaps inside parentheses, brackets and braces. *Implicit line joining: "Expressions
  in parentheses, square brackets or curly braces can be split over more than one physical line
  without using backslashes."* Outside brackets a break is a NEWLINE token and stays recorded;
  blank lines are not (*"A logical line that contains only spaces, tabs, formfeeds and possibly
  a comment, is ignored"*).
- Indentation: the exact leading bytes of every logical line outside brackets. An explicit line
  continuation (a backslash and a line break between tokens) is unclassified, so it and the gaps
  on both sides, the next line's indentation included, are exact.
- Literals: strings of every prefix, with f-string and t-string replacement fields (`f"{x=}"`
  prints its own source text), implicit concatenations element by element, numbers, comments;
  a plain string in an expression compares by its value (see "Commas and other punctuation").

**JavaScript, TypeScript and TSX** (ECMA-262 16th edition, 12.10 "Automatic Semicolon
Insertion"; TypeScript has no specification, so its rules come from the TypeScript 6.0 parser,
`parser.ts`).
- Alphabet: tab, VT, FF, space, U+00A0, U+FEFF, other Zs; line breaks: LF, CR, U+2028, U+2029.
- Wrap sites, and nowhere else (so `interface\nI`, `throw\nx`, `x\nas T` stay recorded):
  - after `(`, `[`, `{`, `,`, `;` — *no restricted production has [no LineTerminator here]
    right after a punctuator, and the token after it is parsed the same way on either line;*
  - before `)`, `]`, `}` — *ASI before a closing punctuator inserts nothing a closing punctuator
    does not already end;*
  - after a binary or assignment operator except `<`, `>`, `!`, `in`, `instanceof`, `as`,
    `satisfies` — *a binary operator needs a right operand, so ASI cannot fire after it; `<` and
    `>` are excluded because TypeScript type arguments make line breaks around them
    significant;*
  - after `=>` — *only the break before `=>` is restricted;*
  - after the spread `...` — *no restricted production follows it;*
  - before `.` and `?.` when the previous token is an identifier, `this`, `super`, `)` or `]` —
    *MemberExpression and OptionalChain have no restriction before the dot, and the dot cannot
    start a statement;*
  - before `?` and `:` of a conditional expression or conditional type, and before `|` and `&`
    of a union or intersection type — *no restriction precedes them in ECMA-262 or in TypeScript
    6.0's parser;*
  - inside a JSX opening or self-closing tag, between its name, attributes and closing `>` or
    `/>` — *JSX attributes are separated by JavaScript whitespace.*
- Touching: recorded except next to a bracket and between an identifier and a following `.`
  or `?.` (separable gaps above); inside JSX element names every gap is exact.
- Literals: strings, template literals with their substitutions, regular expressions, numbers,
  comments (including `<!--` and `-->` HTML-like comments), JSX text, the hashbang; a plain
  string that is a value or a module specifier compares by its value (see "Commas and other
  punctuation").

**JSON** (RFC 8259, section 2).
- Alphabet: space, tab, LF, CR; wrap sites: every gap. *"Insignificant whitespace is allowed
  before or after any of the six structural characters."*
- Literals: strings and numbers; `true`, `false` and `null` are tokens. A comment is not JSON: a
  file with one stays unproven.

**TOML** (TOML 1.0.0).
- Alphabet: space, tab; line breaks: LF, CRLF.
- Wrap sites: only the direct gaps between an array's own children — `[`, its values, its commas
  and `]` — never a gap deeper inside a value. *"Arrays can span
  multiple lines … any number of newlines and comments may precede values, commas, and the
  closing bracket."* Everywhere else a break ends a key/value pair and stays recorded; inline
  tables are single-line in TOML 1.0.

**Markdown** uses the block and inline grammars to identify ordinary paragraphs, including
paragraphs in lists and block quotes. The proof treats a soft line break between prose and an
alphabetic continuation as a single space, as ordinary HTML rendering does. It preserves
other blocks, hard line breaks and inline markup, and the break after a line that marks a block
to a renderer that extends Markdown, such as `[!WARNING]`, `:::danger` or `{% note %}`, which the
grammar reads as prose. Raw HTML can change how whitespace renders,
so a file containing it stays unproven. The proof applies to Markdown files and leaves other
formats such as MDX unproven. [CommonMark soft line breaks](https://spec.commonmark.org/0.31.2/#soft-line-breaks)
- Literals: basic, literal and multi-line strings, quoted keys, bare keys, numbers, booleans,
  dates and times (which can contain a space), comments.

#### Commas and other punctuation

Every syntax token is kept by its text but two: an optional trailing comma, which the
canonical form leaves out, and a plain string literal, which it records by its value. A reflow
that adds or removes such a comma or changes such a string's quotes is then formatting-only where
the language guarantees it changes nothing. A semicolon, a parenthesis or any other comma is a
token like the rest. Each is a decision of the whole-file walk, which has the language, the node
kind, its field, the enclosing context and the original bytes, so every proof that uses the
canonical form decides alike: the whole-file proof, the per-chunk and since-review splice proofs,
and a chunk's cheap check that its kept tokens compare alike (`ParsedFile::kept_items`). The
original bytes stay in the file's tokens for display.

##### Trailing commas

The comma is left out with its field and kind, and the gap across it is judged as if it were not
there: the whitespace on its two sides, joined. That gap ends at the list's closing delimiter,
where whether the tokens touch is not recorded, even after Rust punctuation such as the `>` of
`Option<usize>`. The comma stays in the file's tokens, with the keys its two gaps would have if
it were kept, so the token diff shows it inserted or removed.

A comma is left out only when all of these hold:

- it is an anonymous `,` of a list production in the table below;
- a real last element precedes it, never an opening bracket, another comma (`[a,,]`), a
  comment (`[a, /* c */,]`) or an attribute, so `f(,)`, `[,]` and `{,}` keep theirs;
- the list's own closing delimiter follows it;
- only whitespace sits on either side of it: next to a comment or a Python line continuation it
  stays, in this first pass;
- in Rust, no attribute or macro sees it (below).

| Language | Productions | Exceptions |
|---|---|---|
| Rust | `parameters`, `arguments`, `array_expression`, `field_initializer_list` | after a base (`S { ..s, }` is invalid) |
| JavaScript, TypeScript, TSX | `arguments`, `formal_parameters`, `object`, `array` | after a rest parameter (`function f(...xs,) {}` is invalid); a setter's parameter (`set v(a,)` is invalid); an import's arguments: TypeScript rejects `import("dep",)` as an import type (diagnostic 1005) and accepts it as an expression, where keeping the comma is a conservative choice |
| Python | `argument_list`, `list`, `dictionary` | none: the grammar gives `f(x for x in xs,)`, which is invalid, to the generator, not to an argument list |

Rust (Reference, "Functions", "Call expressions", "Array expressions", "Struct expressions";
the trailing comma is optional in each grammar), ECMA-262 (`Arguments`, `FormalParameters`,
`ObjectLiteral`, `ArrayLiteral`: one comma after the last element is not an elision) and the
Python Language Reference ("Calls", "List displays", "Dictionary displays") make a comma after the
last element of these lists mean nothing. Patterns are other productions (`array_pattern`,
`object_pattern`, `list_pattern`), so a destructuring `[a, ...r,] = x`, which is invalid, keeps
its comma.

Rust observers. An attribute macro or a derive receives its item's tokens, commas included, as
every macro receives its input, so a comma any of them can see stays:

- An outer attribute run binds to its target, the next node among its siblings, past comments
  between the attributes, a macro definition or invocation included, and ends there; a match arm
  and a field initializer hold their own attributes. Any attribute but a bare `#[cfg(...)]`
  makes its target observed, and everything in it: `derive` of any trait (`Clone` may be an
  imported derive macro), `test`, `tokio::main`, `instrument`, `cfg_attr`, whose condition is not
  evaluated, and every unknown attribute. Doc comments are comments, not attributes.
- An attribute on a list's last element sees the separator after it too: rustc hands
  `#[probe] Id::<T>,` to the attribute with the comma, and `>` reads as `Joint` or `Alone` by
  whether a space follows. Such a list keeps its trailing comma and the spacing before its
  closing delimiter; an attribute on an earlier element leaves the list's end alone.
- An inner attribute (`#![...]`) but a bare `cfg` observes its enclosing item or module: the file
  at whose top it stands, or the function, module, `impl` or block whose body holds it.
- Inside an attribute's payload, a macro invocation's token tree and a `macro_rules!` definition,
  both sides of its rules, every comma stays.

##### Quotes

A plain string literal is recorded by what lies between its quotes, in a field of its own kind,
so `'a'` and `"a"` compare alike and neither equals another token. What lies between them is its
value when it is printable ASCII without a quote or a backslash, the same on both sides: no
escape, prefix, triple quote or line break can be in it (ECMA-262, "Static Semantics: SV"; the
Python Language Reference, "String and Bytes literals").

- JavaScript, TypeScript and TSX: a single- or double-quoted string that is an expression whose
  meaning is its value (an argument, an array element, an operand of a binary or conditional
  expression, a returned, assigned or initial value, a default, a property's value, a `case`
  label, an arrow function's body or a subscript), or the source of a static import or export,
  `import type` included. Kept opaque: directive prologues (`"use strict"`), JSX attribute strings
  and text, which take no escapes, strings in type syntax (literal types, `typeof` queries and
  `import("m")` types, and so every string in a dynamic import's arguments too, which read the
  same), property names, regular expressions, and template literals with their substitutions.
- Python: an unprefixed one-line `str` literal that is an operand of an ordinary expression (an
  argument, an element, a dictionary key or value, a subscript, an operand, a returned, assigned
  or default value, or an `assert` message). Kept opaque: every prefix (`u r b f t` and their
  combinations), triple quotes, implicit concatenations, docstrings and any other statement of a
  string alone, annotations, which `from __future__ import annotations` keeps as source text,
  patterns, and anything inside an f-string or t-string, which is part of its opaque literal.

##### In an edit script

Tokens pair by what the proof compares of them, and a pair whose text differs, a string whose
quotes changed, is layout (ADR 6), so a hunk that holds it beside a real edit shows it quiet.
Where the proof refuses either file, both sides compare their tokens by text. A trailing comma
pairs with nothing and stays a change there.

##### Deferred

Kept, deferred to a later pass one production at a time, each with its negative fixtures first:

- Rust: tuples and tuple patterns (`(x,)` is a tuple, `(x)` is not; `let (x,) = v`), field
  declarations, enum variants, `use` lists, generics, closure parameters, match arms.
- Python: tuples (`print((a,))`), subscripts (`a[1,]` is a tuple), sets, signatures and imports.
- Go: its semicolon rules make a trailing comma required before a line break, and a trailing
  comma disambiguates type parameters (`type A[P *C,] int`).
- TypeScript generics: type arguments forbid one (`f<string,>()`, diagnostic 1009), and in TSX,
  `.mts` and `.cts` the comma in `<T,>` decides whether a generic arrow function parses.
- TOML (inline tables allow no trailing comma) and JSON (which allows none).
- JavaScript's and TypeScript's semicolons that automatic semicolon insertion supplies,
  parentheses in any language, and rustfmt's braces around a closure's body (#297). Each has
  concrete false proofs to rule out first: tree-sitter reads `{ let\n x = 1 }`,
  `return /* c */ new\nC()` and, in JavaScript, which it parses with the TSX grammar,
  `let y = f<T>\nx` otherwise than the language does, and
  `(a?.b).c`, `(0, eval)()`, `() => ({})`, Python's `(x,)`, a multi-line `return (3\n+ 4)`, Rust
  macros that see tokens and Rust 2024's temporary scopes at a block's tail change meaning.

#### Coverage

What stays proven. Rows marked *tested* have a test in `syntax/mod.rs`; the others are expectations
from the rules, without measurement on real formatter output.

| Formatter | Reflow | Proven |
|---|---|---|
| rustfmt | Block expansion: `for entry in &entries[..take] { self.apply(entry); }` over three lines | yes, tested |
| rustfmt | Chains broken before `.`, after `)` or an identifier, binary operators wrapped | yes, tested |
| rustfmt | Re-indentation | yes, expected |
| rustfmt | Breaking parameters, arguments, an array or a struct literal vertically when that adds a trailing comma | yes, tested |
| rustfmt | Breaking any other list vertically when that adds a trailing comma, or one an attribute or macro sees | no |
| rustfmt | Breaking a list vertically without a comma change | yes, expected |
| rustfmt | Spacing normalization of unformatted code (`b+-1`, `x=&&y`, `foo(a,b)`) | no: punctuation's spacing reaches macros |
| rustfmt | Import sorting, brace removal in `use`, match arm commas | no |
| prettier | Arguments, parameters, objects, arrays broken vertically when that adds a trailing comma | yes, tested |
| prettier | Chains broken before `.` or `?.`, wraps after binary operators and `=>`, ternaries with leading `?` and `:` | yes, tested |
| prettier | Union types reflowed with a leading `\|` | no: it adds a token |
| prettier | JSX attributes one per line | yes, expected |
| prettier | Quote normalization of strings that are values or module specifiers | yes, tested |
| prettier | Added semicolons or parentheses, quotes of property names and in type syntax, JSX text re-wrapping | no |
| gofmt | Indentation, alignment of fields and trailing comments, block expansion | yes, tested |
| gofmt | Lists broken after commas without a comma change | yes, tested |
| gofmt | `gofmt -s` simplifications, import sorting | no |
| black | Wrapping inside brackets without a comma change, blank lines | yes, tested |
| black, prettier, gofmt | Spacing next to operators and commas (`f(a,b)` to `f(a, b)`, `x=y+1`) | no: touching is kept |
| any | Spacing inside brackets (`f( a )` to `f(a)`) | yes, tested |
| black | Arguments, lists, dictionaries broken vertically when that adds a trailing comma, and the magic trailing comma's expansion of them | yes, tested |
| black | Quote normalization of unprefixed one-line strings in expressions | yes, tested |
| black | A trailing comma in a tuple, subscript, set, signature or import, added parentheses, quotes of docstrings and annotations, numeric literal case | no |
| JSON | Pretty-printing | yes, tested |
| TOML | Arrays reflowed without a comma change | yes, expected |
| TOML | Alignment and spacing around `=` | no: touching is kept |

#### Tests

The tests in `syntax/mod.rs` and `analysis/build.rs` pin the rules:

- `every_terminal_kind_is_classified` holds every pinned grammar's terminal kinds to the lexical
  tables. It is an upgrade alarm: it cannot show that a kind is classified correctly.
- `review_counterexamples_are_not_equivalent` holds every counterexample of the reviews, both
  ways round, and `significant_whitespace_chunks_are_not_proven_beside_real_changes` runs three
  of them through the per-chunk proof.
- `spacing_next_to_punctuation_stays_unproven` pins the coverage given up: comma and operator
  spacing, and a `.` after a literal or `#`; `chains_break_after_an_identifier` pins the chain
  link that stays proven.
- `deep_trees_serialize_in_linear_time` serializes 25,000-term left-deep sums in Rust, TSX and
  Go within a generous bound.
- `common_reflows_stay_equivalent` holds the reflows that must stay proven, among them the
  `for entry in &entries[..take] { self.apply(entry); }` block expansion of the demo.
- `formatter_trailing_commas_are_formatting` holds rustfmt, Prettier and black output that adds a
  trailing comma to each allowed production, and black's magic trailing comma;
  `unobserved_trailing_commas_are_formatting` the commas under a bare `cfg` or a doc comment,
  after a macro an attribute sees and after a C variadic `...`;
  `meaningful_trailing_commas_stay_significant` the negative fixtures of "Commas and other
  punctuation". `a_trailing_comma_reflow_is_proven_beside_a_real_change`,
  `a_trailing_comma_under_an_added_attribute_is_not_proven` and
  `a_trailing_comma_after_an_edited_string_is_proven` run them through the per-chunk proof.
- `formatter_quotes_are_formatting` holds prettier's and black's quotes, and
  `meaningful_quotes_stay_significant` the hazards of "Commas and other punctuation".
  `formatter_quotes_are_proven_beside_a_real_change` runs them through the per-chunk proof, and
  `quotes_beside_an_edit_are_layout` through the edit script.
- The older tests kept their verdicts, except two that flipped to not proven: `a + -b` against
  `a +-b` outside macros (Rust touching), and a re-indented explicit Python continuation (exact
  continuation gaps). The trailing-comma cases kept their verdicts too: each is under an
  attribute or in a production that keeps its commas.

| Round | Counterexample | Rejected by |
|---|---|---|
| 2 | Python `# \` comment, then an over-indented `b()` | indentation of every logical line |
| 2 | `throw` + break + `new Error()` | no wrap site after `throw` |
| 2 | `return`, `break`, `continue`, `yield`, `async`, `=>`, postfix `++` with a break | no wrap site there |
| 2 | Macro `++` against `+ +` | Rust touching |
| 2 | Bare CR, U+2028 and U+2029 as breaks; a break inside a comment | line-break alphabets; comment gaps |
| 3 | TypeScript `interface` + break + `I` | no wrap site after `interface` |
| 3 | Macro `+'a` against `+ 'a` | Rust touching, `'` as punctuation |
| 3 | `#[policy] fn f() { a + -b }` against `a +-b` | Rust touching everywhere |
| 3 | Go `g(1\n+ 2)`, `func f(x\nint)`, `[]int{1\n}` | Go's wrap sites follow semicolon insertion |
| 3 | JSON `{"a":<VT>1}`, Python `x = (1<VT>+ 2)` | whitespace alphabets |
| 3 | TOML `" " = 1` against `"  " = 1`, and single-quoted | quoted keys are opaque |
| 3 | A space before a JavaScript hashbang | exact prefix |
| 3 | `const x = 1;\n--> c` against `const x = 1; --> c` | comment gaps are never wrap sites |
| 4 | `#[probe] fn f(x: u8,)` against `fn f(x: u8)` | an attribute sees its item's commas |
| 4 | `f<string,>()` against `f<string>()`; `<T,>` against `<T>` in TSX | type arguments and parameters keep their commas |
| 4 | A comment in JSON | comments refuse a JSON proof |
| 5 | Rust `probe!(1custom)` against `probe!(1 custom)`, and string, raw-string and char suffixes | touching is kept by default |
| 5 | TypeScript `1as number`, JavaScript `1in obj` against the spaced forms | touching is kept by default |
| 5 | Python `x=1\` at the end of the file, with and without a further line break | exact rest after an unclassified item |
| 5 | Go `//line x:notanumber` at the start of a line against one space before it | exact gap before a directive |
| 6 | Go `a< -b`, `a+ +b`, `a- -b`, `a/ *b` against the touching forms | touching kept next to punctuation |
| 6 | JavaScript `(a< !--b)` against `(a<!--b)` | touching kept next to punctuation |
| 6 | Rust `m!(0x1 .0)` against `m!(0x1.0)`, `m!(foo #bar)` against `m!(foo#bar)` | touching kept next to punctuation |

#### Languages

MVP languages: Rust, Python, JavaScript, TypeScript and TSX, Go, JSON and TOML, on the
romnn/tree-sitter runtime
([ADR 3](adr/0003-tree-house-highlights-a-curated-set-and-bat-the-rest.md)) and the crates.io
releases of the grammars. Like Zed, JavaScript is parsed with the TSX grammar. Every language
above has a justified wrap-site list, so none is dropped;
TypeScript's list rests on its parser rather than a specification and is the first to drop if
review finds a construct it cannot justify. Unsupported languages and parse errors are never
formatting-only; lines whose only difference is whitespace may be dimmed there, but they stay
visible and unreviewed.

### Approving reformatting automatically

A unit whose change is proven formatting-only, and that no mark on its chain decides, counts as
approved without a mark: `RevisionView::standing` derives a `Standing` (open, approved
automatically, reviewed with a verdict, or changed since reviewed) from the unit's state, its
proof and the view's `ReviewPolicy`. Counts gain `auto_approved`, and progress, folding,
next-open navigation, the tree's glyphs, walkthrough progress and `cr show --unreviewed` all read
the standing, so every front end and `cr` agree.

The policy is explicit, never an engine default. `ReviewPolicy` has no `Default`; a front end
that approves automatically builds its views with `History::view_under` (or
`current_view_under`) and its policy, while `History::view` and `current_view` decide by marks
alone (`ReviewPolicy::MARKS_ONLY`). An embedder that never opted in therefore counts every unmarked unit as open, matching the badges it draws from `UnitState`.
The apps and `cr` opt in by default and share one setting,
`[review] auto_approve_formatting` in `$XDG_CONFIG_HOME/code-review/config.toml`
(`review_core::store::default_config_file`, or `CODE_REVIEW_CONFIG`): the apps read the whole
file and offer the setting in the settings list, which saves it there; `cr` reads only the
`[review]` section and ignores the rest. `cr --no-auto-approve` turns it off whatever the file
says; a file `cr` cannot read decides by marks alone, with a warning.

This keeps the overriding safety rule:

- Nothing is written on the reviewer's behalf: the event log holds only the reviewer's own
  marks, and `cr export` lists only those.
- It is decided again for every revision from that revision's proof, never carried as a mark,
  so a unit that stops being formatting-only in a later revision needs review.
- Any mark on the unit's chain decides instead: a flag keeps it flagged, an `unseen` mark (`u`,
  or Space on an automatically approved hunk) makes it need review, and a change since a review
  shows that change. Only a unit with no mark at all is approved automatically.
- A change since a review that is only formatting counts as reviewed with that review's verdict,
  a flag still flagged, and its hunk shows whole with `reformatted since revision N`. Its link is
  `reformatted`: everything an unchanged link asks for, placement included, but for the head
  lines, which the same two-way splice proof shows the same as reviewed but for formatting, each
  head with the other's
  lines put in keeping its canonical form; in Markdown, a soft break moved to before an opening
  parenthesis is formatting there too. A split's part needs the same proof of its own lines. Such
  links make the unit eligible, and a proof between the revision the reviewer marked and the
  current one decides, with the same base file and the same two-way proof: what lies around a
  change can make its formatting matter, as fences restored to match the target or a rebase onto
  a base that changed the file can, with no change to show it, so a proof across the last link
  alone proves nothing about what was reviewed. The unit stays changed since reviewed, with the
  comparison `cr show` prints, so marks alone still show the change; any real edit or partial
  approval since the review leaves it needing review.
- The proof is the same conservative one that labels the unit `reformatted only`;
  unsupported languages, parse errors and unproven whitespace changes (`whitespace changed ·
  not proven equivalent`) are never approved automatically.
- Rewraps of comments are a second, opt-in level, `[review] auto_approve_comment_rewraps`,
  off by default and counting only with `auto_approve_formatting`, since moving a line break can
  change what a reader takes from a comment. A unit's `Proof` is `formatting`, `rewrap` or
  `unproven`: `rewrap` when the strict proof fails and the same two-way splice holds under a
  canonical form that compares a group of comments as prose. A group is comments on consecutive
  lines, each alone on its line: line comments with one marker, or one block comment whose lines
  after the first share one exact prefix. It is prose when every line is blank or opens with a
  plain word, names no directive (`noqa`, `nolint`, `istanbul`, …), has no `<` and ends in no
  hard break; then only where its paragraphs' lines break may move, every other byte kept, the
  marker and prefix included. Any other comment compares exactly, as do Python's first two lines,
  Go comments in or right before an import (cgo's preamble), and in Go whether a paragraph is one
  line (a heading). The proof runs only on chunks whose text, whitespace and the characters
  `/ # * !` left out, is the same, from a budget of its own. There is no whole-file rewrap.
  Since review, a one-to-one link may be `reformatted` on a rewrap, but splits stay strict,
  since a piece carries its mark whatever the policy; the proof against the reviewed revision
  decides the level. Its hunk says `comments rewrapped ·
  auto-approved`, or `comments rewrapped since revision N`. It is off by default because it
  cannot be sound: any tool that reads a comment's lines can tell a rewrap apart, and no rule
  over comment text can know every such tool. Known cases: a derive that copies a doc comment's
  line breaks (clap's `verbatim_doc_comment`), a macro matching doc attributes by count,
  `line!()` and directives that count lines (`c8 ignore next N`), line-length and
  commented-out-code lints, a pragma or inline tag that spans lines (`@jsx`, JSDoc's
  `{@link target label}`), a doc renderer's reading of a margin or indentation (Go's code
  blocks), and Go's line-anchored markers (`// Output:` in examples, `// Code generated … DO NOT
  EDIT.`).
- How a rewrap shows does not depend on the level. A chunk that holds one paragraph of such a
  group of line comments on each side, the group's text read as Markdown, with the same line
  endings, marker and margin on every line, compares the two word by word, so a word that only
  moved across a line break is no change: the comment reads once in its new wrapping, with only
  its changed words marked, signed `~`, never the quiet `≈` of proven formatting
  ([ADR 6](adr/0006-a-hunk-shows-its-code-once-with-the-tokens-that-changed.md)). A Markdown
  paragraph outside a list or a quote, rewrapped with words changed, reads once the same way,
  its soft breaks layout by the Markdown proof's rule. Block comments, Go's comments, whose
  directives tools read line by line, and doc comments inside a Rust macro, which reads them
  line by line, keep their lines and show both versions.
- It shows apart from a human approval: the hunk's header says `(reformatted only ·
  auto-approved)`, its `✓` is quieter, each of its rows shows `A` beside its bar, and the hunks
  bar fills their share in a quieter tone of its fill, so a complete bar still reads full. Reopening such a unit takes
  its `A` away; its lines keep the `≈` the proof gives them, which says what kind of change
  they are, never that they are approved.

### Move detection

Moves are a presentation over review units, not units of their own:

- Across all files of a revision, removed and added lines are matched by content in whole
  blocks, at least 3 removed lines and 20 tokens, four in five lines equal. A plain move has
  exact text, or differs only in formatting by the same proof as a formatting-only chunk: the
  source block written into the target file in place of the target block leaves the target
  file's syntax tree unchanged, and the target block written into the source file leaves that
  one's, both files in one language the proof supports. So a
  block re-indented as it moves into or out of a module, or with lines a formatter wrapped anew
  at its new depth, is a plain move in Rust, while a Python function moved into a class, which
  becomes a method there, changes a tree and keeps its edits. Whitespace-trimmed matching
  otherwise only *proposes* a moved with edits pairing, whose differences, including indentation,
  stay visible. The moves' proofs share a parse budget per revision.
- Every move, plain or with edits, pairs a witness: a line of code whose trimmed text occurs
  exactly once in the eligible blobs of each tree (ADR 6). Within those blobs a block that pairs
  one exists once in each tree, so it has no copy, surviving origin, second destination or second
  source, whatever else detection found; its other lines ride with it. A block with no line of its
  own is no move: code moved to two places or from two, or that a file the change leaves alone
  also holds in any indentation, shows removed and added, with copy notes.
- A candidate block is one span of removed lines and one of added lines with ordered runs of
  trimmed-equal lines inside them. One maximal run is seeded through each witness, then every
  run within 16 lines of a run found. A block bridges runs across gaps of at most 16 lines on
  either side, so a list moved with an entry inserted into it is one move with edits, the entry
  shown once as new; where two runs overlap at their edges the later gives up its first lines. A
  block is one candidate per core, its spans without brackets and blank lines at their ends: a
  bounded dynamic program finds the qualifying chain that pairs a witness and the most code.
  Only a finished block must meet the thresholds.
- Blocks are chosen together, not one at a time: the selection is the set of whole blocks with
  disjoint cores that pairs the most lines of code, the gap lines inside a block pairing none,
  so a weak bridge never beats a strong exact block; fewer blocks, then more paired lines, then
  the first found win a tie, and how far code moved does not count. Each conflict component is
  searched exactly, with at most 16 blocks and a million search states per revision; a component
  past them keeps its code removed and added, with no greedy fallback, and a revision whose
  candidates outgrow their bounds shows no moves. No fold rests on the search being complete.
- The base tree is the evidence, read whole when there are witnesses or copy origins to look
  for: every blob within the 8 MiB cap on diffed blobs, by the sizes `git ls-tree -l` lists
  before any content is read, and of those every one without a NUL byte in its first 8000 bytes,
  whatever its path, never through the reviewed tree's attributes. The lines that may be
  witnesses are counted there by trimmed text, decoded line by line. Only those counted once
  in the base need counting in the head blob of every changed entry. If git cannot read the
  tree, the revision shows no moves and no copies.
- A run of added lines that no move brings in and that may not have stayed, of at least 3 lines
  and 20 tokens, whose exact text, line endings included, the eligible base blobs hold once,
  notes "copied from `path:lines`" when the origin has a UTF-8 path. The note appears above its
  lines in both front ends and in `cr show`. A copy carries no review state and has no ID; its
  lines stay code to review. A block moved to two places notes the same origin at both.
- A move's ID is bound to its evidence (see "Concepts"), so an ID printed before an analysis is
  computed again marks another block only if that block's digest shares the ID's 48-bit prefix.
- Code that may have stayed where it was is never part of a move. A file's chunks fall into
  regions, separated by unchanged lines of code (a letter or digit) whose text occurs once in
  each version, so each marks one place; blank lines, brackets and repeated lines such as Ruby's
  `end` mark none. Within a region, a line of code whose trimmed text is both removed and added
  may be the same line, re-indented or rewrapped where it stands. Such lines are set aside
  before matching: no move starts on one, runs through one or bridges across one on either
  side, and no copy elsewhere claims one, however long. Fields re-indented by a call newly
  wrapped around them, or a function that ends up inside or outside a module because only the
  module's closing brace and blank lines moved past it, are edits shown where they stand. So is
  a chunk the syntax proof shows only reformatted. Blank lines and brackets are never set
  aside, so setting lines aside never splits a move; a blank line the line diff keeps as
  unchanged context still separates two chunks, and a move lies within one chunk on each side.
- A unit folds as moved only when one plain move covers all of its changed lines, the same
  rule acknowledging a move marks it by.
- **Moved**: both sides equal after normalization. Shown as one collapsed line, "moved from
  `old.rs:120-160`" at the destination and "moved to `new.rs:40-80`" at the source. Acknowledging
  it marks only the units the move covers completely, on both sides; a unit with changes outside
  the move stays unreviewed until those are reviewed too.
- **Moved with edits**: at least 80 % of the lines equal. Shown expanded by default with its
  edits between the two blocks; never part of a noise category.
- In the file view, which shows every line, moved code shows at both ends under its note rather
  than folded into it, on a background of the theme's move color, so it reads as moved rather
  than removed or added: where the lines left, and where they arrived the lines the move kept,
  with a move's edits marked inside the block. A move within one file names only its lines, as
  "moved to lines 40–48 of this file".
- A move's edits show as a hunk's do (ADR 6). The engine keeps for each move with edits its edit
  script between the source and the target lines, with tokens and gap keys from the base file
  the lines leave and the head file they enter, each in the language of its own path, so a gap
  is layout only where both files' rules show it means nothing. Unified, each line shows once
  where nothing that changed would hide, numbered where it arrived, the words it inserted marked
  and short deletions shown deleted where they stood; other lines show old above new, each
  marking only the words that differ from the line it pairs with by similarity. A Rust block
  moved, re-indented and with a few words changed shows each line once with only those words
  marked; a Python function moved into a class keeps the indentation it gained marked on every
  line, as Python reads it. Side by side shows the source's lines on the left, numbered in the
  base, and the target's on the right, each beside the line it pairs with, the kept ones in the
  move's color. A move that only re-indented its code, every line by the same amount, says how
  far in both notes, as "moved to lines 17–22 of this file, re-indented 4 deeper". Where the
  engine proves the re-indent is formatting, the move is plain and shows no edits at all. The
  script never makes a move plain; detection, coverage and move IDs do not depend on it.
- Any part of a unit not covered by a move stays visible as an ordinary change.

### Noise classification

Generated and vendored files are collapsed by default: `linguist-generated` or `-diff` in
`.gitattributes`, known lockfiles (`Cargo.lock`, `package-lock.json`, `pnpm-lock.yaml`,
`yarn.lock`, `go.sum`, `poetry.lock`, `uv.lock`), snapshots (`*.snap`), and files whose first lines
carry `@generated` or `DO NOT EDIT`. In the apps each change of one is a rule naming the lines it
hides, such as `L14 · snapshot · 1 added line hidden`, which Enter expands in place. A
`Cargo.lock` alone reads as its packages' changes, one quiet row each,
`serde 1.0.216 → 1.0.217`, `+ foo 0.3.1`, `− bar 2.0.0` or `serde 1.0.217 · checksum changed`,
paired by name and source, then how many hunks change it outside these packages, in place of its
text in either view. Enter on a row shows its text, and the review keys mark the whole file
([ADR 17](adr/0017-a-data-files-changes-show-by-path.md)). Collapsed units still need a mark; the
UI offers one action to mark a whole category, and every category stays visible as a count.

### Carrying state across revisions

Review state never moves by content hash alone. The engine computes a correspondence between
each revision and its predecessor. In a checkout review this is the last recording of the same
branch when one exists. Otherwise it is the last revision recorded.

1. **Map files**: renames between the two heads and between the two bases, from
   `git diff-tree -M`. A rename is ambiguous when another file has equal similarity for the same
   source or destination; units in ambiguously mapped files have no unchanged correspondence.
2. **Map positions**: line maps from a line diff of each file's old head against its new head, and
   old base against new base. A line diff picks one alignment among equally good ones, so a
   position is trusted only when the unit is distinguishable: its change appears once in the file
   on both revisions, or its surrounding context lines match too.
3. **Candidates**: a unit of the newer revision corresponds to a unit of the older one when the
   older unit's position maps onto it, on the head side for added lines and on the base side for
   removed lines. A deletion-only chunk maps through its insertion point. An insertion point
   lands in a chunk only strictly inside its lines: the neighbors of an insertion or deletion
   in the same hunk end or start at its insertion point, and touching one proves no overlap.
4. **Identical files**: a file whose base entry and head entry (path, mode and object ID) are the
   same on both revisions has the same diff on both, so each of its units corresponds, unchanged,
   to the unit with equal evidence. This keeps even indistinguishable repeated edits reviewed when
   the captured tree is committed, or when a rebase touches only other files.
5. **Confirm**: otherwise the correspondence is **unchanged** only when all of these hold:
   - the file's base entry is the same on both revisions, absent on both counts as the same,
     or an edited base file keeps its path and mode and the chunk's base footprint with its
     context maps exactly with a line that occurs only once in each base;
   - the file's head mode is the same on both revisions, so a chunk carries through a head-side
     rename of a file with a base; for a file absent from both bases the whole head entry must be
     the same, path included, so an added file never carries through a head-side rename, which
     has no rename unit to review the new path: it stays open and names the reviewed file whose
     contents and mode it has;
   - both sides of the change are equal (exactly in the MVP; formatting normalization waits for
     the per-chunk proof), and so are its context lines;
   - both footprints map exactly on the head and the base side, and the unit is distinguishable.
     For an insertion, the nearest unique base anchors must bound an uninterrupted line map.
     A complete JSON array element at a shared insertion point may instead map to either edge
     if that edge's context and the parent array map with unique anchors and the element has
     a unique line in the heads. So may whole items of an unordered Markdown list, plain
     paragraphs whose links name their targets inline, with no image or HTML, where the context
     may differ on the side of upstream's lines: the other side stays, anchored or at the file's
     end, the list started before the items, and it and the headings it stands under map; a
     document with a Setext heading, which does not enclose its section, proves nothing.
     For both cases in which the base entry changed, the head path and mode must also agree.
   - in a language with a syntax tree, the head lines are **placed alike**, and so are the base
     lines where the base entry changed (see "Placement" below).

   It is **changed** when the change differs and its head lines are placed alike. An equal change
   whose position or surroundings are not trusted, and any change not placed alike, is reviewed
   again whole. A file unit is unchanged only when its file's base entry is the
   same on both revisions and so are its head path and mode. A rename, a mode change or an empty
   file does not assert the head content, which the chunks review; a unit that does (binary,
   symlink, submodule and the like), or one of a file absent from both bases, needs the whole
   head entry the same.
6. **Ambiguity reopens**: a unit with several candidate predecessors (merges), a predecessor with
   several candidate successors (splits), or no positional candidate at all has no unchanged
   correspondence. Content equality without positional correspondence, such as an identical edit
   appearing elsewhere in the file, never carries a mark. One split carries: a formatter's edit
   inside a re-indent, which code alignment shows as a run of re-indented lines of its own,
   cuts it into pieces. When the head's context around the re-indent, mapped exactly, still
   adjoins its first and last successor, and the head lines from the first to the last are its
   own with nothing but formatting changed, by the formatting proof, each successor that is the
   same change of a run of the same base lines, its head lines the older head's at the same
   place in the change and its change distinguishable as a whole unit's must be, is a
   **piece** of the older unit, its head lines placed alike. It inherits the older unit's review state, but it is not the
   whole unit, so no delta or note follows it, and the reformatted lines need review.
   Lines inserted inside the re-indent reopen it, as they can put its lines in another scope,
   unless they are blank lines, which the formatting proof counts as formatting.

Correspondences chain across revisions, so each unit knows its **last reviewed predecessor**: the
nearest earlier unit in its chain with a mark, even if intermediate revisions were never reviewed.
A unit then is:

- **reviewed** when every link back to that marked predecessor is unchanged, or a piece of the
  unit before it, and no explicit `unseen` mark lies on the chain;
- **changed since reviewed** otherwise. When the file's base and the chunk's base lines are the
  same as reviewed and every link back is one-to-one and trusted, it shows what changed on top of
  the reviewed change, as lazygit shows unstaged changes on top of staged ones: the reviewed
  lines against the current head's, each run of lines that differ a hunk of its own, as a new
  change shows, and the lines the same as reviewed as context. Otherwise,
  such as when the target branch moved, it shows the whole current change and says why
  ([ADR 9](adr/0009-a-hunk-changed-since-it-was-reviewed-shows-what-changed-on-top-of-it.md));
  one only reformatted since may count as reviewed instead (see "Approving reformatting
  automatically");
- **new** when it has no marked predecessor.

Each such run is approved on its own
([ADR 10](adr/0010-each-change-since-a-review-is-approved-on-its-own.md)). The reviewed lines
are the unit's **effective baseline**: the head lines a whole `seen` or `accepted` mark approved,
or the text a **partial approval** left. Approving a run replaces exactly its reviewed bytes in
the baseline with its current ones and records the result as a `partial_approval` event on the
unit, with its evidence; when the result is the whole current change, it records an ordinary
`accepted` mark instead. Review actions on a unit apply in log order and the latest wins, so a
whole mark replaces a partial approval and `unseen` cuts inheritance as always. A partially
approved unit stays changed since reviewed and counts as one changed unit. An unchanged link
carries it with what is still open; a changed link compares the new head with the baseline under
the same checks as above, and a head that becomes equal to the baseline shows whole as the same
code reopened, since only a mark approves a unit. An approval names the run as the reviewer saw
it: `Review::approve_run` derives the unit's comparison again under the lock and approves the
run only while that comparison still has it, the same current lines at the same place replacing
the same reviewed lines.

Notes follow the same chains. A note whose chain ends, or splits ambiguously, attaches to the file
and is flagged as outdated, keeping its original revision and text as provenance. It shows at the
top of the file's diff, and in the overview, `cr show` and `cr export` with the unit it was written
on, also once the file has no changes left.

The history is derived by applying the log's records in log order. A review keeps the history it
last read and reads only the records appended since, applying them to it and deriving review state
again from the earliest revision they add or mark; everything before stays shared with the history
read before, which never changes once read. The same reducer derives a history from the start, so
the two are always the same.

#### Placement

Text inside or next to a unit travels with it: its lines, its three lines of context and its
footprint all map exactly when the code moves into another function together with its context.
So a link that would carry a mark, show a delta or count as reformatted (`unchanged`, `piece`,
`reformatted` and `changed`) also needs evidence from the syntax outside the unit's lines that it
stands where it stood: its head lines in the two heads, and for an unchanged link whose base file
changed its base lines in the two bases, are **placed alike**. Otherwise a one-to-one link is
`untrusted` and a piece `ambiguous`, and the unit shows whole. Placement is checked last, only
under the current rules, and skipped where nothing can have moved or nothing can be parsed:
identical files, a side whose two versions are the same object, file units, and files without a
language, which keep the rule of the text.

A range of lines in a tree without parse errors has a **placement key**
(`review-core/src/syntax/placement.rs`). Its **partial nodes** are the nodes that overlap it
without lying inside it: every construct around it, and every construct that starts or ends in
it. The key records them in pre-order, each with:

- its kind and its field in its parent;
- its **own syntax**: each child outside the range, whole, leaves by their exact text and
  without whitespace, but for comments and the children the omission table leaves out, there and
  in every own child;
- where its first token stands under the line map between the two versions: on a kept line, the
  line's image and the token's column; in a changed region, the region's index. A region tells
  nodes apart only when no other child of the same parent starts in it with the same kind and a
  first child of the same kind, in either version; else the range has no key. A node whose first
  token is inside the range, or starts an item the table leaves out, such as the first statement
  of a Python block, has no place, and neither has the root; punctuation such as a block's `{`
  places its node. Anchoring only the items the table leaves out was not enough: two `[[job]]`
  tables, or two callbacks among a call's arguments, are compared without their contents, so
  only where they start tells them apart.

An insertion point has the keys of the line above it and the line below it, where the file has
them. Two ranges are placed alike when their keys are equal. So whitespace, a wrapped header,
which starts in one changed region on both sides, a trailing comma and an edit to another
statement of the block change no key, while a renamed function, a changed guard or a new wrapper
around the code does.

The **omission table** leaves out only children that stand beside the reviewed code without
enclosing or naming it; every other child outside the range is own syntax, so a missing entry
only reopens more. `Items` leaves out a node's unfielded children, but for the kinds named, and
its anonymous unfielded leaves, which are punctuation; `Field` leaves out its children in one
field; `Commas` leaves out its `,` leaves.

| Language | Items | Field | Commas |
| --- | --- | --- | --- |
| Rust | `source_file`, `block` (but `label`), `declaration_list`, `field_declaration_list`, `enum_variant_list`, `match_block`, `use_list`, `field_initializer_list` | | `parameters`, `arguments`, `match_arm` |
| Python | `module`, `block`, `dictionary`, `list` | | `parameters`, `argument_list` |
| JavaScript, TypeScript, TSX | `program`, `statement_block`, `class_body`, `switch_body`, `object`, `array`, `object_type`, `interface_body`; in the TSX grammar `jsx_element` | `switch_case` and `switch_default` `body`; in the TSX grammar `jsx_opening_element` and `jsx_self_closing_element` `attribute` | `formal_parameters`, `arguments` |
| Go | `source_file`, `statement_list`, `expression_switch_statement`, `type_switch_statement`, `select_statement`, `field_declaration_list`, `literal_value`, `import_spec_list` | | `parameter_list`, `argument_list` |
| JSON | `document`, `object`, `array` | | |
| TOML | `document` (but `table`, `table_array_element`), `table` and `table_array_element` (but `bare_key`, `dotted_key`, `quoted_key`), `array`, `inline_table` | | |
| Markdown | `document`, `section` (but `atx_heading`), `list` | | |

Each entry has a fixture that is placed alike with it and not without it, so the pinned grammar
has the shape the entry relies on, and each kind an `Items` entry keeps has one placed alike only
without it. A TOML unit's key holds the header of every table in the file, so moving a `[[job]]`
header above a `[job.config]` changes it, and adding or renaming any table header reopens the
file's table units.

**No evidence fails closed.** A Markdown document with a Setext heading, which does not enclose
its section, two languages, a side only one revision has, or a budget that cannot pay give no
key, and the link does not carry. A parse error gives no key through a construct with a child
the parser made up that starts before the range ends, since what it made up may hide a construct
opened around the range, such as a function header half written above the unit or a string left
open in its block. An error inside another statement or function, or after the range, leaves
the key alone, so an agent's edit in progress elsewhere in a file keeps its marks on screen and
in a revision recorded meanwhile. The revision where the file parses again is proven against
the tree the error left, so a move that tree hid reopens there.

**Bounds.** Keys pay from a budget of their own, as large as the per-chunk proofs': each parse
pays its text's length, and each step of a key's walk and each byte of text it records one unit.
The size of every node a tree may hold must fit in the budget before the tree is built, is
taken only with the tree, and comes back when the tree is dropped, so the budget bounds the
trees held as well as the work done: a six-megabyte JSON array fails closed instead of being
copied node by node. The two trees of a file pair are built together and held both or neither,
so a newer tree that fails gives the older tree's nodes back.
A tree is flattened once, breadth first, so a key finds the children that overlap its range by
binary search and a file of 5,000 items costs one pass; the walks are iterative. Only the two
versions of one file pair per side are kept, at most four trees, since links come in unit order;
a pair is dropped before the next is built, and line starts are built once per text.

**Remaining holes**, accepted and documented:

- Sibling order and sibling control flow are out of scope: blocks reordered, a statement such as
  a `return` inserted above, a JSX spread or Python splat moved past a reviewed property, an
  earlier match arm, `case` or Go `fallthrough`, an outer attribute or decorator the grammar
  makes a sibling, an import, and a move between two blocks that read the same when the line map
  aligns the opening line with the moved code, which then reads as statements inserted above it.
- Owners inside a changed unit
  ([#257](https://github.com/romnn/code-review/issues/257)): the gate on a changed link sees only
  the syntax outside the unit, so code extracted within one changed unit, such as an approved new
  file, can still show as a delta.
- A block used as a Rust `if` guard is compared without its items, since `block` leaves them
  out, so a changed call in the guard does not reopen the code it runs.
- An interpolated string is compared as text, so code moved between two of its interpolations,
  such as a list passed from one call in an f-string to another, keeps its mark.
- Two constructs of one kind rewritten so that each changed region holds one opener can be paired
  wrongly: a block opened above an unchanged line in one version and below it in the other.
- Languages without a syntax tree keep the rule of the text.
- A wrong table entry is the one unsafe polarity; each has a fixture.

Accepted needless reopens: an edit to an unbraced `else` statement in JavaScript, a renamed
function beside an unrelated deletion's insertion point, a TOML table header edit, two sibling
items of one shape, such as two guards, reformatted in one changed region, a formatter moving a
function's `{` onto its header across a comment, as Prettier and Biome do, a renamed function or
changed guard reopening its body, an attribute edit on an enclosing JSX element, and an edit in
the same macro token tree.

### Walkthroughs

A walkthrough is JSON written for one revision:

```json
{
  "version": 1,
  "review": "github.com/owner/repo#123",
  "revision": 3,
  "title": "Add token-based move detection",
  "steps": [
    {
      "title": "New tokenizer",
      "why": "Everything else builds on the token stream",
      "units": ["u3-0007", "u3-0012"]
    }
  ]
}
```

- Unit IDs are revision-local. Import rejects a walkthrough whose review or revision does not match,
  and unknown or duplicate IDs.
- For every revision displayed, the engine derives a fresh partition: each current unit sits in
  exactly one step. Units inherit the step of their corresponding predecessor; stale references are
  dropped with a warning; units without a predecessor in the walkthrough go to a "New since
  walkthrough" step; formatting-only, moved and noise units left unassigned go to a "Noise" step,
  and any other unassigned unit to "Other changes" with a warning.
- Each step renders only its own units; a neighboring unit of another step appears as context, not
  as part of the step.
- `cr walkthrough prompt` prints a prompt with a compact unit catalog (ID, path, line range, short
  excerpt) for an agent to answer; `cr walkthrough import` validates and stores the result.
- Without an imported walkthrough, a deterministic default orders files by directory, puts tests
  after the code they test, and puts noise last.

### Storage

Per review, under `$XDG_DATA_HOME/code-review/reviews/<review-key>/`:

- `events.jsonl`: an append-only event log of revisions observed, marks, partial approvals, notes
  and walkthrough imports.
- `analysis/<base>-<head>.json`: the analysis of a revision (units, evidence, classifications,
  moves), content-addressed by its snapshot IDs, written atomically (temporary file and rename) and
  recomputable from git, with a digest of itself; and `<base>-<head>--<base>-<head>.json`, the
  correspondence between a revision and its predecessor, which records the digests of the two
  analyses whose units it links and is used only with those.
- `review.lock`: serializes state transitions (held exclusively) and log reads (held shared).
- `synced.json`: when the review last read its target's state and which revision was current
  then, written atomically by every successful refresh (`Review::synced`). Like the view state
  it is not review state: no lock, never in the event log, and the last writer of two
  concurrent refreshes wins, either being a true sync time. Writing it is best-effort: a
  refresh that recorded its revision succeeds even when the record cannot be stored, and
  `Recorded::sync_error` says why.
- `archive/`: the review's archive, a bare git repository with every snapshot the review recorded
  or shows and all they reach, the recorded ones pinned by `refs/snap/<id>`, the
  private directories captures, probes, fetches and compactions run in under `scratch/`,
  `compacted`, once a compaction of it finished, and `cutover`, once it holds every snapshot
  the log records.
- `view/<front-end>.json`: each front end's own view state, through `Review::view_state` and
  `Review::save_view_state`, such as the folded folders. review-gui and review-tui share theirs
  under the name `review-lite`, review-gui's name when it first stored them, so folds made in
  one app show in the other and folds saved before the rename keep loading. It is how the review
  was last shown, not review state: written atomically without the lock, never in the event log,
  and a front end that cannot read it starts afresh.

The review of a checkout is keyed by its working tree and its clone,
`<working tree>:WORKTREE@<clone>`. The clone's identity is a random id that
`clones/<digest>.json` in the data directory binds to the resolved path of the clone's common git
directory for good: every worktree of a clone shares it, and nothing replaces it, not a reboot or
remount that renumbers the device, not a build of cr that reads the directory's creation time
otherwise, and not a clone made anew or restored at the path, which continues the review and
carries marks only along correspondences. Bindings are made one at a time, so of two first opens
the second adopts the first's. Earlier versions also kept the directory's device, inode and
creation time in the binding and bound a new id when they changed; this version leaves them
out, so an earlier one fails to read the binding and refuses the checkout. The
review stores the identity as its target, and a running app checks it on every capture, save and
use of trust, finding the checkout's common git directory anew each time, so a running app
stops, and its language servers with it, once the worktree path belongs to another clone's
worktree or a clone made anew took the place of the one it opened on; opened again, a clone
made anew continues the review.
Trust stays with the directory: a grant records the inode and creation time of the common git
directory the review was opened on, read with `statx` on Linux in every build, and holds only
while that directory is there, so a clone made anew at the path waits for a grant of its own.

Every base and head the log records is in the archive, which every open checks under
`review.lock` by asking the archive for each one's commit (`git cat-file --batch-check`),
importing any it lacks from the reviewed repository and verifying it whole, and by listing its
pins, pinning any snapshot that has none; a snapshot whose commit is there but not all it reaches
is copied whole again. A review an earlier version kept, with its snapshots
pinned under `refs/code-review/<key>/snap/` in the reviewed repository and the clone's identity in
its `refs/code-review/clone-id`, so moves into its archive on its first open, while those refs
still pin them, and a revision such a version still running records later moves on the next open.
The first move counts only once a replay of the log from the archive alone, with no cache,
derives exactly the history the reviewed repository does with the review's cache, the one the
reviewer saw; then `cutover` is written, after the archive's objects, packs and refs reached the
disk. Until then the log, an unfinished record at its end included, and the reviewed repository
stay as they were and the next open tries again; keys, revision numbers, events and evidence
digests never change. The first binding of a path, one never bound before, keeps the identity
of the clone's ref when a review of a checkout with it is stored, that review's checkout is still
a worktree of this very clone, resolved read-only, and no binding holds the id yet, so a copy of
the clone never takes it, whichever is opened first and wherever its worktree is; opening that review by its key binds it as opening the
checkout does. The old refs and session files stay in the reviewed repository until the reviewer
removes them, and windows of older versions are closed when upgrading: a window of this version
fails on a revision an older one records meanwhile until it is opened again.

A revision event of a working-tree capture also records the checked-out branch, the commit
`HEAD` was at and the number of the branch's pull request, when available. Checkout reviews use
the recorded branch to resume its review state. They record separate revisions for different
branches at the same snapshot pair.

Rules:

- **State transitions are serialized as a whole.** Recording a revision takes `review.lock`,
  rereads the log, compares the snapshot pair with the current revision's, pins both snapshots
  in the archive, appends the event with the next number, and only then releases the lock; it
  publishes the analysis to the cache after.
  The appended event is the commit point: a revision number exists only once its event is in the log, so a crash before
  that leaves nothing but idempotent pins, which stay until the review goes.
  Recording what a target resolves to now (`Review::refresh`) records it only while the log
  still ends at the revision it ended at before the target was read; otherwise it reads the
  target again, so an older observation is never recorded after a newer one.
  Background work carries the snapshot IDs it was started for, so a stale result can never replace
  a newer one.
- **Appends are complete or absent.** A writer holds the lock across `write_all` of one
  newline-terminated record and `sync_data` before reporting success. On opening the log under the
  lock, a trailing record without a newline (a writer that died) is truncated, because it was never
  acknowledged.
- **Readers tail safely.** A reader holds a shared lock on `review.lock` for each poll, so it never
  reads while a writer truncates or appends: a read racing recovery could otherwise stitch a dead
  writer's partial record to the record that replaces it. A reader advances its offset only past
  complete records and never keeps the bytes of an incomplete trailing line: it rereads from its
  last complete-record boundary every time, because recovery may truncate that tail and another
  writer may append a different record at the same offset. A corrupt record in the interior of the
  log is a hard error, never skipped. A reader that keeps its place reads on only while the log is
  the one it read, as far as it cheaply tells: not gone or shorter, the same file where the
  platform tells files apart, and the same last 64 bytes it read.
- **Another log in the review's place ends the review.** Replacing the log while a window is
  open, such as restoring a backup, is outside the contract, and a supported restore happens with
  the review closed. A writer appends a mark, an approval or a note, and the capture it records,
  only to a log that still starts with what the history it was made on was read from, checked
  under the exclusive lock before it writes or truncates anything. A replacement a reader or a
  writer finds ends the review in the window, as a replaced clone does: it says to reopen, and
  marks not saved yet are dropped
  ([ADR 4](adr/0004-a-working-tree-review-follows-the-disk-and-records-what-is-marked.md)).

Retention keeps storage bounded by what review state needs
([ADR 4](adr/0004-a-working-tree-review-follows-the-disk-and-records-what-is-marked.md)):

- **Every recorded snapshot stays as long as its review.** What the log does not record goes once
  nothing uses it. A review goes with `cr drop`, or once nobody opened it for `[review] keep_days`,
  60 by default; `"forever"` keeps every review.
- **Only a holder of the review's lease alone removes anything.** Each review has a lease,
  `locks/<digest>.lock` in the data directory, named for its encoded key in lowercase, which
  everything that uses the review holds shared: windows, commands, probes, blob readers and
  every job a window queued. An open that can take it exclusively without waiting removes the
  `refs/live/` pins of captures older versions showed, the archive's `scratch/`, half-written
  packs, what `dropped/` holds and read-only `worktrees/` copies older versions made, compacts
  the archive when it is due, lets go, and starts over as an open that maintained nothing,
  under the lease held shared. An open that finds the review in use does none of it.
  Maintenance follows no symbolic link out of the data directory.
- **An app cleans up the reviews nobody has open.** Once its own review shows, it does for each other
  review of the data directory whose lease it gets without waiting what an open of it would, also
  without its checkout, compacts it once nobody had it open for a day, and removes it once that is
  `keep_days`. `idle.json` says when a cleanup first found the review closed. The cleanup removes
  `review.lock` with it, which every version creates as it opens a review, so the time starts anew once
  that file is back.
- **Compaction stages packs and cr installs them.** `git pack-objects` packs what the recorded
  snapshots reach, without their parents, into a directory under `scratch/`, whatever the clone's
  configuration; once the snapshots are whole in those packs alone, cr flushes them, moves them
  beside the old packs over any file with their names, makes the moves durable, and removes the old
  packs and every loose object, so a compaction killed anywhere loses nothing. It is due when no
  compaction of the archive finished yet, as after a move into it, past 6,700 loose objects or 50
  packs since the last one, git's own thresholds, and, while the data directory is over its limit,
  once anything is new since the last one.
- **Closed reviews share packs of files by hard links, on Unix.** Files worth 16 MiB get a pack of
  blobs alone. The cleanup links into an archive such packs of others that are mostly files the
  archive needs too, each compared with its object IDs first, and packs only what is left. Each
  archive stays whole by itself, and the file system keeps a pack for as long as any archive has it.
- **The analysis caches of a data directory share 256 MiB.** A file's modification time is
  when it was last written or read; writing a file and removing the files used least recently
  until the caches fit are one step under `cache.lock` in the data directory, and every open
  evicts too. An entry larger than the budget is not written and a file this version cannot
  read is removed, but a review whose move into its archive is unfinished keeps its cache as
  it is, the baseline the move compares with. Failures to read, write or evict never fail a
  mark or a revision; a revision's analysis is published after its record, outside the lock.
- **A data directory retains at most 10 GiB beside its caches and `scratch/` directories.**
  A capture, a refresh that imports a new base and head pair, a walkthrough, and a mark, an
  approval or a note that records its capture first sum the data directory's files, before
  they write, and are refused over the limit, leaving the archive and the log as they were
  and saying to open a review with space to reclaim with nothing else having it open, or to
  `cr drop` one. Marks and notes on recorded revisions are never refused, and windows and
  `cr show` show the last recorded revision. The limit is soft: one addition can go past it.
- **`cr drop <review>`** takes the review's lease exclusively, or reports the review in use,
  and holds it while it moves the review's directory to `dropped/` and removes it, following
  no symbolic link from `reviews/` on. An open waiting on a drop finds the review gone.

An event log keeps the state human-readable, diffable and easy to sync, and avoids linking SQLite,
which would conflict with an embedder's own `libsqlite3-sys`.

### Live updates

A review of a working tree follows it as it changes, the way lazygit does
([ADR 4](adr/0004-a-working-tree-review-follows-the-disk-and-records-what-is-marked.md)).
`cr` and the apps without a target open the review of the checkout (`Review::open_checkout`),
which follows whatever is checked out: one review per working tree and clone, on any branch.
`review_ui::watch` watches what git does not ignore (on Linux each such directory on its own,
found by asking `git check-ignore` about each level of the tree; on macOS and Windows the
whole tree, filtering events by git's rules), and every change a capture records, never a read,
starts a capture once the burst of changes goes quiet; the burst's first such change is reported
at once, so a capture it may have caught half-made never takes marks. Without a watch, while it
starts or where the tree cannot be watched, once the watch could not watch a directory, and for
the opening capture, each capture looks twice and counts only when both looks saw the same
(`Review::confirmed_live_history`). `Review::live_history` shows the capture
as a provisional revision after the last recorded one, which `Review::mark`, `Review::note` and,
for a unit ID that is copied, `Review::record_shown` record first, under the lock, only while the
log still ends where the capture was compared. A capture during which the review recorded another revision is discarded, since
its history would end in a revision it never saw. A capture of nothing new, with nothing appended
to the log, is the last capture's history again, and one of other code proves only its link from
the last recorded revision. The window shows each capture in place of the snapshot on screen, keeping the
file, the hunk, the top row and the folds through the correspondence between the two; a
capture waits while marks are saved, a picker or overlay is open, a drag or a search is under
way, and one compared with a snapshot no longer on screen is taken again. A capture shows only in
the turn that draws the next frame, as the review does once it opened behind the first frame,
so every key acts on what the last frame showed, and nothing
refuses a review key for its timing: a mark marks the capture on screen, and a later capture
carries it only where the code stayed the same
([ADR 13](adr/0013-a-capture-shows-with-the-next-frame-and-keys-act-on-the-last.md)). A review key marks once per press, however long it is held, where the front end tells a repeat; in a terminal every key is a press
([ADR 11](adr/0011-a-review-key-marks-once-per-press.md),
[ADR 12](adr/0012-every-key-a-terminal-sends-is-a-press.md)). A capture
every 30 seconds catches what a watch cannot see, walking the tree again every 5 minutes;
`[review] live = false` turns it off.

A reviewer who trusts a branch's commits approves them in one step and then follows only what
is new: `gA` in the files or the diff of the checkout's review (`Review::approve_committed`)
approves every unit of the capture on screen that the correspondence from its base against its
`HEAD` links unchanged, at the same head path, and that no mark decides yet, with ordinary
accepted marks; uncommitted, staged and later work stays open. `O` then hides the files left
fully approved, while a file with a committed and an uncommitted hunk stays, its committed hunk
approved
([ADR 4](adr/0004-a-working-tree-review-follows-the-disk-and-records-what-is-marked.md)).

Each capture also observes its subject (`Review::subject`): the branch checked out, or none when
`HEAD` is detached; the commit `HEAD` is at, or none when its branch is unborn; the branch's
pull request, which the caller looks up on its own with `github::for_checkout`, one bounded
`gh pr view` that names no branch, so `gh` resolves the one checked out as it does for the
reviewer (where it pushes and pulls, a fork, the ref `gh pr checkout` tracks), and whose answer
counts only when the branch (`BranchIdentity`: its name, `branch.<name>.remote` and `.merge`,
where it pushes, `.pushRemote` or else `remote.pushDefault`, and its upstream's commit) was the
same before and after `gh` ran and the checkout did not switch meanwhile, there and back included;
and the base, the first of:

1. while that pull request is open, its base branch on the remote whose URL is its base
   repository, unless the checkout holds newer history of that remote's default branch, as
   its `<remote>/HEAD` names it: `HEAD`'s merge base with each is unique and the default
   branch's strictly descends from the other's, as after a rebase onto it once the branch's own
   base was squash-merged there. Then
   the base is that default branch, and the subject says why (`Subject::ancestry`); on equal or
   diverged histories, or where ancestry cannot tell, the pull request's base branch stays.
   Both tips are read before and after the capture, which the choice is made from. When the
   pull request's base branch is not available locally, the subject says so and the next rule
   applies;
2. the default remote's default branch (`<remote>/HEAD`, `<remote>/main`, `<remote>/master`,
   where the default remote is `origin`, or else the first remote);
3. the local default branch (`main`, `master`), where committing lands the work;
4. the empty tree, when `HEAD` is unborn, there is no default branch, or `HEAD` shares no
   history with it, or none the shallow clone holds.

The caller passes what it found for every local branch, and a capture takes what was found for
the branch it sees checked out, only while that branch still pulls from and pushes to where it
did then (`BranchIdentity::tracks_the_same`; a push or a fetch moving its upstream's commit
keeps it until it is looked up again, and a renamed branch is looked up anew, since two branches
that pull the same ref, such as `main`, have pull requests of their own), so a capture taken as
the branch switches
or is pointed elsewhere never resolves the base from another; no branch name is matched against
the pull request's head. The header and the title show the pull request that capture used.

The capture is compared with the merge base of that base and itself. A checkout with nothing to
review opens all the same, as an empty view.

A capture is taken only while git is idle in the worktree: none while `index.lock`,
`MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `rebase-merge`, `rebase-apply` or `BISECT_LOG`
exist in its git directory, checked before and after the capture, or its copy of the index has
unmerged paths (`Capture::Busy`). The subject, the base's commit and the real index's
modification time and
size are read before and after too, and a capture during which any of them changed is discarded
(`Capture::Moved`) so the caller takes it again. A checkout that is another clone now captures
nothing (`Capture::Replaced`).

The window shows the subject of the capture on screen, not of the revision recorded: the files
header names the branch and its base (`feat/x → origin/main`, `#12 feat/x → origin/main`,
`#12 merged · feat/x → origin/main`), the title the directory, branch and pull request
(`code-review · feat/x #12`), and the overview the branch, the pull request with its address, the
base and why it is that one, filtered files and the trust. A base other than the one the pull
request names says so in the header and the title too: `#7 feat/b · against origin/main · PR
targets feat/a` when the checkout holds newer history of the default branch, `feat/b · PR base
unavailable · using origin/main` when `gh` could not look the pull request up or the checkout
lacks its base, and `feat/b · history too shallow for origin/main` when the clone's history does
not reach the base. While no capture can be taken, as when git is busy as the review opens, the
header says `Last recorded revision` and the bottom bar names its branch (`rev 3 · feat/x`). These
are states, so what shows them is derived from what is on screen, and the status line never says
them. The file list moves only when the code did. A
view without files says why, in the words `cr show` uses (`Subject::nothing_to_review`). The watch
also sees the refs that decide the subject: branches and remote-tracking branches in the common
git directory, loose or in `packed-refs` (whose rewrites count only when those refs changed),
and git starting or finishing an operation; never `refs/code-review/`. Each change it reports,
and each change of the pull request, counts one more observation; a capture carries the count it
was taken at, and one older than the newest never shows: the view on screen stays, marked
`updating…`, and still takes marks on what it shows, until a capture of the newest lands. While
git is busy (`git busy: rebase in progress`) the view stays and takes marks too; once the checkout
is another clone, it refuses marks and ends the following with "reopen cr". `r` captures again and looks the pull request up again,
recording nothing.

The window looks the branch's pull request up in the background (`review_ui::model::pulls`): one
lookup at a time with a 10-second timeout, as soon as the opened checkout reaches the window,
for the branch the opener read, when the branch or the commit
its upstream is at changes (a switch, a rename, a push such as `gh pr create`'s), on `r`, and
every 2 minutes while on a branch, doubling the wait after each failure up to 15 minutes; a
push that finds none looks again 15 seconds later, as `gh pr create` pushes first. A lookup
during which the branch moved is taken again, and an answer for another branch than the window
follows, as when the checkout switched before its capture shows, is kept for that branch. A failure keeps the pull request
last found for the branch, shown as stale in the overview; a repository without a remote, without
`gh`, without a GitHub remote or without a `gh` login is asked about again only after 15
minutes, when the branch or its upstream moves, or on `r`, and the overview says why meanwhile.
The bar says `Checking PR base…` while a lookup runs. A changed pull request captures again, since
the base may follow it, and what changed is said as that capture shows; meanwhile the view, its
label and the status line stay, the view marked `updating…`.

Quitting saves the pull requests of the 20 branches looked up last with the review's view state. So
a branch reviewed before opens compared with the base it had last, and takes marks once its history
is replayed and its checkout captured, whatever `gh` does; when the lookup finds another base, the
view follows as in an open window, and when it fails, the header says
`PR base unavailable · using origin/feat/a`. For a branch nothing is known of, the model waits for the replay
of the history and that first lookup, which run as two jobs, then queues the one confirmed capture,
so the first view that takes marks is on the base the lookup decides
([ADR 13](adr/0013-a-capture-shows-with-the-next-frame-and-keys-act-on-the-last.md)). The bottom
bar counts the revisions replayed, then says `Checking PR base…` while it waits for the lookup, and
`Comparing checkout…`. A
capture that finds another branch or upstream than the lookup was for is taken again once that
is looked up, and so is one a later lookup's news, such as a retarget, overtook. On a branch
nothing is known of, a slow `gh` keeps the pending view up to the timeout; a lookup `gh` could not answer lets the capture
compare with the default branch, labeled as above.

The checkout's code is never trusted by default. The first tool that needs trust, go to
definition, asks once whether to trust this checkout, saying that its language server builds in
the checkout, so build scripts, proc macros and the workspace's configuration can run any program
and write there; the grant covers later edits and branch switches in this clone until `Ctrl+T`
revokes it; on `g d` it is asked only once the disk is found to hold what shows. The bottom bar
says whether it applies (`untrusted`, `trusted`, or `checking trust` while it is read or decided),
and it is read again for every snapshot that shows, and every 30 seconds while a language server
may run, whatever shows, so a revocation in another window or another clone at the checkout's
path stops this window's servers within that time. One owner, the engine's `Servers`, decides
whether a language server may run: under one lock it reads trust, records decisions and admits
lookups, and it holds the servers running in the checkout, which outlive the captures that show.
A lookup runs only on the newest capture, and checks in the background that the tree it shows is
the tree on disk, before the question and again once it is answered (`Review::tree_on_disk`), so
an answer about code the disk has moved past never lands; the file asked about is opened with
its text for the question alone and closed once answered, so the server reads every other file
from disk, and a definition in a file of the snapshot opens only when the file holds on disk the
snapshot's text. The owner checks the lookup's trust epoch before the stored grant is
read, then the grant and the clone, then the epoch once more, and the grant again once the server
answered. The `initialize` handshake and the request run after that lock is released, with the
server already in the set. Wherever trust is found denied in the owner, by a reading, a lookup or
a revocation, recorded or not, every server stops in that same operation, one in its handshake or
answering included, whose wait then fails, and they are asked to exit and then their process
groups killed before the window hears of it; so they do once the checkout is another clone, in
the capture, lookup or watch that finds it. A decision on trust is saved in the background, with the marks. A revocation also moves the
trust generation on at the key press, as every denial the owner finds does, and an answer lands
only in the generation it holds in, so none from before a revocation lands
([ADR 14](adr/0014-only-background-work-reaches-the-engine.md)).

A capture is a synthetic commit no branch reaches, written into the review's archive, and nothing
pins it: the review's lease keeps it. A window holds the review, and every job it queued holds
it from when it is queued until it ends, so a capture it shows, or one a job still reads after
the window moved on, stays until nothing holds the review and an open that has it to itself
compacts the archive. One capture runs at a time, so captures show in the order they were
taken.

PR reviews show their last recorded revision while syncing on reopen. A sync reads the target
branch name with `gh pr view` and both branch tips with `git ls-remote`. The archive can reuse a
recording of those exact tips or import the required snapshots from the clone. When a fetch
is needed, it lands in a transient repository and the review records the snapshots from that
fetch. The app announces a newer revision as soon as it has been recorded. The reviewer
switches to it with `R`.

### Code browsing at a revision

Every revision is browsed from git objects in the review's archive: the buffer, the pickers and
searches read blobs and trees of the revision's head (`git cat-file`, `git ls-tree`), never a
checkout of it, so a pull request, a range and an older revision browse as the newest capture
does.

Tools that execute code from the reviewed tree, such as language servers, run only in the
checkout itself, on the code on disk, and only with the checkout's grant (`Review::trusted`).
No checkout is trusted by default: a working tree or a local branch may hold code from anywhere,
for example a branch made by `gh pr checkout`. The checkout's review holds one grant per working
tree and clone, which covers whatever the checkout holds after later edits and branch switches
until it is revoked; a review of the working tree against a fixed ref shares it, binding the
checkout's review of the clone there when it opens (`Review::checkout_review`). A server runs with
the checkout as its current directory and workspace root, with rust-analyzer's builds on and the
project's own target directory, so it shares the build state the reviewer's own Cargo runs use.
Go to definition runs only where what shows is the code on disk, which the lookup checks against
a capture of the working tree's tree, recording nothing; a review of a pull request that is not
checked out, of a range, or an older revision, says it needs the code on disk: check out the
branch and review it there. A trust decision recorded by versions that ran tools in copies, of
a whole review, one snapshot or the checkout's copies, stays readable in the log and grants
nothing.

Rejected: running language servers for any review in a read-only copy of the reviewed snapshot's
files under the review's data directory. Each copy kept the sources of a snapshot forever,
read-only copies broke plain deletion, rust-analyzer had to run with builds off and index every
copy from scratch, and a grant per snapshot or per pull request promised a boundary a server,
which reads build inputs outside the tree, cannot keep. The reviews only copies could serve, pull
requests that are not checked out, are the ones not reviewed in practice
([ADR 14](adr/0014-only-background-work-reaches-the-engine.md)).

## Workspace layout

| Path | Crate | License | Purpose |
|---|---|---|---|
| `crates/review-core` | `review-core` | MIT OR Apache-2.0 | Engine: git layer, snapshots, units, formatting proof, moves, noise, correspondence, walkthroughs, event store, export. Synchronous API; callers run it on their own background threads. |
| `crates/review-cli` | `review-cli` (binary `cr`) | GPL-3.0-or-later | The one released binary ([ADR 1](adr/0001-cr-is-the-one-binary-and-runs-the-terminal-app.md)): the terminal app without a command, and commands over the engine with `--json` output for agents. GPL because it contains the terminal app. |
| `crates/review-ui` | `review-ui` | GPL-3.0-or-later | The apps' shared model, free of any UI toolkit: state and behavior, keymap and key matcher, configuration, themes, rows, frame geometry, paint decisions and syntax highlighting through [illumine](https://github.com/romnn/illumine) (MIT OR Apache-2.0), which embeds Helix's highlighting queries, MPL-2.0. GPL like the apps it is the model of. |
| `crates/review-gui` | `review-gui` | GPL-3.0-or-later | The standalone gpui + gpui-component app, a view over `review-ui`. |
| `crates/review-tui` | `review-tui` | GPL-3.0-or-later | The ratatui terminal app, a view over the same model; a library `cr` runs, and a `review-tui` binary for the QA scripts, which is not released. |

`review-core` stays embeddable in other applications, editors included: no async runtime, no
SQLite, no git library unless the `libgit2` feature asks for it, and only small, common dependencies (imara-diff, serde, serde_json,
thiserror, a hash crate, and tree-sitter with its grammars).

## CLI (MVP)

| Command | Purpose |
|---|---|
| `cr [pr-number \| pr-url \| base..head \| --worktree [ref] \| --demo]` | The terminal app (see [review-tui](#review-tui)) on that review, or without one on the review of the checkout, as below. |
| `cr open [pr-number \| pr-url \| base..head \| --worktree [ref]]` | Start or refresh a review; records a revision if anything changed and prints a summary. Without a target, the review of the checkout, as below. |
| `cr status` | Counts per file and in total: new, changed since reviewed, reviewed, accepted, flagged, approved automatically, noise. |
| `cr show [--unreviewed] [--step N] [--file PATH]` | Colored text rendering with moves collapsed and formatting-only units hidden behind counts, saying how many of them were approved automatically; unit IDs qualified with the review's tag, `u1-0000@3fa2b1c0`. On the review of the checkout, it first says what the capture is of (`#12 feat/x → origin/main`), how many filtered files it could not capture, and why nothing is to review when nothing is. |
| `cr mark <unit@tag>... seen \| accepted \| flagged \| unseen` | Set review state; `--file PATH` and `--category` take the revision shown, `--revision N@tag`. `cr mark --committed accepted` approves what the checkout's commits hold in a confirmed capture of it, as `gA` does (see "Live updates"). |
| `cr note <unit@tag> <text>` | Add a note. |
| `cr export [--format md \| json]` | Numbered list of flagged and annotated units with `file:line`, unit ID and excerpt, for an agent. |
| `cr walkthrough prompt \| import <file> \| show` | Agent-generated walkthroughs. |
| `cr watch` | Poll for new revisions and print what changed. |
| `cr drop <review>` | Remove a review by its key, also once its checkout is gone; refused while it is open. |

Every command accepts `--review <key>`, defaulting to this checkout's review, `--json`, and
`--no-auto-approve`, which counts proven formatting-only units and rewraps of comments as
needing review, whatever the shared configuration's `[review]` switches say.

Every mutation names its review, because IDs are local to one: a unit or move ID qualified with
the review's tag, `u1-0000@3fa2b1c0`, or `--revision N@tag` for marks of files and categories,
which are refused unless that revision is still the current one. A tag of another review is
refused, and a bare ID or revision is taken only when `--review` names the review, so an ID
copied from one review never marks a unit of another, such as the checkout's after `cr open 128`.

Commands that show the review of the checkout at its current revision (`cr show`, `status`,
`export` and `walkthrough prompt` and `show`) record what the checkout holds first,
since what they print is what a later mark refers to (ADR 4). Without a watcher to say the
working tree changed while it was read, a capture is recorded only once a second capture
observed the same clone, subject (branch, `HEAD`, pull request and the commit the base resolved
to) and snapshot pair; it is taken again up to five times, and the command fails while git is
busy. `cr` looks up the branch's pull request with `gh` for up to 10 seconds, so the revision
gets the pull request's base; without `gh`, a remote or an answer, the base is the default
branch.

`cr` and `cr open`, review-gui and review-tui without a target and without `--worktree` open the
review of the checkout (`Review::open_checkout`, see "Live updates"): whatever the working tree
holds, on whatever branch, against the base its subject resolves to on every capture. A review
opened by a target, such as `cr open 128`, is acted on by naming it with `--review`. Reviews
opened before the review of the checkout existed stay on disk under their keys, and open with
`--review`. A review key is never reopened for a different target (a range ending at a branch
named `WORKTREE` would otherwise share the working-tree key); opening one fails instead.

## Front ends

Both front ends first get the same **thin slice**, which tests the risky integration seams before
either becomes a full product:

- Open a review by PR number, PR URL or range; show the revision and its progress.
- Sidebar with walkthrough steps, each with progress.
- Main view: the current step's hunks, virtualized; moved and formatting-only units collapsed to
  one line with a toggle; changed-since-reviewed units show what changed on top of the reviewed
  change.
- Keyboard: next and previous unit, next and previous step, mark seen and advance, accept, flag.
- Scroll a 50,000-line diff smoothly.
- Go to definition from a hunk, in the checkout.

Notes, the new-push banner, find-references and the rest of the feature set follow once one front
end is chosen.

### review-gui

#### Product direction

This direction holds for review-gui and review-tui alike; review-tui departs from it only where a
terminal cannot follow (see [review-tui](#review-tui)).

review-gui works like lazygit, with approving where lazygit stages. The reviewer moves through
files, opens one file's diff, steps from hunk to hunk and approves each with one key; a whole
file or folder is approved from the tree the same way. The look is a bold terminal editor's, but
calm: code is an uninterrupted grid, and everything the tool says about the code sits apart from
it, muted, so it never reads as code.

- **Modes.** Three modes, each its own key area, and one at a time:
  - *Files* (the left pane): `j`/`k` move and preview each file's diff, `n`/`N` move to the
    next and previous file, past folders and a folded folder's files, `h`/`l` fold and unfold
    folders, Enter folds a folder or opens a file, Tab or `0` opens the diff, Space approves or
    unapproves the file or folder, `!` flags it and `u` resets it. On a folder the diff shows
    the folder's diff, as lazygit does: every change of the files the tree shows of it, folded
    folders' files too. A folder showing one file uses that file's own diff. With several files,
    each appears under its path in the hunks view, and a file whose hunks all fold folds to its
    path. A folder's diff opens at its first hunk that needs the reviewer, as a file's does.
    Tab, `0`, a click in it or anything else that gives the diff the keys focuses the
    folder's diff as lazygit does, the tree cursor staying on the folder, folded or not: `j`/`k` and `]`/`[`
    step through the hunks of all its files in tree order across their separators, Space, `!`
    and `u` act on the selected hunk, Space moving on to the next hunk to review in the folder,
    the header names the file whose code is at the top of the diff, whichever pane has the
    keys, its second row, while the diff has the keys, the selected hunk's status, after the
    hunk's path within the folder where that is another file, and its scope while the hunk is
    in the file at the top, and `=` and Enter open the selected hunk's file
    ([ADR 15](adr/0015-a-folders-diff-takes-the-keys-across-its-files.md)). A folder's marks,
    and every hunk its diff's keys step to, act on exactly the files its diff shows. `/` filters
    the tree as
    lazygit does: typing narrows it to the files whose path contains the query (and their
    folders), Enter keeps the filter and returns to the list, Esc clears it. `O` narrows the
    tree to the files that still need review for the window's session, saying how many it
    hides; a file approved under the cursor stays until the cursor leaves it, and so do the files
    of a folder under it. A filtered tree
    shows its folders open, and a filtered folder cannot be marked as a whole, since it hides
    some of its files. Folded folders are saved with
    the review whenever they change and fold again when it reopens, except folders the shown
    revision no longer has; the review opens at the first file that needs the reviewer outside
    them, and unfolds one only when every such file is folded away. Quitting saves where the
    reviewer was too, the shown file and its selected hunk's first unit, with the folds, and
    the review opens there again; moving around writes nothing. A saved file the shown
    revision no longer has, or one in a folded folder, opens the review as before, and a unit
    the file no longer has opens the file at its first hunk that needs the reviewer. The place
    only says where the review opens and never marks anything.
  - *Diff*: a file opens at its first hunk that needs the reviewer, that hunk at the reading
    line rather than the file's first line at the top. A file shown before comes back at the
    hunk the reviewer left it in while that same hunk still needs them, as after a glance at
    another file mid-review, and otherwise, as after changes to a file approved before, at its
    first hunk that does; only a file with nothing left to review comes back where it was left. `j`/`k` step to the next
    and previous hunk, reviewed or not, and `]`/`[` to the next and previous hunk that needs
    the reviewer; past a file's last or first one they stop and say so, naming the next file
    to review, which `n` shows. `Ctrl+D`/`Ctrl+U` scroll half a page, `Ctrl+E`/`Ctrl+Y` a line
    as in vim, and `s` (or `a`, lazygit's key for going from hunks to lines) turns on scroll
    mode, where `j`/`k` scroll a line until `s` again, or Esc, which goes back to the hunk
    scroll mode began at, the next Esc going to the files. The wheel scrolls without a mode,
    and in review-tui a row for each wheel event, since terminals already send several events
    for one notch. A wheel kept turning fast builds momentum: each notch adds one to an energy
    that fades within a few tenths of a second (a terminal's several events for one notch count
    once), and past about six notches a second a notch scrolls further with the square of how
    fast the wheel turns, about twice as far at ten a second and nine times at twenty, up to
    twelve times, while an easy turn scrolls exactly its notches; turning back, another list or
    other content starts from rest, and a touchpad's precise scrolling, which has momentum of
    its own, is left as it is. In review-gui, which draws rows in part, the touchpad moves the
    lists by its pixels and a notch glides to its rows over the frames of one eased scroll, a
    notch that comes while one glides going on from where that one heads. Either way the
    selected hunk follows the view: when it leaves it, the hunk in view nearest the reading
    line a fifth down becomes the selected one, so the review keys act on what shows. With
    `[diff] cross_files = true` (or the settings list) `j`/`k` go on
    into the next or previous file in the tree's visible order instead, and `]`/`[` into the
    next or previous file that needs the reviewer, around the end of the tree.
    A hunk the keys go to lands with its start a fifth down the diff, whichever way the keys
    go, so the eye stays at one reading line and the code before the hunk, the hunk whole as
    far as it fits, and what follows it all show; a hunk already shown with a fifth clear above
    and below it stays put, so short steps never jump. A hunk taller than the diff shows from
    its start, never its middle, and one near the start of the file shows from the very top.
    (Keeping a margin below a hunk going down, as `scrolloff` does for a cursor, left longer
    hunks cut off at the bottom.) `[diff] hunk_position = "center"` (or the settings list) instead puts every hunk the
    keys go to in the middle, as `scrolloff=999` does, and `z z` centers the selected hunk once
    in either position. A hunk in another file shows at once where it lands, without a glide
    from the file's remembered place. Space approves the hunk and moves on to the next one in
    the file that needs the reviewer, as lazygit moves on after staging a hunk, coming around
    from the file's start; once the file has nothing left to review, it stays and the status
    line names the next file to review. It never leaves the file by itself, so a held Space
    never approves code of a file the reviewer has not seen. In review-gui a held Space approves
    once: a repeat, told by gpui, marks nothing. A terminal sends repeats as taps, so there every key is a press, as in lazygit, and
    quick taps approve one change each
    ([ADR 11](adr/0011-a-review-key-marks-once-per-press.md),
    [ADR 12](adr/0012-every-key-a-terminal-sends-is-a-press.md)). `!` flags, `za` folds, Tab, Esc or `h` goes back
    to the files.
    `n`/`N` show the next and previous file in the tree's visible order, at its first hunk that
    needs the reviewer, as the tree's cursor moves: folders are no stops, a folded folder's
    files are skipped, and at either end it stays and says so. `/` searches the diff's code as
    vim does, without leaving the diff: matches are highlighted, `n`/`N` step through them
    (while a search is active they step rather than moving to another file), and
    the selected hunk follows the match, so Space acts on the hunk that holds it. Leaving the
    diff ends the search.
  - *File* (`=`): the whole head version as a read-only buffer at the selected hunk, with the
    changed lines marked in the gutter and syntax everywhere; vim motions (`j`/`k`, `gg`, `G`,
    `Ctrl+D`/`Ctrl+U`, `w`/`b`), `/` with `n`/`N`, `gd` when trusted, and Space approves the hunk
    under the cursor. `=` or Esc goes back to the diff at the same place; Tab goes to the files,
    as it does from the diff, since Tab switches between the files and the code.
  - `+` widens the diff across the window and `_` brings the split back; `i` opens the pull
    request overview and `?` the keys, both overlays that own the keyboard until closed.
  - `|` shows the diff side by side or unified, `f` or `v` the whole file or hunks apart (below),
    `w` wraps long lines or cuts them (below), `zA` shows or folds approved hunks in the hunks view, `S` cycles the diff styles, and `T`
    or `,` opens the settings list (below).
- **Pickers.** Telescope's two most used, from every mode, as overlays that own the keyboard
  and the pointer: `Ctrl+P` finds a file by a fuzzy match of its path (`nucleo-matcher`, the
  matcher Helix uses), each entry with its change kind and review progress; `Ctrl+G` searches
  file contents as you type, each hit as `path:line` with the line and its match highlighted,
  beside a preview of the lines around it. Both start on the review's changed files; Tab widens
  them to the whole head tree. The query takes typing; Esc gives the list the keys (`j`/`k`,
  `i` or `/` to type again, Esc or `q` closes), as in vim. Enter opens a changed file in the
  diff, at the hunk holding a content hit or, when no hunk shows that line, in the file buffer
  at it; a file outside the review opens read-only in the buffer. Changed files are searched in
  the head texts the window already holds for the diff, which are exactly the text the diff and
  the buffer show, so a hit's line is the line that opens and typing starts no process; the
  whole tree is not in memory, so it is searched with `git grep` on the pinned head snapshot and
  listed with `git ls-tree`, never the worktree. Searches run in the background, a newer query
  cancels the older one (killing its `git grep`), and only the newest result lands. The picker
  is a list, a query and an optional preview, meant to host other searchable lists later.
- **Holding a key.** Moving the tree cursor shows each file's diff at once, on every repeat of
  a held key too, so the rows on screen are always those of the file under the cursor and a key
  pressed right after a burst acts on the file shown. A release build lays out a file of 2,400
  changed lines in under a millisecond, well within a key's repeat. Layouts are not cached: a
  layout reads text, highlights and folds that change on their own, and building one per move is
  fast enough.
- **Keys act on what shows.** Every mark resolves its target from the screen in one place:
  in the tree, the file under the cursor must be the file whose diff shows; in the diff, the
  rows must be the selected file's; in the buffer, only a buffer of the selected file has hunks.
  The first press marks the selected hunk, wherever its rows are and whatever the view leaves out
  of it, and never moves the view instead: the reviewer decides when they have seen enough. Every
  way a file comes to show (the tree, `n`, following a move, a picker)
  goes through one function that also reveals it in the tree, clearing a filter that hides it
  and unfolding its folders. A diff search selects the hunk that holds its match, or the
  nearest one for unchanged code.
- **Actions as data.** Every action is a variant of `review-ui`'s `Action` enum, and
  `review_ui::keymap` is one table of them: their areas, default keys, group, help and hint
  priority. The shared key matcher, the bottom bar, the `?` sheet and `[keys]` in the
  configuration all read it, so a key does the same in both apps. The bottom bar shows the
  review's freshness at the left and every hinted key of the current mode at the right, in rank
  order with `? keys` last at the edge. The left side says which revision shows and its head
  commit, a newer revision waiting, and when the review last synced (`rev 1 · 08990e0 · synced
  4m ago`), or `live` for a review that follows the working tree; while a fetch runs it says what it does (`syncing…`, `analyzing rev 4…`, `carrying
  marks…`) with a spinner, and a failed fetch says so for five seconds before the last good
  sync shows again. Like every loading state in both apps (the picker's `searching…`, the
  status line's `Fetching…`, the files pane's `checking…`, an image's
  `decoding…`, `Opening <file>…`), it shows only once its work has run 300 ms, keeping what
  showed before until then, and the result replaces whatever shows the moment it is ready;
  review-ui's `loading` module is that one rule, with the model waking itself at each
  deadline, so quick work never flickers. The engine records each sync in `synced.json` (`Review::synced`) and reports
  a refresh's steps through `Review::refresh_reporting`; a minute timer keeps the time current
  and the spinner turns only while something runs. When room runs out the commit makes way
  first, then the time, then the newer revision. The file shown and the selected hunk are in
  the file's header, so the bar does not repeat them. Keys that cannot act now are dimmed, not removed, and a
  narrow window drops whole hints from the highest rank down, so the bar never shifts as the
  selection changes. The status line above it shows the selected hunk's place (`hunk 4/9`,
  in its review state's color) at the code view's bottom-left corner, under the code it
  counts, and what happened at its right end, then the newer revision's notice.
  review-ui fits the row once to the room the front end passes, as it fits the header's second
  row, and where it runs short, what follows the messages makes way first, then a message that
  is neither a refusal nor a failure, then the notice, whole, then a refusal or a failure, the
  last said first; the place never does.
  **The status line is quiet:** it says only what matters and shows nowhere else, in a few words
  and never a sentence. An action whose result is on screen says nothing: a mark, a step to
  another hunk or file, a finished file, a switched view or setting; neither does a key at the
  end of what it steps through, which the place beside it counts. It speaks when a key did not do
  what it is for, saying first what did not happen (`Not marked: still checking`), so a mark that
  was not taken always says so; when something failed, with its error; while work runs
  (`Fetching…`); and for news nothing else shows (`Copied 3 lines`). A message is said once, and
  the first key or press after a frame showed it ends it
  ([ADR 13](adr/0013-a-capture-shows-with-the-next-frame-and-keys-act-on-the-last.md)). Until then
  a refused mark and a failure stay whatever is said meanwhile, one after the other (`Not marked:
  key held down · Not saved: …`), also when the row had no room for one or an overlay hid it; any
  other message shows only while it is the last thing said. What lasts longer is a state, which
  the row, the header or the bottom bar reads from what it is now: running work follows the
  messages (`Not marked: still checking · Checking…`), and so does what the app waits for to quit
  or to open (`Saving 2 changes…`, `Waiting for git: rebase in progress…`), or else, once the
  review state is verified, the match a search is on while its bar, which counts them, is closed
  (`Match 11/12`), or the reviewed hunks while the files pane, whose meters count them, is hidden
  (`20/302 hunks`).
- **Views.** `[diff] view` says how much of a file its diff shows, and `f`, `v` or the settings list
  switches it. `file`, the default, is the whole file with its changes in place, as an editor
  shows it: no hunk headers, no gaps of unchanged lines, and approved hunks and reviewed files
  open, so every change reads in its context and approving one never moves the code. A hunk
  shows only by its lines and a bar along its left edge: the selected hunk's across the frame
  in the solid color of its state, every other hunk's a quieter, narrower bar of it, as the
  files tree colors the same states: the theme's neutral text color while it still needs the
  reviewer, green once approved and red once flagged, so no theme's hues can make open code
  read as approved, and the selected hunk and each hunk's state show at a glance, whatever its
  lines look like. Each bar is capped short of its row's edge at its hunk's first and last
  rows, a one-row hunk's at both ends, so hunks of one color that touch still stand apart and
  the selected hunk's bar spans exactly what Space marks; a row of a hunk approved
  automatically shows `A` beside its bar. The selected hunk's line numbers are in the text
  color, the others' quiet.
  Approved code loses
  its diff colors in every style, in either view: no line background, no red or green text and
  no change bar, only its `+` and `−` signs, its added lines reading as the file's code and its
  removed lines faded, as code that is gone, and a line changed in place its soft background,
  its deleted text marked in gray; what still needs the reviewer is all that stays in
  color. review-gui marks each hunk that still needs the reviewer, or was flagged, on the
  diff's scrollbar track in its state's color, so what is left of a long diff shows without
  scrolling to it. In the file view an approved hunk sits on the gray band the hunks view gives
  every hunk, so approved code still stands apart from the file around it, the selected one on
  a brighter gray. In the bold style, `[diff] soft_unselected` (on by default, in the configuration
  file only) gives every hunk but the selected one soft line backgrounds, so the selected one
  stands out the more. Each change is a hunk of its own, a stop for `j`/`k` and a
  mark of its own, where the hunks view joins changes a few lines apart under one header with
  the context they share. So is each change since a review of a unit that shows what changed on
  top of the reviewed change: Space approves that change alone, and once the engine has
  recorded it, its lines read as context and the next change is selected; flags, resets and
  marks of a file or folder still act on whole units, and a unit the reviewer folds is one hunk,
  its header alone, which Space approves whole. Such a change has no header in
  either view, so its bar runs along it alone; the file's header gives its label, and its
  meter counts units. A change is followed as the engine made it, its lines and bytes, so the
  selection, a file's remembered place, a view switch and a capture that moves its unit keep
  it. Space moves on at once, the change showing approved alone until it is saved. The file's header names the selected hunk's scopes
  under the path (`impl Ledger › fn apply_batch`) and its label at the right, what its header
  would say.
  The path is how the reviewer knows which file they are in, since the tree may show it
  folded and shortened, so the header gives it a row of its own, as an editor's tab sits over
  its breadcrumbs: the file's length, the line counts, then the meter make way for it, and only
  a path too long for its row alone shortens its middle folders. The second row has the scopes
  under the path, the outer ones faint, and at the right, ending under the meter, the status:
  the label, then the file's details (a rename, a move, reformatting, why side by side shows
  unified), each part in italics in the color of what it means, orange for a change since
  review, the move's purple, the rename's cyan, the text's color for reformatting and noise,
  with a faint ` · ` between them, the scopes and the status two gaps apart. Where the row runs
  short, its pieces make way by one list of ranks, the last first, each cut at its end (an
  innermost scope at its start) where two cells or more of it stay and dropped otherwise: what
  the hunk's review status asks of the reviewer (`shown whole`, `reopened in between`), then
  what kind of change it is (`no sure match to revision 54`), then `unified` and why, then the
  scopes, the innermost before the outer ones, and last the file's other details. review-ui
  fits the row once, to the width the front end leaves it, and the front ends draw its pieces
  as they come. The header is always two rows, so the diff
  never moves as files and hunks come and go.
  A hunk the reviewer folds keeps its fold row alone, so it can still be selected and unfolded,
  and a change without lines, such as a mode change, says what it is in a row of its own above
  its entries, never a header, so its title stays with its evidence. `hunks` is the view described
  under the visual grammar below: each hunk under its header with a few unchanged lines around
  it, the rest folded into gaps, and approved hunks folded as `[diff] approved` says. Fewer
  than ten unchanged lines between two changes, or between a change and the file's start or
  end, show whole rather than as a gap, which would hide hardly more than it takes. Switching
  the view keeps the code exactly where it is: a line of code both views show keeps its row
  (in the diff the selected hunk's line nearest the reading line, which stays selected), never
  a hunk header only the hunks view has. The bar offers `f` as `file/hunks`.
- **Visual grammar.** Code rows keep one gutter: line number, sign, code. Across the width the
  number is the head file's, so a removed line has none and the column never repeats or runs
  backwards; side by side numbers each side in its own file. Our own rows sit on a
  separate band without a gutter, in muted text: a hunk header is one quiet line with the review
  state's glyph, the scope breadcrumb first with its innermost scope brightest (what the hunk
  changes), the lines it covers (`L27–29`) only when its code is folded away or no scope names
  it, since the gutter numbers the head lines that show (unit IDs stay out; `Y` copies one),
  and last at most one tag (`reformatted only`, `reformatted only · auto-approved`, `whitespace changed ·
  not proven equivalent`, `changed since revision 1`): the lines and the tag are asides, faint,
  the tag italic and in parentheses, four cells apart, on the header's own background, so
  nothing breaks the band as a chip would; unchanged lines left out are one rule (`15
  unchanged lines`, Enter shows more); a note is a block of italic yellow text with a yellow
  bar; every hunk has a bar along its left edge, as in the file view, and its header is a gray
  band that turns green once all of it is approved and red once some of it is flagged. The
  selected hunk's bar takes the solid color of its state, neutral while it still needs the
  reviewer, orange once it changed since review, green once approved, red once flagged, and its header is plain, on the editor's own
  background, as the file view's code is, so each hunk's start, extent and state show at a
  glance. A bar is capped at its hunk's first and last rows as they show on screen, wrapped
  pieces counted, a fold row its unit's one row and unchanged context none of the hunk's, even
  between a header and its code, and runs on where the viewport cuts it, so units of one
  display hunk read as one diff and still show where each ends, the next Space's among them;
  side by side, a paired row has one bar. A data view's selected entry has a plain neutral bar,
  uncapped, since Space approves every change the view shows (`approve shown changes`), or on a
  lockfile's packages the whole file (`approve file`). Each row of a hunk
  approved automatically shows a quiet `A` beside its bar, since it shares the green of the
  reviewer's own approvals, and loses it once reopened, keeping its `≈`; a fold row's and a
  header's words for the state come from the same review state, at once.
  Enter or `p` (as `za`) shows a folded hunk's code and folds it again, in a folder's diff
  too, and a click on its fold row opens it. Approved hunks fold to a fold row: a rule like a
  gap's, at the indentation of the first line it hides, naming what it hides, such as
  `── 2 lines reformatted only · auto-approved ──` or `── 40 lines → 1 line to review ──`
  for a unit that replaces some lines with fewer, which stands for those lines alone and
  claims nothing about the code after it. A change in a noise file (see "Noise
  classification") is such a rule too until the reviewer expands it, at its place, along its
  own bar, naming where it is, what kind of file it is in and what it hides,
  `── L14 · snapshot · 1 added line hidden · ⏎ shows the code`, with both counts of a change
  that replaces some lines with fewer or more and the base lines of one that only removes,
  `base L21–22`, as its fold row names them once approved;
  Enter or a click shows its code in place and Enter folds it again, the hunk staying
  selected, without changing where it stands, and once approved it folds as approved hunks
  do. A rule claims no unchanged lines: those between two rules or between one and the
  file's edge show nothing, not even a gap rule or a blank row, so a run of rules reads as a
  list, and those between a rule and a hunk whose code shows are that hunk's context and a
  gap, whose revealed lines show next to the hunk after it, as at the file's end next to the
  one before; `zA` (`[diff] approved = "folded"` or `"shown"`) shows approved hunks like any other,
  and fully reviewed files then stay open too. Formatting-only hunks still show, on a neutral background without red and green,
  each line signed `≈`, labeled `reformatted only`, and once approved automatically they fold like approved hunks;
  an unproven whitespace change keeps red and green and reads
  `whitespace changed · not proven equivalent`. Units the engine's display hunk puts together
  (changes within three lines of each other) read as one diff: a header row stands only where
  a block starts, after a gap's or a fold row's rule or at the file's top, whose rows, as laid
  out, are all one unit's, alone in its display hunk, whose code shows and whose tag says what
  kind of change it is, never between adjacent lines, above another unit's rows or between the
  units of one display hunk, whatever their tags say, changed since reviewed included; the lines carry the kind, `≈` for reformatting, and the diff's header
  names the selected unit's; a change since review keeps an orange bar. Reformatting that
  shares its display hunk with code that shows for its own sake, still to review or opened by
  the reviewer, does not fold when approved, so a rewritten statement never hides its
  re-indented lines behind fold rows between its edits. A unit proven formatting-only that only
  removes lines shows them quietly, signed `≈`. The tree draws as lazygit's file tree does
  (`pkg/gui/presentation/files.go`): two cells of indent per depth, then one marker cell, a
  space and the name, so a folder's children start under its name; the marker is lazygit's
  `▼`/`▶` for an open or folded folder and the change-kind letter, colored by kind, for a file,
  and folder names have no trailing `/`, as lazygit's tree directories have none. A folder
  whose only entry is one folder shows as one row with it, as VS Code's compact folders and
  GitHub's file tree show them (`services/billing/internal/postgres`, one indent), folding and
  unfolding as one: it is folded while any folder of it is, and unfolding it unfolds them all,
  so none folds again when a change parts the chain. With `[view] shorten_chains` (on by
  default, in the configuration file only) a chain of three or more folders shortens its middle
  ones to their first letter, as fish's prompt does, keeping its first and last whole
  (`billing-api/s/p/invoices`), and the file header shortens its path's folders the same way
  when even its own row cannot hold it. A name too wide for its row is cut in its middle, so a file's
  extension and a chain's deepest folder still show. Names are
  colored by review state, as lazygit colors staged and unstaged files: a done file or folder
  is green, its `✓` too, a flagged one red, one changed since reviewed orange, and one that
  still needs the reviewer bright, while a file's kind letter takes its change kind's color alone
  (A green, M blue, D red, R cyan), whatever its review state and whether it moved or only
  changed its formatting, which its header and the diff's labels say; only state that needs action or
  confirms done carries a glyph (`✓` done, `◐` partly reviewed, `!` flagged, `↻` changed since
  reviewed), so unreviewed files are just bright names. A partly reviewed file or folder is
  yellow, as lazygit marks a partly staged file (`[review] partial`, the theme's note yellow
  unless it sets one), a folded folder included, since its color sums up the files in it. The
  row whose diff shows has a bold name and a filled background, even while the diff has focus.
  Change details and counts live in the diff's header. Moves
  are one quiet line naming the other end (Enter follows it); a move with edits also shows its edits
  where the code arrives. The file buffer's header names the scopes around the cursor
  (`src/engine.rs › impl Ledger › fn balance`). Each front end makes a glyph that would not
  read on the background it ends up on (a tinted line, a mark, the selection, a cursor row, in
  the terminal's own colors) lighter or darker, its hue kept, until it reads there as well as
  its color does on the editor, counted up to 3:1.
- **Layout laws.** Three rules of the visual grammar hold for every layout, whatever the units
  the engine made, since a header follows the reviewer's reading of the code rather than the
  engine's unit boundaries. A block here is the rows between two rules that leave file lines
  out, a gap's that leaves out at least one, a folded unit's or a noise change's, or a file's
  edges; the air between rows ends none.
  - No header row splits code whose lines are adjacent in one version of one file: its base,
    its head, or a head as it was reviewed, the lines a move leaves counting in the base of the
    file they leave.
  - No header's text, its scopes, lines and tag, appears twice in one block, whatever state its
    glyph shows.
  - The nearest header above every row of code in its block, unchanged context included,
    belongs to that row's own unit, or there is none.

  `model::scenarios` checks them on the rows the model lays out for each changed file in the
  hunks view, unified, with the default density, folds and policy, over every scenario under
  `tests/scenarios/` at each of its revisions, reports every break with its rows, and pins what
  each scenario must show. A scenario is a fixture in the demo's format (see "Demo review") of
  one realistic change, whose manifest also says what the author did (`intent`), the edits a
  reviewer must notice (`edits`) and how a careful reviewer would want it shown (`want`).
- **Diff styles.** How a diff is colored is independent of the theme: a diff style is a named
  bundle of syntax colors (on or off), what changed lines are drawn on (`none`, `muted`, faded
  toward the editor background, or `bold`), and whether a change bar marks changed lines in
  the gutter, which no built-in style has. A style is colors only: it never moves a row, so
  cycling styles never shifts the content. Three are built in, in the order `S` cycles them: `plain`, lazygit's red and green
  text without syntax or backgrounds; `bold` (the default), delta's syntax colors on its line
  backgrounds (`#5f1519`, `#14471f`, overridable per theme); and `soft`, the Zed prototype's
  muted look. `[styles.<name>]` tables add more (one that sets `density` is rejected with an
  error saying where it belongs, and one that sets the retired `headers` says it is gone),
  `[diff] style` remembers the choice (the older `syntax` reads as `bold`), and the bar's `S`
  hint names the style in use. In the unified layout a hunk shows its code once where nothing
  that changed would hide, as [ADR 6](adr/0006-a-hunk-shows-its-code-once-with-the-tokens-that-changed.md)
  describes, with the line colors of
  [ADR 7](adr/0007-a-hunk-shows-its-review-state-in-its-bar.md): a line changed in place has a
  `~` (`≈` where its unit is proven formatting-only or its lines changed only their layout) and, until approved, only a soft line color of the modified kind, neither red nor green, so what stayed the same reads as unchanged code,
  re-indented or rewrapped or not, and marks the tokens it inserted in green and the ones it
  deleted marked in red where they stood, struck out only with `[view] strikethrough`; copying
  and find skip the deleted text. A paragraph of comments or of Markdown rewrapped with a few
  words changed reads once the same way, its words compared across line breaks. Elsewhere
  a hunk shows its old lines above its new ones, and a line that keeps some of its code marks
  the words it changed, unless `[diff] token_emphasis` is off, while a line deleted or added
  whole marks nothing, since its color says so. A mark is the line's red or green one step of
  lightness beyond its line, its code made to read on it.
- **Density.** The rows' spacing is its own setting, `[diff] density`, and one rule in
  `rows::present`: the diff is blocks (each continuous stretch of code; each gap of
  unchanged lines; each note; each run of folded hunks' headers; each file of a folder's
  diff), and the density sets how many blank rows stand between two blocks: none at
  `compact`, one at `normal` (the default) and two at `comfortable`, never at the top, and
  under a file's header only before a gap. So at `normal` and `comfortable` every gap stands
  apart, with blank rows around it. When context runs from one hunk straight into the next,
  their bars mark the changes within one block of code. A window also grows the line height
  from `compact` to `comfortable`, toward Zed's; a terminal's lines cannot grow, so there the second blank row is
  what makes `comfortable` roomier than `normal`. Two rows of air rather than a blank row
  inside a hunk, because a hunk's header and its code read as one only while nothing
  separates them. Every row keeps one height, and the air is whole blank rows, so
  places and scrolling stay row arithmetic; a half-line gap around notes would need rows of
  their own heights.
- **Side by side.** `|` toggles `[diff] layout` between `unified` and `side-by-side`. Pairing is a
  projection after the rows are laid out (`rows::present`): a run of removed lines beside the
  added lines right after it in the same unit and hunk, line by line, with the shorter side
  padded; unchanged lines on both sides with each side's own line number. A nested diff pairs
  the same way within its own block and never with the chunk's lines: a move's edits show the
  source's lines numbered as in the source file on the left and the moved lines numbered as in
  the target on the right. What changed since a review shows the reviewed lines on the left and
  the current ones on the right. Every line of code shows exactly once, in order on its side; notes, gaps,
  headers and move rows keep their rows across the width, and every row keeps its owners. Each
  half is a fixed viewport, and one text offset moves the code of every row while gutters, the
  middle divider and the tool's own rows stay put, so a hunk's header and a move's link never
  pan out of view; another file starts back at the left edge. One of the tool's own rows that
  runs past its room moves with the code only as far as it runs past (a hunk header's outer
  scopes make way first and count for nothing), and the pan reaches its end, so a long note,
  such as a submodule's `before` entry or a move's description, is never cut off unreachably.
  Both front ends move and mark such a row by one rule (`paint::annotation::note_pan`), from
  the same width (`Note::width`) that sets how far the code pans.
  Shift+←/→ (or `z H`/`z L`) pans the code of either layout, and a line or a row of the tool's
  own that runs past the right edge ends in a dim `…`, so a clipped line never reads as
  complete. `w` (`[diff] wrap`, off by default) wraps long lines of code instead, in either
  layout, after the last space that fits and never inside a cluster, each piece after the first
  marked with a dim `↪` where the sign goes; wrapped code never pans, while the tool's own rows
  still do. The rows keep their lines whole and only the screen rows the list scrolls follow
  the width, so a selection, a find match and the reading place survive a resize; see
  [ADR 8](adr/0008-long-lines-wrap-onto-screen-rows-that-own-no-text.md). When a half
  would show fewer than 40 cells, the diff shows unified and says so, without changing the
  remembered layout. A selection keeps the half it started in and copies that side's lines,
  skipping padding but keeping blank lines. `/` searches each half apart, the base's half before
  the head's in each row, and highlights a match only in its own half.
- **Changed images.** A file whose content changed as one opaque unit (binary, not UTF-8 or too
  large to diff) between regular files is compared as images: once either version turns out to
  be a PNG, JPEG, GIF, WebP or BMP image, the base and the head show side by side above its
  rows, each fitted into half the pane under a label with its format and size in pixels, and a
  line under them says how many pixels changed. `o` shows the head with the changed pixels
  tinted magenta, a pixel that became transparent included, and hides them again; versions of
  different sizes say so instead, and versions whose decoded pixels match say that what was
  compared shows no pixel differences, never that only bytes changed. A still image is compared
  as its EXIF orientation shows it, and an animation by its first frame alone, an APNG's first
  animation frame rather than its default image: every GIF, an APNG and an animated WebP are
  labeled "first frame", and the line under them says the first frames were compared, without
  counting frames. An added or deleted image names its missing side; a version that is not an
  image, cannot be decoded or is too large says so in its place.
  Nothing else about the file changes: its rows stay as they were, its one unit is approved as
  any unit is, and a change of either blob reopens it, whatever the pixels. `review_ui::images`
  takes a pair of encoded versions, not a file, so anything rendered to pixels can feed the same
  comparison. A job decodes the selected file's pair in the background with `image`, one pair
  at a time, keeping one result, failures included, which lands only while its pair is still
  the one on screen; one whose pair no longer shows stops before it reads and before it
  decodes each version, and lands nothing. Every bound holds before what it guards is taken:
  a blob's size is looked up (`Repo::blob_size`) before it is read, at most the engine's 8 MiB
  ceiling, and an image's header before it is decoded, at most 4096 × 4096 pixels and 256 MiB
  of decoding, the same bounded decoder reading the header, the animation and the pixels. The
  changed pixels are found and counted at full size, and which they are is kept beside the head, not
  tinted in it: the tint of a few blends into the pixels around them as the picture shrinks to the
  screen. A front end tints a spot for each instead, four pixels of the screen each way at the size
  the picture shows at, or the pixel itself once it is as large, and then resizes the picture as
  any other. The rasters kept are at most 2048 pixels on their long side. review-gui converts them
  for gpui on a thread of its own, keeping a conversion until it lands and installing it once, and
  again once a tinted one is due other spots, the image before showing meanwhile; review-tui
  resizes them to its cells off the main loop. From the frame that selects a file that may be an
  image, its comparison is pending, with its labels, and takes 45% of the window or the list
  whatever its images, so the rows below never move when it lands (in review-gui, dragging its
  bottom edge sets another height, between room for its bars and 96 px of images and what leaves the
  diff three rows under the window's bars and the find bar, remembered as `[layout] comparison` in
  logical pixels once a drag changes it), or move once when the file turns out not to be an image;
  it says "decoding…" only once the decode lasts, as every loading state does (see the bottom bar),
  so a quick decode never flashes. An image draws only for the comparison on screen, never under
  another file's header. The front end says whether it shows images, and nothing is read or
  decoded while it does not: review-tui shows them only where the terminal is known to (see
  review-tui's "Images"), and elsewhere the file keeps the binary line it always had.
- **Changed PDFs.** The engine makes a PDF, known by its `%PDF-` header, that would otherwise be
  text one opaque binary unit, with or without PDF support (analysis format 14); a PDF that was
  already binary or not UTF-8 keeps that unit, so its review state carries. With
  review-ui's default `pdf` feature, a background job reads each version's page text through
  pdfium-wasm, pairs the pages and diffs each pair's text with the engine's line and token diff
  (`Chunk::between`). The first PDF job compiles the embedded module once for the process
  with Wasmtime's disk cache disabled. Equality is
  decided on the text as extracted, in order, with only its line-break encodings made one:
  nothing is dropped, joined or reordered first, so different extracts never compare equal
  ("extracted text identical", or "no text extracted" for two blank pages). The same words in
  the same order with a line break where the other has a space say "only the line breaks
  differ", with no rows; any other difference shows, a line break that splits a word or a
  token included. The changes read a sentence a row (split at `.`, `!` or `?`, for display
  only), the words that changed marked, characters that never show written out, such as
  `⟨U+200C⟩`. A page whose sentences only moved, each exactly once and unambiguously, says
  "same text, different order" and shows them in the move style where they are now, with the
  base row they came from; anything ambiguous shows as ordered edits. The PDF's unit,
  headed `PDF`, shows a page navigator, such as `Base 2/8 → Head 4/9 · reordered`, and the text
  diff of the pair it selects in the normal unified or split rows, with wrapping, find and copy,
  but no line numbers or locations: the text is in no file. `}` and `{` step through every page
  pair, from the top of its rows. Pages pair by their text: a text on exactly one page of each
  version, exactly as extracted and not blank, anchors the two, and a pair whose order
  reverses against another's is
  reordered; between anchors in order, the pages left pair by position when both versions have
  as many, show as added or removed when only one has any, and as unmatched otherwise. Blank
  pages, such as scanned ones, and duplicated pages never anchor, and every page stays
  reachable. The first changed pair shows first. Each document gets a sandbox instance with
  256 MiB of linear memory and a ten-second deadline. Moving past a file or page cancels its
  running sandbox calls and discards superseded successes. The 64 most recent terminal PDF
  failures stay attached to their blob pairs. File read errors are retried on revisit.
  Where the front end shows images, the selected pair renders into the image
  comparison above its text, and `P` hides or shows it again for the rest of the session;
  nothing renders while it is hidden. A job renders it, keyed by both page
  indices next to both blobs, labeled with each page's size in points, with "none: the page is
  new" or "is removed" for a page one version lacks; pixels are compared only between pages of
  one size, compared exactly, never rounded. The read that finds a file is no PDF decodes it
  for the image comparison, unless that comparison is kept already, so no blob is read twice. Terminals without graphics show the text diff alone. Review state stays the file's: the one unit is approved as
  "Approve PDF", any blob change reopens it, and the page rows are for reading. Bounds: the
  blob's 8 MiB ceiling before it is read, 500 pages, 100,000 characters a page and a million a
  version. The sandbox bounds the UTF-16 copy and checks the decoded character count. A PDF
  that exceeds these bounds, is encrypted, cannot be read, or fails in the sandbox shows an
  error on its file row. Out of scope: OCR, fuzzy matching of moved pages, page-level
  review state, prefetching and a persistent cache.
- **Settings.** `T` or `,` opens a keyboard-first settings list in the files pane's place (over the
  left of the diff when the files pane is hidden), so the diff keeps its exact geometry: themes,
  diff styles, density, layout, token emphasis, approved hunks (folded or shown) and font size,
  with a search over every entry and the cursor's detail in a footer. The list
  and its search field are two key contexts (Tab or a click into the field switches; the field takes
  everything typed). Every entry under the cursor previews over what is applied, through the
  presentation transition, always from where the lists were when the list opened, so a preview that
  had to move a list never moves the place for good; moving off it or closing the list drops the
  preview, Space or Enter applies and writes it to the configuration, and a failed write says the
  look was applied but not saved. Measured on the 60,000-line fixture in a release build, a preview
  that rebuilds the rows takes under 4 ms, so previews need no debounce. The panel keeps the text
  size and row height it opened with, so previewing a density or a font size never moves the panel.
  Opening the settings closes a picker and opening a picker closes the settings, so one overlay owns
  the keys. There are no presets bundling several settings: the individual settings reach every look
  a preset did and say plainly what each one changes, so presets were removed; an older
  configuration's `[presets]` is ignored with one note. A mistake in one `[styles.<name>]` table
  costs only that style; any configuration problem shows in the status line when the review opens,
  not only on stderr. The configuration is edited as TOML (`toml_edit`), keeping comments and
  everything it does not change.
- **Presentation changes.** The layout, the density, the font size, the narrow fallback and
  whether approved hunks fold, and previews of them, go through one transition that notes where
  every list is by row identity, stops scroll animations, drops a selection whose rows changed,
  projects the rows again and puts every list back at its row. Showing or folding approved hunks
  lays the rows out anew, so the diff finds its place by what its top row showed: the same line,
  or else its unit's header. Places kept for other files are row identities too, so a
  density change never lands a returning reviewer on another line.
- **Themes as data.** A theme is a TOML file of semantic roles (`[ui]`, `[review]`, `[kind]`,
  `[diff]`, `[syntax]`). Fifteen are built in under `crates/review-ui/themes/`, each citing its
  source palette and license: the dark carbonfox (the default), nightfox, nordfox, terafox,
  duskfox, tokyonight-night, One Dark, Catppuccin Mocha, Rosé Pine and GitHub Dark, and the light
  GitHub Light, One Light, Catppuccin Latte, Solarized Light and Rosé Pine Dawn. Light themes whose
  source defines no diff backgrounds derive them by blending the base a fifth of the way to red
  and green, as nightfox's light palettes do. Every meaning keeps one color family in every
  theme, and every fill the theme file does not name that carries a meaning, such as a mark,
  a moved line or the selection, is one of its colors made a few fixed steps lighter or darker,
  its hue kept ([ADR 16](adr/0016-meanings-keep-their-color-and-tints-derive-from-them.md)). Files in
  `$XDG_CONFIG_HOME/code-review/themes/` add themes or replace a built-in one of the same name.
  `[theme] name` picks one, and the settings list previews and applies them. `[ui] note`, the
  theme's yellow, colors notes: italic text and a bar on the band, so a note
  never reads as code; a theme file without it gets One Dark's yellow. Themes carry no notion
  of light or dark and the app does not follow the system appearance: the reviewer picks a
  theme, and review-gui keeps gpui-component's own widgets dark whichever it is, but for
  the scrollbars' thumbs, which take the theme's faint text color. The app is
  monospace throughout.
- **State model.** What is shown derives from a snapshot (one history, one pinned revision) and
  caches keyed by blob identity, so reloading never pairs new changes with old text. Every row
  names its hunk explicitly or none. A mark captures its exact units and revision when the
  reviewer acts and shows at once as pending; marks are saved one at a time in the background,
  and each completion rebuilds the view from the current selection, so a slow save never acts on
  what is shown now. The engine refuses a mark against a revision that is no longer current. A
  newer revision is announced in the status bar and never switched to by itself: `r` or `R` switches to
  it, or fetches when there is none. Language-server requests have deadlines.

#### Implementation

- **Stack.** `gpui-pre` 0.3.9 and `gpui-component` 0.8.0, both Apache-2.0. 0.9.0 and 0.8.1 are
  newer but still inside the repository's 14-day dependency cooldown; move to 0.9.0 (which uses
  `gpui-pre` 0.3.11) once it clears. `gpui-pre-platform` is built with the `wayland` feature only,
  so the Linux build links nothing from X11 and needs only `libxkbcommon-dev` and
  `libfontconfig-dev`.
- **One tree-sitter.** The graph links exactly one tree-sitter runtime, the romnn/tree-sitter fork
  (v0.27.2 with the parser's explicit-frame stack fix and the query extension tree-house calls),
  patched in for `tree-sitter` and `tree-sitter-language` alike, so review-core's proof,
  illumine's tree-house and every grammar share one runtime and one `LanguageFn`, and
  review-core and illumine link one package of each grammar crate
  ([ADR 3](adr/0003-tree-house-highlights-a-curated-set-and-bat-the-rest.md)). tree-house's fork
  compiles no C of its own, and `gpui-component`'s tree-sitter highlighter is an optional feature
  that stays off. `crates/review-ui/tests/one_runtime.rs` checks the locked graph.
- **Syntax highlighting.** [illumine](https://github.com/romnn/illumine) highlights, in two tiers
  chosen per language in its manifest (`review_ui::syntax`,
  [ADR 3](adr/0003-tree-house-highlights-a-curated-set-and-bat-the-rest.md)):
  a curated set of 35 languages parsed by tree-house with their tree-sitter grammars and Helix's
  queries, injections and locals included, and bat's syntaxes through syntect for every other
  file. Six of them are template languages (Go templates, Helm, Jinja, ERB, EJS and Twig),
  whose literal text is highlighted as the language of the file they produce, in either tier:
  `values.yaml.gotmpl` as YAML, `nginx.conf.j2` as bat's nginx. illumine's build script fetches
  the grammars beyond the linked grammar crates at the commits Helix pins, and the queries at
  the manifest's Helix commit, so the first build of each illumine revision needs network. An
  injection tree-house has no row for, such as a Kotlin fence in Markdown, goes to bat over
  exactly its ranges. Each
  version of a file resolves its syntax from its own path and text (file name, glob and
  extension, in the registry and then bat, then the `#!` line), and is highlighted once per blob
  and resolved syntax, its breadcrumbs' scopes included, within a budget of two seconds of the
  highlighting thread's CPU time, past which the rest stays plain and the file's header says
  so. Files are highlighted one at a time in the
  background after the first frame, the selected one first, each landing on its own; added and
  unchanged lines take the head's colors, removed lines the base's, and a line as it was
  reviewed those of the head it was reviewed in.
- **Scope breadcrumbs.** `review_core::scope` finds named scopes (`impl Ledger › fn apply`,
  `class Parser › def parse`, `func (*Ledger) Apply`, `[package]`) for every supported language,
  and `RevisionView::scope` gives a unit's breadcrumb, read from the head, or from the base for a
  deletion-only chunk. Each hunk header shows it.
- **Rendering.** `review_ui::rows` lays out single-line rows for the selected file from the
  engine's answers: collapse reasons, moves, what changed since a review, display hunks and notes. Front ends never
  decide these themselves. review-gui draws them in a `uniform_list`; `gpui-component`'s editor
  and its diff view are not used: a uniform list of prepared rows is the simplest thing that
  stays smooth at 50,000 lines. Walkthrough steps stay in the engine and the CLI; the apps order
  by files.
- **Go to definition.** A minimal synchronous stdio JSON-RPC client (`review_ui::lsp`) speaks
  `initialize`, `didOpen`, `textDocument/definition` and `didClose` to rust-analyzer (and, if
  installed, gopls, pyright and typescript-language-server) running in the checkout, as a
  background job of the model; a reader thread lets every request time out. Zed's `lsp` crate was
  the alternative, but it is async on Zed's executor and pulls in its settings, fs and http
  layers; one request type does not justify that. The server keeps running across captures, and
  each question opens the file with its text and closes it once answered, so the server holds no
  text of the client's and reads every file from disk, never answering about text a file no
  longer has.
  rust-analyzer runs with its builds on, so build scripts, proc macros and `cargo check` run, and
  `cargo metadata` and `rustc` run under the checkout's Cargo configuration, which can name any
  program as a `rustc` wrapper. Running a language server in the checkout is therefore arbitrary
  code execution, and it is gated on trust (below). Stopping a server asks it to exit, so it stops
  what it started itself, and after two seconds at most kills its process group, which it leads,
  so the Cargo and build processes it started there stop with it. The
  definition opens in the file buffer; `Ctrl+O` goes back. `[lsp] enabled = false` keeps every
  language server from starting, trusted or not, for reviewers who would rather not give
  rust-analyzer the memory; `g d` then says it is off.
- **Trust.** No tool that can execute the reviewed code starts unless the checkout is trusted.
  `Review::trusted` and `Review::set_trusted` in `review-core` store the decision as a `trust`
  event in the log of the checkout's review, so every front end shares it. Without a decision,
  no checkout is trusted: a working tree or a local branch can hold someone else's code as well
  as a pull request, for example one made by `gh pr checkout`. In both apps, `g d` on an
  untrusted checkout asks the trust question, as `Ctrl+T` does, which says what will run and
  trusts on `c`, or revokes trust and stops the language servers. A review of a range or a pull
  request has no code on disk to trust, and both keys say so. Trust is read and decided in the
  background and shows as checking meanwhile, when nothing starts; a revocation that cannot be
  recorded stops the servers all the same and keeps the window untrusted, saying the stored grant
  may still apply when the review opens again
  ([ADR 14](adr/0014-only-background-work-reaches-the-engine.md)).
- **Window chrome.** gpui asks for server-side decorations; GNOME has no `xdg-decoration`, so
  the window falls back to client decorations and review-gui draws its own square title bar
  (`app/chrome.rs`): the title, a drag area, minimize, maximize and close. As in Zed's
  `platform_title_bar` on Linux, a press arms a move and the first motion calls
  `start_window_move`; the armed state lives on the app, not in the frame's closures, because a
  re-render between press and motion would otherwise drop it. A double click toggles maximize and
  a right click opens the window menu. The QA sway forces client decorations so screenshots show
  the same bar.
- **File change kinds.** `FileStatus::change` (`FileChangeSummary`: git's kind, noise,
  formatting-only, moves, entry changes such as binary or mode) and its `FileTone` come from
  `review-core`. The tree shows the kind as a colored letter; the diff header spells out the
  details.
- **Layout.** Fixed row heights and fixed-width columns, so folding, marking and moving the
  cursor never shift anything else, and no pane animates its width; square corners throughout; a
  4 px grid with 12 px side padding; pane headers line up on one hairline. Nothing that holds
  text has a fixed pixel size: columns are sized in cells of the monospace font, whose advance is
  measured at startup (the line-number gutter is five code cells, the sign column one and a half,
  the tree's indent two cells a depth and its marker one cell and a cell of space, as in a
  terminal, and its state column one and three quarters), bars are one line of
  their text plus a grid step, and counts are padded to their widest, so nothing overlaps, clips
  or wraps at any font size from 9 to 40 px (zoom and `--font-size` clamp to that range). Where
  room runs out, long text truncates with an ellipsis (paths from their start) and whole
  lower-priority parts make way: the file header drops its file length, line counts, then its
  meter for its path. Only the
  title bar and its buttons keep the platform's fixed size, so previewing a font size never moves
  the settings panel. The files pane is as wide as its tree's widest row needs, every folder
  open so folding and filtering never move it, at least 24 text cells and at most a quarter of
  the window, a long name cut in its middle; it follows the files as they change, a live working tree's included. Dragging its
  divider sets a width of its own and a double click fits the tree again (limits keep it at
  most a quarter of the window and, within that, at least 180 px and 16 text cells wide and the diff
  at least 400 px wide). While the settings panel is open, the pane is measured at the text
  size it opened with, so previewing a font size moves neither the panel nor the diff.
  `Ctrl+B` hides the pane, and
  the width, or `"fit"`, is remembered in the `[layout]` table of the configuration. The pane
  has no header, since the window's title names the review: at its top two progress lines show
  the files and the hunks reviewed, each a bar, done of total, and the whole percent, rounded
  down so 100% means all of it; in a narrow pane the bar makes way first, then the percent, then
  the label. While a filter narrows the tree, a line under them shows it and how many files it
  leaves (`/engine  3/17`).
- **Scrolling.** `review-gui --bench-scroll` scrolls every row of every file of the review once,
  file after file, 30 rows per frame, and prints frame-interval and per-frame build-time
  percentiles. On the perf fixture (25 files, 90,000 rows) the app's work per frame is about
  1.4 ms at the median and 3.6 ms at p99 in a release build.

### review-ui: the shared model

review-gui began as one gpui crate. To run the same review in a terminal without a second
implementation of its behavior, everything that is not drawing or platform input moved into
`review-ui`, which knows no UI toolkit. review-gui and review-tui are views over it: each maps the
model's state onto its surface and its input onto model calls, and runs the effects the model
queues. Anything the two apps share that is not engine logic belongs here; engine logic still
belongs in `review-core`, so that the engine stays usable on its own.

- **License.** `review-ui` is GPL-3.0-or-later, the license of the apps it is the shared model of:
  both apps link it, and `cr` contains the terminal app. It highlights through illumine
  (MIT OR Apache-2.0), which embeds Helix's queries, MPL-2.0, unmodified, and whose notices of
  them, the grammars, tree-house, bat's syntaxes and its palettes are `THIRD-PARTY-SYNTAXES`,
  which release archives ship. `review-core` stays MIT OR Apache-2.0.
- **Model.** `model::Model` is the whole review window apart from its drawing: the snapshot on
  screen, the selected file and hunk, the mode, marks waiting for the engine, folds, find,
  pickers, settings and the file buffer. It is shaped like model-view-update: input arrives as an
  `Action` (`Model::dispatch`) or a typed call, and a front end changes the model only through
  `Driver::update`, which runs the model's after-update step (saving folded folders when they
  changed, and quitting once nothing is left to save) so no change can skip it, and hands it
  what jobs and timers produced through `Driver::complete`. Once the app closes,
  `Driver::update` runs nothing, so no input of any kind acts.
- **The engine handle.** The review, the watch on the working tree and the language servers
  sit behind one handle in `model::engine`, which the model can neither look into nor clone:
  all it can do is queue a background job that runs with them, whose outcome comes back as
  plain data, so no code on the UI thread compiles that blocks on git, the event log or a
  server. The opening job assembles it, the title and paint read a
  plain copy of the review's `ReviewMeta`, and wherever the last holder lets go of it, whatever
  blocks to stop goes to a thread of its own
  ([ADR 14](adr/0014-only-background-work-reaches-the-engine.md)).
- **Quitting.** `Model::quit` queues the `Quit` effect only once the marks and decisions on trust
  queued and in flight and the folded folders are saved and then the engine stopped (its
  language servers and its watch), saying so on the status line meanwhile, and while
  it waits it refuses new marks and decisions on trust with a note, so what it waits for only
  shrinks. Once the engine starts to stop, the driver takes no input and no capture shows any
  more. Who asks decides what a failure does. The reviewer (`QuitKind::Interactive`: `Quit` or
  `CloseWindow` from a key, a window's close button or the compositor's close request) sees the
  status line, so a mark that fails to save, or a revocation of trust that fails to record,
  stops the quitting and its failure stays in view. Nothing the
  reviewer marked is ever dropped: asking again while the app waits changes nothing, so a held
  `q` or a double click on the close button cannot lose an approval just made. Nor does it
  leave over a failure no frame has shown yet, as keys can come faster than frames over a slow
  connection: it closes the sheet that covers the status line, if one does. Asking again
  after a failure stopped the quitting, which the status line offers, waits for the marks still
  queued as an unattended quit does, so however many marks fail, two quits leave. A shorter
  wait is not worth a mark lost to a key pressed twice, and a save is never cut short anyway,
  since it holds `review.lock` and appends to the event log. A new mark after a failure makes
  the next quit an ordinary one again. Nobody sees an unattended quit (`QuitKind::Unattended`:
  a terminal's signal, hang-up or lost input, or QA mode's input ending), so no failure stops
  it: every queued mark is still tried, the log keeps each failure, and the app leaves once
  they settle. QA mode's `quit` quits as the reviewer
  does, answering the command that made it quit first.
- **Text as it shows.** `paint::display` is the one definition of how a line of text shows on
  a grid of cells, which every width the model computes (pan extents, the buffer cursor's cell,
  the widest row) follows and both front ends draw: grapheme clusters in the cells
  `unicode-width` gives the whole cluster, as ratatui's buffer assumes; tabs as four spaces; C0
  controls and DEL in caret notation and C1 controls as `<9b>`; and the characters a renderer
  may draw as nothing (bidi controls, zero-width characters, variation selectors, tag
  characters, Hangul fillers, line and paragraph separators) as their code points, such as
  `<U+202E>`, so no code can hide or reorder itself (Trojan Source). An emoji keeps the joiners
  inside it and an emoji presentation selector (VS16) right after a pictograph or inside a
  keycap such as `1️⃣`; every other joiner and VS16, so `isAdmin` followed by a selector never
  looks like `isAdmin`, the tags of subdivision flags and ideographic variation selectors show
  their codes. The text presentation selector (VS15) always shows its code: all it can change
  is how wide an emoji draws, where `unicode-width` gives one cell and most terminals two. review-tui draws
  everything through it; review-gui draws code, notes, paths and pull-request text through it,
  mapping highlights and the mouse between the source's bytes and the shown text.
- **Effects instead of async.** The model never runs anything itself. It queues `Effect`s, which
  `Driver::update` and `Driver::complete` hand back for the front end to run: `Spawn` a
  background job, a wait for the working tree included, `After` a
  delay, `Copy` and `CopyPrimary`, the window `Title`, `Fullscreen`, `Quit`, `Log` a diagnostic, and `ScrollSheet` for the overlays each front end lays out itself.
  A front end can only start a job (`Job::start`), in both apps; the model's tests run them in
  place. So the model needs no async runtime and no executor of either toolkit.
- **One pool for the finite work.** Jobs that run to their end go to the app's one pool of
  worker threads (`model::pool`), one per core and two at least, started as jobs need them.
  Each names its lane as it is queued, and a worker takes the oldest job of the most urgent:
  `Selected`, what the reviewer looks at (the opened review, the analysis of the revision on
  screen, the selected file's text, read by one outstanding read that takes the file selected
  as it starts, its highlights and preview, a picker's search), then `Shown` (the other
  files' texts, a few at a time, and their highlights, captures and the watch's start,
  readings of trust), then `Background` (the review's verification, fetches, lookups of pull
  requests), which never takes the last worker. A wait for the working tree or a language
  server, a save, the jobs that stop the engine or end the review in the window, and the watch
  on the grant run on threads of their own, which nothing in the pool holds back
  ([ADR 14](adr/0014-only-background-work-reaches-the-engine.md)).
- **Completions.** A job (a `Send` closure) or a timer hands back a `Completion`: a typed
  outcome and the subject it was computed for, which the front end gives back to
  `Driver::complete` on the UI thread. `spawn` and `after` take the subject, so no job or timer
  can start without naming it: a preview's number, a picker search's generation, a picker, the
  buffer, revision and trust epoch of a definition lookup, a revision, or the trust epoch a
  reading of trust was taken in.
  `Model::complete` first ends what marks the job as running, then checks the subject against
  what shows in one place, and only a current outcome reaches its handler, so no handler sees a
  stale one. An outcome that must land whatever changed says so by name, `Always` with its
  reason: the opening, a save of marks, decisions on trust or folded folders, whose failure must
  reach the reviewer and which quitting waits for, a refresh, which only adds newer history,
  blob texts and highlights, keyed by content (highlights by blob and the syntax it resolved
  to), and stopping the engine.
- **Geometry and scrolling.** The model owns every list's offset, in rows. Each frame the front
  end measures a `frame::Geometry` once, plain data in its units (logical pixels or cells): the
  diff pane's and lists' widths, the narrower half of a side-by-side row, each list's height and
  the code size the lists were laid out at. It hands it to the layout phase (`Model::layout`),
  which resolves pending scroll requests against the real viewports; the front end mirrors the
  offsets into its own scrolling and turns wheel and scrollbar input into calls on the model.
  The model never asks the front end for anything: it works out its `Grid` (row height, cell
  width, half cells, viewports), the rooms and the pan extents from the last geometry and the
  `frame::Sizes` of a `Scale`, a pure function of the code size, density and settings text size
  that the front end hands it once (the rows, cells, gutters and the bars around each list).
  So a zoom or a font size's preview keeps the reviewer's place against the viewports the next
  frame will have: each viewport grows by as much as its bars shrink. gpui lays its lists out
  only after a frame is built, so review-gui measures the lists' bounds of the frame before and
  checks after gpui's layout whether they changed (a resize, a bar coming or going, a list's
  first layout); if so it lays the frame out once more. review-tui lays out its panes itself
  before the layout phase, so it never needs that second pass. What needs a list's width waits
  for it rather than working against none: the buffer's cursor, shown sideways before the buffer
  list's first layout, is revealed by the first layout phase that has its width. Keeping places
  as rows is what lets presentation changes, side by side and both front ends share one scroll
  arithmetic.
- **Keys.** `keymap` is the one table of actions and default keys, with `[keys]` overrides.
  `keys::Matcher` is a port of gpui-pre 0.3.9's keystroke grammar (`Keystroke::parse`), typed-key
  matching (`Keystroke::should_match`) and key dispatch over a context stack, so multi-key
  sequences, pending timeouts and precedence behave the same in a terminal as they did when
  review-gui bound its keys in gpui; review-gui's tests run gpui and the port over the same keys.
  Unlike gpui, a focused text field owns the keys that type, before any binding, so a sequence
  works there only with keys that type nothing, such as `ctrl-x ctrl-s`; the keymap alone binds
  Copy, and in a text field it takes the field's selection first.
  `line_edit` gives a terminal's text fields the editing keys of gpui-component's input.
- **Drawing decisions.** `paint` decides what every piece shows and in which colors (palettes,
  hunk headers, gutters, bars, the tree, pickers, settings, the overview), with colors that keep
  their alpha; the front ends decide only placement. So the same review looks the same in both,
  and a terminal composites translucent layers itself (`paint::flatten`).
- **What a front end can do.** `front_end::FrontEnd` (`Window` or `Terminal`) states its
  `Capabilities`: a code size that can change, a window of its own and smooth scrolling. The
  model offers only what the front end can honor: an action it cannot (zoom, fullscreen and
  closing the window in a terminal) is left out of the keymap and does nothing when dispatched,
  and the settings list has no font sizes in a terminal.
- **Starting and QA.** `launch` holds the command line both apps take to name a review, loads
  the configuration and opens the review, in the model's opener behind the first frame; `qa`
  writes QA mode's `state` answer from the model and asks the front end only for its geometry,
  so a QA script's expectations read the same in both apps apart from the numbers.
- **Shared configuration.** One configuration file serves both apps; each keeps only the files
  pane's width apart (`[layout] sidebar` in logical pixels, `tui_sidebar` in cells, or `"fit"`
  in either), and only review-tui reads mouse settings, from `[tui.mouse]`: review-gui always
  has the whole mouse. A leftover top-level `[mouse]` sets nothing and is named as moved. Saved view
  state is shared under the name `review-lite` (see "Storage").

### review-tui

The terminal app, which `cr` runs without a command (and the unreleased `review-tui` binary the
QA scripts drive), draws `review-ui`'s model in a terminal and works as review-gui does: the same keys
and `[keys]` overrides, configuration file, marks, folded folders, themes, diff styles, pickers,
settings, find, file buffer, overview and `?` sheet, and mouse selection. A drag selects text
inside one pane, an overlay being one, and copies nothing by itself; while an overlay is open, a
copy takes only a selection in it; `y`, a right click, Ctrl+C or Ctrl+Insert copy it
to the clipboard and the primary selection (Ctrl+Shift+C and Super+C too, where the terminal
passes them on rather than keeping them for its own copy, as Ghostty's `performable:` binding
does and Alacritty cannot), Esc drops it, and the bar dims `y copy` while nothing is selected.
`[tui.mouse] copy_on_select = true`, in the configuration file only, copies as a drag ends, as
in micromux. The rest of `[tui.mouse]` says what else the mouse may do, each part on by default:
`select` (selecting text, and the right click that copies it), `navigate` (every click that acts
on what it lands on: files, hunks, gaps, the buffer's cursor, picker entries, settings, the
divider) and `scroll` (the wheel and the scrollbars), while `enabled = false` turns them all off,
and review-tui then leaves the mouse to the terminal, whose own selection works. The model
checks each part at its mouse entry points, and `y` copies while
the files have the keys, since a press in the diff leaves them there without `navigate`. A copy goes to the terminal through OSC 52, which also works
over ssh, and on a local session also to `wl-copy`, `xclip` or `xsel` (`pbcopy` on macOS), in a
process group of its own, since terminals such as GNOME Terminal ignore OSC 52, as micromux
does. On GNOME the X11 tools go first: GNOME offers no Wayland clipboard to a program without a
window, so `wl-copy` maps one for a moment there, which flashes in the dock, while the X11
tools copy through XWayland with a window that never shows.

- **Stack.** ratatui 0.30 with its crossterm 0.29 backend. ratatui was chosen over lower-level
  crates such as crossterm alone or termwiz because it already gives a cell buffer and diffs
  frames, so only changed cells reach the terminal; none of its widgets are used. Each frame is
  written cell by cell into ratatui's buffer from `paint`'s pieces, only the rows on screen,
  every cell with opaque colors composited as gpui blends them. Without 24-bit color
  (`COLORTERM`), cells get their nearest xterm colors, with derived fills kept distinct
  where they meet.
- **Terminal.** While the review shows, the terminal is in raw mode on its alternate screen,
  with the mouse, bracketed paste and, where supported, the kitty keyboard protocol's
  disambiguation; every frame is wrapped in synchronized output. Quitting, panics and a failed
  take-over give back exactly what was taken, ending synchronized output first. On Unix,
  signals come only from outside, since raw mode keeps the terminal's keys from sending any, so
  Ctrl+Z does nothing: `SIGHUP`, `SIGINT` and `SIGTERM` quit unattended (see "Quitting" under
  review-ui), once the marks queued and in flight are saved or have failed. A second one
  lets the app quit and exit as it would, but exits three seconds later whether or not it
  did, and a third exits at once, so neither a save stuck on another process's `review.lock`
  nor a terminal or standard error that takes nothing keeps the app alive. Signals count as
  the signal thread sees them, since the system merges repeats and hands waiting ones over in
  no fixed order. The normal way out and the forced one claim the exit once, and the first to
  claim it exits; the forced one logs whether marks were left unsaved. Raw mode comes back
  first on every way out, before anything is written to the terminal, and once a forced
  exit claimed the exit nothing takes the terminal again, not even a resume. The signal thread never
  writes to the terminal itself: to exit, it gives the terminal back and replays the log on a
  thread of its own and exits after at most half a second whether or not they finished,
  without flushing. The app has no suspend of its own: stopping a program from inside it freezes
  it for good when its process group is orphaned (as when a terminal, `tmux` or `ssh` starts it
  directly), and could stop it while a save holds `review.lock`. A stop from outside
  (`SIGTSTP` or `SIGSTOP`) is left to its default action and stops the app as it is; when it
  continues (`SIGCONT`), it takes the terminal again, raw mode included, and redraws it whole.
  A terminal that can no longer be drawn to, and input that ended, quit unattended too.
  On Unix, a terminal hang-up wakes the app even when there is no signal, so an idle session
  still saves and exits.
- **The review at once.** The checkout's review shows its last recorded revision as soon as it
  opens, once its lease, maintenance and archive checks are done, and checks its review state
  behind it ([ADR 13](adr/0013-a-capture-shows-with-the-next-frame-and-keys-act-on-the-last.md)).
  This pending view reads nothing derived: the log's last complete revision record
  (`Review::last_recorded`) and that revision's analysis when the cache holds it in this
  version's format (`Review::cached_analysis`), or after a format change the files one
  comparison of its trees without renames finds (`Review::changed_files`), while a job analyzes
  the revision (`Review::analyze_recorded`). The reviewer moves between the actual files and
  reads their changes in full, from the selection saved with the review; the files pane says
  "Last recorded revision · checking review state", nothing counts, folds, approves or shows
  what changed since a review, and no review key finds a unit to mark, since only a verified
  `Snapshot` has a view. One job then verifies the review as opening did before, in the pool's
  background lane: the history, read on from what the pending view read of the log, taking the
  analysis rather than computing it again, then a confirmed capture on top, or its last
  recorded revision while git is busy or cr's data is full. Meanwhile the bottom bar says
  `Checking review state 37/100`, the revisions the replay finished out of all it reads
  (`Review::history_reporting`), the analyses done after a format change, its count padded to
  one width and drawn with the frames drawn anyway and four times a second. The analysis and
  the verified review each show with the next frame, keeping the selected file. A review with
  no recorded revision opens as before, its panes empty while its first capture runs, and a
  verification that fails says why over the pending view, which stays.
- **First frame.** The first frame shows before the review opens: the files pane and the diff
  pane with their headers, empty, the status line saying "Opening…" and the key
  that quits, without the review keys, which do nothing yet; an overlay opened meanwhile, such
  as the settings, shows its own keys. The tree and then the diff fill the panes as they land,
  with no card in their place. Keys typed meanwhile act on it, and the review shows with the
  frame after it opened
  ([ADR 13](adr/0013-a-capture-shows-with-the-next-frame-and-keys-act-on-the-last.md)). A review
  that could not be opened shows why, and `cr` exits with an error once the reviewer quits;
  quitting while the review still opens is no failure. The kitty keyboard protocol's flags are
  pushed as the terminal is taken over, without asking whether it speaks the protocol, which a
  terminal without it ignores, but for the Linux console (`TERM=linux`), which is asked
  nothing; nothing waits for an answer from the terminal
  ([ADR 12](adr/0012-every-key-a-terminal-sends-is-a-press.md)).
- **Where a terminal differs.** No zoom, font size, fullscreen or smooth scrolling, and no
  scrollbars. The files pane fits its tree as in the window, within a quarter of the terminal and
  leaving the diff 44 cells, and its width is its own `[layout] tui_sidebar`, in cells. A paste
  goes
  only into a text field taking typing, never in as keys. A terminal has no title bar the app
  can count on, so the files pane keeps a header naming the review: a pull request's number and
  head branch (`#128 feature/reconcile`), or the range (`main..feature`, `main..working tree`);
  in a narrow pane the branch is cut first and the number always shows, and while a filter
  narrows the tree it shows at the header's right with how many files it leaves
  (`/engine 3/17`), taking room from the branch.
- **Fetches.** Nothing may prompt over the review. Only a fetch or `gh` reaches a remote, since
  every other git command may use no transport, so every fetch and `gh` command run for the
  review, the fetch that opens a pull request included, runs as `Repo::forbid_prompts` has it.
  On Unix each runs in a session of its own, without the controlling terminal that git, ssh and
  credential helpers prompt on (`/dev/tty`), which holds whatever command runs ssh, a shell
  wrapper included; on Windows a fetch starts detached from the console (`DETACHED_PROCESS`),
  and so does the ssh git starts, and `gh` on a console without a window (`CREATE_NO_WINDOW`),
  which the git it runs shares instead of opening windows of its own. None asks an askpass
  helper either, which would prompt in a window while the review waits: `GIT_ASKPASS` is empty,
  which git asks before `core.askPass` and `SSH_ASKPASS`, and `SSH_ASKPASS_REQUIRE` is `never`.
  git's own prompt is off in every front end (`GIT_TERMINAL_PROMPT=0`). The other git commands
  keep the terminal and start as fast as the platform spawns a process, since a session of its
  own costs each a full fork. A fetch that would have to ask for a passphrase, a password or a
  new host key fails, and the review shows why it could not be opened; an ssh agent or a
  credential helper that does not prompt answers as usual. A program told the terminal by its
  name, as gpg's pinentry is through `GPG_TTY`, can still open it.
- **Diagnostics.** Nothing may be written over the screen, so diagnostics go to
  `$XDG_STATE_HOME/code-review/review-tui.log`, each with its time and the checkout, pull request
  or range it is about, and are printed again on standard error once the terminal is back.
- **Images.** A changed image's comparison (see "Changed images" under review-gui) shows
  through `ratatui-image` with its default features off, only where the terminal is known to
  show images, without asking it anything
  ([ADR 12](adr/0012-every-key-a-terminal-sends-is-a-press.md)), and where the system reports
  the cells' size in pixels. kitty and Ghostty, named by `TERM` (`xterm-kitty`,
  `xterm-ghostty`), get the kitty graphics protocol's Unicode placeholders; WezTerm, named by
  `TERM_PROGRAM`, gets iTerm2's inline images, since it draws no placeholders. Inside tmux, a
  bounded `tmux display-message` that only reads says whether the one client attached runs
  kitty or Ghostty with 24-bit color and the pane already passes escape sequences through
  (`allow-passthrough on`). It is read again, its whole call bounded, only when the app
  regains focus, which it asks the terminal to report, or is resized; when another client has
  attached, as after a detach, every image is prepared and sent afresh, or none shows when the
  new client's terminal shows none. tmux passes focus on only with `focus-events on`, its
  default being off: without it, a reattach from another client shows images only after a
  resize, a known limitation, as is a tmux `after-display-message` hook that resizes the
  pane, which can make the readings repeat. The terminal is taken to be at the far
  end of a slow connection, always, so a version is never sent as it is: a preview of it, resized to
  the pixels of its cells, at most 512 Ki of them, goes out as a PNG of at most 256 colors and at
  most 128 KiB in base64, which gives up pixels until it is within them and which the terminal scales
  to the version's cells. The colors are reduced by how far apart they are, which favors those that few
  pixels have, such as the tint of a change. The changed pixels are counted on the
  versions themselves, never on a preview. Previews are made on a thread of their own, one preparation at a
  time, so moving past a file sends nothing of it; a frame draws a
  version's image only when it was prepared for the raster on screen, the cells it has now and
  the terminal attached, over the finished frame and only while no overlay lies over the pane,
  and showing the changed pixels prepares the head again, never the base. Placeholders and
  inline images go as soon as anything draws over their cells; the terminal drops a kitty
  image's data in the frame that sends its replacement, or once no comparison shows, and every
  image as the app quits, a panic and a second signal included. Checked in Ghostty 1.3.1, directly and in tmux with
  passthrough, a split pane and a 180-cell wide image included: a preview smaller than its cells
  fills them, as its placement names them, and the narrow images of ghostty#13056 do not occur.
  With passthrough off, nothing would show, so the file keeps its
  binary line. Checked in WezTerm 20240203 and 20261125-182040-7d0eb968: both draw the kitty
  placeholders as missing glyphs, with the image at the cursor, and iTerm2's inline images and
  sixel where they belong, iTerm2's going with the cells drawn over them on a toggle, a file
  switch, Help and a resize. Under tmux, WezTerm keeps the binary line: an inline image passed
  through goes wherever tmux last left the terminal's cursor, over the files, and stays in
  pieces after Help or a file switch, since tmux never knew of it. tmux's own sixel images,
  which tmux places and redraws itself and whose support it reports as `#{sixel_support}`,
  draw in place in a probe; they would need checking against how tmux drops an image when a
  line under it is drawn.

### Demo review

`review_core::demo` materializes a built-in, deterministic sample pull request from the plain files
under `crates/review-core/demo/` into `target/demo/repo`, with its review data in
`target/demo/data`: fixed commit IDs, three revisions (revision 2 is a force-push that carries,
changes and adds units; revision 3 returns one hunk to its revision-1 form), a walkthrough and a
few marks. It covers every feature the front ends render: formatting-only files, a re-wrap with a
real edit, a plain move and a move with edits, a rename with edits, mode, symlink and binary
changes, changed images (pixels changed at one size, a resize, an added image, and a still image
that became an animation), a changed PDF (a page whose text changed, an inserted page and two
pages that swapped), deletion-only chunks and noise. `--demo` rebuilds it and opens revision 1, and
`--demo-revision N` advances to revision N keeping marks, in `cr`, review-gui and review-tui
alike. It is the shared fixture for every front end. `review_core::demo::prepare` builds any
fixture in this format, as the scenarios under `tests/scenarios/` are; only the manifest and its
trees are required: without `walkthrough.json`, `marks.json` or `pr.json` a fixture has no
walkthrough, no marks or no pull request.

### QA harness

`review-gui --qa` reads line commands on standard input (`key`, `action`, `click`, `drag`,
`hover`, `hit`, `file`, `find`, `scroll`, `pan`, `resize`, `state`, `quit` and more; see
`crates/review-gui/src/app/qa/mod.rs`) and answers each with one line once its background work is
done and a frame has rendered; `rapid <command>` answers without waiting, so a script can race
input against background work. `state` prints the visible UI state as JSON, written by
`review_ui::qa` so both apps answer alike apart from their geometry's units.
`quit` quits the way `q` does, once what the reviewer did is saved, after answering.
`scripts/qa/run.sh` (`task qa -- <script>`) runs the app inside a headless sway, feeds it a
script, checks answers with `expect` lines, waits with `exited` for an app that quits by itself
(as after `key q`) and saves `grim` screenshots to `target/qa/`.
`task qa` pins the bundled DejaVu fonts, and running `scripts/qa/run.sh` directly uses the
machine's fonts.
`review-tui --qa` speaks the same protocol (with `paste` for a bracketed paste, and positions in
cells; see `crates/review-tui/src/qa.rs`), drawing into ratatui's off-screen `TestBackend`
without sway; `QA_FRONT_END=tui` (`task qa:tui -- <script>`) makes the runner drive it, and `shot`
then has the app write its screen as text and as SGR-colored `.ansi` under `target/qa/tui/`.
An `include <script>` line runs another script in place: `scripts/qa/smoke.qa` and
`scripts/qa/smoke-tui.qa` walk the demo in each app and share `scripts/qa/smoke-common.qa`, the
checks that do not depend on geometry. QA runs keep their configuration and demo under
`target/qa/`, so they never touch the user's settings or race another front end's demo.

The documentation's screenshots come from the same harness: `task screenshots` runs
`scripts/screenshots/run.sh`, which plays `scripts/screenshots/scenes.qa` in both apps, once in
carbonfox and once in GitHub Light, and writes every scene to
`target/screenshots/all/{gui,tui}/<scene>.png` and `<scene>-light.png`. Only the images
README.md shows are committed: the script copies those into `docs/screenshots/`, reduced to a
palette with pngquant (half the size, with no difference visible even zoomed in) and recompressed
with oxipng, and deletes any other image there. review-gui is shot at a fixed 1200x750 window
at scale 2. Ghost Shot renders review-tui's ANSI captures with its embedded JetBrains Mono and
captures its Kitty image and PDF comparisons in a live terminal. The scenes leave out what reads
the clock, such as the overview's revision times, so a rerun without code changes reproduces
every image byte for byte. `task screenshots:gallery` renders one scene in every theme and diff
style under `target/screenshots/gallery/`, uncommitted, for judging themes side by side.

## Milestones

1. **M0: research and plan.** This file and [prior-work.md](prior-work.md).
2. **M1: engine and CLI.** `review-core` and `cr`, done when the acceptance tests below pass.
3. **M2: gpui slice.** The thin slice on gpui + gpui-component; built, see
   [review-gui](#review-gui). Its model since moved into `review-ui`, and review-tui draws it in
   a terminal (see [review-tui](#review-tui)).
4. **M3: zed slice.** The same slice as a Zed fork crate; built, then dropped as too heavy to
   ship.
5. **M4: grow the apps.** Grow review-gui and review-tui to the full feature set.
6. **Later:** post comments and reviews to GitHub; import historical PR pushes from GitHub's
   force-push timeline events; an MCP server over the engine for agents; more languages; in-app
   walkthrough generation; risk hints per file; CI and lint results inline.

## Acceptance tests for M1

Each runs against temporary git repositories built in the test:

- Force-push carry-over: mark all units seen, amend one chunk, rebase onto a newer base and
  force-update the head; only the amended chunk is unreviewed, shown as changed since reviewed.
- Line shift: an unrelated edit above a reviewed chunk does not reopen it.
- Duplicate edit: an identical edit added earlier in the file is new, and the reviewed one stays
  reviewed.
- Skipped revision: reviewed at revision 1, unreviewed changes at 2, more at 3; revision 3 shows the
  interdiff against revision 1, and only what changed on top of the change reviewed then.
- Base-only change: the head stays, the target branch changes the removed side of a reviewed chunk;
  the chunk is changed since reviewed, the interdiff shows the removed side, and the chunk shows
  whole.
- Deletion-only chunks carry over and reopen like others.
- Partial approval: two distant edits to an accepted addition are approved one at a time, the
  last with an ordinary `accepted` mark; a deletion and a line-ending change splice exactly; a
  run shown before another run's approval is still approved, while one approved or changed since
  is refused, and so is one from another capture of the working tree with the same revision
  number; the approved text carries along an unchanged link and is
  compared with after a changed one, a head equal to it stays open, an untrusted link shows the
  unit whole, and a whole mark replaces it.
- Ambiguity: two identical files with identical edits, renamed in a rebase, reopen; so does an edit
  repeated in a file whose context does not distinguish it.
- `unseen` on an inherited mark keeps the unit unreviewed in later revisions.
- Merge and split of chunks reopen, and notes keep their provenance.
- Re-wrapping a Rust call is formatting-only; `git diff -w` would show it.
- A file with a re-wrapped call and one real edit has no formatting-only chunk, and the real edit's
  tokens are highlighted.
- JavaScript `return isAdmin;` to `return\nisAdmin;` is not formatting-only.
- Re-indenting a Python block is not formatting-only, and neither is dedenting one statement out of
  an `if` block.
- A change inside a multi-line string literal is not formatting-only.
- An unsupported language is never formatting-only.
- A function moved to another file is one move; a block copied to two places is one move and one
  addition; a moved block with a one-line edit is expanded and shows that edit.
- A YAML block moved and re-nested is not collapsed as a plain move.
- Acknowledging a move that only partly covers a chunk leaves that chunk unreviewed.
- A mode-only change, an empty-file addition and a pure rename each produce a file unit; a mode
  change on a file with text changes adds a file unit next to its chunks.
- A renamed file keeps its reviewed chunks.
- Uncommitted work: two different captures are two revisions; the user's index is unchanged.
- Two processes recording a revision for different heads at once get distinct revision numbers and
  consistent pins.
- A writer killed mid-append leaves a log that reopens with the partial record truncated; a reader
  stopped at any byte boundary loses no complete record, including when the partial record it saw is
  truncated and replaced by a different one.
- A crash after pinning but before the revision event leaves a state from which the next attempt
  succeeds.
- A walkthrough survives a new revision: units keep their steps, new units go to "New since
  walkthrough", and stale references are dropped.
- Lockfiles and `@generated` files are classified as noise and still need a mark.
- A 50,000-line diff is analyzed in under a second in release mode.

## Open questions

- How should stacked PRs be handled: one review per PR, or a review spanning the stack?
