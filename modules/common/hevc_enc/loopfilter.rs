//! In-loop filters: deblocking [spec r03 §7.11] and sample adaptive offset
//! [spec r03 §7.12], with the SAO decision [spec r03 §9.11, D-36].

use super::colour::Dims;
use super::decide::{Unit, CBF_Y, INTRA};
use super::tables::{BETA, LAMBDA2, QPC, TC};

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
fn clip3(lo: i32, hi: i32, v: i32) -> i32 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

/// Filter one 4-line luma segment whose `q0` on line 0 is at `b`; `ac` is
/// the step across the edge and `al` along it [spec r03 §7.11]
/// (H.265 8.7.2.5.3, 8.7.2.5.6, 8.7.2.5.7).
pub fn luma_segment(s: &mut [u8], b: usize, ac: usize, al: usize, beta: i32, tc: i32) {
    let p = |s: &[u8], i: usize, k: usize| s[b + k * al - (i + 1) * ac] as i32;
    let q = |s: &[u8], i: usize, k: usize| s[b + k * al + i * ac] as i32;
    let dp0 = (p(s, 2, 0) - 2 * p(s, 1, 0) + p(s, 0, 0)).abs();
    let dp3 = (p(s, 2, 3) - 2 * p(s, 1, 3) + p(s, 0, 3)).abs();
    let dq0 = (q(s, 2, 0) - 2 * q(s, 1, 0) + q(s, 0, 0)).abs();
    let dq3 = (q(s, 2, 3) - 2 * q(s, 1, 3) + q(s, 0, 3)).abs();
    let (dpq0, dpq3) = (dp0 + dq0, dp3 + dq3);
    let (dp, dq) = (dp0 + dp3, dq0 + dq3);
    if dpq0 + dpq3 >= beta {
        return;
    }
    let dsam = |s: &[u8], k: usize, dpq: i32| {
        2 * dpq < (beta >> 2)
            && (p(s, 3, k) - p(s, 0, k)).abs() + (q(s, 0, k) - q(s, 3, k)).abs() < (beta >> 3)
            && (p(s, 0, k) - q(s, 0, k)).abs() < ((5 * tc + 1) >> 1)
    };
    let strong = dsam(s, 0, dpq0) && dsam(s, 3, dpq3);
    let side = (beta + (beta >> 1)) >> 3;
    let (dep, deq) = (dp < side, dq < side);
    for k in 0..4 {
        let at = b + k * al;
        let (p0, p1, p2, p3) = (
            s[at - ac] as i32,
            s[at - 2 * ac] as i32,
            s[at - 3 * ac] as i32,
            s[at - 4 * ac] as i32,
        );
        let (q0, q1, q2, q3) = (
            s[at] as i32,
            s[at + ac] as i32,
            s[at + 2 * ac] as i32,
            s[at + 3 * ac] as i32,
        );
        if strong {
            let t2 = 2 * tc;
            s[at - ac] = clip3(
                p0 - t2,
                p0 + t2,
                (p2 + 2 * p1 + 2 * p0 + 2 * q0 + q1 + 4) >> 3,
            ) as u8;
            s[at - 2 * ac] = clip3(p1 - t2, p1 + t2, (p2 + p1 + p0 + q0 + 2) >> 2) as u8;
            s[at - 3 * ac] =
                clip3(p2 - t2, p2 + t2, (2 * p3 + 3 * p2 + p1 + p0 + q0 + 4) >> 3) as u8;
            s[at] = clip3(
                q0 - t2,
                q0 + t2,
                (p1 + 2 * p0 + 2 * q0 + 2 * q1 + q2 + 4) >> 3,
            ) as u8;
            s[at + ac] = clip3(q1 - t2, q1 + t2, (p0 + q0 + q1 + q2 + 2) >> 2) as u8;
            s[at + 2 * ac] =
                clip3(q2 - t2, q2 + t2, (p0 + q0 + q1 + 3 * q2 + 2 * q3 + 4) >> 3) as u8;
        } else {
            let mut d = (9 * (q0 - p0) - 3 * (q1 - p1) + 8) >> 4;
            if d.abs() >= 10 * tc {
                continue;
            }
            d = clip3(-tc, tc, d);
            s[at - ac] = clip1(p0 + d);
            s[at] = clip1(q0 - d);
            let th = tc >> 1;
            if dep {
                let dp = clip3(-th, th, (((p2 + p0 + 1) >> 1) - p1 + d) >> 1);
                s[at - 2 * ac] = clip1(p1 + dp);
            }
            if deq {
                let dq = clip3(-th, th, (((q2 + q0 + 1) >> 1) - q1 - d) >> 1);
                s[at + ac] = clip1(q1 + dq);
            }
        }
    }
}

