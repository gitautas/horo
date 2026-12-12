#!/usr/bin/env bash
# Put a patched gpui-pre-mobile where apps/android/Cargo.toml's
# [patch.crates-io] looks for it (apps/android/target/vendor/gpui-pre-mobile).
#
# The .crate comes straight from crates.io and is checked against the
# registry's checksum: cargo can't fetch it for us, since the unpatched
# crate doesn't resolve against horo's gpui. patches/gpui-pre-mobile.patch
# moves it from gpui-pre 0.3.5 to 0.3.12.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
crate=gpui-pre-mobile
version=0.1.0
sha256=edbbaa43d24f63e75b1134a2ddcf3d7b47d9d8f132f1a4fa269153dd48a88789
patch="$here/patches/$crate.patch"
dest="$here/../target/vendor/$crate"
stamp="$crate-$version $(shasum -a 256 "$patch" | cut -d' ' -f1)"

if [ "$(cat "$dest/.patched" 2>/dev/null)" = "$stamp" ]; then
  exit 0
fi
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
curl -fsSL -o "$tmp/$crate.crate" "https://static.crates.io/crates/$crate/$crate-$version.crate"
echo "$sha256  $tmp/$crate.crate" | shasum -a 256 -c - >/dev/null
tar -xzf "$tmp/$crate.crate" -C "$tmp"
rm -rf "$dest"
mkdir -p "$(dirname "$dest")"
mv "$tmp/$crate-$version" "$dest"
patch -s -d "$dest" -p1 < "$patch"
echo "$stamp" > "$dest/.patched"
