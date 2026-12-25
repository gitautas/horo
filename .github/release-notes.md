## What's new in v0.17.0

### Messages that get where they're going
- **One failed message no longer blocks a room.** The rest still go out, and horo keeps trying after a connection problem. A message that couldn't be sent has "try again" and "remove" under it.
- **Leave a room while it's sending** and everything still goes out: files, and the text after them. If something fails, a notice names the room.
- **Forwarding works to any room**, not only the one on screen.
- **Edits, reactions and poll votes the server refuses are taken back**, and horo tells you. They used to look as if they had gone through.
- On a Mac, a video that can't be previewed no longer holds up everything sent after it.

### Threads and unread counts
- **An open thread shows new replies as they arrive.**
- **Replies in threads no longer leave a room unread** after you've seen them.

### Menus and the keyboard
- **Typing works again right after you close a dialog or search**, without a click first.
- Pressing a button again closes its menu instead of reopening it, and Esc closes the status menu, pinned messages and the forward dialog.
- Clicks no longer go through pinned messages, or a message's buttons, to what's underneath.
- A note on someone's profile is saved however you close the card.

### Calls
- **Resizing the small call window no longer moves it**, and it doesn't jump when you pick it up.

### Emoji and sticker packs
- **Editing a room's pack can no longer wipe it** when the server has a hiccup.
- A renamed pack shows its new name at once, and several quick changes all stick.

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

An early test build: it hasn't been tried on many phones yet, and it can't
share its screen in calls yet. Open the `.apk` on the phone and allow your
browser or file manager to **install unknown apps** when Android asks. Or, from
a computer: `adb install horo_*_android_arm64.apk`.

### Linux — `.deb` / `.AppImage` (x86_64 `amd64` and arm64 `aarch64`)

- **AppImage:** `chmod +x horo_*.AppImage`, then run it. No installation needed.
- **deb:** requires Ubuntu 24.04+ (glibc 2.39+) or equivalent distro with
  Vulkan, PipeWire, and `xdg-desktop-portal`:
  `sudo apt install ./horo_*.deb`
- Native voice, camera, and screen sharing work on Wayland and X11 via PipeWire.
