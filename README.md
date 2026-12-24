<h1 align="center">code-review</h1>

<p align="center">Review large diffs and pull requests, hunk by hunk.</p>

<p align="center">
  <a href="#install">Install</a> · <a href="#quick-start">Quick start</a> ·
  <a href="#what-it-shows">What it shows</a> ·
  <a href="#commands-for-scripts-and-agents">Commands</a> · <a href="docs/guide.md">Guide</a>
</p>

<p align="center">
  <a href="https://github.com/romnn/code-review/actions/workflows/build.yaml"><img alt="build status" src="https://img.shields.io/github/actions/workflow/status/romnn/code-review/build.yaml?branch=main&label=build"></a>
  <a href="https://github.com/romnn/code-review/actions/workflows/test.yaml"><img alt="test status" src="https://img.shields.io/github/actions/workflow/status/romnn/code-review/test.yaml?branch=main&label=test"></a>
  <a href="https://deps.rs/repo/github/romnn/code-review"><img alt="dependency status" src="https://deps.rs/repo/github/romnn/code-review/status.svg"></a>
</p>

<p align="center">
  <br>
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/hero-light.png">
    <img width="90%" alt="cr reviewing a pull request: the file tree with review progress, an approved hunk with a note, a reformatted-only hunk approved automatically and folded, and a flagged hunk" src="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/hero.png">
  </picture>
  <br>
  The terminal app, <code>cr</code>, on a pull request.
  <br><br>
</p>

A terminal app and CLI for reviewing **large, often AI-written diffs and GitHub pull requests**.
It remembers what you have reviewed down to the hunk, across pushes and force-pushes, and keeps
reformatting and moved code from drowning the real edits. When identity, equivalence or a move is
ambiguous, it shows the code in full: it never makes you believe you reviewed code you did not.
Every common file type is highlighted, templates such as `values.yaml.gotmpl` as the file they
produce.

## Install

Pick one:

```bash
# With Homebrew, on macOS and Linux
brew install --cask romnn/tap/code-review

# From source, which fetches its grammars and compiles it
cargo install --locked --git https://github.com/romnn/code-review review-cli
```

