//! `hevc_enc` — HEVC Main, 8-bit 4:2:0 encoder core: IDR and low-delay P
//! pictures, intra refresh, slice caps.
//!
//! Implements the released specification
//! `.context/clean_room/hevc_enc/spec/hevc_enc_r03_released.md` (cited as
//! `[spec r03 §x.y]`; some unchanged parts still cite r02 or r01, whose
//! numbering r03 keeps), which supersedes r02, read with its release
//! conditions C-1…C-5.
//!
//! VideoRaster frames in (assembled RGB surfaces), H.265 access units out:
//! IDR_N_LP pictures (I slices) at stream starts, force-key records and
//! every `gop` pictures, and otherwise P pictures (TRAIL_R) predicted from
//! the previous decoded picture; `gop = 1` writes r01's all-intra stream
//! byte for byte. Intra refresh (`intra_refresh`) sweeps a band of intra CTB
//! columns with a recovery point SEI at every sweep start and the
//! clean-region and band-edge constraints that make a decoder joining there
//! exact from the recovery point on (§11.1). A slice byte cap
//! (`slice_max_bytes`) cuts pictures into independent slices CTU by CTU,
//! up to the level's slice limit (§6.2). CTB 32, coding blocks 32…8 with
//! intra N×N at 8×8, transform blocks 32…4, 2N×2N inter CUs (skip, merge,
//! AMVP with motion search), a static-CTU rule, strong intra smoothing,
//! deblocking and SAO; presets `fast` and `balanced`; `cqp`, an
//! HRD-conformant `cbr`, and `vbr` (constant QP under a peak-rate HRD);
//! every access unit held to its level's MinCr cap by a re-coding ladder.
//! Every byte is a pure function of the parameters, the frames and the
//! control calls [spec r03 §13]; work is resumable at every CU-coding
//! alternative (`Encoder::step`), so slicing never changes the bytes
//! [spec r03 §14.2].
//!
//! `no_std`, no allocation (the caller passes every buffer, sized by
//! [`Caps`]), integer only, no 64-bit division (only [`udiv64`]'s
//! shift-and-subtract), no `unsafe`.
//!
//! **Release condition C-1:** the normative tables (levels and slice
//! limits, CABAC, init values, scans, filters, interpolation, the recovery
//! point SEI) are restated "as recalled" (spec §0.2); the vectors' goldens
//! built on them are provisional until the citations are checked against an
//! edition of H.265.
//!
//! # Provenance (rfc_encode §3.3)
//!
//! | Part | Source | Licence / lineage |
//! |---|---|---|
//! | Decision layer: colour conversion, quadtree, intra, merge, AMVP and motion-search decisions, static CTUs, intra refresh and its constraints, slicing, quantisation, SAO decision, levels and caps, rate control, HRD, picture types, parameter-set, SEI and hvcC content (`colour.rs`, `decide.rs`, `loopfilter.rs` §9.11, this file) | Released spec r03 (clean room: Team A → gatekeeper → Team B) | Spectra, Apache-2.0 |
//! | Normative layer: intra and inter prediction, merge and AMVP lists, transforms, scaling, deblocking, SAO, CABAC, residual and inter syntax (`intra.rs`, `inter.rs`, `transform.rs`, `loopfilter.rs`, `cabac.rs`, `residual.rs`, `syntax.rs`, `tables.rs`) | Written by Team B from the spec's restatement of ITU-T H.265 (§7, §8) | Spectra, Apache-2.0 |
//!
//! No HEVC encoder's source was read (Team B attestation,
//! `.context/clean_room/hevc_enc/roster.md`).

#[path = "hevc_enc/bits.rs"]
pub mod bits;
#[path = "hevc_enc/cabac.rs"]
pub mod cabac;
#[path = "hevc_enc/colour.rs"]
pub mod colour;
#[path = "hevc_enc/decide.rs"]
pub mod decide;
#[path = "hevc_enc/inter.rs"]
pub mod inter;
#[path = "hevc_enc/intra.rs"]
pub mod intra;
#[path = "hevc_enc/loopfilter.rs"]
pub mod loopfilter;
#[path = "hevc_enc/residual.rs"]
pub mod residual;
#[path = "hevc_enc/syntax.rs"]
pub mod syntax;
#[path = "hevc_enc/tables.rs"]
pub mod tables;
#[path = "hevc_enc/transform.rs"]
pub mod transform;

use bits::{patch_length, write_nal, BitWriter, Buf, Count, EpSink};
use cabac::{Cabac, CabacState};
use colour::{Dims, Matrix, Range, Surface};
use decide::{emergency_cus, for_each_cu, PicCtx, Refresh, Unit, Work};
use loopfilter::SaoCtb;
use syntax::{
    CtuIn, SeqInfo, SliceHead, NAL_IDR_N_LP, NAL_PPS, NAL_SEI_PREFIX, NAL_SPS, NAL_TRAIL_R, NAL_VPS,
};
use tables::{Level, CPB_BR_NAL_FACTOR, LEVELS, QPC, RC_DELTA};

// ── parameters [spec r03 §2.2] ────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Preset {
    Fast,
    Balanced,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RateControl {
    Cqp,
    Cbr,
    /// Constant QP under a peak-rate HRD [spec r03 §10.4].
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

/// The encoder's parameters [spec r03 §2.2].
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub preset: Preset,
    pub rate_control: RateControl,
    /// `cqp`: the QP of IDR pictures.
    pub qp_i: u8,
    /// `cqp`: the QP of P pictures.
    pub qp_p: u8,
    /// `cbr` target, bit/s (0 = unset).
    pub bitrate: u32,
    /// The HRD rate; 0 = `bitrate`.
    pub max_bitrate: u32,
    /// CPB size, bits (0 = unset).
    pub buffer_size: u32,
    pub qp_min: u8,
    pub qp_max: u8,
    /// The periodic IDR interval (0 none, 1 every picture: r01's stream, D-66);
    /// `None` = the latency's default [spec r03 §2.2, §4.1, §11].
    pub gop: Option<u32>,
    /// Must be 0 in r02 (D-68).
    pub intra_refresh: u32,
    /// Selects the `gop` default only [spec r03 §11].
    pub latency: Latency,
    /// Must be 0 in r02 (D-23).
    pub slice_max_bytes: u32,
    pub packing: Packing,
    pub fps_num: u32,
    pub fps_den: u32,
    pub matrix: Matrix,
    pub range: Range,
    pub primaries: Primaries,
    pub transfer: Transfer,
    /// 0 = `auto`, else a `general_level_idc` of Table 5-1.
    pub level: u8,
    pub max_payload: u32,
}

impl Config {
    /// The defaults of [spec r03 §2.2].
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

    /// `gop` with the latency's default (300 `offline`, 0 `low`).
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

    /// The signalled HRD `(R, B)` in `cbr` [spec r03 §10.2.1].
    pub fn hrd(&self) -> Option<(u32, u32)> {
        match self.rate_control {
            RateControl::Cqp => None,
            RateControl::Cbr | RateControl::Vbr => {
                Some(((self.max_rate() >> 6) << 6, (self.buffer_size >> 4) << 4))
            }
        }
    }

