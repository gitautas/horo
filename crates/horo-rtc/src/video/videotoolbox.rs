//! Apple VideoToolbox hardware H.264 encoder and decoder (macOS & iOS).
//!
//! Uses direct C FFI into `VideoToolbox`, `CoreMedia`, `CoreVideo`, and
//! `CoreFoundation` — zero extra crate dependencies and native NV12 pixel
//! buffers.
//!
//! - Input/output wire format: Annex-B (`00 00 00 01` start codes), with
//!   SPS + PPS prepended to every IDR keyframe as WebRTC (RFC 6184) expects.
//! - Real-time configuration: zero B-frames (`AllowFrameReordering = false`),
//!   `RealTime = true`, Constrained Baseline profile, and on-demand IDR
//!   keyframes.

use std::{
    ffi::c_void,
    ptr,
    sync::Mutex,
};

use super::{
    Encoded, Frame, Result, VideoCodec, VideoDecoder, VideoEncoder, VideoError,
    h264::{self, NAL_AUD, NAL_IDR, NAL_PPS, NAL_SPS},
};

type OSStatus = i32;
type FourCharCode = u32;
type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFStringRef = *const c_void;
type CFBooleanRef = *const c_void;
type CFNumberRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;
type CFArrayRef = *const c_void;
type CVPixelBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type CMVideoFormatDescriptionRef = *const c_void;
type VTCompressionSessionRef = *mut c_void;
type VTDecompressionSessionRef = *mut c_void;

const K_CF_NUMBER_SINT32_TYPE: isize = 3;
const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;
const K_CV_PIXEL_FORMAT_NV12: FourCharCode = u32::from_be_bytes(*b"420v");
const K_CM_VIDEO_CODEC_H264: FourCharCode = u32::from_be_bytes(*b"avc1");
const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;

#[repr(C)]
#[derive(Copy, Clone)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

const K_CM_TIME_INVALID: CMTime = CMTime { value: 0, timescale: 0, flags: 0, epoch: 0 };

impl CMTime {
    fn from_millis(ms: i64) -> Self {
        Self { value: ms, timescale: 1000, flags: 1, epoch: 0 }
    }
}

#[repr(C)]
#[derive(Copy, Clone)]
struct CMSampleTimingInfo {
    duration: CMTime,
    presentation_time_stamp: CMTime,
    decode_time_stamp: CMTime,
}

type VTCompressionOutputCallback = extern "C" fn(
    output_callback_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    sample_buffer: CMSampleBufferRef,
);

type VTDecompressionOutputCallback = extern "C" fn(
    decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    image_buffer: CVPixelBufferRef,
    presentation_time_stamp: CMTime,
    presentation_duration: CMTime,
);

#[repr(C)]
struct VTDecompressionOutputCallbackRecord {
    decompression_output_callback: VTDecompressionOutputCallback,
    decompression_output_ref_con: *mut c_void,
}

