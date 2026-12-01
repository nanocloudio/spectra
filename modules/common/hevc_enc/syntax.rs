//! Parameter sets, SEI, the slice header, hvcC [spec r03 §4.5, §5, §6] and
//! the slice data of one CTU [spec r03 §8.3].

use super::bits::{BitWriter, Buf, ByteSink};
use super::cabac::Bins;
use super::colour::Dims;
use super::decide::{motion_lists, Unit, CBF_CB, CBF_CR, CBF_Y, INTRA, MERGE, MVP1, NXN, SKIP};
use super::inter::{write_merge_idx, write_mvd};
use super::intra::{candidates, chroma_mode};
use super::loopfilter::SaoCtb;
use super::residual::{scan_idx, write_residual};
use super::tables::{
    CTX_CBF_CHROMA, CTX_CBF_LUMA, CTX_CHROMA_MODE, CTX_CU_SKIP, CTX_MERGE_FLAG, CTX_MVP,
    CTX_PART_MODE, CTX_PRED_MODE, CTX_PREV_INTRA, CTX_RQT_ROOT, CTX_SAO_MERGE, CTX_SAO_TYPE,
    CTX_SPLIT,
};

/// NAL unit types [spec r03 §4.1, §4.3].
pub const NAL_TRAIL_R: u8 = 1;
pub const NAL_IDR_N_LP: u8 = 20;
pub const NAL_VPS: u8 = 32;
pub const NAL_SPS: u8 = 33;
pub const NAL_PPS: u8 = 34;
pub const NAL_SEI_PREFIX: u8 = 39;

/// What the SPS carries beyond the fixed tool set [spec r03 §5.4, §5.5,
/// §5.6].
#[derive(Clone, Copy, Debug)]
pub struct SeqInfo {
    pub level_idc: u8,
    pub d: Dims,
    pub fps_num: u32,
    pub fps_den: u32,
    pub full_range: bool,
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
    /// The signalled HRD `(R, B)` in `cbr`.
    pub hrd: Option<(u32, u32)>,
    /// `P` of [spec r03 §5.3, D-67]: 1 when the configuration can write P
    /// pictures (`gop ≠ 1`), else 0.
    pub p: bool,
    /// The POC lsb width `Lp` [spec r03 §4.2, D-73].
    pub lp: u32,
}

/// `profile_tier_level(1, 0)` [spec r03 §5.1, D-16].
fn ptl<S: ByteSink>(w: &mut BitWriter<S>, level_idc: u8) {
    w.put(0, 2); // general_profile_space
    w.put(0, 1); // general_tier_flag
    w.put(1, 5); // general_profile_idc: Main
    w.put(0x6000_0000, 32); // compatibility flags 1 and 2
    w.put(1, 1); // progressive_source
    w.put(0, 1); // interlaced_source
    w.put(0, 1); // non_packed_constraint
    w.put(1, 1); // frame_only_constraint
    w.put(0, 32); // the 43 constraint/reserved bits …
    w.put(0, 11);
    w.put(0, 1); // general_inbld_flag
    w.put(level_idc as u32, 8);
}

/// The VPS RBSP [spec r03 §5.3]; returns its length.
pub fn vps(level_idc: u8, p: bool, out: &mut [u8]) -> usize {
    let mut w = BitWriter::new(Buf::new(out));
    w.put(0, 4); // vps_video_parameter_set_id
    w.put(1, 1); // vps_base_layer_internal_flag
    w.put(1, 1); // vps_base_layer_available_flag
    w.put(0, 6); // vps_max_layers_minus1
    w.put(0, 3); // vps_max_sub_layers_minus1
    w.put(1, 1); // vps_temporal_id_nesting_flag
    w.put(0xFFFF, 16);
    ptl(&mut w, level_idc);
    w.put(1, 1); // vps_sub_layer_ordering_info_present_flag
    w.ue(p as u32); // vps_max_dec_pic_buffering_minus1[0] = P (D-67)
    w.ue(0);
    w.ue(0);
    w.put(0, 6); // vps_max_layer_id
    w.ue(0); // vps_num_layer_sets_minus1
    w.put(0, 1); // vps_timing_info_present_flag
    w.put(0, 1); // vps_extension_flag
    w.trailing();
    w.sink.len
}

