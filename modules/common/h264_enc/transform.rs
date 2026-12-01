//! Transform, quantisation and their inverses [spec r01 §8], and the
//! decoder's scaling and inverse transform (H.264 8.5.9–8.5.12), which the
//! reconstruction must equal exactly [spec r01 §10].
//!
//! Blocks are `[i32; 16]` in raster order (`4·row + column`) unless a name
//! says `scan` (zig-zag order, H.264 Table 8-13).

use super::tables::{MF, NORM_ADJUST, POS_CLASS, ZIGZAG};

/// Forward core transform `W = Cf·X·Cfᵀ` [spec r01 §8.1].
pub fn forward(x: &[i32; 16]) -> [i32; 16] {
    let mut t = [0i32; 16];
    // Rows: T = X·Cfᵀ.
    for i in 0..4 {
        let r = &x[4 * i..4 * i + 4];
        let (s03, d03, s12, d12) = (r[0] + r[3], r[0] - r[3], r[1] + r[2], r[1] - r[2]);
        t[4 * i] = s03 + s12;
        t[4 * i + 1] = 2 * d03 + d12;
        t[4 * i + 2] = s03 - s12;
        t[4 * i + 3] = d03 - 2 * d12;
    }
    // Columns: W = Cf·T.
    let mut w = [0i32; 16];
    for j in 0..4 {
        let (a, b, c, d) = (t[j], t[4 + j], t[8 + j], t[12 + j]);
        let (s03, d03, s12, d12) = (a + d, a - d, b + c, b - c);
        w[j] = s03 + s12;
        w[4 + j] = 2 * d03 + d12;
        w[8 + j] = s03 - s12;
        w[12 + j] = d03 - 2 * d12;
    }
    w
}

/// The 4-point Hadamard `y = M·x` with `M` of [spec r01 §7.1].
#[inline]
fn had4(x0: i32, x1: i32, x2: i32, x3: i32) -> [i32; 4] {
    [
        x0 + x1 + x2 + x3,
        x0 + x1 - x2 - x3,
        x0 - x1 - x2 + x3,
        x0 - x1 + x2 - x3,
    ]
}

/// `M·d·M` for a 4x4 block in raster order [spec r01 §7.1, §8.3].
pub fn hadamard(d: &[i32; 16]) -> [i32; 16] {
    let mut t = [0i32; 16];
    for i in 0..4 {
        let r = had4(d[4 * i], d[4 * i + 1], d[4 * i + 2], d[4 * i + 3]);
        t[4 * i..4 * i + 4].copy_from_slice(&r);
    }
    let mut o = [0i32; 16];
    for j in 0..4 {
        let c = had4(t[j], t[4 + j], t[8 + j], t[12 + j]);
        o[j] = c[0];
        o[4 + j] = c[1];
        o[8 + j] = c[2];
        o[12 + j] = c[3];
    }
    o
}

/// `H4(d)` [spec r01 §7.1]: Σ|M·d·M|.
pub fn h4(d: &[i32; 16]) -> i32 {
    hadamard(d).iter().map(|v| v.abs()).sum()
}

/// Rounding offset `f` [spec r01 §8.2, D-37].
#[inline]
pub fn round_f(qbits: u32, intra: bool) -> i32 {
    // (1 << qbits) div 3 or div 6: constant divisors.
    if intra {
        (1i32 << qbits) / 3
    } else {
        (1i32 << qbits) / 6
    }
}

#[inline]
fn qdiv6(qp: u32) -> (u32, usize) {
    // qp ≤ 51: (qp div 6, qp mod 6) without a division by a variable.
    let q6 = (qp * 43) >> 8;
    (q6, (qp - q6 * 6) as usize)
}

/// Quantise a whole 4x4 block in raster order [spec r01 §8.2]. With
/// `skip_dc` the DC position is left 0.
pub fn quant4(w: &[i32; 16], qp: u32, intra: bool, skip_dc: bool) -> [i32; 16] {
    let (q6, m) = qdiv6(qp);
    let qbits = 15 + q6;
    let f = round_f(qbits, intra);
    let mut z = [0i32; 16];
    for k in 0..16 {
        if skip_dc && k == 0 {
            continue;
        }
        let a = (w[k].abs() * MF[m][POS_CLASS[k]] + f) >> qbits;
        z[k] = if w[k] < 0 { -a } else { a };
    }
    z
}

