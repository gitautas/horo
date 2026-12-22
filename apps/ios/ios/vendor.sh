#!/usr/bin/env bash
# Patch the gpui crates an iOS build needs fixed, and print the cargo flags
# that build against the patched copies:
#
#   cargo build --target aarch64-apple-ios $(apps/ios/ios/vendor.sh aarch64-apple-ios)
#
# Each patches/<crate>.patch applies to a copy of that crate's registry
# source under target/ios-vendor/<crate>. They're for this build only; the
# desktop builds against the registry as it is.
#   gpui-base     gpui-component's inputs get the iOS keyboard; its Return
#                 submits; a masked input is a secure text field.
#   gpui-pre      a text input can ask for secure entry; what a finger rests on
#                 draws its active style; a long press is a right click.
#   gpui-pre-ios  UIKit hears about it (no dictation or suggestions on a
#                 password, kept out of screen captures); choosing files opens
#                 the camera, the photo library or Files; two fingers are a
#                 pinch where an element takes one.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
target="$1"
registry="${CARGO_HOME:-$HOME/.cargo}/registry/src"

version_of() {
  cargo metadata --format-version 1 --manifest-path "$root/Cargo.toml" --filter-platform "$target" 2>/dev/null \
    | python3 -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"]==sys.argv[1]))' "$1"
}

for patch in "$here"/patches/*.patch; do
  crate="$(basename "$patch" .patch)"
  version="$(version_of "$crate")"
  src="$(ls -d "$registry"/*/"$crate-$version" 2>/dev/null | head -1)"
  if [ -z "$src" ]; then
    cargo fetch --manifest-path "$root/Cargo.toml" --target "$target" >/dev/null 2>&1
    src="$(ls -d "$registry"/*/"$crate-$version" | head -1)"
  fi
  dest="$root/target/ios-vendor/$crate"
  stamp="$crate-$version $(shasum "$patch" | cut -d' ' -f1)"
  if [ "$(cat "$dest/.patched" 2>/dev/null)" != "$stamp" ]; then
    rm -rf "$dest"
    mkdir -p "$(dirname "$dest")"
    cp -R "$src" "$dest"
    patch -s -d "$dest" -p1 < "$patch" >&2
    echo "$stamp" > "$dest/.patched"
  fi
  printf -- '--config patch.crates-io.%s.path="%s" ' "$crate" "$dest"
done
