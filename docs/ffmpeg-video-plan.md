# Hardware video through FFmpeg: encode and decode plan

Status: draft, 2026-11-29. Baseline: v0.12.31 (`9f49d3c`).

## Goal

Calls encode and decode video on the GPU's fixed-function video engine
wherever the machine has one, on all three desktop platforms, through one
library: FFmpeg's libavcodec, built minimal and linked statically like
libvpx is today. Where there's no hardware, calls keep working in
software.

Wins, in the order they matter:

1. **Encoding off the CPU.** Today every outgoing picture is coded by
   libvpx three times (the camera's simulcast layers) plus once more for a
   shared screen. That's the expensive part of a call.
2. **Fewer copies.** On macOS capture and display already use NV12
   `CVPixelBuffer`s; the I420 round trip between them goes away.
3. **Decoding H.264** at all, which horo can't do today. Browsers in a call
   (Element Call) can then be asked for H.264 too.

Not goals here: phones (desktop only, as decided in
`gpui-rewrite-plan.md`), AV1/VP9/HEVC, and GPU-side scaling or colour
conversion beyond what's listed in §6.

## 1. Where things stand

| | Capture | Encode | Decode | Display |
|---|---|---|---|---|
| macOS | AVFoundation / ScreenCaptureKit → NV12 `CVPixelBuffer` → **CPU copy to I420** (`camera.rs::to_i420`) | libvpx VP8 (CPU) | libvpx VP8 (CPU) → I420 | **CPU copy I420 → NV12** `CVPixelBuffer` (`video.rs::pixel_buffer`) → gpui `surface` |
| Linux | PipeWire (NV12/I420/YUY2/BGRA) → CPU convert to I420 (`pw_video.rs::convert`) | libvpx VP8 | libvpx VP8 | CPU I420 → BGRA `RenderImage` (`picture.rs`) |
| Windows | Media Foundation RGB24 / WGC BGRA → CPU convert to I420 | libvpx VP8 | libvpx VP8 | CPU I420 → BGRA `RenderImage` |

Code that this plan touches:

- `crates/horo-rtc/src/video.rs`: `Frame` (I420), `Vp8Encoder`, `Vp8Decoder`.
- `crates/horo-rtc/src/call/video.rs`: `VideoFeed` (per-source layers,
  bitrate per size, keyframe policy, encode on the capture thread) and the
  receive side (`Receiver`, one decode thread per track, `Screens`).
- `crates/horo-rtc/src/peer.rs`: codec config (`Rtc::builder()`), payload
  type on write (`Codec::Vp8` only), `MediaData` → `PeerEvent::Video`
  (VP8 only).
- `crates/horo-rtc/src/livekit.rs`: `AddTrack` → `AddTrackRequest`.
- `crates/horo-rtc/build.rs`: the libvpx build, the model for FFmpeg's.
- `crates/horo-ui`: capture (`camera*.rs`, `screen*.rs`, `pw_video.rs`) and
  display (`video.rs`, `picture.rs`, `views/voice.rs`).

## 2. What the Vulkan Video prototype taught (2026-11-29, discarded)

A Vulkan Video H.264 encoder was built and thrown away in favour of this
plan. What it established still applies:

- **The str0m/LiveKit side works for H.264** (tested against
  `livekit-server` v1.9.1, with and without simulcast): offer H.264 ahead of
  VP8 in the publisher's codec list (`clear_codecs()` then `enable_opus`,
  `enable_h264`, `enable_vp8`), write with the H.264 payload type that has
  `packetization-mode=1` (prefer `profile-level-id` `42e01f`), and name the
  codec in `AddTrackRequest.simulcast_codecs` (`codec: "h264"`, same `cid`,
  same layers). Frames arrive at a subscriber byte for byte, keyframe
  first. str0m's H.264 packetizer takes Annex B.
- **Each IDR must carry SPS and PPS in-band.** A subscriber joins on any
  keyframe.
