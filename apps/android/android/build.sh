#!/usr/bin/env bash
# Build horo for Android and package it as a sideloadable .apk:
#
#   apps/android/android/build.sh            # release build, arm64 phones
#   apps/android/android/build.sh debug      # unoptimised horo crates
#
# Writes apps/android/target/horo-<version>-arm64.apk, so it installs with
# `adb install` or by opening the file on the phone ("install unknown apps").
# It's signed with the key in HORO_ANDROID_KEYSTORE (a keystore file; with
# HORO_ANDROID_KEYSTORE_PASSWORD, HORO_ANDROID_KEY_ALIAS and
# HORO_ANDROID_KEY_PASSWORD), which releases set to horo's release key, or
# else with the debug key (~/.android/debug.keystore, made if missing).
# Android installs an .apk over an installed one only when the keys match.
# HORO_ANDROID_PACKAGE builds it as another app (lt.uwu.uwum.dev, say) that
# installs beside horo, with its own data.
#
# Needs: the Android SDK (ANDROID_HOME) with build-tools, a platform and an
# NDK (ANDROID_NDK_HOME, or the newest under $ANDROID_HOME/ndk), a JDK,
# `cargo install cargo-ndk` and `rustup target add aarch64-linux-android`.
# No Gradle: javac, d8, aapt2, zipalign and apksigner do the packaging.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
crate="$(cd "$here/.." && pwd)"
root="$(cd "$crate/../.." && pwd)"
profile="${1:-release}"
min_sdk=26
abi=arm64-v8a
rust_target=aarch64-linux-android
package="${HORO_ANDROID_PACKAGE:-lt.uwu.uwum}"

sdk="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
[ -d "$sdk" ] || { echo "set ANDROID_HOME to the Android SDK" >&2; exit 1; }
newest() { ls -d "$1"/* 2>/dev/null | sort -V | tail -1; }
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$(newest "$sdk/ndk")}"
tools="$(newest "$sdk/build-tools")"
platform="$(newest "$sdk/platforms")"
android_jar="$platform/android.jar"
target_sdk="$(basename "$platform" | sed 's/^android-//; s/[^0-9].*//')"

# The app's version is the workspace's.
version="$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)"
IFS=. read -r major minor patch <<< "$version"
version_code=$((major * 1000000 + minor * 1000 + patch))

# The Rust library, against a patched gpui-pre-mobile.
"$here/vendor.sh"
"$here/emoji-font.sh"
cargo_flags=()
[ "$profile" = release ] && cargo_flags+=(--release)
(cd "$crate" && cargo ndk -t "$abi" -P "$min_sdk" build "${cargo_flags[@]}")
lib="$crate/target/$rust_target/$profile/libhoro.so"

out="$crate/target/apk"
rm -rf "$out"
mkdir -p "$out/res/mipmap-xxxhdpi" "$out/classes" "$out/dex" "$out/stage/lib/$abi" "$out/stage/assets/fonts"

# Not aapt2's --rename-manifest-package: it leaves the provider's authority as
# it was, and Android won't install two apps with the same one.
sed "s/lt\.uwu\.uwum/$package/g" "$here/AndroidManifest.xml" > "$out/AndroidManifest.xml"

# Resources: just the launcher icon, the desktop app's.
cp "$root/apps/desktop/packaging/icons/icon.png" "$out/res/mipmap-xxxhdpi/ic_launcher.png"
"$tools/aapt2" compile --dir "$out/res" -o "$out/res.zip"
"$tools/aapt2" link -o "$out/base.apk" -I "$android_jar" \
  --manifest "$out/AndroidManifest.xml" \
  --min-sdk-version "$min_sdk" --target-sdk-version "$target_sdk" \
  --version-code "$version_code" --version-name "$version" \
  "$out/res.zip"

# The activity and file picker gpui-pre-mobile calls into.
javac --release 11 -nowarn -classpath "$android_jar" -d "$out/classes" $(find "$here/java" -name '*.java')
"$tools/d8" --release --min-api "$min_sdk" --lib "$android_jar" --output "$out/dex" $(find "$out/classes" -name '*.class')

# The library goes in compressed (a ~35 MB download with the font, not ~75 MB); Android
# unpacks it on install.
cp "$lib" "$out/stage/lib/$abi/"
cp "$out/dex/classes.dex" "$out/stage/"
cp "$crate/target/vendor/fonts/"NotoColorEmoji* "$out/stage/assets/fonts/"
cp "$out/base.apk" "$out/unaligned.apk"
(cd "$out/stage" && zip -q -r -9 "$out/unaligned.apk" "lib/$abi/libhoro.so" classes.dex assets)
"$tools/zipalign" -f -P 16 4 "$out/unaligned.apk" "$out/aligned.apk"

if [ -n "${HORO_ANDROID_KEYSTORE:-}" ]; then
  keystore="$HORO_ANDROID_KEYSTORE"
  : "${HORO_ANDROID_KEYSTORE_PASSWORD:?}" "${HORO_ANDROID_KEY_ALIAS:?}"
  export HORO_ANDROID_KEY_PASSWORD="${HORO_ANDROID_KEY_PASSWORD:-$HORO_ANDROID_KEYSTORE_PASSWORD}"
else
  keystore="$HOME/.android/debug.keystore"
  if [ ! -f "$keystore" ]; then
    mkdir -p "$(dirname "$keystore")"
    keytool -genkeypair -keystore "$keystore" -storepass android -keypass android \
      -alias androiddebugkey -dname "CN=Android Debug,O=Android,C=US" \
      -keyalg RSA -keysize 2048 -validity 10000 >/dev/null
  fi
  export HORO_ANDROID_KEYSTORE_PASSWORD=android HORO_ANDROID_KEY_ALIAS=androiddebugkey HORO_ANDROID_KEY_PASSWORD=android
fi
apk="$crate/target/horo-$version-arm64.apk"
"$tools/apksigner" sign --ks "$keystore" --ks-key-alias "$HORO_ANDROID_KEY_ALIAS" \
  --ks-pass env:HORO_ANDROID_KEYSTORE_PASSWORD --key-pass env:HORO_ANDROID_KEY_PASSWORD \
  --out "$apk" "$out/aligned.apk"
echo "$apk"
