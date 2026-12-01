//! Macroblock decisions, coding and syntax [spec r02 §7–§9].
//!
//! One MB is coded at a time, into a [`Coded`] slot: its levels, coded
//! block pattern, TotalCoeff counts and reconstruction (before deblocking),
//! then its macroblock_layer bits. The picture loop (`super`) commits it.

use super::bits::{se_len, ue_len, BitWriter};
use super::cavlc::write_block;
use super::colour::clip1;
use super::pred::{
    chroma_inter, chroma_pred, i16_pred, i4_mode_ok, i4_pred, luma_pred, LumaScratch, Nb4, NbN,
    Plane,
};
use super::tables::{BLK_OF_RASTER, BLK_X, BLK_Y, CBP_CODE_INTER, CBP_CODE_INTRA, ZIGZAG};
use super::transform::{
    dequant_chroma_dc, dequant_luma_dc, finish_block, forward, h4, legalise, quant4,
    quant_chroma_dc, quant_luma_dc, rescan, unscan,
};
use super::{MbState, I16, I4, P16, P16X8, P8X16, P8X8, PCM};

/// Bit estimates [spec r02 §7.1, D-25].
const R_I16: i32 = 4;
const R_I4: i32 = 6;
const R_P16: i32 = 1;

/// The I_PCM threshold: 128 + RawMbBits for 8-bit 4:2:0 (H.264 A.3.1 n)
/// [spec r02 §7.10, D-41].
pub const MAX_MB_BITS: usize = 3200;

/// One coded macroblock.
#[derive(Clone)]
pub struct Coded {
    pub kind: u8,
    pub i16_mode: u8,
    pub cmode: u8,
    pub modes: [u8; 16],
    /// Predicted Intra 4x4 mode of each block (I_NxN).
    pub pm: [u8; 16],
    pub mv: [i32; 2],
    /// Vector of each 8x8 quadrant [spec r02 §7.1].
    pub mvq: [[i32; 2]; 4],
    /// Partition vectors and their predictors, in partition order, and
    /// the number of partitions (inter types).
    pub pmv: [[i32; 2]; 4],
    pub pmvp: [[i32; 2]; 4],
    pub np: u8,
    pub cbp_l: u8,
    pub cbp_c: u8,
    /// Intra 16x16 luma DC levels, scan order.
    pub dc: [i32; 16],
    /// Luma levels by luma4x4BlkIdx, scan order (I_16x16: index 0 unused).
    pub ac: [[i32; 16]; 16],
    pub cdc: [[i32; 4]; 2],
    /// Chroma AC levels `[component][block]`, scan order (index 0 unused).
    pub cac: [[[i32; 16]; 4]; 2],
    /// TotalCoeff: 16 luma by blkIdx, then Cb 0..3, Cr 0..3.
    pub nz: [u8; 24],
    pub y: [u8; 256],
    pub cb: [u8; 64],
    pub cr: [u8; 64],
}

impl Default for Coded {
    fn default() -> Self {
        Self::new()
    }
}

impl Coded {
    pub const fn new() -> Self {
        Self {
            kind: 0,
            i16_mode: 0,
            cmode: 0,
            modes: [0; 16],
            pm: [0; 16],
            mv: [0; 2],
            mvq: [[0; 2]; 4],
            pmv: [[0; 2]; 4],
            pmvp: [[0; 2]; 4],
            np: 0,
            cbp_l: 0,
            cbp_c: 0,
            dc: [0; 16],
            ac: [[0; 16]; 16],
            cdc: [[0; 4]; 2],
            cac: [[[0; 16]; 4]; 2],
            nz: [0; 24],
            y: [0; 256],
            cb: [0; 64],
            cr: [0; 64],
        }
    }
}

/// Picture geometry and plane offsets within a picture slot.
#[derive(Clone, Copy)]
pub struct Geo {
    pub mbw: usize,
    pub mbh: usize,
    pub wc: usize,
    pub hc: usize,
}

impl Geo {
    pub fn ysz(&self) -> usize {
        self.wc * self.hc
    }
    pub fn csz(&self) -> usize {
        self.ysz() / 4
    }
    pub fn cw(&self) -> usize {
        self.wc / 2
    }
    pub fn slot(&self) -> usize {
        self.ysz() + 2 * self.csz()
    }
}

/// The per-picture inputs of MB coding.
#[derive(Clone, Copy)]
pub struct PicParams {
    pub geo: Geo,
    pub qp: u32,
    pub idr: bool,
    /// 0 `fast`, 1 `balanced`, 2 `thorough` [spec r02 §13].
    pub preset: u8,
    /// Emergency form [spec r02 §11.4].
    pub emergency: bool,
    /// Search range [spec r02 §7.9, §13].
    pub rng: i32,
    /// Refresh band `[b0, b1)` of this picture [spec r02 §12.3].
    pub band: (usize, usize),
    /// Clean MB columns `[0, clean)` and their limit `XL` [spec r02 §12.3].
    pub clean: usize,
    pub xl: i32,
    /// The band column whose block 5 avoids Intra 4x4 modes 3 and 7
    /// (`usize::MAX`: none) [spec r02 §7.3, D-60].
    pub no37_col: usize,
    /// The previous picture of the stream was a P picture.
    pub prev_was_p: bool,
}

impl PicParams {
    /// Intra 4x4, hexagon search, quarter-sample refinement.
    pub fn balanced(&self) -> bool {
        self.preset >= 1
    }
    /// Partitioned inter candidates.
    pub fn thorough(&self) -> bool {
        self.preset == 2
    }
}

/// Neighbour MB availability for MB `addr` in a slice starting at
/// `first`: A, B, C, D [spec r02 §7.1].
#[derive(Clone, Copy, Default)]
pub struct Avail {
    pub a: bool,
    pub b: bool,
    pub c: bool,
    pub d: bool,
}

pub fn avail(g: &Geo, mx: usize, my: usize, first: usize) -> Avail {
    let ok = |x: isize, y: isize| -> bool {
        if x < 0 || y < 0 || x as usize >= g.mbw || y as usize >= g.mbh {
            return false;
        }
        let n = y as usize * g.mbw + x as usize;
        n >= first && n < my * g.mbw + mx
    };
    let (x, y) = (mx as isize, my as isize);
    Avail {
        a: ok(x - 1, y),
        b: ok(x, y - 1),
        c: ok(x + 1, y - 1),
        d: ok(x - 1, y - 1),
    }
}

/// Neighbour motion data for prediction (8.4.1.3): available, refIdx, mv.
#[derive(Clone, Copy)]
struct NbMv {
    avail: bool,
    refi: i32,
    mv: [i32; 2],
}

const NOT_AVAIL: NbMv = NbMv {
    avail: false,
    refi: -1,
    mv: [0, 0],
};

/// Quadrant of a luma location inside an MB [spec r02 §7.1].
#[inline]
fn quadrant(x: i32, y: i32) -> usize {
    (2 * (y >> 3) + (x >> 3)) as usize
}

