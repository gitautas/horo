//! Video codecs: hardware-accelerated H.264 where the OS provides it
//! (VideoToolbox on macOS/iOS, Media Foundation on Windows, VA-API on Linux),
//! with software VP8 (libvpx) as universal fallback. On Linux incoming VP8
//! is decoded on the GPU too where VA-API can.
//!
//! - [`Frame`]: a picture as 8-bit I420 (a full-size Y plane, then U and V
//!   at half size), the common interchange format across capture, codecs,
//!   and UI rendering.
//! - [`VideoEncoder`] / [`VideoDecoder`]: codec-agnostic traits implemented
//!   by every backend.
//! - [`create_encoder`] / [`create_decoder`]: select the best available
//!   implementation for a negotiated [`VideoCodec`].

pub mod h264;
mod vp8;

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod videotoolbox;

#[cfg(target_os = "windows")]
mod media_foundation;

#[cfg(target_os = "linux")]
mod vaapi;

use std::sync::OnceLock;

pub use vp8::{Vp8Decoder, Vp8Encoder};

/// Wire video codec negotiated over WebRTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264,
    Vp8,
}

impl VideoCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264",
            VideoCodec::Vp8 => "VP8",
        }
    }
}

impl std::fmt::Display for VideoCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{codec} {action}: {message}")]
pub struct VideoError {
    codec: &'static str,
    action: &'static str,
    message: String,
}

impl VideoError {
    pub(crate) fn new(codec: &'static str, action: &'static str, message: impl Into<String>) -> Self {
        Self { codec, action, message: message.into() }
    }
}

pub type Result<T, E = VideoError> = std::result::Result<T, E>;

/// A picture in 8-bit I420, planes packed tight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// Y (`width × height`), then U and V (each `⌈w/2⌉ × ⌈h/2⌉`).
    pub data: Vec<u8>,
}

impl Frame {
    pub fn chroma_size(width: u32, height: u32) -> (u32, u32) {
        (width.div_ceil(2), height.div_ceil(2))
    }

    /// A black picture of this size.
    pub fn black(width: u32, height: u32) -> Frame {
        let (cw, ch) = Frame::chroma_size(width, height);
        let luma = (width * height) as usize;
        let chroma = (cw * ch) as usize;
        let mut data = vec![16u8; luma + 2 * chroma];
        data[luma..].fill(128);
        Frame { width, height, data }
    }

    /// Half the size each way, each pixel the average of four (an odd
    /// edge keeps its last row or column).
    pub fn half(&self) -> Frame {
        let (w, h) = (self.width.div_ceil(2).max(1), self.height.div_ceil(2).max(1));
        let mut out = Frame::black(w, h);
        // Whole pairs of columns straight through (which vectorizes), then
        // an odd last column on its own; an odd last row pairs with itself.
        let shrink = |src: &[u8], sw: u32, sh: u32, dst: &mut [u8], dw: u32, dh: u32| {
            let (sw, sh, dw) = (sw as usize, sh as usize, dw as usize);
            let pairs = sw / 2;
            for (y, out) in dst.chunks_exact_mut(dw).take(dh as usize).enumerate() {
                let (y0, y1) = ((2 * y).min(sh - 1), (2 * y + 1).min(sh - 1));
                let (a, b) = (&src[y0 * sw..(y0 + 1) * sw], &src[y1 * sw..(y1 + 1) * sw]);
                for ((out, a), b) in out[..pairs].iter_mut().zip(a.as_chunks::<2>().0).zip(b.as_chunks::<2>().0) {
                    *out = ((u16::from(a[0]) + u16::from(a[1]) + u16::from(b[0]) + u16::from(b[1]) + 2) / 4) as u8;
                }
                if dw > pairs {
                    let x = sw - 1;
                    out[pairs] = ((2 * u16::from(a[x]) + 2 * u16::from(b[x]) + 2) / 4) as u8;
                }
            }
        };
        let (scw, sch) = Frame::chroma_size(self.width, self.height);
        let (dcw, dch) = Frame::chroma_size(w, h);
        let luma = (w * h) as usize;
        let chroma = (dcw * dch) as usize;
        let (y, rest) = out.data.split_at_mut(luma);
        let (u, v) = rest.split_at_mut(chroma);
        shrink(self.y(), self.width, self.height, y, w, h);
        shrink(self.u(), scw, sch, u, dcw, dch);
        shrink(self.v(), scw, sch, v, dcw, dch);
        out
    }

