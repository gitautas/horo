//! H.264 decoding on the GPU through VA-API. VA-API decoding is
//! "stateless": the driver decodes slices, and we keep the parameter
//! sets, picture order counts and decoded picture buffer (which earlier
//! pictures are references, by what number) and hand it all over with
//! every picture.
//!
//! Progressive 8-bit 4:2:0 streams without B-pictures: what WebRTC
//! senders produce for real-time video (Constrained Baseline, and the
//! Main/High profiles hardware encoders use without B-frames). Pictures
//! come out in decoding order, at once. Anything else is refused with an
//! error, which asks the sender for a keyframe and shows the stream as
//! broken rather than wrong.

use std::collections::HashMap;

use super::{
    CODEC,
    bits::unescape,
    ffi::*,
    syntax::{Mmco, Pps, SliceHeader, Sps, parse_pps, parse_slice_header, parse_sps},
};
use crate::video::{Frame, Result, VideoCodec, VideoDecoder, VideoError, h264};

#[derive(Debug, Clone, Copy)]
struct RefPic {
    surface: VASurfaceID,
    frame_num: u32,
    /// `FrameNumWrap` (and the `PicNum`) relative to the picture being decoded.
    frame_num_wrap: i32,
    /// `LongTermFrameIdx` for a long-term reference.
    long_term: Option<u32>,
    top: i32,
    bottom: i32,
}

impl RefPic {
    fn va(&self) -> VAPictureH264 {
        VAPictureH264 {
            picture_id: self.surface,
            frame_idx: self.long_term.unwrap_or(self.frame_num),
            flags: if self.long_term.is_some() { VA_PICTURE_H264_LONG_TERM_REFERENCE } else { VA_PICTURE_H264_SHORT_TERM_REFERENCE },
            TopFieldOrderCnt: self.top,
            BottomFieldOrderCnt: self.bottom,
            va_reserved: [0; 4],
        }
    }
}

struct Session {
    config: VAConfigID,
    context: VAContextID,
    surfaces: Vec<VASurfaceID>,
    width_in_mbs: u32,
    height_in_mbs: u32,
}

/// What earlier pictures leave behind for picture order counts.
#[derive(Debug, Default, Clone, Copy)]
struct PocState {
    prev_msb: i32,
    prev_lsb: i32,
    prev_frame_num_offset: i32,
    prev_frame_num: u32,
}

pub struct VaapiH264Decoder {
    device: Device,
    profile: VAProfile,
    sps: HashMap<u32, Sps>,
    pps: HashMap<u32, Pps>,
    session: Option<Session>,
    dpb: Vec<RefPic>,
    max_long_term_frame_idx: Option<u32>,
    prev_ref_frame_num: u32,
    poc: PocState,
    /// After an error, nothing decodes until the next IDR picture.
    need_idr: bool,
}

// SAFETY: the VA objects belong to `device`, used only through `&mut self`.
unsafe impl Send for VaapiH264Decoder {}