/// The motion data at luma location `(x, y)` relative to the current MB
/// [spec r02 §7.6]: a neighbouring MB's quadrant, or (inside the MB) a
/// partition already decided (`cur[q]`).
#[allow(clippy::too_many_arguments, reason = "the location and its context")]
fn at_loc(
    mbs: &[MbState],
    g: &Geo,
    mx: usize,
    my: usize,
    av: &Avail,
    x: i32,
    y: i32,
    cur: &[Option<[i32; 2]>; 4],
) -> NbMv {
    if (0..16).contains(&x) && (0..16).contains(&y) {
        return match cur[quadrant(x, y)] {
            Some(v) => NbMv {
                avail: true,
                refi: 0,
                mv: v,
            },
            None => NOT_AVAIL,
        };
    }
    let (ok, nx, ny) = if y < 0 {
        if x < 0 {
            (av.d, mx.wrapping_sub(1), my.wrapping_sub(1))
        } else if x < 16 {
            (av.b, mx, my.wrapping_sub(1))
        } else {
            (av.c, mx + 1, my.wrapping_sub(1))
        }
    } else if x < 0 {
        (av.a, mx.wrapping_sub(1), my)
    } else {
        // Right of the MB at y >= 0: never available.
        (false, 0, 0)
    };
    if !ok {
        return NOT_AVAIL;
    }
    let m = &mbs[ny * g.mbw + nx];
    if super::is_inter(m.kind) {
        let q = quadrant(x & 15, y & 15);
        NbMv {
            avail: true,
            refi: 0,
            mv: [m.mv[q][0] as i32, m.mv[q][1] as i32],
        }
    } else {
        NbMv {
            avail: true,
            refi: -1,
            mv: [0, 0],
        }
    }
}

fn median(a: i32, b: i32, c: i32) -> i32 {
    a.max(b).min(a.min(b).max(c))
}

/// Partition shapes [spec r02 §7.8 step 5].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shape {
    S16x16,
    S16x8,
    S8x16,
    S8x8,
}

impl Shape {
    /// Partitions `(x, y, w, h)` in partition order, and their count. By
    /// value: a `match` returning references lowers to a table of absolute
    /// pointers, which a PIC module cannot carry.
    pub fn parts(self) -> ([[i32; 4]; 4], usize) {
        const Z: [i32; 4] = [0; 4];
        match self {
            Shape::S16x16 => ([[0, 0, 16, 16], Z, Z, Z], 1),
            Shape::S16x8 => ([[0, 0, 16, 8], [0, 8, 16, 8], Z, Z], 2),
            Shape::S8x16 => ([[0, 0, 8, 16], [8, 0, 8, 16], Z, Z], 2),
            Shape::S8x8 => ([[0, 0, 8, 8], [8, 0, 8, 8], [0, 8, 8, 8], [8, 8, 8, 8]], 4),
        }
    }
}

/// The quadrants a partition covers.
fn covers(p: &[i32; 4], q: usize) -> bool {
    let (qx, qy) = (8 * (q as i32 & 1), 8 * (q as i32 >> 1));
    qx >= p[0] && qx < p[0] + p[2] && qy >= p[1] && qy < p[1] + p[3]
}

/// The predictor of partition `k` of `shape` (8.4.1.3) [spec r02 §7.6],
/// with `cur` the vectors of the shape's earlier partitions by quadrant.
#[allow(clippy::too_many_arguments, reason = "the partition and its context")]
pub fn part_mvp(
    mbs: &[MbState],
    g: &Geo,
    mx: usize,
    my: usize,
    av: &Avail,
    shape: Shape,
    k: usize,
    cur: &[Option<[i32; 2]>; 4],
) -> [i32; 2] {
    let p = shape.parts().0[k];
    let (x, y, w) = (p[0], p[1], p[2]);
    let a = at_loc(mbs, g, mx, my, av, x - 1, y, cur);
    let mut b = at_loc(mbs, g, mx, my, av, x, y - 1, cur);
    let mut c = at_loc(mbs, g, mx, my, av, x + w, y - 1, cur);
    if !c.avail {
        c = at_loc(mbs, g, mx, my, av, x - 1, y - 1, cur);
    }
    // Directional rules (8.4.1.3).
    match (shape, k) {
        (Shape::S16x8, 0) if b.refi == 0 => return b.mv,
        (Shape::S16x8, 1) if a.refi == 0 => return a.mv,
        (Shape::S8x16, 0) if a.refi == 0 => return a.mv,
        (Shape::S8x16, 1) if c.refi == 0 => return c.mv,
        _ => {}
    }
    // Median rule (8.4.1.3.1).
    if !b.avail && !c.avail && a.avail {
        b = a;
        c = a;
    }
    let matches = (a.refi == 0) as u32 + (b.refi == 0) as u32 + (c.refi == 0) as u32;
    if matches == 1 {
        if a.refi == 0 {
            a.mv
        } else if b.refi == 0 {
            b.mv
        } else {
            c.mv
        }
    } else {
        [
            median(a.mv[0], b.mv[0], c.mv[0]),
            median(a.mv[1], b.mv[1], c.mv[1]),
        ]
    }
}

/// The 16x16 vector predictor, the skip vector, and the neighbour vectors
/// used as search candidates (A, B, C-or-D) [spec r02 §7.6, §7.9].
pub struct MvCtx {
    pub mvp: [i32; 2],
    pub mvs: [i32; 2],
    /// Neighbours with reference 0, in order A, B, C (or D).
    pub nb: [[i32; 2]; 3],
    pub nb_n: usize,
}

impl MvCtx {
    pub const fn zero() -> Self {
        Self {
            mvp: [0, 0],
            mvs: [0, 0],
            nb: [[0; 2]; 3],
            nb_n: 0,
        }
    }
}

pub fn mv_ctx(mbs: &[MbState], g: &Geo, mx: usize, my: usize, av: &Avail) -> MvCtx {
    let none = [None; 4];
    let a = at_loc(mbs, g, mx, my, av, -1, 0, &none);
    let b = at_loc(mbs, g, mx, my, av, 0, -1, &none);
    let mut c = at_loc(mbs, g, mx, my, av, 16, -1, &none);
    if !c.avail {
        c = at_loc(mbs, g, mx, my, av, -1, -1, &none);
    }
    let mut nb = [[0; 2]; 3];
    let mut nb_n = 0;
    for n in [&a, &b, &c] {
        if n.avail && n.refi == 0 {
            nb[nb_n] = n.mv;
            nb_n += 1;
        }
    }
    let mvp = part_mvp(mbs, g, mx, my, av, Shape::S16x16, 0, &none);
    let zero_skip =
        !a.avail || !b.avail || (a.refi == 0 && a.mv == [0, 0]) || (b.refi == 0 && b.mv == [0, 0]);
    MvCtx {
        mvp,
        mvs: if zero_skip { [0, 0] } else { mvp },
        nb,
        nb_n,
    }
}

/// A source MB: its padded YCbCr samples.
pub struct SrcMb {
    pub y: [i32; 256],
    pub cb: [i32; 64],
    pub cr: [i32; 64],
}

impl Default for SrcMb {
    fn default() -> Self {
        Self::new()
    }
}

impl SrcMb {
    pub const fn new() -> Self {
        Self {
            y: [0; 256],
            cb: [0; 64],
            cr: [0; 64],
        }
    }

    pub fn load(&mut self, pic: &[u8], g: &Geo, mx: usize, my: usize) {
        for r in 0..16 {
            let at = (16 * my + r) * g.wc + 16 * mx;
            for c in 0..16 {
                self.y[16 * r + c] = pic[at + c] as i32;
            }
        }
        let cw = g.cw();
        for r in 0..8 {
            let at = (8 * my + r) * cw + 8 * mx;
            for c in 0..8 {
                self.cb[8 * r + c] = pic[g.ysz() + at + c] as i32;
                self.cr[8 * r + c] = pic[g.ysz() + g.csz() + at + c] as i32;
            }
        }
    }

