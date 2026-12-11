# FFmpeg H.264 spike: findings (phase 0 of `ffmpeg-video-plan.md`)

Date: 2026-12-11. FFmpeg `n9.1` (`74e4393`). Probe and build script:
`scripts/ffmpeg-spike/` (`h264probe.c`, `build.sh`).

## Recommendation: go with FFmpeg

Every hardware encoder that could be reached on the test machines met the
call's needs once configured: one packet per frame, no lag, IDR with SPS and
PPS in-band on every requested keyframe, the bitrate within a few percent of
target, and 1–6 ms a frame at call sizes. Builds are fast and small. The
problems found are configuration and pinning, not reasons to drop FFmpeg,
and two of them argue *for* it: on Linux no single native API covers every
machine (Fedora's Mesa has no VA-API H.264; NVIDIA's Vulkan encode refused
NV12), so horo needs NVENC, Vulkan and VA-API behind one interface, which is
what FFmpeg is.

Native APIs remain the better choice on exactly one platform, and only
weakly: macOS, where VideoToolbox is the only backend anyway and
`objc2-video-toolbox` covers it. But FFmpeg's VideoToolbox wrapper passed
every check with no work, and keeping one code path is worth more than the
1.8 MB. Revisit only if phase 1's macOS/Windows CI builds turn out painful.

Still untested: Windows (NVENC, AMF, MF, the MSVC build) and NVENC itself
(see below). Neither blocks phase 1, but phase 3's encoder order on Windows
rests on them.

## Build

| | Linux x86_64 (cloud, 4 cores) | macOS arm64 (M2, Xcode 27.2) |
|---|---|---|
| configure | 7 s | 30 s |
| make | 25 s | 10 s |
| `libavcodec.a` | 22.9 MB | 9.1 MB |
| `libavutil.a` | 7.4 MB | 2.9 MB |
| probe binary, stripped | 2.75 MB | 1.8 MB |
| links | libva, libva-drm, libdrm, libm | system frameworks only |

Of Linux's 2.75 MB, about 2.3 MB is the software H.264 decoder and
libavutil's core (a decoder-only build gives 2.35 MB); the three hardware
encoders and hwaccels add about 0.4 MB. Vulkan, CUDA/NVENC/NVDEC are
`dlopen`ed: the binary ran on a machine without NVIDIA libraries.

Findings for phase 1's `build.rs`:

- **Pin `n9.1`** (released 2026-11), not `n9.0`.
- **Vendor `Vulkan-Headers`, pinned to `v1.4.369`.** FFmpeg 9.1 needs
  ≥ 1.3.277 (Ubuntu 24.04 ships 1.3.275), and `v1.4.370`+ (2026-12-04)
  dropped `VK_KHR_PORTABILITY_SUBSET_EXTENSION_NAME`, which
  `hwcontext_vulkan.c` uses: the build fails.
- **Pin `nv-codec-headers` to `n12.0.16.1`** (SDK 12.0, driver ≥ 520.56).
  Its master (SDK 13.1) needs driver ≥ 610: on UwU's 580.196 every NVENC
  open failed with "Required: 13.1 Found: 13.0". The newest headers make
  NVENC unusable on most installed drivers; there's nothing in SDK 13 a call
  needs.
- **libva headers** are needed at build time (`libva-dev`); the runtime is
  any libva 2.x (built against 2.20, ran on 2.22).
- **Add `--disable-iconv`**: `--disable-autodetect` still enabled it.
- macOS needs no nasm; Linux x86_64 does (CI images have it).

FFmpeg 9 API change for the bindings: `AVCodec.pix_fmts` is gone; use
`avcodec_get_supported_config(…, AV_CODEC_CONFIG_PIX_FORMAT, …)`.

## Encoders

Probe: 150 frames of a moving test card at 30 fps, keyframes requested on
frames 0, 37, 74, 111, 148, CBR-ish settings from the plan (§5), decoded
back with FFmpeg's software decoder and the platform's hardware decoder.

### `h264_videotoolbox` (Apple M2, macOS 27.2.1): passes

Options `realtime=1,allow_sw=0`.

| size | enc p50 / p95 | target → got | PSNR-Y avg |
|---|---|---|---|
| 160×90 | 0.87 / 1.00 ms | 200 → 149 kbps | 52.7 |
| 320×180 | 1.02 / 1.16 ms | 200 → 195 kbps | 49.0 |
| 640×360 | 1.53 / 1.68 ms | 600 → 578 kbps | 49.2 |
| 642×362 | 1.44 / 1.68 ms | 600 → 580 kbps | 48.6 |
| 1280×720 | 3.21 / 5.93 ms | 1700 → 1701 kbps | 48.0 |
| 1920×1080 | 5.59 / 5.77 ms | 3000 → 2962 kbps | 44.7 |

