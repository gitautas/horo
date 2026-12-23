# Releasing horo

horo ships as the gpui desktop app (`apps/desktop`), packaged by
[cargo-packager](https://github.com/crabnebula-dev/cargo-packager).

## Cutting a release

1. Bump `version` under `[workspace.package]` in the root `Cargo.toml` and
   commit.
2. Tag it `v<version>` and push the tag.

The tag push runs CI (`.github/workflows/ci.yml`). When that run finishes,
`.github/workflows/release.yml` starts (`workflow_run`) and goes on only if
CI passed for a `v*` tag pushed to this repository, still on the commit CI
tested. Then it builds every platform, attaches the bundles to a draft
release, writes `latest.json` from what actually got attached, and publishes.
A failed CI run means no release: fix it, then move the tag (or bump and tag
again). A manual run (`workflow_dispatch`) runs the build matrix only and
uploads the bundles as run artifacts.

The iPhone app doesn't hold the release back. The `.ipa`'s job attaches it when
it finishes, before or after publishing, and CI does its iPhone test build in
the run for `main`, not in the tag's: look there if the `.ipa` doesn't build.

When no Mac is free, GitHub gives up on a job after 15 minutes ("not acquired
by Runner"). Run the failed jobs again with `gh run rerun <run id> --failed`,
for CI as well as for a release, but not while a newer release is building: the
rerun would cancel it.

A `workflow_run` always uses `release.yml` as it is on the default branch,
so a change to it takes effect for the next tag only once it is on `main`.

| Platform | What users download | What the updater installs |
|---|---|---|
| macOS (Apple Silicon) | `.dmg` | `.app.tar.gz` |
| Windows x64 | `-setup.exe` (NSIS, per user) | the same installer |
| Linux x64, arm64 | `.AppImage`, `.deb` | the `.AppImage` or `.deb` (via `pkexec`) |

Dev builds, Flatpak/AUR installs, and read-only AppImages don't update themselves: the app links to the release page.

## Updates

Installed copies poll
`https://github.com/gitautas/horo/releases/latest/download/latest.json`
every few hours. Each entry there names a bundle and its minisign
signature; the app installs only a bundle that verifies against
`horo_core::update::PUBKEY` (see `crates/horo-ui/src/updater.rs`).

The private half is the `TAURI_SIGNING_PRIVATE_KEY` repository secret (and
`TAURI_SIGNING_PRIVATE_KEY_PASSWORD`, if it has one): lose it and no installed
copy can ever update again; leak it and anyone can push an update to every user.

The Android `.apk` is signed with the release keystore in
`ANDROID_KEYSTORE_BASE64` (base64-encoded keystore),
`ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS` and `ANDROID_KEY_PASSWORD`.
Android only installs an `.apk` over an app signed with the same key, so this
lets each release update the previous one. Lose or change it and every Android
install has to be uninstalled (and signed in again); without it the release job
fails rather than sign with another.

## Building locally

```bash
cargo install cargo-packager --version 0.11.8 --locked
cargo build --release -p horo-desktop
cargo packager --release -p horo-desktop --formats app,dmg
```

The bundles land in the Cargo target directory under `release/`. Add
`--target <triple>` to both commands to cross-build. Without a signing key
in `CARGO_PACKAGER_SIGN_PRIVATE_KEY` there's no `.sig` and no
`.app.tar.gz`, which only the updater needs.

For day-to-day work use `scripts/desktop-dev.sh` instead: a debug build with
its own bundle identifier and data directory, so it never touches an
installed copy.
