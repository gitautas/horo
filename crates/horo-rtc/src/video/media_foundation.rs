//! Windows Media Foundation hardware H.264 encoder and decoder.
//!
//! Uses `MFTEnumEx` with `MFT_ENUM_FLAG_HARDWARE` to select the GPU vendor's
//! hardware H.264 MFT (NVENC, Intel Quick Sync, or AMD AMF) without bundling
//! any vendor SDKs. Supports both synchronous and asynchronous hardware MFTs.
//!
//! Wire format is Annex-B (`00 00 00 01` start codes), which Media Foundation
//! natively produces and consumes for `MFVideoFormat_H264`.

use std::sync::Once;

use windows::{
    Win32::{
        Media::MediaFoundation::*,
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx},
            Variant::{VARENUM, VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4},
        },
    },
    core::{GUID, Interface},
};

use super::{Encoded, Frame, Result, VideoCodec, VideoDecoder, VideoEncoder, VideoError, h264};

static MF_INIT: Once = Once::new();

fn ensure_mf_started() -> Result<()> {
    let mut init_err: Option<String> = None;
    MF_INIT.call_once(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
            init_err = Some(e.to_string());
        }
    });
    if let Some(msg) = init_err {
        return Err(VideoError::new("H.264 (MediaFoundation)", "startup", msg));
    }
    Ok(())
}

fn mf_err(action: &'static str, err: windows::core::Error) -> VideoError {
    VideoError::new("H.264 (MediaFoundation)", action, err.to_string())
}

fn pack_u64(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

fn unpack_u64(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

/// Enumerate and activate the first matching hardware MFT (falling back to
/// async hardware MFTs unlocked via `MF_TRANSFORM_ASYNC_UNLOCK`).
unsafe fn activate_hardware_mft(
    category: GUID,
    input_subtype: GUID,
    output_subtype: GUID,
) -> Result<(IMFTransform, bool)> {
    ensure_mf_started()?;
    let in_info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: input_subtype };
    let out_info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: output_subtype };
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;

    let mut activates_ptr = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(category, flags, Some(&in_info), Some(&out_info), &mut activates_ptr, &mut count)
            .map_err(|e| mf_err("MFTEnumEx", e))?;
    }
    if count == 0 || activates_ptr.is_null() {
        return Err(VideoError::new("H.264 (MediaFoundation)", "enum", "no hardware H.264 MFT found"));
    }

    let activates = unsafe { std::slice::from_raw_parts(activates_ptr, count as usize) };
    let mut activated: Option<IMFTransform> = None;
    for act in activates {
        if let Some(act) = act
            && activated.is_none()
            && let Ok(mft) = unsafe { act.ActivateObject::<IMFTransform>() }
        {
            activated = Some(mft);
        }
    }
    unsafe {
        windows::Win32::System::Com::CoTaskMemFree(Some(activates_ptr.cast()));
    }

    let mft = activated.ok_or_else(|| VideoError::new("H.264 (MediaFoundation)", "activate", "failed to activate hardware MFT"))?;

    let mut is_async = false;
    if let Ok(attrs) = unsafe { mft.GetAttributes() }
        && unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) } != 0
    {
        is_async = true;
        unsafe {
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).map_err(|e| mf_err("unlock async MFT", e))?;
        }
    }

    Ok((mft, is_async))
}

/// A plain-data VARIANT (no BSTR or interface inside, so nothing to clear).
fn variant(vt: VARENUM, value: VARIANT_0_0_0) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 { vt, wReserved1: 0, wReserved2: 0, wReserved3: 0, Anonymous: value }),
        },
    }
}

unsafe fn set_codec_u32(api: &ICodecAPI, key: &GUID, val: u32) {
    let var = variant(VT_UI4, VARIANT_0_0_0 { ulVal: val });
    let _ = unsafe { api.SetValue(key, &var) };
}

unsafe fn set_codec_bool(api: &ICodecAPI, key: &GUID, val: bool) {
    let flag = if val { windows::Win32::Foundation::VARIANT_TRUE } else { windows::Win32::Foundation::VARIANT_FALSE };
    let var = variant(VT_BOOL, VARIANT_0_0_0 { boolVal: flag });
    let _ = unsafe { api.SetValue(key, &var) };
}

/// Probe whether a hardware H.264 MFT encoder & decoder can be created.
pub fn is_available() -> bool {
    MfH264Encoder::new(320, 180, 500).is_ok() && MfH264Decoder::new().is_ok()
}

// ---------------------------------------------------------------------------
// Encoder
// ---------------------------------------------------------------------------

pub struct MfH264Encoder {
    mft: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    width: u32,
    height: u32,
    provides_samples: bool,
    output_buf_size: u32,
}