    /// Refuse what [spec r03 §2.2] refuses at configuration.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let e = ConfigError;
        let rate_ok = |v: u32| (1000..=960_000_000).contains(&v);
        if self.qp_i > 51 || self.qp_p > 51 || self.qp_min > self.qp_max || self.qp_max > 51 {
            return Err(e);
        }
        if self.gop() > 0x7FFF_FFFF {
            return Err(e);
        }
        // [spec r03 §2.2]: `intra_refresh` 0 or 2…4096, nonzero only with
        // `gop = 0`; `slice_max_bytes` 0 or 64…65535.
        if self.intra_refresh == 1 || self.intra_refresh > 4096 {
            return Err(e);
        }
        if self.intra_refresh > 0 && self.gop() != 0 {
            return Err(e);
        }
        if self.slice_max_bytes != 0 && !(64..=65535).contains(&self.slice_max_bytes) {
            return Err(e);
        }
        if !(1..=65535).contains(&self.fps_num) || !(1..=65535).contains(&self.fps_den) {
            return Err(e);
        }
        if self.fps_num as u64 > 300 * self.fps_den as u64 {
            return Err(e);
        }
        if !(64..=65518).contains(&self.max_payload) {
            return Err(e);
        }
        if self.level != 0 && !LEVELS.iter().any(|l| l.idc == self.level) {
            return Err(e);
        }
        if let Some((r, b)) = self.hrd() {
            let m = self.max_rate();
            let rates_ok = match self.rate_control {
                RateControl::Vbr => rate_ok(self.max_bitrate),
                _ => rate_ok(self.bitrate) && rate_ok(m) && m >= self.bitrate,
            };
            if !rates_ok {
                return Err(e);
            }
            if !rate_ok(self.buffer_size) {
                return Err(e);
            }
            // [spec r03 §10.2.1, D-39]: `icrd0` fits its 24-bit field.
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

// ── integer helpers [spec r03 §0.3, §13] ──────────────────────────────────

/// `udiv64(n, d)` [spec r03 §0.3]: `(n div d, n mod d)` by sixty-four
/// passes of shift-and-subtract; `d` in `[1, 2^32)` (0 gives `(0, n)`).
pub fn udiv64(n: u64, d: u32) -> (u64, u64) {
    if d == 0 {
        return (0, n);
    }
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

/// `ilog2(v)` for `v ≥ 1` [spec r03 §0.3].
fn ilog2(v: u64) -> i32 {
    63 - v.leading_zeros() as i32
}

/// `(addr mod w, addr div w)` of a raster address; `(0, 0)` for `w = 0`.
fn split_addr(addr: usize, w: usize) -> (usize, usize) {
    match core::num::NonZeroUsize::new(w) {
        Some(d) => (addr % d, addr / d),
        None => (0, 0),
    }
}

/// `a mod b` for `b > 0` (0 for `b = 0`).
fn rem_u32(a: u32, b: u32) -> u32 {
    match core::num::NonZeroU32::new(b) {
        Some(d) => a % d,
        None => 0,
    }
}

/// `⌈a / b⌉` for `b > 0` (0 for `b = 0`).
fn div_ceil_u32(a: u32, b: u32) -> u32 {
    match core::num::NonZeroU32::new(b) {
        Some(d) => a.div_ceil(d.get()),
        None => 0,
    }
}

/// `clip(lo, hi, v)` [spec r03 §0.3], without `Ord::clamp` (a PIC rule:
/// it panics on an inverted range).
fn clip_qp(v: i32, lo: u8, hi: u8) -> i32 {
    v.max(lo as i32).min(hi as i32)
}

// ── geometry and level [spec r03 §3.3, §3.6, §5.2] ───────────────────────

/// The geometry of a `w × h` surface [spec r03 §3.3, §3.6].
pub fn dims_of(w: u32, h: u32) -> Dims {
    let (we, he) = ((w + (w & 1)) as usize, (h + (h & 1)) as usize);
    Dims {
        we,
        he,
        wc: we.div_ceil(8) * 8,
        hc: he.div_ceil(8) * 8,
    }
}

/// CTBs across and down [spec r03 §3.6].
pub fn ctbs_of(d: &Dims) -> (usize, usize) {
    (d.wc.div_ceil(32), d.hc.div_ceil(32))
}

/// Whether level `l` qualifies [spec r03 §5.2.1].
pub fn qualifies(l: &Level, d: &Dims, fps_num: u32, fps_den: u32, hrd: Option<(u32, u32)>) -> bool {
    let ps = (d.wc * d.hc) as u64;
    let mp = l.max_luma_ps as u64;
    ps <= mp
        && (d.wc as u64) * (d.wc as u64) <= 8 * mp
        && (d.hc as u64) * (d.hc as u64) <= 8 * mp
        && ps * fps_num as u64 <= l.max_luma_sr as u64 * fps_den as u64
        && fps_num as u64 <= 300 * fps_den as u64
        && match hrd {
            Some((r, b)) => {
                r as u64 <= CPB_BR_NAL_FACTOR * l.max_br as u64
                    && b as u64 <= CPB_BR_NAL_FACTOR * l.max_cpb as u64
            }
            None => true,
        }
}

/// The stream's level [spec r03 §5.2.1, D-17]: the first qualifying entry
/// (`level = 0`, auto) or the explicit one if it qualifies.
pub fn choose_level(
    level: u8,
    d: &Dims,
    fps_num: u32,
    fps_den: u32,
    hrd: Option<(u32, u32)>,
) -> Option<&'static Level> {
    LEVELS
        .iter()
        .find(|l| (level == 0 || l.idc == level) && qualifies(l, d, fps_num, fps_den, hrd))
}

/// The access-unit caps `(cap0, capn)` in bytes [spec r03 §5.2.2, D-18].
pub fn au_caps(l: &Level, ps: u32, fps_num: u32, fps_den: u32) -> (u64, u64) {
    let m0 = (300 * ps as u64).max(l.max_luma_sr as u64);
    let cap0 = udiv64(3 * m0, 600 * l.min_cr).0;
    let capn = udiv64(
        3 * l.max_luma_sr as u64 * fps_den as u64,
        2 * fps_num * l.min_cr,
    )
    .0;
    (cap0, capn)
}

/// Slice bytes one CTU can add, emulation prevention included: a margin
/// over [spec r03 §14.1]'s 16 KiB (review F-6: that bound omits emulation
/// prevention).
pub const CTU_MARGIN: u64 = 24 * 1024;

/// The access-unit buffer a stream needs [spec r03 §14.1]: an attempt is
/// abandoned once past its cap, so the buffer holds the cap (or the most an
/// attempt can write, if smaller) plus one CTU and the prefix.
pub fn au_needed(cap: u64, ctbs: usize) -> u64 {
    cap.min(CTU_MARGIN * ctbs as u64) + CTU_MARGIN + 1024
}

// ── buffers ───────────────────────────────────────────────────────────────

/// Buffer sizes for surfaces up to `max_w × max_h` [spec r03 §14.1].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    /// Bytes of a 4:2:0 picture (one slot of `pics`), and levels (`lev`).
    pub pic: usize,
    /// 4×4 units.
    pub units: usize,
    /// CTBs (`sao`).
    pub ctbs: usize,
}

impl Caps {
    pub fn new(max_w: u32, max_h: u32) -> Self {
        let d = dims_of(max_w, max_h);
        let (cw, ch) = ctbs_of(&d);
        Self {
            pic: d.pic(),
            units: (d.wc / 4) * (d.hc / 4),
            ctbs: cw * ch,
        }
    }

    /// Picture slots `Bufs::pics` holds for `cfg` [spec r03 §14.1]: the
    /// source, the reconstruction and the decoded picture (the reference),
    /// and for configurations that write P pictures (`gop ≠ 1`) the
    /// previous source of the static rule (§3.7).
    pub fn slots(cfg: &Config) -> usize {
        if cfg.gop() == 1 {
            3
        } else {
            4
        }
    }

    fn admits(&self, d: &Dims) -> bool {
        let (cw, ch) = ctbs_of(d);
        d.pic() <= self.pic && (d.wc / 4) * (d.hc / 4) <= self.units && cw * ch <= self.ctbs
    }
}

/// The access-unit buffer for surfaces up to `max_w × max_h` at the
/// configured rate and level [spec r03 §14.1]; 0 when no level admits the
/// largest surface.
pub fn au_capacity(cfg: &Config, max_w: u32, max_h: u32) -> usize {
    let d = dims_of(max_w, max_h);
    let (cw, ch) = ctbs_of(&d);
    let ps = (d.wc * d.hc) as u32;
    match choose_level(cfg.level, &d, cfg.fps_num, cfg.fps_den, cfg.hrd()) {
        Some(l) => {
            let (c0, cn) = au_caps(l, ps, cfg.fps_num, cfg.fps_den);
            au_needed(c0.max(cn), cw * ch).min(usize::MAX as u64 >> 1) as usize
        }
        None => 0,
    }
}

/// The caller's buffers.
pub struct Bufs<'a> {
    /// The assembled frame: `W × H` pixels, RGBA8 or RGB565.
    pub rgb: &'a [u8],
    /// [`Caps::slots`] picture slots of [`Caps::pic`] bytes: sources,
    /// reconstruction and the decoded picture ([`Encoder::decoded`]).
    pub pics: &'a mut [u8],
    /// Quantised levels at their sample positions.
    pub lev: &'a mut [i16],
    pub units: &'a mut [Unit],
    pub sao: &'a mut [SaoCtb],
    /// The access unit.
    pub au: &'a mut [u8],
    /// Slice RBSP scratch for a slice cap (`slice_max_bytes > 0`): as large
    /// as `au`; may be empty otherwise.
    pub rbsp: &'a mut [u8],
}

