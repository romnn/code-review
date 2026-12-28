# Guide

The reference behind [README.md](../README.md): every key, the commands for scripts and agents,
what each front end shows of images and PDFs, the mouse, building from source, and third-party
licenses.

## Keys

`cr` and `review-gui` share these keys. Press `?` in either for the same list.

| Key | Action |
|---|---|
| `j` / `k` | Next / previous file; in the diff, next / previous hunk |
| `]` / `[` | Next / previous hunk to review |
| `n` / `N` | Next / previous file, from the files or the diff |
| `Ctrl+D` / `Ctrl+U`, `s` or `a` | Scroll half a page; scroll mode, where `j` / `k` scroll a line |
| `0`, `Tab` | Focus the diff, switch between files and code |
| `Space` | Approve or unapprove the hunk, file or folder |
| `!` | Flag as needing review |
| `u` | Back to unreviewed |
| `gA` | In the checkout's review, approve every hunk its commits hold; `O` then hides the files left fully approved |
| `=` | The whole file, with vim motions and `gd` to go to definition |
| `y`, right click | Copy the text selected with the mouse anywhere, as shown; a double click copies a word of the code, or elsewhere a whole value such as a path, a branch or a name, and folds a folder; `Y` copies the hunk's unit ID |
| `/`, `Ctrl+P`, `Ctrl+G` | Find in the diff, find a file, search file contents |
| `O` | Show only the files that still need review |
| `f`, `v` | The whole file around its changes, or each hunk apart |
| `w` | Wrap long lines, or cut them and pan sideways |
| `d` | On a changed JSON, TOML or YAML file, its changes by path; Space approves the hunks it shows whole, Enter shows an entry's hunk in the text, or the moves a summary folds |
| `o` | On a changed image, tint the pixels that changed |
| `}`, `{`, `P` | On a changed PDF, the next or previous page, and its pages side by side (in `cr`, hide or show the rendered page) |
| `\|`, `S` | Side by side or unified, next diff style |
| `T` | Settings: themes, diff styles, density, layout |
| `i` | Pull request overview |
| `q` | Quit |

## Commands

`cr`'s commands drive the same reviews from scripts and agents, with `--json` output. They act on
this checkout's review, or on the one `--review <key>` names, such as the key `cr open 128`
prints. `cr show` prints unit IDs with the review's tag, and marks take them back as printed, so
an ID from one review never marks another's:

```bash
cr open              # record what this checkout holds
cr status            # counts per file and in total
cr show              # render the changes, step by step: u1-0003@3fa2b1c0, ...
cr mark u1-0003@3fa2b1c0 accepted   # seen, accepted, flagged or unseen
cr note u1-0003@3fa2b1c0 "Why 250?"
cr mark --file src/ --revision 1@3fa2b1c0 seen  # every unit below src in the revision shown
cr mark --committed accepted   # every unit the checkout's commits hold, as gA does
cr export            # flagged, accepted and annotated units, for an agent
cr drop <key>        # remove a review you are done with, also once its checkout is gone
```

A review nobody opened for 60 days is removed too, with its marks and notes, the next time an app
starts. The days count from when an app first found it closed. `keep_days` under `[review]` in `~/.config/code-review/config.toml` sets another number of
days, and `keep_days = "forever"` keeps every review.

## The terminal app

`cr` runs anywhere a terminal does, over SSH included, as a single binary.

A changed PDF shows the extracted text of one page pair at a time, compared exactly and in order,
under a page navigator that `}` and `{` step through. In kitty, Ghostty and WezTerm, and in tmux
with `allow-passthrough` in kitty and Ghostty, a changed image shows its two versions side by
side, as in the desktop app, and so does a PDF's page pair, which `P` hides. Every release reads PDFs in a WebAssembly
sandbox. Each document has a memory cap and a deadline. Moving on interrupts work on a PDF you
have left. If a PDF exceeds a sandbox limit or crashes the engine, its row explains the failure.

