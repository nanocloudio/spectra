//! Transforms, quantisation, scaling and the distortion measures
//! [spec r03 §7.8, §7.9, §9.1, §9.7, §9.8].

use super::tables::{DCT_M, DST4, LEVEL_SCALE, QS};

/// `T32[k][n]` [spec r03 §7.9]: 64 for `k = 0`, otherwise `s · M[a]` with
/// `a = ((2n + 1)·k) mod 128` folded into `[0, 32]`.
pub const T32: [[i32; 32]; 32] = {
    let mut t = [[0i32; 32]; 32];
    let mut k = 0;
    while k < 32 {
        let mut n = 0;
        while n < 32 {
            t[k][n] = if k == 0 {
                64
            } else {
                let mut a = ((2 * n + 1) * k) % 128;
                if a > 64 {
                    a = 128 - a;
                }
                if a > 32 {
                    -DCT_M[64 - a]
                } else {
                    DCT_M[a]
                }
            };
            n += 1;
        }
        k += 1;
    }
    t
};

/// The `N`-point basis `B[k][n]`, row-major (`k · N + n`): `TN[k][n] =
/// T32[k·32/N][n]`, or `D4` for intra luma 4×4 [spec r03 §7.9].
const fn basis<const L: usize>(n: usize) -> [i32; L] {
    let mut b = [0i32; L];
    let mut k = 0;
    while k < n {
        let mut j = 0;
        while j < n {
            b[k * n + j] = T32[k * (32 / n)][j];
            j += 1;
        }
        k += 1;
    }
    b
}

pub const B4: [i32; 16] = basis::<16>(4);
pub const B8: [i32; 64] = basis::<64>(8);
pub const B16: [i32; 256] = basis::<256>(16);
pub const B32: [i32; 1024] = basis::<1024>(32);
pub const D4: [i32; 16] = {
    let mut b = [0i32; 16];
    let mut i = 0;
    while i < 16 {
        b[i] = DST4[i / 4][i % 4];
        i += 1;
    }
    b
};

/// The basis of a TB: `D4` for luma 4×4 (every luma TB is intra), `TN`
/// otherwise [spec r03 §7.9].
pub fn basis_of(log2n: u32, luma: bool) -> &'static [i32] {
    match log2n {
        2 if luma => &D4,
        2 => &B4,
        3 => &B8,
        4 => &B16,
        _ => &B32,
    }
}

/// Forward transform [spec r03 §9.7, D-32] of the residual `r` (row-major,
/// `N × N`) into coefficients `c` (`c[v·N + u]`); `tmp` holds `N²`. The
/// sums are exact integers, so they are accumulated in whatever order
/// vectorises best.
pub fn forward(r: &[i32], log2n: u32, luma: bool, c: &mut [i32], tmp: &mut [i32]) {
    let n = 1usize << log2n;
    let b = basis_of(log2n, luma);
    let s1 = log2n - 1;
    let s2 = log2n + 6;
    let (r1, r2) = (1i32 << (s1 - 1), 1i32 << (s2 - 1));
    let mut bt = [0i32; 1024];
    for u in 0..n {
        for x in 0..n {
            bt[x * n + u] = b[u * n + x];
        }
    }
    // Rows: t[y][u] = Σ_x B[u][x]·r[y][x].
    for y in 0..n {
        let t = &mut tmp[y * n..y * n + n];
        t.fill(0);
        for x in 0..n {
            let rv = r[y * n + x];
            if rv == 0 {
                continue;
            }
            let row = &bt[x * n..x * n + n];
            for (tv, bv) in t.iter_mut().zip(row) {
                *tv += bv * rv;
            }
        }
        for tv in t.iter_mut() {
            *tv = (*tv + r1) >> s1;
        }
    }
    // Columns: C[v][u] = Σ_y B[v][y]·t[y][u].
    for v in 0..n {
        let out = &mut c[v * n..v * n + n];
        out.fill(0);
        for y in 0..n {
            let bv = b[v * n + y];
            let row = &tmp[y * n..y * n + n];
            for (o, tv) in out.iter_mut().zip(row) {
                *o += bv * tv;
            }
        }
        for o in out.iter_mut() {
            *o = (*o + r2) >> s2;
        }
    }
}