/// The SPS RBSP [spec r03 §5.4–§5.6]; returns its length.
pub fn sps(q: &SeqInfo, out: &mut [u8]) -> usize {
    let d = q.d;
    let mut w = BitWriter::new(Buf::new(out));
    w.put(0, 4); // sps_video_parameter_set_id
    w.put(0, 3); // sps_max_sub_layers_minus1
    w.put(1, 1); // sps_temporal_id_nesting_flag
    ptl(&mut w, q.level_idc);
    w.ue(0); // sps_seq_parameter_set_id
    w.ue(1); // chroma_format_idc
    w.ue(d.wc as u32);
    w.ue(d.hc as u32);
    let window = d.wc != d.we || d.hc != d.he;
    w.put(window as u32, 1);
    if window {
        w.ue(0);
        w.ue(((d.wc - d.we) / 2) as u32);
        w.ue(0);
        w.ue(((d.hc - d.he) / 2) as u32);
    }
    w.ue(0); // bit_depth_luma_minus8
    w.ue(0); // bit_depth_chroma_minus8
    w.ue(q.lp - 4); // log2_max_pic_order_cnt_lsb_minus4 = Lp − 4
    w.put(1, 1); // sps_sub_layer_ordering_info_present_flag
    w.ue(q.p as u32); // sps_max_dec_pic_buffering_minus1[0] = P (D-67)
    w.ue(0);
    w.ue(0);
    w.ue(0); // log2_min_luma_coding_block_size_minus3
    w.ue(2); // log2_diff_max_min_luma_coding_block_size
    w.ue(0); // log2_min_luma_transform_block_size_minus2
    w.ue(3); // log2_diff_max_min_luma_transform_block_size
    w.ue(0); // max_transform_hierarchy_depth_inter
    w.ue(0); // max_transform_hierarchy_depth_intra
    w.put(0, 1); // scaling_list_enabled_flag
    w.put(0, 1); // amp_enabled_flag
    w.put(1, 1); // sample_adaptive_offset_enabled_flag
    w.put(0, 1); // pcm_enabled_flag
    w.ue(q.p as u32); // num_short_term_ref_pic_sets = P
    if q.p {
        // st_ref_pic_set(0) [spec r03 §5.4, D-53]: one negative picture at
        // delta −1, used by the current picture.
        w.ue(1); // num_negative_pics
        w.ue(0); // num_positive_pics
        w.ue(0); // delta_poc_s0_minus1[0]
        w.put(1, 1); // used_by_curr_pic_s0_flag[0]
    }
    w.put(0, 1); // long_term_ref_pics_present_flag
    w.put(0, 1); // sps_temporal_mvp_enabled_flag
    w.put(1, 1); // strong_intra_smoothing_enabled_flag
    w.put(1, 1); // vui_parameters_present_flag
                 // vui_parameters() [spec r03 §5.5].
    w.put(1, 1); // aspect_ratio_info_present_flag
    w.put(1, 8); // aspect_ratio_idc: square
    w.put(0, 1); // overscan_info_present_flag
    w.put(1, 1); // video_signal_type_present_flag
    w.put(5, 3); // video_format: unspecified
    w.put(q.full_range as u32, 1);
    w.put(1, 1); // colour_description_present_flag
    w.put(q.primaries as u32, 8);
    w.put(q.transfer as u32, 8);
    w.put(q.matrix as u32, 8);
    w.put(1, 1); // chroma_loc_info_present_flag
    w.ue(1);
    w.ue(1);
    w.put(0, 1); // neutral_chroma_indication_flag
    w.put(0, 1); // field_seq_flag
    w.put(0, 1); // frame_field_info_present_flag
    w.put(0, 1); // default_display_window_flag
    w.put(1, 1); // vui_timing_info_present_flag
    w.put(q.fps_den, 32); // vui_num_units_in_tick
    w.put(q.fps_num, 32); // vui_time_scale
    w.put(0, 1); // vui_poc_proportional_to_timing_flag
    w.put(q.hrd.is_some() as u32, 1); // vui_hrd_parameters_present_flag
    if let Some((r, b)) = q.hrd {
        // hrd_parameters(1, 0) [spec r03 §5.6].
        w.put(1, 1); // nal_hrd_parameters_present_flag
        w.put(0, 1); // vcl_hrd_parameters_present_flag
        w.put(0, 1); // sub_pic_hrd_params_present_flag
        w.put(0, 4); // bit_rate_scale
        w.put(0, 4); // cpb_size_scale
        w.put(23, 5); // initial_cpb_removal_delay_length_minus1
        w.put(23, 5); // au_cpb_removal_delay_length_minus1
        w.put(23, 5); // dpb_output_delay_length_minus1
        w.put(1, 1); // fixed_pic_rate_general_flag[0]
        w.ue(0); // elemental_duration_in_tc_minus1[0]
        w.ue(0); // cpb_cnt_minus1[0]
        w.ue(r / 64 - 1); // bit_rate_value_minus1[0]
        w.ue(b / 16 - 1); // cpb_size_value_minus1[0]
        w.put(0, 1); // cbr_flag[0]
    }
    w.put(0, 1); // bitstream_restriction_flag
    w.put(0, 1); // sps_extension_present_flag
    w.trailing();
    w.sink.len
}