/// Intra 16x16 luma DC quantisation [spec r01 §8.3]: `WD` in spatial raster
/// order → `ZD` in raster order.
pub fn quant_luma_dc(wd: &[i32; 16], qp: u32) -> [i32; 16] {
    let yd = hadamard(wd);
    let (q6, m) = qdiv6(qp);
    let qbits = 15 + q6;
    let f = round_f(qbits, true);
    let mut z = [0i32; 16];
    for k in 0..16 {
        let a = (yd[k].abs() * MF[m][0] + 4 * f) >> (qbits + 2);
        z[k] = if yd[k] < 0 { -a } else { a };
    }
    z
}

/// Chroma DC quantisation [spec r01 §8.3]: `WC = [b0, b1, b2, b3]` →
/// `ZC` in the same order.
pub fn quant_chroma_dc(wc: &[i32; 4], qpc: u32, intra: bool) -> [i32; 4] {
    let yc = [
        wc[0] + wc[1] + wc[2] + wc[3],
        wc[0] - wc[1] + wc[2] - wc[3],
        wc[0] + wc[1] - wc[2] - wc[3],
        wc[0] - wc[1] - wc[2] + wc[3],
    ];
    let (q6, m) = qdiv6(qpc);
    let qbits = 15 + q6;
    let f = round_f(qbits, intra);
    let mut z = [0i32; 4];
    for k in 0..4 {
        let a = (yc[k].abs() * MF[m][0] + 2 * f) >> (qbits + 1);
        z[k] = if yc[k] < 0 { -a } else { a };
    }
    z
}

/// Scaled coefficients of a 4x4 block (H.264 8.5.12.1, flat scaling):
/// `c` in raster order. With `dc = Some(v)`, `d00 = v` (a DC-path block,
/// 8.5.12.1's Intra16x16 and chroma case).
pub fn dequant4(c: &[i32; 16], qp: u32, dc: Option<i32>) -> [i32; 16] {
    let (q6, m) = qdiv6(qp);
    let mut d = [0i32; 16];
    for k in 0..16 {
        // LevelScale4x4 = 16·v; for qP < 24 the rounding term vanishes because
        // 16·v·c is a multiple of 2^(4 − qP/6), so both branches of 8-336/8-337
        // equal c·v·2^(qP/6).
        d[k] = (c[k] * NORM_ADJUST[m][POS_CLASS[k]]) << q6;
    }
    if let Some(v) = dc {
        d[0] = v;
    }
    d
}

/// Intra 16x16 luma DC scaling (H.264 8.5.10): the 16 DC levels in raster
/// order `c` → `dcY` in raster order (block row, block column).
pub fn dequant_luma_dc(c: &[i32; 16], qp: u32) -> [i32; 16] {
    let f = hadamard(c);
    let (q6, m) = qdiv6(qp);
    let ls = 16 * NORM_ADJUST[m][0];
    let mut o = [0i32; 16];
    for k in 0..16 {
        o[k] = if q6 >= 6 {
            (f[k] * ls) << (q6 - 6)
        } else {
            (f[k] * ls + (1 << (5 - q6))) >> (6 - q6)
        };
    }
    o
}

/// Chroma DC scaling for 4:2:0 (H.264 8.5.11.2): `c = [c0, c1, c2, c3]` →
/// `dcC` in the same order.
pub fn dequant_chroma_dc(c: &[i32; 4], qpc: u32) -> [i32; 4] {
    let f = [
        c[0] + c[1] + c[2] + c[3],
        c[0] - c[1] + c[2] - c[3],
        c[0] + c[1] - c[2] - c[3],
        c[0] - c[1] - c[2] + c[3],
    ];
    let (q6, m) = qdiv6(qpc);
    let ls = 16 * NORM_ADJUST[m][0];
    let mut o = [0i32; 4];
    for k in 0..4 {
        o[k] = ((f[k] * ls) << q6) >> 5;
    }
    o
}

#[inline]
fn in16(v: i32) -> bool {
    (-32768..=32767).contains(&v)
}

