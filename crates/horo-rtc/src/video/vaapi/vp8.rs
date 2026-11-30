//! VP8 decoding on the GPU through VA-API. As with H.264, the driver only
//! decodes macroblocks: we read each frame header (RFC 6386, 9 and 19.2)
//! with a boolean decoder of our own, keep the probabilities, segmentation
//! and loop filter state that carry from frame to frame, and track which
//! surfaces hold the last, golden and alternate references.

use super::{ffi::*, vp8_tables::*};
use crate::video::{Frame, Result, VideoCodec, VideoDecoder, VideoError};

const CODEC: &str = "VP8 (VA-API)";

/// RFC 6386's boolean entropy decoder (7.3), as written there: a 16-bit
/// window whose top byte is compared, refilled a byte at a time.
struct BoolDecoder<'a> {
    data: &'a [u8],
    /// Bytes taken into `value` so far.
    pos: usize,
    value: u32,
    range: u32,
    bit_count: u32,
}

impl<'a> BoolDecoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        let byte = |i: usize| u32::from(data.get(i).copied().unwrap_or(0));
        BoolDecoder { data, pos: 2, value: byte(0) << 8 | byte(1), range: 255, bit_count: 0 }
    }

    fn read(&mut self, prob: u8) -> bool {
        let split = 1 + (((self.range - 1) * u32::from(prob)) >> 8);
        let big_split = split << 8;
        let bit = if self.value >= big_split {
            self.range -= split;
            self.value -= big_split;
            true
        } else {
            self.range = split;
            false
        };
        while self.range < 128 {
            self.value <<= 1;
            self.range <<= 1;
            self.bit_count += 1;
            if self.bit_count == 8 {
                self.bit_count = 0;
                // Past the end the stream reads as zeros, as libvpx does.
                self.value |= u32::from(self.data.get(self.pos).copied().unwrap_or(0));
                self.pos += 1;
            }
        }
        bit
    }

    fn flag(&mut self) -> bool {
        self.read(128)
    }

    /// `L(n)`: an n-bit unsigned literal, most significant bit first.
    fn literal(&mut self, bits: u32) -> u32 {
        (0..bits).fold(0, |v, _| v << 1 | u32::from(self.flag()))
    }

    /// A magnitude then its sign.
    fn signed(&mut self, bits: u32) -> i32 {
        let magnitude = self.literal(bits) as i32;
        if self.flag() { -magnitude } else { magnitude }
    }

    /// An optional signed value: a flag, then the value if set.
    fn optional_signed(&mut self, bits: u32) -> Option<i32> {
        self.flag().then(|| self.signed(bits))
    }

    /// Where a decoder taking over picks up, as VA-API drivers want it (and
    /// FFmpeg hands over): the bit the compare window starts at, and the
    /// window's range, value, and the bits of a part-used byte still to come
    /// (modulo 8).
    fn handover(&self) -> (u32, [u8; 3]) {
        let offset = (self.pos as u32 - 2) * 8 + self.bit_count;
        (offset, [self.range as u8, (self.value >> 8) as u8, ((8 - self.bit_count) % 8) as u8])
    }

    fn overrun(&self) -> bool {
        self.pos > self.data.len() + 2
    }
}

/// What lasts from frame to frame (reset by keyframes).
#[derive(Clone)]
struct Probabilities {
    coeff: CoeffProbs,
    y_mode: [u8; 4],
    uv_mode: [u8; 3],
    mv: [[u8; 19]; 2],
}

impl Default for Probabilities {
    fn default() -> Self {
        Probabilities { coeff: DEFAULT_COEFF_PROBS, y_mode: DEFAULT_Y_MODE_PROBS, uv_mode: DEFAULT_UV_MODE_PROBS, mv: DEFAULT_MV_PROBS }
    }
}

#[derive(Clone, Default)]
struct Segmentation {
    enabled: bool,
    /// Feature values are absolute rather than deltas.
    absolute: bool,
    quant: [i32; 4],
    loop_filter: [i32; 4],
}

#[derive(Clone, Default)]
struct References {
    last: Option<VASurfaceID>,
    golden: Option<VASurfaceID>,
    alt: Option<VASurfaceID>,
}