    /// The MB's samples equal those of the same MB in `prev` [spec r02 §3.7].
    pub fn equals(&self, prev: &[u8], g: &Geo, mx: usize, my: usize) -> bool {
        for r in 0..16 {
            let at = (16 * my + r) * g.wc + 16 * mx;
            for c in 0..16 {
                if self.y[16 * r + c] != prev[at + c] as i32 {
                    return false;
                }
            }
        }
        let cw = g.cw();
        for r in 0..8 {
            let at = (8 * my + r) * cw + 8 * mx;
            for c in 0..8 {
                if self.cb[8 * r + c] != prev[g.ysz() + at + c] as i32
                    || self.cr[8 * r + c] != prev[g.ysz() + g.csz() + at + c] as i32
                {
                    return false;
                }
            }
        }
        true
    }
}

/// `SATD` of an N×N difference (N = 8 or 16) [spec r02 §7.1].
fn satd(s: &[i32], p: &[i32], n: usize) -> i32 {
    let mut sum = 0;
    for by in (0..n).step_by(4) {
        for bx in (0..n).step_by(4) {
            let mut d = [0i32; 16];
            for y in 0..4 {
                for x in 0..4 {
                    let i = (by + y) * n + bx + x;
                    d[4 * y + x] = s[i] - p[i];
                }
            }
            sum += h4(&d);
        }
    }
    sum
}

/// Neighbours of the MB's 16x16 luma, or of one 8x8 chroma component,
/// from the unfiltered reconstruction `rec` (plane at `off`, width `w`).
fn nb_n(rec: &[u8], off: usize, w: usize, x0: usize, y0: usize, n: usize, av: &Avail) -> NbN {
    let mut nb = NbN {
        top: [0; 16],
        left: [0; 16],
        tl: 0,
        has_top: av.b,
        has_left: av.a,
        has_tl: av.d,
    };
    if av.b {
        for i in 0..n {
            nb.top[i] = rec[off + (y0 - 1) * w + x0 + i] as i32;
        }
    }
    if av.a {
        for i in 0..n {
            nb.left[i] = rec[off + (y0 + i) * w + x0 - 1] as i32;
        }
    }
    if av.d {
        nb.tl = rec[off + (y0 - 1) * w + x0 - 1] as i32;
    }
    nb
}

/// Scratch shared by the MB coder.
pub struct Work {
    pub src: SrcMb,
    pub luma: LumaScratch,
    pub pred_y: [i32; 256],
    pub pred_y2: [i32; 256],
    pub pred_cb: [i32; 64],
    pub pred_cr: [i32; 64],
    /// Candidate slots: early-skip / P16, intra 16x16, intra 4x4.
    pub slot: [Coded; 4],
    /// The final coding of the MB (an index into `slot`, or PCM/skip).
    pub mb_bits: [u8; 512],
}

impl Default for Work {
    fn default() -> Self {
        Self::new()
    }
}

impl Work {
    pub const fn new() -> Self {
        Self {
            src: SrcMb::new(),
            luma: LumaScratch::new(),
            pred_y: [0; 256],
            pred_y2: [0; 256],
            pred_cb: [0; 64],
            pred_cr: [0; 64],
            slot: [Coded::new(), Coded::new(), Coded::new(), Coded::new()],
            mb_bits: [0; 512],
        }
    }
}

const S_P: usize = 0;
const S_I16: usize = 1;
const S_I4: usize = 2;
const S_PART: usize = 3;

// ── residual coding of a candidate ────────────────────────────────────────

/// Chroma residual, both components [spec r02 §8.2–§8.5].
#[allow(
    clippy::needless_range_loop,
    reason = "the block index is also its position in the 8x8 component"
)]
fn code_chroma(
    src: &SrcMb,
    pcb: &[i32; 64],
    pcr: &[i32; 64],
    qpc: u32,
    intra: bool,
    out: &mut Coded,
) {
    let mut cbp_ac = false;
    let mut cbp_dc = false;
    for comp in 0..2 {
        let (s, p) = if comp == 0 {
            (&src.cb, pcb)
        } else {
            (&src.cr, pcr)
        };
        let mut wdc = [0i32; 4];
        for b in 0..4 {
            let (bx, by) = (4 * (b & 1), 4 * (b >> 1));
            let mut x = [0i32; 16];
            for y in 0..4 {
                for xx in 0..4 {
                    let i = (by + y) * 8 + bx + xx;
                    x[4 * y + xx] = s[i] - p[i];
                }
            }
            let w = forward(&x);
            wdc[b] = w[0];
            out.cac[comp][b] = rescan(&quant4(&w, qpc, intra, true));
        }
        out.cdc[comp] = quant_chroma_dc(&wdc, qpc, intra);
        if !intra {
            // Elimination of the component's AC levels [spec r02 §8.4].
            let mut n = 0;
            let mut ones = true;
            for b in 0..4 {
                for &v in &out.cac[comp][b][1..] {
                    if v != 0 {
                        n += 1;
                        ones &= v.abs() == 1;
                    }
                }
            }
            if (1..=2).contains(&n) && ones {
                for b in 0..4 {
                    out.cac[comp][b] = [0; 16];
                }
            }
        }
        legalise(&mut out.cdc[comp], 4);
        let dcc = dequant_chroma_dc(&out.cdc[comp], qpc);
        cbp_dc |= out.cdc[comp].iter().any(|&v| v != 0);
        for b in 0..4 {
            let r = finish_block(&mut out.cac[comp][b], qpc, Some(dcc[b]));
            let n = out.cac[comp][b][1..].iter().filter(|&&v| v != 0).count();
            out.nz[16 + 4 * comp + b] = n as u8;
            cbp_ac |= n > 0;
            let (bx, by) = (4 * (b & 1), 4 * (b >> 1));
            let rec = if comp == 0 { &mut out.cb } else { &mut out.cr };
            for y in 0..4 {
                for x in 0..4 {
                    let i = (by + y) * 8 + bx + x;
                    rec[i] = clip1(p[i] + r[4 * y + x]);
                }
            }
        }
    }
    out.cbp_c = if cbp_ac {
        2
    } else if cbp_dc {
        1
    } else {
        0
    };
}

/// The residual block of luma4x4BlkIdx `blk` from source and prediction.
fn luma_block(src: &[i32; 256], pred: &[i32; 256], blk: usize) -> [i32; 16] {
    let (bx, by) = (BLK_X[blk], BLK_Y[blk]);
    let mut x = [0i32; 16];
    for y in 0..4 {
        for xx in 0..4 {
            let i = (by + y) * 16 + bx + xx;
            x[4 * y + xx] = src[i] - pred[i];
        }
    }
    x
}

fn put_luma(out: &mut [u8; 256], pred: &[i32; 256], r: &[i32; 16], blk: usize) {
    let (bx, by) = (BLK_X[blk], BLK_Y[blk]);
    for y in 0..4 {
        for x in 0..4 {
            let i = (by + y) * 16 + bx + x;
            out[i] = clip1(pred[i] + r[4 * y + x]);
        }
    }
}

