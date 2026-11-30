# horo

## Releasing

A release is one `release: vX.Y.Z` commit on `main` plus a lightweight
`vX.Y.Z` tag. Pushing the tag runs CI; when CI passes, `release.yml` builds
every platform and publishes the GitHub release that installed copies update
from.

1. Bump `version` in the root `Cargo.toml` and run `cargo update -w` so
   `Cargo.lock` follows.
2. **Update `.github/release-notes.md`.** Replace the "What's new" block above
   the `<!-- Prepend the changelog ... -->` marker with this release's changes,
   written for the people using horo (what changed for them, not internals).
   Leave the Updating and Installing sections below the marker alone.
3. Commit both as `release: vX.Y.Z`, tag `vX.Y.Z`, and push `main` and the tag.

The release body is read from `release-notes.md` **at the tagged commit**, so
notes committed after the tag never reach the release. If a tag went out
without them, fix the draft with
`gh release edit vX.Y.Z --notes-file .github/release-notes.md` rather than
moving the tag.