/// Filter one 4-line chroma segment [spec r03 §7.11] (H.265 8.7.2.5.5,
/// 8.7.2.5.8).
pub fn chroma_segment(s: &mut [u8], b: usize, ac: usize, al: usize, tc: i32) {
    for k in 0..4 {
        let at = b + k * al;
        let (p0, p1) = (s[at - ac] as i32, s[at - 2 * ac] as i32);
        let (q0, q1) = (s[at] as i32, s[at + ac] as i32);
        let d = clip3(-tc, tc, (((q0 - p0) << 2) + p1 - q1 + 4) >> 3);
        s[at - ac] = clip1(p0 + d);
        s[at] = clip1(q0 - d);
    }
}

/// `(β, tC luma for bS 2, tC luma for bS 1, tC chroma)` at QP `qp` with
/// offsets 0 [spec r03 §7.11].
pub fn thresholds(qp: u32) -> (i32, i32, i32, i32) {
    let q = qp as usize;
    (
        BETA[q] as i32,
        TC[(q + 2).min(53)] as i32,
        TC[q.min(53)] as i32,
        TC[(QPC[q] as usize + 2).min(53)] as i32,
    )
}

#[inline]
fn unit(units: &[Unit], d: &Dims, x: usize, y: usize) -> Unit {
    units[(y >> 2) * (d.wc / 4) + (x >> 2)]
}

/// The boundary strength of the luma edge segment starting at `(x, y)`
/// [spec r03 §7.11] (H.265 8.7.2.4): 0 where `(x, y)` is not on a CU
/// boundary (`vertical`: the CU holding `(x, y)` starts at column `x`).
#[inline]
fn bs(units: &[Unit], d: &Dims, x: usize, y: usize, vertical: bool) -> u32 {
    let q = unit(units, d, x, y);
    let s = 1usize << q.log2;
    let on = if vertical {
        x & (s - 1) == 0
    } else {
        y & (s - 1) == 0
    };
    if !on {
        return 0;
    }
    let p = if vertical {
        unit(units, d, x - 1, y)
    } else {
        unit(units, d, x, y - 1)
    };
    if (p.flags | q.flags) & INTRA != 0 {
        2
    } else if (p.flags | q.flags) & CBF_Y != 0
        || (p.mv[0] as i32 - q.mv[0] as i32).abs() >= 4
        || (p.mv[1] as i32 - q.mv[1] as i32).abs() >= 4
    {
        1
    } else {
        0
    }
}

