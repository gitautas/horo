## What's new in v0.12.40

### Hardware video on Linux

On Linux, horo can now encode and decode video calls on your graphics card
(through VA-API), as it already did on macOS and Windows.

- **Watching:** H.264 video from people using hardware video encoding is
  decoded on the GPU. Before, Linux couldn't show H.264 at all and those people
  appeared as a black tile.
- **Sending:** turn on **Settings → hardware video encoding** to send your
  camera and screen as H.264 from the GPU instead of VP8 on the CPU. This uses
  much less CPU in calls. It takes effect from your next call.
- horo checks the graphics card when it first needs video, by encoding and
  decoding a few test pictures. If there is no VA-API driver, or the driver
  doesn't do H.264 or fails the test, everything stays on VP8 like before.
  Tested on Intel graphics with `intel-media-driver`.

People on horo older than v0.12.32, or on Linux before this release, still
can't decode H.264, so they see a black tile if you turn the setting on.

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