/// The PPS RBSP [spec r03 §5.7, D-22]; returns its length.
pub fn pps(slices: bool, out: &mut [u8]) -> usize {
    let mut w = BitWriter::new(Buf::new(out));
    w.ue(0); // pps_pic_parameter_set_id
    w.ue(0); // pps_seq_parameter_set_id
    w.put(0, 1); // dependent_slice_segments_enabled_flag
    w.put(0, 1); // output_flag_present_flag
    w.put(0, 3); // num_extra_slice_header_bits
    w.put(0, 1); // sign_data_hiding_enabled_flag
    w.put(0, 1); // cabac_init_present_flag
    w.ue(0); // num_ref_idx_l0_default_active_minus1
    w.ue(0); // num_ref_idx_l1_default_active_minus1
    w.se(0); // init_qp_minus26
    w.put(0, 1); // constrained_intra_pred_flag
    w.put(0, 1); // transform_skip_enabled_flag
    w.put(0, 1); // cu_qp_delta_enabled_flag
    w.se(0); // pps_cb_qp_offset
    w.se(0); // pps_cr_qp_offset
    w.put(0, 1); // pps_slice_chroma_qp_offsets_present_flag
    w.put(0, 1); // weighted_pred_flag
    w.put(0, 1); // weighted_bipred_flag
    w.put(0, 1); // transquant_bypass_enabled_flag
    w.put(0, 1); // tiles_enabled_flag
    w.put(0, 1); // entropy_coding_sync_enabled_flag
    w.put(slices as u32, 1); // pps_loop_filter_across_slices_enabled_flag (D-77)
    w.put(0, 1); // deblocking_filter_control_present_flag
    w.put(0, 1); // pps_scaling_list_data_present_flag
    w.put(0, 1); // lists_modification_present_flag
    w.ue(0); // log2_parallel_merge_level_minus2
    w.put(0, 1); // slice_segment_header_extension_present_flag
    w.put(0, 1); // pps_extension_present_flag
    w.trailing();
    w.sink.len
}