/// Deblock the edges of one CTB row (`rows [32·r, 32·r + 32)`) of the
/// picture `pic` in place: vertical edges (`vertical`) or horizontal ones.
/// Every vertical row of the picture runs before any horizontal one
/// [spec r03 §7.11].
pub fn deblock_row(pic: &mut [u8], units: &[Unit], d: &Dims, qp: u32, row: usize, vertical: bool) {
    let (beta, tc2, tc1, tcc) = thresholds(qp);
    let (wc, hc) = (d.wc, d.hc);
    let y0 = 32 * row;
    let y1 = (y0 + 32).min(hc);
    let tc = |b: u32| if b == 2 { tc2 } else { tc1 };
    if vertical {
        for y in (y0..y1).step_by(4) {
            for x in (8..wc).step_by(8) {
                let b = bs(units, d, x, y, true);
                if b > 0 {
                    luma_segment(pic, y * wc + x, 1, wc, beta, tc(b));
                }
            }
        }
    } else {
        for y in (y0.max(8)..y1).step_by(8) {
            for x in (0..wc).step_by(4) {
                let b = bs(units, d, x, y, false);
                if b > 0 {
                    luma_segment(pic, y * wc + x, wc, 1, beta, tc(b));
                }
            }
        }
    }
    let (cw, ysz, csz) = (wc / 2, d.ysz(), d.csz());
    for plane in 0..2 {
        let c = &mut pic[ysz + plane * csz..ysz + (plane + 1) * csz];
        if vertical {
            for yc in (y0 / 2..y1 / 2).step_by(4) {
                for xc in (8..cw).step_by(8) {
                    if bs(units, d, 2 * xc, 2 * yc, true) == 2 {
                        chroma_segment(c, yc * cw + xc, 1, cw, tcc);
                    }
                }
            }
        } else {
            for yc in ((y0 / 2).max(8)..y1 / 2).step_by(8) {
                for xc in (0..cw).step_by(4) {
                    if bs(units, d, 2 * xc, 2 * yc, false) == 2 {
                        chroma_segment(c, yc * cw + xc, cw, 1, tcc);
                    }
                }
            }
        }
    }
}

// ── SAO ──────────────────────────────────────────────────────────────────

/// SAO parameters of one CTB [spec r03 §7.12]: per component the type (0
/// off, 1 band, 2 edge), the edge class or band position, and
/// `SaoOffsetVal[1..4]`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SaoCtb {
    pub ty: [u8; 3],
    pub cls: [u8; 3],
    pub off: [[i8; 4]; 3],
}

/// Edge-class neighbour offsets `(dx, dy)` of `a` and `b` [spec r03 §7.12].
const EO: [[(i32, i32); 2]; 4] = [
    [(-1, 0), (1, 0)],
    [(0, -1), (0, 1)],
    [(-1, -1), (1, 1)],
    [(1, -1), (-1, 1)],
];

/// Category by `e = 2 + sign + sign` [spec r03 §7.12].
const CAT: [usize; 5] = [1, 2, 0, 3, 4];

#[inline]
fn sign(v: i32) -> i32 {
    (v > 0) as i32 - (v < 0) as i32
}

/// The block of one component of a CTB: origin, extent, and the
/// component's size.
#[derive(Clone, Copy)]
struct Blk {
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
    pw: usize,
    ph: usize,
}

fn blk(d: &Dims, rx: usize, ry: usize, chroma: bool) -> Blk {
    let (sz, pw, ph) = if chroma {
        (16, d.wc / 2, d.hc / 2)
    } else {
        (32, d.wc, d.hc)
    };
    let (x0, y0) = (rx * sz, ry * sz);
    Blk {
        x0,
        y0,
        w: sz.min(pw - x0),
        h: sz.min(ph - y0),
        pw,
        ph,
    }
}

/// Statistics of one component of a CTB [spec r03 §9.11].
struct Stats {
    sum_b: [i32; 32],
    cnt_b: [i32; 32],
    sum_e: [[i32; 5]; 4],
    cnt_e: [[i32; 5]; 4],
}

