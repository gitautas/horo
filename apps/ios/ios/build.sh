#!/usr/bin/env bash
# Build horo for iOS as an .app (and, for the iPhone, an .ipa beside it).
#
#   apps/ios/ios/build.sh sim       # simulator, ad-hoc signed
#   apps/ios/ios/build.sh device    # iPhone, signed for development
#   apps/ios/ios/build.sh ipa       # iPhone, unsigned, for sideloading
#   RELEASE=1 apps/ios/ios/build.sh device
#
# `device` and `ipa` also zip the .app into target/aarch64-apple-ios/horo.ipa
# (its path goes to stderr; stdout is still just the .app's).
# The `ipa` one is what releases ship: it carries only an ad-hoc signature,
# so it installs through a tool that re-signs it with the installer's own
# Apple ID (AltStore, SideStore, Sideloadly), not straight onto a phone.
#
# The Rust binary is the app's executable; there's no Xcode project. A device
# build needs a development provisioning profile for lt.uwu.uwum
# (HORO_IOS_PROFILE) and its signing identity (HORO_IOS_IDENTITY). With them
# unset it takes the newest profile Xcode has made for lt.uwu.uwum and the
# first Apple Development identity in the keychain.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
kind="${1:-sim}"
case "$kind" in
  sim) target=aarch64-apple-ios-sim ;;
  device | ipa) target=aarch64-apple-ios ;;
  *) echo "usage: $0 sim|device|ipa" >&2; exit 2 ;;
esac

cd "$root"

# The iOS fixes to gpui and gpui-component (see vendor.sh).
read -ra patched <<< "$("$here/vendor.sh" "$target")"

IPHONEOS_DEPLOYMENT_TARGET=15.0 cargo build -p horo-ios --target "$target" ${RELEASE:+--release} "${patched[@]}"
profile_dir=${RELEASE:+release}
bin="$root/target/$target/${profile_dir:-debug}/horo"

app="$root/target/$target/horo.app"
rm -rf "$app"
mkdir -p "$app"
cp "$bin" "$app/horo"
cp "$here/Info.plist" "$app/Info.plist"
version="$(cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"]=="horo-ios"))')"
plutil -replace CFBundleShortVersionString -string "$version" "$app/Info.plist"
plutil -replace CFBundleVersion -string "$version" "$app/Info.plist"

if [ "$kind" != device ]; then
  codesign --force --sign - "$app"
else
  profile="${HORO_IOS_PROFILE:-}"
  if [ -z "$profile" ]; then
    while IFS= read -r p; do
      if security cms -D -i "$p" 2>/dev/null | grep -q '<string>[A-Z0-9]*\.lt\.uwu\.uwum</string>'; then profile="$p"; break; fi
    done < <(ls -t "$HOME/Library/Developer/Xcode/UserData/Provisioning Profiles"/*.mobileprovision 2>/dev/null)
  fi
  : "${profile:?no provisioning profile for lt.uwu.uwum: set HORO_IOS_PROFILE, or run apps/ios/ios/profile.sh}"
  identity="${HORO_IOS_IDENTITY:-$(security find-identity -v -p codesigning | sed -n 's/.*"\(Apple Development: [^"]*\)".*/\1/p' | head -1)}"
  : "${identity:?no Apple Development identity in the keychain: set HORO_IOS_IDENTITY}"
  cp "$profile" "$app/embedded.mobileprovision"
  security cms -D -i "$profile" > "$app/../profile.plist"
  plutil -extract Entitlements xml1 -o "$app/../entitlements.plist" "$app/../profile.plist"
  codesign --force --sign "$identity" --entitlements "$app/../entitlements.plist" "$app"
fi

if [ "$kind" = sim ]; then
  echo "$app"
  exit 0
fi

# An .ipa is the .app under Payload/, zipped.
ipa="$root/target/$target/horo.ipa"
payload="$(mktemp -d)"
trap 'rm -rf "$payload"' EXIT
mkdir "$payload/Payload"
cp -R "$app" "$payload/Payload/"
rm -f "$ipa"
(cd "$payload" && zip -qry "$ipa" Payload)
echo "$ipa" >&2
echo "$app"