/// Dead-zone quantisation [spec r03 §9.8, D-33; §9.17, D-59] of `c` in
/// place at QP `q` (`QpY` or `QpC`): the offset is a third of a step for TBs
/// of intra CUs and a sixth for TBs of inter CUs. Returns whether any level
/// is nonzero.
pub fn quantise(c: &mut [i32], log2n: u32, q: u32, intra: bool) -> bool {
    let qbits = 21 + q / 6 - log2n;
    let qs = QS[(q % 6) as usize] as u32;
    let f = if intra {
        (1u32 << qbits) / 3
    } else {
        (1u32 << qbits) / 6
    };
    let mut any = false;
    for v in c.iter_mut() {
        let a = v.unsigned_abs();
        let l = ((a * qs + f) >> qbits) as i32;
        *v = if *v < 0 { -l } else { l };
        any |= l != 0;
    }
    any
}

#[inline]
fn clip16(v: i64) -> i32 {
    if v < -32768 {
        -32768
    } else if v > 32767 {
        32767
    } else {
        v as i32
    }
}

/// Scaling with the flat factor 16 [spec r03 §7.8] of `c` in place.
pub fn scale(c: &mut [i32], log2n: u32, q: u32) {
    let bd = log2n + 3;
    let m = 16 * LEVEL_SCALE[(q % 6) as usize] as i64;
    let sh = q / 6;
    let rnd = 1i64 << (bd - 1);
    for v in c.iter_mut() {
        if *v != 0 {
            *v = clip16(((((*v as i64) * m) << sh) + rnd) >> bd);
        }
    }
}

/// Inverse transform [spec r03 §7.9] of the scaled coefficients `d`
/// (`d[v·N + u]`) into the residual `res` (row-major); `tmp` holds `N²`.
pub fn inverse(d: &[i32], log2n: u32, luma: bool, res: &mut [i32], tmp: &mut [i32]) {
    let n = 1usize << log2n;
    let b = basis_of(log2n, luma);
    // The bounding box of the nonzero coefficients: zero rows and columns
    // add nothing to either stage.
    let (mut mv, mut mu) = (0usize, 0usize);
    for v in 0..n {
        for u in 0..n {
            if d[v * n + u] != 0 {
                mv = mv.max(v + 1);
                mu = mu.max(u + 1);
            }
        }
    }
    // Columns: e[y][u] = Σ_v B[v][y]·d[v][u]; g = clip16((e + 64) >> 7).
    for y in 0..n {
        let e = &mut tmp[y * n..y * n + mu];
        e.fill(0);
        for v in 0..mv {
            let bv = b[v * n + y];
            if bv == 0 {
                continue;
            }
            for (ev, dv) in e.iter_mut().zip(&d[v * n..v * n + mu]) {
                *ev += bv * dv;
            }
        }
        for ev in e.iter_mut() {
            *ev = clip16(((*ev + 64) >> 7) as i64);
        }
    }
    // Rows: h[y][x] = Σ_u B[u][x]·g[y][u]; res = (h + 2048) >> 12.
    for y in 0..n {
        let h = &mut res[y * n..y * n + n];
        h.fill(0);
        for u in 0..mu {
            let g = tmp[y * n + u];
            if g == 0 {
                continue;
            }
            for (hv, bv) in h.iter_mut().zip(&b[u * n..u * n + n]) {
                *hv += bv * g;
            }
        }
        for hv in h.iter_mut() {
            *hv = (*hv + 2048) >> 12;
        }
    }
}

