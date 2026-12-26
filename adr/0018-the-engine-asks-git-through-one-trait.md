# 18. The engine asks git through one trait, which the installed git or libgit2 answers

**Status:** accepted · **Date:** 2026-12-26

## Context

The engine reads repositories with the `git` command line, which reads every repository a user has
and shows what `git diff` shows.
It depends on the git a machine has, though, and an old one lacked options `cr` used.

A build that carries its own git was asked for.
The alternatives considered were:

- **Building git itself in.**
  git is a set of programs rather than a library, is GPL-2.0-only, and would still have to be
  unpacked and run.
- **libgit2 for everyone.**
  It reads no split or sparse index and no SHA-256 objects, scores renames a little differently, and
  passes over some files without a word.
- **Both in one build, chosen while it runs.**
  Every user would carry libgit2 and OpenSSL, and a review could change its answers with a setting.

## Decision

Every question about a repository is an operation of the trait `Git`
(`crates/review-core/src/git/operations.rs`), and a build has one implementation of it.

- `git/cli` runs the installed git, 2.34 or newer. It is the default, and what releases use.
- `git/libgit2` answers with libgit2, built in. The `libgit2` feature of `review-core`, which the
  apps forward, selects it.
- Both are always compiled when the feature is on, so one lint run covers both, and one line in
  `Repo::discover` chooses.
- An implementation gets the place it works at with each call, and keeps no state between calls.
- What libgit2 cannot read as git does it refuses with the reason. A review never shows something
  else than the change, and never leaves a file out unnamed.

libgit2 does not do these itself:

- **Comparing the working tree with the index** (`scan.rs`). libgit2 passes over folders the user may
  not look into and files that cannot be read.
- **Ignoring files** (`excludes.rs`). libgit2 drops a rule that takes back one of another file, such
  as `!x.log` in a folder's `.gitignore`, and so hides files git shows.
- **Reading attributes and changing line endings** (`attributes.rs`, `endings.rs`). libgit2 reads a
  `.gitattributes` otherwise than git, such as a pattern in quotes, and has the staged one hold
  beside the one on disk, so a changed file could look unchanged. Checking the files for what libgit2
  gets wrong was tried and rejected: the check has to foresee every difference, and each one it
  misses hides a change.
- **Reaching a remote over ssh, and asking for a login** (`ssh.rs`, `login.rs`). The user's `ssh` and
  credential helpers run as git runs them, with the variables and without the prompts the engine
  sets for every command. libgit2's own ssh reads no `~/.ssh/config`.

## Consequences

- Both builds can open the same review. A mark names the evidence it was made on, so a hunk that the
  two cut differently, after a rename only one of them finds, reopens.
- `git/libgit2/alike.rs` asks both the same about one repository full of special cases, has both
  capture it, and compares the answers. Fetching over a network is tested for each by itself.
- `--all-features` tests libgit2 rather than git, so CI runs the tests with every other feature, and
  the engine's once more with this one.
- libgit2 speaks git's protocol up to version 1, in which a server gives out single commits only if
  it is set to. GitHub and GitLab are.
- CI tests the libgit2 build on Linux, macOS and Windows. The lint cannot build it for macOS, whose
  headers a Linux host lacks.
