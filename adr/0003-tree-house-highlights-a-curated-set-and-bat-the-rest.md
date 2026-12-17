# 3. tree-house highlights a curated set of languages, and bat's syntaxes the rest

**Status:** accepted · **Date:** 2026-12-17

## Context

The apps highlighted only the eight languages of the formatting proof (Rust, Python, JavaScript,
TypeScript, TSX, Go, JSON and TOML), with Zed's `highlights.scm` run on a plain `QueryCursor`.
Shell scripts, Markdown, YAML, Dockerfiles, Makefiles and every other file showed plain, which is
not acceptable for a tool people read most of their diffs in.

The constraints were the release binary's size and build time, and the graph's one tree-sitter
runtime, which review-core's proof parses with.
The options considered were:

- **A tree-sitter grammar for every language**, such as all of the arborium crates.
  It is uniform, but about 120 MB of dense parse tables and 800 MB of generated C for 104
  grammars, compiled for six release targets, mostly for languages few reviews contain.
- **bat's syntaxes for everything**, through syntect.
  About 1 MB of data covers nearly every format, but TextMate grammars highlight worse than
  tree-sitter queries with locals and injections.
- **A curated tree-sitter tier and bat for the rest**, tunable language by language.
- **tree-sitter-highlight** as the tree-house tier's engine.
  It cannot hand an injection it has no grammar for to another engine, and Helix's tree-house
  highlights better (locals, combined injections, precedence across layers).
- **luup2's engine**: each language a sandboxed WASM module running tree-house, Neovim queries or
  nothing under wasmtime.
  It loads languages lazily and safely, but wasmtime is far heavier than this app needs today.