/// The prefix SEI RBSP [spec r03 §5.8, D-50, D-72]: in `cbr` and `vbr` a
/// buffering period with `icrd` and a picture timing message, and at a
/// refresh sweep start a recovery point with `recovery_poc_cnt =
/// recovery`; returns its length.
pub fn sei(icrd: Option<u32>, recovery: Option<u32>, out: &mut [u8]) -> usize {
    let mut w = BitWriter::new(Buf::new(out));
    if let Some(icrd) = icrd {
        w.put(0, 8); // payloadType: buffering_period
        w.put(10, 8); // payloadSize
        w.ue(0); // bp_seq_parameter_set_id
        w.put(0, 1); // irap_cpb_params_present_flag
        w.put(0, 1); // concatenation_flag
        w.put(0, 24); // au_cpb_removal_delay_delta_minus1
        w.put(icrd, 24); // nal_initial_cpb_removal_delay[0]
        w.put(0, 24); // nal_initial_cpb_removal_offset[0]
        w.trailing(); // payload alignment: 1, then 0s
        w.put(1, 8); // payloadType: pic_timing
        w.put(6, 8); // payloadSize
        w.put(0, 24); // au_cpb_removal_delay_minus1
        w.put(0, 24); // pic_dpb_output_delay
    }
    if let Some(cnt) = recovery {
        // recovery_point (payloadType 6, D.2.8 as recalled).
        let bits = se_len(cnt as i32) + 2;
        let size = bits.div_ceil(8);
        w.put(6, 8);
        w.put(size, 8);
        w.se(cnt as i32); // recovery_poc_cnt
        w.put(1, 1); // exact_match_flag
        w.put(0, 1); // broken_link_flag
        if !w.aligned() {
            w.trailing(); // payload alignment
        }
    }
    w.trailing(); // rbsp_trailing_bits
    w.sink.len
}

/// Bits of `se(v)`.
fn se_len(v: i32) -> u32 {
    let k = if v > 0 { 2 * v - 1 } else { -2 * v } as u32 + 1;
    2 * (31 - k.leading_zeros()) + 1
}

/// What the slice segment header carries [spec r03 §6.1].
#[derive(Clone, Copy, Debug)]
pub struct SliceHead {
    pub qp: u32,
    /// `Some(lsb, Lp)` for a P slice.
    pub poc: Option<(u32, u32)>,
    /// The first CTU's address, and the bits of `slice_segment_address`.
    pub address: usize,
    pub address_bits: u32,
    /// A slice cap is in force: SAO off, loop filtering across slices.
    pub capped: bool,
}

/// The slice segment header [spec r03 §6.1] with `byte_alignment()`.
pub fn slice_header<S: ByteSink>(w: &mut BitWriter<S>, h: &SliceHead) {
    w.put((h.address == 0) as u32, 1); // first_slice_segment_in_pic_flag
    if h.poc.is_none() {
        w.put(0, 1); // no_output_of_prior_pics_flag
    }
    w.ue(0); // slice_pic_parameter_set_id
    if h.address != 0 {
        w.put(h.address as u32, h.address_bits); // slice_segment_address
    }
    match h.poc {
        None => w.ue(2), // slice_type: I
        Some((lsb, lp)) => {
            w.ue(1); // slice_type: P
            w.put(lsb, lp); // slice_pic_order_cnt_lsb
            w.put(1, 1); // short_term_ref_pic_set_sps_flag
        }
    }
    let sao = !h.capped as u32;
    w.put(sao, 1); // slice_sao_luma_flag
    w.put(sao, 1); // slice_sao_chroma_flag
    if h.poc.is_some() {
        w.put(0, 1); // num_ref_idx_active_override_flag
        w.ue(0); // five_minus_max_num_merge_cand
    }
    w.se(h.qp as i32 - 26); // slice_qp_delta
    if h.capped {
        w.put(1, 1); // slice_loop_filter_across_slices_enabled_flag (D-77)
    }
    w.trailing(); // byte_alignment()
}

