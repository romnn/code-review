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

Every release needs to extract and render changed PDFs. The files are untrusted, and a PDF
engine can allocate or loop within one call, before the preview job reaches its bounds.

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
- Every release reads and renders PDFs with pdfium-wasm through review-ui's default `pdf`
  feature. Each document runs in a Wasmtime instance with a memory cap, deadline and cancellation
  ([ADR 14](0014-only-background-work-reaches-the-engine.md)). A build with
  `--no-default-features` shows `PDF preview unavailable in this build` on a changed PDF's row.
- The glibc Linux releases target glibc 2.28, use the `_gnu` archive suffix and serve the
  Homebrew cask. The static musl releases keep their archive names and use the same PDF engine.
- `review-cli`, the crate of `cr`, is GPL-3.0-or-later.
  `review-core` stays MIT OR Apache-2.0, so the engine remains embeddable under a permissive
  license.

## Consequences

- One install, one name: the app is what a reviewer gets by typing `cr`.
- `cr` carries the terminal stack (ratatui, crossterm and the highlighting grammars), so it is
  larger and slower to build than a bare engine CLI.
- Release archives ship the GPL license next to the MIT and Apache licenses of the engine, and
  `THIRD-PARTY-PDFIUM` with the notices for the PDF sandbox and the embedded module.
- The first PDF preview pays for compiling the module in the background. Subsequent previews
  share the compiled module within the process.
- pdfium's extraction reports no completeness signal. Encrypted PDFs, including those that
  open without a password, are refused because the owner may have forbidden copying their text.
- review-gui is out of scope here.
  It needs its own packaging (an `.app` on macOS, its own binary on Linux) and is not released
  yet.

## References

- `crates/review-cli/src/main.rs` (`Cli`, `AppOptions`), `crates/review-cli/src/app.rs`
- `crates/review-tui/src/lib.rs` (`Options`, `run`), `crates/review-tui/src/main.rs`
- `.goreleaser.yaml`, `task build:goreleaser` and `scripts/release/check.sh`
- `crates/review-ui/src/pdf/`
- PLAN.md, "Workspace layout" and "CLI (MVP)"
