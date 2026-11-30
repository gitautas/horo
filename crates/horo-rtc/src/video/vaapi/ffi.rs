//! The slice of libva that horo uses, loaded at runtime with `libloading`
//! (so a machine without libva still runs, on software VP8), and the
//! parameter structures as libva 2.x lays them out. The sizes are checked
//! against the C headers in the tests below.

#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::{
    ffi::{CStr, c_char, c_int, c_uint, c_void},
    fs::OpenOptions,
    os::fd::{AsRawFd, OwnedFd},
    sync::OnceLock,
};

use crate::video::{Frame, VideoError};

pub type VADisplay = *mut c_void;
pub type VAStatus = i32;
pub type VAProfile = i32;
pub type VAEntrypoint = i32;
pub type VAConfigID = u32;
pub type VAContextID = u32;
pub type VASurfaceID = u32;
pub type VABufferID = u32;
pub type VAImageID = u32;

pub const VA_STATUS_SUCCESS: VAStatus = 0;
pub const VA_INVALID_ID: u32 = 0xffff_ffff;

pub const VA_PROFILE_H264_MAIN: VAProfile = 6;
pub const VA_PROFILE_H264_HIGH: VAProfile = 7;
pub const VA_PROFILE_H264_CONSTRAINED_BASELINE: VAProfile = 13;
pub const VA_PROFILE_VP8: VAProfile = 14;

pub const VA_ENTRYPOINT_VLD: VAEntrypoint = 1;
pub const VA_ENTRYPOINT_ENC_SLICE: VAEntrypoint = 6;
pub const VA_ENTRYPOINT_ENC_SLICE_LP: VAEntrypoint = 8;

pub const VA_CONFIG_ATTRIB_RT_FORMAT: u32 = 0;
pub const VA_CONFIG_ATTRIB_RATE_CONTROL: u32 = 5;
pub const VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS: u32 = 10;
pub const VA_ATTRIB_NOT_SUPPORTED: u32 = 0x8000_0000;

pub const VA_RT_FORMAT_YUV420: u32 = 1;
pub const VA_RC_CBR: u32 = 2;
pub const VA_RC_VBR: u32 = 4;
pub const VA_RC_CQP: u32 = 16;

pub const VA_ENC_PACKED_HEADER_SEQUENCE: u32 = 1;
pub const VA_ENC_PACKED_HEADER_PICTURE: u32 = 2;
pub const VA_ENC_PACKED_HEADER_TYPE_SEQUENCE: u32 = 1;
pub const VA_ENC_PACKED_HEADER_TYPE_PICTURE: u32 = 2;

pub const VA_PICTURE_PARAMETER_BUFFER: u32 = 0;
pub const VA_IQ_MATRIX_BUFFER: u32 = 1;
pub const VA_SLICE_PARAMETER_BUFFER: u32 = 4;
pub const VA_SLICE_DATA_BUFFER: u32 = 5;
pub const VA_PROBABILITY_BUFFER: u32 = 13;
pub const VA_ENC_CODED_BUFFER: u32 = 21;
pub const VA_ENC_SEQUENCE_PARAMETER_BUFFER: u32 = 22;
pub const VA_ENC_PICTURE_PARAMETER_BUFFER: u32 = 23;
pub const VA_ENC_SLICE_PARAMETER_BUFFER: u32 = 24;
pub const VA_ENC_PACKED_HEADER_PARAMETER_BUFFER: u32 = 25;
pub const VA_ENC_PACKED_HEADER_DATA_BUFFER: u32 = 26;
pub const VA_ENC_MISC_PARAMETER_BUFFER: u32 = 27;

pub const VA_ENC_MISC_FRAME_RATE: u32 = 0;
pub const VA_ENC_MISC_RATE_CONTROL: u32 = 1;
pub const VA_ENC_MISC_HRD: u32 = 5;

pub const VA_PICTURE_H264_INVALID: u32 = 1;
pub const VA_PICTURE_H264_SHORT_TERM_REFERENCE: u32 = 8;
pub const VA_PICTURE_H264_LONG_TERM_REFERENCE: u32 = 16;