    pub fn y(&self) -> &[u8] {
        &self.data[..(self.width * self.height) as usize]
    }

    pub fn u(&self) -> &[u8] {
        let luma = (self.width * self.height) as usize;
        let (cw, ch) = Frame::chroma_size(self.width, self.height);
        &self.data[luma..luma + (cw * ch) as usize]
    }

    pub fn v(&self) -> &[u8] {
        let luma = (self.width * self.height) as usize;
        let (cw, ch) = Frame::chroma_size(self.width, self.height);
        &self.data[luma + (cw * ch) as usize..]
    }

    /// Copy this I420 frame into strided NV12 planes (`dst_y` with row stride
    /// `y_stride`, `dst_uv` with interleaved U/V bytes and row stride `uv_stride`).
    pub fn copy_to_nv12(&self, dst_y: &mut [u8], y_stride: usize, dst_uv: &mut [u8], uv_stride: usize) {
        let w = self.width as usize;
        let h = self.height as usize;
        let (cw, ch) = Frame::chroma_size(self.width, self.height);
        let (cw, ch) = (cw as usize, ch as usize);
        let y_plane = self.y();
        for row in 0..h {
            let src = &y_plane[row * w..(row + 1) * w];
            let dst = &mut dst_y[row * y_stride..row * y_stride + w];
            dst.copy_from_slice(src);
        }
        let u_plane = self.u();
        let v_plane = self.v();
        for row in 0..ch {
            let u_row = &u_plane[row * cw..(row + 1) * cw];
            let v_row = &v_plane[row * cw..(row + 1) * cw];
            let dst = &mut dst_uv[row * uv_stride..row * uv_stride + cw * 2];
            for col in 0..cw {
                dst[col * 2] = u_row[col];
                dst[col * 2 + 1] = v_row[col];
            }
        }
    }

    /// Build a tightly packed I420 [`Frame`] from strided NV12 planes.
    pub fn from_nv12(width: u32, height: u32, src_y: &[u8], y_stride: usize, src_uv: &[u8], uv_stride: usize) -> Frame {
        let w = width as usize;
        let h = height as usize;
        let (cw, ch) = Frame::chroma_size(width, height);
        let (cw, ch) = (cw as usize, ch as usize);
        let luma = w * h;
        let chroma = cw * ch;
        let mut data = vec![0u8; luma + 2 * chroma];
        let (y_dst, rest) = data.split_at_mut(luma);
        let (u_dst, v_dst) = rest.split_at_mut(chroma);
        for row in 0..h {
            y_dst[row * w..(row + 1) * w].copy_from_slice(&src_y[row * y_stride..row * y_stride + w]);
        }
        for row in 0..ch {
            let uv_row = &src_uv[row * uv_stride..row * uv_stride + cw * 2];
            let u_row = &mut u_dst[row * cw..(row + 1) * cw];
            let v_row = &mut v_dst[row * cw..(row + 1) * cw];
            for col in 0..cw {
                u_row[col] = uv_row[col * 2];
                v_row[col] = uv_row[col * 2 + 1];
            }
        }
        Frame { width, height, data }
    }
}

/// An encoded frame, ready for the packetizer.
#[derive(Debug, Clone)]
pub struct Encoded {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

/// Codec-agnostic outgoing video encoder.
pub trait VideoEncoder: Send {
    fn codec(&self) -> VideoCodec;
    fn backend_name(&self) -> &'static str;
    fn size(&self) -> (u32, u32);
    fn encode(&mut self, frame: &Frame, at_ms: i64, keyframe: bool) -> Result<Vec<Encoded>>;
    /// Aim for `kbps` from the next picture on, without a keyframe.
    fn set_bitrate(&mut self, kbps: u32) -> Result<()>;
    fn is_hardware(&self) -> bool;
}

/// Codec-agnostic incoming video decoder.
pub trait VideoDecoder: Send {
    fn codec(&self) -> VideoCodec;
    fn backend_name(&self) -> &'static str;
    fn decode(&mut self, frame: &[u8]) -> Result<Option<Frame>>;
    fn is_hardware(&self) -> bool;
}

/// Name of the native hardware video backend for this OS.
pub fn platform_hardware_backend() -> &'static str {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        "VideoToolbox"
    }
    #[cfg(target_os = "windows")]
    {
        "Media Foundation"
    }
    #[cfg(target_os = "linux")]
    {
        "VA-API"
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "windows", target_os = "linux")))]
    {
        "None"
    }
}