fn stats(src: &[u8], dbk: &[u8], b: &Blk) -> Stats {
    let mut st = Stats {
        sum_b: [0; 32],
        cnt_b: [0; 32],
        sum_e: [[0; 5]; 4],
        cnt_e: [[0; 5]; 4],
    };
    for y in b.y0..b.y0 + b.h {
        for x in b.x0..b.x0 + b.w {
            let i = y * b.pw + x;
            let dv = dbk[i] as i32;
            let diff = src[i] as i32 - dv;
            let band = (dv >> 3) as usize;
            st.sum_b[band] += diff;
            st.cnt_b[band] += 1;
            for (k, nb) in EO.iter().enumerate() {
                let (ax, ay) = (x as i32 + nb[0].0, y as i32 + nb[0].1);
                let (bx, by) = (x as i32 + nb[1].0, y as i32 + nb[1].1);
                if ax < 0
                    || ay < 0
                    || bx < 0
                    || by < 0
                    || ax >= b.pw as i32
                    || bx >= b.pw as i32
                    || ay >= b.ph as i32
                    || by >= b.ph as i32
                {
                    continue;
                }
                let da = dbk[ay as usize * b.pw + ax as usize] as i32;
                let db = dbk[by as usize * b.pw + bx as usize] as i32;
                let cat = CAT[(2 + sign(dv - da) + sign(dv - db)) as usize];
                if cat != 0 {
                    st.sum_e[k][cat] += diff;
                    st.cnt_e[k][cat] += 1;
                }
            }
        }
    }
    st
}

/// The offset of one category or band and its cost [spec r03 §9.11].
fn offset_cost(s: i32, c: i32, lo: i32, hi: i32, band: bool, l2: i64) -> (i32, i64) {
    let raw = match core::num::NonZeroU32::new(2 * c as u32) {
        None => 0,
        Some(den) => {
            let m = ((2 * s.unsigned_abs() + c as u32) / den) as i32;
            clip3(lo, hi, sign(s) * m)
        }
    };
    let mut best = (0, i64::MAX);
    for v in 0..=raw.abs() {
        let o = sign(raw) * v;
        let bins = 2 * (v + 1).min(7) as i64 + if band && v > 0 { 2 } else { 0 };
        let j = 256 * (c as i64 * (o * o) as i64 - 2 * o as i64 * s as i64) + l2 * bins;
        if j < best.1 {
            best = (o, j);
        }
    }
    best
}

/// Edge costs per class and their offsets.
fn edge_costs(st: &Stats, l2: i64) -> [(i64, [i8; 4]); 4] {
    let mut out = [(0i64, [0i8; 4]); 4];
    for (k, o) in out.iter_mut().enumerate() {
        for cat in 1..5 {
            let (lo, hi) = if cat <= 2 { (0, 7) } else { (-7, 0) };
            let (off, j) = offset_cost(st.sum_e[k][cat], st.cnt_e[k][cat], lo, hi, false, l2);
            o.0 += j;
            o.1[cat - 1] = off as i8;
        }
    }
    out
}

/// The best band window: `(cost, position, offsets)`.
fn band_best(st: &Stats, l2: i64) -> (i64, u8, [i8; 4]) {
    let mut cost = [0i64; 32];
    let mut off = [0i32; 32];
    for b in 0..32 {
        let (o, j) = offset_cost(st.sum_b[b], st.cnt_b[b], -7, 7, true, l2);
        cost[b] = j;
        off[b] = o;
    }
    let mut best = (i64::MAX, 0u8, [0i8; 4]);
    for p in 0..32 {
        let j: i64 = (0..4).map(|i| cost[(p + i) & 31]).sum();
        if j < best.0 {
            best = (
                j,
                p as u8,
                [
                    off[p] as i8,
                    off[(p + 1) & 31] as i8,
                    off[(p + 2) & 31] as i8,
                    off[(p + 3) & 31] as i8,
                ],
            );
        }
    }
    best
}