// ── output fragmentation [spec r03 §4.6] ──────────────────────────────────

/// Greedy NAL-boundary fragmentation (D-14), one fragment at a time.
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

// ── presentation clock [spec r03 §4.7] ────────────────────────────────────

/// The exact incremental 90 kHz clock (D-15).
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

// ── rate control [spec r03 §10.2] ─────────────────────────────────────────

#[derive(Clone, Copy, Debug, Default)]
struct Rc {
    r: u32,
    b: u32,
    icrd0: u32,
    /// `RT = R · fps_den`.
    rt_arrival: u64,
    /// HRD slack after the last removal; `None` before the stream's first.
    s: Option<i64>,
    /// `Rt = min(target, R)`.
    rt: u32,
    vb: i64,
    v: i64,
    qp: i32,
}

// ── the encoder ───────────────────────────────────────────────────────────

/// Why a frame was refused [spec r03 §2.1].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FrameError {
    /// `W` or `H` outside `[2, 8192]`, or larger than the buffers hold.
    Geometry,
    /// No level qualifies (or the explicit one does not) [spec r03 §5.2.1].
    Level,
    /// The new stream's access-unit buffer could not be obtained
    /// [spec r03 §14.1, D-64].
    Buffer,
}

/// What `begin_frame` decided.
#[derive(Clone, Copy, Debug)]
pub struct FrameStart {
    /// A `STREAM` record precedes this frame's unit [spec r03 §2.4].
    pub new_stream: bool,
    /// An IDR picture (`KEY` unit) [spec r03 §4.1].
    pub idr: bool,
    pub pts: i64,
}

/// What a finished frame was [spec r03 §16.3].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameInfo {
    pub pts: i64,
    pub new_stream: bool,
    /// An IDR picture (else P).
    pub idr: bool,
    pub qp: u8,
    /// Accepted ladder attempt: 0 first, 1 `q + 6`, 2 QP 51, 3 emergency.
    pub attempt: u8,
    /// CUs: 32×32, 16×16, 8×8 (but intra N×N), 8×8 intra N×N.
    pub cus: [u32; 4],
    /// P pictures: CUs skip, merge, AMVP, intra; and static CTUs.
    pub p_cus: [u32; 4],
    pub static_ctus: u32,
    /// SAO per CTB, luma and joint chroma: off, edge, band.
    pub sao_luma: [u32; 3],
    pub sao_chroma: [u32; 3],
    /// `nal_initial_cpb_removal_delay` (`cbr`).
    pub icrd: u32,
    pub level: u8,
    /// The access unit's cap and NAL bytes [spec r03 §5.2.2].
    pub cap: u64,
    pub nal_bytes: u32,
    /// Access-unit bytes in `Bufs::au`, and its NAL units
    /// ([`Encoder::nal_ends`]).
    pub au_len: usize,
    pub nals: usize,
    /// Slice segments of the picture [spec r03 §6.2].
    pub slices: u32,
    /// An intra-refresh P picture: its sweep position `j` and band CTB
    /// columns `[b0, b1)` [spec r03 §11.1].
    pub sweep_j: Option<u32>,
    pub band: (u32, u32),
}

/// NAL units an access unit can hold: VPS, SPS, PPS, SEI and up to 600
/// slice segments (level 6.x, [spec r03 §6.2]).
pub const MAX_NALS: usize = 608;

/// The slice coder after the last committed CTU [spec r03 §6.2, §14.2].
#[derive(Clone, Copy, Debug, Default)]
struct SliceSnap {
    raw_len: usize,
    cur: u32,
    n: u32,
    cabac: CabacState,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Idle,
    Convert(usize),
    Decide(usize),
    DeblockV(usize),
    DeblockH(usize),
    Sao(usize),
    Write(usize),
    Apply(usize),
    Ready,
}

/// Result of a step.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    /// More work for this frame.
    Working,
    /// The frame's access unit is in `Bufs::au`, its decoded picture at
    /// [`Encoder::decoded`].
    Done(FrameInfo),
    /// No frame in progress.
    Idle,
    /// A buffer was too small (cannot happen with [`Caps`] sizes and an
    /// access-unit buffer of at least [`Encoder::au_required`]).
    Overflow,
}

/// The picture slots of `Bufs::pics`, by role.
struct Slots<'b> {
    src: &'b mut [u8],
    prev: &'b mut [u8],
    refp: &'b mut [u8],
    rec: &'b mut [u8],
}

/// The HEVC encoder.
pub struct Encoder {
    cfg: Config,
    caps: Caps,
    /// `P` of [spec r03 §5.3, D-67].
    p_cfg: bool,
    /// A slice cap is in force [spec r03 §6.2].
    slices_on: bool,
    /// The refresh wave of the stream [spec r03 §11.1]: `cpf`, `sweep`, and
    /// the POC lsb width `Lp`.
    cpf: u32,
    sweep: u32,
    lp: u32,
    /// Test-only relaxations of §11.1 (`test_relax_refresh`).
    relax_limit: bool,
    force_edge: bool,
    /// `vbr`'s QP offset `dq` [spec r03 §10.4].
    dq: i32,
    nal_buf: [u32; MAX_NALS],
    // ── the slice in progress (slice cap) ──
    s_open: bool,
    s_first: usize,
    s_ctus: u32,
    s_in_pic: u32,
    s_snap: SliceSnap,
    ctu_ready: bool,
    /// The slice-mode attempt was abandoned past its limit.
    abandoned: bool,
    // ── stream [spec r03 §2.4] ──
    started: bool,
    w: u32,
    h: u32,
    d: Dims,
    wctb: usize,
    hctb: usize,
    level: Level,
    cap0: u64,
    capn: u64,
    fps_num: u32,
    fps_den: u32,
    clock: Clock,
    last_pts: i64,
    vps: [u8; 32],
    vps_len: usize,
    sps: [u8; 128],
    sps_len: usize,
    pps: [u8; 8],
    pps_len: usize,
    first_au: bool,
    /// Pictures coded since the last IDR picture, that one included
    /// [spec r03 §4.1].
    since_idr: u32,
    /// The slot indices of the source, previous source, decoded picture
    /// (reference) and reconstruction.
    s_src: usize,
    s_prev: usize,
    s_ref: usize,
    s_rec: usize,
    /// The last set-bitrate value, once one has applied.
    ctl_target: Option<u32>,
    rc: Rc,
    faults: u32,
    // ── control applying at the next frame [spec r03 §11] ──
    pend_rate: Option<(u32, u32)>,
    pend_bitrate: Option<u32>,
    pend_key: bool,
    // ── the frame in progress ──
    phase: Phase,
    rgba: bool,
    info: FrameInfo,
    /// `since_idr` of a P picture (its POC) [spec r03 §4.2].
    poc: u32,
    attempt: usize,
    ladder: [(u8, bool); 4],
    qp: u32,
    emergency: bool,
    f_limit: i64,
    prefix_len: usize,
    prefix_nals: usize,
    statics: u32,
    /// The CTU's luma decision is in progress (`Phase::Decide`).
    in_ctu: bool,
    /// The slice writer between CTUs: AU length, emulation-prevention zero
    /// run, partial byte, arithmetic coder.
    w_len: usize,
    w_zeros: u32,
    w_cur: u32,
    w_n: u32,
    w_cabac: CabacState,
    work: Work,
}

/// Work units of a step: one unit is about the time of predicting and
/// measuring a thousand luma samples (a few microseconds on bcm2712). The
/// costs of the other items are calibrated to it; they only decide where
/// steps end, never what is written [spec r03 §14.2].
const UNIT_SAMPLES: u32 = 1024;
/// Per CTB column of a conversion, deblocking or SAO-output row.
const COST_ROW_CTB: u32 = 2;
/// Per CTB of the SAO decision.
const COST_SAO_DECIDE: u32 = 12;
/// Per CTU of slice writing.
const COST_WRITE: u32 = 8;
/// Per CTU of the chroma pass, per emergency CTU and per static CTU.
const COST_CHROMA: u32 = 12;