The `[tui.mouse]` table of `~/.config/code-review/config.toml` says what the mouse may do in `cr`,
each part on unless set off: `select`, `navigate` and `scroll`, or `enabled = false` for none,
which leaves the mouse to the terminal. The desktop app always has the whole mouse.

## The desktop app

`review-gui` is a native gpui app, which scrolls by pixels and always has the whole mouse.

A changed image shows its base and head side by side, and `o` tints the pixels that changed.
Dragging the edge under them sets their height, which the configuration file's `[layout]`
remembers.

A changed PDF shows the diff of its pages' extracted text, its changed words marked, under a page
navigator that `}` and `{` step through. `P` or **View pages** reads the whole PDF as a document:
both versions' pages side by side, scrolled together, each pair marked with what changed, `+` and
`-` to zoom, `0` to fit the width, `o` to tint the changed pixels and `Esc` back to the text. Both
are one unit to approve.

## Building from source

```bash
cargo install --locked --git https://github.com/romnn/code-review review-cli
```

The build fetches the tree-sitter grammars and Helix queries it highlights with from upstream, at
the commits Helix pins, so it needs `git`, a C and C++ compiler, and network. They come through
[illumine](https://github.com/romnn/illumine), whose build script caches them in its checkout
under Cargo's home, where a later build with `CARGO_NET_OFFLINE=true` finds them without network.
For a build that never has network, prepare them with illumine's
`task grammars:fetch -- --into <dir>` and point `ILLUMINE_GRAMMARS_DIR` at that directory, as an
absolute path.

The pinned [pdfium-wasm](https://github.com/romnn/pdfium-wasm) dependency carries the PDF module.
`--no-default-features` disables PDF support. In that build, a PDF's row says the preview is
unavailable.

`--features libgit2` builds [libgit2](https://libgit2.org) in, and `cr` then runs no `git`, except for
`--demo` and for a credential helper that your settings name in short, such as `store`, which git
itself has to find. It shows the same as with git, and refuses with the reason what libgit2 cannot
read as git does:

- a split or sparse index, but not a plain sparse checkout
- SHA-256 repositories
- changed files with a `working-tree-encoding` or an `ident` attribute
- attributes from a tree that `attr.tree` names, and lines of 2000 bytes or more in `.gitattributes`
- a path in `core.attributesFile` or `core.excludesFile` that starts with another user's home, `%(prefix)`
  or `:(optional)`
- settings under `includeIf "hasconfig:…"`, and those the environment holds, in `GIT_CONFIG_GLOBAL`,
  `GIT_CONFIG_COUNT` and the like
- a shallow clone whose server gives out no single commits, which GitHub and GitLab do

Attributes for all users are read from `/etc/gitattributes` only, wherever your git has them. A shallow
clone without the merge base downloads the whole history, not 200 commits at a time.

A remote with an ssh address is still reached with your `ssh`, and a pull request with `gh`.

The desktop app, `review-gui`, is not released yet. Build it from source with
`cargo install --locked --git https://github.com/romnn/code-review review-gui`; on Linux it needs
Wayland, a Vulkan driver, `libxkbcommon` and `fontconfig`.

## Third-party licenses

Syntax highlighting, through [illumine](https://github.com/romnn/illumine), embeds third-party
work under its own licenses: the tree-sitter runtime and grammars, the tree-sitter queries of
[Helix](https://github.com/helix-editor/helix) (MPL-2.0), embedded unmodified at the commit
illumine's `languages.toml` names, tree-house (MPL-2.0), Jinja queries derived from the Jinja
grammar's (Apache-2.0), the syntaxes the [bat](https://github.com/sharkdp/bat) project
curates, and the palettes the built-in themes color code with. Their notices are collected in
[THIRD-PARTY-SYNTAXES](../THIRD-PARTY-SYNTAXES), which release archives ship next to `cr`. All
release archives also ship [THIRD-PARTY-PDFIUM](../THIRD-PARTY-PDFIUM), which holds the notices
for the PDF sandbox, its bundled Droid Sans Fallback font and the libraries it links.
