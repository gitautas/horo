## What's new in v0.12.51

### Categories stay in sync

When you change a space's categories, every other device with that space
open now shows the change right away. Before, a device that already had
the space open kept the old layout until you switched away and back.

### Device verification reminder

The "this device isn't verified yet" notice is smaller and now has a close
button. Dismissing it hides it until you restart horo or switch accounts,
so the reminder comes back later. The "new device wants in" prompt got the
same more compact look.

### Categories in spaces

If you're coming from v0.12.48: spaces can now group their rooms under
headings, the way servers do on Discord. Make one from the **+** next to
the space name (choose **category**) or the space's right-click menu,
then drag rooms around to file and order them. Everyone in the space sees
the same categories in horo.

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