/// The hvcC record [spec r03 §4.5, D-12] from the three framed NAL units
/// (each with its two header bytes, emulation prevention applied, without
/// start code); `None` when `out` is too small.
pub fn hvcc(level_idc: u8, nals: [&[u8]; 3], out: &mut [u8]) -> Option<usize> {
    let head: [u8; 23] = [
        0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, level_idc, 0xF0,
        0x00, 0xFC, 0xFD, 0xF8, 0xF8, 0x00, 0x00, 0x0F, 0x03,
    ];
    let total = 23 + nals.iter().map(|n| 5 + n.len()).sum::<usize>();
    let o = out.get_mut(..total)?;
    o[..23].copy_from_slice(&head);
    let mut at = 23;
    for (ty, n) in [NAL_VPS, NAL_SPS, NAL_PPS].iter().zip(nals.iter()) {
        o[at] = *ty;
        o[at + 1] = 0;
        o[at + 2] = 1;
        o[at + 3..at + 5].copy_from_slice(&(n.len() as u16).to_be_bytes());
        o[at + 5..at + 5 + n.len()].copy_from_slice(n);
        at += 5 + n.len();
    }
    Some(total)
}

// ── slice data [spec r03 §8.3] ──────────────────────────────────────────

/// What the CTU writer reads.
pub struct CtuIn<'a> {
    pub d: Dims,
    pub wctb: usize,
    /// A P slice.
    pub p_slice: bool,
    pub units: &'a [Unit],
    pub lev: &'a [i16],
    /// The current slice's first CTU [spec r03 §7.1].
    pub first_ctb: usize,
    /// SAO syntax present (no slice cap).
    pub sao_on: bool,
    pub sao: &'a SaoCtb,
}

impl CtuIn<'_> {
    #[inline]
    fn unit(&self, x: usize, y: usize) -> Unit {
        self.units[(y >> 2) * (self.d.wc / 4) + (x >> 2)]
    }

    /// [spec r03 §7.2]: a neighbour outside the picture, above in the CTB
    /// row above, or not intra counts as DC.
    /// Whether luma `(x, y)`, left of or above the current block, is
    /// inside the picture and the current slice [spec r03 §7.1].
    fn avail(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && ((y as usize >> 5) * self.wctb + (x as usize >> 5)) >= self.first_ctb
    }

    fn cand(&self, x: usize, y: usize) -> [u32; 3] {
        let mode = |u: Unit| {
            if u.flags & INTRA != 0 {
                u.mode as u32
            } else {
                1
            }
        };
        let a = if self.avail(x as i32 - 1, y as i32) {
            mode(self.unit(x - 1, y))
        } else {
            1
        };
        let b = if y & 31 != 0 {
            mode(self.unit(x, y - 1))
        } else {
            1
        };
        candidates(a, b)
    }
}

/// `coding_tree_unit()` of the CTB `(rx, ry)`: `sao` and the coding
/// quadtree [spec r03 §8.3.1].
pub fn write_ctu<B: Bins>(b: &mut B, c: &CtuIn<'_>, rx: usize, ry: usize) {
    if c.sao_on {
        write_sao(b, c.sao, rx, ry);
    }
    cqt(b, c, 32 * rx, 32 * ry, 5, 0);
}

/// `sao(rx, ry)` [spec r03 §8.3.1].
fn write_sao<B: Bins>(b: &mut B, p: &SaoCtb, rx: usize, ry: usize) {
    if rx > 0 {
        b.regular(CTX_SAO_MERGE, 0);
    }
    if ry > 0 {
        b.regular(CTX_SAO_MERGE, 0);
    }
    for c in 0..3 {
        if c < 2 {
            match p.ty[c] {
                0 => b.regular(CTX_SAO_TYPE, 0),
                t => {
                    b.regular(CTX_SAO_TYPE, 1);
                    b.bypass((t == 2) as u32);
                }
            }
        }
        if p.ty[c] == 0 {
            continue;
        }
        for &o in &p.off[c] {
            let v = o.unsigned_abs() as u32;
            b.bypass_bits((1 << v) - 1, v);
            if v < 7 {
                b.bypass(0);
            }
        }
        if p.ty[c] == 1 {
            for &o in &p.off[c] {
                if o != 0 {
                    b.bypass((o < 0) as u32);
                }
            }
            b.bypass_bits(p.cls[c] as u32, 5);
        } else if c < 2 {
            b.bypass_bits(p.cls[c] as u32, 2);
        }
    }
}