impl Encoder {
    /// An encoder for surfaces up to `caps`.
    pub fn new(cfg: Config, caps: Caps) -> Result<Self, ConfigError> {
        cfg.validate()?;
        Ok(Self {
            cfg,
            caps,
            p_cfg: cfg.gop() != 1,
            slices_on: cfg.slice_max_bytes > 0,
            cpf: 0,
            sweep: 0,
            lp: 4,
            relax_limit: false,
            force_edge: false,
            dq: 0,
            nal_buf: [0; MAX_NALS],
            s_open: false,
            s_first: 0,
            s_ctus: 0,
            s_in_pic: 0,
            s_snap: SliceSnap::default(),
            ctu_ready: false,
            abandoned: false,
            started: false,
            w: 0,
            h: 0,
            d: Dims::default(),
            wctb: 0,
            hctb: 0,
            level: LEVELS[0],
            cap0: 0,
            capn: 0,
            fps_num: cfg.fps_num,
            fps_den: cfg.fps_den,
            clock: Clock::new(cfg.fps_num, cfg.fps_den),
            last_pts: 0,
            vps: [0; 32],
            vps_len: 0,
            sps: [0; 128],
            sps_len: 0,
            pps: [0; 8],
            pps_len: 0,
            first_au: true,
            since_idr: 0,
            s_src: 0,
            s_prev: 3,
            s_ref: 2,
            s_rec: 1,
            ctl_target: None,
            rc: Rc::default(),
            faults: 0,
            pend_rate: None,
            pend_bitrate: None,
            pend_key: false,
            phase: Phase::Idle,
            rgba: true,
            info: FrameInfo::default(),
            poc: 0,
            attempt: 0,
            ladder: [(0, false); 4],
            qp: 0,
            emergency: false,
            f_limit: 0,
            prefix_len: 0,
            prefix_nals: 0,
            statics: 0,
            in_ctu: false,
            w_len: 0,
            w_zeros: 0,
            w_cur: 0,
            w_n: 0,
            w_cabac: CabacState::default(),
            work: Work::new(),
        })
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// The end offsets of the last access unit's framed NAL units.
    pub fn nal_ends(&self) -> &[u32] {
        &self.nal_buf[..self.info.nals]
    }

    /// **Test only.** Remove one of §11.1's refresh constraints, to show
    /// that the join tests detect its absence [spec r03 §11.1, §15]:
    /// `no_vector_limit` drops the clean-region legality; `force_edge_mode`
    /// replaces the band-edge restriction by an adversarial choice (mode 34,
    /// which reads the above-right samples). The `encode_hevc` module never
    /// calls this; with both `false` (the default) the encoder is the
    /// specification's.
    pub fn test_relax_refresh(&mut self, no_vector_limit: bool, force_edge_mode: bool) {
        self.relax_limit = no_vector_limit;
        self.force_edge = force_edge_mode;
    }

    /// Faults counted so far (ignored set-frame-rate records) [spec r03 §11].
    pub fn faults(&self) -> u32 {
        self.faults
    }

    // ── control [spec r03 §11] ──

    /// Make the next coded frame an IDR picture [spec r03 §4.1, §11]; a key
    /// request applying at a refused frame is carried.
    pub fn force_key(&mut self) {
        self.pend_key = true;
    }

    /// Set the target bitrate from the next frame on [spec r03 §10.2.5].
    pub fn set_bitrate(&mut self, v: u32) {
        self.pend_bitrate = Some(v);
    }

    /// Set the frame rate from the next frame on [spec r03 §11].
    pub fn set_frame_rate(&mut self, num: u32, den: u32) {
        self.pend_rate = Some((num, den));
    }

    /// Whether a frame is being coded (call `step`).
    pub fn busy(&self) -> bool {
        self.phase != Phase::Idle
    }

    /// The stream's geometry.
    pub fn dims(&self) -> Dims {
        self.d
    }

    /// The access-unit buffer the open stream needs [spec r03 §14.1, D-64].
    pub fn au_required(&self) -> usize {
        let n = au_needed(self.cap0.max(self.capn), self.wctb * self.hctb);
        n.min(usize::MAX as u64 >> 1) as usize
    }

    /// The last decoded picture (the reference of the next P picture),
    /// `Wc × Hc` luma then Cb, Cr [spec r03 §7.14].
    pub fn decoded<'b>(&self, pics: &'b [u8]) -> &'b [u8] {
        let n = self.d.pic();
        &pics[self.s_ref * n..(self.s_ref + 1) * n]
    }

    /// Whether a pending set-frame-rate record would be adopted at a frame
    /// of geometry `d` [spec r03 §11]; `Some(true)` when the rate changes.
    fn judge_rate(&self, d: &Dims) -> (Option<(u32, u32)>, bool) {
        let cur = (self.fps_num, self.fps_den);
        match self.pend_rate {
            Some(r) if r != cur => {
                let ok = (1..=65535).contains(&r.0)
                    && (1..=65535).contains(&r.1)
                    && r.0 as u64 <= 300 * r.1 as u64
                    && choose_level(self.cfg.level, d, r.0, r.1, self.cfg.hrd()).is_some();
                (if ok { Some(r) } else { None }, true)
            }
            _ => (None, false),
        }
    }

    /// The access-unit buffer the next frame needs if it is `w × h`
    /// [spec r03 §14.1]: the current stream's need, or the new stream's when
    /// the frame starts one; `None` when it would be refused anyway. Pure:
    /// a caller grows `Bufs::au` to this before `begin_frame`.
    pub fn au_needed_for(&self, w: u32, h: u32) -> Option<usize> {
        if !(2..=8192).contains(&w) || !(2..=8192).contains(&h) {
            return None;
        }
        let d = dims_of(w, h);
        if !self.caps.admits(&d) {
            return None;
        }
        let (adopt, _) = self.judge_rate(&d);
        let rate = adopt.unwrap_or((self.fps_num, self.fps_den));
        if self.started && w == self.w && h == self.h && adopt.is_none() {
            return Some(self.au_required());
        }
        let l = choose_level(self.cfg.level, &d, rate.0, rate.1, self.cfg.hrd())?;
        let (c0, cn) = au_caps(l, (d.wc * d.hc) as u32, rate.0, rate.1);
        let (cw, ch) = ctbs_of(&d);
        Some(au_needed(c0.max(cn), cw * ch).min(usize::MAX as u64 >> 1) as usize)
    }

    /// A refused frame [spec r03 §2.1, D-63]: nothing is coded, and while a
    /// stream is open the clock steps as for a coded frame. No other stream
    /// state changes; a force key is carried to the next coded frame.
    fn refuse(&mut self, e: FrameError) -> Result<FrameStart, FrameError> {
        if self.started {
            self.last_pts += self.clock.step();
        }
        Err(e)
    }

    /// Apply a set-bitrate record at the frame now arriving [spec r03
    /// §10.2.5, §11]: it takes effect at a refused frame too.
    fn take_bitrate(&mut self) {
        if let Some(v) = self.pend_bitrate.take() {
            self.ctl_target = Some(v);
            if self.started && self.cfg.hrd().is_some() {
                self.rc.rt = v.min(self.rc.r);
            }
        }
    }

    /// A frame the caller refused before it reached the encoder (a
    /// malformed or oversized surface, a damage frame with no retained
    /// surface): a geometry refusal [spec r03 §2.1, §3.1, §11].
    pub fn refuse_frame(&mut self) {
        self.take_bitrate();
        let _ = self.refuse(FrameError::Geometry);
    }

    /// Begin the next frame, `w × h` pixels (RGBA8 when `rgba`, else
    /// RGB565), read from `Bufs::rgb` by the following steps; `au_len` is
    /// the access-unit buffer the caller holds (a new stream that needs more
    /// is refused, §14.1).
    pub fn begin_frame(
        &mut self,
        w: u32,
        h: u32,
        rgba: bool,
        au_len: usize,
    ) -> Result<FrameStart, FrameError> {
        self.take_bitrate();
        if !(2..=8192).contains(&w) || !(2..=8192).contains(&h) {
            // §11: a set-frame-rate record is held over a geometry refusal.
            return self.refuse(FrameError::Geometry);
        }
        let d = dims_of(w, h);
        if !self.caps.admits(&d) {
            return self.refuse(FrameError::Geometry);
        }
        let hrd = self.cfg.hrd();
        let mut rate = (self.fps_num, self.fps_den);
        let (adopt, judged) = self.judge_rate(&d);
        let pend = self.pend_rate.take();
        if let Some(r) = adopt {
            rate = r;
        } else if judged {
            self.faults = self.faults.saturating_add(1);
        }
        let rate_changed = adopt.is_some();
        let new_stream = !self.started || w != self.w || h != self.h || rate_changed;
        let mut level = None;
        if new_stream {
            let l = match choose_level(self.cfg.level, &d, rate.0, rate.1, hrd) {
                Some(l) => *l,
                None => return self.refuse(FrameError::Level),
            };
            let (c0, cn) = au_caps(&l, (d.wc * d.hc) as u32, rate.0, rate.1);
            let (cw, ch) = ctbs_of(&d);
            if au_needed(c0.max(cn), cw * ch) > au_len as u64 {
                if rate_changed {
                    // Not adopted: judged again at the next frame.
                    self.pend_rate = pend;
                }
                return self.refuse(FrameError::Buffer);
            }
            level = Some(l);
        }
        // §4.7: the frame is timed on the clock in force before it.
        let pts = if self.started {
            self.last_pts + self.clock.step()
        } else {
            0
        };
        if let Some(l) = level {
            self.start_stream(w, h, d, rate, l);
        }
        self.started = true;
        self.last_pts = pts;
        self.rgba = rgba;
        // [spec r03 §4.1].
        let gop = self.cfg.gop();
        let idr = new_stream || self.pend_key || (gop > 0 && self.since_idr >= gop);
        self.pend_key = false;
        self.poc = if idr { 0 } else { self.since_idr };
        self.info = FrameInfo {
            pts,
            new_stream,
            idr,
            level: self.level.idc,
            ..FrameInfo::default()
        };
        // The ladder [spec r03 §10.3].
        let q = match self.cfg.rate_control {
            RateControl::Cqp => {
                if idr {
                    self.cfg.qp_i
                } else {
                    self.cfg.qp_p
                }
            }
            RateControl::Cbr => self.rc.qp as u8,
            RateControl::Vbr => {
                // [spec r03 §10.4].
                let base = if idr { self.cfg.qp_i } else { self.cfg.qp_p } as i32;
                (base + self.dq).min(self.cfg.qp_max as i32) as u8
            }
        };
        // The refresh wave [spec r03 §11.1].
        if !idr && self.sweep > 0 {
            let j = rem_u32(self.poc - 1, self.sweep);
            let b0 = if j == 0 { 0 } else { j * self.cpf - 1 };
            let b1 = ((j + 1) * self.cpf).min(self.wctb as u32);
            self.info.sweep_j = Some(j);
            self.info.band = (b0, b1);
        }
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

    fn start_stream(&mut self, w: u32, h: u32, d: Dims, rate: (u32, u32), level: Level) {
        let hrd = self.cfg.hrd();
        let ps = (d.wc * d.hc) as u32;
        self.w = w;
        self.h = h;
        self.d = d;
        (self.wctb, self.hctb) = ctbs_of(&d);
        self.level = level;
        (self.cap0, self.capn) = au_caps(&level, ps, rate.0, rate.1);
        self.fps_num = rate.0;
        self.fps_den = rate.1;
        self.clock = Clock::new(rate.0, rate.1);
        // [spec r03 §11.1, D-69, D-73].
        let p = self.cfg.intra_refresh;
        if p > 0 {
            self.cpf = div_ceil_u32(self.wctb as u32, p);
            self.sweep = div_ceil_u32(self.wctb as u32, self.cpf);
            let mut lp = 4;
            while (1u32 << (lp - 1)) < self.sweep {
                lp += 1;
            }
            self.lp = lp;
        } else {
            (self.cpf, self.sweep, self.lp) = (0, 0, 4);
        }
        let seq = SeqInfo {
            level_idc: level.idc,
            d,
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
            p: self.p_cfg,
            lp: self.lp,
        };
        self.vps_len = syntax::vps(level.idc, self.p_cfg, &mut self.vps);
        self.sps_len = syntax::sps(&seq, &mut self.sps);
        self.pps_len = syntax::pps(self.slices_on, &mut self.pps);
        self.first_au = true;
        self.since_idr = 0;
        // Fresh slots: no reference, no previous source (§2.4).
        (self.s_src, self.s_rec, self.s_ref, self.s_prev) = (0, 1, 2, 3);
        self.dq = 0;
        if let Some((r, b)) = hrd {
            // [spec r03 §10.2.1, §10.2.4; spec r03 §10.4].
            let vb = b as i64 * rate.0 as i64;
            let vbr = self.cfg.rate_control == RateControl::Vbr;
            let rt = if vbr {
                self.ctl_target.map_or(r, |v| v.min(r))
            } else {
                self.ctl_target.unwrap_or(self.cfg.bitrate).min(r)
            };
            let bt = udiv64(rt as u64 * rate.1 as u64, rate.0).0;
            let bpm = udiv64(bt * 256, ps).0;
            let qp0 = if bpm == 0 { 51 } else { 46 - 3 * ilog2(bpm) };
            self.rc = Rc {
                r,
                b,
                icrd0: udiv64(90_000 * b as u64, r).0 as u32,
                rt_arrival: r as u64 * rate.1 as u64,
                s: None,
                rt,
                vb,
                v: if vbr { vb } else { vb >> 1 },
                qp: clip_qp(qp0, self.cfg.qp_min, self.cfg.qp_max),
            };
        }
    }

    /// The parameter sets as framed in the stream's access units (each NAL
    /// unit with its two header bytes, emulation prevention applied).
    fn param_nals(&self, out: &mut [u8; 256]) -> Option<[(usize, usize); 3]> {
        let mut at = 0;
        let mut r = [(0, 0); 3];
        let sets: [(u8, &[u8]); 3] = [
            (NAL_VPS, &self.vps[..self.vps_len]),
            (NAL_SPS, &self.sps[..self.sps_len]),
            (NAL_PPS, &self.pps[..self.pps_len]),
        ];
        for (i, (ty, rbsp)) in sets.iter().enumerate() {
            let end = write_nal(out, at, false, *ty, rbsp)?;
            r[i] = (at + 4, end);
            at = end;
        }
        Some(r)
    }

    /// The stream's hvcC record [spec r03 §4.5]; `None` when `out` is too
    /// small.
    pub fn hvcc(&self, out: &mut [u8]) -> Option<usize> {
        let mut tmp = [0u8; 256];
        let r = self.param_nals(&mut tmp)?;
        syntax::hvcc(
            self.level.idc,
            [
                &tmp[r[0].0..r[0].1],
                &tmp[r[1].0..r[1].1],
                &tmp[r[2].0..r[2].1],
            ],
            out,
        )
    }

    /// The picture slots by role (the stream's picture size).
    fn slots<'b>(&self, pics: &'b mut [u8]) -> Option<Slots<'b>> {
        let n = self.d.pic();
        let count = (pics.len() / n.max(1)).min(4);
        let mut parts: [&'b mut [u8]; 4] = [&mut [], &mut [], &mut [], &mut []];
        for (i, c) in pics.chunks_exact_mut(n.max(1)).take(count).enumerate() {
            parts[i] = c;
        }
        if count < 3 {
            return None;
        }
        let mut take = |i: usize| core::mem::take(&mut parts[i]);
        let src = take(self.s_src);
        let rec = take(self.s_rec);
        let refp = take(self.s_ref);
        let prev = if self.s_prev < count {
            take(self.s_prev)
        } else {
            &mut []
        };
        Some(Slots {
            src,
            prev,
            refp,
            rec,
        })
    }

    /// Run the frame in progress for about `budget` work units (a unit is
    /// about a thousand luma samples of work; at least one item runs).
    pub fn step(&mut self, b: &mut Bufs<'_>, budget: u32) -> Status {
        let mut spent = 0u32;
        loop {
            if spent >= budget.max(1) {
                return Status::Working;
            }
            let ctbs = self.wctb * self.hctb;
            match self.phase {
                Phase::Idle => return Status::Idle,
                Phase::Ready => {
                    self.phase = Phase::Idle;
                    return Status::Done(self.info);
                }
                Phase::Convert(row) => {
                    if row == 0 && b.au.len() < self.au_required() {
                        return Status::Overflow;
                    }
                    if !self.convert_row(b, row) {
                        return Status::Overflow;
                    }
                    spent += COST_ROW_CTB * self.wctb as u32;
                    if row + 1 == self.hctb {
                        if !self.start_attempt(b) {
                            return Status::Overflow;
                        }
                    } else {
                        self.phase = Phase::Convert(row + 1);
                    }
                }
                Phase::Decide(ctb) => match self.decide(b, ctb) {
                    Some(c) => spent += c,
                    None => return Status::Overflow,
                },
                Phase::DeblockV(row) | Phase::DeblockH(row) => {
                    let vertical = matches!(self.phase, Phase::DeblockV(_));
                    let Some(sl) = self.slots(b.pics) else {
                        return Status::Overflow;
                    };
                    loopfilter::deblock_row(sl.rec, b.units, &self.d, self.qp, row, vertical);
                    spent += COST_ROW_CTB * self.wctb as u32;
                    self.phase = match (row + 1 == self.hctb, vertical) {
                        (false, true) => Phase::DeblockV(row + 1),
                        (true, true) => Phase::DeblockH(0),
                        (false, false) => Phase::DeblockH(row + 1),
                        (true, false) if self.slices_on => {
                            // Slices were written with the decisions; SAO is
                            // off (§6.2, D-77).
                            for v in b.sao.iter_mut().take(ctbs) {
                                *v = SaoCtb::default();
                            }
                            if !self.end_attempt(b) {
                                return Status::Overflow;
                            }
                            continue;
                        }
                        (true, false) => Phase::Sao(0),
                    };
                }
                Phase::Sao(ctb) => {
                    let (rx, ry) = split_addr(ctb, self.wctb);
                    b.sao[ctb] = if self.emergency {
                        SaoCtb::default()
                    } else {
                        spent += COST_SAO_DECIDE;
                        let Some(sl) = self.slots(b.pics) else {
                            return Status::Overflow;
                        };
                        loopfilter::sao_decide(sl.src, sl.rec, &self.d, self.qp, rx, ry)
                    };
                    self.phase = if ctb + 1 == ctbs {
                        Phase::Write(0)
                    } else {
                        Phase::Sao(ctb + 1)
                    };
                }
                Phase::Write(ctb) => {
                    spent += COST_WRITE;
                    match self.write_ctu(b, ctb) {
                        Some(true) => {}
                        Some(false) => {
                            // Abandoned past its limit, or complete: judge it.
                            if !self.end_attempt(b) {
                                return Status::Overflow;
                            }
                        }
                        None => return Status::Overflow,
                    }
                }
                Phase::Apply(row) => {
                    spent += 3 * COST_ROW_CTB * self.wctb as u32;
                    if !self.apply_row(b, row) {
                        return Status::Overflow;
                    }
                    if row + 1 == self.hctb {
                        self.finish_frame();
                        self.phase = Phase::Ready;
                    } else {
                        self.phase = Phase::Apply(row + 1);
                    }
                }
            }
        }
    }

    fn convert_row(&mut self, b: &mut Bufs<'_>, row: usize) -> bool {
        let s = Surface {
            data: b.rgb,
            w: self.w,
            h: self.h,
            rgba: self.rgba,
        };
        let c = colour::coeffs(self.cfg.matrix, self.cfg.range);
        let y0 = 32 * row;
        let y1 = (y0 + 32).min(self.d.hc);
        let d = self.d;
        match self.slots(b.pics) {
            Some(sl) => {
                colour::convert_rows(&s, &c, &d, y0, y1, sl.src);
                true
            }
            None => false,
        }
    }

    /// Frame one parameter-set or SEI NAL unit into the access unit.
    fn put_nal(&mut self, b: &mut Bufs<'_>, ty: u8, rbsp: &[u8]) -> bool {
        let at = self.info.au_len;
        match write_nal(b.au, at, self.cfg.packing == Packing::Length, ty, rbsp) {
            Some(end) => self.push_nal(end),
            None => false,
        }
    }

    /// Record a NAL unit ending at `end`.
    fn push_nal(&mut self, end: usize) -> bool {
        match self.nal_buf.get_mut(self.info.nals) {
            Some(e) => {
                *e = end as u32;
                self.info.nals += 1;
                self.info.au_len = end;
                true
            }
            None => false,
        }
    }

    /// Begin a coding attempt of the picture [spec r03 §10.3].
    fn start_attempt(&mut self, b: &mut Bufs<'_>) -> bool {
        let (qp, emergency) = self.ladder[self.attempt];
        self.qp = qp as u32;
        self.emergency = emergency;
        if self.attempt == 0 {
            self.info.au_len = 0;
            self.info.nals = 0;
            // [spec r03 §4.3]: VPS, SPS, PPS in IDR access units and at
            // refresh sweep starts; the SEI in `cbr` and `vbr` and at sweep
            // starts.
            let sweep_start = self.info.sweep_j == Some(0);
            if self.info.idr || sweep_start {
                let (vps, sps, pps) = (self.vps, self.sps, self.pps);
                if !self.put_nal(b, NAL_VPS, &vps[..self.vps_len])
                    || !self.put_nal(b, NAL_SPS, &sps[..self.sps_len])
                    || !self.put_nal(b, NAL_PPS, &pps[..self.pps_len])
                {
                    return false;
                }
            }
            let mut icrd = None;
            if self.cfg.hrd().is_some() {
                // [spec r03 §10.2.2].
                let rc = self.rc;
                let num = self.fps_num;
                let v = match rc.s {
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
                self.f_limit = (udiv64(rc.r as u64 * v as u64, 90_000).0 * num as u64) as i64;
                self.info.icrd = v;
                icrd = Some(v);
            }
            let recovery = if sweep_start {
                Some(self.sweep - 1)
            } else {
                None
            };
            if icrd.is_some() || recovery.is_some() {
                let mut sei = [0u8; 40];
                let n = syntax::sei(icrd, recovery, &mut sei);
                if !self.put_nal(b, NAL_SEI_PREFIX, &sei[..n]) {
                    return false;
                }
            }
            self.prefix_len = self.info.au_len;
            self.prefix_nals = self.info.nals;
        } else {
            self.info.au_len = self.prefix_len;
            self.info.nals = self.prefix_nals;
        }
        self.in_ctu = false;
        self.statics = 0;
        self.s_open = false;
        self.s_in_pic = 0;
        self.ctu_ready = false;
        self.info.slices = 0;
        self.phase = Phase::Decide(0);
        true
    }

    /// The refresh role of CTB column `rx` in the picture [spec r03 §11.1].
    fn role(&self, rx: usize) -> Refresh {
        let Some(j) = self.info.sweep_j else {
            return Refresh::NONE;
        };
        let (b0, b1) = (self.info.band.0 as usize, self.info.band.1 as usize);
        if rx < b0 {
            Refresh {
                xl: if self.relax_limit {
                    i32::MAX
                } else {
                    (32 * j * self.cpf) as i32 - 6
                },
                ..Refresh::NONE
            }
        } else if rx < b1 {
            Refresh {
                band: true,
                edge: if b1 < self.wctb { 32 * b1 } else { usize::MAX },
                force_edge_mode: self.force_edge,
                ..Refresh::NONE
            }
        } else {
            Refresh::NONE
        }
    }

    /// One item of the decision of CTU `ctb` [spec r03 §9.2, §14.2]: a
    /// CU-coding alternative, a static CTU, an emergency CTU, or the chroma
    /// pass; with a slice cap, also the coding of the decided CTU and its
    /// size test (§6.2). Returns the work units spent.
    fn decide(&mut self, b: &mut Bufs<'_>, ctb: usize) -> Option<u32> {
        if self.slices_on {
            if self.ctu_ready {
                return self.code_slice_ctu(b, ctb);
            }
            if !self.s_open {
                self.open_slice(b, ctb)?;
            }
        }
        let (rx, ry) = split_addr(ctb, self.wctb);
        let (x0, y0) = (32 * rx, 32 * ry);
        let emergency = self.emergency;
        let p_slice = !self.info.idr;
        let d = self.d;
        let refresh = self.role(rx);
        let first_ctb = if self.slices_on { self.s_first } else { 0 };
        let sl = self.slots(b.pics)?;
        // [spec r03 §3.7]: band CTUs are always intra, never static.
        let is_static = p_slice
            && !emergency
            && !refresh.band
            && !self.in_ctu
            && decide::ctb_static(sl.src, sl.prev, &d, rx, ry);
        let mut p = PicCtx {
            d,
            wctb: self.wctb,
            qp: self.qp,
            qpc: QPC[self.qp as usize] as u32,
            balanced: self.cfg.preset == Preset::Balanced,
            p_slice,
            src: sl.src,
            rec: sl.rec,
            lev: b.lev,
            units: b.units,
            refp: sl.refp,
            first_ctb,
            refresh,
        };
        let work = &mut self.work;
        let chroma_pass = |work: &mut Work, p: &mut PicCtx<'_>, em: bool| {
            let mut cus = [(0u16, 0u16, 0u8); 64];
            let mut n = 0;
            for_each_cu(p.units, &d, x0, y0, &mut |x, y, l| {
                cus[n] = (x as u16, y as u16, l as u8);
                n += 1;
            });
            for &(x, y, l) in cus.iter().take(n) {
                work.chroma_cu(p, x as usize, y as usize, l as u32, em);
            }
        };
        let spent = if emergency {
            // [spec r03 §9.12]: a refresh band's CUs take the IDR form.
            emergency_cus(&d, x0, y0, &mut |x, y, l| {
                if p_slice && !refresh.band {
                    work.emergency_p_cu(&mut p, x, y, l);
                } else {
                    work.emergency_cu(&mut p, x, y, l);
                }
            });
            chroma_pass(work, &mut p, true);
            COST_CHROMA
        } else if is_static {
            // [spec r03 §3.7, §9.19].
            work.static_ctu(&mut p, x0, y0);
            chroma_pass(work, &mut p, false);
            self.statics += 1;
            COST_CHROMA
        } else if !self.in_ctu || work.depth > 0 {
            if !self.in_ctu {
                work.begin_ctu(x0, y0);
                self.in_ctu = true;
            }
            let (samples, _) = work.ctu_step(&mut p);
            return Some(samples / UNIT_SAMPLES + 1);
        } else {
            // The chroma pass in z-order [spec r03 §9.9, §9.18].
            chroma_pass(work, &mut p, false);
            self.in_ctu = false;
            COST_CHROMA
        };
        if self.slices_on {
            // [spec r03 §6.2, D-78]: the decided CTU is coded next.
            self.ctu_ready = true;
            return Some(spent);
        }
        self.phase = if ctb + 1 == self.wctb * self.hctb {
            Phase::DeblockV(0)
        } else {
            Phase::Decide(ctb + 1)
        };
        Some(spent)
    }

    /// The slice segment header of a slice starting at CTU `first`.
    fn slice_head(&self, first: usize) -> SliceHead {
        let ctbs = (self.wctb * self.hctb) as u32;
        let p_slice = !self.info.idr;
        SliceHead {
            qp: self.qp,
            poc: if p_slice {
                Some((self.poc & ((1 << self.lp) - 1), self.lp))
            } else {
                None
            },
            address: first,
            // ⌈log2(wctb·hctb)⌉ bits.
            address_bits: 32 - (ctbs.max(1) - 1).leading_zeros(),
            capped: self.slices_on,
        }
    }

    /// Open a slice at CTU `first` [spec r03 §6.2 step 1]: its header into
    /// the RBSP scratch, fresh contexts.
    fn open_slice(&mut self, b: &mut Bufs<'_>, first: usize) -> Option<()> {
        let head = self.slice_head(first);
        let mut w = BitWriter::new(Buf::new(b.rbsp));
        syntax::slice_header(&mut w, &head);
        if w.sink.overflow {
            return None;
        }
        let cab = Cabac::new(w, self.qp as i32, !self.info.idr);
        self.s_snap = SliceSnap {
            raw_len: cab.w.sink.len,
            cur: cab.w.cur,
            n: cab.w.n,
            cabac: cab.state(),
        };
        self.s_first = first;
        self.s_ctus = 0;
        self.s_open = true;
        Some(())
    }

    /// Close the open slice after its last committed CTU (terminate bin 1,
    /// alignment) and frame it into the access unit [spec r03 §6.2].
    fn close_slice(&mut self, b: &mut Bufs<'_>) -> Option<()> {
        let sn = self.s_snap;
        let mut w = BitWriter::new(Buf {
            data: &mut *b.rbsp,
            len: sn.raw_len,
            overflow: false,
        });
        w.cur = sn.cur;
        w.n = sn.n;
        let mut cab = Cabac::resume(w, &sn.cabac);
        cab.terminate(1);
        cab.w.align_zero();
        if cab.w.sink.overflow {
            return None;
        }
        let n = cab.w.sink.len;
        let ty = if self.info.idr {
            NAL_IDR_N_LP
        } else {
            NAL_TRAIL_R
        };
        let length = self.cfg.packing == Packing::Length;
        let end = write_nal(b.au, self.info.au_len, length, ty, &b.rbsp[..n])?;
        if !self.push_nal(end) {
            return None;
        }
        self.s_in_pic += 1;
        self.info.slices += 1;
        self.s_open = false;
        Some(())
    }

    /// Code the decided CTU `ctb` into the open slice and test the slice's
    /// size [spec r03 §6.2 steps 2–4]: commit it, or close the slice before
    /// it and decide it again as the first CTU of a new slice.
    fn code_slice_ctu(&mut self, b: &mut Bufs<'_>, ctb: usize) -> Option<u32> {
        self.ctu_ready = false;
        let ctbs = self.wctb * self.hctb;
        let sn = self.s_snap;
        let (rx, ry) = split_addr(ctb, self.wctb);
        let mut w = BitWriter::new(Buf {
            data: &mut *b.rbsp,
            len: sn.raw_len,
            overflow: false,
        });
        w.cur = sn.cur;
        w.n = sn.n;
        let mut cab = Cabac::resume(w, &sn.cabac);
        if self.s_ctus > 0 {
            cab.terminate(0); // the previous CTU's end_of_slice_segment_flag
        }
        let input = CtuIn {
            d: self.d,
            wctb: self.wctb,
            p_slice: !self.info.idr,
            units: b.units,
            lev: b.lev,
            sao: &b.sao[ctb],
            first_ctb: self.s_first,
            sao_on: false,
        };
        syntax::write_ctu(&mut cab, &input, rx, ry);
        let overflow = cab.w.sink.overflow;
        let st = cab.state();
        let (cur, n, raw_len) = (cab.w.cur, cab.w.n, cab.w.sink.len);
        // The size if the slice were closed now (before emulation
        // prevention, without start code or prefix).
        let mut probe = BitWriter::new(Count(0));
        probe.cur = cur;
        probe.n = n;
        let mut pc = Cabac::resume(probe, &st);
        pc.terminate(1);
        pc.w.align_zero();
        let size = 2 + raw_len + pc.w.sink.0;
        let smax = self.level.max_slices;
        let capped = self.s_in_pic + 1 < smax;
        if !overflow && capped && size > self.cfg.slice_max_bytes as usize && self.s_ctus > 0 {
            // Close before this CTU and decide it again in a new slice.
            self.close_slice(b)?;
            self.in_ctu = false;
            return Some(COST_WRITE);
        }
        let cap = if self.first_au { self.cap0 } else { self.capn };
        let nal_lb = (self.info.au_len - 4 * self.info.nals) as u64 + 2 + raw_len as u64;
        let over_hrd = self.cfg.hrd().is_some()
            && 8 * (self.info.au_len + 6 + raw_len) as i64 * self.fps_num as i64 > self.f_limit;
        if overflow || ((nal_lb > cap || over_hrd) && !self.emergency) {
            if self.emergency {
                return None;
            }
            // Past its limit: the attempt is inadmissible [spec r03 §14.1].
            self.abandoned = true;
            return if self.end_attempt(b) {
                Some(COST_WRITE)
            } else {
                None
            };
        }
        self.s_snap = SliceSnap {
            raw_len,
            cur,
            n,
            cabac: st,
        };
        self.s_ctus += 1;
        if ctb + 1 == ctbs {
            self.close_slice(b)?;
            self.phase = Phase::DeblockV(0);
        } else {
            self.phase = Phase::Decide(ctb + 1);
        }
        Some(COST_WRITE)
    }

    /// Write CTU `ctb` of the slice [spec r03 §6, §8.3, §8.5]. `Some(true)`:
    /// more to write; `Some(false)`: the attempt is complete or abandoned
    /// past its limit; `None`: the buffer overflowed.
    fn write_ctu(&mut self, b: &mut Bufs<'_>, ctb: usize) -> Option<bool> {
        let ctbs = self.wctb * self.hctb;
        let length = self.cfg.packing == Packing::Length;
        let p_slice = !self.info.idr;
        let mut cab = if ctb == 0 {
            // The slice NAL unit: start code or length prefix, header, and
            // the slice segment header [spec r03 §6.1].
            let at = self.info.au_len;
            let ty = if p_slice { NAL_TRAIL_R } else { NAL_IDR_N_LP };
            let head = b.au.get_mut(at..at + 6)?;
            head.copy_from_slice(&[0, 0, 0, 1, ty << 1, 1]);
            let mut w = BitWriter::new(EpSink::new(b.au, at + 6));
            let head = self.slice_head(0);
            syntax::slice_header(&mut w, &head);
            Cabac::new(w, self.qp as i32, p_slice)
        } else {
            let mut sink = EpSink::new(b.au, self.w_len);
            sink.zeros = self.w_zeros;
            let mut w = BitWriter::new(sink);
            w.cur = self.w_cur;
            w.n = self.w_n;
            Cabac::resume(w, &self.w_cabac)
        };
        let (rx, ry) = split_addr(ctb, self.wctb);
        let input = CtuIn {
            d: self.d,
            wctb: self.wctb,
            p_slice,
            units: b.units,
            lev: b.lev,
            sao: &b.sao[ctb],
            first_ctb: 0,
            sao_on: true,
        };
        syntax::write_ctu(&mut cab, &input, rx, ry);
        let last = ctb + 1 == ctbs;
        cab.terminate(last as u32);
        if last {
            cab.w.align_zero();
        }
        self.w_cabac = cab.state();
        self.w_cur = cab.w.cur;
        self.w_n = cab.w.n;
        self.w_zeros = cab.w.sink.zeros;
        self.w_len = cab.w.sink.len;
        let overflow = cab.w.sink.overflow;
        // An attempt is abandoned as soon as it is past its cap or the HRD
        // limit (the bytes only grow) [spec r03 §14.1].
        let nal_bytes = self.w_len as u64 - 4 * (self.prefix_nals as u64 + 1);
        let cap = if self.first_au { self.cap0 } else { self.capn };
        let over_hrd =
            self.cfg.hrd().is_some() && 8 * self.w_len as i64 * self.fps_num as i64 > self.f_limit;
        if overflow {
            // The buffer holds the cap and a CTU: past it, the attempt is
            // inadmissible unless it is the emergency form, which always fits.
            if self.emergency || (self.w_len as u64) < cap {
                return None;
            }
            self.w_len = 0;
            return Some(false);
        }
        if !last {
            if (nal_bytes > cap || over_hrd) && !self.emergency {
                self.w_len = 0;
                return Some(false);
            }
            self.phase = Phase::Write(ctb + 1);
            return Some(true);
        }
        let at = self.info.au_len;
        if length {
            patch_length(b.au, at, self.w_len);
        }
        Some(false)
    }

    /// After a complete (or abandoned) coding: accept it, or start the next
    /// attempt [spec r03 §10.3].
    fn end_attempt(&mut self, b: &mut Bufs<'_>) -> bool {
        let (qp, _) = self.ladder[self.attempt];
        let num = self.fps_num as i64;
        // With a slice cap the slices are already in the access unit.
        let (complete, au_len, nals) = if self.slices_on {
            (!self.abandoned, self.info.au_len, self.info.nals)
        } else if self.w_len > 0 {
            (true, self.w_len, self.prefix_nals + 1)
        } else {
            (false, self.info.au_len, self.prefix_nals + 1)
        };
        self.abandoned = false;
        let used = 8 * au_len as i64 * num;
        let nal_bytes = au_len.saturating_sub(4 * nals) as u64;
        let cap = if self.first_au { self.cap0 } else { self.capn };
        let hrd = self.cfg.hrd().is_some();
        let admissible = complete && nal_bytes <= cap && (!hrd || used <= self.f_limit);
        if !admissible && self.attempt < 3 {
            // The next attempt that differs from every earlier one.
            let mut next = self.attempt + 1;
            while next < 3 && self.ladder[..next].contains(&self.ladder[next]) {
                next += 1;
            }
            self.attempt = next;
            return self.start_attempt(b);
        }
        if !self.slices_on {
            self.info.nals = self.prefix_nals;
            if !self.push_nal(au_len) {
                return false;
            }
            self.info.slices = 1;
        }
        self.info.au_len = au_len;
        if hrd {
            let base = if self.info.idr {
                self.cfg.qp_i
            } else {
                self.cfg.qp_p
            } as i32;
            let vbr = self.cfg.rate_control == RateControl::Vbr;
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
            if vbr {
                // [spec r03 §10.4].
                self.dq = clip_qp(qp as i32 - base + RC_DELTA[e], 0, 51);
            } else {
                rc.qp = clip_qp(qp as i32 + RC_DELTA[e], self.cfg.qp_min, self.cfg.qp_max);
            }
        }
        self.info.qp = qp;
        self.info.attempt = self.attempt as u8;
        self.info.cap = cap;
        self.info.nal_bytes = nal_bytes as u32;
        self.info.static_ctus = self.statics;
        self.phase = Phase::Apply(0);
        true
    }

    /// SAO into the decoded picture (the next reference) for CTB row `row`
    /// [spec r03 §7.12, §7.14], and the row's CU and SAO counts.
    fn apply_row(&mut self, b: &mut Bufs<'_>, row: usize) -> bool {
        let d = self.d;
        let wctb = self.wctb;
        let Some(sl) = self.slots(b.pics) else {
            return false;
        };
        let k = |t: u8| match t {
            0 => 0,
            2 => 1,
            _ => 2,
        };
        for rx in 0..wctb {
            let ctb = row * wctb + rx;
            let p = b.sao[ctb];
            loopfilter::sao_apply(sl.rec, sl.refp, &d, &p, rx, row);
            self.info.sao_luma[k(p.ty[0])] += 1;
            self.info.sao_chroma[k(p.ty[1])] += 1;
            let (cus, pc) = (&mut self.info.cus, &mut self.info.p_cus);
            let units = &*b.units;
            let p_slice = !self.info.idr;
            for_each_cu(units, &d, 32 * rx, 32 * row, &mut |x, y, l| {
                let u = units[(y >> 2) * (d.wc / 4) + (x >> 2)];
                let i = match l {
                    5 => 0,
                    4 => 1,
                    _ if u.flags & decide::NXN != 0 => 3,
                    _ => 2,
                };
                cus[i] += 1;
                if p_slice {
                    let j = if u.flags & decide::SKIP != 0 {
                        0
                    } else if u.flags & decide::MERGE != 0 {
                        1
                    } else if u.flags & decide::INTRA != 0 {
                        3
                    } else {
                        2
                    };
                    pc[j] += 1;
                }
            });
        }
        true
    }

    fn finish_frame(&mut self) {
        self.first_au = false;
        self.since_idr = if self.info.idr {
            1
        } else {
            self.since_idr.saturating_add(1)
        };
        // The source becomes the previous source (§3.7).
        if self.p_cfg {
            core::mem::swap(&mut self.s_src, &mut self.s_prev);
        }
    }
}