unsafe extern "C" {
    static kCFBooleanTrue: CFBooleanRef;
    static kCFBooleanFalse: CFBooleanRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    static kCFTypeArrayCallBacks: c_void;

    fn CFRelease(cf: CFTypeRef);
    fn CFNumberCreate(allocator: CFAllocatorRef, the_type: isize, value_ptr: *const c_void) -> CFNumberRef;
    fn CFDictionaryCreateMutable(
        allocator: CFAllocatorRef,
        capacity: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFMutableDictionaryRef;
    fn CFDictionarySetValue(the_dict: CFMutableDictionaryRef, key: *const c_void, value: *const c_void);
    fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFArrayCreate(allocator: *const c_void, values: *const CFTypeRef, count: isize, callbacks: *const c_void) -> CFArrayRef;
    fn CFArrayGetCount(the_array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: isize) -> *const c_void;

    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    fn CVPixelBufferCreate(
        allocator: CFAllocatorRef,
        width: usize,
        height: usize,
        pixel_format_type: FourCharCode,
        pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> OSStatus;
    fn CVPixelBufferLockBaseAddress(pixel_buffer: CVPixelBufferRef, lock_flags: u64) -> OSStatus;
    fn CVPixelBufferUnlockBaseAddress(pixel_buffer: CVPixelBufferRef, unlock_flags: u64) -> OSStatus;
    fn CVPixelBufferGetWidth(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetBaseAddressOfPlane(pixel_buffer: CVPixelBufferRef, plane_index: usize) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRowOfPlane(pixel_buffer: CVPixelBufferRef, plane_index: usize) -> usize;
    fn CVPixelBufferRelease(pixel_buffer: CVPixelBufferRef);
    fn CVPixelBufferPoolCreatePixelBuffer(allocator: CFAllocatorRef, pool: *mut c_void, pixel_buffer_out: *mut CVPixelBufferRef) -> OSStatus;

    static kCMSampleAttachmentKey_NotSync: CFStringRef;
    fn CMSampleBufferGetFormatDescription(sbuf: CMSampleBufferRef) -> CMVideoFormatDescriptionRef;
    fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
    fn CMSampleBufferGetSampleAttachmentsArray(sbuf: CMSampleBufferRef, create_if_necessary: u8) -> CFArrayRef;
    fn CMSampleBufferCreateReady(
        allocator: CFAllocatorRef,
        data_buffer: CMBlockBufferRef,
        format_description: CMVideoFormatDescriptionRef,
        num_samples: isize,
        num_sample_timing_entries: isize,
        sample_timing_array: *const CMSampleTimingInfo,
        num_sample_size_entries: isize,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CMSampleBufferRef,
    ) -> OSStatus;

    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_desc: CMVideoFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        format_description_out: *mut CMVideoFormatDescriptionRef,
    ) -> OSStatus;

    fn CMBlockBufferGetDataLength(the_buffer: CMBlockBufferRef) -> usize;
    fn CMBlockBufferCopyDataBytes(
        the_source_buffer: CMBlockBufferRef,
        offset_to_data: usize,
        data_length: usize,
        destination: *mut c_void,
    ) -> OSStatus;
    fn CMBlockBufferCreateWithMemoryBlock(
        structure_allocator: CFAllocatorRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CFAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CMBlockBufferRef,
    ) -> OSStatus;
    fn CMBlockBufferReplaceDataBytes(
        source_bytes: *const c_void,
        destination_buffer: CMBlockBufferRef,
        offset_into_destination: usize,
        data_length: usize,
    ) -> OSStatus;

    #[cfg(target_os = "macos")]
    static kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: CFStringRef;
    #[cfg(target_os = "macos")]
    static kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: CFStringRef;
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    static kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_DataRateLimits: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: CFStringRef;
    static kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;
    static kVTDecompressionPropertyKey_RealTime: CFStringRef;
    static kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder: CFStringRef;

    fn VTCompressionSessionCreate(
        allocator: CFAllocatorRef,
        width: i32,
        height: i32,
        codec_type: FourCharCode,
        encoder_specification: CFDictionaryRef,
        source_image_buffer_attributes: CFDictionaryRef,
        compressed_data_allocator: CFAllocatorRef,
        output_callback: VTCompressionOutputCallback,
        output_callback_ref_con: *mut c_void,
        compression_session_out: *mut VTCompressionSessionRef,
    ) -> OSStatus;
    fn VTSessionSetProperty(session: *mut c_void, property_key: CFStringRef, property_value: CFTypeRef) -> OSStatus;
    fn VTSessionCopyProperty(
        session: *mut c_void,
        property_key: CFStringRef,
        allocator: CFAllocatorRef,
        property_value_out: *mut CFTypeRef,
    ) -> OSStatus;
    fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> OSStatus;
    fn VTCompressionSessionGetPixelBufferPool(session: VTCompressionSessionRef) -> *mut c_void;
    fn VTCompressionSessionEncodeFrame(
        session: VTCompressionSessionRef,
        image_buffer: CVPixelBufferRef,
        presentation_time_stamp: CMTime,
        duration: CMTime,
        frame_properties: CFDictionaryRef,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTCompressionSessionCompleteFrames(session: VTCompressionSessionRef, complete_until_pts: CMTime) -> OSStatus;
    fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);

    fn VTDecompressionSessionCreate(
        allocator: CFAllocatorRef,
        video_format_description: CMVideoFormatDescriptionRef,
        video_decoder_specification: CFDictionaryRef,
        destination_image_buffer_attributes: CFDictionaryRef,
        output_callback: *const VTDecompressionOutputCallbackRecord,
        decompression_session_out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;
    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample_buffer: CMSampleBufferRef,
        decode_flags: u32,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTDecompressionSessionWaitForAsynchronousFrames(session: VTDecompressionSessionRef) -> OSStatus;
    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
}

fn check(action: &'static str, status: OSStatus) -> Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(VideoError::new("H.264 (VideoToolbox)", action, format!("OSStatus {status}")))
    }
}

/// RAII wrapper around any `CFTypeRef` so early returns never leak.
struct CfGuard(CFTypeRef);

impl Drop for CfGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

unsafe fn cf_dict_new() -> CFMutableDictionaryRef {
    unsafe {
        CFDictionaryCreateMutable(
            ptr::null(),
            0,
            ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
            ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
        )
    }
}

unsafe fn cf_number_i32(val: i32) -> CFNumberRef {
    unsafe { CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT32_TYPE, ptr::addr_of!(val).cast()) }
}

unsafe fn cf_number_f64(val: f64) -> CFNumberRef {
    unsafe { CFNumberCreate(ptr::null(), K_CF_NUMBER_FLOAT64_TYPE, ptr::addr_of!(val).cast()) }
}

unsafe fn set_bool_prop(session: *mut c_void, key: CFStringRef, val: bool) -> OSStatus {
    unsafe { VTSessionSetProperty(session, key, if val { kCFBooleanTrue } else { kCFBooleanFalse }) }
}

unsafe fn read_bool_prop(session: *mut c_void, key: CFStringRef) -> bool {
    let mut val: CFTypeRef = ptr::null();
    let status = unsafe { VTSessionCopyProperty(session, key, ptr::null(), &mut val) };
    if status != 0 || val.is_null() {
        return false;
    }
    let _guard = CfGuard(val);
    unsafe { val == kCFBooleanTrue }
}

/// Probe whether VideoToolbox can create an H.264 encoder on this machine.
pub fn is_available() -> bool {
    VtH264Encoder::new(320, 180, 500).is_ok()
}

// ---------------------------------------------------------------------------
// Encoder
// ---------------------------------------------------------------------------

struct EncodeOutput {
    packets: Mutex<Vec<Encoded>>,
}

extern "C" fn encode_callback(
    output_callback_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    sample_buffer: CMSampleBufferRef,
) {
    if status != 0 || sample_buffer.is_null() || output_callback_ref_con.is_null() {
        return;
    }
    let out = unsafe { &*(output_callback_ref_con as *const EncodeOutput) };

    // Determine whether this sample is a sync (IDR keyframe) sample.
    let mut is_keyframe = true;
    let attachments = unsafe { CMSampleBufferGetSampleAttachmentsArray(sample_buffer, 0) };
    if !attachments.is_null() && unsafe { CFArrayGetCount(attachments) } > 0 {
        let dict = unsafe { CFArrayGetValueAtIndex(attachments, 0) } as CFDictionaryRef;
        if !dict.is_null() {
            let not_sync = unsafe { CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync) };
            if !not_sync.is_null() && unsafe { not_sync == kCFBooleanTrue } {
                is_keyframe = false;
            }
        }
    }

    let mut annex_b = Vec::new();
    let mut nal_header_len: usize = 4;

    // Prepend SPS & PPS on every keyframe so WebRTC receivers can decode immediately.
    let fmt = unsafe { CMSampleBufferGetFormatDescription(sample_buffer) };
    if !fmt.is_null() {
        let mut param_count: usize = 0;
        let mut header_len: i32 = 4;
        let st = unsafe {
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut param_count,
                &mut header_len,
            )
        };
        if st == 0 {
            if (1..=4).contains(&header_len) {
                nal_header_len = header_len as usize;
            }
            if is_keyframe {
                for idx in 0..param_count {
                    let mut ptr: *const u8 = ptr::null();
                    let mut size: usize = 0;
                    if unsafe {
                        CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                            fmt,
                            idx,
                            &mut ptr,
                            &mut size,
                            ptr::null_mut(),
                            ptr::null_mut(),
                        )
                    } == 0
                        && !ptr.is_null()
                        && size > 0
                    {
                        let slice = unsafe { std::slice::from_raw_parts(ptr, size) };
                        h264::push_annex_b_nal(&mut annex_b, slice);
                    }
                }
            }
        }
    }

    let data_buf = unsafe { CMSampleBufferGetDataBuffer(sample_buffer) };
    if data_buf.is_null() {
        return;
    }
    let total_len = unsafe { CMBlockBufferGetDataLength(data_buf) };
    if total_len == 0 {
        return;
    }
    let mut raw = vec![0u8; total_len];
    if unsafe { CMBlockBufferCopyDataBytes(data_buf, 0, total_len, raw.as_mut_ptr().cast()) } != 0 {
        return;
    }

    let mut saw_idr = false;
    for nal in h264::split_avcc(&raw, nal_header_len) {
        if h264::nal_type(nal) == Some(NAL_IDR) {
            saw_idr = true;
        }
        h264::push_annex_b_nal(&mut annex_b, nal);
    }

    if !annex_b.is_empty()
        && let Ok(mut guard) = out.packets.lock()
    {
        guard.push(Encoded { data: annex_b, keyframe: is_keyframe || saw_idr });
    }
}

