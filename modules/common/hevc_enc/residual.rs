//! `residual_coding` [spec r03 §8.4] (H.265 7.3.8.11, 9.3.4.2.3–9.3.4.2.7,
//! 9.3.3.10–9.3.3.11), written to any [`Bins`] sink: the arithmetic
//! encoder, or the half-bit counter of the decisions.

use super::cabac::Bins;
use super::tables::{CTX_CSBF, CTX_GT1, CTX_GT2, CTX_LAST_X, CTX_LAST_Y, CTX_SIG, SIG_MAP_4X4};

/// The up-right diagonal scan of size `S` [spec r03 §8.4.1], as `(x, y)`.
const fn diag<const L: usize>(s: usize) -> [(u8, u8); L] {
    let mut out = [(0u8, 0u8); L];
    let (mut i, mut x, mut y) = (0usize, 0i32, 0i32);
    while i < s * s {
        while y >= 0 {
            if (x as usize) < s && (y as usize) < s {
                out[i] = (x as u8, y as u8);
                i += 1;
            }
            y -= 1;
            x += 1;
        }
        y = x;
        x = 0;
    }
    out
}

const DIAG2: [(u8, u8); 4] = diag::<4>(2);
const DIAG4: [(u8, u8); 16] = diag::<16>(4);
const DIAG8: [(u8, u8); 64] = diag::<64>(8);

/// Position `i` of the scan `scan_idx` of size `s` (1, 2, 4 or 8)
/// [spec r03 §8.4.1].
#[inline]
pub fn scan_pos(scan_idx: u32, s: usize, i: usize) -> (usize, usize) {
    // `s` is a power of two: the row and column are a shift and a mask.
    let sh = s.trailing_zeros();
    match scan_idx {
        1 => (i & (s - 1), i >> sh),
        2 => (i >> sh, i & (s - 1)),
        _ => {
            let p = match s {
                1 => (0, 0),
                2 => DIAG2[i],
                4 => DIAG4[i],
                _ => DIAG8[i],
            };
            (p.0 as usize, p.1 as usize)
        }
    }
}

/// `scanIdx` [spec r03 §8.4.1] for a TB of `log2n` with intra mode `m`.
pub fn scan_idx(log2n: u32, luma: bool, m: u32) -> u32 {
    if log2n == 2 || (log2n == 3 && luma) {
        if (6..=14).contains(&m) {
            2
        } else if (22..=30).contains(&m) {
            1
        } else {
            0
        }
    } else {
        0
    }
}

/// The prefix `g` of a last-position coordinate `v` [spec r03 §8.4.2].
#[inline]
fn last_prefix(v: u32) -> u32 {
    if v < 4 {
        v
    } else {
        let k = 31 - v.leading_zeros();
        if v < 3 << (k - 1) {
            2 * k
        } else {
            2 * k + 1
        }
    }
}

/// Write `coeff_abs_level_remaining = v` with Rice parameter `k`
/// [spec r03 §8.4.5].
pub fn write_remaining<B: Bins>(b: &mut B, v: u32, k: u32) {
    let pre = v >> k;
    if pre < 4 {
        b.bypass_bits((1 << pre) - 1, pre);
        b.bypass(0);
        b.bypass_bits(v & ((1 << k) - 1), k);
    } else {
        b.bypass_bits(15, 4);
        let mut a = v - (4 << k);
        let mut j = k + 1;
        loop {
            if a >= 1 << j {
                b.bypass(1);
                a -= 1 << j;
                j += 1;
            } else {
                b.bypass(0);
                b.bypass_bits(a, j);
                break;
            }
        }
    }
}

