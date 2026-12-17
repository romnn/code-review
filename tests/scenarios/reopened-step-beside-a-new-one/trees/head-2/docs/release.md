# Releasing the relay

This runbook walks through a release of the relay, from a green main branch to the
announcement. Follow the steps in order; each one assumes the one before it succeeded.

## Before you start

- You have push access to the release branch.
- The nightly build of main is green.
- Nobody else is releasing: check the pinned message in the release channel.

## 1. Freeze main

Post in the release channel that main is frozen, and pin the post. Merges that are already
queued may land; nothing new enters the queue until the release is out.

## 2. Pick the version

Read the changelog's unreleased section. A breaking change bumps the minor version while we
are below 1.0; anything else bumps the patch version. Write the version down: the next
step needs it.

## 3. Pin the toolchain

The release build must use the toolchain the nightly build used. Open `relay.toml` and
check its tool settings:

```toml
[tool.settings]
version = "1.86.0"
channel = "1.86"
```

Commit the file if you changed it.

## 4. Tag the release

Tag the release commit and push the tag. The tag starts the release pipeline, which builds
the archives, signs them and drafts the release notes.

## 5. Announce

Publish the drafted release notes, unpin the freeze post and say in the release channel that
main is open again.