/// The average to aim for, and a hard cap of half as much again over any
/// second (the average alone lets a busy picture run far over).
unsafe fn set_bitrate(session: VTCompressionSessionRef, kbps: u32) -> Result<()> {
    let bits = kbps.saturating_mul(1000).min(i32::MAX as u32) as i32;
    unsafe {
        let average = cf_number_i32(bits);
        let _average_guard = CfGuard(average.cast());
        check("set bitrate", VTSessionSetProperty(session, kVTCompressionPropertyKey_AverageBitRate, average.cast()))?;
        let bytes = cf_number_i32(bits / 8 / 2 * 3);
        let _bytes_guard = CfGuard(bytes.cast());
        let second = cf_number_f64(1.0);
        let _second_guard = CfGuard(second.cast());
        let values: [CFTypeRef; 2] = [bytes.cast(), second.cast()];
        let limits = CFArrayCreate(ptr::null(), values.as_ptr(), 2, ptr::addr_of!(kCFTypeArrayCallBacks).cast());
        let _limits_guard = CfGuard(limits.cast());
        check("cap bitrate", VTSessionSetProperty(session, kVTCompressionPropertyKey_DataRateLimits, limits.cast()))
    }
}

/// Hardware H.264 encoder backed by `VTCompressionSession`.
pub struct VtH264Encoder {
    session: VTCompressionSessionRef,
    output: Box<EncodeOutput>,
    width: u32,
    height: u32,
    hardware: bool,
}