/// Code P_L0_16x16's residual against prediction `py`, `pcb`, `pcr`
/// [spec r02 §7.7.1].
fn code_inter(
    src: &SrcMb,
    py: &[i32; 256],
    pcb: &[i32; 64],
    pcr: &[i32; 64],
    qp: u32,
    qpc: u32,
    out: &mut Coded,
) {
    out.kind = P16;
    for blk in 0..16 {
        let w = forward(&luma_block(&src.y, py, blk));
        out.ac[blk] = rescan(&quant4(&w, qp, false, false));
    }
    // Elimination per 8x8 quadrant [spec r02 §8.4].
    for q in 0..4 {
        let mut n = 0;
        let mut ones = true;
        for blk in 4 * q..4 * q + 4 {
            for &v in &out.ac[blk] {
                if v != 0 {
                    n += 1;
                    ones &= v.abs() == 1;
                }
            }
        }
        if (1..=2).contains(&n) && ones {
            for blk in 4 * q..4 * q + 4 {
                out.ac[blk] = [0; 16];
            }
        }
    }
    out.cbp_l = 0;
    for blk in 0..16 {
        let r = finish_block(&mut out.ac[blk], qp, None);
        let n = out.ac[blk].iter().filter(|&&v| v != 0).count();
        out.nz[blk] = n as u8;
        if n > 0 {
            out.cbp_l |= 1 << (blk / 4);
        }
        put_luma(&mut out.y, py, &r, blk);
    }
    code_chroma(src, pcb, pcr, qpc, false, out);
}

/// Code Intra 16x16 with prediction `py` [spec r02 §8.2, §8.3].
fn code_i16(src: &SrcMb, py: &[i32; 256], mode: u8, qp: u32, out: &mut Coded) {
    out.kind = I16;
    out.i16_mode = mode;
    let mut wd = [0i32; 16];
    for blk in 0..16 {
        let w = forward(&luma_block(&src.y, py, blk));
        wd[(BLK_Y[blk] / 4) * 4 + BLK_X[blk] / 4] = w[0];
        out.ac[blk] = rescan(&quant4(&w, qp, true, true));
    }
    out.dc = rescan(&quant_luma_dc(&wd, qp));
    legalise(&mut out.dc, 16);
    let dcy = dequant_luma_dc(&unscan(&out.dc), qp);
    let mut any = false;
    for blk in 0..16 {
        let dc = dcy[(BLK_Y[blk] / 4) * 4 + BLK_X[blk] / 4];
        let r = finish_block(&mut out.ac[blk], qp, Some(dc));
        let n = out.ac[blk][1..].iter().filter(|&&v| v != 0).count();
        out.nz[blk] = n as u8;
        any |= n > 0;
        put_luma(&mut out.y, py, &r, blk);
    }
    out.cbp_l = if any { 15 } else { 0 };
}

// ── decisions ─────────────────────────────────────────────────────────────

/// Intra 16x16 decision [spec r02 §7.2]: the mode, `J16`, and the
/// prediction in `pred`.
fn decide_i16(w: &mut Work, nb: &NbN, lambda: i32) -> (u8, i32) {
    let mut best = (2u8, i32::MAX);
    for m in [0u8, 1, 2, 3] {
        let ok = match m {
            0 => nb.has_top,
            1 => nb.has_left,
            2 => true,
            _ => nb.has_top && nb.has_left && nb.has_tl,
        };
        if !ok {
            continue;
        }
        i16_pred(m, nb, &mut w.pred_y2);
        let j = 8 * satd(&w.src.y, &w.pred_y2, 16) + lambda * R_I16;
        if j < best.1 {
            best = (m, j);
            w.pred_y = w.pred_y2;
        }
    }
    best
}

/// Intra chroma decision [spec r02 §7.4], leaving the predictions in
/// `pred_cb`, `pred_cr`.
fn decide_chroma(w: &mut Work, ncb: &NbN, ncr: &NbN, lambda: i32) -> u8 {
    let mut best = (0u8, i32::MAX);
    let mut pcb = [0i32; 64];
    let mut pcr = [0i32; 64];
    for m in [0u8, 1, 2, 3] {
        let ok = match m {
            0 => true,
            1 => ncb.has_left,
            2 => ncb.has_top,
            _ => ncb.has_top && ncb.has_left && ncb.has_tl,
        };
        if !ok {
            continue;
        }
        chroma_pred(m, ncb, &mut pcb);
        chroma_pred(m, ncr, &mut pcr);
        let j = 8 * (satd(&w.src.cb, &pcb, 8) + satd(&w.src.cr, &pcr, 8))
            + lambda * ue_len(m as u32) as i32;
        if j < best.1 {
            best = (m, j);
            w.pred_cb = pcb;
            w.pred_cr = pcr;
        }
    }
    best.0
}

/// The context one MB is coded in.
pub struct MbIn<'a> {
    pub p: &'a PicParams,
    pub mx: usize,
    pub my: usize,
    pub av: Avail,
    pub qp: u32,
    pub qpc: u32,
    pub lambda: i32,
    /// Current reconstruction (unfiltered), the whole picture slot.
    pub rec: &'a [u8],
    /// Reference picture slot (P pictures).
    pub refp: &'a [u8],
    pub mbs: &'a [MbState],
}

/// Intra 4x4 trial [spec r02 §7.3]: decides and codes all 16 blocks into
/// `out`, returning `J4MB`.
fn decide_i4(w: &mut Work, slot: usize, c: &MbIn<'_>) -> i32 {
    let g = &c.p.geo;
    let (x0, y0) = (16 * c.mx, 16 * c.my);
    let mbs = c.mbs;
    let left_mb = if c.av.a {
        Some(&mbs[c.my * g.mbw + c.mx - 1])
    } else {
        None
    };
    let top_mb = if c.av.b {
        Some(&mbs[(c.my - 1) * g.mbw + c.mx])
    } else {
        None
    };
    let mut total = c.lambda * R_I4;
    let (src, out) = (&w.src, &mut w.slot[slot]);
    out.kind = super::I4;
    out.cbp_l = 0;
    for blk in 0..16 {
        let (bx, by) = (BLK_X[blk], BLK_Y[blk]);
        // Neighbour samples (8.3.1.2) from this MB's trial reconstruction or
        // the picture's.
        let sample = |x: isize, y: isize, out: &Coded| -> i32 {
            if x >= 0 && y >= 0 {
                out.y[y as usize * 16 + x as usize] as i32
            } else {
                c.rec[((y0 as isize + y) as usize) * g.wc + (x0 as isize + x) as usize] as i32
            }
        };
        let mut nb = Nb4 {
            has_left: bx > 0 || c.av.a,
            has_top: by > 0 || c.av.b,
            has_tl: match (bx > 0, by > 0) {
                (true, true) => true,
                (false, true) => c.av.a,
                (true, false) => c.av.b,
                (false, false) => c.av.d,
            },
            ..Nb4::default()
        };
        let has_tr = if by == 0 {
            if bx < 12 {
                c.av.b
            } else {
                c.av.c
            }
        } else {
            bx + 4 < 16 && BLK_OF_RASTER[((by - 4) / 4) * 4 + (bx + 4) / 4] < blk
        };
        let (bxi, byi) = (bx as isize, by as isize);
        if nb.has_top {
            for i in 0..4 {
                nb.top[i] = sample(bxi + i as isize, byi - 1, out);
            }
            for i in 4..8 {
                nb.top[i] = if has_tr {
                    sample(bxi + i as isize, byi - 1, out)
                } else {
                    nb.top[3]
                };
            }
        }
        if nb.has_left {
            for i in 0..4 {
                nb.left[i] = sample(bxi - 1, byi + i as isize, out);
            }
        }
        if nb.has_tl {
            nb.tl = sample(bxi - 1, byi - 1, out);
        }
        // Predicted mode (8.3.1.1).
        let mode_a = if bx > 0 {
            Some(out.modes[BLK_OF_RASTER[(by / 4) * 4 + bx / 4 - 1]])
        } else {
            left_mb.map(|m| {
                if m.kind == I4 {
                    m.modes[BLK_OF_RASTER[(by / 4) * 4 + 3]]
                } else {
                    2
                }
            })
        };
        let mode_b = if by > 0 {
            Some(out.modes[BLK_OF_RASTER[(by / 4 - 1) * 4 + bx / 4]])
        } else {
            top_mb.map(|m| {
                if m.kind == I4 {
                    m.modes[BLK_OF_RASTER[12 + bx / 4]]
                } else {
                    2
                }
            })
        };
        let pm = match (mode_a, mode_b) {
            (Some(a), Some(b)) => a.min(b),
            _ => 2,
        };
        let mut sblk = [0i32; 16];
        for y in 0..4 {
            for x in 0..4 {
                sblk[4 * y + x] = src.y[(by + y) * 16 + bx + x];
            }
        }
        let mut best = (2u8, i32::MAX, [0i32; 16]);
        // [spec r02 §7.3, D-60]: block 5 of the band's last column (when it
        // is not the picture's last) does not read MB C.
        let no37 = blk == 5 && !c.p.idr && c.mx == c.p.no37_col;
        for m in 0..9u8 {
            if !i4_mode_ok(m, &nb) || (no37 && (m == 3 || m == 7)) {
                continue;
            }
            let p = i4_pred(m, &nb);
            let mut d = [0i32; 16];
            for k in 0..16 {
                d[k] = sblk[k] - p[k];
            }
            let j = 8 * h4(&d) + c.lambda * if m == pm { 1 } else { 4 };
            if j < best.1 {
                best = (m, j, p);
            }
        }
        total += best.1;
        out.modes[blk] = best.0;
        out.pm[blk] = pm;
        let p = best.2;
        let mut x = [0i32; 16];
        for k in 0..16 {
            x[k] = sblk[k] - p[k];
        }
        let mut scan = rescan(&quant4(&forward(&x), c.qp, true, false));
        let r = finish_block(&mut scan, c.qp, None);
        out.ac[blk] = scan;
        let n = scan.iter().filter(|&&v| v != 0).count();
        out.nz[blk] = n as u8;
        if n > 0 {
            out.cbp_l |= 1 << (blk / 4);
        }
        for y in 0..4 {
            for xx in 0..4 {
                out.y[(by + y) * 16 + bx + xx] = clip1(p[4 * y + xx] + r[4 * y + xx]);
            }
        }
    }
    total
}

