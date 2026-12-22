//! H.264 encoding on the GPU through VA-API: Constrained Baseline, every
//! picture an IDR or a P picture predicted from the one before (no
//! B-pictures, so nothing waits to be reordered), one slice per picture.
//! We write the SPS and PPS ourselves where the driver takes packed
//! headers, so they carry a VUI that tells decoders not to hold pictures
//! back; the driver writes the slice headers.

use super::{
    CODEC,
    ffi::*,
    syntax::{StreamParams, level_for, write_pps, write_sps},
};
use crate::video::{Encoded, Frame, Result, VideoCodec, VideoEncoder, VideoError, h264};

/// The rate the rate control plans for; pictures arrive at up to this.
const FPS: u32 = 30;
/// log2 of MaxFrameNum and MaxPicOrderCntLsb, minus 4: 256 each.
const LOG2_MAX_MINUS4: u32 = 4;

pub struct VaapiH264Encoder {
    device: Device,
    config: VAConfigID,
    context: VAContextID,
    /// The picture we upload into.
    input: VASurfaceID,
    /// Two reconstructed pictures, alternating: the one being coded and the
    /// one it's predicted from.
    recon: [VASurfaceID; 2],
    surfaces: Vec<VASurfaceID>,
    coded: VABufferID,
    params: StreamParams,
    rate_control: u32,
    packed_headers: bool,
    bitrate_kbps: u32,
    /// The rate has changed since the driver was last told.
    new_bitrate: bool,
    /// Pictures since the last IDR (none yet: `None`).
    since_idr: Option<u32>,
    idr_pic_id: u16,
    /// Which `recon` holds the last picture.
    last: usize,
    entrypoint: VAEntrypoint,
}

// SAFETY: the VA objects belong to `device`, used only through `&mut self`.
unsafe impl Send for VaapiH264Encoder {}

impl VaapiH264Encoder {
    pub fn new(width: u32, height: u32, bitrate_kbps: u32) -> Result<Self> {
        if width == 0 || height == 0 || width > 4096 || height > 4096 {
            return Err(VideoError::new(CODEC, "encoder", format!("{width}x{height} is out of range")));
        }
        let device = Device::open(|d| {
            d.supports(VA_PROFILE_H264_CONSTRAINED_BASELINE, VA_ENTRYPOINT_ENC_SLICE) || d.supports(VA_PROFILE_H264_CONSTRAINED_BASELINE, VA_ENTRYPOINT_ENC_SLICE_LP)
        })
        .map_err(|e| VideoError::new(CODEC, "encoder", e))?;
        let mut last_error = None;
        for entrypoint in [VA_ENTRYPOINT_ENC_SLICE, VA_ENTRYPOINT_ENC_SLICE_LP] {
            if !device.supports(VA_PROFILE_H264_CONSTRAINED_BASELINE, entrypoint) {
                continue;
            }
            match Self::build(&device, entrypoint, width, height) {
                Ok(parts) => return Ok(Self::assemble(device, entrypoint, parts, width, height, bitrate_kbps)),
                Err(e) => last_error = Some(e),
            }
        }
        Err(last_error.unwrap_or_else(|| VideoError::new(CODEC, "encoder", "no H.264 encode entrypoint")))
    }

    #[allow(clippy::type_complexity)]
    fn build(device: &Device, entrypoint: VAEntrypoint, width: u32, height: u32) -> Result<(VAConfigID, VAContextID, Vec<VASurfaceID>, VABufferID, u32, bool)> {
        let profile = VA_PROFILE_H264_CONSTRAINED_BASELINE;
        let rc_modes = device.attribute(profile, entrypoint, VA_CONFIG_ATTRIB_RATE_CONTROL);
        let rate_control = if rc_modes == VA_ATTRIB_NOT_SUPPORTED {
            VA_RC_CQP
        } else if rc_modes & VA_RC_CBR != 0 {
            VA_RC_CBR
        } else if rc_modes & VA_RC_VBR != 0 {
            VA_RC_VBR
        } else {
            VA_RC_CQP
        };
        let packed = device.attribute(profile, entrypoint, VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS);
        let wanted = VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE;
        let packed_headers = packed != VA_ATTRIB_NOT_SUPPORTED && packed & wanted == wanted;
        let mut attribs = vec![
            VAConfigAttrib { type_: VA_CONFIG_ATTRIB_RT_FORMAT, value: VA_RT_FORMAT_YUV420 },
            VAConfigAttrib { type_: VA_CONFIG_ATTRIB_RATE_CONTROL, value: rate_control },
        ];
        if packed_headers {
            attribs.push(VAConfigAttrib { type_: VA_CONFIG_ATTRIB_ENC_PACKED_HEADERS, value: wanted });
        }
        let config = device.create_config(profile, entrypoint, &mut attribs, CODEC)?;
        let (aligned_w, aligned_h) = (width.next_multiple_of(16), height.next_multiple_of(16));
        let mut surfaces = match device.create_surfaces(aligned_w, aligned_h, 3, CODEC) {
            Ok(s) => s,
            Err(e) => {
                unsafe { (device.va.vaDestroyConfig)(device.dpy, config) };
                return Err(e);
            }
        };
        let context = match device.create_context(config, aligned_w, aligned_h, &mut surfaces, CODEC) {
            Ok(c) => c,
            Err(e) => {
                device.destroy_surfaces(&mut surfaces);
                unsafe { (device.va.vaDestroyConfig)(device.dpy, config) };
                return Err(e);
            }
        };
        // Room for an uncompressed picture: a coded one never needs more.
        let coded_size = aligned_w * aligned_h * 3 / 2 + 64 * 1024;
        let mut coded = VA_INVALID_ID;
        let status = unsafe { (device.va.vaCreateBuffer)(device.dpy, context, VA_ENC_CODED_BUFFER, coded_size, 1, std::ptr::null_mut(), &mut coded) };
        if let Err(e) = device.check(status, CODEC, "vaCreateBuffer (coded)") {
            unsafe {
                (device.va.vaDestroyContext)(device.dpy, context);
                (device.va.vaDestroyConfig)(device.dpy, config);
            }
            device.destroy_surfaces(&mut surfaces);
            return Err(e);
        }
        Ok((config, context, surfaces, coded, rate_control, packed_headers))
    }