// SAFETY: used from one thread at a time (`&mut self`); session is invalidated
// before `output` is dropped.
unsafe impl Send for VtH264Encoder {}

impl VtH264Encoder {
    pub fn new(width: u32, height: u32, bitrate_kbps: u32) -> Result<Self> {
        let output = Box::new(EncodeOutput { packets: Mutex::new(Vec::new()) });
        let output_ptr: *mut c_void = (&*output as *const EncodeOutput).cast_mut().cast();

        let mut session: VTCompressionSessionRef = ptr::null_mut();
        unsafe {
            let spec = cf_dict_new();
            let _spec_guard = CfGuard(spec.cast());
            #[cfg(target_os = "macos")]
            CFDictionarySetValue(spec, kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder, kCFBooleanTrue);

            let src_attrs = cf_dict_new();
            let _src_guard = CfGuard(src_attrs.cast());
            let pix_fmt = cf_number_i32(K_CV_PIXEL_FORMAT_NV12 as i32);
            let _pix_guard = CfGuard(pix_fmt.cast());
            CFDictionarySetValue(src_attrs, kCVPixelBufferPixelFormatTypeKey, pix_fmt.cast());

            let status = VTCompressionSessionCreate(
                ptr::null(),
                width as i32,
                height as i32,
                K_CM_VIDEO_CODEC_H264,
                spec.cast(),
                src_attrs.cast(),
                ptr::null(),
                encode_callback,
                output_ptr,
                &mut session,
            );
            check("create encoder", status)?;

            // Real-time WebRTC settings: no B-frames, low latency, Constrained Baseline.
            let _ = set_bool_prop(session, kVTCompressionPropertyKey_RealTime, true);
            let _ = set_bool_prop(session, kVTCompressionPropertyKey_AllowFrameReordering, false);
            let _ = VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel);

            let _ = set_bitrate(session, bitrate_kbps);

            let kf_interval = cf_number_i32(90);
            let _kf_guard = CfGuard(kf_interval.cast());
            let _ = VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxKeyFrameInterval, kf_interval.cast());