/// Whether `HORO_FORCE_VP8` is forcing software VP8.
pub fn vp8_forced_by_env() -> bool {
    std::env::var_os("HORO_FORCE_VP8").is_some_and(|v| v != "0")
}

/// Whether hardware H.264 encoding & decoding is available on this machine.
///
/// Respects `HORO_FORCE_VP8=1` (disables H.264 so VP8 software path can be
/// tested or forced on problematic drivers).
pub fn hardware_h264_available() -> bool {
    if vp8_forced_by_env() {
        return false;
    }
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(probe_hardware_h264)
}

fn probe_hardware_h264() -> bool {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        videotoolbox::is_available()
    }
    #[cfg(target_os = "windows")]
    {
        media_foundation::is_available()
    }
    #[cfg(target_os = "linux")]
    {
        vaapi::is_available()
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "windows", target_os = "linux")))]
    {
        false
    }
}

/// Whether `HORO_VIDEO_ENCODER=h264` asks for H.264 on our outgoing tracks.
pub fn h264_sending_requested() -> bool {
    H264_SENDING_PREFERRED.load(std::sync::atomic::Ordering::Relaxed) || std::env::var("HORO_VIDEO_ENCODER").is_ok_and(|v| v.eq_ignore_ascii_case("h264"))
}

static H264_SENDING_PREFERRED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The app's "hardware video encoding" setting. Read when a call connects,
/// so a change applies from the next call.
pub fn set_h264_sending_preferred(on: bool) {
    H264_SENDING_PREFERRED.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether we send H.264 (where the SFU takes it) rather than VP8.
///
/// Set by the app's hardware video encoding setting (on by default), or
/// `HORO_VIDEO_ENCODER=h264`. An H.264 track is published with a VP8 backup
/// that the server asks for (and we encode) only while someone watching
/// can't decode H.264, so nobody gets a black tile. Receiving H.264 is
/// always on where the hardware decodes it.
pub fn h264_sending_enabled() -> bool {
    h264_sending_requested() && hardware_h264_available()
}

/// Which codec to prefer when advertising outgoing video tracks.
pub fn preferred_outgoing_codec() -> VideoCodec {
    if h264_sending_enabled() { VideoCodec::H264 } else { VideoCodec::Vp8 }
}

/// Create an encoder for `codec` (hardware-accelerated for H.264, software
/// libvpx for VP8).
pub fn create_encoder(codec: VideoCodec, width: u32, height: u32, bitrate_kbps: u32) -> Result<Box<dyn VideoEncoder>> {
    match codec {
        VideoCodec::Vp8 => Ok(Box::new(Vp8Encoder::new(width, height, bitrate_kbps)?)),
        VideoCodec::H264 => create_h264_encoder(width, height, bitrate_kbps),
    }
}

/// Create a decoder for `codec`: hardware for H.264; for VP8 hardware where
/// the GPU decodes it (Linux, VA-API), else libvpx.
pub fn create_decoder(codec: VideoCodec) -> Result<Box<dyn VideoDecoder>> {
    match codec {
        VideoCodec::Vp8 => {
            #[cfg(target_os = "linux")]
            if hardware_vp8_decode_available() {
                match vaapi::VaapiVp8Decoder::new() {
                    Ok(decoder) => return Ok(Box::new(decoder)),
                    Err(e) => tracing::warn!("{e}; decoding VP8 with libvpx"),
                }
            }
            Ok(Box::new(Vp8Decoder::new()?))
        }
        VideoCodec::H264 => create_h264_decoder(),
    }
}

/// A software decoder for `codec`, where there is one: what a track falls
/// back to when its hardware decoder keeps failing.
pub fn create_software_decoder(codec: VideoCodec) -> Option<Box<dyn VideoDecoder>> {
    match codec {
        VideoCodec::Vp8 => Vp8Decoder::new().ok().map(|d| Box::new(d) as Box<dyn VideoDecoder>),
        VideoCodec::H264 => None,
    }
}

/// Whether incoming VP8 is decoded on the GPU (probed once).
pub fn hardware_vp8_decode_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        static AVAILABLE: OnceLock<bool> = OnceLock::new();
        *AVAILABLE.get_or_init(vaapi::vp8_decode_available)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn create_h264_encoder(width: u32, height: u32, bitrate_kbps: u32) -> Result<Box<dyn VideoEncoder>> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        Ok(Box::new(videotoolbox::VtH264Encoder::new(width, height, bitrate_kbps)?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(media_foundation::MfH264Encoder::new(width, height, bitrate_kbps)?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(vaapi::VaapiH264Encoder::new(width, height, bitrate_kbps)?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "windows", target_os = "linux")))]
    {
        let _ = (width, height, bitrate_kbps);
        Err(VideoError::new("H.264", "encoder", "no hardware H.264 encoder on this platform"))
    }
}

