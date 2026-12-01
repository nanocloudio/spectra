//! The decision layer for one CTU [spec r03 §9.2–§9.19]: the coding-quadtree
//! decisions of IDR and P pictures (resumable between CU-coding
//! alternatives, §14.2), luma and chroma intra mode decisions, merge, skip
//! and AMVP with motion search, static CTUs, the emergency forms, forward
//! transform and quantisation, and the reconstruction each choice implies.

use super::cabac::HalfBits;
use super::colour::Dims;
use super::inter::{amvp_list, merge_list, sad, vbits, vhalf, Interp, Mv, Plane};
use super::intra::{self, candidates, chroma_mode, gather, luma_filtered, Nb, Refs};
use super::residual::{scan_idx, write_residual};
use super::tables::{LAMBDA, LAMBDA2};
use super::transform::{forward, inverse, quantise, satd, scale, sse};

/// Per-4×4 luma unit state [spec r03 §14.1]: the CU's size, kind and
/// flags, the luma mode of the PU holding it, the chroma mode index, and
/// the CU's motion.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Unit {
    /// Luma intra mode 0…34 (intra CUs).
    pub mode: u8,
    /// log2 of the CU size (3…5).
    pub log2: u8,
    /// [`NXN`], [`CBF_Y`], [`CBF_CB`], [`CBF_CR`], [`INTRA`], [`SKIP`],
    /// [`MERGE`], [`MVP1`].
    pub flags: u8,
    /// The CU's `intra_chroma_pred_mode` (0…4, intra CUs).
    pub cidx: u8,
    /// `merge_idx` (skipped and merged CUs).
    pub midx: u8,
    pub _pad: u8,
    /// The CU's vector in quarter samples (inter CUs).
    pub mv: [i16; 2],
}

/// The CU is intra and partitioned N×N.
pub const NXN: u8 = 1;
/// The luma TB covering this unit has a nonzero level.
pub const CBF_Y: u8 = 2;
pub const CBF_CB: u8 = 4;
pub const CBF_CR: u8 = 8;
/// The CU is intra.
pub const INTRA: u8 = 16;
/// The CU is skipped.
pub const SKIP: u8 = 32;
/// The CU is merged with a residual.
pub const MERGE: u8 = 64;
/// An AMVP CU with `mvp_l0_flag = 1`.
pub const MVP1: u8 = 128;

/// The picture being decided.
pub struct PicCtx<'a> {
    pub d: Dims,
    pub wctb: usize,
    /// The attempt's QP and its chroma QP.
    pub qp: u32,
    pub qpc: u32,
    /// `balanced` or `fast` [spec r03 §12].
    pub balanced: bool,
    /// A P picture (else IDR).
    pub p_slice: bool,
    pub src: &'a [u8],
    pub rec: &'a mut [u8],
    pub lev: &'a mut [i16],
    pub units: &'a mut [Unit],
    /// The reference picture (P pictures; empty otherwise).
    pub refp: &'a [u8],
    /// The address of the current slice's first CTU (0 with one slice per
    /// picture) [spec r03 §7.1].
    pub first_ctb: usize,
    /// The CTU's role in an intra-refresh picture [spec r03 §11.1].
    pub refresh: Refresh,
}

/// The role of a CTU in an intra-refresh picture [spec r03 §11.1, D-69 …
/// D-71]; [`Refresh::NONE`] outside refresh pictures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refresh {
    /// A band CTU: decided intra only.
    pub band: bool,
    /// The clean-region luma column limit `XL` of vectors (`i32::MAX`
    /// outside a clean CTU).
    pub xl: i32,
    /// The luma column of the band's right edge where the band-edge intra
    /// restriction applies (`usize::MAX` when none).
    pub edge: usize,
    /// Test-only: force mode 34 on band-edge TBs, which the restriction
    /// forbids (`Encoder::test_relax_refresh`; never set by the module).
    pub force_edge_mode: bool,
}

impl Refresh {
    pub const NONE: Refresh = Refresh {
        band: false,
        xl: i32::MAX,
        edge: usize::MAX,
        force_edge_mode: false,
    };
}

/// Whether vector `mvx` (quarter samples) of a PB of width `s` at luma
/// column `x0` keeps its luma and chroma reach within `xl` [spec r03 §11.1,
/// D-70].
#[inline]
pub fn legal(x0: usize, s: usize, mvx: i32, xl: i32) -> bool {
    if xl == i32::MAX {
        return true;
    }
    let (x0, s) = (x0 as i32, s as i32);
    let l = x0 + (mvx >> 2) + s - 1 + if mvx & 3 != 0 { 4 } else { 0 };
    let c2 = 2 * (x0 / 2 + (mvx >> 3) + s / 2 - 1 + if mvx & 7 != 0 { 2 } else { 0 });
    l <= xl && c2 <= xl
}

/// Merge-index bins for the SATD scale and half bits [spec r03 §9.15].
const MBITS: [u32; 5] = [1, 2, 3, 4, 4];
const MHALF: [u32; 5] = [1, 3, 5, 7, 7];

impl PicCtx<'_> {
    #[inline]
    fn uw(&self) -> usize {
        self.d.wc / 4
    }

    #[inline]
    pub fn unit(&self, x: usize, y: usize) -> Unit {
        self.units[(y >> 2) * self.uw() + (x >> 2)]
    }

    fn set_units(&mut self, x: usize, y: usize, n: usize, f: impl Fn(&mut Unit)) {
        let uw = self.uw();
        for yy in (y >> 2)..((y + n) >> 2) {
            for u in self.units[yy * uw + (x >> 2)..yy * uw + ((x + n) >> 2)].iter_mut() {
                f(u);
            }
        }
    }

    /// The MPM candidates of the PU at `(x, y)` [spec r03 §7.2]: a
    /// neighbour outside the picture, above in the CTB row above, or not
    /// intra counts as DC.
    pub fn cand(&self, x: usize, y: usize) -> [u32; 3] {
        let mode = |u: Unit| {
            if u.flags & INTRA != 0 {
                u.mode as u32
            } else {
                1
            }
        };
        // [spec r03 §7.1]: a left neighbour of an earlier slice counts as
        // unavailable (above stays inside the CTB, hence the slice).
        let a_ok = x > 0 && (y >> 5) * self.wctb + ((x - 1) >> 5) >= self.first_ctb;
        let a = if a_ok { mode(self.unit(x - 1, y)) } else { 1 };
        let b = if y & 31 != 0 {
            mode(self.unit(x, y - 1))
        } else {
            1
        };
        candidates(a, b)
    }

    fn luma_ref(&self) -> Plane<'_> {
        Plane {
            data: &self.refp[..self.d.ysz()],
            w: self.d.wc,
            h: self.d.hc,
        }
    }

    /// The merge and AMVP lists of the CU at `(x, y)` of size `s`
    /// [spec r03 §7.13.1–§7.13.3].
    pub fn lists(&self, x: usize, y: usize, s: usize) -> ([Mv; 5], [Mv; 2]) {
        motion_lists(self.units, &self.d, self.wctb, x, y, s, self.first_ctb)
    }
}

