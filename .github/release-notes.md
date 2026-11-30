## What's new in v0.12.41

### Hardware video encoding is now on by default

Your camera and screen are now sent as H.264 from your graphics card instead
of VP8 on the CPU, wherever your computer can do that (macOS, Windows, and
Linux with VA-API). Calls with video use much less CPU.

- People who can't decode H.264 (an older horo, or a computer without H.264
  support) no longer see a black tile: horo also sends them a VP8 copy, and
  only makes it while they're watching.
- The setting is on for everyone after this update, even if you had left it
  off before. You can turn it off in **Settings → hardware video encoding**.

### Less CPU for other people's video on Linux

On Linux, incoming VP8 video (from Element Call in a browser, and from anyone
without hardware encoding) is now decoded on your graphics card too, like
H.264 since v0.12.40. If the graphics card has trouble with a stream, horo
quietly switches that stream back to the CPU.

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
