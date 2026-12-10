#!/usr/bin/env bash
# Build the gpui phone spike as an .app.
#
#   spikes/gpui-mobile/ios/build.sh sim       # simulator, ad-hoc signed
#   spikes/gpui-mobile/ios/build.sh device    # iPhone, signed for development
#
# The Rust binary is the app's executable; no Xcode project is involved. A
# device build needs a development provisioning profile for
# lt.uwu.spike.mobile (see profile/ — Xcode makes one on first build) and
# its signing identity.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
kind="${1:-sim}"
case "$kind" in
  sim) target=aarch64-apple-ios-sim ;;
  device) target=aarch64-apple-ios ;;
  *) echo "usage: $0 sim|device" >&2; exit 2 ;;
esac

cd "$root"

# The iOS fixes to gpui and gpui-component (see vendor.sh).
read -ra patched <<< "$("$root/apps/ios/ios/vendor.sh" "$target")"

IPHONEOS_DEPLOYMENT_TARGET=15.0 cargo build -p spike-gpui-mobile --target "$target" ${RELEASE:+--release} "${patched[@]}"
profile_dir=${RELEASE:+release}
bin="$root/target/$target/${profile_dir:-debug}/mobile"

app="$root/target/$target/horo-spike.app"
rm -rf "$app"
mkdir -p "$app"
cp "$bin" "$app/mobile"
cp "$here/Info.plist" "$app/Info.plist"

if [ "$kind" = sim ]; then
  codesign --force --sign - "$app"
else
  : "${SPIKE_PROFILE:?SPIKE_PROFILE must point at the .mobileprovision for lt.uwu.spike.mobile}"
  : "${SPIKE_IDENTITY:?SPIKE_IDENTITY must name the Apple Development signing identity}"
  cp "$SPIKE_PROFILE" "$app/embedded.mobileprovision"
  security cms -D -i "$SPIKE_PROFILE" > "$app/../profile.plist"
  plutil -extract Entitlements xml1 -o "$app/../entitlements.plist" "$app/../profile.plist"
  codesign --force --sign "$SPIKE_IDENTITY" --entitlements "$app/../entitlements.plist" "$app"
fi
echo "$app"