/// The merge and AMVP lists of the PB at `(x, y)`, size `s`, from the unit
/// state [spec r03 §7.13.1–§7.13.3].
pub fn motion_lists(
    units: &[Unit],
    d: &Dims,
    wctb: usize,
    x: usize,
    y: usize,
    s: usize,
    first_ctb: usize,
) -> ([Mv; 5], [Mv; 2]) {
    let nb = Nb::new(d.wc, d.hc, wctb, x, y, first_ctb);
    let uw = d.wc / 4;
    let m = |xn: i32, yn: i32| -> Option<Mv> {
        if !nb.avail(xn, yn) {
            return None;
        }
        let u = units[(yn as usize >> 2) * uw + (xn as usize >> 2)];
        if u.flags & INTRA != 0 {
            None
        } else {
            Some((u.mv[0] as i32, u.mv[1] as i32))
        }
    };
    let (xi, yi, si) = (x as i32, y as i32, s as i32);
    (merge_list(m, xi, yi, si), amvp_list(m, xi, yi, si))
}

/// Which prediction buffer `code_tb` reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pred {
    /// The best intra luma prediction (`pb[best]`).
    IntraBest,
    /// The chroma prediction (`pred2`).
    Chroma,
    /// The best inter luma prediction (`ib[ibest]`).
    InterBest,
}

/// Scratch of the decisions.
pub struct Work {
    refs: Refs,
    filt: Refs,
    /// Two intra prediction buffers: the candidate being measured and the
    /// best so far, by index (`pb[cur]`, `pb[best]`).
    pb: [[u8; 1024]; 2],
    cur: usize,
    best: usize,
    /// The same for inter luma predictions.
    ib: [[u8; 1024]; 2],
    icur: usize,
    ibest: usize,
    pred: [u8; 1024],
    pred2: [u8; 256],
    srcb: [u8; 1024],
    srct: [u8; 1024],
    r: [i32; 1024],
    c: [i32; 1024],
    tmp: [i32; 1024],
    interp: Interp,
    /// The chroma TB being coded belongs to an intra CU (its quantiser
    /// offset, §9.8 against §9.17).
    chroma_intra: bool,
    /// The saved coding of a block at log2 3, 4, 5 (index log2 − 3).
    saves: [Save; 3],
    /// The quadtree evaluation stack of the CTU in progress.
    pub stack: [Node; 4],
    pub depth: usize,
}

#[derive(Clone, Copy)]
struct Save {
    rec: [u8; 1024],
    lev: [i16; 1024],
    units: [Unit; 64],
}

const UNIT0: Unit = Unit {
    mode: 0,
    log2: 0,
    flags: 0,
    cidx: 0,
    midx: 0,
    _pad: 0,
    mv: [0, 0],
};

impl Save {
    const fn new() -> Self {
        Self {
            rec: [0; 1024],
            lev: [0; 1024],
            units: [UNIT0; 64],
        }
    }
}

/// One node of the quadtree evaluation [spec r03 §9.3, §9.13, §14.2].
#[derive(Clone, Copy, Debug, Default)]
pub struct Node {
    x: u16,
    y: u16,
    log2: u8,
    stage: u8,
    q: u8,
    partial: bool,
    /// The best unsplit alternative so far (P pictures).
    alt: u8,
    j1: u64,
    jn: u64,
    js: u64,
}

// The stages of one quadtree node [spec r03 §9.3, §9.4, §9.13, §9.14]:
// classify the block; IDR: code it 2N×2N, then N×N (8×8, `balanced`); P:
// merge (an early skip ends the node), AMVP, intra 2N×2N, intra N×N, then
// keep the strict-less best; save the unsplit coding, evaluate the
// quadrants and keep the cheaper.
const ST_START: u8 = 0;
const ST_2N: u8 = 1;
const ST_NXN: u8 = 2;
const ST_AFTER: u8 = 3;
const ST_QUADS: u8 = 4;
const ST_MERGE: u8 = 5;
const ST_AMVP: u8 = 6;
const ST_I2N: u8 = 7;
const ST_INXN: u8 = 8;
const ST_PICK: u8 = 9;

const ALT_MERGE: u8 = 0;
const ALT_AMVP: u8 = 1;
const ALT_I2N: u8 = 2;
const ALT_INXN: u8 = 3;

/// The hexagon and diamond patterns of the integer search [spec r03
/// §9.16].
const HEX: [(i32, i32); 6] = [(-2, 0), (-1, -2), (1, -2), (2, 0), (1, 2), (-1, 2)];
const DIAMOND: [(i32, i32); 4] = [(0, -1), (-1, 0), (1, 0), (0, 1)];
/// The sub-sample refinement directions [spec r03 §9.16].
const SUB: [(i32, i32); 8] = [
    (0, -1),
    (-1, 0),
    (1, 0),
    (0, 1),
    (-1, -1),
    (1, -1),
    (-1, 1),
    (1, 1),
];

impl Default for Work {
    fn default() -> Self {
        Self::new()
    }
}