// SAFETY: used exclusively via `&mut self` on the capture thread; COM was
// initialized with `COINIT_MULTITHREADED`.
unsafe impl Send for MfH264Encoder {}

impl MfH264Encoder {
    pub fn new(width: u32, height: u32, bitrate_kbps: u32) -> Result<Self> {
        unsafe {
            let (mft, is_async) = activate_hardware_mft(MFT_CATEGORY_VIDEO_ENCODER, MFVideoFormat_NV12, MFVideoFormat_H264)?;

            let events = if is_async {
                Some(mft.cast::<IMFMediaEventGenerator>().map_err(|e| mf_err("QI IMFMediaEventGenerator", e))?)
            } else {
                None
            };
            let codec_api = mft.cast::<ICodecAPI>().ok();

            if let Some(api) = &codec_api {
                set_codec_u32(api, &CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32);
                set_codec_u32(api, &CODECAPI_AVEncCommonMeanBitRate, bitrate_kbps.saturating_mul(1000));
                set_codec_bool(api, &CODECAPI_AVLowLatencyMode, true);
                set_codec_u32(api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
                set_codec_u32(api, &CODECAPI_AVEncMPVGOPSize, 90);
            }

            // Output type must be set before input type on H.264 encoder MFTs.
            let out_type = MFCreateMediaType().map_err(|e| mf_err("create output type", e))?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| mf_err("out major", e))?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).map_err(|e| mf_err("out subtype", e))?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_kbps.saturating_mul(1000)).map_err(|e| mf_err("out bitrate", e))?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(|e| mf_err("out interlace", e))?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height)).map_err(|e| mf_err("out frame size", e))?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(30, 1)).map_err(|e| mf_err("out frame rate", e))?;
            out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_ConstrainedBase.0 as u32).map_err(|e| mf_err("out profile", e))?;
            mft.SetOutputType(0, &out_type, 0).map_err(|e| mf_err("SetOutputType", e))?;

            let in_type = MFCreateMediaType().map_err(|e| mf_err("create input type", e))?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| mf_err("in major", e))?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).map_err(|e| mf_err("in subtype", e))?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(|e| mf_err("in interlace", e))?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height)).map_err(|e| mf_err("in frame size", e))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(30, 1)).map_err(|e| mf_err("in frame rate", e))?;
            mft.SetInputType(0, &in_type, 0).map_err(|e| mf_err("SetInputType", e))?;

            let info = mft.GetOutputStreamInfo(0).map_err(|e| mf_err("GetOutputStreamInfo", e))?;
            let provides_samples = (info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)) != 0;
            let output_buf_size = info.cbSize.max(width * height);

            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(|e| mf_err("BEGIN_STREAMING", e))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(|e| mf_err("START_OF_STREAM", e))?;

            tracing::info!("Media Foundation H.264 encoder {width}x{height} @ {bitrate_kbps} kbps (async={is_async})");
            Ok(Self { mft, events, codec_api, width, height, provides_samples, output_buf_size })
        }
    }

    unsafe fn drain_output(&mut self, out: &mut Vec<Encoded>) -> Result<()> {
        let mut status = 0u32;
        let sample = if self.provides_samples {
            None
        } else {
            let s = unsafe { MFCreateSample().map_err(|e| mf_err("MFCreateSample", e))? };
            let b = unsafe { MFCreateMemoryBuffer(self.output_buf_size).map_err(|e| mf_err("MFCreateMemoryBuffer", e))? };
            unsafe { s.AddBuffer(&b).map_err(|e| mf_err("AddBuffer", e))? };
            Some(s)
        };
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let res = unsafe { self.mft.ProcessOutput(0, &mut buffers, &mut status) };
        let sample_opt = unsafe { std::mem::ManuallyDrop::take(&mut buffers[0].pSample) };
        let _events_opt = unsafe { std::mem::ManuallyDrop::take(&mut buffers[0].pEvents) };

        match res {
            Ok(()) => {
                if let Some(s) = sample_opt {
                    let media_buf = unsafe { s.ConvertToContiguousBuffer().map_err(|e| mf_err("ConvertToContiguousBuffer", e))? };
                    let mut ptr = std::ptr::null_mut();
                    let mut len = 0u32;
                    unsafe { media_buf.Lock(&mut ptr, None, Some(&mut len)).map_err(|e| mf_err("Lock", e))? };
                    let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) }.to_vec();
                    let _ = unsafe { media_buf.Unlock() };
                    let keyframe = h264::is_annex_b_keyframe(&bytes);
                    out.push(Encoded { data: bytes, keyframe });
                }
                Ok(())
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(()),
            Err(e) => Err(mf_err("ProcessOutput", e)),
        }
    }
}