- **Hardware has minimum sizes.** RADV 128×128, NVIDIA 160×64. The camera's
  quarter layer (320×180 at 720p) fits; a 640×480 camera's (160×120) does
  not on AMD. A layer that can't be encoded is left out, and remembered as
  such, rather than retried every frame (which also forced a keyframe on
  every layer every frame).
- **CBR pads with filler NAL units** (type 12; RADV does it). Strip them
  before sending: over WebRTC they're only wasted bandwidth.
- **Encode cost at call sizes is ~0.3–3 ms a frame** on a 2023 AMD and a
  2019 NVIDIA card, including the CPU upload. Synchronous encode on the
  capture thread, as libvpx does today, is fine.
- **Test box:** `ssh uwu` has an RX 7600 (RADV) and a GTX 1660 SUPER
  (NVIDIA proprietary), the Khronos validation layer and ffmpeg/ffprobe. It
  runs live services: build and test single crates in `/tmp`, never touch
  its containers.

## 3. Shape of the change

```
                         ┌──────────────── horo-ui ────────────────┐
 capture ── VideoSource ─┤ CpuI420 (Linux, Windows)                │
                         │ PixelBuffer (macOS: CVPixelBuffer NV12) │
                         └───────────────────┬─────────────────────┘
                                             ▼
 horo-rtc  VideoFeed ── per layer ── Encoder (trait)
                                      ├─ FfmpegH264 (hardware, by platform)
                                      └─ Vp8 (libvpx, today's; the fallback)
                                             ▼  Annex B / VP8 frames
           peer.rs ── str0m (H.264 PT or VP8 PT) ── LiveKit
                                             ▼
           Receiver ── per track ── Decoder (trait)
                                      ├─ FfmpegH264 (hardware, else FFmpeg software)
                                      └─ Vp8 (libvpx today; FFmpeg's vp8 later, §8)
                                             ▼
           Screens ── Picture { CpuI420 | PixelBuffer } ── horo-ui display
```

Four pieces of work, each landable alone:

- **A. FFmpeg build** (`third_party/ffmpeg`, `build.rs`, checked-in bindings).
- **B. Codec layer** (`horo-rtc::video`): `Encoder`/`Decoder` over FFmpeg, beside libvpx.
- **C. Call wiring**: negotiation, codec choice, receive path.
- **D. Zero-copy picture types**, starting on macOS.

## 4. A. Building FFmpeg

### Source and version

- Submodule `third_party/ffmpeg`, pinned to the latest release tag
  (`n9.0` at the time of writing; FFmpeg 9.0 "Lei", 2026-08). Check
  ffmpeg.org for a 9.1 before pinning.
- Same pattern as libvpx: `build.rs` configures and builds into `OUT_DIR`
  once per target, links static `libavcodec.a` + `libavutil.a` (no
  avformat, avfilter, swresample, swscale, avdevice). An env override
  `HORO_SYSTEM_FFMPEG=1` uses pkg-config for quick local builds, as
  `HORO_SYSTEM_VPX=1` does.
- Extra headers, as submodules or vendored: `nv-codec-headers` (MIT; NVENC
  and NVDEC are `dlopen`ed by FFmpeg at run time, so no NVIDIA library is
  linked) and AMD's `AMF` headers (MIT; also loaded at run time).

### configure

Everything off, then only what calls use. Sketch (the spike settles the
exact list):