The curated tiers were built in review-ui and two crates of their own, and then extracted into
[illumine](https://github.com/romnn/illumine), a highlighting library for anything that shows
code, which went on to change on its own.
Every highlighting fix then had to be made in both, and the copies drifted apart.

## Decision

cr highlights through illumine, a git dependency of review-ui pinned to a release tag in the
workspace's `Cargo.toml`, its core `illumine` crate alone.
illumine owns highlighting: the languages, their tiers, detection, grammars, queries and tones,
and the palettes that color them.
review-ui keeps what is cr's: the CPU budget and how the breadcrumbs' scopes share it, the
scopes themselves, the size limit, and what identifies a highlight.

- **Two tiers, chosen per language** in illumine's manifest, `languages.toml`, each named for the
  project whose work it uses.
  - **The tree-house tier** parses a curated set of 35 languages with tree-house and their
    tree-sitter grammars and highlights them with Helix's queries, injections and locals
    included: the formatting proof's languages; JSON with comments and JSON-LD on JSON's grammar
    and hellnah's policy files on TOML's; Markdown with its inline grammar; JSON5, CEL, Bash,
    YAML, C, C++, CSS, HTML, diff, Dockerfile, Make, Just, Lua, Ruby, Java and PowerShell; and
    the template languages Go templates, Helm, Jinja, ERB, EJS and Twig.
  - **The bat tier** is syntect with bat's syntaxes, on the pure-Rust fancy-regex engine, for
    every other file; SQL and HCL are rows of it, HCL with Helix's detection, so a Nomad job file
    is HCL.
  - An injection tree-house has no row for, such as a Kotlin fence in Markdown, goes to bat over
    exactly its ranges.
  - Detection is per file version, from its own path first in both tiers and only then from its
    first line.
  - A template highlights its own syntax by its grammar and its literal text as the language of
    the file it produces, found from its name, chezmoi's source names and its first line.
  - How a language is chosen, detected and tuned is illumine's decision, recorded in its
    repository.
    A change to it is made there, released, and taken by moving the tag.
- **cr's layer**, `review_ui::syntax`, is thin:
  - It resolves a text's syntax as illumine does, and maps the grammar crate the resolved
    language links to the formatting proof's language that parses the same crate, whose named
    scopes review-core finds for breadcrumbs.
    `tsconfig.json`, JSON with comments, has JSON's scopes, and hellnah's policies TOML's.
    Markdown, whose named scopes review-core does not find, templates, whose template syntax
    breaks the produced language's parse, and languages on illumine's other grammars or bat's
    syntaxes have none.
  - It asks illumine whether a path names a template, so the data view leaves a Helm chart's
    `templates/*.yaml` to the diff: its text is YAML only once it is rendered.
  - A text larger than the blobs the engine reads as text, 8 MiB, stays plain, without scopes.
- **Identity:** highlights belong to a blob and the syntax it resolved to, not to the blob alone,
  so the same blob under two names, or renamed across languages, highlights as each name.
  The resolved syntax, a template's data language included, is part of that identity.
  Text stays cached by blob.
- **Budget:** one deadline per highlighted blob, two seconds of the highlighting thread's CPU
  time (`syntax::BUDGET`), covers the breadcrumbs' scope parse and illumine's parsing,
  injections, queries and bat; what is left when it runs out stays plain, and the file's header
  says highlighting stopped early.
  It counts CPU time, not wall time, so a machine busy with other work makes highlighting later
  but never leaves a file plain, while a pathological file still stops.
  The deadline is created inside the one synchronous call that highlights, on the thread that
  does, since it reads that thread's clock.
  The scopes come first, all or nothing and usually quick, within at most half the budget, and
  breadcrumbs stay empty when they do not finish; the highlighting, which keeps whatever it
  finishes, takes the rest of the same `illumine::Deadline`, at least half.
  review-core's scope parse takes only a check that says when to stop, so it stays free of
  illumine and its clock.
  review-core's scope walk keeps its own stack, so a deeply nested file cannot overflow a
  worker's.
  Files are highlighted one at a time, each landing on its own, so one expensive file holds up
  only itself, and work for a revision no longer shown stops after its current file.
- **Colors:** a built-in theme's code colors, its background, text, faint text and syntax colors,
  are illumine's palette of its name, and its file holds only cr's own colors: the bars, the
  meanings and the window's chrome.
  A user theme holds all of its colors, so one named like a built-in theme replaces it whole.
- **One tree-sitter runtime**, from the romnn/tree-sitter fork (v0.27.2 plus three commits),
  patched in for both `tree-sitter` and `tree-sitter-language` in the workspace's
  `[patch.crates-io]`, so review-core, illumine's tree-house and every grammar share one runtime
  and one `LanguageFn`.
  It is a fork because it carries the parser's explicit-frame stack fix, which stops ambiguous
  grammars from overflowing the native stack, `highlight_with_included_ranges`, and the query
  extension tree-house calls.
  illumine's workspace carries the same patch, which Cargo reads only at the root of the
  workspace it builds, so cr's root carries it for illumine too.
  illumine links the formatting proof's grammar crates, tree-sitter-md for Markdown among them,
  at the versions review-core links, so the graph has one package of each and the binary links
  each grammar's C once; the grammars only illumine highlights with are compiled by its build
  script, and none of them is a linked one.
  A test in review-ui (`tests/one_runtime.rs`) checks the locked graph: one `tree-sitter` and
  one `tree-sitter-language` by package ID, both from the fork, no other package with
  `links = "tree-sitter"`, and one package of each grammar crate, which depends only on
  `tree-sitter-language`.
- **Grammar sources:** illumine's build script fetches the grammars beyond the linked crates at
  the exact revisions Helix pins, and Helix's queries at the manifest's commit, with `git` into
  `_cache/` in illumine's checkout under `$CARGO_HOME/git/checkouts/`, and checks every entry
  against the manifest on every use.
  - The first build of each illumine revision needs network, as `cargo install --git` does.
  - `CARGO_NET_OFFLINE=true` builds from the cache and stops at once instead of fetching, and
    `ILLUMINE_GRAMMARS_DIR`, an absolute path, points at sources prepared with illumine's
    `task grammars:fetch -- --into <dir>` for a build that never has network, such as a
    distribution's.
  - CI's Rust cache keeps Cargo's git checkouts, illumine's with its cache among them; the
    release container builds with its own Cargo home and fetches.
- **Licenses:** Helix's queries are MPL-2.0, which the GPL-3.0-or-later review-ui may use.
  `THIRD-PARTY-SYNTAXES` is `illumine::notices()`: where Helix's queries come from and their
  license, tree-house, the tree-sitter runtime and the linked grammar crates, the grammars
  illumine compiles with Jinja's queries, bat's syntaxes and the palettes.
  A test keeps it current, `task third-party` writes it again, and release archives ship it.
- **Rejected:**
  - Keeping review-ui's own copy of the highlighting beside illumine, which made every fix twice
    and let the two drift.
  - Keeping the built-in themes' syntax colors in cr, a second copy of illumine's palettes.
  - illumine-html, its CLI and its preview proxy, which cr does not need: the apps draw the
    spans themselves.

## Consequences

- Every common file type is highlighted out of the box, and fenced code in any language bat
  knows.
- Helm charts, helmfiles, Ansible and chezmoi templates, ERB, EJS and Twig views highlight both
  their template syntax and the file they produce.
- A highlighting fix is made once, in illumine, and reaches cr with a tag; cr's own tests cover
  only its layer and the tones its model shows.
- A palette change in illumine recolors the built-in themes' code with nothing but that tag in
  cr's diff.
- illumine does not strip quotes from an injection's language name, so a Justfile's recipes under
  `set shell := ["bash", …]` stay plain, while they are Bash without a `set shell`.
- `cr` grows by the grammars of the tree-house tier and bat's syntax set; release targets compile
  about 28 grammars' C, and the first build of each illumine revision fetches 21 of them and
  Helix's queries.

## References

- `crates/review-ui/src/syntax/mod.rs`, `crates/review-ui/src/theme.rs`
- `crates/review-ui/src/model/mod.rs` (`Blobs`, `request_highlights`, `highlight_sides`)
- `crates/review-ui/tests/one_runtime.rs`
- illumine: `crates/illumine/languages.toml`, `crates/illumine/src/`, `crates/illumine/build.rs`
- `Cargo.toml` (`illumine`, `[patch.crates-io]`), `THIRD-PARTY-SYNTAXES`, `.goreleaser.yaml`
- PLAN.md, "One tree-sitter", "Syntax highlighting" and "License"