impl VideoEncoder for MfH264Encoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn backend_name(&self) -> &'static str {
        "Media Foundation"
    }

    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn encode(&mut self, frame: &Frame, at_ms: i64, keyframe: bool) -> Result<Vec<Encoded>> {
        assert_eq!((frame.width, frame.height), (self.width, self.height));
        let mut out = Vec::new();
        unsafe {
            if keyframe && let Some(api) = &self.codec_api {
                set_codec_u32(api, &CODECAPI_AVEncVideoForceKeyFrame, 1);
            }

            let y_size = (self.width * self.height) as usize;
            let (cw, ch) = Frame::chroma_size(self.width, self.height);
            let uv_size = (cw * 2 * ch) as usize;
            let total = y_size + uv_size;

            let buf = MFCreateMemoryBuffer(total as u32).map_err(|e| mf_err("MFCreateMemoryBuffer", e))?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None).map_err(|e| mf_err("Lock input", e))?;
            let slice = std::slice::from_raw_parts_mut(ptr, total);
            let (y_dst, uv_dst) = slice.split_at_mut(y_size);
            frame.copy_to_nv12(y_dst, self.width as usize, uv_dst, (cw * 2) as usize);
            buf.Unlock().map_err(|e| mf_err("Unlock input", e))?;
            buf.SetCurrentLength(total as u32).map_err(|e| mf_err("SetCurrentLength", e))?;

            let sample = MFCreateSample().map_err(|e| mf_err("MFCreateSample", e))?;
            sample.AddBuffer(&buf).map_err(|e| mf_err("AddBuffer", e))?;
            // Media Foundation timestamps are in 100-nanosecond units.
            sample.SetSampleTime(at_ms * 10_000).map_err(|e| mf_err("SetSampleTime", e))?;
            sample.SetSampleDuration(333_333).map_err(|e| mf_err("SetSampleDuration", e))?;

            if let Some(ev_gen) = self.events.clone() {
                // Async MFT event loop: wait for NeedInput, submit, then drain HaveOutput.
                let mut submitted = false;
                for _ in 0..8 {
                    let ev = ev_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)).map_err(|e| mf_err("GetEvent", e))?;
                    let ev_type = ev.GetType().map_err(|e| mf_err("GetType", e))?;
                    if ev_type == METransformNeedInput.0 as u32 && !submitted {
                        self.mft.ProcessInput(0, &sample, 0).map_err(|e| mf_err("ProcessInput", e))?;
                        submitted = true;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        self.drain_output(&mut out)?;
                        if submitted {
                            break;
                        }
                    }
                }
            } else {
                self.mft.ProcessInput(0, &sample, 0).map_err(|e| mf_err("ProcessInput", e))?;
                self.drain_output(&mut out)?;
            }
        }
        Ok(out)
    }

    fn set_bitrate(&mut self, kbps: u32) -> Result<()> {
        // An encoder without the codec API keeps the rate it was made with.
        if let Some(api) = &self.codec_api {
            unsafe { set_codec_u32(api, &CODECAPI_AVEncCommonMeanBitRate, kbps.saturating_mul(1000)) };
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Decoder
// ---------------------------------------------------------------------------

pub struct MfH264Decoder {
    mft: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    width: u32,
    height: u32,
    stride: usize,
    provides_samples: bool,
    output_buf_size: u32,
}

unsafe impl Send for MfH264Decoder {}

impl MfH264Decoder {
    pub fn new() -> Result<Self> {
        unsafe {
            let (mft, is_async) = activate_hardware_mft(MFT_CATEGORY_VIDEO_DECODER, MFVideoFormat_H264, MFVideoFormat_NV12)?;
            let events = if is_async {
                Some(mft.cast::<IMFMediaEventGenerator>().map_err(|e| mf_err("QI IMFMediaEventGenerator", e))?)
            } else {
                None
            };

            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&CODECAPI_AVLowLatencyMode, 1);
            }

            let in_type = MFCreateMediaType().map_err(|e| mf_err("create dec input type", e))?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| mf_err("dec in major", e))?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).map_err(|e| mf_err("dec in subtype", e))?;
            mft.SetInputType(0, &in_type, 0).map_err(|e| mf_err("dec SetInputType", e))?;

            let mut dec = Self {
                mft,
                events,
                width: 0,
                height: 0,
                stride: 0,
                provides_samples: false,
                output_buf_size: 0,
            };
            dec.select_nv12_output()?;
            dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(|e| mf_err("BEGIN_STREAMING", e))?;
            dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(|e| mf_err("START_OF_STREAM", e))?;
            tracing::info!("Media Foundation H.264 decoder ready (async={is_async})");
            Ok(dec)
        }
    }

    unsafe fn select_nv12_output(&mut self) -> Result<()> {
        for idx in 0..32u32 {
            let Ok(mt) = (unsafe { self.mft.GetOutputAvailableType(0, idx) }) else { break };
            if unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(MFVideoFormat_NV12) {
                unsafe { self.mft.SetOutputType(0, &mt, 0) }.map_err(|e| mf_err("dec SetOutputType", e))?;
                if let Ok(sz) = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) } {
                    let (w, h) = unpack_u64(sz);
                    self.width = w;
                    self.height = h;
                    self.stride = unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(w) } as usize;
                }
                let info = unsafe { self.mft.GetOutputStreamInfo(0) }.map_err(|e| mf_err("dec GetOutputStreamInfo", e))?;
                self.provides_samples =
                    (info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)) != 0;
                self.output_buf_size = info.cbSize.max((self.width * self.height * 3) / 2);
                return Ok(());
            }
        }
        Err(VideoError::new("H.264 (MediaFoundation)", "output type", "NV12 output not offered by decoder"))
    }

    unsafe fn pull_frame(&mut self) -> Result<Option<Frame>> {
        let mut status = 0u32;
        let sample = if self.provides_samples {
            None
        } else {
            let s = unsafe { MFCreateSample().map_err(|e| mf_err("MFCreateSample", e))? };
            let b = unsafe { MFCreateMemoryBuffer(self.output_buf_size.max(1920 * 1080 * 2)).map_err(|e| mf_err("MFCreateMemoryBuffer", e))? };
            unsafe { s.AddBuffer(&b).map_err(|e| mf_err("AddBuffer", e))? };
            Some(s)
        };
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let res = unsafe { self.mft.ProcessOutput(0, &mut buffers, &mut status) };
        let sample_opt = unsafe { std::mem::ManuallyDrop::take(&mut buffers[0].pSample) };
        let _events_opt = unsafe { std::mem::ManuallyDrop::take(&mut buffers[0].pEvents) };

        match res {
            Ok(()) => {
                let Some(s) = sample_opt else { return Ok(None) };
                if self.width == 0 || self.height == 0 {
                    return Ok(None);
                }
                let media_buf = unsafe { s.ConvertToContiguousBuffer().map_err(|e| mf_err("ConvertToContiguousBuffer", e))? };
                let mut ptr = std::ptr::null_mut();
                let mut len = 0u32;
                unsafe { media_buf.Lock(&mut ptr, None, Some(&mut len)).map_err(|e| mf_err("Lock", e))? };
                let raw = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
                let stride = self.stride.max(self.width as usize);
                let y_bytes = stride * self.height as usize;
                let frame = if raw.len() >= y_bytes + stride * Frame::chroma_size(self.width, self.height).1 as usize {
                    Some(Frame::from_nv12(self.width, self.height, &raw[..y_bytes], stride, &raw[y_bytes..], stride))
                } else {
                    None
                };
                let _ = unsafe { media_buf.Unlock() };
                Ok(frame)
            }
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                unsafe { self.select_nv12_output()? };
                unsafe { self.pull_frame() }
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(e) => Err(mf_err("dec ProcessOutput", e)),
        }
    }
}

