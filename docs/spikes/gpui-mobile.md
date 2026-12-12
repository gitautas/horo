# Spike: gpui and voice on a phone

Phase 0, spikes 1 and 5 of [the rewrite plan](../gpui-rewrite-plan.md). Code:
[`spikes/gpui-mobile`](../../spikes/gpui-mobile/src). Run on an iPhone 13
(iOS, physical) and the iPhone 17 Pro simulator. **Android was not run**:
no device was connected.

**Verdict for iOS: go.** horo's chat screen runs on gpui on a real iPhone,
with native-feeling scrolling and the system keyboard, after an 18-line fix
to gpui-component. Apple's voice-processing echo canceller, driven from
Rust, removed the loudspeaker's echo down to the room's noise floor.

## The plan's biggest risk, resolved differently than expected

The plan assumed iOS meant a community `gpui-mobile` fork. It doesn't need
one: **Zed now ships an iOS backend** (`gpui_ios`). It is published in the
same `gpui-pre` snapshot gpui-component builds on, as `gpui-pre-ios`
0.3.12, and `gpui-pre-platform` selects it automatically on iOS. It covers:
- the UIKit app lifecycle, with a scene delegate gpui provides;
- Metal rendering through the shared Apple renderer;
- native text input via a hidden `UITextInput` view;
- the keyboard and safe-area insets (`window.insets()`);
- touch, with a gesture recognizer that turns taps into clicks and pans into
  scrolling with momentum.

The app is just a Rust binary inside an `.app`. There is no Xcode project
and no Swift; Xcode is only needed once, to mint a provisioning profile.

## Spike 1: the chat screen

A header showing the live insets, 300 messages of mixed height (Latin,
Japanese, emoji), and gpui-component's `Textarea` as the composer, pinned
above the keyboard.

Checked by you on the iPhone 13, all eight passed:

| Check | Result |
|-------|--------|
| Layout clears the notch and home indicator | ✓ (safe area 47 top / 34 bottom; 62 / 34 on the 17 Pro) |
| Dragging tracks the finger | ✓ (also measured in the simulator: 301 pt for a 300 pt drag) |
| A flick coasts | ✓ |
| Rotation re-lays out the screen | ✓ |
| Tapping the composer opens the keyboard, composer rides above it | ✓ (with the fix below) |
| Typing, suggestions, autocorrect, sentence capitals | ✓ (with the fix below) |
| Return sends | ✓ (with the fix below) |
| Japanese composition and the emoji keyboard | ✓ |

### What gpui-component got wrong on iOS

gpui-component is desktop-first. Its input (in `gpui-base`) fails on iOS in
two ways, both fixed by
[`gpui-base-ios.patch`](../../apps/ios/ios/gpui-base-ios.patch).
[`build.sh`](../../spikes/gpui-mobile/ios/build.sh) applies it to a copy of
the registry source for the spike build only.

1. **No keyboard, no typing.** iOS only makes gpui's hidden text view first
   responder when the focused input reports its length
   (`EntityInputHandler::text_length_utf16`). gpui-base doesn't implement it,
   so the default `None` meant the composer took focus (caret, focus ring)
   but UIKit never sent it a keystroke. The fix is 4 lines.
2. **Return inserted a newline instead of sending.** UIKit delivers the
   software keyboard's return key as inserted text (`"\n"`), not as an Enter
   keystroke, so the submit-on-Enter key binding never fired. Fixed by
   treating `"\n"` as Enter where Enter submits.

Also learned:
- gpui-base turns **autocorrect and capitalisation off by default**, which
  is right for code and wrong for chat. The composer needs
  `.autocorrect(true).autocapitalize(Sentences)`.
- gpui-component's **theme is light by default** and doesn't follow the
  app's own colours. Set it (`Theme::change(Dark)`) or text can come out
  white on white.

Both input fixes belong upstream. Until they land, horo carries the patch
(`[patch.crates-io]` against a vendored gpui-base).

### Simulator vs device

The simulator was enough to find both input bugs and check the layout. It
can't stand in for the device on three things:
- the on-screen keyboard: the simulator was using the Mac's keyboard, so
  `kb` stayed 0;
- the feel of momentum scrolling: synthetic flicks are too short to judge;
- autocorrect: it mangles synthetic typing ("hello from the" became "Helio
  fronte tie").

Screenshots off the physical phone didn't work: `devicectl device capture
screenshot` and `idevicescreenshot` both failed over the network pairing.
The device checks were done by hand.

## Spike 5: echo cancellation on iOS, from Rust

[`echo.rs`](../../spikes/gpui-mobile/src/echo.rs), about 250 lines, uses
AudioToolbox and AVAudioSession through the objc2 bindings, with no C or
Swift. With the phone flat on a table at about 75% volume, it plays a
300 Hz → 3 kHz chirp every half second through the loudspeaker while
recording the microphone. It ignores the first second (adaptation), then
measures the level:

| Run | Unit, session mode | Mic level |
|-----|--------------------|-----------|
| Room, nothing playing | RemoteIO, `Measurement` | −78.0 dBFS |
| Chirp, raw microphone | RemoteIO, `Measurement` | −44.3 dBFS |
| Chirp, voice processing | VoiceProcessingIO, `VoiceChat` | −77.8 dBFS |

**VPIO took the echo down by 33.6 dB, to within 0.2 dB of the silent room.**
So 33.6 dB is a lower bound set by the room's noise floor, not by the
canceller. The chirp sweeps, so stationary-noise suppression can't take the
credit. This was one run in one room, as a go/no-go rather than a
characterisation.

What it confirms for `horo-devices`:
- Owning the audio session from Rust is straightforward: category
  `PlayAndRecord`, mode `VoiceChat`, `DefaultToSpeaker`, and both callbacks
  (render and input) on the real-time thread.
- VPIO wants the same mono Float32 format on both buses; the session's
  sample rate is used as-is.
- The microphone prompt needs `NSMicrophoneUsageDescription` in
  `Info.plist`; the test waited for the grant rather than requesting it
  (`requestRecordPermission`), which the real app should do up front.

Not covered: Bluetooth and headset routes, interruptions (a phone call),
running in the background (`audio`/`voip` modes), and VPIO's own AGC
fighting the noise gate. These belong to Phase 5.

## Android

Not run: no Android device was connected. Two leads for when one is:
- `gpui-pre-platform` has no Android backend; its docs mention Android only
  in comments on `WindowInsets`.
- A `gpui-pre-mobile` crate on crates.io claims iOS and Android (wgpu/Vulkan)
  against the same `gpui-pre` snapshot, which would make it the candidate.

Until that's checked, Android is the open half of the plan's D1 decision.

**Update:** `gpui-pre-mobile` 0.1.0 (Longbridge's) needed seven small fixes to
move from `gpui-pre` 0.3.5 to horo's 0.3.12 (`apps/android/android/patches/`),
after which all of horo builds for `aarch64-linux-android` unchanged and
`apps/android/android/build.sh` packages a sideloadable .apk. It has not yet
been run on a phone, so none of the eight checks above are answered for
Android.