/// What the MB decision produced.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Choice {
    /// A coded slot.
    Slot(usize),
    /// P_Skip with the skip vector; reconstruction in `slot[S_P]`.
    Skip,
}

/// The chroma neighbours of the MB.
fn chroma_nb(c: &MbIn<'_>) -> (NbN, NbN) {
    let g = &c.p.geo;
    let cw = g.cw();
    let (cx, cy) = (8 * c.mx, 8 * c.my);
    (
        nb_n(c.rec, g.ysz(), cw, cx, cy, 8, &c.av),
        nb_n(c.rec, g.ysz() + g.csz(), cw, cx, cy, 8, &c.av),
    )
}

/// The full intra decision of an MB [spec r02 §7.5 steps 1–3]: I_16x16 or
/// (balanced) I_NxN, then chroma, coded.
fn intra_mb(w: &mut Work, c: &MbIn<'_>) -> Choice {
    let g = &c.p.geo;
    let nb = nb_n(c.rec, 0, g.wc, 16 * c.mx, 16 * c.my, 16, &c.av);
    let (mode, j16) = decide_i16(w, &nb, c.lambda);
    let use_i4 = c.p.balanced() && decide_i4(w, S_I4, c) < j16;
    finish_intra(w, c, if use_i4 { None } else { Some(mode) })
}

/// Code the chosen intra luma (`Some(mode)`: I_16x16 with `pred_y` holding
/// that mode's prediction; `None`: the I_NxN trial in its slot) and the
/// chroma decision.
fn finish_intra(w: &mut Work, c: &MbIn<'_>, i16_mode: Option<u8>) -> Choice {
    let slot = if i16_mode.is_some() { S_I16 } else { S_I4 };
    if let Some(m) = i16_mode {
        let py = w.pred_y;
        code_i16(&w.src, &py, m, c.qp, &mut w.slot[S_I16]);
    }
    let (ncb, ncr) = chroma_nb(c);
    let cm = decide_chroma(w, &ncb, &ncr, c.lambda);
    let (pcb, pcr) = (w.pred_cb, w.pred_cr);
    let out = &mut w.slot[slot];
    out.cmode = cm;
    out.mv = [0, 0];
    out.mvq = [[0; 2]; 4];
    out.np = 0;
    code_chroma(&w.src, &pcb, &pcr, c.qpc, true, out);
    Choice::Slot(slot)
}

/// Form the inter prediction with quadrant vectors `mvq` into `pred_y`,
/// `pred_cb`, `pred_cr` [spec r02 §7.7.1]: per 8x8 quadrant (luma 8x8,
/// chroma 4x4), or as one 16x16 block when the four agree (the samples are
/// the same either way).
fn inter_pred(w: &mut Work, c: &MbIn<'_>, mvq: &[[i32; 2]; 4]) {
    let g = &c.p.geo;
    let ry = Plane {
        data: &c.refp[..g.ysz()],
        w: g.wc as i32,
        h: g.hc as i32,
    };
    let (cw, ch) = (g.cw() as i32, (g.hc / 2) as i32);
    let rcb = Plane {
        data: &c.refp[g.ysz()..g.ysz() + g.csz()],
        w: cw,
        h: ch,
    };
    let rcr = Plane {
        data: &c.refp[g.ysz() + g.csz()..g.slot()],
        w: cw,
        h: ch,
    };
    let (x0, y0) = (16 * c.mx as i32, 16 * c.my as i32);
    let (cx0, cy0) = (8 * c.mx as i32, 8 * c.my as i32);
    if mvq[1] == mvq[0] && mvq[2] == mvq[0] && mvq[3] == mvq[0] {
        let mv = mvq[0];
        luma_pred(&ry, x0, y0, 16, 16, mv, &mut w.luma, &mut w.pred_y, 0, 0);
        chroma_inter(&rcb, cx0, cy0, 8, 8, mv, &mut w.pred_cb, 0, 0);
        chroma_inter(&rcr, cx0, cy0, 8, 8, mv, &mut w.pred_cr, 0, 0);
        return;
    }
    for (q, mv) in mvq.iter().enumerate() {
        let (qx, qy) = (8 * (q as i32 & 1), 8 * (q as i32 >> 1));
        luma_pred(
            &ry,
            x0 + qx,
            y0 + qy,
            8,
            8,
            *mv,
            &mut w.luma,
            &mut w.pred_y,
            qx,
            qy,
        );
        let (hx, hy) = (qx / 2, qy / 2);
        chroma_inter(&rcb, cx0 + hx, cy0 + hy, 4, 4, *mv, &mut w.pred_cb, hx, hy);
        chroma_inter(&rcr, cx0 + hx, cy0 + hy, 4, 4, *mv, &mut w.pred_cr, hx, hy);
    }
}

/// Code an inter candidate with quadrant vectors `mvq` into `slot`
/// [spec r02 §7.7.1]: the residual over the whole MB as for P_L0_16x16
/// (errata 2: the same rounding, elimination and guard for every inter
/// type).
fn code_inter_q(w: &mut Work, c: &MbIn<'_>, mvq: &[[i32; 2]; 4], slot: usize) {
    inter_pred(w, c, mvq);
    let (py, pcb, pcr) = (w.pred_y, w.pred_cb, w.pred_cr);
    let out = &mut w.slot[slot];
    code_inter(&w.src, &py, &pcb, &pcr, c.qp, c.qpc, out);
    out.mv = mvq[0];
    out.mvq = *mvq;
}

