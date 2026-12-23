## What's new in v0.16.1

### Voice messages
- **No more gaps on iPhone and iPad**: recordings had pieces missing, because the microphone kept restarting while you spoke. They now come through whole.
- **Heard with the ring switch on silent** on iPhone and iPad, and playing one right after recording no longer cuts it off.
- **Recording pauses what's playing**, so it doesn't end up in your message.
- **The keyboard stays down** on phones after you send or cancel a recording.
- **Music is only stopped while a voice message plays** on iPhone and iPad, not for as long as the chat stays open.
- **If the microphone hears nothing**, horo tells you instead of quietly sending nothing.

v0.16.0 was never published, so everything new in it is listed here too.

### Android
- **Calls**: join voice and video calls from your phone. horo asks for the microphone and camera when they're first needed, you can flip the camera, and a call carries on while you use other apps. If a call can't be joined, the chat says why. Sharing your screen from Android isn't there yet.
- **Videos and voice messages** play right in the chat.
- **Links and files** open in your phone's other apps, and pictures and files can be saved to the phone.
- **Back** (the button or a swipe) closes what's open, then returns to the screen before.
- **Emoji and flags** are drawn properly, including the ones you compare when verifying a device.
- **Typing**: the keyboard no longer covers what you're writing, its enter key submits forms, and digits and symbols work on every keyboard.
- **Fixed** a crash on launch, and a black screen when coming back to the app.

### iPhone and iPad
- **Save pictures, videos and files**: "save" now opens the share sheet, so you can keep them in Photos or Files, or hand them to another app. For a video, press and hold it in the chat.
- **Single sign-on** works: the sign-in page opens over horo.

### On phones
- **Swipe a message to the left** to reply to it.
- **Picture viewer gestures**: swipe between pictures, pull one up or down to close it, and pinch to zoom.

### Calls
- **Calls hold up on a slow connection**: when yours can't carry the full picture, you get a smaller live one and keep hearing people, instead of a frozen picture and broken-up voice. Your own camera is sent at a size your connection can carry too. Full size comes back by itself once there's room.
- **Lighter video calls**: horo only receives the video you're looking at, at the size it's shown, which saves data and processing in larger calls.
- **Less lag on busy computers**: when yours can't keep up with incoming video, horo skips ahead to the present instead of falling further behind.

### Everywhere
- **Link previews in encrypted rooms**: YouTube, SoundCloud, Spotify, Vimeo, TikTok and Reddit links now show a card there too. Only those sites are asked, never the page a sender picked, and other links still wait for the setting in **Settings**. Turning link previews off turns these off as well.
- **Device verification** no longer gets stuck when you press verify on both devices at once, and a request now shows up wherever you are in the app.
- **Clearer room events**: changes to a room are described in words, with who made them, and technical events are hidden.
- **Failed saves say so**: if a file can't be saved, horo now tells you why.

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
