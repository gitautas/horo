# horo on iOS

`apps/ios` is horo's iPhone and iPad app: the same `horo-ui` shell as the
desktop, on gpui's iOS backend. The Rust binary is the app's executable and
`apps/ios/ios/build.sh` packs it into an `.app`; there's no Xcode project.

## Simulator

```bash
apps/ios/ios/build.sh sim
xcrun simctl install booted target/aarch64-apple-ios-sim/horo.app
xcrun simctl launch --console booted lt.uwu.uwum
```

## iPhone

Once per week (a free personal team's profiles last 7 days), with the phone
connected, unlocked and in Developer Mode, and Xcode signed in to the Apple
account:

```bash
apps/ios/ios/profile.sh
```

It builds a stub app with horo's bundle id (`lt.uwu.uwum`) so Xcode registers
the phone and writes a development profile. Then:

```bash
RELEASE=1 apps/ios/ios/build.sh device
xcrun devicectl device install app --device <udid> target/aarch64-apple-ios/horo.app
xcrun devicectl device process launch --device <udid> lt.uwu.uwum
```

The first launch on the phone stops at "Untrusted Developer": allow it under
Settings → General → VPN & Device Management.

`HORO_IOS_PROFILE` and `HORO_IOS_IDENTITY` override the profile and signing
identity `build.sh device` picks.

## .ipa

`build.sh device` also writes `target/aarch64-apple-ios/horo.ipa`, signed like
the `.app`, so it installs only on phones in its profile and stops opening when
the profile expires.

`build.sh ipa` builds the same app with only an ad-hoc signature, for
sideloading: AltStore, SideStore or Sideloadly re-sign it with the installer's
own Apple ID (a free one works, and AltStore and SideStore refresh it before
the 7 days run out). Each release attaches one as `horo_<version>_ios.ipa`
(the `ios` job in `release.yml`). It isn't in `latest.json`: the iOS app
doesn't update itself, the sideloading tool installs the new `.ipa` over it.

## Logs

The app logs to stderr and to `Library/Application Support/lt.uwu.uwum/horo.log`
in its container (panics to `panic.log` beside it). On the simulator:

```bash
cat "$(xcrun simctl get_app_container booted lt.uwu.uwum data)/Library/Application Support/lt.uwu.uwum/horo.log"
```

On the phone:

```bash
xcrun devicectl device copy from --device <udid> --domain-type appDataContainer --domain-identifier lt.uwu.uwum --source "Library/Application Support/lt.uwu.uwum/horo.log" --destination horo.log
```