```
--disable-everything --disable-autodetect --disable-programs --disable-doc
--disable-network --disable-avformat --disable-avfilter --disable-avdevice
--disable-swresample --disable-swscale
--enable-static --disable-shared --enable-pic
--enable-decoder=h264 --enable-parser=h264 --enable-bsf=h264_metadata
# per platform:
macOS:   --enable-videotoolbox --enable-encoder=h264_videotoolbox
         --enable-hwaccel=h264_videotoolbox
Windows: --toolchain=msvc --enable-d3d11va --enable-d3d12va
         --enable-mediafoundation --enable-encoder=h264_mf
         --enable-ffnvcodec --enable-nvenc --enable-encoder=h264_nvenc
         --enable-nvdec --enable-hwaccel=h264_nvdec
         --enable-amf --enable-encoder=h264_amf
         --enable-hwaccel=h264_d3d11va,h264_d3d12va
Linux:   --enable-vaapi --enable-encoder=h264_vaapi --enable-hwaccel=h264_vaapi
         --enable-vulkan --enable-encoder=h264_vulkan --enable-hwaccel=h264_vulkan
         --enable-ffnvcodec --enable-nvenc --enable-encoder=h264_nvenc
         --enable-nvdec --enable-hwaccel=h264_nvdec
```

Notes on that:

- **No `--enable-gpl`, no `--enable-nonfree`.** The result is LGPL 2.1+,
  which a statically linked AGPL app may carry (the whole is offered as
  source anyway). Keep `--disable-autodetect` so nothing GPL or nonfree
  gets in by being present on the build machine.
- **QSV (Intel) is left out at first.** It needs libvpl linked in; on
  Windows Intel GPUs are reachable through `h264_mf` and D3D11VA, and on
  Linux through VA-API. Revisit if Intel encode quality through MF/VA-API
  is poor.
- **libva on Linux is linked, not loaded.** FFmpeg links `libva` and
  `libva-drm` at build time, so the `.deb` gains `Depends: libva2,
  libva-drm2` (present on every desktop install in practice) and the
  AppImage bundles both. Drivers (`radeonsi`, `iHD`) stay the system's.
  Vulkan, NVENC/NVDEC and AMF are all `dlopen`ed, so a machine without
  them loads fine and just doesn't offer them.
- **Windows** uses the MSYS2 bash + make that libvpx's build already
  installs in CI, with `--toolchain=msvc` so the archives are MSVC COFF
  (and the `/GL` LTCG problem libvpx hit doesn't recur: no
  `WholeProgramOptimization`).
- **aarch64 Linux** cross-builds with `--enable-cross-compile --arch=aarch64
  --cross-prefix=…`, as the release job's Linux arm row needs.

### Bindings

Hand-picked bindgen output checked in as `src/ffmpeg_ffi.rs`, the way
`video_ffi.rs` is for libvpx, instead of `ffmpeg-next`/`ffmpeg-sys-next`:
those link dynamically through pkg-config, and `ffmpeg-next` is in
maintenance mode (it documents FFmpeg up to 8.0). The surface horo needs is
small:

- `avcodec_find_encoder_by_name`, `avcodec_find_decoder`,
  `avcodec_alloc_context3`, `avcodec_open2`, `avcodec_free_context`,
  `avcodec_send_frame` / `avcodec_receive_packet`,
  `avcodec_send_packet` / `avcodec_receive_frame`, `avcodec_flush_buffers`
- `av_hwdevice_ctx_create`, `av_hwframe_ctx_alloc`, `av_hwframe_ctx_init`,
  `av_hwframe_get_buffer`, `av_hwframe_transfer_data`,
  `av_hwdevice_get_hwframe_constraints`
