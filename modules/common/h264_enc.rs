//! `h264_enc` — H.264 Constrained Baseline encoder core.
//!
//! Implements the released specification
//! `.context/clean_room/h264_enc/spec/h264_enc_r02_released.md` (cited as
//! `[spec r02 §x.y]`), which supersedes r01 with no conditions on
//! conformance, read with its release header's two errata (`frame_num` is
//! `Lf` bits, §6.1; the inter rounding, elimination and guard apply to every
//! partitioned type, §8.2).
//!
//! VideoRaster frames in (assembled RGB surfaces), H.264 access units out:
//! I and P slices, CAVLC, one reference frame, deblocking on; presets
//! `fast`, `balanced` and `thorough` (16x8, 8x16 and 8x8 partitions); `cqp`,
//! an HRD-conformant `cbr`, and `vbr` (constant QP under a peak-rate HRD);
//! every access unit held to its level's MinCR cap; intra refresh with an
//! exact recovery guarantee. Every byte is a pure function of the
//! parameters, the frames and the control calls [spec r02 §14]; work is
//! resumable at every macroblock (`Encoder::step`), so slicing never changes
//! the bytes [spec r02 §15.2].
//!
//! `no_std`, no allocation (the caller passes every buffer, sized by the
//! `*_capacity` functions), integer only, no 64-bit division (only
//! [`udiv64`]'s shift-and-subtract), no `unsafe`.
//!
//! # Provenance (rfc_encode §3.3)
//!
//! | Part | Source | Licence / lineage |
//! |---|---|---|
//! | Decision layer: colour conversion, mode and partition decision, motion search, quantisation, elimination, legalisation, slicing, levels and caps, rate control, HRD, refresh, parameter-set and SEI content (`colour.rs`, `mb.rs`, this file) | Released spec r02 (clean room, Team A → gatekeeper → Team B) | Spectra, Apache-2.0 |
//! | Bitstream syntax, intra/inter prediction, motion vector prediction, scaling and inverse transform, deblocking (`bits.rs`, `cavlc.rs`, `pred.rs`, `transform.rs`, `deblock.rs`, `mb.rs`) | Written by Team B from ITU-T H.264 clauses | Spectra, Apache-2.0 |
//! | CAVLC codeword tables (`tables.rs`: coeff_token, total_zeros, run_before) | Derived mechanically by inverting the in-tree h264bsd decoder port's decoding tables (`modules/app/codec/video/h264/cavlc.rs`) | h264bsd (Android/On2), Apache-2.0 |
//! | Deblocking α/β/tC0 and coded_block_pattern tables (`tables.rs`) | Copied from the h264bsd port (`deblock.rs`, `mod.rs`) | h264bsd, Apache-2.0 |
//!
//! No H.264 encoder's source was read (Team B attestation,
//! `.context/clean_room/h264_enc/roster.md`).

#[path = "h264_enc/bits.rs"]
pub mod bits;
#[path = "h264_enc/cavlc.rs"]
pub mod cavlc;
#[path = "h264_enc/colour.rs"]
pub mod colour;
#[path = "h264_enc/deblock.rs"]
pub mod deblock;
#[path = "h264_enc/mb.rs"]
pub mod mb;
#[path = "h264_enc/pred.rs"]
pub mod pred;
#[path = "h264_enc/tables.rs"]
pub mod tables;
#[path = "h264_enc/transform.rs"]
pub mod transform;

use bits::{write_nal, BitWriter};
use colour::{Matrix, Range, Surface};
use mb::{Choice, Coded, Geo, MbIn, PicParams, Work};
use tables::{level_d, Level, LAMBDA, LEVELS, QPC, RC_DELTA};

/// `log2_max_mv_length_horizontal` / `_vertical` [spec r02 §5.4, D-20, C-1]:
/// every vector lies within ±32 samples, so ±256 quarter samples.
pub const LOG2_MAX_MV_LENGTH: u32 = 8;

/// Macroblock kinds [spec r02 §7.1].
pub const I4: u8 = 1;
pub const I16: u8 = 2;
pub const P16: u8 = 3;
pub const SKIP: u8 = 4;
pub const PCM: u8 = 5;
pub const P16X8: u8 = 6;
pub const P8X16: u8 = 7;
pub const P8X8: u8 = 8;

#[inline]
pub fn is_intra(kind: u8) -> bool {
    kind == I4 || kind == I16 || kind == PCM
}

/// Every inter type, P_Skip included.
#[inline]
pub fn is_inter(kind: u8) -> bool {
    kind == P16 || kind == SKIP || kind == P16X8 || kind == P8X16 || kind == P8X8
}

/// Per-MB state kept across the picture and into the next
/// [spec r02 §7.1, §15.1].
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct MbState {
    pub kind: u8,
    /// QP for deblocking: the picture's, 0 for I_PCM (8.7.2).
    pub qp: u8,
    /// The previous picture's kind and quadrant-0 vector at this address
    /// (D-34 item 4).
    pub prev_kind: u8,
    pub _pad: u8,
    /// One vector per 8x8 quadrant, raster order.
    pub mv: [[i16; 2]; 4],
    pub prev_mv: [i16; 2],
    pub modes: [u8; 16],
    /// TotalCoeff: 16 luma by blkIdx, then Cb 0..3, Cr 0..3 [spec r02 §9.3].
    pub nz: [u8; 24],
}

