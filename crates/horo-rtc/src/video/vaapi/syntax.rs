//! The H.264 syntax a VA-API decoder needs parsed and an encoder needs
//! written: sequence and picture parameter sets, and slice headers up to
//! the slice data (ITU-T H.264, 7.3).

use super::bits::{BitReader, BitWriter, Bits, OutOfData, escape};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sps {
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub id: u32,
    pub chroma_format_idc: u32,
    pub separate_colour_plane: bool,
    pub bit_depth_luma_minus8: u32,
    pub bit_depth_chroma_minus8: u32,
    pub scaling_matrix_present: bool,
    pub log2_max_frame_num_minus4: u32,
    pub pic_order_cnt_type: u32,
    pub log2_max_poc_lsb_minus4: u32,
    pub delta_pic_order_always_zero: bool,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom_field: i32,
    pub offset_for_ref_frame: Vec<i32>,
    pub max_num_ref_frames: u32,
    pub gaps_in_frame_num_allowed: bool,
    pub width_in_mbs: u32,
    pub height_in_map_units: u32,
    pub frame_mbs_only: bool,
    pub mb_adaptive_frame_field: bool,
    pub direct_8x8_inference: bool,
    /// Left, right, top, bottom, in samples.
    pub crop: [u32; 4],
    /// From the VUI's bitstream restriction, where given.
    pub max_num_reorder_frames: Option<u32>,
}

impl Sps {
    pub fn max_frame_num(&self) -> u32 {
        1 << (self.log2_max_frame_num_minus4 + 4)
    }

    pub fn max_poc_lsb(&self) -> u32 {
        1 << (self.log2_max_poc_lsb_minus4 + 4)
    }

    pub fn height_in_mbs(&self) -> u32 {
        self.height_in_map_units * if self.frame_mbs_only { 1 } else { 2 }
    }

    /// The picture size after cropping.
    pub fn visible_size(&self) -> (u32, u32) {
        let [left, right, top, bottom] = self.crop;
        ((self.width_in_mbs * 16).saturating_sub(left + right), (self.height_in_mbs() * 16).saturating_sub(top + bottom))
    }
}

fn skip_scaling_list(r: &mut BitReader, size: usize) -> Bits<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            next = (last + r.se()? + 256) % 256;
        }
        last = if next == 0 { last } else { next };
    }
    Ok(())
}

fn skip_hrd(r: &mut BitReader) -> Bits<()> {
    let count = r.ue()? + 1;
    r.bits(8)?;
    for _ in 0..count {
        r.ue()?;
        r.ue()?;
        r.flag()?;
    }
    r.bits(20)?;
    Ok(())
}