/// Code P_L0_16x16 at `mv` (predictor `mvp`) into `slot`.
fn p16(w: &mut Work, c: &MbIn<'_>, mv: [i32; 2], mvp: [i32; 2], slot: usize) {
    code_inter_q(w, c, &[mv; 4], slot);
    let out = &mut w.slot[slot];
    out.pmv[0] = mv;
    out.pmvp[0] = mvp;
    out.np = 1;
}

/// The prediction alone at `mv` into slot `S_P` (no residual).
fn pred_only(w: &mut Work, c: &MbIn<'_>, mv: [i32; 2]) {
    inter_pred(w, c, &[mv; 4]);
    let out = &mut w.slot[S_P];
    out.mv = mv;
    out.mvq = [mv; 4];
    for i in 0..256 {
        out.y[i] = w.pred_y[i] as u8;
    }
    for i in 0..64 {
        out.cb[i] = w.pred_cb[i] as u8;
        out.cr[i] = w.pred_cr[i] as u8;
    }
}

/// P_Skip at the skip vector `mv`: the prediction alone (8.4.1.1).
fn skip(w: &mut Work, c: &MbIn<'_>, mv: [i32; 2]) -> Choice {
    pred_only(w, c, mv);
    Choice::Skip
}

fn no_residual(c: &Coded) -> bool {
    c.cbp_l == 0 && c.cbp_c == 0
}

/// Whether a vector with horizontal component `q` is legal for a block of
/// width `w` at luma column `x0` [spec r02 §12.3]: outside a clean region
/// always; inside, its samples lie in reference columns `x ≤ XL`.
#[inline]
pub fn legal(xl: Option<i32>, x0: i32, w: i32, q: i32) -> bool {
    match xl {
        None => true,
        Some(xl) => x0 + (q >> 2) + w - 1 + if q & 3 != 0 { 3 } else { 0 } <= xl,
    }
}

/// Inputs of the motion search [spec r02 §7.9].
pub struct Search<'a> {
    pub refy: Plane<'a>,
    /// The block: top-left luma sample `(x0, y0)` in the picture, size
    /// `w × h`, at `(xo, yo)` inside its MB (the source and prediction
    /// arrays are the MB's, 16 wide).
    pub x0: i32,
    pub y0: i32,
    pub w: i32,
    pub h: i32,
    pub xo: i32,
    pub yo: i32,
    pub mvp: [i32; 2],
    /// Candidates (quarter samples) after `mvp` and zero, in list order.
    pub cands: [[i32; 2]; 4],
    pub n_cands: usize,
    pub rng: i32,
    pub lambda: i32,
    /// Hexagon search and quarter-sample refinement (`balanced`,
    /// `thorough`).
    pub balanced: bool,
    /// `XL` when the MB lies in a refresh clean region.
    pub xl: Option<i32>,
}

/// What the search found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Found {
    /// Best full-sample vector `(u, v)` and its `Jfp`.
    pub full: [i32; 2],
    pub jfp: i32,
    /// Final quarter-sample vector and `Jsub`.
    pub v: [i32; 2],
    pub jsub: i32,
}

/// SAD of the `bw × bh` block of the MB source at `(xo, yo)` against the
/// reference at `(x, y)`.
#[expect(
    clippy::too_many_arguments,
    reason = "a motion search's SAD: the reference block's `(x, y)` and `bw`x`bh` size and its `(xo, yo)` offset in the 16x16 source, each a scalar the caller varies independently in the search loop"
)]
fn sad(src: &[i32; 256], r: &Plane<'_>, x: i32, y: i32, bw: i32, bh: i32, xo: i32, yo: i32) -> i32 {
    let mut s = 0;
    if r.inside(x, y, bw, bh) {
        for yy in 0..bh {
            let at = ((y + yy) * r.w + x) as usize;
            let row = &r.data[at..at + bw as usize];
            let base = (16 * (yo + yy) + xo) as usize;
            let sr = &src[base..base + bw as usize];
            for k in 0..bw as usize {
                s += (sr[k] - row[k] as i32).abs();
            }
        }
    } else {
        for yy in 0..bh {
            for xx in 0..bw {
                s += (src[(16 * (yo + yy) + xo + xx) as usize] - r.at(x + xx, y + yy)).abs();
            }
        }
    }
    s
}

/// `SATD` of the `bw × bh` block at `(xo, yo)` of two 16-wide arrays.
fn satd_at(s: &[i32; 256], p: &[i32; 256], xo: i32, yo: i32, bw: i32, bh: i32) -> i32 {
    let mut sum = 0;
    for by in (0..bh).step_by(4) {
        for bx in (0..bw).step_by(4) {
            let mut d = [0i32; 16];
            for y in 0..4 {
                for x in 0..4 {
                    let i = (16 * (yo + by + y) + xo + bx + x) as usize;
                    d[(4 * y + x) as usize] = s[i] - p[i];
                }
            }
            sum += h4(&d);
        }
    }
    sum
}

/// Motion search [spec r02 §7.9, D-33 … D-36, D-59].
pub fn motion_search(
    src: &[i32; 256],
    s: &Search<'_>,
    ls: &mut LumaScratch,
    pred: &mut [i32; 256],
) -> Found {
    let (x0, y0, bw, bh) = (s.x0, s.y0, s.w, s.h);
    let (wc, hc) = (s.refy.w, s.refy.h);
    let ulo = (-s.rng).max(-16 - x0);
    let mut uhi = s.rng.min(wc - x0);
    if let Some(xl) = s.xl {
        uhi = uhi.min(xl - x0 - bw + 1);
    }
    let vlo = (-s.rng).max(-16 - y0);
    let vhi = s.rng.min(hc - y0);
    let inwin = |u: i32, v: i32| u >= ulo && u <= uhi && v >= vlo && v <= vhi;
    let mvp = s.mvp;
    let jfp = |u: i32, v: i32| -> i32 {
        16 * sad(src, &s.refy, x0 + u, y0 + v, bw, bh, s.xo, s.yo)
            + s.lambda * (se_len(4 * u - mvp[0]) + se_len(4 * v - mvp[1])) as i32
    };
    #[allow(
        clippy::manual_clamp,
        reason = "core::cmp::Ord::clamp panics on an empty range; PIC rule"
    )]
    let clamp = |u: i32, v: i32| [u.max(ulo).min(uhi), v.max(vlo).min(vhi)];
    let rnd = |q: i32| (q + 2) >> 2;
    // Starting candidates (D-34).
    let mut list = [[0i32; 2]; 6];
    let mut n = 0;
    list[n] = clamp(rnd(mvp[0]), rnd(mvp[1]));
    n += 1;
    list[n] = clamp(0, 0);
    n += 1;
    for c in &s.cands[..s.n_cands] {
        list[n] = clamp(rnd(c[0]), rnd(c[1]));
        n += 1;
    }
    let mut best = [0i32; 2];
    let mut bj = i32::MAX;
    for i in 0..n {
        if list[..i].contains(&list[i]) {
            continue;
        }
        let j = jfp(list[i][0], list[i][1]);
        if j < bj {
            bj = j;
            best = list[i];
        }
    }
    // Pattern search (D-35).
    const DIAMOND: [[i32; 2]; 4] = [[0, -1], [-1, 0], [1, 0], [0, 1]];
    const HEXAGON: [[i32; 2]; 6] = [[-2, 0], [-1, -2], [1, -2], [2, 0], [1, 2], [-1, 2]];
    let pattern = |pat: &[[i32; 2]], limit: u32, best: &mut [i32; 2], bj: &mut i32| {
        for _ in 0..limit {
            let c = *best;
            let mut moved = false;
            for d in pat {
                let (u, v) = (c[0] + d[0], c[1] + d[1]);
                if !inwin(u, v) {
                    continue;
                }
                let j = jfp(u, v);
                if j < *bj {
                    *bj = j;
                    *best = [u, v];
                    moved = true;
                }
            }
            if !moved {
                break;
            }
        }
    };
    if s.balanced {
        pattern(&HEXAGON, 16, &mut best, &mut bj);
        pattern(&DIAMOND, 8, &mut best, &mut bj);
    } else {
        pattern(&DIAMOND, 16, &mut best, &mut bj);
    }
    let full = best;
    let jfull = bj;
    // Sub-sample refinement (D-36).
    let jsp = |q: [i32; 2], ls: &mut LumaScratch, pred: &mut [i32; 256]| -> i32 {
        luma_pred(&s.refy, x0, y0, bw, bh, q, ls, pred, s.xo, s.yo);
        8 * satd_at(src, pred, s.xo, s.yo, bw, bh)
            + s.lambda * (se_len(q[0] - mvp[0]) + se_len(q[1] - mvp[1])) as i32
    };
    let mut q = [4 * full[0], 4 * full[1]];
    let mut qj = jsp(q, ls, pred);
    const EIGHT: [[i32; 2]; 8] = [
        [0, -1],
        [-1, 0],
        [1, 0],
        [0, 1],
        [-1, -1],
        [1, -1],
        [-1, 1],
        [1, 1],
    ];
    // Step sizes: half, then (balanced, thorough) quarter.
    let n_steps = if s.balanced { 2 } else { 1 };
    for &st in [2, 1][..n_steps].iter() {
        let c0 = q;
        for d in &EIGHT {
            let t = [c0[0] + st * d[0], c0[1] + st * d[1]];
            if t[0] < 4 * ulo
                || t[0] > 4 * uhi
                || t[1] < 4 * vlo
                || t[1] > 4 * vhi
                || !legal(s.xl, x0, bw, t[0])
            {
                continue;
            }
            let j = jsp(t, ls, pred);
            if j < qj {
                qj = j;
                q = t;
            }
        }
    }
    Found {
        full,
        jfp: jfull,
        v: q,
        jsub: qj,
    }
}

