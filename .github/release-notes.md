## What's new in v0.14.0

### Voice & calls
- **Global Push-to-Talk keybinds everywhere**: Push-to-Talk now works when horo isn't focused on macOS and Windows too (not just Linux/X11), and supports modifier chords like `Ctrl+Shift+V`.
- **Audio attenuation**: Screen-share audio automatically ducks while someone in the call is speaking, with a slider in **Settings → Voice**.
- **Call soundboard**: Play built-in sound clips right into your call from the new soundboard button in the call bar, with its own volume slider and mute toggle.
- **Watch Stream & live previews**: Shared screens in calls now show a **Watch Stream** card until you choose to watch, and sidebar rooms show a **LIVE** badge and hover preview of who is in the call or streaming.

### GIFs & animated images
- **GIF picker & favorites**: Search and browse trending GIFs directly in the emoji picker (powered by KLIPY, with optional custom key in **Settings → Emotes & Stickers**) and star favorites for quick reuse.
- **Animated GIFs**: GIFs now animate smoothly both in the picker previews and in the chat timeline.

### Messaging, search & presence
- **Smarter room search**: Filter by `from:`, `has:image|video|audio|file|link|poll|sticker`, `is:pinned`, `mentions:`, `before:YYYY-MM-DD`, `after:YYYY-MM-DD`, `during:YYYY-MM-DD`, and quoted `"exact phrases"` (spaces after colons like `has: audio` work too). Search automatically loads older room history when needed and shows a scrollable results list.
- **Dynamic timestamps**: Send and read `<t:UNIX:style>` timestamps that adapt to everyone's local timezone, or type `/ts +2h` / `/ts now`.
- **Cozy & Compact density**: Switch between Cozy and Compact message layouts in **Settings → Appearance**.
- **Silent messages**: Prefix a message with `@silent ` or `/silent ` to send it without notifying anyone.
- **Multi-select messages**: Right-click a message → **select message** to select multiple messages and copy, forward, or delete them together.
- **Do Not Disturb & Invisible modes**: Set **Do Not Disturb** (silences all notifications, sounds, and call ringing) or **Invisible** from the bottom-left status menu; your choice now persists across restarts.

<!-- Prepend the changelog for this release above this line before publishing. -->

## Updating

Installed apps on macOS, Windows, and Linux (AppImage and `.deb`, via `pkexec`)
update themselves: they check on launch and install minisign-verified releases
in-app.

The iPhone and iPad app doesn't update itself: install the new `.ipa` over the
old one the same way you installed it (see below). Your account and messages
stay.

The Android app doesn't update itself yet either: install the new `.apk` over
the old one. Your account and messages stay.

## Installing

These builds are **not code-signed** yet, so each OS warns on first launch. This is
expected; here is how to get past it.

### macOS — `.dmg` (Apple Silicon: `aarch64`, Intel: `x64`)

The app is ad-hoc signed but not notarized. On first launch macOS will refuse to
open it ("Apple could not verify…"). Either:

1. Open **System Settings → Privacy & Security**, scroll down, and click
   **Open Anyway** (macOS 15+ removed the old right-click → Open shortcut), or
2. clear the quarantine flag in a terminal: `xattr -cr /Applications/horo.app`

### Windows — `-setup.exe` (x64)

SmartScreen will show "Windows protected your PC". Click **More info → Run anyway**.
The `-setup.exe` (NSIS) installer installs per-user into `%LOCALAPPDATA%\horo`
and needs no admin rights. On Windows-on-ARM devices, use the x64 build — it
runs under emulation.

### iPhone and iPad — `_ios.ipa` (iOS 15+)

The `.ipa` isn't signed for any device, so it installs through a sideloading
tool that signs it with your own Apple ID (a free one works):
[AltStore](https://altstore.io), [SideStore](https://sidestore.io) or
[Sideloadly](https://sideloadly.io). Open the `.ipa` with the tool, then on
the phone allow the developer under **Settings → General → VPN & Device
Management**. With a free Apple ID the app stops opening after 7 days unless
the tool refreshes it (AltStore and SideStore do this in the background).

### Android — `_android_arm64.apk` (Android 8+, 64-bit ARM phones)

An early test build: it hasn't been tried on many phones yet, and calls don't
work on it yet. Open the `.apk` on the phone and allow your browser or file
manager to **install unknown apps** when Android asks. Or, from a computer:
`adb install horo_*_android_arm64.apk`.

### Linux — `.deb` / `.AppImage` (x86_64 `amd64` and arm64 `aarch64`)

- **AppImage:** `chmod +x horo_*.AppImage`, then run it. No installation needed.
- **deb:** requires Ubuntu 24.04+ (glibc 2.39+) or equivalent distro with
  Vulkan, PipeWire, and `xdg-desktop-portal`:
  `sudo apt install ./horo_*.deb`
- Native voice, camera, and screen sharing work on Wayland and X11 via PipeWire.