impl Work {
    pub const fn new() -> Self {
        Self {
            refs: [0; 129],
            filt: [0; 129],
            pb: [[0; 1024]; 2],
            cur: 0,
            best: 1,
            ib: [[0; 1024]; 2],
            icur: 0,
            ibest: 1,
            pred: [0; 1024],
            pred2: [0; 256],
            srcb: [0; 1024],
            srct: [0; 1024],
            r: [0; 1024],
            c: [0; 1024],
            tmp: [0; 1024],
            interp: Interp::new(),
            chroma_intra: true,
            saves: [Save::new(); 3],
            stack: [Node {
                x: 0,
                y: 0,
                log2: 0,
                stage: 0,
                q: 0,
                partial: false,
                alt: 0,
                j1: 0,
                jn: 0,
                js: 0,
            }; 4],
            depth: 0,
        }
    }

    /// Begin the luma decision of the CTU at `(x0, y0)`.
    pub fn begin_ctu(&mut self, x0: usize, y0: usize) {
        self.stack[0] = Node {
            x: x0 as u16,
            y: y0 as u16,
            log2: 5,
            stage: ST_START,
            ..Node::default()
        };
        self.depth = 1;
    }

    /// Record an unsplit alternative's cost; save its coding when it is the
    /// best so far.
    fn offer(&mut self, p: &PicCtx<'_>, top: usize, j: u64, alt: u8) {
        let n = self.stack[top];
        if alt == ALT_MERGE || j < n.j1 {
            self.stack[top].j1 = j;
            self.stack[top].alt = alt;
            self.save(p, n.x as usize, n.y as usize, n.log2 as u32);
        }
    }

    /// One unit of the CTU's luma decision: at most one CU-coding
    /// alternative [spec r03 §14.2]. Returns the work done (in samples
    /// predicted and measured), and whether the decision is complete.
    pub fn ctu_step(&mut self, p: &mut PicCtx<'_>) -> (u32, bool) {
        let mut work = 0u32;
        loop {
            if self.depth == 0 {
                return (work, true);
            }
            let top = self.depth - 1;
            let nd = self.stack[top];
            let (x, y, log2) = (nd.x as usize, nd.y as usize, nd.log2 as u32);
            let s = 1usize << log2;
            let nxn_ok = log2 == 3 && p.balanced;
            let l2x2 = 2 * LAMBDA2[p.qp as usize] as u64;
            if work > 0
                && matches!(
                    nd.stage,
                    ST_2N | ST_NXN | ST_MERGE | ST_AMVP | ST_I2N | ST_INXN
                )
            {
                return (work, false);
            }
            match nd.stage {
                ST_START => {
                    let partial = x + s > p.d.wc || y + s > p.d.hc;
                    let n = &mut self.stack[top];
                    n.partial = partial;
                    n.stage = if partial {
                        ST_QUADS
                    } else if p.p_slice && !p.refresh.band {
                        ST_MERGE
                    } else {
                        ST_2N
                    };
                    n.q = 0;
                    n.js = 0;
                }
                ST_2N => {
                    // A refresh band's CUs are intra CUs of a P slice: their
                    // half bits count the skip and prediction-mode flags
                    // (§11.1, §9.14).
                    let extra = if p.p_slice { l2x2 } else { 0 };
                    let (j, w) = self.code_cu(p, x, y, log2, false);
                    let j = j + extra;
                    work += w;
                    if nxn_ok {
                        self.save(p, x, y, log2);
                    }
                    let n = &mut self.stack[top];
                    n.j1 = j;
                    n.jn = j;
                    n.stage = if nxn_ok { ST_NXN } else { ST_AFTER };
                }
                ST_NXN => {
                    // [spec r03 §9.4, D-29]: ties keep 2N×2N.
                    let extra = if p.p_slice { l2x2 } else { 0 };
                    let (j2, w) = self.code_cu(p, x, y, log2, true);
                    let j2 = j2 + extra;
                    work += w;
                    if nd.j1 <= j2 {
                        self.restore(p, x, y, log2);
                    } else {
                        self.stack[top].jn = j2;
                    }
                    self.stack[top].stage = ST_AFTER;
                }
                ST_MERGE => {
                    let (j, skip, w) = self.code_merge(p, x, y, log2, false);
                    work += w;
                    if skip {
                        // [spec r03 §9.13, §9.14]: early skip.
                        self.pop(j);
                    } else {
                        self.offer(p, top, j, ALT_MERGE);
                        self.stack[top].stage = ST_AMVP;
                    }
                }
                ST_AMVP => {
                    let (j, w) = self.code_amvp(p, x, y, log2, false);
                    work += w;
                    self.offer(p, top, j, ALT_AMVP);
                    self.stack[top].stage = ST_I2N;
                }
                ST_I2N => {
                    let (j, w) = self.code_cu(p, x, y, log2, false);
                    work += w;
                    self.offer(p, top, j + l2x2, ALT_I2N);
                    self.stack[top].stage = if nxn_ok { ST_INXN } else { ST_PICK };
                }
                ST_INXN => {
                    let (j, w) = self.code_cu(p, x, y, log2, true);
                    work += w;
                    self.offer(p, top, j + l2x2, ALT_INXN);
                    self.stack[top].stage = ST_PICK;
                }
                ST_PICK => {
                    // [spec r03 §9.14]: the strict-less best; re-instated
                    // when it was not the last coded.
                    let last = if nxn_ok { ALT_INXN } else { ALT_I2N };
                    if nd.alt != last {
                        self.restore(p, x, y, log2);
                    }
                    let n = &mut self.stack[top];
                    n.jn = n.j1;
                    n.stage = ST_AFTER;
                }
                ST_AFTER => {
                    if log2 > 3 {
                        self.save(p, x, y, log2);
                        let n = &mut self.stack[top];
                        n.stage = ST_QUADS;
                        n.q = 0;
                        n.js = 0;
                    } else {
                        self.pop(nd.jn);
                    }
                }
                _ => {
                    if nd.q < 4 {
                        let h = s / 2;
                        let (qx, qy) = (x + (nd.q as usize & 1) * h, y + (nd.q as usize >> 1) * h);
                        self.stack[top].q += 1;
                        if qx < p.d.wc && qy < p.d.hc {
                            self.stack[self.depth] = Node {
                                x: qx as u16,
                                y: qy as u16,
                                log2: log2 as u8 - 1,
                                stage: ST_START,
                                ..Node::default()
                            };
                            self.depth += 1;
                        }
                    } else if nd.partial {
                        self.pop(nd.js);
                    } else if nd.jn <= nd.js {
                        // [spec r03 §9.3, D-28]: ties keep the larger block.
                        self.restore(p, x, y, log2);
                        self.pop(nd.jn);
                    } else {
                        self.pop(nd.js);
                    }
                }
            }
        }
    }