    fn assemble(
        device: Device,
        entrypoint: VAEntrypoint,
        (config, context, surfaces, coded, rate_control, packed_headers): (VAConfigID, VAContextID, Vec<VASurfaceID>, VABufferID, u32, bool),
        width: u32,
        height: u32,
        bitrate_kbps: u32,
    ) -> Self {
        let (width_in_mbs, height_in_mbs) = (width.div_ceil(16), height.div_ceil(16));
        let params = StreamParams {
            level_idc: level_for(width_in_mbs, height_in_mbs, FPS),
            width,
            height,
            width_in_mbs,
            height_in_mbs,
            log2_max_frame_num_minus4: LOG2_MAX_MINUS4,
            log2_max_poc_lsb_minus4: LOG2_MAX_MINUS4,
            fps: FPS,
        };
        VaapiH264Encoder {
            input: surfaces[0],
            recon: [surfaces[1], surfaces[2]],
            surfaces,
            device,
            config,
            context,
            coded,
            params,
            rate_control,
            packed_headers,
            bitrate_kbps: bitrate_kbps.max(50),
            new_bitrate: false,
            since_idr: None,
            idr_pic_id: 0,
            last: 0,
            entrypoint,
        }
    }

    /// Low-power (fixed-function VDEnc) or the shader-assisted path.
    pub fn entrypoint_name(&self) -> &'static str {
        if self.entrypoint == VA_ENTRYPOINT_ENC_SLICE_LP { "low-power" } else { "full" }
    }

    pub fn device_path(&self) -> &str {
        &self.device.path
    }

    fn sequence_buffers(&self, buffers: &mut Vec<VABufferID>) -> Result<()> {
        let d = &self.device;
        let p = &self.params;
        let bits_per_second = self.bitrate_kbps * 1000;
        let mut seq: VAEncSequenceParameterBufferH264 = zeroed();
        seq.seq_parameter_set_id = 0;
        seq.level_idc = p.level_idc;
        // Keyframes come when the call asks for them (and every few
        // seconds); these only shape the rate control's budget.
        seq.intra_period = FPS * 3;
        seq.intra_idr_period = FPS * 3;
        seq.ip_period = 1;
        seq.bits_per_second = bits_per_second;
        seq.max_num_ref_frames = 1;
        seq.picture_width_in_mbs = p.width_in_mbs as u16;
        seq.picture_height_in_mbs = p.height_in_mbs as u16;
        seq.seq_fields = 1 // chroma_format_idc 4:2:0
            | 1 << 2 // frame_mbs_only
            | 1 << 5 // direct_8x8_inference
            | p.log2_max_frame_num_minus4 << 6
            | p.log2_max_poc_lsb_minus4 << 12;
        let (crop_right, crop_bottom) = p.crop();
        if crop_right != 0 || crop_bottom != 0 {
            seq.frame_cropping_flag = 1;
            seq.frame_crop_right_offset = crop_right;
            seq.frame_crop_bottom_offset = crop_bottom;
        }
        seq.vui_parameters_present_flag = 1;
        seq.vui_fields = 1 << 1 // timing_info_present
            | 1 << 2 // bitstream_restriction
            | 15 << 3
            | 15 << 8
            | 1 << 15; // motion_vectors_over_pic_boundaries
        seq.num_units_in_tick = 1;
        seq.time_scale = FPS * 2;
        buffers.push(d.buffer(self.context, VA_ENC_SEQUENCE_PARAMETER_BUFFER, &seq, CODEC)?);
        self.rate_buffers(buffers)
    }

    /// The rate control's settings: with every keyframe, and with any
    /// picture where the bitrate changes.
    fn rate_buffers(&self, buffers: &mut Vec<VABufferID>) -> Result<()> {
        let d = &self.device;
        let bits_per_second = self.bitrate_kbps * 1000;
        if self.rate_control != VA_RC_CQP {
            let rc = VAEncMiscParameterRateControl {
                bits_per_second,
                target_percentage: if self.rate_control == VA_RC_CBR { 100 } else { 90 },
                window_size: 1000,
                initial_qp: 0,
                min_qp: 10,
                max_qp: 48,
                rc_flags: 1 << 1, // disable_frame_skip: a skipped picture would freeze the call
                ..Default::default()
            };
            buffers.push(d.misc_buffer(self.context, VA_ENC_MISC_RATE_CONTROL, &rc, CODEC)?);
            // A buffer of half a second: fast to react, little delay.
            let hrd = VAEncMiscParameterHRD { buffer_size: bits_per_second / 2, initial_buffer_fullness: bits_per_second / 4, ..Default::default() };
            buffers.push(d.misc_buffer(self.context, VA_ENC_MISC_HRD, &hrd, CODEC)?);
        }
        let rate = VAEncMiscParameterFrameRate { framerate: FPS, ..Default::default() };
        buffers.push(d.misc_buffer(self.context, VA_ENC_MISC_FRAME_RATE, &rate, CODEC)?);
        Ok(())
    }

    fn packed_header(&self, buffers: &mut Vec<VABufferID>, type_: u32, data: &[u8]) -> Result<()> {
        // Ours already carry their emulation prevention bytes (and start
        // code); a driver told otherwise escapes them a second time.
        let header = VAEncPackedHeaderParameterBuffer { type_, bit_length: (data.len() * 8) as u32, has_emulation_bytes: 1, ..Default::default() };
        buffers.push(self.device.buffer(self.context, VA_ENC_PACKED_HEADER_PARAMETER_BUFFER, &header, CODEC)?);
        buffers.push(self.device.buffer_bytes(self.context, VA_ENC_PACKED_HEADER_DATA_BUFFER, data, CODEC)?);
        Ok(())
    }

    /// The coded picture's bytes, from every segment of the coded buffer.
    fn read_coded(&self) -> Result<Vec<u8>> {
        let d = &self.device;
        let mut out = Vec::new();
        unsafe {
            let mut ptr = std::ptr::null_mut();
            d.check((d.va.vaMapBuffer)(d.dpy, self.coded, &mut ptr), CODEC, "vaMapBuffer (coded)")?;
            let mut segment = ptr as *const VACodedBufferSegment;
            while !segment.is_null() {
                let s = &*segment;
                if !s.buf.is_null() && s.size > 0 {
                    out.extend_from_slice(std::slice::from_raw_parts(s.buf as *const u8, s.size as usize));
                }
                segment = s.next as *const VACodedBufferSegment;
            }
            (d.va.vaUnmapBuffer)(d.dpy, self.coded);
        }
        Ok(out)
    }

    fn encode_picture(&mut self, frame: &Frame, idr: bool) -> Result<Vec<u8>> {
        let surface_size = (self.params.width_in_mbs * 16, self.params.height_in_mbs * 16);
        self.device.upload(self.input, surface_size, frame, CODEC)?;
        let n = if idr { 0 } else { self.since_idr.map_or(0, |n| n + 1) };
        let frame_num = n % (1 << (LOG2_MAX_MINUS4 + 4));
        let poc = ((2 * n) % (1 << (LOG2_MAX_MINUS4 + 4))) as i32;
        let current = if idr { 0 } else { 1 - self.last };
        let reference = self.recon[self.last];
        let picture = |surface, frame_idx: u32, flags| VAPictureH264 { picture_id: surface, frame_idx, flags, TopFieldOrderCnt: 0, BottomFieldOrderCnt: 0, va_reserved: [0; 4] };

        let mut buffers = Vec::new();
        let result = (|| -> Result<()> {
            if idr {
                self.sequence_buffers(&mut buffers)?;
            } else if self.new_bitrate {
                self.rate_buffers(&mut buffers)?;
            }
            let mut pic: VAEncPictureParameterBufferH264 = zeroed();
            pic.CurrPic = VAPictureH264 { TopFieldOrderCnt: poc, BottomFieldOrderCnt: poc, ..picture(self.recon[current], frame_num, 0) };
            pic.ReferenceFrames = [VAPictureH264::INVALID; 16];
            let prev = self.since_idr.unwrap_or(0) % (1 << (LOG2_MAX_MINUS4 + 4));
            let prev_poc = ((2 * self.since_idr.unwrap_or(0)) % (1 << (LOG2_MAX_MINUS4 + 4))) as i32;
            let reference_pic = VAPictureH264 { TopFieldOrderCnt: prev_poc, BottomFieldOrderCnt: prev_poc, ..picture(reference, prev, VA_PICTURE_H264_SHORT_TERM_REFERENCE) };
            if !idr {
                pic.ReferenceFrames[0] = reference_pic;
            }
            pic.coded_buf = self.coded;
            pic.frame_num = frame_num as u16;
            pic.pic_init_qp = 26;
            pic.pic_fields = u32::from(idr) // idr_pic_flag
                | 1 << 1 // reference_pic_flag
                | 1 << 9; // deblocking_filter_control_present
            buffers.push(self.device.buffer(self.context, VA_ENC_PICTURE_PARAMETER_BUFFER, &pic, CODEC)?);

            if idr && self.packed_headers {
                self.packed_header(&mut buffers, VA_ENC_PACKED_HEADER_TYPE_SEQUENCE, &write_sps(&self.params))?;
                self.packed_header(&mut buffers, VA_ENC_PACKED_HEADER_TYPE_PICTURE, &write_pps())?;
            }

            let mut slice: VAEncSliceParameterBufferH264 = zeroed();
            slice.macroblock_address = 0;
            slice.num_macroblocks = self.params.width_in_mbs * self.params.height_in_mbs;
            slice.macroblock_info = VA_INVALID_ID;
            slice.slice_type = if idr { 2 } else { 0 };
            slice.idr_pic_id = self.idr_pic_id;
            slice.pic_order_cnt_lsb = poc as u16;
            slice.RefPicList0 = [VAPictureH264::INVALID; 32];
            slice.RefPicList1 = [VAPictureH264::INVALID; 32];
            if !idr {
                slice.RefPicList0[0] = reference_pic;
            }
            buffers.push(self.device.buffer(self.context, VA_ENC_SLICE_PARAMETER_BUFFER, &slice, CODEC)?);
            Ok(())
        })();
        if let Err(e) = result {
            self.device.destroy_buffers(&buffers);
            return Err(e);
        }
        self.device.render(self.context, self.input, &mut buffers, CODEC)?;
        self.device.sync(self.input, CODEC)?;
        let mut data = self.read_coded()?;
        if data.is_empty() {
            return Err(VideoError::new(CODEC, "encode", "the driver produced no data"));
        }
        if idr {
            data = with_our_parameter_sets(&data, &self.params);
            self.idr_pic_id = self.idr_pic_id.wrapping_add(1);
        }
        self.since_idr = Some(n);
        self.new_bitrate = false;
        self.last = current;
        Ok(data)
    }
}