/// Flat Intra 16x16: DC prediction, no residual, chroma mode by §7.4
/// [spec r02 §11.4 emergency form].
fn flat_i16(w: &mut Work, c: &MbIn<'_>) -> Choice {
    let g = &c.p.geo;
    let nb = nb_n(c.rec, 0, g.wc, 16 * c.mx, 16 * c.my, 16, &c.av);
    i16_pred(2, &nb, &mut w.pred_y);
    let (ncb, ncr) = chroma_nb(c);
    let cm = decide_chroma(w, &ncb, &ncr, c.lambda);
    let out = &mut w.slot[S_I16];
    *out = Coded::new();
    out.kind = I16;
    out.i16_mode = 2;
    out.cmode = cm;
    for i in 0..256 {
        out.y[i] = w.pred_y[i] as u8;
    }
    for i in 0..64 {
        out.cb[i] = w.pred_cb[i] as u8;
        out.cr[i] = w.pred_cr[i] as u8;
    }
    Choice::Slot(S_I16)
}

/// A partitioned candidate: shape, cost, vectors, predictors.
type PartCand = (Shape, i32, [[i32; 2]; 4], [[i32; 2]; 4]);

/// Partition-shape bit estimates [spec r02 §7.1, D-25].
fn r_shape(shape: Shape) -> i32 {
    match shape {
        Shape::S16x8 | Shape::S8x16 => 3,
        _ => 9,
    }
}

/// Decide and code MB `(mx, my)` [spec r02 §7.5, §7.8]. Returns the choice;
/// the coding is in `w.slot`.
pub fn decide(w: &mut Work, c: &MbIn<'_>, prev_src: Option<&[u8]>, mvc: &MvCtx) -> Choice {
    let p = c.p;
    let g = &p.geo;
    if p.idr {
        if p.emergency {
            return flat_i16(w, c);
        }
        return intra_mb(w, c);
    }
    // P picture [spec r02 §7.8].
    let in_band = c.mx >= p.band.0 && c.mx < p.band.1;
    let x0 = 16 * c.mx as i32;
    let xl = if c.mx < p.clean { Some(p.xl) } else { None };
    let mvs_legal = legal(xl, x0, 16, mvc.mvs[0]);
    if p.emergency {
        if in_band {
            return flat_i16(w, c);
        }
        if mvs_legal {
            return skip(w, c, mvc.mvs);
        }
        // P_L0_16x16 at (0, 0) with no residual [spec r02 §11.4].
        pred_only(w, c, [0, 0]);
        let out = &mut w.slot[S_P];
        out.kind = P16;
        out.cbp_l = 0;
        out.cbp_c = 0;
        out.nz = [0; 24];
        out.pmv[0] = [0, 0];
        out.pmvp[0] = mvc.mvp;
        out.np = 1;
        return Choice::Slot(S_P);
    }
    if in_band {
        return intra_mb(w, c);
    }
    if let Some(prev) = prev_src {
        if w.src.equals(prev, g, c.mx, c.my) {
            if mvc.mvs == [0, 0] {
                return skip(w, c, [0, 0]);
            }
            p16(w, c, [0, 0], mvc.mvp, S_P);
            return Choice::Slot(S_P);
        }
    }
    if mvs_legal {
        p16(w, c, mvc.mvs, mvc.mvp, S_P);
        if no_residual(&w.slot[S_P]) {
            return Choice::Skip;
        }
    }
    // Motion search, 16x16.
    let mut cands = [[0i32; 2]; 4];
    let mut n = 0;
    for v in &mvc.nb[..mvc.nb_n] {
        cands[n] = *v;
        n += 1;
    }
    if p.prev_was_p {
        let pm = &c.mbs[c.my * g.mbw + c.mx];
        if super::is_inter(pm.prev_kind) {
            cands[n] = [pm.prev_mv[0] as i32, pm.prev_mv[1] as i32];
            n += 1;
        }
    }
    let refy = Plane {
        data: &c.refp[..g.ysz()],
        w: g.wc as i32,
        h: g.hc as i32,
    };
    let y0 = 16 * c.my as i32;
    let srch = Search {
        refy,
        x0,
        y0,
        w: 16,
        h: 16,
        xo: 0,
        yo: 0,
        mvp: mvc.mvp,
        cands,
        n_cands: n,
        rng: p.rng,
        lambda: c.lambda,
        balanced: p.balanced(),
        xl,
    };
    let f = motion_search(&w.src.y, &srch, &mut w.luma, &mut w.pred_y2);
    let jp = f.jsub + c.lambda * R_P16;
    // Partitions (`thorough`) [spec r02 §7.8 step 5].
    let mut best_part: Option<PartCand> = None;
    if p.thorough() {
        for shape in [Shape::S16x8, Shape::S8x16, Shape::S8x8] {
            let (parts, np) = shape.parts();
            let mut cur = [None; 4];
            let mut vs = [[0i32; 2]; 4];
            let mut mvps = [[0i32; 2]; 4];
            let mut total = c.lambda * r_shape(shape);
            for k in 0..np {
                let pr = parts[k];
                let mvp_k = part_mvp(c.mbs, g, c.mx, c.my, &c.av, shape, k, &cur);
                let ps = Search {
                    refy,
                    x0: x0 + pr[0],
                    y0: y0 + pr[1],
                    w: pr[2],
                    h: pr[3],
                    xo: pr[0],
                    yo: pr[1],
                    mvp: mvp_k,
                    cands: [f.v, [0, 0], [0, 0], [0, 0]],
                    n_cands: 1,
                    rng: p.rng,
                    lambda: c.lambda,
                    balanced: true,
                    xl,
                };
                let pf = motion_search(&w.src.y, &ps, &mut w.luma, &mut w.pred_y2);
                total += pf.jsub;
                vs[k] = pf.v;
                mvps[k] = mvp_k;
                for (q, slot) in cur.iter_mut().enumerate() {
                    if covers(&pr, q) {
                        *slot = Some(pf.v);
                    }
                }
            }
            let better = match best_part {
                None => true,
                Some((_, j, _, _)) => total < j,
            };
            if better {
                best_part = Some((shape, total, vs, mvps));
            }
            let _ = cur;
        }
    }
    let nb = nb_n(c.rec, 0, g.wc, 16 * c.mx, 16 * c.my, 16, &c.av);
    let (mode, j16) = decide_i16(w, &nb, c.lambda);
    let j4 = if p.balanced() {
        decide_i4(w, S_I4, c)
    } else {
        i32::MAX
    };
    let jpart = best_part.map_or(i32::MAX, |b| b.1);
    // Strict-less argmin in the order P_L0_16x16, partitions (16x8, 8x16,
    // 8x8: already reduced in that order), I_16x16, I_NxN.
    if jp <= jpart && jp <= j16 && jp <= j4 {
        if !(f.v == mvc.mvs && mvs_legal) {
            p16(w, c, f.v, mvc.mvp, S_P);
        }
        // `v = mvS` (legal) was coded above and carries a residual.
        return Choice::Slot(S_P);
    }
    if let Some((shape, jsh, vs, mvps)) = best_part {
        if jsh <= j16 && jsh <= j4 {
            let (parts, np) = shape.parts();
            let mut mvq = [[0i32; 2]; 4];
            for k in 0..np {
                for (q, v) in mvq.iter_mut().enumerate() {
                    if covers(&parts[k], q) {
                        *v = vs[k];
                    }
                }
            }
            code_inter_q(w, c, &mvq, S_PART);
            let out = &mut w.slot[S_PART];
            out.kind = match shape {
                Shape::S16x8 => P16X8,
                Shape::S8x16 => P8X16,
                _ => P8X8,
            };
            out.pmv = vs;
            out.pmvp = mvps;
            out.np = np as u8;
            return Choice::Slot(S_PART);
        }
    }
    if j16 <= j4 {
        finish_intra(w, c, Some(mode))
    } else {
        finish_intra(w, c, None)
    }
}

