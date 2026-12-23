<div align="center">

<img src="apps/desktop/packaging/icons/128x128@2x.png" width="104" alt="horo's logo: a speech bubble with a wolf's tail">

# horo

**A fast, native [Matrix] client for talking with your people.**<br>
Encrypted chat, voice, video and screen sharing, with a layout you'll know from Discord.

[![Latest release](https://img.shields.io/github/v/release/gitautas/horo?color=e6b450&label=release)][releases]
[![License: AGPL-3.0-or-later](https://img.shields.io/badge/license-AGPL--3.0--or--later-a78bba)](LICENSE)

[Download](#download) · [What's in it](#whats-in-it) · [Building](#building)

<img src="docs/screenshot.png" width="880" alt="horo's main window: spaces on the left, then the room list, a conversation, and the room's members">

</div>

horo is written in Rust and draws its own interface on the GPU with [GPUI], the
framework behind the Zed editor. There's no web view and no Electron. It runs on
your computer and your phone, and works with homeservers that support sliding
sync, as matrix.org does.

## Download

Get the latest build from the **[releases page][releases]**.

| | File | Needs |
|---|---|---|
| **macOS** | `.dmg` | Apple Silicon |
| **Windows** | `-setup.exe` | 64-bit |
| **Linux** | `.AppImage` or `.deb` | x86_64 or ARM64, Ubuntu 24.04+ or similar |
| **iPhone and iPad** | `.ipa` | iOS 15+, and a sideloading tool |
| **Android** | `.apk` | Android 8+, 64-bit ARM |

The builds aren't code-signed yet, so your system will warn you the first time
you open one. Each release's notes explain how to get past that, and how to
install on a phone.

On macOS, Windows and Linux, horo then keeps itself up to date, and only
installs updates whose signature checks out. On a phone, install the new version
over the old one; your account and messages stay.

<details>
<summary>What Linux needs</summary>
<br>

glibc 2.39 or newer and Vulkan, plus PipeWire and `xdg-desktop-portal` for the
camera and screen sharing. Both Wayland and X11 work.

</details>

## What's in it

### Calls
- **Voice, video and screen sharing** up to 1080p at 60 fps, with the sound of
  what you're sharing.
- **Works with Element**: join a call someone started there, or the other way
  round.
- **Made for bad connections**: the picture shrinks before the voice suffers,
  and full size comes back by itself.
- **Your mix**: a volume slider per person and per shared screen (up to 200%),
  push-to-talk, a noise gate, echo cancellation and a soundboard.
- **Out of the way**: calls float in a corner while you chat, or pop out into
  their own window.

### Chat
- **End-to-end encryption**, with device verification by comparing emoji.
- **Search everything**: the full history of every room, encrypted ones too.
- **The fun parts**: custom emoji and sticker packs, GIFs, polls, voice messages,
  spoilers and `/tableflip`.
- **The useful parts**: threads, replies, pins, bookmarks, forwarding, code blocks
  with a copy button, and a draft kept for each room.

### Spaces
- **Feels like a server**: categories, voice rooms, banners, and roles with
  colours you can @mention.
- **One inbox** for unread messages and mentions.
- **Yours to style**: built-in themes with a choice of accents, or your own in a
  small TOML file.

### Handy shortcuts

| | macOS | Windows and Linux |
|---|---|---|
| Jump to a room or person | `⌘K` | `Ctrl+K` |
| Search every message | `⌘⇧F` | `Ctrl+Shift+F` |
| Mute yourself in a call | `⌘⇧M` | `Ctrl+Shift+M` |
| Next unread room | `⌥⇧↓` | `Alt+Shift+↓` |
| All shortcuts | `⌘/` | `Ctrl+/` |

> [!NOTE]
> Calls run over MatrixRTC and [LiveKit], so your homeserver needs a LiveKit
> service set up, the same one Element Call uses. Sharing your screen works from
> a computer, not from a phone yet.

## Building

You need [Rust](https://rustup.rs) and the libvpx submodule:

```bash
git submodule update --init --depth 1 third_party/libvpx
```

Then, on macOS, this builds a dev `.app` with its own data, separate from an
installed horo, and opens it:

```bash
scripts/desktop-dev.sh
```

On Windows and Linux:

```bash
cargo run -p horo-desktop
```

Windows also needs [NASM](https://www.nasm.us) and [MSYS2](https://www.msys2.org)
with `make`, `diffutils` and `perl`, to build libvpx.

<details>
<summary>Packages to install first on Debian and Ubuntu</summary>

```bash
sudo apt-get install -y build-essential pkg-config nasm cmake \
  libasound2-dev libdbus-1-dev libssl-dev libzstd-dev \
  libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev \
  libx11-xcb-dev libxcb1-dev libvulkan-dev \
  libfontconfig1-dev libfreetype6-dev \
  libpipewire-0.3-dev libclang-dev
```

</details>

For phones, see [docs/ios.md](docs/ios.md) and
[`apps/android/android/build.sh`](apps/android/android/build.sh).

### Finding your way around

| | |
|---|---|
| [`crates/horo-core`](crates/horo-core) | Matrix: accounts, sync, rooms, encryption, search |
| [`crates/horo-rtc`](crates/horo-rtc) | Calls: MatrixRTC, LiveKit, audio and video |
| [`crates/horo-ui`](crates/horo-ui) | The interface, shared by every platform |
| [`apps`](apps) | The desktop, iOS and Android apps |

### Testing

```bash
cargo test --workspace
```

That skips the tests that need a homeserver. To run those too, start a throwaway
Synapse in Docker:

```bash
scripts/test-homeserver/start.sh
HORO_TEST_HOMESERVER=http://localhost:8008 cargo test -p horo-core --test homeserver
```

Releases are covered in [docs/releasing.md](docs/releasing.md).

## License

[AGPL-3.0-or-later](LICENSE).

[Matrix]: https://matrix.org
[GPUI]: https://www.gpui.rs
[LiveKit]: https://livekit.io
[releases]: https://github.com/gitautas/horo/releases/latest