/// `coding_quadtree` [spec r03 §8.3.2].
fn cqt<B: Bins>(b: &mut B, c: &CtuIn<'_>, x0: usize, y0: usize, log2: u32, depth: u32) {
    let s = 1usize << log2;
    let split = if x0 + s <= c.d.wc && y0 + s <= c.d.hc && log2 > 3 {
        let split = (c.unit(x0, y0).log2 as u32) < log2;
        let (xi, yi) = (x0 as i32, y0 as i32);
        let cl = c.avail(xi - 1, yi) && 5 - c.unit(x0 - 1, y0).log2 as u32 > depth;
        let ca = c.avail(xi, yi - 1) && 5 - c.unit(x0, y0 - 1).log2 as u32 > depth;
        b.regular(CTX_SPLIT + cl as usize + ca as usize, split as u32);
        split
    } else {
        log2 > 3
    };
    if split {
        let h = s / 2;
        for q in 0..4 {
            let (qx, qy) = (x0 + (q & 1) * h, y0 + (q >> 1) * h);
            if qx < c.d.wc && qy < c.d.hc {
                cqt(b, c, qx, qy, log2 - 1, depth + 1);
            }
        }
    } else {
        coding_unit(b, c, x0, y0, log2);
    }
}

/// `coding_unit` in a P slice [spec r03 §8.5.1]; intra CUs continue with
/// §8.3.3's syntax.
fn coding_unit<B: Bins>(b: &mut B, c: &CtuIn<'_>, x0: usize, y0: usize, log2: u32) {
    let u = c.unit(x0, y0);
    if c.p_slice {
        let skip = |x: usize, y: usize| c.unit(x, y).flags & SKIP != 0;
        let (xi, yi) = (x0 as i32, y0 as i32);
        let inc = (c.avail(xi - 1, yi) && skip(x0 - 1, y0)) as usize
            + (c.avail(xi, yi - 1) && skip(x0, y0 - 1)) as usize;
        b.regular(CTX_CU_SKIP + inc, (u.flags & SKIP != 0) as u32);
        if u.flags & SKIP != 0 {
            write_merge_idx(b, u.midx as u32);
            return;
        }
        let intra = u.flags & INTRA != 0;
        b.regular(CTX_PRED_MODE, intra as u32);
        if !intra {
            inter_cu(b, c, u, x0, y0, log2);
            return;
        }
    }
    intra_cu(b, c, u, x0, y0, log2);
}

/// The inter part of a P-slice `coding_unit` [spec r03 §8.5.1–§8.5.3].
fn inter_cu<B: Bins>(b: &mut B, c: &CtuIn<'_>, u: Unit, x0: usize, y0: usize, log2: u32) {
    b.regular(CTX_PART_MODE, 1); // PART_2Nx2N
    let merged = u.flags & MERGE != 0;
    b.regular(CTX_MERGE_FLAG, merged as u32);
    let (cbf_y, cbf_cb, cbf_cr) = (
        u.flags & CBF_Y != 0,
        u.flags & CBF_CB != 0,
        u.flags & CBF_CR != 0,
    );
    if merged {
        write_merge_idx(b, u.midx as u32);
    } else {
        let s = 1usize << log2;
        let (_, mvp) = motion_lists(c.units, &c.d, c.wctb, x0, y0, s, c.first_ctb);
        let flag = u.flags & MVP1 != 0;
        let pr = mvp[flag as usize];
        write_mvd(b, (u.mv[0] as i32 - pr.0, u.mv[1] as i32 - pr.1));
        b.regular(CTX_MVP, flag as u32);
        let root = cbf_y || cbf_cb || cbf_cr;
        b.regular(CTX_RQT_ROOT, root as u32);
        if !root {
            return;
        }
    }
    b.regular(CTX_CBF_CHROMA, cbf_cb as u32);
    b.regular(CTX_CBF_CHROMA, cbf_cr as u32);
    if cbf_cb || cbf_cr {
        b.regular(CTX_CBF_LUMA + 1, cbf_y as u32);
    }
    let wc = c.d.wc;
    if cbf_y {
        write_residual(b, &c.lev[y0 * wc + x0..], wc, log2, true, 0);
    }
    let log2c = if log2 == 3 { 2 } else { log2 - 1 };
    let (cw, ysz, csz) = (wc / 2, c.d.ysz(), c.d.csz());
    let at = (y0 / 2) * cw + x0 / 2;
    if cbf_cb {
        write_residual(b, &c.lev[ysz + at..], cw, log2c, false, 0);
    }
    if cbf_cr {
        write_residual(b, &c.lev[ysz + csz + at..], cw, log2c, false, 0);
    }
}