/// `H4` of a 4×4 difference block (row-major): `Σ |Hd·d·Hd|` [spec r03
/// §9.1].
#[inline]
pub fn h4(d: &[i32; 16]) -> u32 {
    let mut m = [0i32; 16];
    for i in 0..4 {
        let (a, b, c, e) = (d[4 * i], d[4 * i + 1], d[4 * i + 2], d[4 * i + 3]);
        let (s0, s1, d0, d1) = (a + b, c + e, a - b, c - e);
        m[4 * i] = s0 + s1;
        m[4 * i + 1] = s0 - s1;
        m[4 * i + 2] = d0 + d1;
        m[4 * i + 3] = d0 - d1;
    }
    let mut sum = 0u32;
    for j in 0..4 {
        let (a, b, c, e) = (m[j], m[4 + j], m[8 + j], m[12 + j]);
        let (s0, s1, d0, d1) = (a + b, c + e, a - b, c - e);
        sum += (s0 + s1).unsigned_abs()
            + (s0 - s1).unsigned_abs()
            + (d0 + d1).unsigned_abs()
            + (d0 - d1).unsigned_abs();
    }
    sum
}

/// `SATD` of `src − pred` over an `n × n` block [spec r03 §9.1]: `src` at
/// `stride`, `pred` packed `n × n`.
///
/// Computed as the vertical 4-point Hadamard of each 4-row strip, then the
/// horizontal one, whose last butterfly's absolute sum is folded with
/// `|a + b| + |a − b| = 2·max(|a|, |b|)` (exact); the rows of the two
/// butterfly stages are those of `Hd`, so the sum is `Σ H4` exactly.
pub fn satd(src: &[u8], stride: usize, pred: &[u8], n: usize) -> u32 {
    let mut total = 0u32;
    let (mut a0, mut a1, mut a2, mut a3) = ([0i32; 32], [0i32; 32], [0i32; 32], [0i32; 32]);
    let mut by = 0;
    while by < n {
        let s0 = &src[by * stride..][..n];
        let s1 = &src[(by + 1) * stride..][..n];
        let s2 = &src[(by + 2) * stride..][..n];
        let s3 = &src[(by + 3) * stride..][..n];
        let p0 = &pred[by * n..][..n];
        let p1 = &pred[(by + 1) * n..][..n];
        let p2 = &pred[(by + 2) * n..][..n];
        let p3 = &pred[(by + 3) * n..][..n];
        let (v0, v1, v2, v3) = (&mut a0[..n], &mut a1[..n], &mut a2[..n], &mut a3[..n]);
        for c in 0..n {
            let d0 = s0[c] as i32 - p0[c] as i32;
            let d1 = s1[c] as i32 - p1[c] as i32;
            let d2 = s2[c] as i32 - p2[c] as i32;
            let d3 = s3[c] as i32 - p3[c] as i32;
            let (a, b, e, f) = (d0 + d1, d2 + d3, d0 - d1, d2 - d3);
            v0[c] = a + b;
            v1[c] = a - b;
            v2[c] = e + f;
            v3[c] = e - f;
        }
        for row in [&*v0, &*v1, &*v2, &*v3] {
            for g in row.chunks_exact(4) {
                let (sa, sb) = (g[0] + g[1], g[2] + g[3]);
                let (da, db) = (g[0] - g[1], g[2] - g[3]);
                total += 2
                    * (sa.unsigned_abs().max(sb.unsigned_abs())
                        + da.unsigned_abs().max(db.unsigned_abs()));
            }
        }
        by += 4;
    }
    total
}

/// `SSE` between `a` (at `sa`) and `b` (at `sb`) over `n × n` [spec r03
/// §9.1].
pub fn sse(a: &[u8], sa: usize, b: &[u8], sb: usize, n: usize) -> u32 {
    let mut s = 0u32;
    for y in 0..n {
        let ra = &a[y * sa..y * sa + n];
        let rb = &b[y * sb..y * sb + n];
        for x in 0..n {
            let d = ra[x] as i32 - rb[x] as i32;
            s += (d * d) as u32;
        }
    }
    s
}