    fn pop(&mut self, j: u64) {
        self.depth -= 1;
        if self.depth > 0 {
            let t = self.depth - 1;
            self.stack[t].js += j;
        }
    }

    fn save(&mut self, p: &PicCtx<'_>, x: usize, y: usize, log2: u32) {
        let s = 1usize << log2;
        let wc = p.d.wc;
        let sv = &mut self.saves[log2 as usize - 3];
        for r in 0..s {
            let at = (y + r) * wc + x;
            sv.rec[r * s..r * s + s].copy_from_slice(&p.rec[at..at + s]);
            sv.lev[r * s..r * s + s].copy_from_slice(&p.lev[at..at + s]);
        }
        let (us, uw) = (s / 4, wc / 4);
        for r in 0..us {
            let at = ((y >> 2) + r) * uw + (x >> 2);
            sv.units[r * us..r * us + us].copy_from_slice(&p.units[at..at + us]);
        }
    }

    fn restore(&self, p: &mut PicCtx<'_>, x: usize, y: usize, log2: u32) {
        let s = 1usize << log2;
        let wc = p.d.wc;
        let sv = &self.saves[log2 as usize - 3];
        for r in 0..s {
            let at = (y + r) * wc + x;
            p.rec[at..at + s].copy_from_slice(&sv.rec[r * s..r * s + s]);
            p.lev[at..at + s].copy_from_slice(&sv.lev[r * s..r * s + s]);
        }
        let (us, uw) = (s / 4, wc / 4);
        for r in 0..us {
            let at = ((y >> 2) + r) * uw + (x >> 2);
            p.units[at..at + us].copy_from_slice(&sv.units[r * us..r * us + us]);
        }
    }

    /// The luma mode decision of a PU [spec r03 §9.5, D-30]; leaves the
    /// winning prediction in `pb[best]`. Returns the mode and the samples
    /// measured.
    fn decide_mode(
        &mut self,
        p: &PicCtx<'_>,
        x: usize,
        y: usize,
        n: usize,
        cand: [u32; 3],
    ) -> (u32, u32) {
        let nb = Nb::new(p.d.wc, p.d.hc, p.wctb, x, y, p.first_ctb);
        gather(p.rec, p.d.wc, x, y, n, false, &nb, &mut self.refs);
        if n > 4 {
            intra::filter(&self.refs, n, true, &mut self.filt);
        }
        let lambda = LAMBDA[p.qp as usize];
        // The source block, packed, and its transpose (§9.5 SATD of the
        // horizontal modes is measured transposed, `intra::predict_lines`).
        let wc = p.d.wc;
        for r in 0..n {
            for c in 0..n {
                let v = p.src[(y + r) * wc + x + c];
                self.srcb[r * n + c] = v;
                self.srct[c * n + r] = v;
            }
        }
        let mut best = (u32::MAX, 0u32);
        let mut best_t = false;
        let mut done = 0u64;
        let mut work = 0u32;
        let mut eval = |m: u32, w: &mut Work, best: &mut (u32, u32)| {
            if done & (1 << m) != 0 {
                return;
            }
            done |= 1 << m;
            let rf = if luma_filtered(m, n) {
                &w.filt
            } else {
                &w.refs
            };
            let t = intra::predict_lines(rf, n, m, n < 32, &mut w.pb[w.cur]);
            let bits = if m == cand[0] {
                2
            } else if m == cand[1] || m == cand[2] {
                3
            } else {
                6
            };
            let s = if t { &w.srct } else { &w.srcb };
            let j = 8 * satd(s, n, &w.pb[w.cur], n) + lambda * bits;
            work += (n * n) as u32;
            if j < best.0 {
                *best = (j, m);
                best_t = t;
                w.best = w.cur;
                w.cur ^= 1;
            }
        };
        // [spec r03 §11.1, D-71]: a band-edge TB uses only DC, 10 and 26.
        let r = &p.refresh;
        let restricted = r.edge != usize::MAX && x + n == r.edge && y & 31 == 0 && y > 0;
        if restricted && r.force_edge_mode {
            eval(34, self, &mut best);
        } else if restricted {
            for m in [1, 10, 26] {
                eval(m, self, &mut best);
            }
        } else if p.balanced {
            for m in 0..35 {
                eval(m, self, &mut best);
            }
        } else {
            for m in [0, 1, 2, 6, 10, 14, 18, 22, 26, 30, 34] {
                eval(m, self, &mut best);
            }
            let b = best.1;
            if b >= 2 {
                for m in [b as i32 - 2, b as i32 - 1, b as i32 + 1, b as i32 + 2] {
                    if (2..=34).contains(&m) {
                        eval(m as u32, self, &mut best);
                    }
                }
            }
            for m in cand {
                eval(m, self, &mut best);
            }
        }
        if best_t {
            intra::transpose(&mut self.pb[self.best][..n * n], n);
        }
        (best.1, work)
    }

