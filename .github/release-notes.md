## What's new in v0.15.3

- **Calls hold up on a slow download**: when your connection can't take the full picture, you now get a smaller live one and keep hearing people, instead of a frozen picture and broken-up voice. Full size comes back by itself once there's room.
- **And on a slow upload**: your camera is sent at a size your connection can carry, so others see you live rather than seconds late. It returns to full size within seconds when the connection recovers.
- **Lighter video calls**: horo only receives the video you're looking at, at the size it's shown, which saves data and processing in larger calls.
- **Less lag on busy computers**: when yours can't keep up with incoming video, horo skips ahead to the present instead of falling further behind.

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

### macOS — `.dmg` (Apple Silicon: `aarch64`)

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