struct Session {
    config: VAConfigID,
    context: VAContextID,
    surfaces: Vec<VASurfaceID>,
    width: u32,
    height: u32,
}

pub struct VaapiVp8Decoder {
    device: Device,
    session: Option<Session>,
    probs: Probabilities,
    segmentation: Segmentation,
    ref_lf_deltas: [i32; 4],
    mode_lf_deltas: [i32; 4],
    refs: References,
    /// After an error, nothing decodes until the next keyframe.
    need_key: bool,
}

// SAFETY: the VA objects belong to `device`, used only through `&mut self`.
unsafe impl Send for VaapiVp8Decoder {}

impl VaapiVp8Decoder {
    pub fn new() -> Result<Self> {
        let device = Device::open(|d| d.supports(VA_PROFILE_VP8, VA_ENTRYPOINT_VLD)).map_err(|e| VideoError::new(CODEC, "decoder", e))?;
        Ok(VaapiVp8Decoder {
            device,
            session: None,
            probs: Probabilities::default(),
            segmentation: Segmentation::default(),
            ref_lf_deltas: [0; 4],
            mode_lf_deltas: [0; 4],
            refs: References::default(),
            need_key: true,
        })
    }

    pub fn device_path(&self) -> &str {
        &self.device.path
    }

    fn close_session(&mut self) {
        if let Some(mut session) = self.session.take() {
            let d = &self.device;
            unsafe {
                (d.va.vaDestroyContext)(d.dpy, session.context);
                (d.va.vaDestroyConfig)(d.dpy, session.config);
            }
            d.destroy_surfaces(&mut session.surfaces);
        }
        self.refs = References::default();
    }

    fn ensure_session(&mut self, width: u32, height: u32) -> Result<()> {
        if self.session.as_ref().is_some_and(|s| (s.width, s.height) == (width, height)) {
            return Ok(());
        }
        self.close_session();
        let d = &self.device;
        let (aligned_w, aligned_h) = (width.next_multiple_of(16), height.next_multiple_of(16));
        let mut attribs = [VAConfigAttrib { type_: VA_CONFIG_ATTRIB_RT_FORMAT, value: VA_RT_FORMAT_YUV420 }];
        let config = d.create_config(VA_PROFILE_VP8, VA_ENTRYPOINT_VLD, &mut attribs, CODEC)?;
        // Three references and the picture being decoded, and one spare.
        let mut surfaces = match d.create_surfaces(aligned_w, aligned_h, 5, CODEC) {
            Ok(s) => s,
            Err(e) => {
                unsafe { (d.va.vaDestroyConfig)(d.dpy, config) };
                return Err(e);
            }
        };
        let context = match d.create_context(config, aligned_w, aligned_h, &mut surfaces, CODEC) {
            Ok(c) => c,
            Err(e) => {
                d.destroy_surfaces(&mut surfaces);
                unsafe { (d.va.vaDestroyConfig)(d.dpy, config) };
                return Err(e);
            }
        };
        self.session = Some(Session { config, context, surfaces, width, height });
        Ok(())
    }

    fn free_surface(&self) -> Result<VASurfaceID> {
        let session = self.session.as_ref().ok_or_else(|| VideoError::new(CODEC, "decode", "no session"))?;
        let held = [self.refs.last, self.refs.golden, self.refs.alt];
        session.surfaces.iter().copied().find(|s| !held.contains(&Some(*s))).ok_or_else(|| VideoError::new(CODEC, "decode", "no free surface"))
    }

