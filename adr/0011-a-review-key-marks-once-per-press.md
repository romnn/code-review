# 11. A review key marks once per press

**Status:** accepted · **Date:** 2026-11-24

## Context

Space approves the selected hunk, or the selected change since review
([ADR 10](0010-each-change-since-a-review-is-approved-on-its-own.md)), and moves on to the next
one that needs the reviewer, as lazygit moves on after staging a hunk. A held Space repeats, so
the move gives the repeats a new target the reviewer never saw. So do a capture or another
window's approval that leaves the selection on another change.

gpui's `is_held` tells a repeat from a press. A terminal inside tmux sends a held key as the same
bytes as taps ([ADR 12](0012-every-key-a-terminal-sends-is-a-press.md)).

## Decision

- **Space approves and moves on at once,** in every terminal, with or without a keyboard
  protocol, for a whole hunk and a change since review alike: no key waits for a save, so
  every key is resolved against what shows when it comes.
- **A repeat of a review key marks nothing,** and says so; a new press acts. Where the selection
  moved on, it would mark what the reviewer never saw, and where it stayed, as in the whole file or
  on a file in the files, it would take back what the press marked. Following what the press began on,
  through captures and advances, only told these two apart.
- **A repeat is what the front end says it is:** review-gui passes gpui's `is_held`, so a held
  Space there approves one change and stops. review-tui cannot tell, and every key it sends is a
  press (ADR 12).

## Consequences

- Nothing has to follow what a press began on when the rows are laid out again.

## References

- `crates/review-ui/src/model/guard.rs`
- `crates/review-ui/src/model/marks.rs` (`approve_change`)
- `crates/review-gui/src/app/keys.rs`