/// An intra `coding_unit` [spec r03 §8.3.3] from `part_mode` on.
fn intra_cu<B: Bins>(b: &mut B, c: &CtuIn<'_>, u: Unit, x0: usize, y0: usize, log2: u32) {
    let nxn = u.flags & NXN != 0;
    if log2 == 3 {
        b.regular(CTX_PART_MODE, !nxn as u32);
    }
    let (n, count) = if nxn { (4, 4) } else { (1usize << log2, 1) };
    let mut idx = [0u32; 4];
    let mut modes = [0u32; 4];
    for k in 0..count {
        let (x, y) = (x0 + (k & 1) * n, y0 + (k >> 1) * n);
        let cand = c.cand(x, y);
        let m = c.unit(x, y).mode as u32;
        modes[k] = m;
        idx[k] = match cand.iter().position(|&v| v == m) {
            Some(i) => i as u32,
            None => 3 + m - cand.iter().filter(|&&v| v < m).count() as u32,
        };
        b.regular(CTX_PREV_INTRA, (idx[k] < 3) as u32);
    }
    for &i in idx.iter().take(count) {
        match i {
            0 => b.bypass(0),
            1 => b.bypass_bits(2, 2),
            2 => b.bypass_bits(3, 2),
            r => b.bypass_bits(r - 3, 5),
        }
    }
    let cidx = u.cidx as u32;
    if cidx == 4 {
        b.regular(CTX_CHROMA_MODE, 0);
    } else {
        b.regular(CTX_CHROMA_MODE, 1);
        b.bypass_bits(cidx, 2);
    }
    let (cbf_cb, cbf_cr) = (u.flags & CBF_CB != 0, u.flags & CBF_CR != 0);
    b.regular(CTX_CBF_CHROMA, cbf_cb as u32);
    b.regular(CTX_CBF_CHROMA, cbf_cr as u32);
    let wc = c.d.wc;
    let log2n = if nxn { 2 } else { log2 };
    for (k, &mode) in modes.iter().enumerate().take(count) {
        let (x, y) = (x0 + (k & 1) * n, y0 + (k >> 1) * n);
        let cbf = c.unit(x, y).flags & CBF_Y != 0;
        b.regular(CTX_CBF_LUMA + !nxn as usize, cbf as u32);
        if cbf {
            write_residual(
                b,
                &c.lev[y * wc + x..],
                wc,
                log2n,
                true,
                scan_idx(log2n, true, mode),
            );
        }
    }
    let log2c = if log2 == 3 { 2 } else { log2 - 1 };
    let mc = chroma_mode(cidx, modes[0]);
    let scan = scan_idx(log2c, false, mc);
    let (cw, ysz, csz) = (wc / 2, c.d.ysz(), c.d.csz());
    let at = (y0 / 2) * cw + x0 / 2;
    if cbf_cb {
        write_residual(b, &c.lev[ysz + at..], cw, log2c, false, scan);
    }
    if cbf_cr {
        write_residual(b, &c.lev[ysz + csz + at..], cw, log2c, false, scan);
    }
}