    fn decode_frame(&mut self, data: &[u8]) -> Result<Option<Frame>> {
        let fail = |why: &str| VideoError::new(CODEC, "decode", why.to_owned());
        if data.len() < 3 {
            return Err(fail("frame too short"));
        }
        let tag = u32::from(data[0]) | u32::from(data[1]) << 8 | u32::from(data[2]) << 16;
        let key_frame = tag & 1 == 0;
        let version = (tag >> 1) & 7;
        let show_frame = (tag >> 4) & 1 == 1;
        let first_part_size = (tag >> 5) as usize;
        if version > 3 {
            return Err(fail("unknown VP8 version"));
        }
        let header_size = if key_frame { 10 } else { 3 };
        if key_frame {
            if data.len() < 10 || data[3..6] != [0x9d, 0x01, 0x2a] {
                return Err(fail("bad keyframe start code"));
            }
            let width = u32::from(u16::from_le_bytes([data[6], data[7]]) & 0x3fff);
            let height = u32::from(u16::from_le_bytes([data[8], data[9]]) & 0x3fff);
            if width == 0 || height == 0 {
                return Err(fail("zero-sized keyframe"));
            }
            self.ensure_session(width, height)?;
            self.need_key = false;
        } else if self.need_key || self.refs.last.is_none() {
            return Err(fail("waiting for a keyframe"));
        }
        let partitions = &data[header_size..];
        if first_part_size > partitions.len() {
            return Err(fail("first partition runs past the frame"));
        }

        // Header state is worked on in copies, kept only once the frame decodes.
        let mut probs = if key_frame { Probabilities::default() } else { self.probs.clone() };
        let mut segmentation = if key_frame { Segmentation::default() } else { self.segmentation.clone() };
        let (mut ref_lf_deltas, mut mode_lf_deltas) = if key_frame { ([0; 4], [0; 4]) } else { (self.ref_lf_deltas, self.mode_lf_deltas) };

        let mut bd = BoolDecoder::new(&partitions[..first_part_size]);
        if key_frame {
            bd.flag(); // color_space
            bd.flag(); // clamping_type
        }
        segmentation.enabled = bd.flag();
        let (mut update_map, mut update_data) = (false, false);
        let mut tree_probs = [255u8; 3];
        if segmentation.enabled {
            update_map = bd.flag();
            update_data = bd.flag();
            if update_data {
                segmentation.absolute = bd.flag();
                for q in &mut segmentation.quant {
                    *q = bd.optional_signed(7).unwrap_or(0);
                }
                for lf in &mut segmentation.loop_filter {
                    *lf = bd.optional_signed(6).unwrap_or(0);
                }
            }
            if update_map {
                for p in &mut tree_probs {
                    *p = if bd.flag() { bd.literal(8) as u8 } else { 255 };
                }
            }
        }
        let filter_type = bd.flag();
        let loop_filter_level = bd.literal(6) as i32;
        let sharpness = bd.literal(3);
        let lf_adj_enable = bd.flag();
        let mut lf_delta_update = false;
        if lf_adj_enable {
            lf_delta_update = bd.flag();
            if lf_delta_update {
                for d in ref_lf_deltas.iter_mut().chain(mode_lf_deltas.iter_mut()) {
                    if let Some(v) = bd.optional_signed(6) {
                        *d = v;
                    }
                }
            }
        }
        let log2_partitions = bd.literal(2);
        let y_ac_qi = bd.literal(7) as i32;
        let deltas: [i32; 5] = std::array::from_fn(|_| bd.optional_signed(4).unwrap_or(0));

        let saved_probs = probs.clone();
        let (mut refresh_golden, mut refresh_alt, mut copy_to_golden, mut copy_to_alt, mut refresh_last) = (true, true, 0, 0, true);
        let (mut sign_bias_golden, mut sign_bias_alt) = (false, false);
        let refresh_entropy;
        if key_frame {
            refresh_entropy = bd.flag();
        } else {
            refresh_golden = bd.flag();
            refresh_alt = bd.flag();
            if !refresh_golden {
                copy_to_golden = bd.literal(2);
            }
            if !refresh_alt {
                copy_to_alt = bd.literal(2);
            }
            sign_bias_golden = bd.flag();
            sign_bias_alt = bd.flag();
            refresh_entropy = bd.flag();
            refresh_last = bd.flag();
        }
        for i in 0..4 {
            for j in 0..8 {
                for k in 0..3 {
                    for l in 0..11 {
                        if bd.read(COEFF_UPDATE_PROBS[i][j][k][l]) {
                            probs.coeff[i][j][k][l] = bd.literal(8) as u8;
                        }
                    }
                }
            }
        }
        let mb_no_coeff_skip = bd.flag();
        let prob_skip_false = if mb_no_coeff_skip { bd.literal(8) as u8 } else { 0 };
        let (mut prob_intra, mut prob_last, mut prob_gf) = (0, 0, 0);
        if !key_frame {
            prob_intra = bd.literal(8) as u8;
            prob_last = bd.literal(8) as u8;
            prob_gf = bd.literal(8) as u8;
            if bd.flag() {
                for p in &mut probs.y_mode {
                    *p = bd.literal(8) as u8;
                }
            }
            if bd.flag() {
                for p in &mut probs.uv_mode {
                    *p = bd.literal(8) as u8;
                }
            }
            for i in 0..2 {
                for j in 0..19 {
                    if bd.read(MV_UPDATE_PROBS[i][j]) {
                        let x = bd.literal(7) as u8;
                        probs.mv[i][j] = if x == 0 { 1 } else { x << 1 };
                    }
                }
            }
        }
        if bd.overrun() {
            return Err(fail("frame header runs past its partition"));
        }
        let (macroblock_offset, bool_coder_ctx) = bd.handover();

        // The coefficient partitions: sizes (3 bytes each, little-endian)
        // for all but the last, which takes the rest.
        let count = 1usize << log2_partitions;
        let sizes_at = first_part_size;
        let mut at = sizes_at + 3 * (count - 1);
        if at > partitions.len() {
            return Err(fail("partition sizes run past the frame"));
        }
        let mut partition_size = [0u32; 9];
        partition_size[0] = (first_part_size as u32).saturating_sub(macroblock_offset.div_ceil(8));
        for i in 0..count {
            let size = if i + 1 < count {
                let b = &partitions[sizes_at + 3 * i..sizes_at + 3 * i + 3];
                u32::from(b[0]) | u32::from(b[1]) << 8 | u32::from(b[2]) << 16
            } else {
                (partitions.len() - at) as u32
            };
            if at + size as usize > partitions.len() {
                return Err(fail("a partition runs past the frame"));
            }
            partition_size[i + 1] = size;
            at += size as usize;
        }

        let (width, height) = self.session.as_ref().map(|s| (s.width, s.height)).ok_or_else(|| fail("no session"))?;
        let context = self.session.as_ref().map(|s| s.context).unwrap_or(VA_INVALID_ID);
        let target = self.free_surface()?;
        let refs = self.refs.clone();
        let reference = |r: Option<VASurfaceID>| if key_frame { VA_INVALID_ID } else { r.unwrap_or(VA_INVALID_ID) };

        let mut pic: VAPictureParameterBufferVP8 = zeroed();
        pic.frame_width = width;
        pic.frame_height = height;
        pic.last_ref_frame = reference(refs.last);
        pic.golden_ref_frame = reference(refs.golden);
        pic.alt_ref_frame = reference(refs.alt);
        pic.out_of_loop_frame = VA_INVALID_ID;
        pic.pic_fields = u32::from(!key_frame)
            | version << 1
            | u32::from(segmentation.enabled) << 4
            | u32::from(update_map) << 5
            | u32::from(update_data) << 6
            | u32::from(filter_type) << 7
            | sharpness << 8
            | u32::from(lf_adj_enable) << 11
            | u32::from(lf_delta_update) << 12
            | u32::from(sign_bias_golden) << 13
            | u32::from(sign_bias_alt) << 14
            | u32::from(mb_no_coeff_skip) << 15
            | u32::from(loop_filter_level == 0) << 16;
        pic.mb_segment_tree_probs = tree_probs;
        for (i, level) in pic.loop_filter_level.iter_mut().enumerate() {
            let value = match (segmentation.enabled, segmentation.absolute) {
                (true, true) => segmentation.loop_filter[i],
                (true, false) => loop_filter_level + segmentation.loop_filter[i],
                (false, _) => loop_filter_level,
            };
            *level = value.clamp(0, 63) as u8;
        }
        pic.loop_filter_deltas_ref_frame = ref_lf_deltas.map(|d| d as i8);
        pic.loop_filter_deltas_mode = mode_lf_deltas.map(|d| d as i8);
        pic.prob_skip_false = prob_skip_false;
        pic.prob_intra = prob_intra;
        pic.prob_last = prob_last;
        pic.prob_gf = prob_gf;
        // Keyframes code their modes with fixed probabilities of their own.
        (pic.y_mode_probs, pic.uv_mode_probs) = if key_frame { (KEYFRAME_Y_MODE_PROBS, KEYFRAME_UV_MODE_PROBS) } else { (probs.y_mode, probs.uv_mode) };
        pic.mv_probs = probs.mv;
        pic.bool_coder_ctx = bool_coder_ctx;

        let mut iq: VAIQMatrixBufferVP8 = zeroed();
        for (segment, row) in iq.quantization_index.iter_mut().enumerate() {
            let base = match (segmentation.enabled, segmentation.absolute) {
                (true, true) => segmentation.quant[segment],
                (true, false) => y_ac_qi + segmentation.quant[segment],
                (false, _) => y_ac_qi,
            };
            row[0] = base.clamp(0, 127) as u16;
            for (slot, delta) in row[1..].iter_mut().zip(deltas) {
                *slot = (base + delta).clamp(0, 127) as u16;
            }
        }

        let mut prob: VAProbabilityDataBufferVP8 = zeroed();
        prob.dct_coeff_probs = probs.coeff;

        let mut slice: VASliceParameterBufferVP8 = zeroed();
        slice.slice_data_size = partitions.len() as u32;
        slice.slice_data_offset = 0;
        slice.slice_data_flag = VA_SLICE_DATA_FLAG_ALL;
        slice.macroblock_offset = macroblock_offset;
        slice.num_of_partitions = count as u8 + 1;
        slice.partition_size = partition_size;

        let d = &self.device;
        let mut buffers = Vec::new();
        let built = (|| -> Result<()> {
            buffers.push(d.buffer(context, VA_PICTURE_PARAMETER_BUFFER, &pic, CODEC)?);
            buffers.push(d.buffer(context, VA_IQ_MATRIX_BUFFER, &iq, CODEC)?);
            buffers.push(d.buffer(context, VA_PROBABILITY_BUFFER, &prob, CODEC)?);
            buffers.push(d.buffer(context, VA_SLICE_PARAMETER_BUFFER, &slice, CODEC)?);
            buffers.push(d.buffer_bytes(context, VA_SLICE_DATA_BUFFER, partitions, CODEC)?);
            Ok(())
        })();
        if let Err(e) = built {
            d.destroy_buffers(&buffers);
            return Err(e);
        }
        d.render(context, target, &mut buffers, CODEC)?;
        d.sync(target, CODEC)?;

        // The frame decoded: its state is now the stream's.
        self.probs = if refresh_entropy { probs } else { saved_probs };
        self.segmentation = segmentation;
        self.ref_lf_deltas = ref_lf_deltas;
        self.mode_lf_deltas = mode_lf_deltas;
        if key_frame {
            self.refs = References { last: Some(target), golden: Some(target), alt: Some(target) };
        } else {
            // In libvpx's order: the alternate's copy, then the golden's
            // (which may take the alternate just set), then refreshes.
            let mut r = refs;
            match copy_to_alt {
                1 => r.alt = r.last,
                2 => r.alt = r.golden,
                _ => {}
            }
            match copy_to_golden {
                1 => r.golden = r.last,
                2 => r.golden = r.alt,
                _ => {}
            }
            if refresh_golden {
                r.golden = Some(target);
            }
            if refresh_alt {
                r.alt = Some(target);
            }
            if refresh_last {
                r.last = Some(target);
            }
            self.refs = r;
        }
        if !show_frame {
            return Ok(None);
        }
        let surface_size = (width.next_multiple_of(16), height.next_multiple_of(16));
        self.device.download(target, surface_size, 0, 0, width, height, CODEC).map(Some)
    }
}

impl Drop for VaapiVp8Decoder {
    fn drop(&mut self) {
        self.close_session();
    }
}

impl VideoDecoder for VaapiVp8Decoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::Vp8
    }

    fn backend_name(&self) -> &'static str {
        "VA-API"
    }

    fn is_hardware(&self) -> bool {
        true
    }

    fn decode(&mut self, data: &[u8]) -> Result<Option<Frame>> {
        let result = self.decode_frame(data);
        if result.is_err() {
            self.need_key = true;
        }
        result
    }
}