// ── parameters [spec r02 §2.2] ────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Preset {
    Fast,
    Balanced,
    Thorough,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RateControl {
    Cqp,
    Cbr,
    Vbr,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Packing {
    AnnexB,
    Length,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Primaries {
    Bt709,
    Bt601,
    Unspecified,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transfer {
    Bt709,
    Bt601,
    Srgb,
    Unspecified,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Latency {
    Offline,
    Low,
}

/// The encoder's parameters [spec r02 §2.2].
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub preset: Preset,
    pub rate_control: RateControl,
    pub qp_i: u8,
    pub qp_p: u8,
    /// `cbr` target, bit/s (0 = unset).
    pub bitrate: u32,
    /// The HRD rate; in `cbr` 0 = `bitrate`; required in `vbr`.
    pub max_bitrate: u32,
    /// CPB size, bits (0 = unset).
    pub buffer_size: u32,
    pub qp_min: u8,
    pub qp_max: u8,
    /// `None`: the latency's default (300 offline, 0 low) [spec r02 §2.2].
    pub gop: Option<u32>,
    pub intra_refresh: u32,
    pub latency: Latency,
    pub slice_max_bytes: u32,
    pub packing: Packing,
    pub fps_num: u32,
    pub fps_den: u32,
    pub matrix: Matrix,
    pub range: Range,
    pub primaries: Primaries,
    pub transfer: Transfer,
    /// 0 = `auto`, else a level_idc of Table 5-1.
    pub level: u8,
    pub max_payload: u32,
}

impl Config {
    /// The defaults of [spec r02 §2.2].
    pub const fn defaults() -> Self {
        Self {
            preset: Preset::Balanced,
            rate_control: RateControl::Cqp,
            qp_i: 24,
            qp_p: 26,
            bitrate: 0,
            max_bitrate: 0,
            buffer_size: 0,
            qp_min: 10,
            qp_max: 51,
            gop: None,
            intra_refresh: 0,
            latency: Latency::Offline,
            slice_max_bytes: 0,
            packing: Packing::AnnexB,
            fps_num: 30,
            fps_den: 1,
            matrix: Matrix::Bt709,
            range: Range::Limited,
            primaries: Primaries::Bt709,
            transfer: Transfer::Bt709,
            level: 0,
            max_payload: 65518,
        }
    }

    pub fn gop(&self) -> u32 {
        match (self.gop, self.latency) {
            (Some(g), _) => g,
            (None, Latency::Offline) => 300,
            (None, Latency::Low) => 0,
        }
    }

    fn max_rate(&self) -> u32 {
        if self.max_bitrate == 0 {
            self.bitrate
        } else {
            self.max_bitrate
        }
    }

    fn has_hrd(&self) -> bool {
        self.rate_control != RateControl::Cqp
    }

    /// The signalled HRD `(R, B)` in `cbr` and `vbr` [spec r02 §11.2.1].
    fn hrd(&self) -> Option<(u32, u32)> {
        if self.has_hrd() {
            Some(hrd_rb(self.max_rate(), self.buffer_size))
        } else {
            None
        }
    }

    /// Refuse what [spec r02 §2.2] refuses at configuration.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let e = ConfigError;
        let rate_ok = |v: u32| (1000..=960_000_000).contains(&v);
        if self.qp_i > 51 || self.qp_p > 51 || self.qp_min > self.qp_max || self.qp_max > 51 {
            return Err(e);
        }
        if self.gop() > 0x7FFF_FFFF {
            return Err(e);
        }
        if self.intra_refresh == 1 || self.intra_refresh > 4096 {
            return Err(e);
        }
        if self.intra_refresh > 0 && self.gop() > 0 {
            return Err(e);
        }
        if self.slice_max_bytes != 0 && !(64..=65535).contains(&self.slice_max_bytes) {
            return Err(e);
        }
        if !(1..=65535).contains(&self.fps_num) || !(1..=65535).contains(&self.fps_den) {
            return Err(e);
        }
        // No level admits more than 300 frames a second [spec r02 §5.2.1].
        if self.fps_num as u64 > 300 * self.fps_den as u64 {
            return Err(e);
        }
        if !(64..=65518).contains(&self.max_payload) {
            return Err(e);
        }
        if self.level != 0 && !LEVELS.iter().any(|l| l.idc == self.level) {
            return Err(e);
        }
        match self.rate_control {
            RateControl::Cqp => {}
            RateControl::Cbr => {
                let m = self.max_rate();
                if !rate_ok(self.bitrate) || !rate_ok(m) || m < self.bitrate {
                    return Err(e);
                }
            }
            RateControl::Vbr => {
                if !rate_ok(self.max_bitrate) {
                    return Err(e);
                }
            }
        }
        if let Some((r, b)) = self.hrd() {
            if !rate_ok(self.buffer_size) {
                return Err(e);
            }
            // [spec r02 §11.2.1, D-43]: `icrd0` must fit its 24-bit field.
            let icrd0 = udiv64(90_000 * b as u64, r).0;
            if !(1..=0xFF_FFFF).contains(&icrd0) {
                return Err(e);
            }
        }
        Ok(())
    }
}

/// A refused configuration.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ConfigError;

/// Signalled `R`, `B` [spec r02 §11.2.1].
fn hrd_rb(max_bitrate: u32, buffer_size: u32) -> (u32, u32) {
    ((max_bitrate >> 6) << 6, (buffer_size >> 4) << 4)
}

/// `(R, B, icrd0)` of [spec r02 §11.2.1] for `max_bitrate`, `buffer_size`
/// (§18.11); configuration refuses `icrd0` outside `[1, 2^24 − 1]`.
pub fn icrd0_of(max_bitrate: u32, buffer_size: u32) -> (u32, u32, u64) {
    let (r, b) = hrd_rb(max_bitrate, buffer_size);
    (r, b, udiv64(90_000 * b as u64, r.max(1)).0)
}

// ── integer helpers [spec r02 §0.3, §14] ──────────────────────────────────

/// `udiv64(n, d)` [spec r02 §0.3]: `(n div d, n mod d)` by sixty-four passes
/// of shift-and-subtract; `d` in `[1, 2^32)`.
pub fn udiv64(n: u64, d: u32) -> (u64, u64) {
    let d = d as u64;
    let (mut q, mut r, mut n) = (0u64, 0u64, n);
    let mut i = 0;
    while i < 64 {
        r = (r << 1) | (n >> 63);
        n <<= 1;
        q <<= 1;
        if r >= d {
            r -= d;
            q |= 1;
        }
        i += 1;
    }
    (q, r)
}

/// `ilog2(v)` for `v ≥ 1` [spec r02 §0.3].
fn ilog2(v: u64) -> i32 {
    63 - v.leading_zeros() as i32
}

// ── level [spec r02 §5.2] ─────────────────────────────────────────────────

/// Whether level `l` qualifies for an `mbw × mbh` picture at
/// `fps_num/fps_den`, with the signalled HRD `(R, B)` [spec r02 §5.2.1].
pub fn qualifies(
    l: &Level,
    mbw: u32,
    mbh: u32,
    fps_num: u32,
    fps_den: u32,
    hrd: Option<(u32, u32)>,
) -> bool {
    let fs = (mbw * mbh) as u64;
    let d = level_d(l.idc) as u64;
    fs <= l.max_fs as u64
        && (mbw as u64) * (mbw as u64) <= 8 * l.max_fs as u64
        && (mbh as u64) * (mbh as u64) <= 8 * l.max_fs as u64
        && fs * fps_num as u64 <= l.max_mbps as u64 * fps_den as u64
        && fs <= l.max_dpb_mbs as u64
        && fps_num as u64 <= d * fps_den as u64
        && match hrd {
            Some((r, b)) => {
                r as u64 <= 1200 * l.max_br as u64 && b as u64 <= 1200 * l.max_cpb as u64
            }
            None => true,
        }
}

/// The stream's level [spec r02 §5.2.1, D-19, D-66]: the first qualifying
/// entry (`level = 0`, auto) or the explicit one if it qualifies; `None`
/// when none does.
pub fn choose_level(
    level: u8,
    mbw: u32,
    mbh: u32,
    fps_num: u32,
    fps_den: u32,
    hrd: Option<(u32, u32)>,
) -> Option<&'static Level> {
    LEVELS
        .iter()
        .find(|l| (level == 0 || l.idc == level) && qualifies(l, mbw, mbh, fps_num, fps_den, hrd))
}

/// The access-unit caps `(cap0, capn)` in bytes [spec r02 §5.2.2].
pub fn au_caps(l: &Level, fs: u32, fps_num: u32, fps_den: u32) -> (u32, u32) {
    let d = level_d(l.idc);
    let m0 = (fs as u64 * d as u64).max(l.max_mbps as u64);
    let cap0 = udiv64(384 * m0, d * l.min_cr).0;
    let capn = udiv64(384 * l.max_mbps as u64 * fps_den as u64, fps_num * l.min_cr).0;
    (cap0 as u32, capn.min(u32::MAX as u64) as u32)
}

/// The slice limit `Smax` [spec r02 §6.2]; 0 when unlimited.
pub fn slice_limit(l: &Level, fs: u32) -> u32 {
    if l.slice_rate == 0 {
        return 0;
    }
    let d = level_d(l.idc);
    let m = (fs as u64 * d as u64).max(l.max_mbps as u64);
    udiv64(m, d * l.slice_rate).0 as u32
}

// ── refresh geometry [spec r02 §12.3] ─────────────────────────────────────

/// The refresh wave's per-stream constants.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wave {
    pub cpf: u32,
    pub sweep: u32,
    /// `log2_max_frame_num` [spec r02 §4.2].
    pub lf: u32,
}

/// One refresh picture's geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Band {
    pub b0: u32,
    pub b1: u32,
    /// Clean columns `[0, clean)` (0 when `j = 0`).
    pub clean: u32,
    /// `XL` (meaningful when `clean > 0` or `j ≥ 1`).
    pub xl: i32,
    /// The column whose block 5 avoids modes 3 and 7, if any.
    pub no37: Option<u32>,
    /// `j = 0`: a sweep start (recovery point).
    pub start: bool,
}

/// The wave for `mbw` MB columns and period `p` (> 0).
pub fn wave(mbw: u32, p: u32) -> Wave {
    let cpf = div_ceil(mbw, p);
    let sweep = div_ceil(mbw, cpf);
    let mut lf = 4;
    while (1u32 << lf) < sweep {
        lf += 1;
    }
    Wave { cpf, sweep, lf }
}