/// Parse a sequence parameter set (`rbsp` without the NAL header byte).
pub fn parse_sps(rbsp: &[u8]) -> Bits<Sps> {
    let mut r = BitReader::new(rbsp);
    let profile_idc = r.bits(8)? as u8;
    let constraint_flags = r.bits(8)? as u8;
    let level_idc = r.bits(8)? as u8;
    let id = r.ue()?;
    let (mut chroma_format_idc, mut separate_colour_plane, mut bit_depth_luma_minus8, mut bit_depth_chroma_minus8, mut scaling_matrix_present) = (1, false, 0, 0, false);
    if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane = r.flag()?;
        }
        bit_depth_luma_minus8 = r.ue()?;
        bit_depth_chroma_minus8 = r.ue()?;
        r.flag()?; // qpprime_y_zero_transform_bypass_flag
        scaling_matrix_present = r.flag()?;
        if scaling_matrix_present {
            for i in 0..if chroma_format_idc == 3 { 12 } else { 8 } {
                if r.flag()? {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    let log2_max_frame_num_minus4 = r.ue()?;
    let pic_order_cnt_type = r.ue()?;
    let (mut log2_max_poc_lsb_minus4, mut delta_pic_order_always_zero, mut offset_for_non_ref_pic, mut offset_for_top_to_bottom_field) = (0, false, 0, 0);
    let mut offset_for_ref_frame = Vec::new();
    match pic_order_cnt_type {
        0 => log2_max_poc_lsb_minus4 = r.ue()?,
        1 => {
            delta_pic_order_always_zero = r.flag()?;
            offset_for_non_ref_pic = r.se()?;
            offset_for_top_to_bottom_field = r.se()?;
            let cycle = r.ue()?;
            if cycle > 255 {
                return Err(OutOfData);
            }
            for _ in 0..cycle {
                offset_for_ref_frame.push(r.se()?);
            }
        }
        _ => {}
    }
    let max_num_ref_frames = r.ue()?;
    let gaps_in_frame_num_allowed = r.flag()?;
    let width_in_mbs = r.ue()? + 1;
    let height_in_map_units = r.ue()? + 1;
    let frame_mbs_only = r.flag()?;
    let mb_adaptive_frame_field = !frame_mbs_only && r.flag()?;
    let direct_8x8_inference = r.flag()?;
    let mut crop = [0; 4];
    if r.flag()? {
        let (unit_x, unit_y) = match (chroma_format_idc, separate_colour_plane) {
            (0, _) | (_, true) => (1, 2 - u32::from(frame_mbs_only)),
            (1, _) => (2, 2 * (2 - u32::from(frame_mbs_only))),
            (2, _) => (2, 2 - u32::from(frame_mbs_only)),
            _ => (1, 2 - u32::from(frame_mbs_only)),
        };
        crop = [r.ue()? * unit_x, r.ue()? * unit_x, r.ue()? * unit_y, r.ue()? * unit_y];
    }
    let mut max_num_reorder_frames = None;
    // The VUI only matters for its reorder hint; a truncated one is fine.
    let _ = (|| -> Bits<()> {
        if !r.flag()? {
            return Ok(());
        }
        if r.flag()? && r.bits(8)? == 255 {
            r.bits(32)?; // sar
        }
        if r.flag()? {
            r.flag()?; // overscan_appropriate
        }
        if r.flag()? {
            r.bits(4)?;
            if r.flag()? {
                r.bits(24)?;
            }
        }
        if r.flag()? {
            r.ue()?;
            r.ue()?;
        }
        if r.flag()? {
            r.bits(32)?;
            r.bits(32)?;
            r.flag()?;
        }
        let nal_hrd = r.flag()?;
        if nal_hrd {
            skip_hrd(&mut r)?;
        }
        let vcl_hrd = r.flag()?;
        if vcl_hrd {
            skip_hrd(&mut r)?;
        }
        if nal_hrd || vcl_hrd {
            r.flag()?;
        }
        r.flag()?; // pic_struct_present
        if r.flag()? {
            r.flag()?;
            r.ue()?;
            r.ue()?;
            r.ue()?;
            r.ue()?;
            max_num_reorder_frames = Some(r.ue()?);
        }
        Ok(())
    })();
    Ok(Sps {
        profile_idc,
        constraint_flags,
        level_idc,
        id,
        chroma_format_idc,
        separate_colour_plane,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
        scaling_matrix_present,
        log2_max_frame_num_minus4,
        pic_order_cnt_type,
        log2_max_poc_lsb_minus4,
        delta_pic_order_always_zero,
        offset_for_non_ref_pic,
        offset_for_top_to_bottom_field,
        offset_for_ref_frame,
        max_num_ref_frames,
        gaps_in_frame_num_allowed,
        width_in_mbs,
        height_in_map_units,
        frame_mbs_only,
        mb_adaptive_frame_field,
        direct_8x8_inference,
        crop,
        max_num_reorder_frames,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pps {
    pub id: u32,
    pub sps_id: u32,
    pub entropy_coding_mode: bool,
    pub bottom_field_pic_order_in_frame_present: bool,
    pub num_slice_groups: u32,
    pub num_ref_idx_l0_default_active: u32,
    pub num_ref_idx_l1_default_active: u32,
    pub weighted_pred: bool,
    pub weighted_bipred_idc: u32,
    pub pic_init_qp_minus26: i32,
    pub pic_init_qs_minus26: i32,
    pub chroma_qp_index_offset: i32,
    pub deblocking_filter_control_present: bool,
    pub constrained_intra_pred: bool,
    pub redundant_pic_cnt_present: bool,
    pub transform_8x8_mode: bool,
    pub scaling_matrix_present: bool,
    pub second_chroma_qp_index_offset: i32,
}

/// Parse a picture parameter set (`rbsp` without the NAL header byte).
pub fn parse_pps(rbsp: &[u8]) -> Bits<Pps> {
    let mut r = BitReader::new(rbsp);
    let id = r.ue()?;
    let sps_id = r.ue()?;
    let entropy_coding_mode = r.flag()?;
    let bottom_field_pic_order_in_frame_present = r.flag()?;
    let num_slice_groups = r.ue()? + 1;
    if num_slice_groups > 1 {
        // Flexible macroblock ordering: no hardware decodes it; stop here.
        return Ok(Pps {
            id,
            sps_id,
            entropy_coding_mode,
            bottom_field_pic_order_in_frame_present,
            num_slice_groups,
            num_ref_idx_l0_default_active: 1,
            num_ref_idx_l1_default_active: 1,
            weighted_pred: false,
            weighted_bipred_idc: 0,
            pic_init_qp_minus26: 0,
            pic_init_qs_minus26: 0,
            chroma_qp_index_offset: 0,
            deblocking_filter_control_present: false,
            constrained_intra_pred: false,
            redundant_pic_cnt_present: false,
            transform_8x8_mode: false,
            scaling_matrix_present: false,
            second_chroma_qp_index_offset: 0,
        });
    }
    let num_ref_idx_l0_default_active = r.ue()? + 1;
    let num_ref_idx_l1_default_active = r.ue()? + 1;
    let weighted_pred = r.flag()?;
    let weighted_bipred_idc = r.bits(2)?;
    let pic_init_qp_minus26 = r.se()?;
    let pic_init_qs_minus26 = r.se()?;
    let chroma_qp_index_offset = r.se()?;
    let deblocking_filter_control_present = r.flag()?;
    let constrained_intra_pred = r.flag()?;
    let redundant_pic_cnt_present = r.flag()?;
    let (mut transform_8x8_mode, mut scaling_matrix_present, mut second_chroma_qp_index_offset) = (false, false, chroma_qp_index_offset);
    if r.more_rbsp_data() {
        transform_8x8_mode = r.flag()?;
        scaling_matrix_present = r.flag()?;
        if scaling_matrix_present {
            // The lists themselves aren't kept: such streams are refused.
            for i in 0..6 + 2 * u32::from(transform_8x8_mode) {
                if r.flag()? {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
        second_chroma_qp_index_offset = r.se()?;
    }
    Ok(Pps {
        id,
        sps_id,
        entropy_coding_mode,
        bottom_field_pic_order_in_frame_present,
        num_slice_groups,
        num_ref_idx_l0_default_active,
        num_ref_idx_l1_default_active,
        weighted_pred,
        weighted_bipred_idc,
        pic_init_qp_minus26,
        pic_init_qs_minus26,
        chroma_qp_index_offset,
        deblocking_filter_control_present,
        constrained_intra_pred,
        redundant_pic_cnt_present,
        transform_8x8_mode,
        scaling_matrix_present,
        second_chroma_qp_index_offset,
    })
}

/// One `memory_management_control_operation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mmco {
    /// 1: a short-term picture, `difference_of_pic_nums_minus1`, is no longer a reference.
    ForgetShort(u32),
    /// 2: a long-term picture, by `long_term_pic_num`, is no longer a reference.
    ForgetLong(u32),
    /// 3: a short-term picture becomes long-term (`difference_of_pic_nums_minus1`, `long_term_frame_idx`).
    ShortToLong(u32, u32),
    /// 4: `max_long_term_frame_idx_plus1`.
    MaxLong(u32),
    /// 5: every reference forgotten.
    ForgetAll,
    /// 6: the current picture becomes long-term at this index.
    CurrentToLong(u32),
}

/// One `ref_pic_list_modification` entry: `(modification_of_pic_nums_idc, value)`.
pub type RefModification = (u32, u32);

/// One reference's weights: luma (weight, offset), then Cb and Cr.
pub type Weights = ((i32, i32), [(i32, i32); 2]);

#[derive(Debug, Clone, Default)]
pub struct PredWeights {
    pub luma_log2_denom: u32,
    pub chroma_log2_denom: u32,
    /// Per list, per reference: luma (weight, offset), chroma [(weight, offset); 2].
    pub l0: Vec<Weights>,
    pub l1: Vec<Weights>,
}

#[derive(Debug, Clone)]
pub struct SliceHeader {
    pub nal_ref_idc: u8,
    pub idr: bool,
    pub first_mb: u32,
    /// 0 P, 1 B, 2 I, 3 SP, 4 SI.
    pub slice_type: u32,
    pub frame_num: u32,
    pub poc_lsb: u32,
    pub delta_poc_bottom: i32,
    pub delta_poc: [i32; 2],
    pub direct_spatial_mv_pred: bool,
    pub num_ref_idx_l0_active: u32,
    pub num_ref_idx_l1_active: u32,
    pub modifications_l0: Vec<RefModification>,
    pub weights: Option<PredWeights>,
    pub long_term_reference: bool,
    /// `None`: the sliding window.
    pub mmcos: Option<Vec<Mmco>>,
    pub cabac_init_idc: u32,
    pub slice_qp_delta: i32,
    pub disable_deblocking_filter_idc: u32,
    pub slice_alpha_c0_offset_div2: i32,
    pub slice_beta_offset_div2: i32,
    /// Where the slice data starts, in bits of the unescaped NAL unit
    /// counting its header byte (as VA-API's `slice_data_bit_offset`).
    pub data_bit_offset: usize,
}

impl SliceHeader {
    pub fn is_p(&self) -> bool {
        matches!(self.slice_type, 0 | 3)
    }

    pub fn is_b(&self) -> bool {
        self.slice_type == 1
    }

}

fn parse_modifications(r: &mut BitReader) -> Bits<Vec<RefModification>> {
    let mut out = Vec::new();
    if r.flag()? {
        loop {
            let idc = r.ue()?;
            if idc == 3 {
                break;
            }
            if idc > 5 || out.len() > 32 {
                return Err(OutOfData);
            }
            out.push((idc, r.ue()?));
        }
    }
    Ok(out)
}

fn parse_weights(r: &mut BitReader, sps: &Sps, lists: &[u32]) -> Bits<PredWeights> {
    let mut weights = PredWeights { luma_log2_denom: r.ue()?, ..Default::default() };
    let chroma = sps.chroma_format_idc != 0;
    if chroma {
        weights.chroma_log2_denom = r.ue()?;
    }
    let (luma_default, chroma_default) = (1 << weights.luma_log2_denom, 1 << weights.chroma_log2_denom);
    for (list, &count) in lists.iter().enumerate() {
        let mut entries = Vec::new();
        for _ in 0..count {
            let luma = if r.flag()? { (r.se()?, r.se()?) } else { (luma_default, 0) };
            let mut c = [(chroma_default, 0); 2];
            if chroma && r.flag()? {
                for entry in &mut c {
                    *entry = (r.se()?, r.se()?);
                }
            }
            entries.push((luma, c));
        }
        if list == 0 {
            weights.l0 = entries;
        } else {
            weights.l1 = entries;
        }
    }
    Ok(weights)
}

/// Parse a slice header from its whole unescaped NAL unit (header byte
/// included), with the parameter sets it names looked up by `find`.
pub fn parse_slice_header<'a>(nal: &[u8], find: impl Fn(u32) -> Option<(&'a Sps, &'a Pps)>) -> Result<(SliceHeader, &'a Sps, &'a Pps), &'static str> {
    let header = *nal.first().ok_or("empty NAL unit")?;
    let nal_ref_idc = (header >> 5) & 3;
    let idr = header & 0x1f == 5;
    let mut r = BitReader::new(&nal[1..]);
    let short = |_| "slice header cut short";
    let first_mb = r.ue().map_err(short)?;
    let slice_type = r.ue().map_err(short)? % 5;
    let pps_id = r.ue().map_err(short)?;
    let (sps, pps) = find(pps_id).ok_or("slice names a parameter set we haven't had")?;
    (|| -> Bits<(SliceHeader, &'a Sps, &'a Pps)> {
        if sps.separate_colour_plane {
            r.bits(2)?;
        }
        let frame_num = r.bits(sps.log2_max_frame_num_minus4 + 4)?;
        let mut field_pic = false;
        if !sps.frame_mbs_only {
            field_pic = r.flag()?;
            if field_pic {
                r.flag()?; // bottom_field_flag
            }
        }
        if idr {
            r.ue()?; // idr_pic_id
        }
        let (mut poc_lsb, mut delta_poc_bottom, mut delta_poc) = (0, 0, [0; 2]);
        if sps.pic_order_cnt_type == 0 {
            poc_lsb = r.bits(sps.log2_max_poc_lsb_minus4 + 4)?;
            if pps.bottom_field_pic_order_in_frame_present && !field_pic {
                delta_poc_bottom = r.se()?;
            }
        }
        if sps.pic_order_cnt_type == 1 && !sps.delta_pic_order_always_zero {
            delta_poc[0] = r.se()?;
            if pps.bottom_field_pic_order_in_frame_present && !field_pic {
                delta_poc[1] = r.se()?;
            }
        }
        if pps.redundant_pic_cnt_present {
            r.ue()?;
        }
        let mut direct_spatial_mv_pred = false;
        if slice_type == 1 {
            direct_spatial_mv_pred = r.flag()?;
        }
        let (mut num_ref_idx_l0_active, mut num_ref_idx_l1_active) = (pps.num_ref_idx_l0_default_active, pps.num_ref_idx_l1_default_active);
        let (is_p, is_b) = (matches!(slice_type, 0 | 3), slice_type == 1);
        if (is_p || is_b) && r.flag()? {
            num_ref_idx_l0_active = r.ue()? + 1;
            if is_b {
                num_ref_idx_l1_active = r.ue()? + 1;
            }
        }
        if num_ref_idx_l0_active > 32 || num_ref_idx_l1_active > 32 {
            return Err(OutOfData);
        }
        if !is_b {
            num_ref_idx_l1_active = 0;
        }
        if !(is_p || is_b) {
            num_ref_idx_l0_active = 0;
        }
        let mut modifications_l0 = Vec::new();
        if !matches!(slice_type, 2 | 4) {
            modifications_l0 = parse_modifications(&mut r)?;
        }
        if is_b {
            parse_modifications(&mut r)?; // list 1: B slices aren't decoded
        }
        let weights = if (pps.weighted_pred && is_p) || (pps.weighted_bipred_idc == 1 && is_b) {
            let counts = [num_ref_idx_l0_active, num_ref_idx_l1_active];
            Some(parse_weights(&mut r, sps, &counts[..if is_b { 2 } else { 1 }])?)
        } else {
            None
        };
        let (mut long_term_reference, mut mmcos) = (false, None);
        if nal_ref_idc != 0 {
            if idr {
                r.flag()?; // no_output_of_prior_pics_flag
                long_term_reference = r.flag()?;
            } else if r.flag()? {
                let mut ops = Vec::new();
                loop {
                    let op = match r.ue()? {
                        0 => break,
                        1 => Mmco::ForgetShort(r.ue()?),
                        2 => Mmco::ForgetLong(r.ue()?),
                        3 => Mmco::ShortToLong(r.ue()?, r.ue()?),
                        4 => Mmco::MaxLong(r.ue()?),
                        5 => Mmco::ForgetAll,
                        6 => Mmco::CurrentToLong(r.ue()?),
                        _ => return Err(OutOfData),
                    };
                    ops.push(op);
                    if ops.len() > 66 {
                        return Err(OutOfData);
                    }
                }
                mmcos = Some(ops);
            }
        }
        let mut cabac_init_idc = 0;
        if pps.entropy_coding_mode && !matches!(slice_type, 2 | 4) {
            cabac_init_idc = r.ue()?;
        }
        let slice_qp_delta = r.se()?;
        if matches!(slice_type, 3 | 4) {
            if slice_type == 3 {
                r.flag()?;
            }
            r.se()?;
        }
        let (mut disable_deblocking_filter_idc, mut slice_alpha_c0_offset_div2, mut slice_beta_offset_div2) = (0, 0, 0);
        if pps.deblocking_filter_control_present {
            disable_deblocking_filter_idc = r.ue()?;
            if disable_deblocking_filter_idc != 1 {
                slice_alpha_c0_offset_div2 = r.se()?;
                slice_beta_offset_div2 = r.se()?;
            }
        }
        if pps.num_slice_groups > 1 {
            return Err(OutOfData);
        }
        Ok((
            SliceHeader {
                nal_ref_idc,
                idr,
                first_mb,
                slice_type,
                frame_num,
                poc_lsb,
                delta_poc_bottom,
                delta_poc,
                direct_spatial_mv_pred,
                num_ref_idx_l0_active,
                num_ref_idx_l1_active,
                modifications_l0,
                weights,
                long_term_reference,
                mmcos,
                cabac_init_idc,
                slice_qp_delta,
                disable_deblocking_filter_idc,
                slice_alpha_c0_offset_div2,
                slice_beta_offset_div2,
                data_bit_offset: 8 + r.position(),
            },
            sps,
            pps,
        ))
    })()
    .map_err(short)
}

// --- Writing (the encoder's parameter sets) -------------------------------

/// What the encoder's parameter sets say.
#[derive(Debug, Clone, Copy)]
pub struct StreamParams {
    pub level_idc: u8,
    pub width: u32,
    pub height: u32,
    pub width_in_mbs: u32,
    pub height_in_mbs: u32,
    pub log2_max_frame_num_minus4: u32,
    pub log2_max_poc_lsb_minus4: u32,
    pub fps: u32,
}

impl StreamParams {
    /// Cropping to the even size at or above the picture's (4:2:0 crops in pairs).
    pub fn crop(&self) -> (u32, u32) {
        ((self.width_in_mbs * 16 - self.width.next_multiple_of(2)) / 2, (self.height_in_mbs * 16 - self.height.next_multiple_of(2)) / 2)
    }
}

fn nal(header: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1, header];
    out.extend(escape(rbsp));
    out
}

/// A Constrained Baseline SPS (Annex-B, start code included): one
/// reference frame, POC type 0, no reordering.
pub fn write_sps(p: &StreamParams) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.bits(8, 66); // profile_idc: Baseline
    w.bits(8, 0b1100_0000); // constraint_set0 and set1: Constrained Baseline
    w.bits(8, u32::from(p.level_idc));
    w.ue(0); // seq_parameter_set_id
    w.ue(p.log2_max_frame_num_minus4);
    w.ue(0); // pic_order_cnt_type
    w.ue(p.log2_max_poc_lsb_minus4);
    w.ue(1); // max_num_ref_frames
    w.bit(false); // gaps_in_frame_num_value_allowed_flag
    w.ue(p.width_in_mbs - 1);
    w.ue(p.height_in_mbs - 1);
    w.bit(true); // frame_mbs_only_flag
    w.bit(true); // direct_8x8_inference_flag
    let (crop_right, crop_bottom) = p.crop();
    let cropping = crop_right != 0 || crop_bottom != 0;
    w.bit(cropping);
    if cropping {
        w.ue(0);
        w.ue(crop_right);
        w.ue(0);
        w.ue(crop_bottom);
    }
    w.bit(true); // vui_parameters_present_flag
    w.bit(false); // aspect_ratio_info_present_flag
    w.bit(false); // overscan_info_present_flag
    w.bit(false); // video_signal_type_present_flag
    w.bit(false); // chroma_loc_info_present_flag
    w.bit(true); // timing_info_present_flag
    w.bits(32, 1); // num_units_in_tick
    w.bits(32, p.fps * 2); // time_scale
    w.bit(false); // fixed_frame_rate_flag
    w.bit(false); // nal_hrd_parameters_present_flag
    w.bit(false); // vcl_hrd_parameters_present_flag
    w.bit(false); // pic_struct_present_flag
    // The bitstream restriction, so decoders show each picture at once
    // rather than holding some back for reordering.
    w.bit(true);
    w.bit(true); // motion_vectors_over_pic_boundaries_flag
    w.ue(0); // max_bytes_per_pic_denom
    w.ue(0); // max_bits_per_mb_denom
    w.ue(15); // log2_max_mv_length_horizontal
    w.ue(15); // log2_max_mv_length_vertical
    w.ue(0); // max_num_reorder_frames
    w.ue(1); // max_dec_frame_buffering
    nal(0x67, &w.finish())
}

/// The matching PPS (Annex-B): CAVLC, deblocking controls present.
pub fn write_pps() -> Vec<u8> {
    let mut w = BitWriter::new();
    w.ue(0); // pic_parameter_set_id
    w.ue(0); // seq_parameter_set_id
    w.bit(false); // entropy_coding_mode_flag: CAVLC
    w.bit(false); // bottom_field_pic_order_in_frame_present_flag
    w.ue(0); // num_slice_groups_minus1
    w.ue(0); // num_ref_idx_l0_default_active_minus1
    w.ue(0); // num_ref_idx_l1_default_active_minus1
    w.bit(false); // weighted_pred_flag
    w.bits(2, 0); // weighted_bipred_idc
    w.se(0); // pic_init_qp_minus26
    w.se(0); // pic_init_qs_minus26
    w.se(0); // chroma_qp_index_offset
    w.bit(true); // deblocking_filter_control_present_flag
    w.bit(false); // constrained_intra_pred_flag
    w.bit(false); // redundant_pic_cnt_present_flag
    nal(0x68, &w.finish())
}

/// The lowest level whose frame size and macroblock rate fit (Table A-1).
pub fn level_for(width_in_mbs: u32, height_in_mbs: u32, fps: u32) -> u8 {
    let frame = width_in_mbs * height_in_mbs;
    let rate = frame * fps;
    const LEVELS: [(u8, u32, u32); 15] = [
        (10, 99, 1485),
        (11, 396, 3000),
        (12, 396, 6000),
        (13, 396, 11880),
        (20, 396, 11880),
        (21, 792, 19800),
        (22, 1620, 20250),
        (30, 1620, 40500),
        (31, 3600, 108_000),
        (32, 5120, 216_000),
        (40, 8192, 245_760),
        (42, 8704, 522_240),
        (50, 22080, 589_824),
        (51, 36864, 983_040),
        (52, 36864, 2_073_600),
    ];
    LEVELS.iter().find(|&&(_, max_frame, max_rate)| frame <= max_frame && rate <= max_rate).map_or(52, |l| l.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::{h264::split_annex_b, vaapi::bits::unescape};

    #[test]
    fn written_parameter_sets_parse_back() {
        let p = StreamParams { level_idc: 31, width: 639, height: 360, width_in_mbs: 40, height_in_mbs: 23, log2_max_frame_num_minus4: 4, log2_max_poc_lsb_minus4: 4, fps: 30 };
        let sps_nal = write_sps(&p);
        let nals = split_annex_b(&sps_nal);
        assert_eq!(nals[0][0], 0x67);
        let sps = parse_sps(&unescape(&nals[0][1..])).unwrap();
        assert_eq!((sps.profile_idc, sps.constraint_flags, sps.level_idc), (66, 0xc0, 31));
        assert_eq!((sps.width_in_mbs, sps.height_in_mbs()), (40, 23));
        assert_eq!(sps.visible_size(), (640, 360));
        assert_eq!((sps.max_frame_num(), sps.max_poc_lsb(), sps.pic_order_cnt_type), (256, 256, 0));
        assert_eq!(sps.max_num_reorder_frames, Some(0));
        let pps_nal = write_pps();
        let pps = parse_pps(&unescape(&split_annex_b(&pps_nal)[0][1..])).unwrap();
        assert!(!pps.entropy_coding_mode && pps.deblocking_filter_control_present);
        assert_eq!(pps.num_ref_idx_l0_default_active, 1);
    }

    #[test]
    fn slice_header_fields_and_data_offset() {
        let p = StreamParams { level_idc: 30, width: 320, height: 192, width_in_mbs: 20, height_in_mbs: 12, log2_max_frame_num_minus4: 4, log2_max_poc_lsb_minus4: 4, fps: 30 };
        let sps = parse_sps(&unescape(&split_annex_b(&write_sps(&p))[0][1..])).unwrap();
        let pps = parse_pps(&unescape(&split_annex_b(&write_pps())[0][1..])).unwrap();
        // A P slice: first_mb 0, type 5 (P, all slices), pps 0, frame_num 3,
        // poc_lsb 6, no override, no modification, adaptive marking off,
        // qp delta -2, deblocking idc 0 with offsets 0, 0.
        let mut w = BitWriter::new();
        w.ue(0);
        w.ue(5);
        w.ue(0);
        w.bits(8, 3);
        w.bits(8, 6);
        w.bit(false);
        w.bit(false);
        w.bit(false);
        w.se(-2);
        w.ue(0);
        w.se(0);
        w.se(0);
        // ue(0) 1, ue(5) 5, ue(0) 1, 8 + 8, three flags, se(-2) 5, ue(0) 1, se(0) 1, se(0) 1.
        let header_bits = 1 + 5 + 1 + 8 + 8 + 3 + 5 + 1 + 1 + 1;
        let mut nal = vec![0x41];
        nal.extend(w.finish());
        let (slice, ..) = parse_slice_header(&nal, |_| Some((&sps, &pps))).unwrap();
        assert!(slice.is_p() && !slice.idr);
        assert_eq!((slice.frame_num, slice.poc_lsb, slice.slice_qp_delta), (3, 6, -2));
        assert_eq!(slice.num_ref_idx_l0_active, 1);
        assert_eq!(slice.mmcos, None);
        assert_eq!(slice.data_bit_offset, 8 + header_bits);
    }

    #[test]
    fn levels_follow_the_table() {
        assert_eq!(level_for(20, 12, 30), 13);
        assert_eq!(level_for(80, 45, 30), 31);
        assert_eq!(level_for(120, 68, 30), 40);
        assert_eq!(level_for(160, 90, 30), 50);
    }
}