    /// Transform, quantise and reconstruct the `n × n` TB at `(x, y)` of a
    /// component plane from a prediction [spec r03 §9.7, §9.8, §9.17,
    /// §7.8–§7.10]. Returns whether any level is nonzero.
    #[expect(
        clippy::too_many_arguments,
        reason = "a TB is named by its plane, position, size, kind and QP, as §9.7–§9.8 name them"
    )]
    fn code_tb(
        &mut self,
        src: &[u8],
        rec: &mut [u8],
        lev: &mut [i16],
        stride: usize,
        x: usize,
        y: usize,
        log2n: u32,
        luma: bool,
        q: u32,
        which: Pred,
    ) -> bool {
        let n = 1usize << log2n;
        let intra = match which {
            Pred::IntraBest => true,
            Pred::Chroma => self.chroma_intra,
            Pred::InterBest => false,
        };
        let pred: &[u8] = match which {
            Pred::IntraBest => &self.pb[self.best],
            Pred::Chroma => &self.pred2,
            Pred::InterBest => &self.ib[self.ibest],
        };
        for r in 0..n {
            let at = (y + r) * stride + x;
            for c in 0..n {
                self.r[r * n + c] = src[at + c] as i32 - pred[r * n + c] as i32;
            }
        }
        // The DST is for intra luma 4×4 only (§7.9); no inter luma TB is 4×4.
        forward(&self.r, log2n, luma, &mut self.c, &mut self.tmp);
        let any = quantise(&mut self.c[..n * n], log2n, q, intra);
        for r in 0..n {
            let at = (y + r) * stride + x;
            for c in 0..n {
                lev[at + c] = self.c[r * n + c] as i16;
            }
        }
        if any {
            scale(&mut self.c[..n * n], log2n, q);
            inverse(&self.c, log2n, luma, &mut self.r, &mut self.tmp);
            for r in 0..n {
                let at = (y + r) * stride + x;
                for c in 0..n {
                    let v = pred[r * n + c] as i32 + self.r[r * n + c];
                    rec[at + c] = clip1(v);
                }
            }
        } else {
            for r in 0..n {
                let at = (y + r) * stride + x;
                rec[at..at + n].copy_from_slice(&pred[r * n..r * n + n]);
            }
        }
        any
    }

    /// `codeCU` [spec r03 §9.4]: code the CU's luma intra 2N×2N or N×N;
    /// returns `Jrd` and the samples measured.
    fn code_cu(
        &mut self,
        p: &mut PicCtx<'_>,
        x0: usize,
        y0: usize,
        log2: u32,
        nxn: bool,
    ) -> (u64, u32) {
        let s = 1usize << log2;
        let wc = p.d.wc;
        let mut half = if log2 == 3 { 1u32 } else { 0 };
        let mut work = 0u32;
        let (n, log2n, count) = if nxn { (4, 2, 4) } else { (s, log2, 1) };
        let flags = if nxn { NXN | INTRA } else { INTRA };
        p.set_units(x0, y0, s, |u| {
            u.log2 = log2 as u8;
            u.flags = flags;
            u.mv = [0, 0];
        });
        for k in 0..count {
            let (x, y) = (x0 + (k & 1) * n, y0 + (k >> 1) * n);
            let cand = p.cand(x, y);
            let (m, w) = self.decide_mode(p, x, y, n, cand);
            work += w;
            p.set_units(x, y, n, |u| u.mode = m as u8);
            let any = self.code_tb(
                p.src,
                p.rec,
                p.lev,
                wc,
                x,
                y,
                log2n,
                true,
                p.qp,
                Pred::IntraBest,
            );
            half += if m == cand[0] {
                3
            } else if m == cand[1] || m == cand[2] {
                5
            } else {
                11
            } + 1;
            if any {
                p.set_units(x, y, n, |u| u.flags |= CBF_Y);
                half += luma_halfbits(p, x, y, log2n, m, true);
            }
        }
        let at = y0 * wc + x0;
        let d = sse(&p.src[at..], wc, &p.rec[at..], wc, s) as u64;
        (
            256 * d + LAMBDA2[p.qp as usize] as u64 * half as u64,
            work + 64,
        )
    }

    /// The merge alternative and skip [spec r03 §9.15, D-56]; the emergency
    /// P form takes candidate 0 with no residual (§9.12). Returns `Jm`,
    /// whether the CU was skipped, and the samples measured.
    fn code_merge(
        &mut self,
        p: &mut PicCtx<'_>,
        x0: usize,
        y0: usize,
        log2: u32,
        emergency: bool,
    ) -> (u64, bool, u32) {
        let s = 1usize << log2;
        let wc = p.d.wc;
        let (list, _) = p.lists(x0, y0, s);
        let rp = p.luma_ref();
        let at = y0 * wc + x0;
        let mut work = 0u32;
        // [spec r03 §11.1, D-70]: in a clean region only legal candidates
        // (the zero candidate always is).
        let xl = p.refresh.xl;
        let ok = |m: Mv| legal(x0, s, m.0, xl);
        let first_legal = list.iter().position(|&m| ok(m)).unwrap_or(0);
        let mut best = (u32::MAX, first_legal);
        if emergency {
            self.interp
                .luma(&rp, x0, y0, s, list[first_legal], &mut self.ib[self.icur]);
            self.ibest = self.icur;
            self.icur ^= 1;
        } else {
            let lambda = LAMBDA[p.qp as usize];
            for i in 0..5 {
                if !ok(list[i]) || list[..i].contains(&list[i]) {
                    continue;
                }
                self.interp
                    .luma(&rp, x0, y0, s, list[i], &mut self.ib[self.icur]);
                let j = 8 * satd(&p.src[at..], wc, &self.ib[self.icur], s) + lambda * MBITS[i];
                work += (s * s) as u32;
                if j < best.0 {
                    best = (j, i);
                    self.ibest = self.icur;
                    self.icur ^= 1;
                }
            }
        }
        let i = best.1;
        let mv = list[i];
        let any = if emergency {
            let pred = self.ib[self.ibest];
            for r in 0..s {
                let a = (y0 + r) * wc + x0;
                p.rec[a..a + s].copy_from_slice(&pred[r * s..r * s + s]);
                for l in p.lev[a..a + s].iter_mut() {
                    *l = 0;
                }
            }
            false
        } else {
            self.code_tb(
                p.src,
                p.rec,
                p.lev,
                wc,
                x0,
                y0,
                log2,
                true,
                p.qp,
                Pred::InterBest,
            )
        };
        let flags = if any { MERGE | CBF_Y } else { SKIP };
        p.set_units(x0, y0, s, |u| {
            *u = Unit {
                mode: 0,
                log2: log2 as u8,
                flags,
                cidx: 0,
                midx: i as u8,
                _pad: 0,
                mv: [mv.0 as i16, mv.1 as i16],
            }
        });
        let d = sse(&p.src[at..], wc, &p.rec[at..], wc, s) as u64;
        let l2 = LAMBDA2[p.qp as usize] as u64;
        let half = if any {
            luma_halfbits(p, x0, y0, log2, 0, false) + 4 + MHALF[i] + 1
        } else {
            1 + MHALF[i]
        };
        (256 * d + l2 * half as u64, !any, work + 64)
    }

    /// The AMVP alternative with motion search [spec r03 §9.16, D-57,
    /// D-58]; `zero` codes the vector (0, 0) without search (static CTUs,
    /// §9.19). Returns `Ja` and the samples measured. Public as the AMVP
    /// unit of §14.2, which release condition C-4 measures.
    pub fn code_amvp(
        &mut self,
        p: &mut PicCtx<'_>,
        x0: usize,
        y0: usize,
        log2: u32,
        zero: bool,
    ) -> (u64, u32) {
        let s = 1usize << log2;
        let wc = p.d.wc;
        let (merge, mvp) = p.lists(x0, y0, s);
        let rp = p.luma_ref();
        let at = y0 * wc + x0;
        let lambda = LAMBDA[p.qp as usize];
        let pr = mvp[0];
        let mut work = 0u32;
        let v = if zero {
            self.interp
                .luma(&rp, x0, y0, s, (0, 0), &mut self.ib[self.icur]);
            self.ibest = self.icur;
            self.icur ^= 1;
            (0, 0)
        } else {
            let rng = if p.balanced { 32 } else { 16 };
            let (xi, yi, si) = (x0 as i32, y0 as i32, s as i32);
            let ulo = (-rng).max(-xi - si);
            let xl = p.refresh.xl;
            let mut uhi = rng.min(p.d.wc as i32 - xi);
            if xl != i32::MAX {
                // [spec r03 §11.1]: the clean region's window bound.
                uhi = uhi.min(xl - xi - si + 1);
            }
            let vlo = (-rng).max(-yi - si);
            let vhi = rng.min(p.d.hc as i32 - yi);
            let src = &p.src[at..];
            let jfp = |u: i32, v: i32, work: &mut u32| -> u32 {
                *work += (s * s / 4) as u32;
                16 * sad(src, wc, &rp, xi + u, yi + v, s)
                    + lambda * (vbits(4 * u - pr.0) + vbits(4 * v - pr.1))
            };
            let inside = |u: i32, v: i32| {
                ulo <= u && u <= uhi && vlo <= v && v <= vhi && legal(x0, s, 4 * u, xl)
            };
            // Starting candidates.
            let mut starts = [(0i32, 0i32); 8];
            let mut ns = 0;
            let mut best = ((0, 0), u32::MAX);
            for q in [
                mvp[0],
                mvp[1],
                (0, 0),
                merge[0],
                merge[1],
                merge[2],
                merge[3],
                merge[4],
            ] {
                let c = (
                    clampi((q.0 + 2) >> 2, ulo, uhi),
                    clampi((q.1 + 2) >> 2, vlo, vhi),
                );
                if starts[..ns].contains(&c) || !legal(x0, s, 4 * c.0, xl) {
                    continue;
                }
                starts[ns] = c;
                ns += 1;
                let j = jfp(c.0, c.1, &mut work);
                if j < best.1 {
                    best = (c, j);
                }
            }
            // Pattern search.
            let pattern =
                |pat: &[(i32, i32)], limit: u32, best: &mut ((i32, i32), u32), work: &mut u32| {
                    for _ in 0..limit {
                        let centre = best.0;
                        let mut moved = false;
                        for d in pat {
                            let (u, v) = (centre.0 + d.0, centre.1 + d.1);
                            if !inside(u, v) {
                                continue;
                            }
                            let j = jfp(u, v, work);
                            if j < best.1 {
                                *best = ((u, v), j);
                                moved = true;
                            }
                        }
                        if !moved {
                            break;
                        }
                    }
                };
            if p.balanced {
                pattern(&HEX, 16, &mut best, &mut work);
                pattern(&DIAMOND, 8, &mut best, &mut work);
            } else {
                pattern(&DIAMOND, 16, &mut best, &mut work);
            }
            // Sub-sample refinement.
            let c = (4 * best.0 .0, 4 * best.0 .1);
            let (qlo, qhi, rlo, rhi) = (4 * ulo, 4 * uhi, 4 * vlo, 4 * vhi);
            let jsp = |q: Mv, w: &mut Work, work: &mut u32| -> u32 {
                *work += (s * s) as u32;
                w.interp.luma(&rp, x0, y0, s, q, &mut w.ib[w.icur]);
                8 * satd(src, wc, &w.ib[w.icur], s)
                    + lambda * (vbits(q.0 - pr.0) + vbits(q.1 - pr.1))
            };
            let j = jsp(c, self, &mut work);
            let mut sbest = (c, j);
            self.ibest = self.icur;
            self.icur ^= 1;
            let steps: &[i32] = if p.balanced { &[2, 1] } else { &[2] };
            for &st in steps {
                let centre = sbest.0;
                for d in SUB {
                    let q = (centre.0 + st * d.0, centre.1 + st * d.1);
                    if q.0 < qlo || q.0 > qhi || q.1 < rlo || q.1 > rhi || !legal(x0, s, q.0, xl) {
                        continue;
                    }
                    let j = jsp(q, self, &mut work);
                    if j < sbest.1 {
                        sbest = (q, j);
                        self.ibest = self.icur;
                        self.icur ^= 1;
                    }
                }
            }
            sbest.0
        };
        // Predictor index [spec r03 §9.16].
        let b0 = vbits(v.0 - mvp[0].0) + vbits(v.1 - mvp[0].1);
        let b1 = vbits(v.0 - mvp[1].0) + vbits(v.1 - mvp[1].1);
        let flag = b1 < b0;
        let mvd = if flag {
            (v.0 - mvp[1].0, v.1 - mvp[1].1)
        } else {
            (v.0 - mvp[0].0, v.1 - mvp[0].1)
        };
        let any = self.code_tb(
            p.src,
            p.rec,
            p.lev,
            wc,
            x0,
            y0,
            log2,
            true,
            p.qp,
            Pred::InterBest,
        );
        let flags = if flag { MVP1 } else { 0 } | if any { CBF_Y } else { 0 };
        p.set_units(x0, y0, s, |u| {
            *u = Unit {
                mode: 0,
                log2: log2 as u8,
                flags,
                cidx: 0,
                midx: 0,
                _pad: 0,
                mv: [v.0 as i16, v.1 as i16],
            }
        });
        let d = sse(&p.src[at..], wc, &p.rec[at..], wc, s) as u64;
        let r = if any {
            luma_halfbits(p, x0, y0, log2, 0, false)
        } else {
            0
        };
        let half = r + 4 + vhalf(mvd.0) + vhalf(mvd.1) + 1 + 1 + any as u32;
        (
            256 * d + LAMBDA2[p.qp as usize] as u64 * half as u64,
            work + 64,
        )
    }

    /// A static CTU [spec r03 §9.19, D-61]: the largest CUs, each skipped
    /// with the first zero-vector merge candidate, else AMVP (0, 0) with
    /// its residual. Luma only; the chroma pass follows.
    pub fn static_ctu(&mut self, p: &mut PicCtx<'_>, x0: usize, y0: usize) {
        let d = p.d;
        let mut cus = [(0usize, 0usize, 0u32); 64];
        let mut n = 0;
        emergency_cus(&d, x0, y0, &mut |x, y, l| {
            cus[n] = (x, y, l);
            n += 1;
        });
        for &(x, y, l) in cus.iter().take(n) {
            let s = 1usize << l;
            let (list, _) = p.lists(x, y, s);
            match list.iter().position(|&m| m == (0, 0)) {
                Some(i) => {
                    let rp = p.luma_ref();
                    self.interp.luma(&rp, x, y, s, (0, 0), &mut self.pred);
                    let wc = d.wc;
                    for r in 0..s {
                        let a = (y + r) * wc + x;
                        p.rec[a..a + s].copy_from_slice(&self.pred[r * s..r * s + s]);
                        for v in p.lev[a..a + s].iter_mut() {
                            *v = 0;
                        }
                    }
                    p.set_units(x, y, s, |u| {
                        *u = Unit {
                            log2: l as u8,
                            flags: SKIP,
                            midx: i as u8,
                            ..UNIT0
                        }
                    });
                }
                None => {
                    self.code_amvp(p, x, y, l, true);
                }
            }
        }
    }

    /// The emergency P coding of the CU at `(x0, y0)` [spec r03 §9.12,
    /// D-62]: skipped with `merge_idx = 0`.
    pub fn emergency_p_cu(&mut self, p: &mut PicCtx<'_>, x0: usize, y0: usize, log2: u32) {
        self.code_merge(p, x0, y0, log2, true);
    }

    /// The chroma of the CU at `(x0, y0)` [spec r03 §9.9, §9.18]: the
    /// intra chroma decision and coding, or the inter chroma prediction and
    /// residual; `emergency` forces `intra_chroma_pred_mode = 4` and no
    /// residual (§9.12).
    pub fn chroma_cu(
        &mut self,
        p: &mut PicCtx<'_>,
        x0: usize,
        y0: usize,
        log2: u32,
        emergency: bool,
    ) {
        let u = p.unit(x0, y0);
        let log2n = if log2 == 3 { 2 } else { log2 - 1 };
        let n = 1usize << log2n;
        let (xc, yc) = (x0 / 2, y0 / 2);
        let cw = p.d.wc / 2;
        let (ysz, csz) = (p.d.ysz(), p.d.csz());
        if u.flags & INTRA == 0 {
            // [spec r03 §9.18, D-60].
            self.chroma_intra = false;
            let mv = (u.mv[0] as i32, u.mv[1] as i32);
            let skip = u.flags & SKIP != 0;
            let mut flags = 0u8;
            for (plane, bit) in [(0usize, CBF_CB), (1, CBF_CR)] {
                let base = ysz + plane * csz;
                let rp = Plane {
                    data: &p.refp[base..base + csz],
                    w: cw,
                    h: p.d.hc / 2,
                };
                self.interp.chroma(&rp, xc, yc, n, mv, &mut self.pred2);
                let (src, rec, lev) = (
                    &p.src[base..base + csz],
                    &mut p.rec[base..base + csz],
                    &mut p.lev[base..base + csz],
                );
                if skip {
                    for r in 0..n {
                        let at = (yc + r) * cw + xc;
                        rec[at..at + n].copy_from_slice(&self.pred2[r * n..r * n + n]);
                        for l in lev[at..at + n].iter_mut() {
                            *l = 0;
                        }
                    }
                } else if self.code_tb(src, rec, lev, cw, xc, yc, log2n, false, p.qpc, Pred::Chroma)
                {
                    flags |= bit;
                }
            }
            p.set_units(x0, y0, 1 << log2, |u| {
                u.flags = (u.flags & !(CBF_CB | CBF_CR)) | flags;
            });
            return;
        }
        self.chroma_intra = true;
        let x_mode = u.mode as u32;
        let nb = Nb::new(p.d.wc, p.d.hc, p.wctb, x0, y0, p.first_ctb);
        let mut rcb: Refs = [0; 129];
        let mut rcr: Refs = [0; 129];
        gather(&p.rec[ysz..ysz + csz], cw, xc, yc, n, true, &nb, &mut rcb);
        gather(&p.rec[ysz + csz..], cw, xc, yc, n, true, &nb, &mut rcr);
        let lambda = LAMBDA[p.qp as usize];
        let mut best = (u32::MAX, 4u32);
        let cands: &[u32] = if emergency { &[4] } else { &[4, 0, 1, 2, 3] };
        // [spec r03 §11.1, D-71]: a band-edge chroma TB takes only modes 1,
        // 10 and 26.
        let r = &p.refresh;
        let restricted =
            r.edge != usize::MAX && xc + n == r.edge / 2 && y0 & 31 == 0 && y0 > 0 && !emergency;
        for &c in cands {
            let mc = chroma_mode(c, x_mode);
            if restricted && !matches!(mc, 1 | 10 | 26) {
                continue;
            }
            intra::predict(&rcb, n, mc, false, &mut self.pred2);
            let s1 = satd(&p.src[ysz + yc * cw + xc..], cw, &self.pred2, n);
            intra::predict(&rcr, n, mc, false, &mut self.pred2);
            let s2 = satd(&p.src[ysz + csz + yc * cw + xc..], cw, &self.pred2, n);
            let j = 8 * (s1 + s2) + lambda * if c == 4 { 1 } else { 3 };
            if j < best.0 {
                best = (j, c);
            }
        }
        let c = best.1;
        let mc = chroma_mode(c, x_mode);
        let mut flags = 0u8;
        for (plane, rf, bit) in [(0usize, &rcb, CBF_CB), (1, &rcr, CBF_CR)] {
            intra::predict(rf, n, mc, false, &mut self.pred2);
            let base = ysz + plane * csz;
            let (src, rec, lev) = (
                &p.src[base..base + csz],
                &mut p.rec[base..base + csz],
                &mut p.lev[base..base + csz],
            );
            if emergency {
                for r in 0..n {
                    let at = (yc + r) * cw + xc;
                    rec[at..at + n].copy_from_slice(&self.pred2[r * n..r * n + n]);
                    for l in lev[at..at + n].iter_mut() {
                        *l = 0;
                    }
                }
            } else if self.code_tb(src, rec, lev, cw, xc, yc, log2n, false, p.qpc, Pred::Chroma) {
                flags |= bit;
            }
        }
        p.set_units(x0, y0, 1 << log2, |u| {
            u.cidx = c as u8;
            u.flags = (u.flags & !(CBF_CB | CBF_CR)) | flags;
        });
    }

    /// The emergency IDR coding of the CU at `(x0, y0)` [spec r03 §9.12]:
    /// 2N×2N, luma DC, no residual.
    pub fn emergency_cu(&mut self, p: &mut PicCtx<'_>, x0: usize, y0: usize, log2: u32) {
        let s = 1usize << log2;
        let wc = p.d.wc;
        p.set_units(x0, y0, s, |u| {
            *u = Unit {
                mode: 1,
                log2: log2 as u8,
                flags: INTRA,
                cidx: 4,
                ..UNIT0
            }
        });
        let nb = Nb::new(p.d.wc, p.d.hc, p.wctb, x0, y0, p.first_ctb);
        gather(p.rec, wc, x0, y0, s, false, &nb, &mut self.refs);
        intra::predict(&self.refs, s, 1, s < 32, &mut self.pred);
        for r in 0..s {
            let at = (y0 + r) * wc + x0;
            p.rec[at..at + s].copy_from_slice(&self.pred[r * s..r * s + s]);
            for l in p.lev[at..at + s].iter_mut() {
                *l = 0;
            }
        }
    }
}