            let kf_dur = cf_number_f64(3.0);
            let _kfd_guard = CfGuard(kf_dur.cast());
            let _ = VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, kf_dur.cast());

            check("prepare encoder", VTCompressionSessionPrepareToEncodeFrames(session))?;

            let hardware = read_bool_prop(session, kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder);
            tracing::info!("VideoToolbox H.264 encoder {width}x{height} @ {bitrate_kbps} kbps (hardware={hardware})");

            Ok(Self { session, output, width, height, hardware })
        }
    }
}

impl VideoEncoder for VtH264Encoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn backend_name(&self) -> &'static str {
        "VideoToolbox"
    }

    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn is_hardware(&self) -> bool {
        self.hardware
    }

    fn encode(&mut self, frame: &Frame, at_ms: i64, keyframe: bool) -> Result<Vec<Encoded>> {
        assert_eq!((frame.width, frame.height), (self.width, self.height), "frame size differs from the encoder's");
        unsafe {
            // From the session's own pool: IOSurface-backed buffers the
            // hardware reads as they are, reused frame to frame (a buffer
            // of our own would be allocated each time, then copied).
            let mut pb: CVPixelBufferRef = ptr::null_mut();
            let pool = VTCompressionSessionGetPixelBufferPool(self.session);
            if pool.is_null() || CVPixelBufferPoolCreatePixelBuffer(ptr::null(), pool, &mut pb) != 0 || pb.is_null() {
                pb = ptr::null_mut();
                check(
                    "create pixel buffer",
                    CVPixelBufferCreate(ptr::null(), self.width as usize, self.height as usize, K_CV_PIXEL_FORMAT_NV12, ptr::null(), &mut pb),
                )?;
            }
            struct PbGuard(CVPixelBufferRef);
            impl Drop for PbGuard {
                fn drop(&mut self) {
                    if !self.0.is_null() {
                        unsafe { CVPixelBufferRelease(self.0) };
                    }
                }
            }
            let _pb_guard = PbGuard(pb);

            check("lock pixel buffer", CVPixelBufferLockBaseAddress(pb, 0))?;
            let y_ptr = CVPixelBufferGetBaseAddressOfPlane(pb, 0).cast::<u8>();
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(pb, 1).cast::<u8>();
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
            let (_, ch) = Frame::chroma_size(self.width, self.height);
            let y_slice = std::slice::from_raw_parts_mut(y_ptr, y_stride * self.height as usize);
            let uv_slice = std::slice::from_raw_parts_mut(uv_ptr, uv_stride * ch as usize);
            frame.copy_to_nv12(y_slice, y_stride, uv_slice, uv_stride);
            CVPixelBufferUnlockBaseAddress(pb, 0);

            let frame_props = if keyframe {
                let d = cf_dict_new();
                CFDictionarySetValue(d, kVTEncodeFrameOptionKey_ForceKeyFrame, kCFBooleanTrue);
                d
            } else {
                ptr::null_mut()
            };
            let _props_guard = CfGuard(frame_props.cast());

            let pts = CMTime::from_millis(at_ms);
            let duration = CMTime::from_millis(33);
            check(
                "encode frame",
                VTCompressionSessionEncodeFrame(self.session, pb, pts, duration, frame_props.cast(), ptr::null_mut(), ptr::null_mut()),
            )?;
            // Flush synchronously so real-time WebRTC frames leave immediately.
            check("complete frames", VTCompressionSessionCompleteFrames(self.session, pts))?;
        }

        let packets = self.output.packets.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default();
        Ok(packets)
    }

    fn set_bitrate(&mut self, kbps: u32) -> Result<()> {
        // SAFETY: the session is live until drop.
        unsafe { set_bitrate(self.session, kbps) }
    }
}

impl Drop for VtH264Encoder {
    fn drop(&mut self) {
        if !self.session.is_null() {
            unsafe {
                VTCompressionSessionInvalidate(self.session);
                CFRelease(self.session.cast());
            }
            self.session = ptr::null_mut();
        }
    }
}

