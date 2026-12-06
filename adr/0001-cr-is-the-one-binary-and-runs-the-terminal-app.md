# 1. `cr` is the one released binary, and runs the terminal app

**Status:** accepted · **Date:** 2026-11-26

## Context

Releases and the Homebrew cask used to install two programs: `review-tui`, the terminal app, and
`cr`, a command-line interface for scripts and agents.
A reviewer had to know which one to type, and `cr` without a command failed with a list of
subcommands, although the obvious meaning of `cr` alone is "show me the review".

The terminal app links `review-ui`, which is GPL-3.0-or-later.
A binary that contains the app is therefore GPL-3.0-or-later too.
The alternatives considered were:

- **`cr` runs a separate `review-tui` program.**
  It keeps `cr` permissively licensed, but still ships two binaries, and `cr` breaks whenever the
  two are installed apart or at different versions.
- **`cr` without a command opens the review and prints it as text.**
  It answers a script's question, not a reviewer's, and the text rendering cannot mark, fold or
  navigate.

Changed PDFs need an engine that reads and renders them, and pdfium is a shared object that a
static binary cannot load.
For PDFs, the alternatives considered were:

- **The Linux release is static and reads no PDF.**
  A PDF there shows as `binary content changed`, with no hint why, so it reads as a bug, while
  the same PDF previews in a build from source and in the macOS and Windows releases.
- **One static Linux build reads PDFs with a pure-Rust engine, and no Linux build embeds
  pdfium.**
  pdfium's text and rendering are the most faithful there are, and most Linux systems have the
  glibc a dynamically linked build needs.
- **A third Linux build, beside a glibc build with pdfium and a static one.**
  More archives to choose from, for no reviewer the two do not serve.
- **An engine chosen at run time, or engines as plugins.**
  Both versions of a PDF must be read by the same engine, and a build has only the engines it was
  compiled with, so choosing among them later buys nothing.

## Decision

`cr` is the only binary releases and the Homebrew cask install.

- Without a command, `cr` is the terminal app: `cr`, `cr 128`, `cr main..feature`,
  `cr --worktree [ref]` and `cr --demo` open that review in the terminal.
  Without a target, it opens the checkout review
  ([ADR 5](0005-bare-cr-reviews-the-checkout-whatever-is-checked-out.md)).
- With a command (`cr open`, `cr status`, `cr show`, `cr mark`, …) it is the scriptable interface,
  with `--json` output, as before.
- A target and a command cannot both be given, and a command's name is never read as a target.
  Options that only mean something to a command (`--review`, `--json`, `--no-auto-approve`) are
  refused without one rather than ignored.
- `review-tui` is a library that `cr` runs in its own process (`review_tui::run`).
  Its `review-tui` binary stays for the QA scripts and is not released.
- Every release reads and renders PDFs, with one engine chosen as `cr` is built: review-ui's
  `pdf` feature, the default, selects pdfium, and `pdf-rust` alone selects hayro, in pure Rust.
  With both, pdfium wins; with neither, a PDF's row says `PDF preview unavailable in this build`
  rather than calling it binary content.
  The engines share everything but reading and rendering: page pairing, the text comparison and
  the image comparison.
- The macOS and Windows releases, and Linux releases built against glibc 2.28, so they run on
  most distributions, embed pdfium, load it only when the first PDF shows, and ship its notices
  in `THIRD-PARTY-PDFIUM`.
  Their Linux archives are named with a `_gnu` suffix, and the Homebrew cask installs them.
- The static musl Linux releases keep their archive names and read PDFs with hayro, whose
  notices, with those of the fonts and character maps it embeds, they ship in
  `THIRD-PARTY-HAYRO`.
- `review-cli`, the crate of `cr`, is GPL-3.0-or-later.
  `review-core` stays MIT OR Apache-2.0, so the engine remains embeddable under a permissive
  license.

## Consequences

- One install, one name: the app is what a reviewer gets by typing `cr`.
- `cr` carries the terminal stack (ratatui, crossterm and the highlighting grammars), so it is
  larger and slower to build than a bare engine CLI.
- Release archives ship the GPL license next to the MIT and Apache licenses of the engine inside.
- Release builds download pdfium for every target but the static Linux ones; a build from
  source embeds it too, unless built with `--no-default-features`, which drops every engine,
  and `--features pdf-rust` with it selects hayro in `cr` and review-tui; review-gui, which is
  not released, always reads PDFs with pdfium.
- hayro's text is what a page's glyphs map to in the order its content draws them, with spaces
  and line breaks inferred from where the glyphs sit.
  Columns drawn line by line across run together, and right-to-left text reads in drawing
  order.
  A page is incomplete where a glyph maps to no text, hayro warns, as it does about a font it
  cannot load, or hayro leaves content out that can be told: a content stream or form that does
  not decode, or text in no font the page names.
  An incomplete page never anchors a pair of pages, never reads as unchanged, and says it is
  incomplete beside any change it shows, so a change its extract misses cannot pass as none.
  pdfium's text API reports none of these, so its pages are always complete.
  Content hayro's parser stops at partway through a content stream cannot be told apart from
  its end, and a Type3 font's glyph procedures, which run only as a page renders, are not
  checked: a Type3 glyph reads as what its font maps it to.
- Both engines refuse every encrypted PDF, even one that opens without a password, since its
  owner may have forbidden copying its text; hayro, which says nothing of a document's
  encryption, refuses any PDF that holds the name `/Encrypt`.
- Both engines read untrusted PDFs in `cr`'s own process, within bounds checked between pages;
  isolating the read in a child process is #194.
- review-gui is out of scope here.
  It needs its own packaging (an `.app` on macOS, its own binary on Linux) and is not released
  yet.

## References

- `crates/review-cli/src/main.rs` (`Cli`, `AppOptions`), `crates/review-cli/src/app.rs`
- `crates/review-tui/src/lib.rs` (`Options`, `run`), `crates/review-tui/src/main.rs`
- `.goreleaser.yaml` (a build and an archive with pdfium for macOS, Windows and Linux on glibc
  2.28, a static one with hayro for Linux, `binaries: [cr]`), `task build:goreleaser`, which
  checks the release
- `crates/review-ui/src/pdf/` (`mod.rs` and an engine each in `pdfium.rs`, `hayro.rs` and
  `no_engine.rs`)
- PLAN.md, "Workspace layout" and "CLI (MVP)"