/// Half bits of a luma TB's `residual_coding` [spec r03 §9.1].
fn luma_halfbits(p: &PicCtx<'_>, x: usize, y: usize, log2n: u32, mode: u32, intra: bool) -> u32 {
    let wc = p.d.wc;
    let scan = if intra {
        scan_idx(log2n, true, mode)
    } else {
        0
    };
    let mut hb = HalfBits(0);
    write_residual(&mut hb, &p.lev[y * wc + x..], wc, log2n, true, scan);
    hb.0
}

#[inline]
fn clip1(v: i32) -> u8 {
    if v < 0 {
        0
    } else if v > 255 {
        255
    } else {
        v as u8
    }
}

#[inline]
fn clampi(v: i32, lo: i32, hi: i32) -> i32 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

/// Whether CTB `(rx, ry)` of `src` equals that of `prev` in every luma and
/// chroma sample inside the coded picture [spec r03 §3.7, D-61].
pub fn ctb_static(src: &[u8], prev: &[u8], d: &Dims, rx: usize, ry: usize) -> bool {
    let (wc, hc) = (d.wc, d.hc);
    let (x0, y0) = (32 * rx, 32 * ry);
    let (x1, y1) = ((x0 + 32).min(wc), (y0 + 32).min(hc));
    for y in y0..y1 {
        if src[y * wc + x0..y * wc + x1] != prev[y * wc + x0..y * wc + x1] {
            return false;
        }
    }
    let (cw, ysz, csz) = (wc / 2, d.ysz(), d.csz());
    for plane in 0..2 {
        let base = ysz + plane * csz;
        for y in y0 / 2..y1 / 2 {
            let a = base + y * cw;
            if src[a + x0 / 2..a + x1 / 2] != prev[a + x0 / 2..a + x1 / 2] {
                return false;
            }
        }
    }
    true
}

