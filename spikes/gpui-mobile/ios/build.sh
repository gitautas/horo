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

# gpui-component 0.10's input never gets the iOS keyboard, and its Return
# inserts a newline instead of submitting; gpui-base-ios.patch fixes both
# (see docs/spikes/gpui-mobile.md). Patch a copy of the registry source and
# point cargo at it for this build only.
registry_src="$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/gpui-base-0.10.0 2>/dev/null | head -1)"
if [ -z "$registry_src" ]; then
  cargo fetch --target "$target" >/dev/null
  registry_src="$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/gpui-base-0.10.0 | head -1)"
fi
vendored="$root/target/spike-vendor/gpui-base"
if [ ! -f "$vendored/.patched" ]; then
  rm -rf "$vendored"
  mkdir -p "$(dirname "$vendored")"
  cp -R "$registry_src" "$vendored"
  patch -d "$vendored" -p1 < "$here/gpui-base-ios.patch"
  touch "$vendored/.patched"
fi

IPHONEOS_DEPLOYMENT_TARGET=15.0 cargo build -p spike-gpui-mobile --target "$target" ${RELEASE:+--release} \
  --config "patch.crates-io.gpui-base.path=\"$vendored\""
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