impl VaapiH264Decoder {
    pub fn new() -> Result<Self> {
        let device = Device::open(|d| d.supports(VA_PROFILE_H264_HIGH, VA_ENTRYPOINT_VLD) || d.supports(VA_PROFILE_H264_MAIN, VA_ENTRYPOINT_VLD) || d.supports(VA_PROFILE_H264_CONSTRAINED_BASELINE, VA_ENTRYPOINT_VLD))
            .map_err(|e| VideoError::new(CODEC, "decoder", e))?;
        // The widest profile decodes the narrower ones too.
        let profile = [VA_PROFILE_H264_HIGH, VA_PROFILE_H264_MAIN, VA_PROFILE_H264_CONSTRAINED_BASELINE].into_iter().find(|&p| device.supports(p, VA_ENTRYPOINT_VLD)).unwrap();
        Ok(VaapiH264Decoder {
            device,
            profile,
            sps: HashMap::new(),
            pps: HashMap::new(),
            session: None,
            dpb: Vec::new(),
            max_long_term_frame_idx: None,
            prev_ref_frame_num: 0,
            poc: PocState::default(),
            need_idr: true,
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
    }

    /// A context and surfaces for this sequence's picture size.
    fn ensure_session(&mut self, sps: &Sps) -> Result<()> {
        let count = (sps.max_num_ref_frames as usize + 2).clamp(4, 20);
        if self.session.as_ref().is_some_and(|s| s.width_in_mbs == sps.width_in_mbs && s.height_in_mbs == sps.height_in_mbs() && s.surfaces.len() == count) {
            return Ok(());
        }
        self.close_session();
        self.dpb.clear();
        let d = &self.device;
        let (width, height) = (sps.width_in_mbs * 16, sps.height_in_mbs() * 16);
        let mut attribs = [VAConfigAttrib { type_: VA_CONFIG_ATTRIB_RT_FORMAT, value: VA_RT_FORMAT_YUV420 }];
        let config = d.create_config(self.profile, VA_ENTRYPOINT_VLD, &mut attribs, CODEC)?;
        let mut surfaces = match d.create_surfaces(width, height, count, CODEC) {
            Ok(s) => s,
            Err(e) => {
                unsafe { (d.va.vaDestroyConfig)(d.dpy, config) };
                return Err(e);
            }
        };
        let context = match d.create_context(config, width, height, &mut surfaces, CODEC) {
            Ok(c) => c,
            Err(e) => {
                d.destroy_surfaces(&mut surfaces);
                unsafe { (d.va.vaDestroyConfig)(d.dpy, config) };
                return Err(e);
            }
        };
        self.session = Some(Session { config, context, surfaces, width_in_mbs: sps.width_in_mbs, height_in_mbs: sps.height_in_mbs() });
        Ok(())
    }

    /// The picture order count of the picture `slice` starts (8.2.1), and
    /// the `FrameNumOffset` it implies.
    fn picture_order(&self, sps: &Sps, slice: &SliceHeader) -> (i32, i32, i32, i32) {
        let p = if slice.idr { PocState::default() } else { self.poc };
        match sps.pic_order_cnt_type {
            0 => {
                let max = sps.max_poc_lsb() as i32;
                let lsb = slice.poc_lsb as i32;
                let msb = if lsb < p.prev_lsb && p.prev_lsb - lsb >= max / 2 {
                    p.prev_msb + max
                } else if lsb > p.prev_lsb && lsb - p.prev_lsb > max / 2 {
                    p.prev_msb - max
                } else {
                    p.prev_msb
                };
                let top = msb + lsb;
                (top, top + slice.delta_poc_bottom, msb, 0)
            }
            kind => {
                let offset = if slice.idr {
                    0
                } else if p.prev_frame_num > slice.frame_num {
                    p.prev_frame_num_offset + sps.max_frame_num() as i32
                } else {
                    p.prev_frame_num_offset
                };
                if kind == 2 {
                    let poc = if slice.idr {
                        0
                    } else if slice.nal_ref_idc == 0 {
                        2 * (offset + slice.frame_num as i32) - 1
                    } else {
                        2 * (offset + slice.frame_num as i32)
                    };
                    return (poc, poc, 0, offset);
                }
                let cycle = &sps.offset_for_ref_frame;
                let mut abs_frame_num = if cycle.is_empty() { 0 } else { offset + slice.frame_num as i32 };
                if slice.nal_ref_idc == 0 && abs_frame_num > 0 {
                    abs_frame_num -= 1;
                }
                let mut expected = 0;
                if abs_frame_num > 0 {
                    let n = cycle.len() as i32;
                    let (count, in_cycle) = ((abs_frame_num - 1) / n, (abs_frame_num - 1) % n);
                    expected = count * cycle.iter().sum::<i32>() + cycle[..=in_cycle as usize].iter().sum::<i32>();
                }
                if slice.nal_ref_idc == 0 {
                    expected += sps.offset_for_non_ref_pic;
                }
                let top = expected + slice.delta_poc[0];
                (top, top + sps.offset_for_top_to_bottom_field + slice.delta_poc[1], 0, offset)
            }
        }
    }

    /// The reference list a P slice starts from (8.2.4.2.1), then its
    /// modifications (8.2.4.3), `num_ref_idx_l0_active` long.
    fn list0(&self, sps: &Sps, slice: &SliceHeader) -> Result<Vec<Option<RefPic>>> {
        let mut short: Vec<RefPic> = self.dpb.iter().filter(|r| r.long_term.is_none()).copied().collect();
        short.sort_by_key(|r| std::cmp::Reverse(r.frame_num_wrap));
        let mut long: Vec<RefPic> = self.dpb.iter().filter(|r| r.long_term.is_some()).copied().collect();
        long.sort_by_key(|r| r.long_term);
        let mut list: Vec<Option<RefPic>> = short.into_iter().chain(long).map(Some).collect();
        let active = slice.num_ref_idx_l0_active as usize;
        list.resize(active, None);

        let max_pic_num = sps.max_frame_num() as i32;
        let current = slice.frame_num as i32;
        let mut pred = current;
        for (index, &(idc, value)) in slice.modifications_l0.iter().enumerate() {
            let picked = match idc {
                0 | 1 => {
                    let diff = value as i32 + 1;
                    let mut no_wrap = if idc == 0 { pred - diff } else { pred + diff };
                    if no_wrap < 0 {
                        no_wrap += max_pic_num;
                    } else if no_wrap >= max_pic_num {
                        no_wrap -= max_pic_num;
                    }
                    pred = no_wrap;
                    let pic_num = if no_wrap > current { no_wrap - max_pic_num } else { no_wrap };
                    self.dpb.iter().find(|r| r.long_term.is_none() && r.frame_num_wrap == pic_num)
                }
                2 => self.dpb.iter().find(|r| r.long_term == Some(value)),
                _ => None,
            }
            .copied()
            .ok_or_else(|| VideoError::new(CODEC, "decode", "a reference the slice names is missing"))?;
            if index >= active {
                break;
            }
            list.insert(index, Some(picked));
            // The same picture further down goes.
            let same = |r: &Option<RefPic>| r.is_some_and(|r| r.surface == picked.surface);
            if let Some(dup) = list.iter().skip(index + 1).position(same) {
                list.remove(index + 1 + dup);
            }
            list.truncate(active);
        }
        Ok(list)
    }

    fn free_surface(&self) -> Result<VASurfaceID> {
        let session = self.session.as_ref().ok_or_else(|| VideoError::new(CODEC, "decode", "no session"))?;
        session
            .surfaces
            .iter()
            .copied()
            .find(|s| !self.dpb.iter().any(|r| r.surface == *s))
            .ok_or_else(|| VideoError::new(CODEC, "decode", "every surface holds a reference"))
    }

    fn decode_picture(&mut self, slices: &[(SliceHeader, &[u8])], sps: &Sps, pps: &Pps) -> Result<Frame> {
        let first = &slices[0].0;
        let refuse = |why: &str| Err(VideoError::new(CODEC, "decode", why.to_owned()));
        if !sps.frame_mbs_only {
            return refuse("interlaced video");
        }
        if sps.chroma_format_idc != 1 || sps.bit_depth_luma_minus8 != 0 || sps.bit_depth_chroma_minus8 != 0 {
            return refuse("only 8-bit 4:2:0 is supported");
        }
        if sps.scaling_matrix_present || pps.scaling_matrix_present {
            return refuse("custom scaling matrices");
        }
        if pps.num_slice_groups > 1 {
            return refuse("slice groups (FMO)");
        }
        if slices.iter().any(|(s, _)| s.is_b()) {
            return refuse("B-pictures");
        }
        if first.idr {
            self.need_idr = false;
        } else if self.need_idr {
            return refuse("waiting for a keyframe");
        }
        self.ensure_session(sps)?;
        let max_frame_num = sps.max_frame_num();
        if first.idr {
            self.dpb.clear();
            self.prev_ref_frame_num = 0;
            self.max_long_term_frame_idx = None;
        } else if first.frame_num != self.prev_ref_frame_num && first.frame_num != (self.prev_ref_frame_num + 1) % max_frame_num {
            return refuse("pictures are missing");
        }
        for r in &mut self.dpb {
            if r.long_term.is_none() {
                r.frame_num_wrap = if r.frame_num > first.frame_num { r.frame_num as i32 - max_frame_num as i32 } else { r.frame_num as i32 };
            }
        }
        let (top, bottom, poc_msb, frame_num_offset) = self.picture_order(sps, first);
        let target = self.free_surface()?;
        let context = self.session.as_ref().map(|s| s.context).unwrap_or(VA_INVALID_ID);

        let mut pic: VAPictureParameterBufferH264 = zeroed();
        pic.CurrPic = VAPictureH264 { picture_id: target, frame_idx: first.frame_num, flags: 0, TopFieldOrderCnt: top, BottomFieldOrderCnt: bottom, va_reserved: [0; 4] };
        pic.ReferenceFrames = [VAPictureH264::INVALID; 16];
        for (slot, r) in pic.ReferenceFrames.iter_mut().zip(&self.dpb) {
            *slot = r.va();
        }
        pic.picture_width_in_mbs_minus1 = (sps.width_in_mbs - 1) as u16;
        pic.picture_height_in_mbs_minus1 = (sps.height_in_mbs() - 1) as u16;
        pic.num_ref_frames = sps.max_num_ref_frames as u8;
        pic.seq_fields = sps.chroma_format_idc
            | u32::from(sps.separate_colour_plane) << 2
            | u32::from(sps.gaps_in_frame_num_allowed) << 3
            | u32::from(sps.frame_mbs_only) << 4
            | u32::from(sps.mb_adaptive_frame_field) << 5
            | u32::from(sps.direct_8x8_inference) << 6
            | u32::from(sps.level_idc >= 31) << 7
            | sps.log2_max_frame_num_minus4 << 8
            | sps.pic_order_cnt_type << 12
            | sps.log2_max_poc_lsb_minus4 << 14
            | u32::from(sps.delta_pic_order_always_zero) << 18;
        pic.pic_init_qp_minus26 = pps.pic_init_qp_minus26 as i8;
        pic.pic_init_qs_minus26 = pps.pic_init_qs_minus26 as i8;
        pic.chroma_qp_index_offset = pps.chroma_qp_index_offset as i8;
        pic.second_chroma_qp_index_offset = pps.second_chroma_qp_index_offset as i8;
        pic.pic_fields = u32::from(pps.entropy_coding_mode)
            | u32::from(pps.weighted_pred) << 1
            | pps.weighted_bipred_idc << 2
            | u32::from(pps.transform_8x8_mode) << 4
            | u32::from(pps.constrained_intra_pred) << 6
            | u32::from(pps.bottom_field_pic_order_in_frame_present) << 7
            | u32::from(pps.deblocking_filter_control_present) << 8
            | u32::from(pps.redundant_pic_cnt_present) << 9
            | u32::from(first.nal_ref_idc != 0) << 10;
        pic.frame_num = first.frame_num as u16;

        let mut iq: VAIQMatrixBufferH264 = zeroed();
        iq.ScalingList4x4 = [[16; 16]; 6];
        iq.ScalingList8x8 = [[16; 64]; 2];

        let d = &self.device;
        let mut buffers = Vec::new();
        let built = (|| -> Result<()> {
            buffers.push(d.buffer(context, VA_PICTURE_PARAMETER_BUFFER, &pic, CODEC)?);
            buffers.push(d.buffer(context, VA_IQ_MATRIX_BUFFER, &iq, CODEC)?);
            for (slice, nal) in slices {
                let mut param: VASliceParameterBufferH264 = zeroed();
                param.slice_data_size = nal.len() as u32;
                param.slice_data_offset = 0;
                param.slice_data_flag = VA_SLICE_DATA_FLAG_ALL;
                param.slice_data_bit_offset = slice.data_bit_offset as u16;
                param.first_mb_in_slice = slice.first_mb as u16;
                param.slice_type = slice.slice_type as u8;
                param.direct_spatial_mv_pred_flag = u8::from(slice.direct_spatial_mv_pred);
                param.num_ref_idx_l0_active_minus1 = slice.num_ref_idx_l0_active.saturating_sub(1) as u8;
                param.num_ref_idx_l1_active_minus1 = slice.num_ref_idx_l1_active.saturating_sub(1) as u8;
                param.cabac_init_idc = slice.cabac_init_idc as u8;
                param.slice_qp_delta = slice.slice_qp_delta as i8;
                param.disable_deblocking_filter_idc = slice.disable_deblocking_filter_idc as u8;
                param.slice_alpha_c0_offset_div2 = slice.slice_alpha_c0_offset_div2 as i8;
                param.slice_beta_offset_div2 = slice.slice_beta_offset_div2 as i8;
                param.RefPicList0 = [VAPictureH264::INVALID; 32];
                param.RefPicList1 = [VAPictureH264::INVALID; 32];
                if slice.is_p() {
                    for (slot, r) in param.RefPicList0.iter_mut().zip(self.list0(sps, slice)?) {
                        if let Some(r) = r {
                            *slot = r.va();
                        }
                    }
                }
                if let Some(w) = &slice.weights {
                    param.luma_log2_weight_denom = w.luma_log2_denom as u8;
                    param.chroma_log2_weight_denom = w.chroma_log2_denom as u8;
                    param.luma_weight_l0_flag = 1;
                    param.chroma_weight_l0_flag = 1;
                    for (i, &((lw, lo), c)) in w.l0.iter().enumerate().take(32) {
                        param.luma_weight_l0[i] = lw as i16;
                        param.luma_offset_l0[i] = lo as i16;
                        for (j, &(cw, co)) in c.iter().enumerate() {
                            param.chroma_weight_l0[i][j] = cw as i16;
                            param.chroma_offset_l0[i][j] = co as i16;
                        }
                    }
                }
                buffers.push(d.buffer(context, VA_SLICE_PARAMETER_BUFFER, &param, CODEC)?);
                buffers.push(d.buffer_bytes(context, VA_SLICE_DATA_BUFFER, nal, CODEC)?);
            }
            Ok(())
        })();
        if let Err(e) = built {
            d.destroy_buffers(&buffers);
            return Err(e);
        }
        d.render(context, target, &mut buffers, CODEC)?;
        d.sync(target, CODEC)?;

        self.mark(sps, first, RefPic { surface: target, frame_num: first.frame_num, frame_num_wrap: first.frame_num as i32, long_term: None, top, bottom }, poc_msb, frame_num_offset);

        let (width, height) = sps.visible_size();
        let surface_size = (sps.width_in_mbs * 16, sps.height_in_mbs() * 16);
        self.device.download(target, surface_size, sps.crop[0], sps.crop[2], width, height, CODEC)
    }

    /// Reference marking after a picture (8.2.5), and what it leaves for
    /// the next picture's order count.
    fn mark(&mut self, sps: &Sps, slice: &SliceHeader, mut current: RefPic, poc_msb: i32, frame_num_offset: i32) {
        let mut reset = false;
        if slice.nal_ref_idc != 0 {
            if slice.idr {
                if slice.long_term_reference {
                    current.long_term = Some(0);
                    self.max_long_term_frame_idx = Some(0);
                }
            } else if let Some(ops) = &slice.mmcos {
                let current_pic_num = slice.frame_num as i32;
                for op in ops {
                    match *op {
                        Mmco::ForgetShort(diff) => {
                            let pic_num = current_pic_num - (diff as i32 + 1);
                            self.dpb.retain(|r| r.long_term.is_some() || r.frame_num_wrap != pic_num);
                        }
                        Mmco::ForgetLong(n) => self.dpb.retain(|r| r.long_term != Some(n)),
                        Mmco::ShortToLong(diff, idx) => {
                            let pic_num = current_pic_num - (diff as i32 + 1);
                            self.dpb.retain(|r| r.long_term != Some(idx));
                            if let Some(r) = self.dpb.iter_mut().find(|r| r.long_term.is_none() && r.frame_num_wrap == pic_num) {
                                r.long_term = Some(idx);
                            }
                        }
                        Mmco::MaxLong(plus1) => {
                            self.max_long_term_frame_idx = plus1.checked_sub(1);
                            let max = self.max_long_term_frame_idx;
                            self.dpb.retain(|r| r.long_term.is_none_or(|i| max.is_some_and(|m| i <= m)));
                        }
                        Mmco::ForgetAll => {
                            self.dpb.clear();
                            self.max_long_term_frame_idx = None;
                            reset = true;
                        }
                        Mmco::CurrentToLong(idx) => {
                            self.dpb.retain(|r| r.long_term != Some(idx));
                            current.long_term = Some(idx);
                        }
                    }
                }
            } else {
                let limit = sps.max_num_ref_frames.max(1) as usize;
                if self.dpb.len() >= limit
                    && let Some(oldest) = self.dpb.iter().enumerate().filter(|(_, r)| r.long_term.is_none()).min_by_key(|(_, r)| r.frame_num_wrap).map(|(i, _)| i)
                {
                    self.dpb.remove(oldest);
                }
            }
            if reset {
                // After "forget everything" the picture counts as frame 0, its
                // order count rebased to 0.
                let base = current.top.min(current.bottom);
                current.top -= base;
                current.bottom -= base;
                current.frame_num = 0;
                current.frame_num_wrap = 0;
            }
            // A stream that keeps more references than it declared would
            // run us out of surfaces: drop the oldest short-term ones.
            let limit = sps.max_num_ref_frames.max(1) as usize;
            while self.dpb.len() >= limit {
                let Some(oldest) = self.dpb.iter().enumerate().filter(|(_, r)| r.long_term.is_none()).min_by_key(|(_, r)| r.frame_num_wrap).map(|(i, _)| i) else { break };
                self.dpb.remove(oldest);
            }
            if self.dpb.len() < limit {
                self.dpb.push(current);
            }
            self.prev_ref_frame_num = current.frame_num;
            if sps.pic_order_cnt_type == 0 {
                self.poc.prev_msb = if reset { 0 } else { poc_msb };
                self.poc.prev_lsb = if reset { current.top } else { slice.poc_lsb as i32 };
            }
        } else if slice.idr {
            // An IDR is always a reference; nal_ref_idc 0 here is malformed.
            self.prev_ref_frame_num = 0;
        }
        self.poc.prev_frame_num_offset = if reset { 0 } else { frame_num_offset };
        self.poc.prev_frame_num = if reset { 0 } else { slice.frame_num };
    }
}

impl Drop for VaapiH264Decoder {
    fn drop(&mut self) {
        self.close_session();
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

    fn decode(&mut self, data: &[u8]) -> Result<Option<Frame>> {
        let mut picture: Vec<(SliceHeader, Vec<u8>)> = Vec::new();
        let mut params: Option<(Sps, Pps)> = None;
        let mut out = None;
        for nal in h264::split_annex_b(data) {
            match h264::nal_type(nal) {
                Some(h264::NAL_SPS) => {
                    let sps = parse_sps(&unescape(&nal[1..])).map_err(|_| VideoError::new(CODEC, "decode", "unreadable SPS"))?;
                    self.sps.insert(sps.id, sps);
                }
                Some(h264::NAL_PPS) => {
                    let pps = parse_pps(&unescape(&nal[1..])).map_err(|_| VideoError::new(CODEC, "decode", "unreadable PPS"))?;
                    self.pps.insert(pps.id, pps);
                }
                Some(h264::NAL_SLICE | h264::NAL_IDR) => {
                    let unescaped = unescape(nal);
                    let (sps_map, pps_map) = (&self.sps, &self.pps);
                    let (header, sps, pps) = parse_slice_header(&unescaped, |id| {
                        let pps = pps_map.get(&id)?;
                        Some((sps_map.get(&pps.sps_id)?, pps))
                    })
                    .map_err(|e| VideoError::new(CODEC, "decode", e))?;
                    let (sps, pps) = (sps.clone(), pps.clone());
                    // A slice starting at macroblock 0 starts a new picture.
                    if header.first_mb == 0 && !picture.is_empty() {
                        out = Some(self.finish(&mut picture, params.take())?);
                    }
                    params = Some((sps, pps));
                    picture.push((header, nal.to_vec()));
                }
                _ => {}
            }
        }
        if !picture.is_empty() {
            out = Some(self.finish(&mut picture, params.take())?);
        }
        Ok(out)
    }
}

impl VaapiH264Decoder {
    fn finish(&mut self, picture: &mut Vec<(SliceHeader, Vec<u8>)>, params: Option<(Sps, Pps)>) -> Result<Frame> {
        let (sps, pps) = params.ok_or_else(|| VideoError::new(CODEC, "decode", "no parameter sets"))?;
        let slices: Vec<(SliceHeader, &[u8])> = picture.iter().map(|(h, raw)| (h.clone(), raw.as_slice())).collect();
        let result = self.decode_picture(&slices, &sps, &pps);
        picture.clear();
        if result.is_err() {
            self.need_idr = true;
        }
        result
    }
}