/// Visit the CUs of the CTU at `(x0, y0)` in z-order [spec r03 §8.3.2],
/// calling `f(x, y, log2)` for each.
pub fn for_each_cu(
    units: &[Unit],
    d: &Dims,
    x0: usize,
    y0: usize,
    f: &mut impl FnMut(usize, usize, u32),
) {
    fn walk(
        units: &[Unit],
        d: &Dims,
        x: usize,
        y: usize,
        log2: u32,
        f: &mut impl FnMut(usize, usize, u32),
    ) {
        let s = 1usize << log2;
        let inside = x + s <= d.wc && y + s <= d.hc;
        let u = units[(y >> 2) * (d.wc / 4) + (x >> 2)];
        if inside && u.log2 as u32 == log2 {
            f(x, y, log2);
            return;
        }
        let h = s / 2;
        for q in 0..4 {
            let (qx, qy) = (x + (q & 1) * h, y + (q >> 1) * h);
            if qx < d.wc && qy < d.hc {
                walk(units, d, qx, qy, log2 - 1, f);
            }
        }
    }
    walk(units, d, x0, y0, 5, f);
}

/// The CU structure of the emergency forms and of static CTUs [spec r03
/// §9.12, §9.19]: the largest blocks that fit, split only where a picture
/// edge forces it.
pub fn emergency_cus(d: &Dims, x0: usize, y0: usize, f: &mut impl FnMut(usize, usize, u32)) {
    fn walk(d: &Dims, x: usize, y: usize, log2: u32, f: &mut impl FnMut(usize, usize, u32)) {
        let s = 1usize << log2;
        if x + s <= d.wc && y + s <= d.hc {
            f(x, y, log2);
            return;
        }
        let h = s / 2;
        for q in 0..4 {
            let (qx, qy) = (x + (q & 1) * h, y + (q >> 1) * h);
            if qx < d.wc && qy < d.hc {
                walk(d, qx, qy, log2 - 1, f);
            }
        }
    }
    walk(d, x0, y0, 5, f);
}