/// The inverse core transform (H.264 8.5.12.2) of scaled coefficients `d`
/// (raster), with `(x + 32) >> 6`. Returns the residual and whether every
/// coefficient and intermediate stayed in the 16-bit range [spec r01 §8.5].
pub fn inverse(d: &[i32; 16]) -> ([i32; 16], bool) {
    let mut ok = d.iter().all(|&v| in16(v));
    let mut f = [0i32; 16];
    for i in 0..4 {
        let r = &d[4 * i..4 * i + 4];
        let e0 = r[0] + r[2];
        let e1 = r[0] - r[2];
        let e2 = (r[1] >> 1) - r[3];
        let e3 = r[1] + (r[3] >> 1);
        let row = [e0 + e3, e1 + e2, e1 - e2, e0 - e3];
        ok &= in16(e0) && in16(e1) && in16(e2) && in16(e3);
        ok &= row.iter().all(|&v| in16(v));
        f[4 * i..4 * i + 4].copy_from_slice(&row);
    }
    let mut r = [0i32; 16];
    for j in 0..4 {
        let (a, b, c, e) = (f[j], f[4 + j], f[8 + j], f[12 + j]);
        let g0 = a + c;
        let g1 = a - c;
        let g2 = (b >> 1) - e;
        let g3 = b + (e >> 1);
        let h = [g0 + g3, g1 + g2, g1 - g2, g0 - g3];
        ok &= in16(g0) && in16(g1) && in16(g2) && in16(g3);
        ok &= h.iter().all(|&v| in16(v));
        for i in 0..4 {
            r[4 * i + j] = (h[i] + 32) >> 6;
        }
    }
    (r, ok)
}

/// Level legalisation [spec r01 §8.5, D-40] of the first `n` levels of a
/// block in coding (scan) order, in place.
#[allow(
    clippy::needless_range_loop,
    reason = "the scan index is the coefficient's position, recorded in `nz`"
)]
pub fn legalise(scan: &mut [i32], n: usize) {
    let mut nz = [0usize; 16];
    let mut tc = 0usize;
    for k in 0..n {
        if scan[k] != 0 {
            nz[tc] = k;
            tc += 1;
        }
    }
    let mut t1 = 0usize;
    let mut i = tc;
    while i > 0 && t1 < 3 {
        i -= 1;
        if scan[nz[i]].abs() == 1 {
            t1 += 1;
        } else {
            break;
        }
    }
    let mut sl: u32 = if tc > 10 && t1 < 3 { 1 } else { 0 };
    for idx in 0..tc {
        let k = nz[tc - 1 - idx];
        if idx < t1 {
            continue;
        }
        let neg = scan[k] < 0;
        let mut a = scan[k].abs();
        let adj = if idx == t1 && t1 < 3 { 2 } else { 0 };
        let cap = if sl == 0 { 4125 } else { (15 << sl) + 4095 };
        let code = |a: i32| (if neg { 2 * a - 1 } else { 2 * a - 2 }) - adj;
        if code(a) > cap {
            // The largest a with code(a) ≤ cap, as the spec's decrement loop
            // finds it.
            a = if neg {
                (cap + adj + 1) >> 1
            } else {
                (cap + adj + 2) >> 1
            };
            while code(a) > cap {
                a -= 1;
            }
        }
        scan[k] = if neg { -a } else { a };
        if sl == 0 {
            sl = 1;
        }
        if a > (3 << (sl - 1)) && sl < 6 {
            sl += 1;
        }
    }
}

/// Raster-order levels of a scan-order block.
pub fn unscan(scan: &[i32; 16]) -> [i32; 16] {
    let mut r = [0i32; 16];
    for k in 0..16 {
        r[ZIGZAG[k]] = scan[k];
    }
    r
}

/// Scan-order levels of a raster-order block.
pub fn rescan(raster: &[i32; 16]) -> [i32; 16] {
    let mut s = [0i32; 16];
    for k in 0..16 {
        s[k] = raster[ZIGZAG[k]];
    }
    s
}

/// Finish a 4x4 block [spec r01 §8.5]: legalise its coded levels and apply
/// the 16-bit range guard, then return its residual. `scan` holds the levels
/// in scan order; with `dc = Some(v)` the block's DC is the scaled value `v`
/// from a DC path and only scan positions 1–15 are coded.
pub fn finish_block(scan: &mut [i32; 16], qp: u32, dc: Option<i32>) -> [i32; 16] {
    loop {
        if dc.is_some() {
            legalise(&mut scan[1..], 15);
        } else {
            legalise(&mut scan[..], 16);
        }
        let d = dequant4(&unscan(scan), qp, dc);
        let (r, ok) = inverse(&d);
        if ok {
            return r;
        }
        let first = if dc.is_some() { 1 } else { 0 };
        let mut best = first;
        for k in first..16 {
            if scan[k].abs() > scan[best].abs() {
                best = k;
            }
        }
        if scan[best] == 0 {
            // Only the DC-path value is out of range, which r01 does not
            // guard (§8.5: it cannot happen for 8-bit input).
            return r;
        }
        scan[best] -= scan[best].signum();
    }
}
