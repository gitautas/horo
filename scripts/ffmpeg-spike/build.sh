#!/usr/bin/env bash
# Phase 0 spike (docs/ffmpeg-video-spike.md): build a minimal static FFmpeg
# and the h264probe test program against it.
#
#   scripts/ffmpeg-spike/build.sh linux|macos WORKDIR
#
# Needs in WORKDIR: ffmpeg/ (tag n9.1), and on Linux nv-codec-headers/ (tag
# n12.0.16.1: master needs NVIDIA driver 610+) and
# Vulkan-Headers/ (tag v1.4.369: v1.4.370+ dropped
# VK_KHR_PORTABILITY_SUBSET_EXTENSION_NAME, which FFmpeg 9.1 uses) plus libva
# headers on the system.
set -euo pipefail
os=$1; w=$(cd "$2" && pwd); here=$(cd "$(dirname "$0")" && pwd)
common=(--disable-everything --disable-autodetect --disable-programs --disable-doc
  --disable-network --disable-avformat --disable-avfilter --disable-avdevice
  --disable-swresample --disable-swscale --disable-iconv
  --enable-static --disable-shared --enable-pic
  --enable-decoder=h264 --enable-parser=h264 --enable-bsf=h264_metadata)
case $os in
linux)
  make -C "$w/nv-codec-headers" PREFIX="$w/prefix" install >/dev/null
  export PKG_CONFIG_PATH=$w/prefix/lib/pkgconfig
  extra=(--extra-cflags=-I$w/Vulkan-Headers/include
    --enable-vaapi --enable-encoder=h264_vaapi --enable-hwaccel=h264_vaapi
    --enable-vulkan --enable-encoder=h264_vulkan --enable-hwaccel=h264_vulkan
    --enable-ffnvcodec --enable-nvenc --enable-encoder=h264_nvenc
    --enable-nvdec --enable-hwaccel=h264_nvdec)
  ldflags=(-Wl,--gc-sections) ;;
macos)
  extra=(--enable-videotoolbox --enable-encoder=h264_videotoolbox
    --enable-hwaccel=h264_videotoolbox)
  ldflags=(-Wl,-dead_strip) ;;
*) echo "linux or macos" >&2; exit 1 ;;
esac
mkdir -p "$w/build-$os" && cd "$w/build-$os"
s=$(date +%s)
"$w/ffmpeg/configure" --prefix="$w/inst-$os" "${common[@]}" "${extra[@]}" > configure.log
c=$(date +%s)
make -j"$(getconf _NPROCESSORS_ONLN)" > make.log 2>&1
make install > /dev/null
e=$(date +%s)
echo "configure $((c - s))s, make $((e - c))s"
ls -l "$w/inst-$os/lib/"*.a
export PKG_CONFIG_PATH=$w/inst-$os/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}
cc -O2 -ffunction-sections -fdata-sections "$here/h264probe.c" -o "$w/h264probe" \
  $(pkg-config --cflags libavcodec) "${ldflags[@]}" $(pkg-config --static --libs libavcodec)
strip "$w/h264probe" 2>/dev/null || true
ls -l "$w/h264probe"