pub const VA_FOURCC_NV12: u32 = u32::from_le_bytes(*b"NV12");
pub const VA_PROGRESSIVE: c_int = 1;
pub const VA_SLICE_DATA_FLAG_ALL: u32 = 0;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VAConfigAttrib {
    pub type_: u32,
    pub value: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VAPictureH264 {
    pub picture_id: VASurfaceID,
    pub frame_idx: u32,
    pub flags: u32,
    pub TopFieldOrderCnt: i32,
    pub BottomFieldOrderCnt: i32,
    pub va_reserved: [u32; 4],
}

impl VAPictureH264 {
    pub const INVALID: VAPictureH264 =
        VAPictureH264 { picture_id: VA_INVALID_ID, frame_idx: 0, flags: VA_PICTURE_H264_INVALID, TopFieldOrderCnt: 0, BottomFieldOrderCnt: 0, va_reserved: [0; 4] };
}

// --- Decoding -------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAPictureParameterBufferH264 {
    pub CurrPic: VAPictureH264,
    pub ReferenceFrames: [VAPictureH264; 16],
    pub picture_width_in_mbs_minus1: u16,
    pub picture_height_in_mbs_minus1: u16,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub num_ref_frames: u8,
    /// Bits: chroma_format_idc 0-1, residual_colour_transform 2, gaps_in_frame_num 3,
    /// frame_mbs_only 4, mb_adaptive_frame_field 5, direct_8x8_inference 6,
    /// MinLumaBiPredSize8x8 7, log2_max_frame_num_minus4 8-11, pic_order_cnt_type 12-13,
    /// log2_max_pic_order_cnt_lsb_minus4 14-17, delta_pic_order_always_zero 18.
    pub seq_fields: u32,
    pub num_slice_groups_minus1: u8,
    pub slice_group_map_type: u8,
    pub slice_group_change_rate_minus1: u16,
    pub pic_init_qp_minus26: i8,
    pub pic_init_qs_minus26: i8,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    /// Bits: entropy_coding_mode 0, weighted_pred 1, weighted_bipred_idc 2-3,
    /// transform_8x8_mode 4, field_pic 5, constrained_intra_pred 6,
    /// pic_order_present 7, deblocking_filter_control_present 8,
    /// redundant_pic_cnt_present 9, reference_pic 10.
    pub pic_fields: u32,
    pub frame_num: u16,
    pub va_reserved: [u32; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAIQMatrixBufferH264 {
    pub ScalingList4x4: [[u8; 16]; 6],
    pub ScalingList8x8: [[u8; 64]; 2],
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VASliceParameterBufferH264 {
    pub slice_data_size: u32,
    pub slice_data_offset: u32,
    pub slice_data_flag: u32,
    pub slice_data_bit_offset: u16,
    pub first_mb_in_slice: u16,
    pub slice_type: u8,
    pub direct_spatial_mv_pred_flag: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub cabac_init_idc: u8,
    pub slice_qp_delta: i8,
    pub disable_deblocking_filter_idc: u8,
    pub slice_alpha_c0_offset_div2: i8,
    pub slice_beta_offset_div2: i8,
    pub RefPicList0: [VAPictureH264; 32],
    pub RefPicList1: [VAPictureH264; 32],
    pub luma_log2_weight_denom: u8,
    pub chroma_log2_weight_denom: u8,
    pub luma_weight_l0_flag: u8,
    pub luma_weight_l0: [i16; 32],
    pub luma_offset_l0: [i16; 32],
    pub chroma_weight_l0_flag: u8,
    pub chroma_weight_l0: [[i16; 2]; 32],
    pub chroma_offset_l0: [[i16; 2]; 32],
    pub luma_weight_l1_flag: u8,
    pub luma_weight_l1: [i16; 32],
    pub luma_offset_l1: [i16; 32],
    pub chroma_weight_l1_flag: u8,
    pub chroma_weight_l1: [[i16; 2]; 32],
    pub chroma_offset_l1: [[i16; 2]; 32],
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAPictureParameterBufferVP8 {
    pub frame_width: u32,
    pub frame_height: u32,
    pub last_ref_frame: VASurfaceID,
    pub golden_ref_frame: VASurfaceID,
    pub alt_ref_frame: VASurfaceID,
    pub out_of_loop_frame: VASurfaceID,
    /// Bits: key_frame (0 = key) 0, version 1-3, segmentation_enabled 4,
    /// update_mb_segmentation_map 5, update_segment_feature_data 6, filter_type 7,
    /// sharpness_level 8-10, loop_filter_adj_enable 11, mode_ref_lf_delta_update 12,
    /// sign_bias_golden 13, sign_bias_alternate 14, mb_no_coeff_skip 15,
    /// loop_filter_disable 16.
    pub pic_fields: u32,
    pub mb_segment_tree_probs: [u8; 3],
    pub loop_filter_level: [u8; 4],
    pub loop_filter_deltas_ref_frame: [i8; 4],
    pub loop_filter_deltas_mode: [i8; 4],
    pub prob_skip_false: u8,
    pub prob_intra: u8,
    pub prob_last: u8,
    pub prob_gf: u8,
    pub y_mode_probs: [u8; 4],
    pub uv_mode_probs: [u8; 3],
    pub mv_probs: [[u8; 19]; 2],
    /// The first partition's bool decoder after the frame header: range, value, count.
    pub bool_coder_ctx: [u8; 3],
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VASliceParameterBufferVP8 {
    pub slice_data_size: u32,
    pub slice_data_offset: u32,
    pub slice_data_flag: u32,
    pub macroblock_offset: u32,
    pub num_of_partitions: u8,
    pub partition_size: [u32; 9],
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAProbabilityDataBufferVP8 {
    pub dct_coeff_probs: [[[[u8; 11]; 3]; 8]; 4],
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAIQMatrixBufferVP8 {
    pub quantization_index: [[u16; 6]; 4],
    pub va_reserved: [u32; 4],
}

// --- Encoding -------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncSequenceParameterBufferH264 {
    pub seq_parameter_set_id: u8,
    pub level_idc: u8,
    pub intra_period: u32,
    pub intra_idr_period: u32,
    pub ip_period: u32,
    pub bits_per_second: u32,
    pub max_num_ref_frames: u32,
    pub picture_width_in_mbs: u16,
    pub picture_height_in_mbs: u16,
    /// Bits: chroma_format_idc 0-1, frame_mbs_only 2, mb_adaptive_frame_field 3,
    /// seq_scaling_matrix_present 4, direct_8x8_inference 5, log2_max_frame_num_minus4 6-9,
    /// pic_order_cnt_type 10-11, log2_max_pic_order_cnt_lsb_minus4 12-15,
    /// delta_pic_order_always_zero 16.
    pub seq_fields: u32,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub num_ref_frames_in_pic_order_cnt_cycle: u8,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom_field: i32,
    pub offset_for_ref_frame: [i32; 256],
    pub frame_cropping_flag: u8,
    pub frame_crop_left_offset: u32,
    pub frame_crop_right_offset: u32,
    pub frame_crop_top_offset: u32,
    pub frame_crop_bottom_offset: u32,
    pub vui_parameters_present_flag: u8,
    /// Bits: aspect_ratio_info_present 0, timing_info_present 1, bitstream_restriction 2,
    /// log2_max_mv_length_horizontal 3-7, log2_max_mv_length_vertical 8-12,
    /// fixed_frame_rate 13, low_delay_hrd 14, motion_vectors_over_pic_boundaries 15.
    pub vui_fields: u32,
    pub aspect_ratio_idc: u8,
    pub sar_width: u32,
    pub sar_height: u32,
    pub num_units_in_tick: u32,
    pub time_scale: u32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncPictureParameterBufferH264 {
    pub CurrPic: VAPictureH264,
    pub ReferenceFrames: [VAPictureH264; 16],
    pub coded_buf: VABufferID,
    pub pic_parameter_set_id: u8,
    pub seq_parameter_set_id: u8,
    pub last_picture: u8,
    pub frame_num: u16,
    pub pic_init_qp: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    /// Bits: idr_pic 0, reference_pic 1-2, entropy_coding_mode 3, weighted_pred 4,
    /// weighted_bipred_idc 5-6, constrained_intra_pred 7, transform_8x8_mode 8,
    /// deblocking_filter_control_present 9, redundant_pic_cnt_present 10,
    /// pic_order_present 11, pic_scaling_matrix_present 12.
    pub pic_fields: u32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VAEncSliceParameterBufferH264 {
    pub macroblock_address: u32,
    pub num_macroblocks: u32,
    pub macroblock_info: VABufferID,
    pub slice_type: u8,
    pub pic_parameter_set_id: u8,
    pub idr_pic_id: u16,
    pub pic_order_cnt_lsb: u16,
    pub delta_pic_order_cnt_bottom: i32,
    pub delta_pic_order_cnt: [i32; 2],
    pub direct_spatial_mv_pred_flag: u8,
    pub num_ref_idx_active_override_flag: u8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub RefPicList0: [VAPictureH264; 32],
    pub RefPicList1: [VAPictureH264; 32],
    pub luma_log2_weight_denom: u8,
    pub chroma_log2_weight_denom: u8,
    pub luma_weight_l0_flag: u8,
    pub luma_weight_l0: [i16; 32],
    pub luma_offset_l0: [i16; 32],
    pub chroma_weight_l0_flag: u8,
    pub chroma_weight_l0: [[i16; 2]; 32],
    pub chroma_offset_l0: [[i16; 2]; 32],
    pub luma_weight_l1_flag: u8,
    pub luma_weight_l1: [i16; 32],
    pub luma_offset_l1: [i16; 32],
    pub chroma_weight_l1_flag: u8,
    pub chroma_weight_l1: [[i16; 2]; 32],
    pub chroma_offset_l1: [[i16; 2]; 32],
    pub cabac_init_idc: u8,
    pub slice_qp_delta: i8,
    pub disable_deblocking_filter_idc: u8,
    pub slice_alpha_c0_offset_div2: i8,
    pub slice_beta_offset_div2: i8,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VAEncMiscParameterRateControl {
    pub bits_per_second: u32,
    pub target_percentage: u32,
    pub window_size: u32,
    pub initial_qp: u32,
    pub min_qp: u32,
    pub basic_unit_size: u32,
    /// Bits: reset 0, disable_frame_skip 1, disable_bit_stuffing 2, ...
    pub rc_flags: u32,
    pub ICQ_quality_factor: u32,
    pub max_qp: u32,
    pub quality_factor: u32,
    pub target_frame_size: u32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VAEncMiscParameterFrameRate {
    pub framerate: u32,
    pub framerate_flags: u32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VAEncMiscParameterHRD {
    pub initial_buffer_fullness: u32,
    pub buffer_size: u32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VAEncPackedHeaderParameterBuffer {
    pub type_: u32,
    pub bit_length: u32,
    pub has_emulation_bytes: u8,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
pub struct VACodedBufferSegment {
    pub size: u32,
    pub bit_offset: u32,
    pub status: u32,
    pub reserved: u32,
    pub buf: *mut c_void,
    pub next: *mut c_void,
    pub va_reserved: [u32; 4],
}

// --- Images ---------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VAImageFormat {
    pub fourcc: u32,
    pub byte_order: u32,
    pub bits_per_pixel: u32,
    pub depth: u32,
    pub red_mask: u32,
    pub green_mask: u32,
    pub blue_mask: u32,
    pub alpha_mask: u32,
    pub va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VAImage {
    pub image_id: VAImageID,
    pub format: VAImageFormat,
    pub buf: VABufferID,
    pub width: u16,
    pub height: u16,
    pub data_size: u32,
    pub num_planes: u32,
    pub pitches: [u32; 3],
    pub offsets: [u32; 3],
    pub num_palette_entries: i32,
    pub entry_bytes: i32,
    pub component_order: [i8; 4],
    pub va_reserved: [u32; 4],
}

/// All-zero value of a plain-data parameter structure.
pub fn zeroed<T: Copy>() -> T {
    // SAFETY: only used for the `repr(C)` parameter structs above, made of
    // integers and arrays of integers, for which all-zero is valid.
    unsafe { std::mem::zeroed() }
}

// --- The library ----------------------------------------------------------

type InfoCallback = Option<unsafe extern "C" fn(*mut c_void, *const c_char)>;

/// libva's entry points, resolved once.
pub struct Va {
    _libva: libloading::Library,
    _libva_drm: libloading::Library,
    pub vaGetDisplayDRM: unsafe extern "C" fn(c_int) -> VADisplay,
    pub vaInitialize: unsafe extern "C" fn(VADisplay, *mut c_int, *mut c_int) -> VAStatus,
    pub vaTerminate: unsafe extern "C" fn(VADisplay) -> VAStatus,
    pub vaErrorStr: unsafe extern "C" fn(VAStatus) -> *const c_char,
    pub vaSetInfoCallback: Option<unsafe extern "C" fn(VADisplay, InfoCallback, *mut c_void) -> InfoCallback>,
    pub vaQueryVendorString: unsafe extern "C" fn(VADisplay) -> *const c_char,
    pub vaMaxNumEntrypoints: unsafe extern "C" fn(VADisplay) -> c_int,
    pub vaQueryConfigEntrypoints: unsafe extern "C" fn(VADisplay, VAProfile, *mut VAEntrypoint, *mut c_int) -> VAStatus,
    pub vaGetConfigAttributes: unsafe extern "C" fn(VADisplay, VAProfile, VAEntrypoint, *mut VAConfigAttrib, c_int) -> VAStatus,
    pub vaCreateConfig: unsafe extern "C" fn(VADisplay, VAProfile, VAEntrypoint, *mut VAConfigAttrib, c_int, *mut VAConfigID) -> VAStatus,
    pub vaDestroyConfig: unsafe extern "C" fn(VADisplay, VAConfigID) -> VAStatus,
    pub vaCreateSurfaces: unsafe extern "C" fn(VADisplay, c_uint, c_uint, c_uint, *mut VASurfaceID, c_uint, *mut c_void, c_uint) -> VAStatus,
    pub vaDestroySurfaces: unsafe extern "C" fn(VADisplay, *mut VASurfaceID, c_int) -> VAStatus,
    pub vaCreateContext: unsafe extern "C" fn(VADisplay, VAConfigID, c_int, c_int, c_int, *mut VASurfaceID, c_int, *mut VAContextID) -> VAStatus,
    pub vaDestroyContext: unsafe extern "C" fn(VADisplay, VAContextID) -> VAStatus,
    pub vaCreateBuffer: unsafe extern "C" fn(VADisplay, VAContextID, u32, c_uint, c_uint, *mut c_void, *mut VABufferID) -> VAStatus,
    pub vaDestroyBuffer: unsafe extern "C" fn(VADisplay, VABufferID) -> VAStatus,
    pub vaMapBuffer: unsafe extern "C" fn(VADisplay, VABufferID, *mut *mut c_void) -> VAStatus,
    pub vaUnmapBuffer: unsafe extern "C" fn(VADisplay, VABufferID) -> VAStatus,
    pub vaBeginPicture: unsafe extern "C" fn(VADisplay, VAContextID, VASurfaceID) -> VAStatus,
    pub vaRenderPicture: unsafe extern "C" fn(VADisplay, VAContextID, *mut VABufferID, c_int) -> VAStatus,
    pub vaEndPicture: unsafe extern "C" fn(VADisplay, VAContextID) -> VAStatus,
    pub vaSyncSurface: unsafe extern "C" fn(VADisplay, VASurfaceID) -> VAStatus,
    pub vaDeriveImage: unsafe extern "C" fn(VADisplay, VASurfaceID, *mut VAImage) -> VAStatus,
    pub vaCreateImage: unsafe extern "C" fn(VADisplay, *mut VAImageFormat, c_int, c_int, *mut VAImage) -> VAStatus,
    pub vaDestroyImage: unsafe extern "C" fn(VADisplay, VAImageID) -> VAStatus,
    pub vaPutImage: unsafe extern "C" fn(VADisplay, VASurfaceID, VAImageID, c_int, c_int, c_uint, c_uint, c_int, c_int, c_uint, c_uint) -> VAStatus,
    pub vaGetImage: unsafe extern "C" fn(VADisplay, VASurfaceID, c_int, c_int, c_uint, c_uint, VAImageID) -> VAStatus,
}

impl Va {
    fn load() -> Result<Va, String> {
        unsafe {
            let libva = libloading::Library::new("libva.so.2").map_err(|e| e.to_string())?;
            let libva_drm = libloading::Library::new("libva-drm.so.2").map_err(|e| e.to_string())?;
            macro_rules! sym {
                ($lib:expr, $name:literal) => {
                    *$lib.get(concat!($name, "\0").as_bytes()).map_err(|e| format!("{}: {e}", $name))?
                };
            }
            Ok(Va {
                vaGetDisplayDRM: sym!(libva_drm, "vaGetDisplayDRM"),
                vaInitialize: sym!(libva, "vaInitialize"),
                vaTerminate: sym!(libva, "vaTerminate"),
                vaErrorStr: sym!(libva, "vaErrorStr"),
                vaSetInfoCallback: libva.get(b"vaSetInfoCallback\0").ok().map(|s| *s),
                vaQueryVendorString: sym!(libva, "vaQueryVendorString"),
                vaMaxNumEntrypoints: sym!(libva, "vaMaxNumEntrypoints"),
                vaQueryConfigEntrypoints: sym!(libva, "vaQueryConfigEntrypoints"),
                vaGetConfigAttributes: sym!(libva, "vaGetConfigAttributes"),
                vaCreateConfig: sym!(libva, "vaCreateConfig"),
                vaDestroyConfig: sym!(libva, "vaDestroyConfig"),
                vaCreateSurfaces: sym!(libva, "vaCreateSurfaces"),
                vaDestroySurfaces: sym!(libva, "vaDestroySurfaces"),
                vaCreateContext: sym!(libva, "vaCreateContext"),
                vaDestroyContext: sym!(libva, "vaDestroyContext"),
                vaCreateBuffer: sym!(libva, "vaCreateBuffer"),
                vaDestroyBuffer: sym!(libva, "vaDestroyBuffer"),
                vaMapBuffer: sym!(libva, "vaMapBuffer"),
                vaUnmapBuffer: sym!(libva, "vaUnmapBuffer"),
                vaBeginPicture: sym!(libva, "vaBeginPicture"),
                vaRenderPicture: sym!(libva, "vaRenderPicture"),
                vaEndPicture: sym!(libva, "vaEndPicture"),
                vaSyncSurface: sym!(libva, "vaSyncSurface"),
                vaDeriveImage: sym!(libva, "vaDeriveImage"),
                vaCreateImage: sym!(libva, "vaCreateImage"),
                vaDestroyImage: sym!(libva, "vaDestroyImage"),
                vaPutImage: sym!(libva, "vaPutImage"),
                vaGetImage: sym!(libva, "vaGetImage"),
                _libva: libva,
                _libva_drm: libva_drm,
            })
        }
    }

    /// libva, loaded the first time it's asked for.
    pub fn get() -> Result<&'static Va, String> {
        static VA: OnceLock<Result<Va, String>> = OnceLock::new();
        VA.get_or_init(Va::load).as_ref().map_err(Clone::clone)
    }

    pub fn error(&self, status: VAStatus) -> String {
        let text = unsafe { (self.vaErrorStr)(status) };
        if text.is_null() {
            format!("VA status {status}")
        } else {
            unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned()
        }
    }
}

/// One VA display on one DRM render node, terminated on drop.
pub struct Device {
    pub va: &'static Va,
    pub dpy: VADisplay,
    pub path: String,
    pub vendor: String,
    pub version: (i32, i32),
    _fd: OwnedFd,
}

// SAFETY: a display is used from one thread at a time (each encoder and
// decoder opens its own, and is moved, never shared).
unsafe impl Send for Device {}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe { (self.va.vaTerminate)(self.dpy) };
    }
}

/// The render nodes to try, in order: `HORO_VAAPI_DEVICE` alone if set.
fn render_nodes() -> Vec<String> {
    match std::env::var("HORO_VAAPI_DEVICE") {
        Ok(path) if !path.is_empty() => vec![path],
        _ => (128..136).map(|i| format!("/dev/dri/renderD{i}")).collect(),
    }
}

impl Device {
    fn open_path(va: &'static Va, path: &str) -> Option<Device> {
        let file = OpenOptions::new().read(true).write(true).open(path).ok()?;
        let fd: OwnedFd = file.into();
        unsafe {
            let dpy = (va.vaGetDisplayDRM)(fd.as_raw_fd());
            if dpy.is_null() {
                return None;
            }
            // libva prints "libva info: ..." for every display; keep stderr quiet.
            if let Some(set_info) = va.vaSetInfoCallback {
                set_info(dpy, None, std::ptr::null_mut());
            }
            let (mut major, mut minor) = (0, 0);
            if (va.vaInitialize)(dpy, &mut major, &mut minor) != VA_STATUS_SUCCESS {
                (va.vaTerminate)(dpy);
                return None;
            }
            let vendor = (va.vaQueryVendorString)(dpy);
            let vendor = if vendor.is_null() { String::new() } else { CStr::from_ptr(vendor).to_string_lossy().into_owned() };
            Some(Device { va, dpy, path: path.to_owned(), vendor, version: (major, minor), _fd: fd })
        }
    }

    /// The first render node whose driver passes `wanted`.
    pub fn open(wanted: impl Fn(&Device) -> bool) -> Result<Device, String> {
        let va = Va::get()?;
        render_nodes()
            .iter()
            .filter_map(|path| Device::open_path(va, path))
            .find(|device| wanted(device))
            .ok_or_else(|| "no VA-API device with that capability".to_owned())
    }

    /// Every render node that opens, for logging what's there.
    pub fn all() -> Vec<Device> {
        let Ok(va) = Va::get() else { return Vec::new() };
        render_nodes().iter().filter_map(|path| Device::open_path(va, path)).collect()
    }

    pub fn entrypoints(&self, profile: VAProfile) -> Vec<VAEntrypoint> {
        unsafe {
            let max = (self.va.vaMaxNumEntrypoints)(self.dpy).max(1) as usize;
            let mut list = vec![0; max];
            let mut count = 0;
            if (self.va.vaQueryConfigEntrypoints)(self.dpy, profile, list.as_mut_ptr(), &mut count) != VA_STATUS_SUCCESS {
                return Vec::new();
            }
            list.truncate((count.max(0) as usize).min(max));
            list
        }
    }

    pub fn supports(&self, profile: VAProfile, entrypoint: VAEntrypoint) -> bool {
        self.entrypoints(profile).contains(&entrypoint)
    }

    /// The value of one config attribute (`VA_ATTRIB_NOT_SUPPORTED` if not).
    pub fn attribute(&self, profile: VAProfile, entrypoint: VAEntrypoint, type_: u32) -> u32 {
        let mut attrib = VAConfigAttrib { type_, value: VA_ATTRIB_NOT_SUPPORTED };
        let status = unsafe { (self.va.vaGetConfigAttributes)(self.dpy, profile, entrypoint, &mut attrib, 1) };
        if status == VA_STATUS_SUCCESS { attrib.value } else { VA_ATTRIB_NOT_SUPPORTED }
    }

    pub fn check(&self, status: VAStatus, codec: &'static str, action: &'static str) -> Result<(), VideoError> {
        if status == VA_STATUS_SUCCESS { Ok(()) } else { Err(VideoError::new(codec, action, self.va.error(status))) }
    }

    pub fn create_config(&self, profile: VAProfile, entrypoint: VAEntrypoint, attribs: &mut [VAConfigAttrib], codec: &'static str) -> Result<VAConfigID, VideoError> {
        let mut config = VA_INVALID_ID;
        let status = unsafe { (self.va.vaCreateConfig)(self.dpy, profile, entrypoint, attribs.as_mut_ptr(), attribs.len() as c_int, &mut config) };
        self.check(status, codec, "vaCreateConfig")?;
        Ok(config)
    }

    pub fn create_surfaces(&self, width: u32, height: u32, count: usize, codec: &'static str) -> Result<Vec<VASurfaceID>, VideoError> {
        let mut surfaces = vec![VA_INVALID_ID; count];
        let status = unsafe {
            (self.va.vaCreateSurfaces)(self.dpy, VA_RT_FORMAT_YUV420, width, height, surfaces.as_mut_ptr(), count as c_uint, std::ptr::null_mut(), 0)
        };
        self.check(status, codec, "vaCreateSurfaces")?;
        Ok(surfaces)
    }

    pub fn create_context(&self, config: VAConfigID, width: u32, height: u32, targets: &mut [VASurfaceID], codec: &'static str) -> Result<VAContextID, VideoError> {
        let mut context = VA_INVALID_ID;
        let status = unsafe {
            (self.va.vaCreateContext)(self.dpy, config, width as c_int, height as c_int, VA_PROGRESSIVE, targets.as_mut_ptr(), targets.len() as c_int, &mut context)
        };
        self.check(status, codec, "vaCreateContext")?;
        Ok(context)
    }

    /// A parameter buffer holding `data`'s bytes.
    pub fn buffer_bytes(&self, context: VAContextID, type_: u32, data: &[u8], codec: &'static str) -> Result<VABufferID, VideoError> {
        let mut id = VA_INVALID_ID;
        let status = unsafe { (self.va.vaCreateBuffer)(self.dpy, context, type_, data.len() as c_uint, 1, data.as_ptr() as *mut c_void, &mut id) };
        self.check(status, codec, "vaCreateBuffer")?;
        Ok(id)
    }

    /// A parameter buffer holding one `T`.
    pub fn buffer<T: Copy>(&self, context: VAContextID, type_: u32, value: &T, codec: &'static str) -> Result<VABufferID, VideoError> {
        // SAFETY: `T` is one of the plain `repr(C)` parameter structs.
        let bytes = unsafe { std::slice::from_raw_parts(value as *const T as *const u8, std::mem::size_of::<T>()) };
        self.buffer_bytes(context, type_, bytes, codec)
    }

    /// A misc parameter buffer: the type, then the parameters.
    pub fn misc_buffer<T: Copy>(&self, context: VAContextID, misc_type: u32, value: &T, codec: &'static str) -> Result<VABufferID, VideoError> {
        let mut bytes = misc_type.to_ne_bytes().to_vec();
        // SAFETY: as above.
        bytes.extend_from_slice(unsafe { std::slice::from_raw_parts(value as *const T as *const u8, std::mem::size_of::<T>()) });
        self.buffer_bytes(context, VA_ENC_MISC_PARAMETER_BUFFER, &bytes, codec)
    }

    pub fn destroy_buffers(&self, buffers: &[VABufferID]) {
        for &buffer in buffers {
            unsafe { (self.va.vaDestroyBuffer)(self.dpy, buffer) };
        }
    }

    /// Submit one picture: `buffers` rendered in order onto `target`. The
    /// buffers are destroyed afterwards whatever happens.
    pub fn render(&self, context: VAContextID, target: VASurfaceID, buffers: &mut [VABufferID], codec: &'static str) -> Result<(), VideoError> {
        let result = unsafe {
            self.check((self.va.vaBeginPicture)(self.dpy, context, target), codec, "vaBeginPicture").and_then(|()| {
                let rendered = self.check((self.va.vaRenderPicture)(self.dpy, context, buffers.as_mut_ptr(), buffers.len() as c_int), codec, "vaRenderPicture");
                // End the picture even if rendering failed, so the context isn't left mid-picture.
                let ended = self.check((self.va.vaEndPicture)(self.dpy, context), codec, "vaEndPicture");
                rendered.and(ended)
            })
        };
        self.destroy_buffers(buffers);
        result
    }

    pub fn sync(&self, surface: VASurfaceID, codec: &'static str) -> Result<(), VideoError> {
        self.check(unsafe { (self.va.vaSyncSurface)(self.dpy, surface) }, codec, "vaSyncSurface")
    }

    /// Copy `frame` into an NV12 surface (of at least the frame's size),
    /// repeating the last row and column into any padding.
    pub fn upload(&self, surface: VASurfaceID, surface_size: (u32, u32), frame: &Frame, codec: &'static str) -> Result<(), VideoError> {
        self.with_image(surface, surface_size, true, codec, |image, data| {
            let (y_stride, uv_stride) = (image.pitches[0] as usize, image.pitches[1] as usize);
            let (pad_w, pad_h) = (image.width as usize, image.height as usize);
            let (y_off, uv_off) = (image.offsets[0] as usize, image.offsets[1] as usize);
            let (w, h) = (frame.width as usize, frame.height as usize);
            let (y_plane, uv_plane) = data.split_at_mut(uv_off);
            let y_plane = &mut y_plane[y_off..];
            frame.copy_to_nv12(y_plane, y_stride, uv_plane, uv_stride);
            // Pad right, then down, so prediction at the edges sees the picture.
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            let (pad_cw, pad_ch) = (pad_w.div_ceil(2), pad_h.div_ceil(2));
            if pad_w > w {
                for row in 0..h {
                    let line = &mut y_plane[row * y_stride..row * y_stride + pad_w];
                    let last = line[w - 1];
                    line[w..].fill(last);
                }
                for row in 0..ch {
                    let line = &mut uv_plane[row * uv_stride..row * uv_stride + pad_cw * 2];
                    let (u, v) = (line[cw * 2 - 2], line[cw * 2 - 1]);
                    for pair in line[cw * 2..].as_chunks_mut::<2>().0 {
                        pair[0] = u;
                        pair[1] = v;
                    }
                }
            }
            for row in h..pad_h {
                y_plane.copy_within((h - 1) * y_stride..(h - 1) * y_stride + pad_w, row * y_stride);
            }
            for row in ch..pad_ch {
                uv_plane.copy_within((ch - 1) * uv_stride..(ch - 1) * uv_stride + pad_cw * 2, row * uv_stride);
            }
        })
    }

    /// Read `width × height` from `(left, top)` of an NV12 surface.
    #[allow(clippy::too_many_arguments)]
    pub fn download(&self, surface: VASurfaceID, surface_size: (u32, u32), left: u32, top: u32, width: u32, height: u32, codec: &'static str) -> Result<Frame, VideoError> {
        let mut out = None;
        self.with_image(surface, surface_size, false, codec, |image, data| {
            let (y_stride, uv_stride) = (image.pitches[0] as usize, image.pitches[1] as usize);
            let y_start = image.offsets[0] as usize + top as usize * y_stride + left as usize;
            let uv_start = image.offsets[1] as usize + (top as usize / 2) * uv_stride + (left as usize / 2) * 2;
            out = Some(Frame::from_nv12(width, height, &data[y_start..], y_stride, &data[uv_start..], uv_stride));
        })?;
        out.ok_or_else(|| VideoError::new(codec, "download", "no image"))
    }

    /// Map a surface (of `size`) as an NV12 image and hand its bytes to
    /// `f`: derived (zero-copy) where the driver can, else through a
    /// separate image copied in (`write`) or out.
    fn with_image(&self, surface: VASurfaceID, size: (u32, u32), write: bool, codec: &'static str, f: impl FnOnce(&VAImage, &mut [u8])) -> Result<(), VideoError> {
        unsafe {
            let mut image: VAImage = zeroed();
            image.image_id = VA_INVALID_ID;
            let status = (self.va.vaDeriveImage)(self.dpy, surface, &mut image);
            if status == VA_STATUS_SUCCESS && image.format.fourcc == VA_FOURCC_NV12 {
                let result = self.map_image(&image, codec, f);
                (self.va.vaDestroyImage)(self.dpy, image.image_id);
                return result;
            }
            if status == VA_STATUS_SUCCESS {
                (self.va.vaDestroyImage)(self.dpy, image.image_id);
            }
            let (width, height) = size;
            let mut format = VAImageFormat { fourcc: VA_FOURCC_NV12, byte_order: 1, bits_per_pixel: 12, ..Default::default() };
            let mut image: VAImage = zeroed();
            self.check((self.va.vaCreateImage)(self.dpy, &mut format, width as c_int, height as c_int, &mut image), codec, "vaCreateImage")?;
            let result = (|| {
                if !write {
                    self.check((self.va.vaGetImage)(self.dpy, surface, 0, 0, width, height, image.image_id), codec, "vaGetImage")?;
                }
                self.map_image(&image, codec, f)?;
                if write {
                    self.check((self.va.vaPutImage)(self.dpy, surface, image.image_id, 0, 0, width, height, 0, 0, width, height), codec, "vaPutImage")?;
                }
                Ok(())
            })();
            (self.va.vaDestroyImage)(self.dpy, image.image_id);
            result
        }
    }

    fn map_image(&self, image: &VAImage, codec: &'static str, f: impl FnOnce(&VAImage, &mut [u8])) -> Result<(), VideoError> {
        unsafe {
            let mut ptr = std::ptr::null_mut();
            self.check((self.va.vaMapBuffer)(self.dpy, image.buf, &mut ptr), codec, "vaMapBuffer")?;
            let data = std::slice::from_raw_parts_mut(ptr as *mut u8, image.data_size as usize);
            f(image, data);
            (self.va.vaUnmapBuffer)(self.dpy, image.buf);
        }
        Ok(())
    }

    pub fn destroy_surfaces(&self, surfaces: &mut Vec<VASurfaceID>) {
        if surfaces.is_empty() {
            return;
        }
        unsafe { (self.va.vaDestroySurfaces)(self.dpy, surfaces.as_mut_ptr(), surfaces.len() as c_int) };
        surfaces.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    /// Sizes and offsets as libva 2.24's headers have them (printed by a C
    /// program compiled against `<va/va.h>` and `<va/va_enc_h264.h>`).
    #[test]
    fn structures_match_libva() {
        assert_eq!(size_of::<VAPictureH264>(), 36);
        assert_eq!(size_of::<VAPictureParameterBufferH264>(), 672);
        assert_eq!(offset_of!(VAPictureParameterBufferH264, seq_fields), 620);
        assert_eq!(offset_of!(VAPictureParameterBufferH264, pic_init_qp_minus26), 628);
        assert_eq!(offset_of!(VAPictureParameterBufferH264, pic_fields), 632);
        assert_eq!(offset_of!(VAPictureParameterBufferH264, frame_num), 636);
        assert_eq!(size_of::<VAIQMatrixBufferH264>(), 240);
        assert_eq!(size_of::<VASliceParameterBufferH264>(), 3128);
        assert_eq!(offset_of!(VASliceParameterBufferH264, RefPicList0), 28);
        assert_eq!(offset_of!(VASliceParameterBufferH264, luma_log2_weight_denom), 2332);
        assert_eq!(offset_of!(VASliceParameterBufferH264, luma_weight_l0), 2336);
        assert_eq!(offset_of!(VASliceParameterBufferH264, chroma_weight_l0_flag), 2464);
        assert_eq!(offset_of!(VASliceParameterBufferH264, chroma_weight_l0), 2466);
        assert_eq!(offset_of!(VASliceParameterBufferH264, luma_weight_l1_flag), 2722);
        assert_eq!(size_of::<VAEncSequenceParameterBufferH264>(), 1132);
        assert_eq!(offset_of!(VAEncSequenceParameterBufferH264, seq_fields), 28);
        assert_eq!(offset_of!(VAEncSequenceParameterBufferH264, bit_depth_luma_minus8), 32);
        assert_eq!(offset_of!(VAEncSequenceParameterBufferH264, offset_for_non_ref_pic), 36);
        assert_eq!(offset_of!(VAEncSequenceParameterBufferH264, frame_cropping_flag), 1068);
        assert_eq!(offset_of!(VAEncSequenceParameterBufferH264, vui_parameters_present_flag), 1088);
        assert_eq!(offset_of!(VAEncSequenceParameterBufferH264, time_scale), 1112);
        assert_eq!(size_of::<VAEncPictureParameterBufferH264>(), 648);
        assert_eq!(offset_of!(VAEncPictureParameterBufferH264, coded_buf), 612);
        assert_eq!(offset_of!(VAEncPictureParameterBufferH264, frame_num), 620);
        assert_eq!(offset_of!(VAEncPictureParameterBufferH264, pic_fields), 628);
        assert_eq!(size_of::<VAEncSliceParameterBufferH264>(), 3140);
        assert_eq!(offset_of!(VAEncSliceParameterBufferH264, slice_type), 12);
        assert_eq!(offset_of!(VAEncSliceParameterBufferH264, idr_pic_id), 14);
        assert_eq!(offset_of!(VAEncSliceParameterBufferH264, delta_pic_order_cnt_bottom), 20);
        assert_eq!(offset_of!(VAEncSliceParameterBufferH264, RefPicList0), 36);
        assert_eq!(offset_of!(VAEncSliceParameterBufferH264, luma_weight_l0), 2344);
        assert_eq!(offset_of!(VAEncSliceParameterBufferH264, cabac_init_idc), 3118);
        assert_eq!(size_of::<VAEncMiscParameterRateControl>(), 60);
        assert_eq!(size_of::<VAEncMiscParameterFrameRate>(), 24);
        assert_eq!(size_of::<VAEncMiscParameterHRD>(), 24);
        assert_eq!(size_of::<VAEncPackedHeaderParameterBuffer>(), 28);
        assert_eq!(size_of::<VACodedBufferSegment>(), 48);
        assert_eq!(offset_of!(VACodedBufferSegment, buf), 16);
        assert_eq!(offset_of!(VACodedBufferSegment, next), 24);
        assert_eq!(size_of::<VAImage>(), 120);
        assert_eq!(offset_of!(VAImage, buf), 52);
        assert_eq!(offset_of!(VAImage, width), 56);
        assert_eq!(offset_of!(VAImage, pitches), 68);
        assert_eq!(offset_of!(VAImage, offsets), 80);
        assert_eq!(size_of::<VAImageFormat>(), 48);
        assert_eq!(size_of::<VAConfigAttrib>(), 8);
        assert_eq!(VA_FOURCC_NV12, 842_094_158);
        assert_eq!(size_of::<VAPictureParameterBufferVP8>(), 112);
        assert_eq!(offset_of!(VAPictureParameterBufferVP8, pic_fields), 24);
        assert_eq!(offset_of!(VAPictureParameterBufferVP8, mb_segment_tree_probs), 28);
        assert_eq!(offset_of!(VAPictureParameterBufferVP8, mv_probs), 54);
        assert_eq!(offset_of!(VAPictureParameterBufferVP8, bool_coder_ctx), 92);
        assert_eq!(offset_of!(VAPictureParameterBufferVP8, va_reserved), 96);
        assert_eq!(size_of::<VASliceParameterBufferVP8>(), 72);
        assert_eq!(offset_of!(VASliceParameterBufferVP8, macroblock_offset), 12);
        assert_eq!(offset_of!(VASliceParameterBufferVP8, num_of_partitions), 16);
        assert_eq!(offset_of!(VASliceParameterBufferVP8, partition_size), 20);
        assert_eq!(size_of::<VAProbabilityDataBufferVP8>(), 1072);
        assert_eq!(size_of::<VAIQMatrixBufferVP8>(), 64);
    }
}
