## What's new in v0.13.0

### The screen stays on during a call

On macOS, Windows, Linux and iPhone, your screen no longer dims, locks or goes
to sleep while you're in a call, voice-only ones included. When the call ends,
your normal sleep settings apply again. Android doesn't do this yet.

### Video on iPhone and iPad

- **Videos in messages** now play right in the chat, with pause, a progress bar
  and a preview picture. iPhones can't play WebM, so horo says so for those.
- **Video calls** show other people's cameras and shared screens, in the small
  call window and in full screen.
- **Your camera** can be turned on in a call, with a button to switch between
  the front and back one. This part is new and has had little testing on real
  phones. Sharing the phone's own screen isn't possible yet.

### Also fixed

- Videos filmed upright on a phone now play upright on macOS too, instead of
  on their side.
- The update notice can be closed with its ✕ after an update has installed,
  not only before.

### If you're coming from an earlier v0.12

Recent versions also brought the iPhone and iPad app, an early Android test
build, verifying your own devices without it cancelling itself, removing the
location from photos and videos before they're sent, and unread marks on
spaces.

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