/// The band of P picture `k = since_idr ≥ 1`.
pub fn band(w: &Wave, mbw: u32, k: u32) -> Band {
    let j = rem(k - 1, w.sweep);
    let b0 = if j == 0 { 0 } else { j * w.cpf - 1 };
    let b1 = mbw.min((j + 1) * w.cpf);
    Band {
        b0,
        b1,
        clean: if j == 0 { 0 } else { b0 },
        xl: 16 * (j * w.cpf) as i32 - 4,
        no37: if b1 < mbw { Some(b1 - 1) } else { None },
        start: j == 0,
    }
}

// ── parameter sets and SEI [spec r02 §5] ──────────────────────────────────

/// What an SPS depends on.
#[derive(Clone, Copy)]
struct SeqInfo {
    level_idc: u8,
    lf: u32,
    mbw: u32,
    mbh: u32,
    crop_right: u32,
    crop_bottom: u32,
    fps_num: u32,
    fps_den: u32,
    full_range: bool,
    primaries: u8,
    transfer: u8,
    matrix: u8,
    /// `cbr`, `vbr`: signalled `(R, B)`.
    hrd: Option<(u32, u32)>,
}

/// The SPS RBSP [spec r02 §5.3–§5.5].
fn sps_rbsp(s: &SeqInfo, out: &mut [u8]) -> usize {
    let mut w = BitWriter::new(out);
    w.put(66, 8); // profile_idc
    w.put(0xC0, 8); // constraint_set0 and constraint_set1 (§5.1)
    w.put(s.level_idc as u32, 8);
    w.ue(0); // seq_parameter_set_id
    w.ue(s.lf - 4); // log2_max_frame_num_minus4 (§4.2)
    w.ue(2); // pic_order_cnt_type
    w.ue(1); // max_num_ref_frames
    w.bit(false); // gaps_in_frame_num_value_allowed_flag
    w.ue(s.mbw - 1);
    w.ue(s.mbh - 1);
    w.bit(true); // frame_mbs_only_flag
    w.bit(true); // direct_8x8_inference_flag
    let crop = s.crop_right != 0 || s.crop_bottom != 0;
    w.bit(crop);
    if crop {
        w.ue(0);
        w.ue(s.crop_right);
        w.ue(0);
        w.ue(s.crop_bottom);
    }
    w.bit(true); // vui_parameters_present_flag
                 // VUI (E.1.1) [spec r02 §5.4].
    w.bit(true); // aspect_ratio_info_present_flag
    w.put(1, 8); // aspect_ratio_idc: 1:1
    w.bit(false); // overscan_info_present_flag
    w.bit(true); // video_signal_type_present_flag
    w.put(5, 3); // video_format: unspecified
    w.bit(s.full_range);
    w.bit(true); // colour_description_present_flag
    w.put(s.primaries as u32, 8);
    w.put(s.transfer as u32, 8);
    w.put(s.matrix as u32, 8);
    w.bit(true); // chroma_loc_info_present_flag
    w.ue(1);
    w.ue(1);
    w.bit(true); // timing_info_present_flag
    w.put(s.fps_den, 32);
    w.put(2 * s.fps_num, 32);
    w.bit(true); // fixed_frame_rate_flag
    w.bit(s.hrd.is_some()); // nal_hrd_parameters_present_flag
    if let Some((r, b)) = s.hrd {
        // hrd_parameters (E.1.2) [spec r02 §5.5].
        w.ue(0); // cpb_cnt_minus1
        w.put(0, 4); // bit_rate_scale
        w.put(0, 4); // cpb_size_scale
        w.ue((r >> 6) - 1);
        w.ue((b >> 4) - 1);
        w.bit(false); // cbr_flag
        w.put(23, 5); // initial_cpb_removal_delay_length_minus1
        w.put(23, 5); // cpb_removal_delay_length_minus1
        w.put(23, 5); // dpb_output_delay_length_minus1
        w.put(24, 5); // time_offset_length
    }
    w.bit(false); // vcl_hrd_parameters_present_flag
    if s.hrd.is_some() {
        w.bit(false); // low_delay_hrd_flag
    }
    w.bit(false); // pic_struct_present_flag
    w.bit(true); // bitstream_restriction_flag
    w.bit(true); // motion_vectors_over_pic_boundaries_flag
    w.ue(0); // max_bytes_per_pic_denom
    w.ue(0); // max_bits_per_mb_denom
    w.ue(LOG2_MAX_MV_LENGTH);
    w.ue(LOG2_MAX_MV_LENGTH);
    w.ue(0); // max_num_reorder_frames
    w.ue(1); // max_dec_frame_buffering
    w.trailing();
    w.bytes()
}

/// The PPS RBSP [spec r02 §5.6].
fn pps_rbsp(out: &mut [u8]) -> usize {
    let mut w = BitWriter::new(out);
    w.ue(0); // pic_parameter_set_id
    w.ue(0); // seq_parameter_set_id
    w.bit(false); // entropy_coding_mode_flag
    w.bit(false); // bottom_field_pic_order_in_frame_present_flag
    w.ue(0); // num_slice_groups_minus1
    w.ue(0); // num_ref_idx_l0_default_active_minus1
    w.ue(0); // num_ref_idx_l1_default_active_minus1
    w.bit(false); // weighted_pred_flag
    w.put(0, 2); // weighted_bipred_idc
    w.se(0); // pic_init_qp_minus26
    w.se(0); // pic_init_qs_minus26
    w.se(0); // chroma_qp_index_offset
    w.bit(false); // deblocking_filter_control_present_flag
    w.bit(false); // constrained_intra_pred_flag
    w.bit(false); // redundant_pic_cnt_present_flag
    w.trailing();
    w.bytes()
}

/// Append one SEI message: type, size, payload (D.1.1) [spec r02 §5.7].
fn sei_message(w: &mut BitWriter<'_>, ty: u32, payload: &[u8], len: usize) {
    w.put(ty, 8);
    w.put(len as u32, 8);
    for &b in &payload[..len] {
        w.put(b as u32, 8);
    }
}

/// End a payload: a 1 and 0s to the byte boundary unless already aligned.
fn payload_align(p: &mut BitWriter<'_>) {
    if p.pos() & 7 != 0 {
        p.put(1, 1);
        p.align_zero();
    }
}

/// The SEI RBSP of an access unit [spec r02 §5.7]: buffering period and
/// picture timing (`hrd = Some((icrd, cpb_removal_delay))`), then a
/// recovery point (`recovery = Some(recovery_frame_cnt)`).
fn sei_rbsp(hrd: Option<(u32, u32)>, recovery: Option<u32>, out: &mut [u8]) -> usize {
    let mut w = BitWriter::new(out);
    let mut buf = [0u8; 16];
    if let Some((icrd, cpb)) = hrd {
        let mut p = BitWriter::new(&mut buf);
        p.ue(0); // seq_parameter_set_id
        p.put(icrd, 24);
        p.put(0, 24); // initial_cpb_removal_delay_offset
        payload_align(&mut p);
        let n = p.bytes();
        sei_message(&mut w, 0, &buf, n);
        let mut p = BitWriter::new(&mut buf);
        p.put(cpb, 24);
        p.put(0, 24); // dpb_output_delay
        payload_align(&mut p);
        let n = p.bytes();
        sei_message(&mut w, 1, &buf, n);
    }
    if let Some(cnt) = recovery {
        let mut p = BitWriter::new(&mut buf);
        p.ue(cnt); // recovery_frame_cnt
        p.bit(true); // exact_match_flag
        p.bit(false); // broken_link_flag
        p.put(0, 2); // changing_slice_group_idc
        payload_align(&mut p);
        let n = p.bytes();
        sei_message(&mut w, 6, &buf, n);
    }
    w.trailing();
    w.bytes()
}

/// NAL unit types and nal_ref_idc [spec r02 §4.2, D-12].
const NAL_SLICE: u8 = 1;
const NAL_IDR: u8 = 5;
const NAL_SEI: u8 = 6;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;

// ── buffers ───────────────────────────────────────────────────────────────