// ── syntax ────────────────────────────────────────────────────────────────

/// TotalCoeff of a neighbouring MB's block, or `None` when the MB is not
/// available.
fn nb_total(m: Option<&MbState>, i: usize) -> Option<u8> {
    m.map(|m| m.nz[i])
}

fn nc_of(a: Option<u8>, b: Option<u8>) -> i32 {
    match (a, b) {
        (Some(a), Some(b)) => (a as i32 + b as i32 + 1) >> 1,
        (Some(a), None) => a as i32,
        (None, Some(b)) => b as i32,
        (None, None) => 0,
    }
}

/// Write the macroblock_layer of a coded (non-skip, non-PCM) MB into `bw`
/// (7.3.5) [spec r02 §9]. `p_slice` selects the mb_type column.
pub fn write_mb(
    bw: &mut BitWriter<'_>,
    cd: &Coded,
    p_slice: bool,
    left: Option<&MbState>,
    top: Option<&MbState>,
) {
    let base = if p_slice { 5 } else { 0 };
    match cd.kind {
        I4 => bw.ue(base),
        I16 => bw.ue(base
            + 1
            + cd.i16_mode as u32
            + 4 * cd.cbp_c as u32
            + if cd.cbp_l != 0 { 12 } else { 0 }),
        // P mb_type, Table 7-13 [spec r02 §9.1].
        P16X8 => bw.ue(1),
        P8X16 => bw.ue(2),
        P8X8 => {
            bw.ue(3);
            for _ in 0..4 {
                bw.ue(0); // sub_mb_type P_L0_8x8
            }
        }
        _ => bw.ue(0), // P_L0_16x16
    }
    if cd.kind == I4 {
        for blk in 0..16 {
            if cd.modes[blk] == cd.pm[blk] {
                bw.put(1, 1);
            } else {
                bw.put(0, 1);
                let rem = if cd.modes[blk] < cd.pm[blk] {
                    cd.modes[blk]
                } else {
                    cd.modes[blk] - 1
                };
                bw.put(rem as u32, 3);
            }
        }
    }
    if cd.kind == I4 || cd.kind == I16 {
        bw.ue(cd.cmode as u32);
    } else {
        for k in 0..cd.np as usize {
            bw.se(cd.pmv[k][0] - cd.pmvp[k][0]);
            bw.se(cd.pmv[k][1] - cd.pmvp[k][1]);
        }
    }
    let cbp = (cd.cbp_l | (cd.cbp_c << 4)) as usize;
    if cd.kind != I16 {
        let code = if cd.kind == I4 {
            CBP_CODE_INTRA[cbp]
        } else {
            CBP_CODE_INTER[cbp]
        };
        bw.ue(code as u32);
    }
    if cd.kind == I16 || cbp != 0 {
        bw.se(0); // mb_qp_delta: QP is constant in the picture
    }
    // residual (7.3.5.3).
    let luma_nc = |blk: usize| -> i32 {
        let (bx, by) = (BLK_X[blk] / 4, BLK_Y[blk] / 4);
        let a = if bx > 0 {
            Some(cd.nz[BLK_OF_RASTER[by * 4 + bx - 1]])
        } else {
            nb_total(left, BLK_OF_RASTER[by * 4 + 3])
        };
        let b = if by > 0 {
            Some(cd.nz[BLK_OF_RASTER[(by - 1) * 4 + bx]])
        } else {
            nb_total(top, BLK_OF_RASTER[12 + bx])
        };
        nc_of(a, b)
    };
    if cd.kind == I16 {
        write_block(bw, &cd.dc, 16, luma_nc(0));
        if cd.cbp_l != 0 {
            for blk in 0..16 {
                write_block(bw, &cd.ac[blk][1..], 15, luma_nc(blk));
            }
        }
    } else {
        for blk in 0..16 {
            if cd.cbp_l & (1 << (blk / 4)) != 0 {
                write_block(bw, &cd.ac[blk], 16, luma_nc(blk));
            }
        }
    }
    if cd.cbp_c >= 1 {
        for comp in 0..2 {
            write_block(bw, &cd.cdc[comp], 4, -1);
        }
    }
    if cd.cbp_c == 2 {
        for comp in 0..2 {
            for b in 0..4 {
                let (bx, by) = (b & 1, b >> 1);
                let a = if bx > 0 {
                    Some(cd.nz[16 + 4 * comp + b - 1])
                } else {
                    nb_total(left, 16 + 4 * comp + b + 1)
                };
                let bb = if by > 0 {
                    Some(cd.nz[16 + 4 * comp + b - 2])
                } else {
                    nb_total(top, 16 + 4 * comp + b + 2)
                };
                write_block(bw, &cd.cac[comp][b][1..], 15, nc_of(a, bb));
            }
        }
    }
}

/// The scan order table, for callers that want it.
pub fn zigzag() -> &'static [usize; 16] {
    &ZIGZAG
}

/// Kind constants re-exported for `super`'s counters.
pub const KIND_I4: u8 = I4;
pub const KIND_PCM: u8 = PCM;