fn create_h264_decoder() -> Result<Box<dyn VideoDecoder>> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        Ok(Box::new(videotoolbox::VtH264Decoder::new()?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(media_foundation::MfH264Decoder::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(vaapi::VaapiH264Decoder::new()?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "windows", target_os = "linux")))]
    {
        Err(VideoError::new("H.264", "decoder", "no hardware H.264 decoder on this platform"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test card: horizontal ramps in Y, flat chroma.
    fn card(width: u32, height: u32, shift: u32) -> Frame {
        let mut frame = Frame::black(width, height);
        for row in 0..height {
            for col in 0..width {
                frame.data[(row * width + col) as usize] = ((col + shift) * 255 / width.max(1)) as u8;
            }
        }
        frame
    }

    #[test]
    fn pictures_survive_vp8() {
        let (w, h) = (320, 180);
        let mut encoder = Vp8Encoder::new(w, h, 800).unwrap();
        let mut decoder = Vp8Decoder::new().unwrap();
        let mut decoded = Vec::new();
        for i in 0..10 {
            for packet in encoder.encode(&card(w, h, i * 4), i64::from(i) * 33, i == 0).unwrap() {
                assert_eq!(packet.keyframe, i == 0, "frame {i}");
                decoded.extend(decoder.decode(&packet.data).unwrap());
            }
        }
        assert!(decoded.len() >= 8, "only {} frames came back", decoded.len());
        let last = decoded.last().unwrap();
        assert_eq!((last.width, last.height), (w, h));
        assert_eq!(last.data.len(), (w * h + 2 * 160 * 90) as usize);
        // Close to the card, as lossy coding goes.
        let original = card(w, h, 9 * 4);
        let error: f64 = last.y().iter().zip(original.y()).map(|(a, b)| (f64::from(*a) - f64::from(*b)).abs()).sum::<f64>() / f64::from(w * h);
        assert!(error < 6., "mean luma error {error}");
    }

    /// Busy enough that an encoder spends all it's given.
    fn noise(width: u32, height: u32, seed: u32) -> Frame {
        let mut frame = Frame::black(width, height);
        let mut state = seed.wrapping_mul(2_654_435_761) | 1;
        for (i, y) in frame.data[..(width * height) as usize].iter_mut().enumerate() {
            if i % 8 == 0 {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
            }
            *y = (state >> 24) as u8 / 2 + 64;
        }
        frame
    }

    /// Every encoder here follows a bitrate changed mid-stream, both ways,
    /// without a keyframe of its own accord.
    #[test]
    fn encoders_follow_a_changed_bitrate() {
        let mut codecs = vec![VideoCodec::Vp8];
        if hardware_h264_available() {
            codecs.push(VideoCodec::H264);
        }
        for codec in codecs {
            let mut encoder = create_encoder(codec, 640, 360, 1500).unwrap();
            let mut at = 0;
            let mut rate = |encoder: &mut dyn VideoEncoder, kbps| {
                encoder.set_bitrate(kbps).unwrap();
                let mut bytes = 0;
                for i in 0..90 {
                    let packets = encoder.encode(&noise(640, 360, at / 3), i64::from(at) * 33, at == 0).unwrap();
                    assert!(at == 0 || at % 90 == 0 || packets.iter().all(|p| !p.keyframe), "{codec}: a keyframe at {at}");
                    // The first second is for getting there.
                    if i >= 30 {
                        bytes += packets.iter().map(|p| p.data.len()).sum::<usize>();
                    }
                    at += 1;
                }
                bytes * 8 / 1000 / 2
            };
            let (high, low, again) = (rate(&mut *encoder, 1500), rate(&mut *encoder, 400), rate(&mut *encoder, 1500));
            eprintln!("{codec} via {}: 1500 → {high}, 400 → {low}, 1500 → {again} kbps", encoder.backend_name());
            assert!(low < high / 2 && low < again / 2, "{codec}: {high}, {low}, {again} kbps");
        }
    }

    #[test]
    fn pictures_survive_hardware_h264_if_available() {
        if !hardware_h264_available() {
            return;
        }
        let (w, h) = (320, 180);
        let mut encoder = create_encoder(VideoCodec::H264, w, h, 800).unwrap();
        let mut decoder = create_decoder(VideoCodec::H264).unwrap();
        assert_eq!(encoder.codec(), VideoCodec::H264);
        assert_eq!(decoder.codec(), VideoCodec::H264);

        let mut decoded = Vec::new();
        let mut saw_keyframe = false;
        for i in 0..15 {
            for packet in encoder.encode(&card(w, h, i * 4), i64::from(i) * 33, i == 0).unwrap() {
                if packet.keyframe {
                    saw_keyframe = true;
                }
                assert!(
                    !h264::split_annex_b(&packet.data).is_empty(),
                    "encoded H.264 packet must be Annex-B framed"
                );
                decoded.extend(decoder.decode(&packet.data).unwrap());
            }
        }
        assert!(saw_keyframe, "expected at least one H.264 IDR keyframe");
        assert!(decoded.len() >= 10, "only {} H.264 frames came back", decoded.len());
        let last = decoded.last().unwrap();
        assert_eq!((last.width, last.height), (w, h));
        let original = card(w, h, 14 * 4);
        let error: f64 = last.y().iter().zip(original.y()).map(|(a, b)| (f64::from(*a) - f64::from(*b)).abs()).sum::<f64>() / f64::from(w * h);
        assert!(error < 12., "mean H.264 luma error {error}");
    }

    #[test]
    fn nv12_roundtrip_preserves_i420() {
        let original = card(5, 3, 2);
        let y_stride = 8;
        let uv_stride = 8;
        let mut y_buf = vec![0u8; y_stride * 3];
        let mut uv_buf = vec![0u8; uv_stride * 2];
        original.copy_to_nv12(&mut y_buf, y_stride, &mut uv_buf, uv_stride);
        let restored = Frame::from_nv12(5, 3, &y_buf, y_stride, &uv_buf, uv_stride);
        assert_eq!(restored, original);
    }

    #[test]
    fn halving_averages_and_rounds_sizes_up() {
        let mut frame = Frame::black(4, 2);
        frame.data[..8].copy_from_slice(&[0, 100, 200, 200, 100, 0, 200, 200]);
        let half = frame.half();
        assert_eq!((half.width, half.height), (2, 1));
        assert_eq!(half.y(), &[50, 200]);
        assert_eq!(Frame::black(5, 3).half().width, 3);
        let quarter = Frame::black(1280, 720).half().half();
        assert_eq!((quarter.width, quarter.height), (320, 180));
    }

    #[test]
    fn halving_matches_a_plain_average_at_every_size() {
        // The straightforward version: each output pixel averages its 2×2,
        // edges clamped.
        fn reference(src: &[u8], sw: usize, sh: usize) -> Vec<u8> {
            let (dw, dh) = (sw.div_ceil(2), sh.div_ceil(2));
            let mut out = vec![0; dw * dh];
            for y in 0..dh {
                for x in 0..dw {
                    let (x0, x1, y0, y1) = ((2 * x).min(sw - 1), (2 * x + 1).min(sw - 1), (2 * y).min(sh - 1), (2 * y + 1).min(sh - 1));
                    let sum: u32 = [src[y0 * sw + x0], src[y0 * sw + x1], src[y1 * sw + x0], src[y1 * sw + x1]].iter().map(|&v| u32::from(v)).sum();
                    out[y * dw + x] = ((sum + 2) / 4) as u8;
                }
            }
            out
        }
        for (w, h) in [(1, 1), (2, 2), (3, 3), (5, 4), (7, 9), (64, 36), (33, 17)] {
            let mut frame = Frame::black(w, h);
            let mut seed = w * 31 + h;
            for byte in &mut frame.data {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                *byte = (seed >> 16) as u8;
            }
            let half = frame.half();
            let (cw, ch) = Frame::chroma_size(w, h);
            assert_eq!(half.y(), reference(frame.y(), w as usize, h as usize), "Y at {w}x{h}");
            assert_eq!(half.u(), reference(frame.u(), cw as usize, ch as usize), "U at {w}x{h}");
            assert_eq!(half.v(), reference(frame.v(), cw as usize, ch as usize), "V at {w}x{h}");
        }
    }

    #[test]
    fn odd_sizes_have_rounded_up_chroma() {
        let frame = Frame::black(5, 3);
        assert_eq!((frame.y().len(), frame.u().len(), frame.v().len()), (15, 6, 6));
    }
}
