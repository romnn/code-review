# Agent guidelines

Native Rust tool for reviewing large diffs and GitHub pull requests. Read [PLAN.md](PLAN.md) for
the design and milestones, [prior-work.md](prior-work.md) for the survey behind it, and the
decision records in [adr/](adr) before changing an area one governs.

The ADRs are a snapshot of the current design decisions, not their history; git keeps the history.
When a decision changes, rewrite the ADR that governs it so it states the current decision, instead
of amending it or adding one that supersedes it. A design it replaces may stay in it as a rejected
alternative, with the reason. Add a new ADR only for an area no existing one covers, and prefer
widening a related one.

## Layout

- `crates/review-core`: the engine (MIT OR Apache-2.0).
- `crates/review-cli`: the `cr` binary, the only one released: the terminal app without a command,
  and commands for scripts and agents (GPL-3.0-or-later, for the app it contains).
- `crates/review-ui`: the front ends' shared model, free of any UI toolkit (GPL-3.0-or-later,
  like the apps it is the model of): the review window's state and behavior as actions in and
  effects out, the keymap and key matcher, configuration, frame geometry and scrolling, syntax
  highlighting, and `paint`, every drawing decision that is not geometry. Its themes are TOML data
  in `crates/review-ui/themes/`, each citing its source palette; a built-in theme's code colors
  are those of illumine's palette of its name. Highlighting follows
  [ADR 3](adr/0003-tree-house-highlights-a-curated-set-and-bat-the-rest.md):
  [illumine](https://github.com/romnn/illumine), a git dependency pinned to a tag, highlights a
  curated set of languages with tree-house and Helix's queries, template languages among them,
  and bat's syntaxes for the rest, and owns the languages, grammars and queries; review-ui keeps
  the time budget, the breadcrumbs' scopes and the size limit.
- `crates/review-gui`: the gpui + gpui-component desktop app (GPL-3.0-or-later), a view over
  review-ui in the lazygit-style flow described under "Product direction" in PLAN.md.
- `crates/review-tui`: the ratatui terminal app (GPL-3.0-or-later), a view over the same model
  that works as review-gui does, within what a terminal can show.

## Invariants

- Never let the tool make a reviewer believe they reviewed code they did not. When identity,
  equivalence or a move is ambiguous, reopen or show the code in full.
- Review state moves between revisions only along unambiguous correspondences between review units,
  never by content hash alone, line numbers, or display hunks.
- Formatting-only is a proof over tree-sitter syntax trees; unsupported languages and parse errors
  are never formatting-only.
- `review-core` stays UI-agnostic and embeddable in other applications: synchronous API, no
  async runtime, no SQLite, no git library (shell out to `git` and `gh`) but in a build with the
  `libgit2` feature, off by default, and only small common dependencies. The graph has exactly one tree-sitter runtime, the romnn/tree-sitter fork that
  `[patch.crates-io]` selects for `tree-sitter` and `tree-sitter-language`; a grammar crate may
  depend only on `tree-sitter-language`, review-core and illumine link one package of each
  grammar crate, and `crates/review-ui/tests/one_runtime.rs` checks the locked graph. Check any
  new dependency for a runtime of its own or a `links` conflict.
- Analysis runs against pinned, immutable snapshot IDs. State transitions take `review.lock`
  exclusively and log readers take it shared; the event log is append-only, one newline-terminated
  record per event.
- Fetches never touch refs outside `refs/code-review/*` or `FETCH_HEAD`: always
  `--no-write-fetch-head --refmap=` with explicit refspecs.
- Never execute reviewed code without explicit trust. Language servers, build tools and anything
  that reads the reviewed tree's build configuration start only when `Review::trusted` says the
  review is trusted.
- Code copied from Zed goes only into GPL-3.0-or-later crates, with a comment naming the source
  file and Zed commit.
- Front ends never reimplement engine logic; anything every front end needs belongs in
  `review-core`.
- Anything review-gui and review-tui share that is not engine logic belongs in `review-ui`: state,
  behavior, keys, configuration, and what to draw in which colors. A front end only maps the
  model's state onto its surface and its input onto model calls, and runs the effects the model
  queues.

## Building and testing

- Use the `task` commands in `taskfile.yaml`: `task check`, `task test`, `task lint`, and before
  calling work done `task lint:fc`, `task test:fc` and `task spellcheck`. Every lint task ends
  with `task lint:ast`, the ast-grep rule packs in `.ast-grep/shared/`, which `mise.lock` pins and
  mise copies in; commit that copy with the `mise.lock` that moves it, and never edit it by hand.
  Builds use the project's own `target/`.
- Release binaries are cross-built by `task build:goreleaser` in the cargo-zigbuild image with
  the current stable Rust, which the task installs over the image's older one, so local builds,
  CI and releases all use stable. It archives a snapshot release, writes the cask, and checks
  the Linux artifacts with `scripts/release/check.sh`: the cask's Linux archives, the static and
  glibc 2.28 binaries' ELF needs, and a PDF previewed with each in tmux. The `build` workflow
  runs it on every pull request.
- Multi-line strings are written out with `indoc!`, `formatdoc!` or `writedoc!`, never with `\n`
  escapes or `concat!`, and a string with quotes or backslashes is a raw string, `r#"…"#`, never
  `\"` or `\\` escapes; the shared ast-grep rules check both.
- Tools come from `mise.toml`; on Linux, `task deps:linux` installs the system libraries gpui
  needs.
- illumine's build script fetches its grammars and Helix's queries with `git` into `_cache/` in
  its checkout under `$CARGO_HOME/git/checkouts/`, so the first build of each illumine revision
  needs network. `CARGO_NET_OFFLINE=true` builds from that cache and forbids fetching, and
  `ILLUMINE_GRAMMARS_DIR`, an absolute path, points at sources prepared with illumine's
  `task grammars:fetch -- --into <dir>` instead. A highlighting change, a language, grammar,
  query or tone, is made in illumine, released, and taken by moving the `illumine` tag in
  `Cargo.toml`; `task third-party` then writes `THIRD-PARTY-SYNTAXES` again.
- review-ui's default `pdf` feature embeds the WebAssembly module supplied by `pdfium-wasm`.
  The first PDF job compiles it in the background once per process, with Wasmtime's disk cache
  disabled. `--no-default-features` on `cr`, review-gui or review-tui builds without PDF support.
  The PDF row then says the preview is unavailable.
- Never build Rust under `/tmp`; separate build trees go on disk outside it.
- Tests that need repositories create small temporary git repos with the `git` CLI.
- Every question about a repository goes through the trait `Git` in
  `crates/review-core/src/git/operations.rs`, which `git/cli` answers with the installed git and
  `git/libgit2` with libgit2, following [ADR 18](adr/0018-the-engine-asks-git-through-one-trait.md).
  `--all-features` therefore tests libgit2 and not git: run the engine's tests both ways after a
  change to either, `cargo nextest run -p review-core` and the same with `--features libgit2`.
- The engine runs with git 2.34 and newer. `crates/review-core/src/git/cli/version.rs` says which git
  has each newer option; `task test:old-git` builds git 2.34.1 and runs the engine's tests that use
  git with it.
- review-gui builds gpui for Wayland only and links only libxkbcommon and fontconfig; at run
  time it needs a Wayland compositor and a Vulkan driver. Check those before blaming the code.
- review-tui needs only a terminal. It draws its first frame at once and opens the review behind
  it, logs diagnostics to `$XDG_STATE_HOME/code-review/review-tui.log` and prints them again on
  exit.
- The built-in demo review is the shared fixture for manual and scripted checks:
  `cargo run -p review-gui -- --demo`, `cargo run -p review-tui -- --demo` or `cr --demo show`
  rebuilds it under `target/demo/` and opens revision 1, and `--demo-revision N` advances it to
  revision N, keeping marks. The scenarios under `tests/scenarios/` are fixtures in its format,
  one realistic change each, whose layout the laws in PLAN.md's visual grammar check in
  `task test`.
- QA harness: `task qa -- scripts/qa/smoke.qa` runs review-gui with `--qa` in a headless sway
  and saves screenshots to `target/qa/`. It needs `sway`, `grim`, `bc`, `wl-paste` from wl-clipboard,
  and `flock` and `setsid` from util-linux. GUI smoke tests and interactive GUI QA pin the bundled
  [DejaVu 2.37 fonts](https://github.com/dejavu-fonts/dejavu-fonts/releases/tag/version_2_37)
  for repeatable geometry. `task screenshots` and `task screenshots:gallery` use the system's
  fonts for GUI images. `task qa:tui -- scripts/qa/smoke-tui.qa` runs
  review-tui with `--qa`, drawing off screen, and saves each screen as `.txt` and `.ansi` under
  `target/qa/tui/`. Both scripts include
  `scripts/qa/smoke-common.qa`, the checks both front ends answer alike; CI runs only the
  terminal one, so run `smoke.qa` after a visible change. Read the screenshots to
  check rendering. Commands are documented in `crates/review-gui/src/app/qa/mod.rs`,
  `crates/review-tui/src/qa.rs` and `scripts/qa/run.sh`.
- `task screenshots` renders every scene of `scripts/screenshots/scenes.qa` in both front ends,
  dark and light, under `target/screenshots/all/`, and copies into `docs/screenshots/` only the
  images README.md shows, the only ones committed: to show another, reference it in README.md
  and rerun.
  `task screenshots:gallery` renders every theme in every diff style under
  `target/screenshots/gallery/`. Rerun it after a visible change and read the images.
- `task sweep` captures every revision of every scenario under `tests/scenarios/` in both front
  ends and every view under `target/sweep/`, with `target/sweep/index.md` setting each
  scenario's intent, edits and wanted view beside its captures, for judging how readable a
  change looks. To judge a sweep, `python3 scripts/qa/judge/folders.py <out>` renders its review-tui
  captures into five blind folders, with the canaries in `scripts/qa/judge/canaries/` mixed in,
  and writes each folder's brief beside it. Give each folder to a fresh judge that has never read
  this code. When a judge scores a canary above 4, move its report out of `<out>/reports/` and
  give its brief to a fresh judge. File the findings as one issue per cause. A full sweep is judged before each release.
- Any front-end change is QA'd interactively: review-gui with the `gui-qa` skill
  (`.agents/skills/gui-qa`, driven by `scripts/qa/session.sh`), review-tui with the `tui-qa` skill
  (`.agents/skills/tui-qa`, off screen and under tmux). Drive the app, read the screens, and fix
  the UX issues you find before reporting. A change to review-ui is checked in both front ends.
- `review-gui --bench-scroll` scrolls a whole review and prints frame timing. The perf test
  exports its 60,000-line fixture for it with
  `REVIEW_PERF_FIXTURE_DIR=$PWD/target/perf-fixture cargo nextest run --release --run-ignored only -E 'test(perf)'`;
  open it with the range `origin/perf-base..origin/perf-head`.

## Conventions

- Follow the `rust-style`, `rust-comments` and `rust-lint` skills.
- Commit subjects use `type(scope): subject`, with the crate name as scope where it fits.
- Every pull request with a user-facing change adds one bullet under `## Unreleased` in
  [CHANGELOG.md](CHANGELOG.md). Start breaking entries with `**Breaking:**` and say how to adapt.
  Move the entries under the new version heading when preparing a release.
- A patch preserves `cr`'s commands, flags, machine-readable output, documented configuration
  and default workflows, and access to saved reviews. The supporting crates have no separate
  release compatibility policy.