/// Macroblocks of a `w × h` surface.
pub fn mb_count(w: u32, h: u32) -> usize {
    let (we, he) = (w + (w & 1), h + (h & 1));
    (we.div_ceil(16) * he.div_ceil(16)) as usize
}

/// Bytes of the four picture slots for up to `fs` MBs (current and
/// previous source, reference and current reconstruction) [spec r02 §15.1].
pub const fn pic_capacity(fs: usize) -> usize {
    4 * 384 * fs
}

/// Access-unit buffer bytes [spec r02 §15.1].
pub const fn au_capacity(fs: usize) -> usize {
    640 * fs + 1024
}

/// Slice RBSP scratch bytes: at most one slice of every MB, each MB at most
/// 3200 bits plus its skip run.
pub const fn rbsp_capacity(fs: usize) -> usize {
    408 * fs + 64
}

/// NAL end offsets: one slice per MB at most, plus SPS, PPS and SEI.
pub const fn nal_capacity(fs: usize) -> usize {
    fs + 4
}

/// The caller's buffers.
pub struct Bufs<'a> {
    /// The assembled frame: `W × H` pixels, RGBA8 or RGB565.
    pub rgb: &'a [u8],
    pub pic: &'a mut [u8],
    pub mbs: &'a mut [MbState],
    pub au: &'a mut [u8],
    pub rbsp: &'a mut [u8],
    pub nal_ends: &'a mut [u32],
}

// ── output fragmentation [spec r02 §4.6] ──────────────────────────────────

/// Greedy NAL-boundary fragmentation (D-17), one fragment at a time.
#[derive(Clone, Copy, Debug, Default)]
pub struct Fragmenter {
    pos: usize,
    idx: usize,
    cur: usize,
}

impl Fragmenter {
    pub const fn new() -> Self {
        Self {
            pos: 0,
            idx: 0,
            cur: 0,
        }
    }

    /// The next fragment `[start, end)` of the access unit whose framed NAL
    /// units end at `ends`, or `None` when it is all out.
    pub fn next(&mut self, ends: &[u32], max: usize) -> Option<(usize, usize)> {
        loop {
            if self.idx == ends.len() {
                if self.cur > 0 {
                    let f = (self.pos, self.pos + self.cur);
                    self.pos += self.cur;
                    self.cur = 0;
                    return Some(f);
                }
                return None;
            }
            let fstart = self.pos + self.cur;
            let flen = ends[self.idx] as usize - fstart;
            if self.cur + flen <= max {
                self.cur += flen;
                self.idx += 1;
                continue;
            }
            if self.cur > 0 {
                let f = (self.pos, self.pos + self.cur);
                self.pos += self.cur;
                self.cur = 0;
                return Some(f);
            }
            let f = (self.pos, self.pos + max);
            self.pos += max;
            return Some(f);
        }
    }
}

// ── presentation clock [spec r02 §4.7] ────────────────────────────────────

/// The exact incremental 90 kHz clock (D-16).
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    q: u64,
    r: u64,
    num: u64,
    acc: u64,
}

impl Clock {
    pub fn new(fps_num: u32, fps_den: u32) -> Self {
        let (q, r) = udiv64(90_000 * fps_den as u64, fps_num);
        Self {
            q,
            r,
            num: fps_num as u64,
            acc: 0,
        }
    }

    /// One frame's step.
    pub fn step(&mut self) -> i64 {
        let mut d = self.q;
        self.acc += self.r;
        if self.acc >= self.num {
            self.acc -= self.num;
            d += 1;
        }
        d as i64
    }
}

// ── rate control [spec r02 §11.2, §11.3] ──────────────────────────────────

#[derive(Clone, Copy, Debug, Default)]
struct Rc {
    r: u32,
    b: u32,
    icrd0: u32,
    rt_arrival: u64,
    /// HRD slack after the last removal, `None` before the stream's first.
    s: Option<i64>,
    rt: u32,
    vb: i64,
    v: i64,
    /// `cbr`: `rc_qp`.
    qp: i32,
    /// `vbr`: the QP offset `dq`.
    dq: i32,
}

// ── the encoder ───────────────────────────────────────────────────────────

/// Why a frame was refused [spec r02 §2.1].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FrameError {
    /// `W` or `H` outside `[2, 4096]`, or more MBs than the buffers hold.
    Geometry,
    /// No level qualifies (or the explicit one does not) [spec r02 §5.2.1].
    Level,
}

/// What `begin_frame` decided.
#[derive(Clone, Copy, Debug)]
pub struct FrameStart {
    /// A `STREAM` record precedes this frame's unit [spec r02 §2.4].
    pub new_stream: bool,
    pub idr: bool,
    pub pts: i64,
}

/// What a finished frame was [spec r02 §17.3].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameInfo {
    pub pts: i64,
    pub idr: bool,
    pub new_stream: bool,
    pub qp: u8,
    /// I_NxN, I_16x16, P_L0_16x16, P_Skip, I_PCM, P_L0_L0_16x8,
    /// P_L0_L0_8x16, P_8x8.
    pub counts: [u32; 8],
    pub slices: u32,
    /// Accepted ladder position (§11.4), 0 = first.
    pub attempt: u8,
    /// `initial_cpb_removal_delay` (`cbr`, `vbr`).
    pub icrd: u32,
    /// The stream's level_idc.
    pub level: u8,
    /// The access unit's cap and NAL bytes [spec r02 §5.2.2].
    pub cap: u32,
    pub nal_bytes: u32,
    /// `vbr`: `dq` after this picture.
    pub dq: i32,
    /// A refresh sweep start (recovery point SEI).
    pub sweep_start: bool,
    /// Access-unit bytes in `Bufs::au`, and NAL units in `Bufs::nal_ends`.
    pub au_len: usize,
    pub nals: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Idle,
    Convert(usize),
    Code,
    Deblock(usize),
    Ready,
}

/// Result of a step.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    /// More work for this frame.
    Working,
    /// The frame's access unit is in the buffers.
    Done(FrameInfo),
    /// No frame in progress.
    Idle,
    /// A buffer was too small (cannot happen with `*_capacity` sizes).
    Overflow,
}

/// The open slice [spec r02 §6.2, §15.2].
#[derive(Clone, Copy, Debug, Default)]
struct Slice {
    first: usize,
    run: u32,
    count: u32,
    /// RBSP bits so far (header and committed MBs).
    pos: usize,
}

/// The H.264 encoder.
pub struct Encoder {
    cfg: Config,
    gop: u32,
    fs_cap: usize,
    // ── stream [spec r02 §2.4] ──
    started: bool,
    w: u32,
    h: u32,
    we: u32,
    he: u32,
    geo: Geo,
    level: Level,
    cap0: u32,
    capn: u32,
    smax: u32,
    wave: Wave,
    fps_num: u32,
    fps_den: u32,
    clock: Clock,
    last_pts: i64,
    sps: [u8; 96],
    sps_len: usize,
    pps: [u8; 8],
    pps_len: usize,
    frame_num: u32,
    idr_count: u32,
    since_idr: u32,
    prev_was_p: bool,
    have_prev: bool,
    first_au: bool,
    cur_src: usize,
    cur_rec: usize,
    /// The last set-bitrate value, once one has applied.
    ctl_target: Option<u32>,
    rc: Rc,
    faults: u32,
    // ── control applying at the next frame [spec r02 §12.4] ──
    pend_idr: bool,
    pend_rate: Option<(u32, u32)>,
    pend_bitrate: Option<u32>,
    // ── the frame in progress ──
    phase: Phase,
    rgba: bool,
    pp: PicParams,
    sweep_start: bool,
    info: FrameInfo,
    attempt: usize,
    ladder: [(u8, bool); 4],
    base_qp: u8,
    f_limit: i64,
    prefix_len: usize,
    prefix_nals: usize,
    au_len: usize,
    nals: usize,
    addr: usize,
    slice: Slice,
    work: Work,
}

/// The four picture slots of `Encoder::slots`.
type Slots<'b> = (&'b mut [u8], &'b mut [u8], &'b mut [u8], &'b mut [u8]);

