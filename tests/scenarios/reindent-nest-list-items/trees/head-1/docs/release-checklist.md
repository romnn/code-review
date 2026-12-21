# Release checklist

- Update `CHANGELOG.md` and move the entries under the new version.
- Bump the version with `bumpversion minor`.
- Push the tag and wait for the release workflow, then check what it published:
  - Check that the archives and checksums are attached to the release.
  - Check that the Homebrew cask was updated.
- Announce the release in the team channel.
