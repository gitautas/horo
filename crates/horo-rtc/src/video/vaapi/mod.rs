//! H.264 on the GPU on Linux, through VA-API: [`VaapiH264Encoder`] and
//! [`VaapiH264Decoder`].
//!
//! libva is loaded at runtime (`libva.so.2`, `libva-drm.so.2`), so the
//! `.deb` and AppImage builds don't depend on it: without it, or without a
//! driver that does H.264, or with one that fails the self-test below,
//! calls use software VP8 as before.
//!
//! `HORO_VAAPI_DEVICE=/dev/dri/renderD129` picks a render node; by default
//! the first that can do the job is used.

mod bits;
mod decoder;
mod encoder;
mod ffi;
mod syntax;

pub use decoder::VaapiH264Decoder;
pub use encoder::VaapiH264Encoder;

use super::{Frame, VideoDecoder, VideoEncoder};


pub(crate) const CODEC: &str = "H.264 (VA-API)";

/// What a render node's driver does with H.264.
fn describe(device: &ffi::Device) -> String {
    use ffi::*;
    let has = |entrypoint| [VA_PROFILE_H264_CONSTRAINED_BASELINE, VA_PROFILE_H264_MAIN, VA_PROFILE_H264_HIGH].iter().any(|&p| device.supports(p, entrypoint));
    format!(
        "{} (VA-API {}.{}, {}): H.264 encode={}, low-power encode={}, decode={}",
        device.path,
        device.version.0,
        device.version.1,
        device.vendor,
        has(VA_ENTRYPOINT_ENC_SLICE),
        has(VA_ENTRYPOINT_ENC_SLICE_LP),
        has(VA_ENTRYPOINT_VLD)
    )
}

/// Whether H.264 can be encoded and decoded on this machine's GPU: a
/// driver that offers both, and a picture that makes it through the
/// encoder and back out of the decoder.
pub fn is_available() -> bool {
    if let Err(e) = ffi::Va::get() {
        tracing::info!("VA-API: libva not loaded ({e}); video stays software VP8");
        return false;
    }
    for device in ffi::Device::all() {
        tracing::info!("VA-API {}", describe(&device));
    }
    match self_test() {
        Ok(summary) => {
            tracing::info!("VA-API H.264 ready: {summary}");
            true
        }
        Err(e) => {
            tracing::warn!("VA-API H.264 unavailable, video stays software VP8: {e}");
            false
        }
    }
}

/// Encode a few small pictures and decode them again.
fn self_test() -> Result<String, String> {
    let (w, h) = (176, 144);
    let mut encoder = VaapiH264Encoder::new(w, h, 300).map_err(|e| e.to_string())?;
    let mut decoder = VaapiH264Decoder::new().map_err(|e| e.to_string())?;
    let mut decoded = 0;
    for i in 0..3u32 {
        let mut frame = Frame::black(w, h);
        for (n, y) in frame.data[..(w * h) as usize].iter_mut().enumerate() {
            *y = ((n as u32 % w + i * 8) * 255 / w) as u8;
        }
        for packet in encoder.encode(&frame, i64::from(i) * 33, i == 0).map_err(|e| e.to_string())? {
            if let Some(out) = decoder.decode(&packet.data).map_err(|e| e.to_string())? {
                if (out.width, out.height) != (w, h) {
                    return Err(format!("decoded {}x{} from {w}x{h}", out.width, out.height));
                }
                decoded += 1;
            }
        }
    }
    if decoded != 3 {
        return Err(format!("only {decoded} of 3 pictures came back"));
    }
    Ok(format!("encoding on {} ({} entrypoint), decoding on {}", encoder.device_path(), encoder.entrypoint_name(), decoder.device_path()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::h264;
    use md5::{Digest, Md5};

    /// Split an Annex-B stream into access units: a slice that starts at
    /// macroblock 0 (`first_mb_in_slice` = ue 0, a leading 1 bit) after
    /// another slice starts the next picture.
    fn access_units(stream: &[u8]) -> Vec<Vec<u8>> {
        let mut units = Vec::new();
        let mut current = Vec::new();
        let mut has_slice = false;
        for nal in h264::split_annex_b(stream) {
            let kind = h264::nal_type(nal);
            let is_slice = matches!(kind, Some(h264::NAL_SLICE | h264::NAL_IDR));
            let starts_picture = is_slice && nal.get(1).is_some_and(|b| b & 0x80 != 0);
            if has_slice && (starts_picture || matches!(kind, Some(h264::NAL_SPS | h264::NAL_PPS | h264::NAL_SEI | h264::NAL_AUD))) {
                units.push(std::mem::take(&mut current));
                has_slice = false;
            }
            h264::push_annex_b_nal(&mut current, nal);
            has_slice |= is_slice;
        }
        if !current.is_empty() {
            units.push(current);
        }
        units
    }

    /// H.264 decoding is exact: the GPU must give the very pictures
    /// FFmpeg's software decoder does (its `framemd5` in `testdata`).
    /// x264 streams at 200x120 (cropped from 208x128 macroblocks), 12
    /// pictures each with an IDR every 6: Baseline; Main with CABAC, three
    /// references and weighted prediction; High with 8x8 transforms and four
    /// references.
    #[test]
    fn decodes_reference_streams_exactly() {
        if VaapiH264Decoder::new().is_err() {
            eprintln!("no VA-API H.264 decoder here; skipped");
            return;
        }
        let streams: [(&str, &[u8], &str); 3] = [
            ("baseline", include_bytes!("testdata/baseline.h264"), include_str!("testdata/baseline.md5")),
            ("main", include_bytes!("testdata/main.h264"), include_str!("testdata/main.md5")),
            ("high", include_bytes!("testdata/high.h264"), include_str!("testdata/high.md5")),
        ];
        for (name, stream, expected) in streams {
            let mut decoder = VaapiH264Decoder::new().unwrap();
            let mut hashes = Vec::new();
            for unit in access_units(stream) {
                if let Some(frame) = decoder.decode(&unit).unwrap_or_else(|e| panic!("{name}: {e}")) {
                    assert_eq!((frame.width, frame.height), (200, 120), "{name}");
                    hashes.push(format!("{:x}", Md5::digest(&frame.data)));
                }
            }
            let expected: Vec<&str> = expected.lines().collect();
            assert_eq!(hashes, expected, "{name}: decoded pictures differ from FFmpeg's");
        }
    }

    #[test]
    fn encoder_output_decodes_and_keys_on_request() {
        let Ok(mut encoder) = VaapiH264Encoder::new(200, 120, 400) else {
            eprintln!("no VA-API H.264 encoder here; skipped");
            return;
        };
        let mut decoder = VaapiH264Decoder::new().unwrap();
        for i in 0..8u32 {
            let keyframe = i == 0 || i == 5;
            let packets = encoder.encode(&Frame::black(200, 120), i64::from(i) * 33, keyframe).unwrap();
            assert_eq!(packets.len(), 1);
            assert_eq!(packets[0].keyframe, keyframe, "picture {i}");
            assert_eq!(h264::is_annex_b_keyframe(&packets[0].data), keyframe, "picture {i}");
            if keyframe {
                let nals = h264::split_annex_b(&packets[0].data);
                assert!(nals.iter().any(|n| h264::nal_type(n) == Some(h264::NAL_SPS)), "keyframe {i} without SPS");
                assert!(nals.iter().any(|n| h264::nal_type(n) == Some(h264::NAL_PPS)), "keyframe {i} without PPS");
            }
            let frame = decoder.decode(&packets[0].data).unwrap().expect("a picture");
            assert_eq!((frame.width, frame.height), (200, 120));
        }
    }
}