/// Picture slot `i` of `pic`.
fn slot_of(pic: &mut [u8], slot: usize, i: usize) -> &mut [u8] {
    &mut pic[i * slot..(i + 1) * slot]
}

impl Encoder {
    /// An encoder for surfaces of up to `fs_cap` macroblocks.
    pub fn new(cfg: Config, fs_cap: usize) -> Result<Self, ConfigError> {
        cfg.validate()?;
        let geo0 = Geo {
            mbw: 0,
            mbh: 0,
            wc: 0,
            hc: 0,
        };
        Ok(Self {
            cfg,
            gop: cfg.gop(),
            fs_cap,
            started: false,
            w: 0,
            h: 0,
            we: 0,
            he: 0,
            geo: geo0,
            level: LEVELS[0],
            cap0: 0,
            capn: 0,
            smax: 0,
            wave: Wave::default(),
            fps_num: cfg.fps_num,
            fps_den: cfg.fps_den,
            clock: Clock::new(cfg.fps_num, cfg.fps_den),
            last_pts: 0,
            sps: [0; 96],
            sps_len: 0,
            pps: [0; 8],
            pps_len: 0,
            frame_num: 0,
            idr_count: 0,
            since_idr: 0,
            prev_was_p: false,
            have_prev: false,
            first_au: true,
            cur_src: 0,
            cur_rec: 2,
            ctl_target: None,
            rc: Rc::default(),
            faults: 0,
            pend_idr: false,
            pend_rate: None,
            pend_bitrate: None,
            phase: Phase::Idle,
            rgba: true,
            pp: PicParams {
                geo: geo0,
                qp: 0,
                idr: true,
                preset: 0,
                emergency: false,
                rng: 16,
                band: (0, 0),
                clean: 0,
                xl: 0,
                no37_col: usize::MAX,
                prev_was_p: false,
            },
            sweep_start: false,
            info: FrameInfo::default(),
            attempt: 0,
            ladder: [(0, false); 4],
            base_qp: 0,
            f_limit: 0,
            prefix_len: 0,
            prefix_nals: 0,
            au_len: 0,
            nals: 0,
            addr: 0,
            slice: Slice::default(),
            work: Work::new(),
        })
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Faults counted so far (ignored set-frame-rate records) [spec r02 §12.4].
    pub fn faults(&self) -> u32 {
        self.faults
    }

    // ── control [spec r02 §12.4] ──

    /// Force the next frame to be an IDR picture.
    pub fn force_idr(&mut self) {
        self.pend_idr = true;
    }

    /// Set the target bitrate from the next frame on [spec r02 §11.2.5].
    pub fn set_bitrate(&mut self, v: u32) {
        self.pend_bitrate = Some(v);
    }

    /// Set the frame rate from the next frame on (a new stream when it
    /// differs and some level admits it).
    pub fn set_frame_rate(&mut self, num: u32, den: u32) {
        self.pend_rate = Some((num, den));
    }

    /// Whether a frame is being coded (call `step`).
    pub fn busy(&self) -> bool {
        self.phase != Phase::Idle
    }

    /// The stream's current geometry: `(Wc, Hc, We, He)`.
    pub fn geometry(&self) -> (usize, usize, usize, usize) {
        (self.geo.wc, self.geo.hc, self.we as usize, self.he as usize)
    }

    /// A refused frame [spec r02 §2.1]: nothing is coded, and while a
    /// stream is open the clock steps as for a coded frame.
    fn refuse(&mut self, e: FrameError) -> Result<FrameStart, FrameError> {
        if self.started {
            self.last_pts += self.clock.step();
        }
        Err(e)
    }

    /// A frame the caller refused before it reached the encoder (a malformed
    /// or oversized surface, a damage frame with no retained surface)
    /// [spec r02 §2.1]: while a stream is open the clock steps as for a
    /// coded frame.
    pub fn refuse_frame(&mut self) {
        let _ = self.refuse(FrameError::Geometry);
    }

    /// Begin frame `n` of `w × h` pixels (RGBA8 when `rgba`, else RGB565).
    /// Its pixels are read from `Bufs::rgb` by the following steps.
    pub fn begin_frame(&mut self, w: u32, h: u32, rgba: bool) -> Result<FrameStart, FrameError> {
        if let Some(v) = self.pend_bitrate.take() {
            // §11.2.5: `Rt` for this frame's virtual-buffer update and
            // after; the target persists into later streams.
            self.ctl_target = Some(v);
            if self.started && self.cfg.has_hrd() {
                self.rc.rt = v.min(self.rc.r);
            }
        }
        if !(2..=4096).contains(&w) || !(2..=4096).contains(&h) || mb_count(w, h) > self.fs_cap {
            return self.refuse(FrameError::Geometry);
        }
        let (we, he) = (w + (w & 1), h + (h & 1));
        let (mbw, mbh) = (we.div_ceil(16), he.div_ceil(16));
        let hrd = self.cfg.hrd();
        let mut rate = (self.fps_num, self.fps_den);
        let mut rate_changed = false;
        if let Some(r) = self.pend_rate.take() {
            if r != rate {
                // [spec r02 §12.4]: ignored (a fault) when out of range or
                // when no level qualifies at this size.
                let ok = (1..=65535).contains(&r.0)
                    && (1..=65535).contains(&r.1)
                    && r.0 as u64 <= 300 * r.1 as u64
                    && choose_level(self.cfg.level, mbw, mbh, r.0, r.1, hrd).is_some();
                if ok {
                    rate = r;
                    rate_changed = true;
                } else {
                    self.faults = self.faults.saturating_add(1);
                }
            }
        }
        let new_stream = !self.started || w != self.w || h != self.h || rate_changed;
        let level = if new_stream {
            match choose_level(self.cfg.level, mbw, mbh, rate.0, rate.1, hrd) {
                Some(l) => Some(*l),
                None => return self.refuse(FrameError::Level),
            }
        } else {
            None
        };
        // §4.7: the frame is timed on the clock in force before it.
        let pts = if self.started {
            self.last_pts + self.clock.step()
        } else {
            0
        };
        if let Some(l) = level {
            self.start_stream(w, h, rate, l);
        }
        self.started = true;
        self.last_pts = pts;
        let gop_idr = self.gop > 0 && self.since_idr >= self.gop;
        let idr = new_stream || self.pend_idr || gop_idr;
        self.pend_idr = false;
        // [spec r02 §4.2]: `Lf` bits.
        self.frame_num = if idr {
            0
        } else {
            (self.frame_num + 1) & ((1 << self.wave.lf) - 1)
        };
        self.rgba = rgba;
        self.info = FrameInfo {
            pts,
            idr,
            new_stream,
            level: self.level.idc,
            ..FrameInfo::default()
        };
        self.pp.idr = idr;
        self.pp.preset = match self.cfg.preset {
            Preset::Fast => 0,
            Preset::Balanced => 1,
            Preset::Thorough => 2,
        };
        self.pp.rng = if self.pp.balanced() { 32 } else { 16 };
        self.pp.geo = self.geo;
        self.pp.prev_was_p = self.prev_was_p && !idr;
        self.pp.band = (0, 0);
        self.pp.clean = 0;
        self.pp.xl = 0;
        self.pp.no37_col = usize::MAX;
        self.sweep_start = false;
        if !idr && self.cfg.intra_refresh > 0 {
            // [spec r02 §12.3].
            let bd = band(&self.wave, self.geo.mbw as u32, self.since_idr);
            self.pp.band = (bd.b0 as usize, bd.b1 as usize);
            self.pp.clean = bd.clean as usize;
            self.pp.xl = bd.xl;
            self.pp.no37_col = bd.no37.map_or(usize::MAX, |c| c as usize);
            self.sweep_start = bd.start;
        }
        self.info.sweep_start = self.sweep_start;
        // The first attempt's QP and the ladder [spec r02 §11.4].
        self.base_qp = if idr { self.cfg.qp_i } else { self.cfg.qp_p };
        let q = match self.cfg.rate_control {
            RateControl::Cqp => self.base_qp,
            RateControl::Cbr => self.rc.qp as u8,
            RateControl::Vbr => {
                (self.base_qp as i32 + self.rc.dq).min(self.cfg.qp_max as i32) as u8
            }
        };
        self.ladder = [
            (q, false),
            ((q + 6).min(51), false),
            (51, false),
            (51, true),
        ];
        self.attempt = 0;
        self.phase = Phase::Convert(0);
        Ok(FrameStart {
            new_stream,
            idr,
            pts,
        })
    }

    fn start_stream(&mut self, w: u32, h: u32, rate: (u32, u32), level: Level) {
        let (we, he) = (w + (w & 1), h + (h & 1));
        let (mbw, mbh) = (we.div_ceil(16), he.div_ceil(16));
        let hrd = self.cfg.hrd();
        let fs = mbw * mbh;
        self.w = w;
        self.h = h;
        self.we = we;
        self.he = he;
        self.geo = Geo {
            mbw: mbw as usize,
            mbh: mbh as usize,
            wc: 16 * mbw as usize,
            hc: 16 * mbh as usize,
        };
        self.level = level;
        (self.cap0, self.capn) = au_caps(&level, fs, rate.0, rate.1);
        self.smax = slice_limit(&level, fs);
        self.wave = if self.cfg.intra_refresh > 0 {
            wave(mbw, self.cfg.intra_refresh)
        } else {
            Wave {
                cpf: 0,
                sweep: 0,
                lf: 4,
            }
        };
        self.fps_num = rate.0;
        self.fps_den = rate.1;
        self.clock = Clock::new(rate.0, rate.1);
        let seq = SeqInfo {
            level_idc: level.idc,
            lf: self.wave.lf,
            mbw,
            mbh,
            crop_right: (16 * mbw - we) / 2,
            crop_bottom: (16 * mbh - he) / 2,
            fps_num: rate.0,
            fps_den: rate.1,
            full_range: self.cfg.range == Range::Full,
            primaries: match self.cfg.primaries {
                Primaries::Bt709 => 1,
                Primaries::Unspecified => 2,
                Primaries::Bt601 => 6,
            },
            transfer: match self.cfg.transfer {
                Transfer::Bt709 => 1,
                Transfer::Unspecified => 2,
                Transfer::Bt601 => 6,
                Transfer::Srgb => 13,
            },
            matrix: match self.cfg.matrix {
                Matrix::Bt709 => 1,
                Matrix::Bt601 => 6,
            },
            hrd,
        };
        self.sps_len = sps_rbsp(&seq, &mut self.sps);
        self.pps_len = pps_rbsp(&mut self.pps);
        self.frame_num = 0;
        self.idr_count = 0;
        self.since_idr = 0;
        self.prev_was_p = false;
        self.have_prev = false;
        self.first_au = true;
        if let Some((r, b)) = hrd {
            // [spec r02 §11.2.1, §11.2.4, §11.3].
            let vb = b as i64 * rate.0 as i64;
            let mut rc = Rc {
                r,
                b,
                icrd0: udiv64(90_000 * b as u64, r).0 as u32,
                rt_arrival: r as u64 * rate.1 as u64,
                s: None,
                rt: 0,
                vb,
                v: 0,
                qp: 0,
                dq: 0,
            };
            if self.cfg.rate_control == RateControl::Cbr {
                rc.rt = self.ctl_target.unwrap_or(self.cfg.bitrate).min(r);
                rc.v = vb >> 1;
                let bt = udiv64(rc.rt as u64 * rate.1 as u64, rate.0).0;
                let bpm = udiv64(bt, fs).0;
                let qp0 = if bpm == 0 { 51 } else { 46 - 3 * ilog2(bpm) };
                rc.qp = clip_qp(qp0, self.cfg.qp_min, self.cfg.qp_max);
            } else {
                rc.rt = self.ctl_target.map_or(r, |v| v.min(r));
                rc.v = vb;
            }
            self.rc = rc;
        }
    }

    /// The stream's avcC record [spec r02 §4.5]; `None` when `out` is too
    /// small.
    pub fn avcc(&self, out: &mut [u8]) -> Option<usize> {
        let mut tmp = [0u8; 128];
        let sps_end = write_nal(&mut tmp, 0, true, 3, NAL_SPS, &self.sps[..self.sps_len])?;
        let sps = &tmp[4..sps_end];
        let mut tmp2 = [0u8; 16];
        let pps_end = write_nal(&mut tmp2, 0, true, 3, NAL_PPS, &self.pps[..self.pps_len])?;
        let pps = &tmp2[4..pps_end];
        let total = 6 + 2 + sps.len() + 1 + 2 + pps.len();
        let o = out.get_mut(..total)?;
        o[0] = 1;
        o[1] = 66;
        o[2] = 0xC0;
        o[3] = self.level.idc;
        o[4] = 0xFF;
        o[5] = 0xE1;
        o[6..8].copy_from_slice(&(sps.len() as u16).to_be_bytes());
        o[8..8 + sps.len()].copy_from_slice(sps);
        let p = 8 + sps.len();
        o[p] = 1;
        o[p + 1..p + 3].copy_from_slice(&(pps.len() as u16).to_be_bytes());
        o[p + 3..p + 3 + pps.len()].copy_from_slice(pps);
        Some(total)
    }

    /// The reference picture (the last frame's deblocked reconstruction):
    /// a slot of `Wc × Hc` luma then Cb, Cr.
    pub fn recon<'b>(&self, pic: &'b [u8]) -> &'b [u8] {
        let slot = self.geo.slot();
        let i = 5 - self.cur_rec;
        &pic[i * slot..(i + 1) * slot]
    }

    /// Run the frame in progress for up to `rows` macroblock rows of work.
    pub fn step(&mut self, b: &mut Bufs<'_>, rows: u32) -> Status {
        let mut budget = rows.max(1) as usize * self.geo.mbw.max(1);
        loop {
            match self.phase {
                Phase::Idle => return Status::Idle,
                Phase::Ready => {
                    self.phase = Phase::Idle;
                    return Status::Done(self.info);
                }
                Phase::Convert(row) => {
                    if budget < self.geo.mbw {
                        return Status::Working;
                    }
                    budget -= self.geo.mbw;
                    self.convert_row(b, row);
                    if row + 1 == self.geo.mbh {
                        if !self.start_attempt(b) {
                            return Status::Overflow;
                        }
                        self.phase = Phase::Code;
                    } else {
                        self.phase = Phase::Convert(row + 1);
                    }
                }
                Phase::Code => {
                    if budget == 0 {
                        return Status::Working;
                    }
                    budget -= 1;
                    if self.code_mb(b).is_err() {
                        return Status::Overflow;
                    }
                }
                Phase::Deblock(row) => {
                    if budget < self.geo.mbw {
                        return Status::Working;
                    }
                    budget -= self.geo.mbw;
                    self.deblock_row(b, row);
                    if row + 1 == self.geo.mbh {
                        self.finish_frame();
                        self.phase = Phase::Ready;
                    } else {
                        self.phase = Phase::Deblock(row + 1);
                    }
                }
            }
        }
    }

    fn convert_row(&mut self, b: &mut Bufs<'_>, row: usize) {
        let g = self.geo;
        let s = Surface {
            data: b.rgb,
            w: self.w,
            h: self.h,
            rgba: self.rgba,
        };
        let c = colour::coeffs(self.cfg.matrix, self.cfg.range);
        let dst = slot_of(b.pic, g.slot(), self.cur_src);
        colour::convert_row(
            &s,
            &c,
            self.we,
            self.he,
            g.wc as u32,
            g.hc as u32,
            row as u32,
            dst,
        );
    }

    /// The four picture slots: (source, previous source, reconstruction,
    /// reference).
    fn slots<'b>(&self, pic: &'b mut [u8]) -> Option<Slots<'b>> {
        let slot = self.geo.slot();
        // `split_at_mut_checked`: no panic path (a panic message would put
        // absolute pointers in the PIC module's data).
        let (a, rest) = pic.split_at_mut_checked(slot)?;
        let (b, rest) = rest.split_at_mut_checked(slot)?;
        let (c, rest) = rest.split_at_mut_checked(slot)?;
        let (d, _) = rest.split_at_mut_checked(slot)?;
        let (src, prev) = if self.cur_src == 0 { (a, b) } else { (b, a) };
        let (rec, refp) = if self.cur_rec == 2 { (c, d) } else { (d, c) };
        Some((src, prev, rec, refp))
    }

    /// Frame one NAL unit from `rbsp` (the slice scratch when `from_rbsp`)
    /// into the access unit.
    fn write_rbsp_nal(
        &mut self,
        b: &mut Bufs<'_>,
        ref_idc: u8,
        ty: u8,
        rbsp_len: usize,
        from_rbsp: bool,
        data: &[u8],
    ) -> bool {
        let len_pre = self.cfg.packing == Packing::Length;
        let src: &[u8] = if from_rbsp {
            &b.rbsp[..rbsp_len]
        } else {
            &data[..rbsp_len]
        };
        match write_nal(b.au, self.au_len, len_pre, ref_idc, ty, src) {
            Some(end) if self.nals < b.nal_ends.len() => {
                b.nal_ends[self.nals] = end as u32;
                self.nals += 1;
                self.au_len = end;
                true
            }
            _ => false,
        }
    }

    /// Begin a coding attempt of the picture [spec r02 §11.4].
    fn start_attempt(&mut self, b: &mut Bufs<'_>) -> bool {
        let (qp, emergency) = self.ladder[self.attempt];
        self.pp.qp = qp as u32;
        self.pp.emergency = emergency;
        if self.attempt == 0 {
            self.au_len = 0;
            self.nals = 0;
            // [spec r02 §4.3]: SPS and PPS at IDR and sweep starts.
            if self.info.idr || self.sweep_start {
                let sps = self.sps;
                let pps = self.pps;
                if !self.write_rbsp_nal(b, 3, NAL_SPS, self.sps_len, false, &sps)
                    || !self.write_rbsp_nal(b, 3, NAL_PPS, self.pps_len, false, &pps)
                {
                    return false;
                }
            }
            let mut hrd = None;
            if self.cfg.has_hrd() {
                // [spec r02 §11.2.2].
                let rc = self.rc;
                let num = self.fps_num;
                let icrd = match rc.s {
                    None => rc.icrd0,
                    Some(s) => {
                        let tot = s + rc.rt_arrival as i64;
                        let x = if tot <= 0 {
                            0
                        } else {
                            udiv64(tot as u64, num).0.min(rc.b as u64)
                        };
                        (udiv64(90_000 * x, rc.r).0.min(rc.icrd0 as u64) as u32).max(1)
                    }
                };
                self.f_limit = (udiv64(rc.r as u64 * icrd as u64, 90_000).0 * num as u64) as i64;
                self.info.icrd = icrd;
                hrd = Some((icrd, if self.first_au { 0 } else { 2 }));
            }
            let recovery = if self.sweep_start {
                Some(self.wave.sweep - 1)
            } else {
                None
            };
            if hrd.is_some() || recovery.is_some() {
                let mut sei = [0u8; 48];
                let n = sei_rbsp(hrd, recovery, &mut sei);
                if !self.write_rbsp_nal(b, 0, NAL_SEI, n, false, &sei) {
                    return false;
                }
            }
            self.prefix_len = self.au_len;
            self.prefix_nals = self.nals;
        } else {
            self.au_len = self.prefix_len;
            self.nals = self.prefix_nals;
        }
        self.addr = 0;
        self.info.counts = [0; 8];
        self.info.slices = 0;
        self.open_slice(b, 0);
        true
    }

    /// Write a slice header and open the slice at `first` [spec r02 §6.1].
    fn open_slice(&mut self, b: &mut Bufs<'_>, first: usize) {
        let mut w = BitWriter::new(b.rbsp);
        w.ue(first as u32);
        w.ue(if self.info.idr { 7 } else { 5 });
        w.ue(0); // pic_parameter_set_id
        w.put(self.frame_num, self.wave.lf); // errata 1: `Lf` bits
        if self.info.idr {
            w.ue(self.idr_count & 1);
            w.bit(false); // no_output_of_prior_pics_flag
            w.bit(false); // long_term_reference_flag
        } else {
            w.bit(false); // num_ref_idx_active_override_flag
            w.bit(false); // ref_pic_list_modification_flag_l0
            w.bit(false); // adaptive_ref_pic_marking_mode_flag
        }
        w.se(self.pp.qp as i32 - 26);
        self.slice = Slice {
            first,
            run: 0,
            count: 0,
            pos: w.pos(),
        };
    }

    /// Close the open slice into the access unit [spec r02 §6.3].
    fn close_slice(&mut self, b: &mut Bufs<'_>) -> bool {
        let mut w = BitWriter::at(b.rbsp, self.slice.pos);
        if !self.info.idr && self.slice.run > 0 {
            w.ue(self.slice.run);
        }
        w.trailing();
        if w.overflow() {
            return false;
        }
        let n = w.bytes();
        let (idc, ty) = if self.info.idr {
            (3, NAL_IDR)
        } else {
            (2, NAL_SLICE)
        };
        self.info.slices += 1;
        self.write_rbsp_nal(b, idc, ty, n, true, &[])
    }

    /// Code the next macroblock [spec r02 §6.2, §7].
    fn code_mb(&mut self, b: &mut Bufs<'_>) -> Result<(), ()> {
        let g = self.geo;
        let addr = self.addr;
        let (mx, my) = split_addr(addr, g.mbw);
        let idr = self.info.idr;
        let have_prev = self.have_prev;
        let Some((src, prev, rec, refp)) = self.slots(b.pic) else {
            return Err(());
        };
        let av = mb::avail(&g, mx, my, self.slice.first);
        self.work.src.load(src, &g, mx, my);
        let qp = self.pp.qp;
        let lambda = LAMBDA[qp as usize];
        let mvc = if idr {
            mb::MvCtx::zero()
        } else {
            mb::mv_ctx(b.mbs, &g, mx, my, &av)
        };
        let choice = {
            let c = MbIn {
                p: &self.pp,
                mx,
                my,
                av,
                qp,
                qpc: QPC[qp as usize] as u32,
                lambda,
                rec,
                refp,
                mbs: b.mbs,
            };
            mb::decide(
                &mut self.work,
                &c,
                if have_prev { Some(&*prev) } else { None },
                &mvc,
            )
        };
        let p_slice = !idr;
        let pcm_type = if p_slice { 30 } else { 25 };
        let (mut kind, mut layer) = (SKIP, 0usize);
        if let Choice::Slot(i) = choice {
            let Work { slot, mb_bits, .. } = &mut self.work;
            let cd: &Coded = &slot[i];
            let mut bw = BitWriter::new(mb_bits);
            let left = if av.a { Some(&b.mbs[addr - 1]) } else { None };
            let top = if av.b {
                Some(&b.mbs[addr - g.mbw])
            } else {
                None
            };
            mb::write_mb(&mut bw, cd, p_slice, left, top);
            layer = bw.pos();
            kind = cd.kind;
            if bw.overflow() || layer > mb::MAX_MB_BITS {
                // [spec r02 §7.10].
                kind = PCM;
            }
        }
        // The slice cap [spec r02 §6.2]: every slice but the `Smax`-th.
        let s = self.slice;
        let run_bits = if p_slice {
            bits::ue_len(s.run) as usize
        } else {
            0
        };
        let l = match kind {
            SKIP => s.pos + bits::ue_len(s.run + 1) as usize,
            PCM => {
                let p0 = s.pos + run_bits + bits::ue_len(pcm_type) as usize;
                p0 + ((8 - (p0 & 7)) & 7) + 3072
            }
            _ => s.pos + run_bits + layer,
        };
        let cap = self.cfg.slice_max_bytes as usize;
        let capped = cap > 0 && (self.smax == 0 || self.info.slices + 1 < self.smax);
        if capped && s.count >= 1 && 1 + (l + 8) / 8 > cap {
            if !self.close_slice(b) {
                return Err(());
            }
            self.open_slice(b, addr);
            return Ok(());
        }
        // Commit.
        if kind == SKIP {
            self.slice.run += 1;
        } else {
            let mut w = BitWriter::at(b.rbsp, s.pos);
            if p_slice {
                w.ue(s.run);
            }
            self.slice.run = 0;
            if kind == PCM {
                w.ue(pcm_type);
                w.align_zero();
                // [spec r02 §7.10, D-41]: a 0 sample is written as 1.
                let sm = &self.work.src;
                for &v in sm.y.iter().chain(sm.cb.iter()).chain(sm.cr.iter()) {
                    w.put(v.max(1) as u32, 8);
                }
            } else {
                w.append(&self.work.mb_bits, layer);
            }
            if w.overflow() {
                return Err(());
            }
            self.slice.pos = w.pos();
        }
        self.slice.count += 1;
        let Some((_, _, rec, _)) = self.slots(b.pic) else {
            return Err(());
        };
        let st = &mut b.mbs[addr];
        st.kind = kind;
        st.qp = if kind == PCM { 0 } else { qp as u8 };
        let ysz = g.ysz();
        let csz = g.csz();
        let cw = g.cw();
        if kind == PCM {
            st.mv = [[0, 0]; 4];
            st.nz = [16; 24];
            let sm = &self.work.src;
            for r in 0..16 {
                for c in 0..16 {
                    rec[(16 * my + r) * g.wc + 16 * mx + c] = sm.y[16 * r + c].max(1) as u8;
                }
            }
            for r in 0..8 {
                for c in 0..8 {
                    let at = (8 * my + r) * cw + 8 * mx + c;
                    rec[ysz + at] = sm.cb[8 * r + c].max(1) as u8;
                    rec[ysz + csz + at] = sm.cr[8 * r + c].max(1) as u8;
                }
            }
        } else {
            let i = match choice {
                Choice::Slot(i) => i,
                Choice::Skip => 0,
            };
            let cd = &self.work.slot[i];
            let q16 = |v: [i32; 2]| [v[0] as i16, v[1] as i16];
            if kind == SKIP {
                st.mv = [q16(mvc.mvs); 4];
                st.nz = [0; 24];
            } else {
                st.mv = if is_inter(kind) {
                    [
                        q16(cd.mvq[0]),
                        q16(cd.mvq[1]),
                        q16(cd.mvq[2]),
                        q16(cd.mvq[3]),
                    ]
                } else {
                    [[0, 0]; 4]
                };
                st.nz = cd.nz;
                st.modes = cd.modes;
            }
            for r in 0..16 {
                let at = (16 * my + r) * g.wc + 16 * mx;
                rec[at..at + 16].copy_from_slice(&cd.y[16 * r..16 * r + 16]);
            }
            for r in 0..8 {
                let at = (8 * my + r) * cw + 8 * mx;
                rec[ysz + at..ysz + at + 8].copy_from_slice(&cd.cb[8 * r..8 * r + 8]);
                rec[ysz + csz + at..ysz + csz + at + 8].copy_from_slice(&cd.cr[8 * r..8 * r + 8]);
            }
        }
        let k = match kind {
            I4 => 0,
            I16 => 1,
            P16 => 2,
            SKIP => 3,
            PCM => 4,
            P16X8 => 5,
            P8X16 => 6,
            _ => 7,
        };
        self.info.counts[k] += 1;
        self.addr += 1;
        if self.addr == g.mbw * g.mbh {
            if !self.close_slice(b) {
                return Err(());
            }
            self.end_attempt(b)?;
        }
        Ok(())
    }

    /// After a complete coding: accept it, or start the next attempt
    /// [spec r02 §11.4].
    fn end_attempt(&mut self, b: &mut Bufs<'_>) -> Result<(), ()> {
        let (qp, _) = self.ladder[self.attempt];
        let num = self.fps_num as i64;
        let used = 8 * self.au_len as i64 * num;
        let nal_bytes = (self.au_len - 4 * self.nals) as u32;
        let cap = if self.first_au { self.cap0 } else { self.capn };
        let fits_hrd = !self.cfg.has_hrd() || used <= self.f_limit;
        if !(nal_bytes <= cap && fits_hrd) && self.attempt < 3 {
            // The next attempt that differs from every earlier one.
            let mut next = self.attempt + 1;
            while next < 3 && self.ladder[..next].contains(&self.ladder[next]) {
                next += 1;
            }
            self.attempt = next;
            if !self.start_attempt(b) {
                return Err(());
            }
            return Ok(());
        }
        let base = self.base_qp as i32;
        let (min_qp, max_qp) = (self.cfg.qp_min, self.cfg.qp_max);
        let rcm = self.cfg.rate_control;
        if self.cfg.has_hrd() {
            let rc = &mut self.rc;
            rc.s = Some(self.f_limit - used);
            rc.v = (rc.v + rc.rt as i64 * self.fps_den as i64).min(rc.vb) - used;
            let e = if rc.v <= 0 {
                0
            } else {
                let mut k = 8;
                while k > 0 && k as i64 * rc.vb > 8 * rc.v {
                    k -= 1;
                }
                k
            };
            if rcm == RateControl::Cbr {
                rc.qp = clip_qp(qp as i32 + RC_DELTA[e], min_qp, max_qp);
            } else {
                // [spec r02 §11.3].
                rc.dq = clip_qp(qp as i32 - base + RC_DELTA[e], 0, 51);
            }
            self.info.dq = rc.dq;
        }
        self.info.qp = qp;
        self.info.attempt = self.attempt as u8;
        self.info.cap = cap;
        self.info.nal_bytes = nal_bytes;
        self.phase = Phase::Deblock(0);
        Ok(())
    }

    fn deblock_row(&mut self, b: &mut Bufs<'_>, row: usize) {
        let g = self.geo;
        let Some((_, _, rec, _)) = self.slots(b.pic) else {
            return;
        };
        for mx in 0..g.mbw {
            deblock::deblock_mb(b.mbs, &g, mx, row, rec);
        }
        // This picture's vectors become the next picture's temporal
        // candidates (D-34 item 4).
        for st in b.mbs[row * g.mbw..(row + 1) * g.mbw].iter_mut() {
            st.prev_kind = st.kind;
            st.prev_mv = st.mv[0];
        }
    }

    fn finish_frame(&mut self) {
        let idr = self.info.idr;
        self.cur_src ^= 1;
        self.cur_rec = 5 - self.cur_rec;
        self.have_prev = true;
        self.first_au = false;
        self.prev_was_p = !idr;
        if idr {
            self.idr_count += 1;
            self.since_idr = 1;
        } else {
            self.since_idr = self.since_idr.saturating_add(1);
        }
        self.info.au_len = self.au_len;
        self.info.nals = self.nals;
    }
}

/// `(addr mod mbw, addr div mbw)`.
fn split_addr(addr: usize, mbw: usize) -> (usize, usize) {
    match core::num::NonZeroUsize::new(mbw) {
        Some(d) => (addr % d, addr / d),
        None => (0, 0),
    }
}

fn div_ceil(a: u32, b: u32) -> u32 {
    match core::num::NonZeroU32::new(b) {
        Some(d) => a.div_ceil(d.get()),
        None => 0,
    }
}

fn rem(a: u32, b: u32) -> u32 {
    match core::num::NonZeroU32::new(b) {
        Some(d) => a % d,
        None => 0,
    }
}

#[allow(
    clippy::manual_clamp,
    reason = "PIC rule: no Ord::clamp (it panics on an inverted range)"
)]
fn clip_qp(v: i32, lo: u8, hi: u8) -> i32 {
    v.max(lo as i32).min(hi as i32)
}
