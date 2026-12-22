#!/usr/bin/env bash
# Put the patched gpui crates where apps/android/Cargo.toml's
# [patch.crates-io] looks for them (apps/android/target/vendor/<crate>):
#   gpui-pre-mobile  moved from gpui-pre 0.3.5 to horo's 0.3.12, and more
#                    (patches/gpui-pre-mobile.patch says what).
#   gpui-pre, gpui-base
#                    with the iOS app's patches: a long press is a right
#                    click, and what a finger rests on draws its active style.
#                    (The rest of them does nothing here, but gpui-pre's
#                    doesn't build without gpui-base's.)
#
# Each .crate comes straight from crates.io and is checked against the
# registry's checksum: cargo can't fetch them for us, since it won't resolve
# anything before the patched copies are there.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
ios="$root/apps/ios/ios/patches"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# crate, version, checksum, patch
vendor() {
  local crate="$1" version="$2" sha256="$3" patch="$4"
  local dest="$here/../target/vendor/$crate"
  local stamp
  stamp="$crate-$version $(shasum -a 256 "$patch" | cut -d' ' -f1)"
  if [ "$(cat "$dest/.patched" 2>/dev/null)" = "$stamp" ]; then
    return
  fi
  curl -fsSL -o "$tmp/$crate.crate" "https://static.crates.io/crates/$crate/$crate-$version.crate"
  echo "$sha256  $tmp/$crate.crate" | shasum -a 256 -c - >/dev/null
  tar -xzf "$tmp/$crate.crate" -C "$tmp"
  patch -s -d "$tmp/$crate-$version" -p1 < "$patch"
  echo "$stamp" > "$tmp/$crate-$version/.patched"
  rm -rf "$dest"
  mkdir -p "$(dirname "$dest")"
  mv "$tmp/$crate-$version" "$dest"
}

# The version and checksum of a crate the main workspace uses as published.
locked() {
  awk -v name="name = \"$1\"" '
    $0 == name { found = 1 }
    found && /^version = / { version = $3 }
    found && /^checksum = / { gsub(/"/, "", version); gsub(/"/, "", $3); print version, $3; exit }
  ' "$root/Cargo.lock"
}

vendor gpui-pre-mobile 0.1.0 edbbaa43d24f63e75b1134a2ddcf3d7b47d9d8f132f1a4fa269153dd48a88789 "$here/patches/gpui-pre-mobile.patch"
for crate in gpui-pre gpui-base; do
  read -r version sha256 <<< "$(locked "$crate")"
  vendor "$crate" "$version" "$sha256" "$ios/$crate.patch"
done
