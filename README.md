# horo

A fast, native Matrix desktop client with end-to-end encryption and built-in
LiveKit voice, video, and screen sharing—written in Rust with [GPUI].

<img align="center" src="docs/screenshot.png" height="380">

## Highlights
- **Native calls (`horo-rtc`)**: Voice, camera, and screen sharing (720p/1080p, 30/60 fps) with outgoing screen audio over MatrixRTC + LiveKit, echo cancellation, noise gate, speaking indicators, voice cues, resizable corner-snapping PiP, pop-out OS call window, and right-click per-user & screen-share volume sliders (`0%–200%`).
- **Discord-style navigation**: Spaces with drag-reordering & custom banners, custom roles & mentions, room/DM quick switcher (`⌘K` / `Ctrl+K`), unified Inbox drawer for unreads & mentions, pinned message banners, threads, bookmarks, and per-room drafts.
- **Rich messaging**: End-to-end encryption & SAS verification, custom emote & sticker packs, voice messages, polls, inline media lightbox with zoom & video thumbnails, copyable code blocks, spoilers, message forwarding, slash commands (`/shrug`, `/tableflip`, `/unflip`, `/lenny`, `/me`, `/spoiler`), `horo://` & `matrix:` invite links, custom status, private user notes, and TOML themes.
- **Native & cross-platform**: macOS (Apple Silicon & Intel), Linux (x86_64 & ARM64 — `.deb` & AppImage, Wayland/X11 + PipeWire camera, screen sharing & audio), and Windows (camera & Windows Graphics Capture screen sharing), with signed self-updates.

## Getting started
Download the latest build for your platform from [GitHub releases]. Installed
apps on macOS, Windows, and Linux (AppImage and `.deb`) update themselves with
minisign-verified releases.

> **Linux requirements**: Ubuntu 24.04+ (glibc 2.39+) or equivalent distro with
> Vulkan, PipeWire, and `xdg-desktop-portal` for camera & screen sharing.

[GPUI]: https://www.gpui.rs/
[GitHub releases]: https://github.com/gitautas/horo/releases/latest

## Developing
```bash
git submodule update --init --depth 1 third_party/libvpx
scripts/desktop-dev.sh           # macOS dev .app bundle (isolated data dir)
cargo run -p horo-desktop        # Linux / Windows dev build
```

On Debian/Ubuntu Linux, install the build dependencies first:
```bash
sudo apt-get install -y build-essential pkg-config nasm cmake \
  libasound2-dev libdbus-1-dev libssl-dev libzstd-dev \
  libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev \
  libx11-xcb-dev libxcb1-dev libvulkan-dev \
  libfontconfig1-dev libfreetype6-dev \
  libpipewire-0.3-dev libclang-dev
```

```bash
cargo test --workspace           # Rust unit tests; skips homeserver/livekit tests
scripts/test-homeserver/start.sh # a throwaway Synapse in Docker, then:
HORO_TEST_HOMESERVER=http://localhost:8008 cargo test -p horo-core --test homeserver
```

See [docs/releasing.md](docs/releasing.md) for packaging and release
instructions. Tagging `v*` builds every desktop platform and publishes a signed
release using `TAURI_SIGNING_PRIVATE_KEY` (and
`TAURI_SIGNING_PRIVATE_KEY_PASSWORD`) in GitHub Actions secrets. The secrets
keep the Tauri app's names because it is still that key: installs of the old
app update with it too.

## License
Licensed under the [GNU Affero General Public License v3.0 or later](LICENSE) (`AGPL-3.0-or-later`).