// ---------------------------------------------------------------------------
// Decoder
// ---------------------------------------------------------------------------

struct DecodeOutput {
    frame: Mutex<Option<Frame>>,
}

extern "C" fn decode_callback(
    decompression_output_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image_buffer: CVPixelBufferRef,
    _pts: CMTime,
    _duration: CMTime,
) {
    if status != 0 || image_buffer.is_null() || decompression_output_ref_con.is_null() {
        return;
    }
    let out = unsafe { &*(decompression_output_ref_con as *const DecodeOutput) };
    unsafe {
        if CVPixelBufferLockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) != 0 {
            return;
        }
        let width = CVPixelBufferGetWidth(image_buffer) as u32;
        let height = CVPixelBufferGetHeight(image_buffer) as u32;
        let y_ptr = CVPixelBufferGetBaseAddressOfPlane(image_buffer, 0).cast::<u8>();
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 0);
        let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(image_buffer, 1).cast::<u8>();
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 1);
        if !y_ptr.is_null() && !uv_ptr.is_null() && width > 0 && height > 0 {
            let (_, ch) = Frame::chroma_size(width, height);
            let y_slice = std::slice::from_raw_parts(y_ptr, y_stride * height as usize);
            let uv_slice = std::slice::from_raw_parts(uv_ptr, uv_stride * ch as usize);
            let frame = Frame::from_nv12(width, height, y_slice, y_stride, uv_slice, uv_stride);
            if let Ok(mut guard) = out.frame.lock() {
                *guard = Some(frame);
            }
        }
        CVPixelBufferUnlockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
    }
}

/// Hardware H.264 decoder backed by `VTDecompressionSession`.
///
/// Rebuilds the session automatically whenever SPS/PPS changes (for instance
/// when LiveKit switches simulcast layers).
pub struct VtH264Decoder {
    session: VTDecompressionSessionRef,
    format_desc: CMVideoFormatDescriptionRef,
    sps: Vec<u8>,
    pps: Vec<u8>,
    output: Box<DecodeOutput>,
    hardware: bool,
}

unsafe impl Send for VtH264Decoder {}

impl VtH264Decoder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            session: ptr::null_mut(),
            format_desc: ptr::null(),
            sps: Vec::new(),
            pps: Vec::new(),
            output: Box::new(DecodeOutput { frame: Mutex::new(None) }),
            hardware: true,
        })
    }

    fn destroy_session(&mut self) {
        if !self.session.is_null() {
            unsafe {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session.cast());
            }
            self.session = ptr::null_mut();
        }
        if !self.format_desc.is_null() {
            unsafe { CFRelease(self.format_desc.cast()) };
            self.format_desc = ptr::null();
        }
    }

    fn rebuild_session(&mut self, sps: &[u8], pps: &[u8]) -> Result<()> {
        self.destroy_session();
        unsafe {
            let ptrs = [sps.as_ptr(), pps.as_ptr()];
            let sizes = [sps.len(), pps.len()];
            let mut fmt: CMVideoFormatDescriptionRef = ptr::null();
            check(
                "create H.264 format description",
                CMVideoFormatDescriptionCreateFromH264ParameterSets(ptr::null(), 2, ptrs.as_ptr(), sizes.as_ptr(), 4, &mut fmt),
            )?;

            let spec = cf_dict_new();
            let _spec_guard = CfGuard(spec.cast());
            #[cfg(target_os = "macos")]
            CFDictionarySetValue(spec, kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder, kCFBooleanTrue);

            let dst_attrs = cf_dict_new();
            let _dst_guard = CfGuard(dst_attrs.cast());
            let pix_fmt = cf_number_i32(K_CV_PIXEL_FORMAT_NV12 as i32);
            let _pix_guard = CfGuard(pix_fmt.cast());
            CFDictionarySetValue(dst_attrs, kCVPixelBufferPixelFormatTypeKey, pix_fmt.cast());

            let cb = VTDecompressionOutputCallbackRecord {
                decompression_output_callback: decode_callback,
                decompression_output_ref_con: (&*self.output as *const DecodeOutput).cast_mut().cast(),
            };
            let mut session: VTDecompressionSessionRef = ptr::null_mut();
            let status = VTDecompressionSessionCreate(ptr::null(), fmt, spec.cast(), dst_attrs.cast(), &cb, &mut session);
            if status != 0 {
                CFRelease(fmt.cast());
                return check("create decoder", status);
            }
            let _ = set_bool_prop(session, kVTDecompressionPropertyKey_RealTime, true);
            self.hardware = read_bool_prop(session, kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder);
            self.format_desc = fmt;
            self.session = session;
            self.sps = sps.to_vec();
            self.pps = pps.to_vec();
            tracing::info!("VideoToolbox H.264 decoder ready (hardware={})", self.hardware);
            Ok(())
        }
    }
}