Every size: one packet per frame, none late, 5 IDRs exactly where asked,
each with SPS+PPS, no filler, AUD or SEI. VideoToolbox decode: 0.6–2.1 ms,
all frames on hardware, no lag.

- `constant_bit_rate=1` makes the open fail on M2 ("not supported by the
  encoder"). Leave it out; average bitrate held within 4% above 320×180.
- `prio_speed=1` is ignored on M2 (logged, not an error). Harmless; drop it
  from the table.
- **The first encoder open in a process takes 230–590 ms**; every later
  one, any size, ~2 ms. Open one at app start or on a background thread
  before the first call, not on the capture thread when a call starts.

### `h264_vulkan` on RADV (RX 7600, Mesa 25.3.6): passes with `async_depth=1`

Options `tune=ull,rc_mode=cbr,usage=conference,async_depth=1`.

| size | enc p50 / p95 (incl. upload) | target → got |
|---|---|---|
| 320×180 | 0.90 / 1.15 ms | 200 → 206 kbps |
| 640×360 | 0.98 / 1.43 ms | 600 → 619 kbps |
| 642×362 | 0.99 / 1.45 ms | 600 → 629 kbps |
| 1280×720 | 1.50 / 1.58 ms | 1700 → 1744 kbps |
| 1920×1080 | 2.34 / 2.51 ms | 3000 → 3143 kbps |

- **`async_depth=1` is required.** The default (2) holds every packet back
  one frame (149 of 150 late). Same option exists on `h264_vaapi` (shared
  `hw_base_encode`): set it there too.
- 160×90 fails to open: RADV's minimum is 128×128 (as the prototype found).
- Filler NALs (~240 bytes) and an SEI on **every** frame: strip filler as
  planned; the SEI can go too (`units` option, or strip type 6).
- Constrained baseline accepted. Decode back on Vulkan (RADV) and on NVDEC:
  all frames on hardware, no lag.

### `h264_vulkan` on NVIDIA (GTX 1660 SUPER, 580.196): fails to open

"format (nv12) not supported". Not investigated: NVENC is the path on
NVIDIA. Keep `h264_vulkan` after NVENC in the order.

### `h264_vaapi` on AMD under Fedora 43: unavailable

"No usable encoding profile found": Fedora's stock Mesa VA-API driver is
built without H.264 (encode **and decode**; the system `ffmpeg` fails the
same way and falls back to software). The same is true on openSUSE and
anyone without `mesa-va-drivers-freeworld`. RADV's Vulkan Video on the same
machine and Mesa version encodes and decodes H.264 fine.

### `h264_nvenc`: not yet run

The first binary was built with SDK 13.1 headers and couldn't open on
driver 580 (above). A rebuild against `n12.0.16.1` is ready
(`/mnt/project-files/ffmpeg-spike/h264probe-linux-x86_64-sdk12`, sha256
`e1b3c660…53158`) and needs copying to UwU to finish this row.

### Software, for reference (cloud x86_64)

- FFmpeg's H.264 software decoder: 0.3 ms at 640×360, 1.0 ms at 720p,
  2.0 ms at 1080p a frame (M2: 0.7 / 1.2 ms at 720p / 1080p).
- OpenH264 (`libopenh264`, via FFmpeg, not in the planned build): 1.0 ms at
  640×360, 4.2 ms at 720p, 8.3 ms at 1080p, also one packet per frame with
  in-band SPS/PPS on every requested IDR. Cheaper than expected: §8's
  software H.264 sender is more realistic than the plan assumes.

## Changes to the plan

1. §4: `n9.1`; vendored `Vulkan-Headers` `v1.4.369`; `nv-codec-headers`
   `n12.0.16.1`; `--disable-iconv`.
2. §5 encoder order, Linux: `h264_nvenc` → `h264_vulkan` → `h264_vaapi`
   (Vulkan works on AMD where VA-API is stripped; VA-API stays for Intel).
3. §5 decoder order, Linux: NVDEC → Vulkan → VA-API, and treat a hwaccel
   that fails to initialise as "try the next", since FFmpeg silently drops to
   software otherwise.
4. §5 options table: VideoToolbox `realtime=1,allow_sw=0` (no
   `prio_speed`, no `constant_bit_rate`); Vulkan and VA-API add
   `async_depth=1`; Vulkan adds `usage=conference`; AMF adds
   `forced_idr=1` (it has the same I-vs-IDR switch as NVENC).
5. §5 selection: the macOS first-open cost (~250 ms) means probing ahead of
   the call.
6. §11: Linux distro Mesa builds without H.264 are common, so "hardware
   available" can't be assumed on AMD under VA-API.

## Left for later phases

- NVENC on UwU with the SDK 12 build (minutes, once the binary is there).
- Windows: all of it, including whether `--toolchain=msvc` builds cleanly.
- GitHub's macOS runners: whether they expose VideoToolbox's hardware
  encoder (phase 1, §9).
- Concurrency (four encoders at once) and NVENC session limits.