/// Write `residual_coding` for the `N × N` levels `c` (`c[y·N + x]`, at
/// least one nonzero) [spec r03 §8.4].
pub fn write_residual<B: Bins>(
    b: &mut B,
    c: &[i16],
    stride: usize,
    log2n: u32,
    luma: bool,
    scan: u32,
) {
    let s = 1usize << (log2n - 2);
    let nsb = s * s;
    let at = |x: usize, y: usize| c[y * stride + x] as i32;
    // §8.4.2: the last significant coefficient in scan order.
    let (mut last_sb, mut last_n) = (0usize, 0usize);
    'find: for i in (0..nsb).rev() {
        let (xs, ys) = scan_pos(scan, s, i);
        for k in (0..16).rev() {
            let (xn, yn) = scan_pos(scan, 4, k);
            if at(4 * xs + xn, 4 * ys + yn) != 0 {
                last_sb = i;
                last_n = k;
                break 'find;
            }
        }
    }
    let (xs, ys) = scan_pos(scan, s, last_sb);
    let (xn, yn) = scan_pos(scan, 4, last_n);
    let (mut lx, mut ly) = ((4 * xs + xn) as u32, (4 * ys + yn) as u32);
    if scan == 2 {
        core::mem::swap(&mut lx, &mut ly);
    }
    let (gx, gy) = (last_prefix(lx), last_prefix(ly));
    let cmax = 2 * log2n - 1;
    let (off, shift) = if luma {
        (3 * (log2n - 2) + ((log2n - 1) >> 2), (log2n + 1) >> 2)
    } else {
        (15, log2n - 2)
    };
    for (base, g) in [(CTX_LAST_X, gx), (CTX_LAST_Y, gy)] {
        for j in 0..g.min(cmax) {
            b.regular(base + (off + (j >> shift)) as usize, 1);
        }
        if g < cmax {
            b.regular(base + (off + (g >> shift)) as usize, 0);
        }
    }
    for (g, v) in [(gx, lx), (gy, ly)] {
        if g > 3 {
            let nb = (g >> 1) - 1;
            b.bypass_bits(v - ((2 + (g & 1)) << nb), nb);
        }
    }

    // §8.4.3: sub-blocks from `last_sb` down to 0.
    let mut csbf = [[0u8; 9]; 9];
    let mut c1 = 1u32;
    let sig_base = if luma { CTX_SIG } else { CTX_SIG + 27 };
    for i in (0..=last_sb).rev() {
        let (xs, ys) = scan_pos(scan, s, i);
        let right = if xs + 1 < s { csbf[xs + 1][ys] } else { 0 };
        let below = if ys + 1 < s { csbf[xs][ys + 1] } else { 0 };
        let mut lev = [0i32; 16];
        let mut nz = false;
        for (k, l) in lev.iter_mut().enumerate() {
            let (xn, yn) = scan_pos(scan, 4, k);
            *l = at(4 * xs + xn, 4 * ys + yn);
            nz |= *l != 0;
        }
        let mut infer_dc = false;
        let flag = if i > 0 && i < last_sb {
            let inc = (right + below).min(1) as usize + if luma { 0 } else { 2 };
            b.regular(CTX_CSBF + inc, nz as u32);
            infer_dc = true;
            nz
        } else {
            true
        };
        csbf[xs][ys] = flag as u8;
        if !flag {
            continue;
        }
        // Significance, decreasing n.
        let mut sig = [false; 16];
        let start = if i == last_sb {
            sig[last_n] = true;
            last_n
        } else {
            16
        };
        let pc = right as u32 + 2 * below as u32;
        for k in (0..start).rev() {
            if k == 0 && infer_dc {
                sig[0] = true;
                break;
            }
            let (xn, yn) = scan_pos(scan, 4, k);
            let (xc, yc) = (4 * xs + xn, 4 * ys + yn);
            let sc = sig_ctx(log2n, luma, scan, xc, yc, xs, ys, pc);
            let v = (lev[k] != 0) as u32;
            b.regular(sig_base + sc, v);
            if v == 1 {
                infer_dc = false;
                sig[k] = true;
            }
        }
        // The significant coefficients, decreasing n.
        let mut list = [0usize; 16];
        let mut cnt = 0;
        for k in (0..16).rev() {
            if sig[k] {
                list[cnt] = k;
                cnt += 1;
            }
        }
        if cnt == 0 {
            continue;
        }
        // Greater-1 context set.
        let mut ctx_set = if i == 0 || !luma { 0 } else { 2 };
        if c1 == 0 {
            ctx_set += 1;
        }
        c1 = 1;
        let gt1_base = CTX_GT1 + if luma { 0 } else { 16 };
        let mut gt1 = [false; 16];
        let mut g1pos = usize::MAX;
        for &k in list.iter().take(cnt.min(8)) {
            let v = lev[k].unsigned_abs() > 1;
            b.regular(gt1_base + (ctx_set * 4 + c1) as usize, v as u32);
            gt1[k] = v;
            if v {
                c1 = 0;
                if g1pos == usize::MAX {
                    g1pos = k;
                }
            } else if c1 > 0 && c1 < 3 {
                c1 += 1;
            }
        }
        let mut gt2 = false;
        if g1pos != usize::MAX {
            gt2 = lev[g1pos].unsigned_abs() > 2;
            b.regular(
                CTX_GT2 + ctx_set as usize + if luma { 0 } else { 4 },
                gt2 as u32,
            );
        }
        for &k in list.iter().take(cnt) {
            b.bypass((lev[k] < 0) as u32);
        }
        let mut rice = 0u32;
        for (t, &k) in list.iter().take(cnt).enumerate() {
            let a = lev[k].unsigned_abs();
            let base = 1 + gt1[k] as u32 + (k == g1pos && gt2) as u32;
            let thr = if t < 8 {
                if k == g1pos {
                    3
                } else {
                    2
                }
            } else {
                1
            };
            if base == thr {
                write_remaining(b, a - base, rice);
                if a > 3 << rice {
                    rice = (rice + 1).min(4);
                }
            }
        }
    }
}

/// `sig_coeff_flag` ctxInc before the chroma offset [spec r03 §8.4.4].
#[expect(
    clippy::too_many_arguments,
    reason = "the eight inputs are the operands of H.265 9.3.4.2.5's derivation, passed as the clause names them"
)]
#[inline]
fn sig_ctx(
    log2n: u32,
    luma: bool,
    scan: u32,
    xc: usize,
    yc: usize,
    xs: usize,
    ys: usize,
    pc: u32,
) -> usize {
    if log2n == 2 {
        return SIG_MAP_4X4[4 * yc + xc] as usize;
    }
    if xc + yc == 0 {
        return 0;
    }
    let (xp, yp) = (xc & 3, yc & 3);
    let mut s = match pc {
        0 => {
            if xp + yp == 0 {
                2
            } else if xp + yp < 3 {
                1
            } else {
                0
            }
        }
        1 => {
            if yp == 0 {
                2
            } else if yp == 1 {
                1
            } else {
                0
            }
        }
        2 => {
            if xp == 0 {
                2
            } else if xp == 1 {
                1
            } else {
                0
            }
        }
        _ => 2,
    };
    if luma && (xs, ys) != (0, 0) {
        s += 3;
    }
    if log2n == 3 {
        s += if scan == 0 { 9 } else { 15 };
    } else {
        s += if luma { 21 } else { 12 };
    }
    s
}