Prebuilt binaries for macOS, Linux and Windows are on the
[releases page](https://github.com/romnn/code-review/releases); on Linux, the `_gnu` archives need
glibc 2.28 or newer, and the others are static binaries. `cr` runs the `git` you have, which must
be 2.34 or newer. A build from source needs `git`, a C and C++ compiler, and network; the
[guide](docs/guide.md#building-from-source) says how to build offline.

## Quick start

Run it in a repository:

```bash
cr              # this checkout, whatever is checked out, against the default branch
cr 128          # a pull request by number or URL (needs the GitHub CLI, `gh`)
cr main..HEAD   # a range
cr --worktree   # uncommitted and untracked changes, such as an agent's last turn
cr --demo       # a built-in demo review to try it out
```

A review of uncommitted work follows the working tree as it changes, as lazygit does: an edit
shows within a second, keeping your place, and only what you mark is recorded.

## What it shows

### Reformatting, proven and approved for you

Changes that only touch whitespace, indentation or line wrapping are checked over tree-sitter
syntax trees, folded away and approved automatically, each such row marked `A` beside its bar;
real edits inside reformatted code stay visible.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/reformatted-light.png">
    <img width="90%" alt="cr on a hunk that only rewraps a struct literal: marked reformatted only and auto-approved, its old one-line form dimmed above its new lines" src="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/reformatted.png">
  </picture>
</p>

### Moved code, shown with its edits

Moves are detected within and across files and shown as one line with their edits. `Enter`
follows a move to where the code came from.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/move-light.png">
    <img width="90%" alt="cr on a new file whose function was moved from another file: one line names where it came from, and each line shows once where it arrived, the separator edited on the way shown deleted beside the one that replaced it" src="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/move.png">
  </picture>
</p>

### Review state that survives a force-push

After a push, rebase or force-push, only new or changed hunks need review again. A hunk you
approved that changed since shows what changed, and keeps its note.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/revision-2-light.png">
    <img width="90%" alt="cr after a force-push: an approved hunk changed since revision 1, its 250 replaced by 300, with the note written on revision 1 carried over" src="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/revision-2.png">
  </picture>
</p>

### Flags and notes to hand back to an agent

`!` flags a hunk as needing review and `cr note` writes a note on it. `cr export` hands the flagged
and annotated hunks to Claude or Codex as Markdown or JSON.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/flagged-light.png">
    <img width="90%" alt="cr on a Python file marked flagged in the files: the flagged hunk adds a line, and its note asks to convert cents once" src="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/flagged.png">
  </picture>
</p>

`cr export` on that review prints, among others:

```text
3. **flagged** `tools/stats.py:27-27` (u1-0261@82631783)
   `+print(f"max: {max(cents, default=0) / 100:.2f}")`
   - Divide by 100 once, in load()?
4. **accepted** `src/engine.rs:8-8` (u1-0243@82631783)
   `+pub const LIMIT: u32 = 250;`
   - Why 250? The batch size was tuned for 100.
```

### Side by side or unified

`|` puts the base beside the head, and back.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/side-by-side-light.png">
    <img width="90%" alt="cr showing a Go file side by side: two timeouts raised and a constant added, the changed numbers marked" src="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/side-by-side.png">
  </picture>
</p>

### Themes and diff styles, previewed as you pick

`T` opens the settings, which redraw the diff in each theme and diff style as you move to it.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/settings-light.png">
    <img width="90%" alt="cr's settings beside a Go diff: the themes with their colors, the cursor on the next theme and the diff drawn in it, then the diff styles" src="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/settings.png">
  </picture>
</p>

### Every key on one sheet

`?` lists every key, which `[keys]` in the configuration file rebinds. The essentials:
<kbd>]</kbd> and <kbd>[</kbd> go to the next and previous hunk to review, <kbd>Space</kbd>
approves, <kbd>!</kbd> flags, <kbd>Tab</kbd> switches between the files and the code, and
<kbd>q</kbd> quits. The [guide](docs/guide.md#keys) lists them all too.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/help-light.png">
    <img width="90%" alt="cr's keys sheet over the review: the keys for the files, the diff, reviewing, searching, the whole file and pickers in three columns" src="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/help.png">
  </picture>
</p>

### Images and PDFs

An image comparison shows both versions side by side. Press `o` to tint the changed pixels.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/image-pixels-light.png">
    <img width="90%" alt="cr compares two versions of a bar chart and tints the taller bar magenta in the head image" src="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/image-pixels.png">
  </picture>
  <br>
  <sub>Image comparison in a terminal with Kitty graphics.</sub>
</p>

A PDF comparison shows the rendered pages above their text diff. Press `}` or `{` to move between
page pairs, or `P` to toggle the images.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/pdf-pages-light.png">
    <img width="90%" alt="cr compares page 2 of both PDFs, with the changed sentence tinted in the head page and its added and removed words marked below" src="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/tui/pdf-pages.png">
  </picture>
  <br>
  <sub>Rendered PDF pages in a terminal with Kitty graphics.</sub>
</p>

The terminal comparisons work in kitty, Ghostty, and WezTerm. In tmux, use kitty or Ghostty
with `allow-passthrough` enabled.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/gui/pdf-viewer-light.png">
    <img width="70%" alt="review-gui's page viewer on a changed PDF: base and head pages side by side in rows, each labelled with its page number and what changed, the changed sentence's pixels tinted magenta" src="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/gui/pdf-viewer.png">
  </picture>
  <br>
  <code>P</code> reads a whole PDF, both versions side by side (native GUI only).
</p>

<details>
<summary><b>Preview: a native desktop app</b></summary>

<br>

`review-gui` reviews the same way, with the same keys, configuration and review state, and
scrolls and takes the mouse as a native app does. Here it shows a whole file with `=` and finds a
name in it with `/`, as both apps do.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/gui/buffer-find-light.png">
    <img width="90%" alt="review-gui showing a whole Rust file read-only, every match of balance highlighted and the current one selected, match 11 of 12" src="https://raw.githubusercontent.com/romnn/code-review/main/docs/screenshots/gui/buffer-find.png">
  </picture>
</p>

It adds the full PDF page viewer shown above. It is not released yet:
[build it from source](docs/guide.md#building-from-source), then run `review-gui` with the
arguments `cr` takes.

</details>

## Commands for scripts and agents

Every command takes `--json`:

```bash
cr open                              # record what this checkout holds
cr status                            # counts per file and in total
cr show                              # the changes, with their unit IDs
cr mark u1-0003@3fa2b1c0 accepted    # or seen, flagged, unseen
cr note u1-0003@3fa2b1c0 "Why 250?"
cr export                            # flagged, accepted and annotated units, for an agent
```

The [guide](docs/guide.md#commands) has the rest: reviews by key, marking whole folders or
everything committed, and dropping a review.

## License

The engine, `review-core`, is [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
The shared app model, `review-ui`, the apps and `cr` are
[GPL-3.0-or-later](crates/review-ui/LICENSE). The embedded syntaxes and the pdfium-wasm sandbox
keep their own licenses, which the [guide](docs/guide.md#third-party-licenses) lists.