- `av_frame_alloc/free/unref`, `av_frame_get_buffer`, `av_packet_alloc/free/unref`
- `av_opt_set`, `av_opt_set_int`, `av_dict_set`
- `av_log_set_callback` (FFmpeg's log goes to `tracing`, at debug)

A bindgen allowlist on those names keeps the file a few thousand lines.

### Size and time to check in the spike

- Static archives per target (expect low single-digit MB after `lto`).
- Clean build time in CI per row; cache `OUT_DIR` on the submodule commit
  as libvpx's is.

## 5. B. The codec layer

New module `horo-rtc/src/video/` (today's `video.rs` becomes
`video/mod.rs` with `Frame` and the libvpx code in `video/vp8.rs`):

```rust
pub enum Codec { Vp8, H264 }

/// A picture to send or show.
pub enum Picture {
    /// Tightly packed 8-bit I420, as today's `Frame`.
    Cpu(Frame),
    /// macOS: an NV12 (full-range) `CVPixelBuffer`, retained.
    #[cfg(target_os = "macos")]
    PixelBuffer(PixelBuffer),
}

pub trait Encoder: Send {
    fn size(&self) -> (u32, u32);
    /// Frames to send for `picture`: Annex B with SPS/PPS on keyframes
    /// for H.264. Zero or one per call (no B-frames, no lookahead).
    fn encode(&mut self, picture: &Picture, at: Duration, keyframe: bool) -> Result<Vec<Encoded>>;
    fn set_bitrate(&mut self, kbps: u32);
}

pub trait Decoder: Send {
    /// One whole frame from the depacketizer; the picture it shows, if any.
    fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>>;
}

/// The best encoder this machine has for `codec` at this size, or why not.
pub fn encoder(codec: Codec, config: EncoderConfig) -> Result<Box<dyn Encoder>>;
pub fn decoder(codec: Codec) -> Result<Box<dyn Decoder>>;
```

### Encoder selection

`encoder(H264, …)` tries, in order, and returns the first that opens
**and** encodes a probe frame (opening succeeds on machines where the first
real frame then fails; NVENC without a usable GPU, MF with only the
software MFT):

| Platform | Order |
|---|---|
| macOS | `h264_videotoolbox` with `allow_sw=0` |
| Windows | `h264_nvenc` → `h264_amf` → `h264_mf` with `hw_encoding=1` |
| Linux | `h264_nvenc` → `h264_vaapi` → `h264_vulkan` |

The result (which encoder, or none) is cached per process and per size
class, so a call doesn't probe for each layer. An env var
`HORO_VIDEO_ENCODER=h264_vaapi|vp8|…` forces one, for testing on `uwu`.

If none opens, `VideoFeed` uses libvpx VP8, as today (§7).

### Encoder settings

Common, on the `AVCodecContext`:

- `pix_fmt`: `NV12` for CPU input (I420 is converted while copying into the
  frame; it's the copy that's already being made), or the hardware format
  for zero-copy input (`VIDEOTOOLBOX`, `D3D11`, `VAAPI`).
- `time_base` 1/90000 (RTP's clock), `framerate` = `max_fps`.
- `max_b_frames = 0`, `gop_size` = 3 s of frames (horo forces an IDR at
  least that often anyway), `refs = 1`.
- `bit_rate = rc_max_rate` = the layer's target, `rc_buffer_size` ≈ one
  second at that rate: CBR-ish, as libvpx runs now.
- `profile` constrained baseline where the encoder takes it
  (`AV_PROFILE_H264_CONSTRAINED_BASELINE`), else main; no CABAC where
  there's a switch (`coder=cavlc`).
- No `AV_CODEC_FLAG_GLOBAL_HEADER`: SPS/PPS come in-band. Check each
  encoder actually repeats them on every IDR; where one doesn't (some MF
  MFTs), keep the extradata and prepend it to every keyframe ourselves.
- `thread_count = 1` (hardware doesn't benefit; fewer threads in the process).

Per encoder (names from FFmpeg's private options; the spike verifies each):

| Encoder | Low-latency options |
|---|---|
| `h264_videotoolbox` | `realtime=1`, `allow_sw=0`, `prio_speed=1`, `profile=constrained_baseline` |
| `h264_nvenc` | `preset=p2`, `tune=ull`, `zerolatency=1`, `rc=cbr`, `delay=0`, `forced-idr=1`, `profile=baseline` |
| `h264_amf` | `usage=ultralowlatency`, `rc=cbr`, `quality=speed`, `enforce_hrd=1`, `filler_data=0` |
| `h264_mf` | `hw_encoding=1`, `scenario=video_conference`, `rate_control=cbr` |
| `h264_vaapi` | `rc_mode=CBR`, `low_power=1` where the driver has it, `profile=constrained_baseline` |
| `h264_vulkan` | `tune=ull`, `rc_mode=cbr`, `profile=constrained_baseline` |

### Keyframes on request

Set `frame->pict_type = AV_PICTURE_TYPE_I` and the `AV_FRAME_FLAG_KEY`
flag (FFmpeg 6.1+). NVENC needs `forced-idr=1` to make that an IDR
rather than an I-frame; the probe frame test (§9) asserts every requested
keyframe comes out as NAL type 5 with SPS and PPS ahead of it.

### Output

- `avcodec_receive_packet` until `EAGAIN`; with zero delay that's one
  packet per frame. An encoder that buffers (any packet appearing a frame
  late) is a configuration bug: the test catches it.
- Strip filler NALs (type 12) and AUD NALs (type 9; str0m doesn't need
  them).
- `keyframe` from `AV_PKT_FLAG_KEY`, cross-checked against an IDR NAL in
  debug builds.

### Bitrate changes

Not needed today (`VideoFeed` sets a bitrate per layer size and keeps it).
When congestion control arrives: NVENC and AMF apply a changed
`bit_rate` on the next frame; for the rest, re-create the encoder and
force a keyframe. `set_bitrate` hides which.

### Decoder

`decoder(H264)`:

1. Open FFmpeg's `h264` decoder with a hardware device attached
   (`hw_device_ctx`) and a `get_format` callback that picks the hardware
   format when offered: VideoToolbox (macOS), D3D11VA then NVDEC
   (Windows), VA-API then NVDEC then Vulkan (Linux).
2. If no device opens, the same decoder in software (`thread_type =
   FF_THREAD_SLICE`, 2 threads: frame threading adds a frame of delay).
3. `flags |= AV_CODEC_FLAG_LOW_DELAY`, `flags2 |= AV_CODEC_FLAG2_FAST`.

Output:

- macOS: the frame's `CVPixelBuffer` (`frame->data[3]`), retained, as
  `Picture::PixelBuffer`. No copy.
- Elsewhere: `av_hwframe_transfer_data` to NV12 in system memory, then into
  I420 `Frame` for today's display path. One copy, at the decoded size
  (which is the layer the SFU picked, usually not the largest).

Errors: a failed `send_packet` or a frame with `decode_error_flags` set →
`Err`, which `Receiver` already turns into "wait for a keyframe, send a
PLI".

VP8 stays on libvpx's decoder in this plan (§8 for moving it).

## 6. D. Fewer copies

macOS, in this work:

- **Send:** `VideoFeed` takes `Picture::PixelBuffer` from capture. The
  full-size layer goes to VideoToolbox as is (wrapped in an `AVFrame` with
  format `VIDEOTOOLBOX`, no copy). The half and quarter layers are scaled
  with `VTPixelTransferSession` into pooled `CVPixelBuffer`s (GPU, no CPU
  pass). `Frame::half()` stays for the VP8 path.
- **Receive:** the decoder's `CVPixelBuffer` goes into `Screens` and on to
  gpui's `surface`; `video.rs::pixel_buffer` is no longer called for
  H.264.
- If the encoder is VP8 (no H.264 encoder, or VP8 forced), the CPU path
  stays exactly as now.

Linux and Windows, later (not in this plan's phases):

- Capture already lands in system memory, and gpui draws `RenderImage`s
  from system memory, so the H.264 path costs one upload (encoder) and one
  download (decoder) per frame. That's the same number of copies as today,
  minus the CPU encode and decode.
- Real zero-copy needs gpui to draw an imported DMA-BUF (Linux) or shared
  D3D11 texture (Windows). That's a gpui change, out of scope here.

## 7. C. Call wiring

### Which codec to send

Per call, per track, decided when the track is published:

- **H.264** if `encoder(H264)` found a hardware encoder.
- **VP8** otherwise.

Every horo client must decode both before any horo client sends H.264
(see phases). Browsers decode both. A track never switches codec
mid-call: if the hardware encoder fails after publishing (driver reset,
GPU gone), unpublish and republish the track in VP8.

### Negotiation (from the prototype, §2)

- `PeerConfig.send_video: Codec` → the publisher's `Rtc` lists H.264 first
  when sending H.264.
- `peer.rs` writes with the H.264 payload type that has
  `packetization_mode == Some(1)`, `profile_level_id == 0x42e01f` first.
- `AddTrack.codec: Option<String>` → `AddTrackRequest.simulcast_codecs`.
- `PeerEvent::Video` carries the codec; `Receiver` makes a decoder of that
  codec per track, and re-makes it if a track's codec changes (a
  republish).

### Simulcast and sizes

- Three layers as now (¼, ½, full). A layer below the encoder's minimum
  size (§2) is left out of the track; the `AddTrack` layers list says only
  what's actually sent, so the SFU doesn't wait for a layer that never
  comes.
- Bitrate per layer from `VideoFeed::bitrate` as now.

### Settings

A Settings → Calls row, "Hardware video": **Auto** (default once the
phases below are through), **Off** (VP8 only). Stored in prefs; read when a
call starts. Plus `HORO_VIDEO_ENCODER` for testing.

## 8. Later, not in this plan

- **VP8 decode through FFmpeg** (its `vp8` decoder is faster than libvpx's,
  and VA-API can do VP8 on Intel): would drop libvpx's decoder. libvpx
  stays for VP8 encoding unless software H.264 encoding replaces it.
- **Software H.264 encoding** (OpenH264, BSD, through FFmpeg's
  `libopenh264` wrapper) so every horo sender can send H.264. Only worth it
  if H.264-only receivers appear; nothing needs it now.
- **Linux/Windows zero-copy** (§6).
- **AV1** where hardware encodes it (RTX 40+, RDNA3+, Arc, M3+ decode
  only), once browsers in calls take it.

## 9. Testing

- **Unit, everywhere (CI):** NAL helpers (filler/AUD stripping, IDR
  detection), encoder selection logic with a fake list of what opens,
  I420 → NV12 copy.
- **Decode, everywhere (CI):** a checked-in short H.264 clip (a few
  frames, constrained baseline, 320×180, tens of KB) decodes in software to
  the expected size and a stable checksum; the same on hardware where the
  runner has it (check in phase 1 whether GitHub's macOS VMs expose
  VideoToolbox's hardware decoder and encoder).
- **Encode, where there's hardware:** a test (skips without an encoder)
  that encodes a moving test card at 320×180, 640×360, 1280×720,
  1920×1080 and an odd size; decodes it back with FFmpeg's software
  decoder; asserts PSNR above a floor, IDR with SPS/PPS on every requested
  keyframe, one packet per frame, no filler. Runs in CI on macOS if the
  runners have VideoToolbox's encoder (else on a Mac by hand), and by hand on `uwu` for VA-API, NVENC and Vulkan, and
  on a Windows machine for NVENC/AMF/MF.
- **Concurrency:** camera's three layers on one thread and a screen on
  another, at once, as a call does (NVIDIA consumer cards cap concurrent
  NVENC sessions; check the cap isn't hit with two calls' worth).
- **Through the SFU (CI, Docker LiveKit):** `tests/h264.rs` as in the
  prototype: a publisher preferring H.264 sends frames (made up, or from
  the checked-in clip), a subscriber gets them back byte for byte, with and
  without simulcast.
- **By hand, in a real call:** horo ↔ horo (both codecs each way), horo ↔
  Element Call in Chrome, Firefox and Safari. Per
  `uwum-rebuild-drops-calls`, ask before rebuilding while a call is up.

Metrics to compare against libvpx on the same machines (release builds):
CPU % of the horo process during a 720p camera + 1080p screen call, encode
time per frame (p50/p95), glass-to-glass delay (a clock on screen, filmed),
bitrate held vs target.

## 10. Phases

Each phase lands on its own and leaves calls working.

| | Work | Exit |
|---|---|---|
| **0. Spike** (½–1 day) | Static minimal FFmpeg on macOS and on `uwu`; encode the test card with `h264_videotoolbox` and `h264_vaapi`/`h264_nvenc`, decode it back. | Archive sizes, build times, options that hold one-packet-per-frame and IDR-on-request. Go/no-go on FFmpeg versus native APIs. |
| **1. Build** | Submodule, `build.rs` for all five release targets, bindings, `HORO_SYSTEM_FFMPEG`; CI and release jobs build it. | `release.yml` all rows green with FFmpeg linked; nothing calls it yet. |
| **2. Decode** | `Decoder` trait, FFmpeg H.264 (hardware, then software), `PeerEvent::Video` carries the codec, `Receiver` picks the decoder. | Every horo build shows H.264 tracks (from Element Call set to H.264, or the SFU test). **Shipped in a release before phase 4**, so receivers are ready. |
| **3. Encode** | `Encoder` trait, FFmpeg H.264 per platform, selection and probing, negotiation (`send_video`, PT choice, `simulcast_codecs`), off by default (`HORO_VIDEO_ENCODER`). | Encode tests pass on macOS CI, `uwu` (RADV, NVIDIA), one Windows machine; manual call horo ↔ Element Call. |
| **4. On by default** | Settings row, Auto by default; republish in VP8 on encoder failure. | A release where most senders send H.264; CPU numbers in the PR. |
| **5. macOS zero-copy** | `Picture::PixelBuffer`, VideoToolbox in and out, `VTPixelTransferSession` for layers. | No I420 copies on macOS in an H.264 call (check with Instruments). |

## 11. Risks and open questions

- **H.264 patents.** Hardware encoders and the OS frameworks are licensed
  by the vendor; FFmpeg's *software* H.264 decoder in horo's binaries is
  not. Decide whether shipping it is acceptable, or whether the software
  fallback should be OpenH264's decoder via Cisco's binary (which carries
  Cisco's licence), or no fallback (hardware decode only, and a receiver
  without it asks for VP8 — which LiveKit can't do per subscriber without
  a backup codec: see next point).
- **Backup codec.** LiveKit can carry a second codec per track
  (`simulcast_codecs` with two entries) for subscribers that can't decode
  the first. That doubles the sender's encode work; it's the fallback if
  some horo receivers can't decode H.264.
- **Driver quirks.** Expect per-vendor surprises (minimum sizes, IDR
  behaviour, MF MFTs that ignore options). The probe frame and the encode
  test are the guard; keep a per-encoder deny list keyed on driver version
  for anything found in the field.
- **NVENC session limits** on consumer GeForce cards (several concurrent
  sessions, raised over the years): four streams per call fits; other apps
  (OBS, browsers) share the cap. On failure, fall back to the next
  encoder in the list.
- **Build upkeep.** A second large C dependency built from source on five
  targets. If phase 0 or 1 shows it's worse than libvpx's (time, size,
  breakage), the alternative is native APIs per platform: VideoToolbox
  through `objc2-video-toolbox` on macOS, Media Foundation through the
  `windows` crate, and the Vulkan Video encoder from the prototype on
  Linux.
- **Colour.** VP8 frames are taken as BT.601 limited range; set the same
  on the H.264 encoder (`colorspace`, `color_range`, `color_primaries`,
  `color_trc`) and honour what the decoder reports, or pictures shift
  between codecs. macOS capture is full range: convert or label it.