impl VideoDecoder for MfH264Decoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn backend_name(&self) -> &'static str {
        "Media Foundation"
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn decode(&mut self, frame: &[u8]) -> Result<Option<Frame>> {
        if frame.is_empty() {
            return Ok(None);
        }
        unsafe {
            let buf = MFCreateMemoryBuffer(frame.len() as u32).map_err(|e| mf_err("dec MFCreateMemoryBuffer", e))?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None).map_err(|e| mf_err("dec Lock", e))?;
            std::ptr::copy_nonoverlapping(frame.as_ptr(), ptr, frame.len());
            buf.Unlock().map_err(|e| mf_err("dec Unlock", e))?;
            buf.SetCurrentLength(frame.len() as u32).map_err(|e| mf_err("dec SetCurrentLength", e))?;

            let sample = MFCreateSample().map_err(|e| mf_err("dec MFCreateSample", e))?;
            sample.AddBuffer(&buf).map_err(|e| mf_err("dec AddBuffer", e))?;

            if let Some(ev_gen) = self.events.clone() {
                let mut submitted = false;
                let mut last = None;
                for _ in 0..8 {
                    let ev = ev_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)).map_err(|e| mf_err("dec GetEvent", e))?;
                    let ev_type = ev.GetType().map_err(|e| mf_err("dec GetType", e))?;
                    if ev_type == METransformNeedInput.0 as u32 && !submitted {
                        self.mft.ProcessInput(0, &sample, 0).map_err(|e| mf_err("dec ProcessInput", e))?;
                        submitted = true;
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        if let Some(f) = self.pull_frame()? {
                            last = Some(f);
                        }
                        if submitted {
                            break;
                        }
                    }
                }
                Ok(last)
            } else {
                self.mft.ProcessInput(0, &sample, 0).map_err(|e| mf_err("dec ProcessInput", e))?;
                self.pull_frame()
            }
        }
    }
}
