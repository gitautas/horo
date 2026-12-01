## What's new in v0.12.49

### Categories in spaces

You can now group a space's rooms under headings, the way servers do on
Discord. Make one from the **+** next to the space name (choose
**category** as the kind) or from the space's right-click menu.

- **Drag rooms around** to file and order them: drop on a room to put it
  above that one, on a heading to put it first in that category, or in the
  gap at the end of a group to put it last. Drag a heading onto another to
  reorder categories.
- Click a heading to collapse it; the open room, unread rooms and voice
  rooms with a call going still show. Right-click it to rename, move or
  delete it (its rooms stay, back on top of the list).
- The **+** on a heading makes a new room straight into that category, and
  a room's right-click menu can move it to another.
- Text and voice rooms are no longer split into separate sections: they
  sit wherever you put them.

Everyone in the space sees the same categories in horo. Other Matrix apps
keep showing the space's rooms as before.

### Making rooms

- The address fills itself in from the name (`Movie Night` →
  `#movie-night`) until you change it. If that address is already taken,
  horo picks the next free one (`#movie-night-2`) instead of failing.
- A room someone adds to a space now shows up for everyone in it right
  away, instead of after something else happened.
- The make-a-room dialog no longer offers "space" as a room kind.

### Calls

The floating call window only appears once someone turns on a camera or
shares their screen. Voice-only calls stay in the sidebar's voice panel.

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