impl VideoDecoder for VtH264Decoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn backend_name(&self) -> &'static str {
        "VideoToolbox"
    }

    fn is_hardware(&self) -> bool {
        self.hardware
    }

    fn decode(&mut self, frame: &[u8]) -> Result<Option<Frame>> {
        let nals = h264::split_annex_b(frame);
        let mut new_sps: Option<&[u8]> = None;
        let mut new_pps: Option<&[u8]> = None;
        let mut slice_nals: Vec<&[u8]> = Vec::with_capacity(nals.len());

        for nal in nals {
            match h264::nal_type(nal) {
                Some(NAL_SPS) => new_sps = Some(nal),
                Some(NAL_PPS) => new_pps = Some(nal),
                Some(NAL_AUD) | None => {}
                Some(_) => slice_nals.push(nal),
            }
        }

        if let Some(sps) = new_sps {
            let pps = new_pps.map(<[u8]>::to_vec).unwrap_or_else(|| self.pps.clone());
            if !pps.is_empty() && (self.session.is_null() || sps != self.sps.as_slice() || pps != self.pps) {
                self.rebuild_session(sps, &pps)?;
            } else {
                self.sps = sps.to_vec();
            }
        } else if let Some(pps) = new_pps {
            if !self.sps.is_empty() && (self.session.is_null() || pps != self.pps.as_slice()) {
                let sps = self.sps.clone();
                self.rebuild_session(&sps, pps)?;
            } else {
                self.pps = pps.to_vec();
            }
        }

        if self.session.is_null() || slice_nals.is_empty() {
            return Ok(None);
        }

        let avcc = h264::nals_to_avcc(&slice_nals);
        if let Ok(mut guard) = self.output.frame.lock() {
            *guard = None;
        }

        unsafe {
            let mut block_buf: CMBlockBufferRef = ptr::null_mut();
            check(
                "create block buffer",
                CMBlockBufferCreateWithMemoryBlock(
                    ptr::null(),
                    ptr::null_mut(),
                    avcc.len(),
                    ptr::null(),
                    ptr::null(),
                    0,
                    avcc.len(),
                    0,
                    &mut block_buf,
                ),
            )?;
            let _block_guard = CfGuard(block_buf.cast());
            check(
                "copy NALs to block buffer",
                CMBlockBufferReplaceDataBytes(avcc.as_ptr().cast(), block_buf, 0, avcc.len()),
            )?;

            let timing = CMSampleTimingInfo {
                duration: K_CM_TIME_INVALID,
                presentation_time_stamp: K_CM_TIME_INVALID,
                decode_time_stamp: K_CM_TIME_INVALID,
            };
            let sample_size = avcc.len();
            let mut sample_buf: CMSampleBufferRef = ptr::null_mut();
            check(
                "create sample buffer",
                CMSampleBufferCreateReady(
                    ptr::null(),
                    block_buf,
                    self.format_desc,
                    1,
                    1,
                    &timing,
                    1,
                    &sample_size,
                    &mut sample_buf,
                ),
            )?;
            let _sample_guard = CfGuard(sample_buf.cast());

            check(
                "decode frame",
                VTDecompressionSessionDecodeFrame(self.session, sample_buf, 0, ptr::null_mut(), ptr::null_mut()),
            )?;
            let _ = VTDecompressionSessionWaitForAsynchronousFrames(self.session);
        }

        let decoded = self.output.frame.lock().ok().and_then(|mut g| g.take());
        Ok(decoded)
    }
}

impl Drop for VtH264Decoder {
    fn drop(&mut self) {
        self.destroy_session();
    }
}
