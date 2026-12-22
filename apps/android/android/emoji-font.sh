#!/usr/bin/env bash
# Fetch the emoji font build.sh bundles, into apps/android/target/vendor/fonts.
#
# gpui draws bitmap (CBDT) emoji but not COLR v1, and COLR v1 is all Android
# 13 and later ship, so gpui-pre-mobile loads fonts/NotoColorEmoji.ttf from
# the .apk's assets. Without it every emoji there is a missing-glyph mark,
# those of a verification included.
#
# Google's own build of the font, pinned to a commit and checked. It's 10 MB,
# so it's fetched rather than kept in git.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
# v2026-09-24-unicode18_0
base=https://raw.githubusercontent.com/googlefonts/noto-emoji/e20cbc2bbec1926686be9f9bee7d1d2cfa1fea0e/2D/fonts
dest="$here/../target/vendor/fonts"

# fetch <remote name> <local name> <sha256>
fetch() {
  local file="$dest/$2"
  if echo "$3  $file" | shasum -a 256 -c - >/dev/null 2>&1; then
    return
  fi
  curl -fsSL --retry 3 -o "$file.part" "$base/$1"
  echo "$3  $file.part" | shasum -a 256 -c - >/dev/null
  mv "$file.part" "$file"
}

mkdir -p "$dest"
fetch NotoColorEmoji.ttf NotoColorEmoji.ttf 15671215ab769fdc7162a045d56fd7d7e477c51b04e6b3c761d914d8fdd6cc44
fetch LICENSE NotoColorEmoji-OFL.txt 6a73f9541c2de74158c0e7cf6b0a58ef774f5a780bf191f2d7ec9cc53efe2bf2