/// A keyframe with exactly our SPS and PPS in front: whatever parameter
/// sets the driver wrote (its own, or ours as it packed them) are
/// replaced, so a driver's quirks can't reach the one header every
/// receiver must parse.
fn with_our_parameter_sets(data: &[u8], params: &StreamParams) -> Vec<u8> {
    let mut out = write_sps(params);
    out.extend(write_pps());
    for nal in h264::split_annex_b(data) {
        if !matches!(h264::nal_type(nal), Some(h264::NAL_SPS | h264::NAL_PPS)) {
            h264::push_annex_b_nal(&mut out, nal);
        }
    }
    out
}

impl Drop for VaapiH264Encoder {
    fn drop(&mut self) {
        let d = &self.device;
        unsafe {
            (d.va.vaDestroyBuffer)(d.dpy, self.coded);
            (d.va.vaDestroyContext)(d.dpy, self.context);
            (d.va.vaDestroyConfig)(d.dpy, self.config);
        }
        d.destroy_surfaces(&mut self.surfaces);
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
        (self.params.width, self.params.height)
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn encode(&mut self, frame: &Frame, _at_ms: i64, keyframe: bool) -> Result<Vec<Encoded>> {
        if (frame.width, frame.height) != (self.params.width, self.params.height) {
            return Err(VideoError::new(CODEC, "encode", format!("{}x{} picture for a {}x{} encoder", frame.width, frame.height, self.params.width, self.params.height)));
        }
        let idr = keyframe || self.since_idr.is_none();
        match self.encode_picture(frame, idr) {
            Ok(data) => Ok(vec![Encoded { data, keyframe: idr }]),
            Err(e) => {
                // Whatever the GPU holds now can't be trusted as a reference.
                self.since_idr = None;
                Err(e)
            }
        }
    }

    fn set_bitrate(&mut self, kbps: u32) -> Result<()> {
        self.bitrate_kbps = kbps.max(50);
        self.new_bitrate = true;
        Ok(())
    }
}
