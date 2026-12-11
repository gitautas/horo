## What's new in v0.12.55

### Photos and videos no longer say where you were

Phones and cameras write the place a photo or video was taken into the file,
and horo used to send that along. Now it's removed before uploading:
attachments, pasted pictures, room and space pictures, banners, covers and
emotes. That covers JPEG, PNG, WebP, HEIC, AVIF and TIFF pictures, and MP4 and
MOV videos. The picture itself isn't touched.

Most photos also lose their date and camera model. If horo can't clean a HEIC
photo or a video, it won't send it, and says so.

Files you sent with an earlier version still have their location in them.

### Spaces show what's unread

A space's icon now has a mark when something in it is new, and the number of
new messages in its rooms, in another colour if one mentions you. Before,
spaces never showed anything.

### Better previews in the room list

A room's preview is now its newest message. If this device can't decrypt that
message yet, it says "encrypted message" with the right date, instead of
showing something older. Joins and leaves no longer show up as the last
message.

<!-- Prepend the changelog for this release above this line before publishing. -->

## Updating

Installed apps on macOS, Windows, and Linux (AppImage and `.deb`, via `pkexec`)
update themselves: they check on launch and install minisign-verified releases
in-app.

This release is **desktop only** (macOS, Windows, Linux).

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

### Linux — `.deb` / `.AppImage` (x86_64 `amd64` and arm64 `aarch64`)

- **AppImage:** `chmod +x horo_*.AppImage`, then run it. No installation needed.
- **deb:** requires Ubuntu 24.04+ (glibc 2.39+) or equivalent distro with
  Vulkan, PipeWire, and `xdg-desktop-portal`:
  `sudo apt install ./horo_*.deb`
- Native voice, camera, and screen sharing work on Wayland and X11 via PipeWire.
