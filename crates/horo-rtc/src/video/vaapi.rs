//! Linux VA-API hardware H.264 discovery and backend.
//!
//! Loads `libva.so.2` and `libva-drm.so.2` dynamically at runtime via
//! `libloading` so Linux `.deb` and AppImage builds have zero hard link-time
//! dependency on VA-API and gracefully fall back to software VP8 on headless
//! machines, VMs, or drivers without VA-API H.264 support.

use std::{
    ffi::c_void,
    fs::OpenOptions,
    os::fd::{AsRawFd, OwnedFd},
};

use super::{Encoded, Frame, Result, VideoCodec, VideoDecoder, VideoEncoder, VideoError};

type VADisplay = *mut c_void;
type VAStatus = i32;
type VAProfile = i32;
type VAEntrypoint = i32;

const VA_STATUS_SUCCESS: VAStatus = 0;
const VA_PROFILE_H264_CONSTRAINED_BASELINE: VAProfile = 13;
const VA_PROFILE_H264_MAIN: VAProfile = 6;
const VA_ENTRYPOINT_VLD: VAEntrypoint = 1;
const VA_ENTRYPOINT_ENC_SLICE: VAEntrypoint = 6;
const VA_ENTRYPOINT_ENC_SLICE_LP: VAEntrypoint = 8;

type VaGetDisplayDrmFn = unsafe extern "C" fn(fd: i32) -> VADisplay;
type VaInitializeFn = unsafe extern "C" fn(dpy: VADisplay, major: *mut i32, minor: *mut i32) -> VAStatus;
type VaTerminateFn = unsafe extern "C" fn(dpy: VADisplay) -> VAStatus;
type VaMaxNumEntrypointsFn = unsafe extern "C" fn(dpy: VADisplay) -> i32;
type VaQueryConfigEntrypointsFn = unsafe extern "C" fn(
    dpy: VADisplay,
    profile: VAProfile,
    entrypoint_list: *mut VAEntrypoint,
    num_entrypoints: *mut i32,
) -> VAStatus;

/// Detected VA-API H.264 capabilities on the local DRM render node.
#[derive(Debug, Clone, Copy, Default)]
pub struct VaapiCaps {
    pub h264_decode: bool,
    pub h264_encode: bool,
}

/// Probe `/dev/dri/renderD128..135` via dynamically loaded `libva.so.2` and
/// `libva-drm.so.2` to discover H.264 hardware encode/decode support.
pub fn probe_caps() -> Option<VaapiCaps> {
    let libva = unsafe { libloading::Library::new("libva.so.2") }.ok()?;
    let libva_drm = unsafe { libloading::Library::new("libva-drm.so.2") }.ok()?;

    unsafe {
        let get_display: libloading::Symbol<VaGetDisplayDrmFn> = libva_drm.get(b"vaGetDisplayDRM\0").ok()?;
        let initialize: libloading::Symbol<VaInitializeFn> = libva.get(b"vaInitialize\0").ok()?;
        let terminate: libloading::Symbol<VaTerminateFn> = libva.get(b"vaTerminate\0").ok()?;
        let max_entrypoints: libloading::Symbol<VaMaxNumEntrypointsFn> = libva.get(b"vaMaxNumEntrypoints\0").ok()?;
        let query_entrypoints: libloading::Symbol<VaQueryConfigEntrypointsFn> = libva.get(b"vaQueryConfigEntrypoints\0").ok()?;

        for idx in 128..136 {
            let path = format!("/dev/dri/renderD{idx}");
            let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
                continue;
            };
            let fd: OwnedFd = file.into();
            let dpy = get_display(fd.as_raw_fd());
            if dpy.is_null() {
                continue;
            }
            let (mut major, mut minor) = (0, 0);
            if initialize(dpy, &mut major, &mut minor) != VA_STATUS_SUCCESS {
                let _ = terminate(dpy);
                continue;
            }

            let max_ep = max_entrypoints(dpy).max(0) as usize;
            let mut caps = VaapiCaps::default();
            for profile in [VA_PROFILE_H264_CONSTRAINED_BASELINE, VA_PROFILE_H264_MAIN] {
                let mut eps = vec![0 as VAEntrypoint; max_ep];
                let mut count = 0i32;
                if query_entrypoints(dpy, profile, eps.as_mut_ptr(), &mut count) == VA_STATUS_SUCCESS {
                    for &ep in &eps[..(count.max(0) as usize).min(eps.len())] {
                        if ep == VA_ENTRYPOINT_VLD {
                            caps.h264_decode = true;
                        }
                        if ep == VA_ENTRYPOINT_ENC_SLICE || ep == VA_ENTRYPOINT_ENC_SLICE_LP {
                            caps.h264_encode = true;
                        }
                    }
                }
            }
            let _ = terminate(dpy);
            tracing::info!(
                "VA-API {major}.{minor} on {path}: h264_encode={}, h264_decode={}",
                caps.h264_encode,
                caps.h264_decode
            );
            return Some(caps);
        }
    }
    None
}

/// Whether Linux VA-API H.264 encode + decode is ready for active use.
///
/// Capability discovery via `probe_caps()` is wired up; full VA-API packed
/// H.264 header & DPB slice submission is pending, so this currently returns
/// `false` so Linux calls cleanly use VP8 until the VA-API pipeline is filled
/// in.
pub fn is_available() -> bool {
    let _ = probe_caps();
    false
}

pub struct VaapiH264Encoder {
    width: u32,
    height: u32,
}

impl VaapiH264Encoder {
    pub fn new(width: u32, height: u32, _bitrate_kbps: u32) -> Result<Self> {
        let _ = (width, height);
        Err(VideoError::new(
            "H.264 (VA-API)",
            "encoder",
            "VA-API H.264 slice submission is not yet implemented; falling back to VP8",
        ))
    }
}

impl VideoEncoder for VaapiH264Encoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn backend_name(&self) -> &'static str {
        "VA-API"
    }

    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn encode(&mut self, _frame: &Frame, _at_ms: i64, _keyframe: bool) -> Result<Vec<Encoded>> {
        Err(VideoError::new("H.264 (VA-API)", "encode", "not implemented"))
    }
}

pub struct VaapiH264Decoder;

impl VaapiH264Decoder {
    pub fn new() -> Result<Self> {
        Err(VideoError::new(
            "H.264 (VA-API)",
            "decoder",
            "VA-API H.264 slice decoding is not yet implemented; falling back to VP8",
        ))
    }
}

impl VideoDecoder for VaapiH264Decoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn backend_name(&self) -> &'static str {
        "VA-API"
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn decode(&mut self, _frame: &[u8]) -> Result<Option<Frame>> {
        Err(VideoError::new("H.264 (VA-API)", "decode", "not implemented"))
    }
}
