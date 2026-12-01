//! Analysis [spec r05 §5], in integers: the polyphase filterbank with the
//! matrixing folded to 32 terms (§5.1), frequency inversion (§5.2), the
//! MDCT folded to a DCT-IV (§5.3), the forward alias butterflies (§5.4) and
//! the band limit (§5.5). Word widths and rounding points as §4.2 states;
//! every sum is an exact `i64` accumulation, so term order is free.

use super::tables::{CAA, CL, CM, CS, CSA, DW, WIN};

/// Subband samples of one granule and channel: `sb[i][τ]`, subband i,
/// local slot τ (`i32`, the r01 subband sample × 2^14) [spec r05 §5.1].
pub type Subbands = [[i32; 18]; 32];

/// `rnd(p, s) = (p + 2^(s−1)) >> s`, round half up [spec r05 §0.3].
#[inline(always)]
pub const fn rnd(p: i64, s: u32) -> i64 {
    (p + (1i64 << (s - 1))) >> s
}

/// One slot of the polyphase analysis [spec r05 §5.1, D-12]: shift the 32
/// new conditioned samples into `x` (newest at `x[0]`) and write the 32
/// subband samples to `out`.
pub fn polyphase_slot(x: &mut [i16; 512], pcm: &[i16; 32], out: &mut [i32; 32]) {
    // 1. Shift: X[i] = X[i − 32], i = 511 down to 32.
    x.copy_within(0..480, 32);
    // 2. Insert: X[31 − j] = pc[32t + j].
    for (j, &p) in pcm.iter().enumerate() {
        x[31 - j] = p;
    }
    // 3. Yi = Σ_j Dw[k + 64j]·X[k + 64j]; Ys[k] = rnd(Yi, 5).
    let mut ys = [0i64; 64];
    for (k, y) in ys.iter_mut().enumerate() {
        let mut yi = 0i64;
        let mut j = 0;
        while j < 8 {
            yi += DW[k + 64 * j] as i64 * x[k + 64 * j] as i64;
            j += 1;
        }
        *y = rnd(yi, 5);
    }
    // 4. Fold: A[0] = Ys[16]; A[n] = Ys[16+n] + Ys[16−n] (n = 1 … 16);
    //    A[n] = Ys[16+n] − Ys[80−n] (n = 17 … 31).
    let mut a = [0i64; 32];
    a[0] = ys[16];
    for n in 1..=16 {
        a[n] = ys[16 + n] + ys[16 - n];
    }
    for n in 17..32 {
        a[n] = ys[16 + n] - ys[80 - n];
    }
    // 5. Sacc = Σ_n Cm[i][n]·A[n]; sb = rnd(Sacc, 32).
    for (o, row) in out.iter_mut().zip(CM.iter()) {
        let mut s = 0i64;
        for (c, v) in row.iter().zip(a.iter()) {
            s += *c as i64 * *v;
        }
        *o = rnd(s, 32) as i32;
    }
}

/// Frequency inversion [spec r05 §5.2]: negate odd subbands at odd slots.
pub fn invert(sb: &mut Subbands) {
    let mut i = 1;
    while i < 32 {
        let mut t = 1;
        while t < 18 {
            sb[i][t] = -sb[i][t];
            t += 2;
        }
        i += 2;
    }
}

/// The MDCT of one granule and channel [spec r05 §5.3, D-50], then alias
/// reduction (long types, §5.4) and the band limit (§5.5), into `xr`
/// (576 values, × 2^24; short granules window-major, `xr[192w + 6i + k]`).
/// `prev` is the previous granule's subbands, `cur` this granule's, both
/// after inversion; `cut_l`, `cut_s` are `cutL`, `cutS`.
pub fn mdct_granule(
    prev: &Subbands,
    cur: &Subbands,
    bt: u8,
    cut_l: usize,
    cut_s: usize,
    xr: &mut [i32; 576],
) {
    if bt != 2 {
        let w = &WIN[bt as usize & 3];
        for i in 0..32 {
            let mut zw = [0i64; 36];
            for n in 0..36 {
                let z = if n < 18 { prev[i][n] } else { cur[i][n - 18] };
                zw[n] = rnd(z as i64 * w[n] as i64, 30);
            }
            // v[m] = −zw[26−m] − zw[27+m], v[9+m] = zw[m] − zw[17−m].
            let mut v = [0i64; 18];
            for m in 0..9 {
                v[m] = -zw[26 - m] - zw[27 + m];
                v[9 + m] = zw[m] - zw[17 - m];
            }
            for k in 0..18 {
                let mut acc = 0i64;
                for m in 0..18 {
                    acc += CL[k][m] as i64 * v[m];
                }
                xr[18 * i + k] = rnd(acc, 36) as i32;
            }
        }
        // Alias reduction [spec r05 §5.4].
        for i in 1..32 {
            for j in 0..8 {
                let lo = 18 * i - 1 - j;
                let hi = 18 * i + j;
                let a = xr[lo] as i64;
                let b = xr[hi] as i64;
                xr[lo] = rnd(a * CSA[j] as i64 + b * CAA[j] as i64, 31) as i32;
                xr[hi] = rnd(b * CSA[j] as i64 - a * CAA[j] as i64, 31) as i32;
            }
        }
        // Band limit [spec r05 §5.5].
        for v in xr[cut_l.min(576)..].iter_mut() {
            *v = 0;
        }
    } else {
        let ws = &WIN[2];
        for i in 0..32 {
            for w in 0..3 {
                let mut zz = [0i64; 12];
                for (n, z) in zz.iter_mut().enumerate() {
                    let m = 6 + 6 * w + n;
                    let v = if m < 18 { prev[i][m] } else { cur[i][m - 18] };
                    *z = rnd(v as i64 * ws[n] as i64, 30);
                }
                // v[m] = −zz[8−m] − zz[9+m], v[3+m] = zz[m] − zz[5−m].
                let mut v = [0i64; 6];
                for m in 0..3 {
                    v[m] = -zz[8 - m] - zz[9 + m];
                    v[3 + m] = zz[m] - zz[5 - m];
                }
                for (k, cs) in CS.iter().enumerate() {
                    let acc: i64 = cs.iter().zip(&v).map(|(&c, &x)| c as i64 * x).sum();
                    let l = 6 * i + k;
                    // Band limit per window [spec r05 §5.5].
                    xr[192 * w + l] = if l >= cut_s { 0 } else { rnd(acc, 36) as i32 };
                }
            }
        }
    }
}