/// The SAO decision of the CTB `(rx, ry)` [spec r03 §9.11, D-36] from the
/// source and the deblocked picture.
pub fn sao_decide(src: &[u8], dbk: &[u8], d: &Dims, qp: u32, rx: usize, ry: usize) -> SaoCtb {
    let l2 = LAMBDA2[qp as usize] as i64;
    let mut out = SaoCtb::default();
    // Luma.
    let bl = blk(d, rx, ry, false);
    let st = stats(src, dbk, &bl);
    let mut best = (l2, 0u8, 0u8, [0i8; 4]);
    for (k, (j, o)) in edge_costs(&st, l2).iter().enumerate() {
        let j = j + 7 * l2;
        if j < best.0 {
            best = (j, 2, k as u8, *o);
        }
    }
    let (j, p, o) = band_best(&st, l2);
    if j + 13 * l2 < best.0 {
        best = (j + 13 * l2, 1, p, o);
    }
    out.ty[0] = best.1;
    out.cls[0] = best.2;
    out.off[0] = best.3;
    // Chroma, jointly.
    let bc = blk(d, rx, ry, true);
    let (ysz, csz) = (d.ysz(), d.csz());
    let scb = stats(&src[ysz..ysz + csz], &dbk[ysz..ysz + csz], &bc);
    let scr = stats(&src[ysz + csz..], &dbk[ysz + csz..], &bc);
    let (ecb, ecr) = (edge_costs(&scb, l2), edge_costs(&scr, l2));
    let mut best = (l2, 0u8, 0u8, [[0i8; 4]; 2], [0u8; 2]);
    for k in 0..4 {
        let j = ecb[k].0 + ecr[k].0 + 7 * l2;
        if j < best.0 {
            best = (j, 2, k as u8, [ecb[k].1, ecr[k].1], [k as u8; 2]);
        }
    }
    let (jb, pb, ob) = band_best(&scb, l2);
    let (jr, pr, or) = band_best(&scr, l2);
    if jb + jr + 23 * l2 < best.0 {
        best = (jb + jr + 23 * l2, 1, 0, [ob, or], [pb, pr]);
    }
    for c in 0..2 {
        out.ty[1 + c] = best.1;
        out.cls[1 + c] = best.4[c];
        out.off[1 + c] = best.3[c];
    }
    out
}

/// Apply SAO to the CTB `(rx, ry)` [spec r03 §7.12]: read the deblocked
/// picture `dbk`, write the output picture `out`.
pub fn sao_apply(dbk: &[u8], out: &mut [u8], d: &Dims, p: &SaoCtb, rx: usize, ry: usize) {
    let (ysz, csz) = (d.ysz(), d.csz());
    for c in 0..3 {
        let (base, len) = match c {
            0 => (0, ysz),
            1 => (ysz, csz),
            _ => (ysz + csz, csz),
        };
        let b = blk(d, rx, ry, c > 0);
        let dp = &dbk[base..base + len];
        let op = &mut out[base..base + len];
        let off = p.off[c];
        for y in b.y0..b.y0 + b.h {
            for x in b.x0..b.x0 + b.w {
                let i = y * b.pw + x;
                let dv = dp[i] as i32;
                op[i] = match p.ty[c] {
                    1 => {
                        let j = ((dv >> 3) - p.cls[c] as i32) & 31;
                        if j < 4 {
                            clip1(dv + off[j as usize] as i32)
                        } else {
                            dv as u8
                        }
                    }
                    2 => {
                        let nb = EO[p.cls[c] as usize];
                        let (ax, ay) = (x as i32 + nb[0].0, y as i32 + nb[0].1);
                        let (bx, by) = (x as i32 + nb[1].0, y as i32 + nb[1].1);
                        if ax < 0
                            || ay < 0
                            || bx < 0
                            || by < 0
                            || ax >= b.pw as i32
                            || bx >= b.pw as i32
                            || ay >= b.ph as i32
                            || by >= b.ph as i32
                        {
                            dv as u8
                        } else {
                            let da = dp[ay as usize * b.pw + ax as usize] as i32;
                            let db = dp[by as usize * b.pw + bx as usize] as i32;
                            let cat = CAT[(2 + sign(dv - da) + sign(dv - db)) as usize];
                            if cat == 0 {
                                dv as u8
                            } else {
                                clip1(dv + off[cat - 1] as i32)
                            }
                        }
                    }
                    _ => dv as u8,
                };
            }
        }
    }
}
