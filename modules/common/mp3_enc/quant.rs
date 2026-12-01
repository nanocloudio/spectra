//! Quantisation and the rate loops [spec r05 §10], and the Huffman bit
//! count with its table and region choices [spec r05 §11], in integers:
//! `x^(3/4)` and `n^(4/3)` by interpolated tables (§4.4.6), the quantiser in
//! Q16 (§10.2), the noise in units of `xr` squared and the over measure as
//! capped Q8 ratios (§10.3).

use super::psy::bitlen;
use super::tables::{LEN15, P16, Q3, Q4, QUAD_A, QUAD_B, SFB_L, T34, T43, WS};

/// `linbits` per table number [spec r05 §4.5].
pub const LINBITS: [u8; 32] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 6, 8, 10, 13, 4, 5, 6, 7, 8, 9, 11,
    13,
];

/// The rounding offset 0.4054 in Q16 [spec r05 §10.2, D-29].
const ROUND_Q16: u64 = 26568;
/// `yq + 26568 ≥ 8207·2^16` overflows: 8207 is the first magnitude beyond
/// the 13-bit `linbits` ceiling [spec r05 §10.2].
const OVERFLOW_Q16: u64 = 8207 << 16;
/// The outer loop's iteration count [spec r05 §10.6, D-33].
pub const MAX_ITER: u8 = 24;
/// The `part2_3_length` limit [spec r05 §9.4].
pub const P23_MAX: i32 = 4095;
/// `R(n, m)`'s cap, 2^32 [spec r05 §10.3].
const RATIO_CAP: u64 = 1 << 32;

/// MPEG-1 `scalefac_compress` → (slen1, slen2) [spec r05 §4.5].
pub const SLEN: [(u8, u8); 16] = [
    (0, 0),
    (0, 1),
    (0, 2),
    (0, 3),
    (3, 0),
    (1, 1),
    (1, 2),
    (1, 3),
    (2, 1),
    (2, 2),
    (2, 3),
    (3, 1),
    (3, 2),
    (3, 3),
    (4, 2),
    (4, 3),
];

/// LSF scale-factor partitions, `[table][short]` → scale factors per
/// partition [spec r05 §4.5]: table 0 long 6, 5, 5, 5, short 9, 9, 9, 9;
/// table 1 long 6, 5, 7, 3, short 9, 9, 12, 6.
pub const LSF_NR: [[[u8; 4]; 2]; 2] = [[[6, 5, 5, 5], [9, 9, 9, 9]], [[6, 5, 7, 3], [9, 9, 12, 6]]];
/// The `slen` limits of the two LSF tables [spec r05 §10.4].
const LSF_LIMIT: [[u8; 4]; 2] = [[4, 4, 3, 3], [4, 4, 3, 0]];

/// The normalisation and interpolation of §4.4.6 for `x ≥ 1`: `(t, k)` with
/// `t` the interpolated table value and `k = bitlen(x) − 1`.
#[inline(always)]
fn interp(tab: &[u32; 257], x: u32) -> (u64, u32) {
    let k = 31 - x.leading_zeros();
    let m = x << (31 - k);
    let i = ((m >> 23) & 255) as usize;
    let f = ((m >> 7) & 65535) as u64;
    let t = tab[i] as u64 + (((tab[i + 1] - tab[i]) as u64 * f) >> 16);
    (t, k)
}

/// `pw34(x) = (mq, ea)`: x^(3/4) ≈ `mq·2^(ea − 30)`, for `1 ≤ x < 2^25`
/// [spec r05 §4.4.6, D-51].
#[inline]
pub fn pw34(x: u32) -> (u32, i32) {
    let (t, k) = interp(&T34, x);
    let ea = (3 * k) / 4;
    let r = (3 * k - 4 * ea) as usize;
    (((t * Q4[r] as u64) >> 30) as u32, ea as i32)
}

/// `pw43(n) = (mp, ea)`: n^(4/3) ≈ `mp·2^(ea − 30)`, for `1 ≤ n ≤ 8206`
/// [spec r05 §4.4.6, D-46].
#[inline]
pub fn pw43(n: u32) -> (u32, i32) {
    let (t, k) = interp(&T43, n);
    let ea = (4 * k) / 3;
    let r = (4 * k - 3 * ea) as usize;
    (((t * Q3[r] as u64) >> 30) as u32, ea as i32)
}

/// The lines of one granule and channel in coding order, with the
/// quantiser set-up of [spec r05 §10.1].
pub struct Lines {
    /// `a = |x|`.
    pub a: [u32; 576],
    /// `mq` of `pw34(a)` (0 where `a = 0`).
    pub mq: [u32; 576],
    /// `E0 = 16·(ea − 48)`.
    pub e0: [i16; 576],
    /// `x < 0`.
    pub neg: [bool; 576],
    /// Start of each band index in coding order; `seg[n]` = 576.
    pub seg: [u16; 40],
    /// Band indices: 22 long, 39 short.
    pub n: usize,
    /// Band indices carrying scale factors (`nsf`): 21 long, 36 short.
    pub nsf: usize,
    /// First index of MPEG-1 scale-factor group 2: 11 long, 18 short.
    pub g2: usize,
    pub short: bool,
}

impl Default for Lines {
    fn default() -> Self {
        Self::new()
    }
}

impl Lines {
    pub const fn new() -> Self {
        Self {
            a: [0; 576],
            mq: [0; 576],
            e0: [0; 576],
            neg: [false; 576],
            seg: [0; 40],
            n: 0,
            nsf: 0,
            g2: 0,
            short: false,
        }
    }

    /// Build from `xr` (short granules window-major) [spec r05 §10.1].
    pub fn load(&mut self, xr: &[i32; 576], bt: u8, ri: usize) {
        self.short = bt == 2;
        if !self.short {
            let sfb = &SFB_L[ri];
            self.seg[..23].copy_from_slice(sfb);
            self.n = 22;
            self.nsf = 21;
            self.g2 = 11;
            for (l, &x) in xr.iter().enumerate() {
                self.line(l, x);
            }
        } else {
            let ws = &WS[ri];
            self.n = 39;
            self.nsf = 36;
            self.g2 = 18;
            let mut p = 0usize;
            let mut o = 0usize;
            for (b, &w_b) in ws.iter().enumerate() {
                let w_b = w_b as usize;
                for w in 0..3 {
                    self.seg[3 * b + w] = p as u16;
                    for j in 0..w_b {
                        self.line(p, xr[192 * w + o + j]);
                        p += 1;
                    }
                }
                o += w_b;
            }
            self.seg[39] = 576;
        }
    }

    #[inline]
    fn line(&mut self, p: usize, x: i32) {
        let a = x.unsigned_abs();
        self.a[p] = a;
        self.neg[p] = x < 0;
        if a == 0 {
            self.mq[p] = 0;
            self.e0[p] = 0;
        } else {
            let (mq, ea) = pw34(a);
            self.mq[p] = mq;
            self.e0[p] = (16 * (ea - 48)) as i16;
        }
    }
}

/// `e = gg − 210 − 2·sf[b]` [spec r05 §10.2 step 1].
#[inline(always)]
fn exponent(gg: i32, sf: u8) -> i32 {
    gg - 210 - 2 * sf as i32
}

/// Quantise at `gg` with scale factors `sf` [spec r05 §10.2, D-28, D-29].
/// `false` on overflow (then `ix` is partly written and unused).
#[expect(
    clippy::needless_range_loop,
    reason = "`b` walks the `l.n` bands, past the `l.nsf` that carry a scale factor, and `p` walks band `b`'s lines `seg[b]..seg[b + 1]` through `l.a`, `l.e0` and `ix` together"
)]
pub fn quantize(l: &Lines, gg: i32, sf: &[u8; 36], ix: &mut [i16; 576]) -> bool {
    for b in 0..l.n {
        let s = if b < l.nsf { sf[b] } else { 0 };
        let m3e = -3 * exponent(gg, s);
        for p in l.seg[b] as usize..l.seg[b + 1] as usize {
            if l.a[p] == 0 {
                ix[p] = 0;
                continue;
            }
            let e16 = l.e0[p] as i32 + m3e;
            let hi = e16 >> 4;
            let lo = (e16 & 15) as usize;
            let d = 15 - hi;
            if d <= 0 {
                return false;
            }
            let yq = if d >= 64 {
                0
            } else {
                (l.mq[p] as u64 * P16[lo] as u64) >> d
            };
            if yq + ROUND_Q16 >= OVERFLOW_Q16 {
                return false;
            }
            let q = ((yq + ROUND_Q16) >> 16) as i16;
            ix[p] = if l.neg[p] { -q } else { q };
        }
    }
    true
}

/// `R(n, m) = min(2^32, floor(256·n / m))`, an exact floor by restoring
/// division of `n·2^8` by `m`, stopping once the quotient exceeds 2^32
/// [spec r05 §10.3, D-52]. No 64-bit division routine (§4.1 rule 4).
pub fn ratio(n: u64, m: u64) -> u64 {
    let (mut q, mut r) = (0u64, 0u64);
    // The 64 bits of n, then 8 zero bits: 72 steps.
    let mut i = 72;
    while i > 0 {
        i -= 1;
        let bit = if i >= 8 { (n >> (i - 8)) & 1 } else { 0 };
        // r < m < 2^61, so the shift cannot overflow.
        r = (r << 1) | bit;
        q <<= 1;
        if r >= m {
            r -= m;
            q |= 1;
        }
        if q > RATIO_CAP {
            return RATIO_CAP;
        }
    }
    q
}

/// The over measure of a quantised granule [spec r05 §10.3].
pub struct Noise {
    pub n_over: u32,
    pub over_sum: u64,
    pub over: [bool; 36],
}

/// Noise against `xmin` at `gg`, `sf` [spec r05 §10.3, D-52].
#[expect(
    clippy::needless_range_loop,
    reason = "band `b` indexes `sf`, `xmin`, `out.over` and the `seg` bounds, and line `p` indexes `ix` and `l.a` within `seg[b]..seg[b + 1]`"
)]
pub fn noise(l: &Lines, gg: i32, sf: &[u8; 36], ix: &[i16; 576], xmin: &[u64; 39]) -> Noise {
    let mut out = Noise {
        n_over: 0,
        over_sum: 0,
        over: [false; 36],
    };
    for b in 0..l.nsf {
        let e = exponent(gg, sf[b]);
        let q4 = Q4[(e & 3) as usize] as u64;
        let eq = e >> 2;
        let mut nz = 0u64;
        for p in l.seg[b] as usize..l.seg[b + 1] as usize {
            let n = ix[p].unsigned_abs() as u32;
            let dq = if n == 0 {
                0i64
            } else {
                let (mp, ea) = pw43(n);
                let prod2 = mp as u64 * q4;
                let s = 36 - ea - eq;
                debug_assert!(s >= 1, "spec r05 §10.3: s ≥ 1");
                if s >= 64 {
                    0
                } else {
                    ((prod2 + (1u64 << (s - 1))) >> s) as i64
                }
            };
            let d = l.a[p] as i64 - dq;
            nz += (d * d) as u64;
        }
        if nz > xmin[b] {
            out.over[b] = true;
            out.n_over += 1;
            out.over_sum += ratio(nz, xmin[b]);
        }
    }
    out
}

/// A choice of `scalefac_compress` [spec r05 §10.4].
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Sfc {
    /// `scalefac_compress` as written (4 bits MPEG-1, 9 bits LSF).
    pub sfc: u16,
    /// Part-2 bits.
    pub part2: u32,
    /// Bits per scale factor by group (MPEG-1: slen1, slen2) or partition.
    pub slen: [u8; 4],
    /// Scale factors per partition (LSF); MPEG-1: 11, 10 or 18, 18.
    pub nr: [u8; 4],
}

/// `scalefac_compress` and the part-2 bits for `sf` [spec r05 §10.4, D-31,
/// D-53]. `lsf` for the LSF and MPEG-2.5 syntax.
pub fn scalefac_compress(lsf: bool, l: &Lines, sf: &[u8; 36]) -> Sfc {
    if !lsf {
        let mut m1 = 0u8;
        let mut m2 = 0u8;
        for (b, &s) in sf.iter().enumerate().take(l.nsf) {
            if b < l.g2 {
                m1 = m1.max(s);
            } else {
                m2 = m2.max(s);
            }
        }
        let (n1, n2) = if l.short {
            (18u32, 18u32)
        } else {
            (11u32, 10u32)
        };
        let mut best = Sfc::default();
        let mut best_bits = u32::MAX;
        for (i, &(s1, s2)) in SLEN.iter().enumerate() {
            if (1u32 << s1) > m1 as u32 && (1u32 << s2) > m2 as u32 {
                let bits = n1 * s1 as u32 + n2 * s2 as u32;
                if bits < best_bits {
                    best_bits = bits;
                    best = Sfc {
                        sfc: i as u16,
                        part2: bits,
                        slen: [s1, s2, 0, 0],
                        nr: [n1 as u8, n2 as u8, 0, 0],
                    };
                }
            }
        }
        return best;
    }
    let mut best = Sfc::default();
    let mut best_bits = u32::MAX;
    for t in 0..2 {
        let nr = LSF_NR[t][l.short as usize];
        let mut slen = [0u8; 4];
        let mut at = 0usize;
        let mut ok = true;
        let mut bits = 0u32;
        for p in 0..4 {
            let mut mx = 0u8;
            for &s in &sf[at..at + nr[p] as usize] {
                mx = mx.max(s);
            }
            at += nr[p] as usize;
            slen[p] = bitlen(mx as u64) as u8;
            if slen[p] > LSF_LIMIT[t][p] {
                ok = false;
            }
            bits += slen[p] as u32 * nr[p] as u32;
        }
        if ok && bits < best_bits {
            best_bits = bits;
            let s12 = slen[0] as u16 * 5 + slen[1] as u16;
            let sfc = if t == 0 {
                (s12 << 4) + ((slen[2] as u16) << 2) + slen[3] as u16
            } else {
                400 + (s12 << 2) + slen[2] as u16
            };
            best = Sfc {
                sfc,
                part2: bits,
                slen,
                nr,
            };
        }
    }
    best
}

/// The Huffman choices of a quantised granule [spec r05 §11].
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Choice {
    pub big_values: u16,
    pub table: [u8; 3],
    /// `region0_count`, `region1_count` (long blocks only).
    pub r0: u8,
    pub r1: u8,
    /// `count1table_select`.
    pub c1: u8,
    /// End of the count1 region (lines).
    pub c1end: u16,
}

/// Candidate tables for a region maximum [spec r05 §11.3, D-35]: up to
/// three, count in the second element.
fn candidates(mx: u32) -> ([u8; 3], usize) {
    match mx {
        0 => ([0, 0, 0], 1),
        1 => ([1, 0, 0], 1),
        2 => ([2, 3, 0], 2),
        3 => ([5, 6, 0], 2),
        4..=5 => ([7, 8, 9], 3),
        6..=7 => ([10, 11, 12], 3),
        8..=15 => ([13, 15, 0], 2),
        _ => {
            let mut a = 16u8;
            while a < 23 && 15 + (1u32 << LINBITS[a as usize]) - 1 < mx {
                a += 1;
            }
            let mut b = 24u8;
            while b < 31 && 15 + (1u32 << LINBITS[b as usize]) - 1 < mx {
                b += 1;
            }
            ([a, b, 0], 2)
        }
    }
}

/// Index into `CODE_TABLES` of a table number.
const fn code_index(t: u8) -> usize {
    match t {
        1 => 0,
        2 => 1,
        3 => 2,
        5 => 3,
        6 => 4,
        7 => 5,
        8 => 6,
        9 => 7,
        10 => 8,
        11 => 9,
        12 => 10,
        13 => 11,
        15 => 12,
        16..=23 => 13,
        _ => 14,
    }
}

/// Summary of a run of pairs: the code-length sum per code table (pairs
/// clamped to 15; meaningful only for tables that hold the run's maximum),
/// the count of values ≥ 15, the count of non-zero values and the maximum.
#[derive(Clone, Copy)]
struct Seg {
    len: [u32; 15],
    esc: u32,
    signs: u32,
    max: u32,
}

impl Seg {
    const ZERO: Seg = Seg {
        len: [0; 15],
        esc: 0,
        signs: 0,
        max: 0,
    };

    fn of(ix: &[i16; 576], lo: usize, hi: usize) -> Seg {
        let mut s = Seg::ZERO;
        let mut p = lo;
        while p < hi {
            let x = ix[p].unsigned_abs() as u32;
            let y = ix[p + 1].unsigned_abs() as u32;
            s.max = s.max.max(x).max(y);
            s.signs += (x != 0) as u32 + (y != 0) as u32;
            s.esc += (x >= 15) as u32 + (y >= 15) as u32;
            let row = &LEN15[(16 * x.min(15) + y.min(15)) as usize];
            for (len, &r) in s.len.iter_mut().zip(row) {
                *len += r as u32;
            }
            p += 2;
        }
        s
    }

    fn add(&mut self, o: &Seg) {
        for i in 0..15 {
            self.len[i] += o.len[i];
        }
        self.esc += o.esc;
        self.signs += o.signs;
        self.max = self.max.max(o.max);
    }

    fn sub(&self, o: &Seg) -> Seg {
        let mut r = *self;
        for i in 0..15 {
            r.len[i] -= o.len[i];
        }
        r.esc -= o.esc;
        r.signs -= o.signs;
        r
    }

    /// Cost of the run in table number `t` [spec r05 §11.1].
    fn cost(&self, t: u8) -> u32 {
        if t == 0 {
            return 0;
        }
        self.len[code_index(t)] + LINBITS[t as usize] as u32 * self.esc + self.signs
    }

    /// The region's table and cost: the cheapest candidate, the first on a
    /// tie [spec r05 §11.3].
    fn best(&self) -> (u8, u32) {
        let (c, n) = candidates(self.max);
        let mut bt = c[0];
        let mut bc = self.cost(c[0]);
        for &t in c.iter().take(n).skip(1) {
            let k = self.cost(t);
            if k < bc {
                bc = k;
                bt = t;
            }
        }
        (bt, bc)
    }
}

/// The Huffman bit count of `ix` and its choices [spec r05 §11.2–§11.4].
pub fn count_bits(ix: &[i16; 576], bt: u8, ri: usize) -> (u32, Choice) {
    let mut ch = Choice::default();
    // Partition [spec r05 §11.2, D-34].
    let mut i = 576usize;
    while i >= 2 && ix[i - 1] == 0 && ix[i - 2] == 0 {
        i -= 2;
    }
    let c1end = i;
    while i >= 4
        && ix[i - 4].unsigned_abs() <= 1
        && ix[i - 3].unsigned_abs() <= 1
        && ix[i - 2].unsigned_abs() <= 1
        && ix[i - 1].unsigned_abs() <= 1
    {
        i -= 4;
    }
    let bv2 = i;
    ch.big_values = (bv2 / 2) as u16;
    ch.c1end = c1end as u16;
    // Count1: A unless B is strictly cheaper.
    let mut ca = 0u32;
    let mut cb = 0u32;
    let mut p = bv2;
    while p < c1end {
        let v = ix[p].unsigned_abs() as u32;
        let w = ix[p + 1].unsigned_abs() as u32;
        let x = ix[p + 2].unsigned_abs() as u32;
        let y = ix[p + 3].unsigned_abs() as u32;
        let k = (8 * v + 4 * w + 2 * x + y) as usize;
        let signs = v + w + x + y;
        ca += (QUAD_A[k] >> 24) + signs;
        cb += (QUAD_B[k] >> 24) + signs;
        p += 4;
    }
    let c1bits = if cb < ca {
        ch.c1 = 1;
        cb
    } else {
        ch.c1 = 0;
        ca
    };
    // Big values [spec r05 §11.4, D-36, D-55].
    let big = if bt == 0 {
        let sfb = &SFB_L[ri];
        // Prefix sums over the 22 bands, each cut at 2·big_values.
        let mut pre = [Seg::ZERO; 23];
        let mut maxb = [0u32; 22];
        for s in 0..22 {
            let lo = (sfb[s] as usize).min(bv2);
            let hi = (sfb[s + 1] as usize).min(bv2);
            let seg = if hi > lo {
                Seg::of(ix, lo, hi)
            } else {
                Seg::ZERO
            };
            maxb[s] = seg.max;
            let mut acc = pre[s];
            acc.add(&seg);
            pre[s + 1] = acc;
        }
        // Region 2 runs from band `s` to the end: best per start.
        let mut suf_best = [(0u8, 0u32); 23];
        let mut suf_max = 0u32;
        let mut s = 22;
        while s > 0 {
            s -= 1;
            suf_max = suf_max.max(maxb[s]);
            let mut run = pre[22].sub(&pre[s]);
            run.max = suf_max;
            suf_best[s] = run.best();
        }
        let mut best_total = u32::MAX;
        let mut max0 = 0u32;
        for r0 in 0..16usize {
            max0 = max0.max(maxb[r0]);
            let mut run0 = pre[r0 + 1];
            run0.max = max0;
            let (t0, c0) = run0.best();
            let mut max1 = 0u32;
            let mut r1 = 0usize;
            while r1 < 8 && r0 + r1 + 2 <= 22 {
                max1 = max1.max(maxb[r0 + r1 + 1]);
                let mut run1 = pre[r0 + r1 + 2].sub(&pre[r0 + 1]);
                run1.max = max1;
                let (t1, c1) = run1.best();
                let (t2, c2) = suf_best[r0 + r1 + 2];
                let total = c0 + c1 + c2;
                if total < best_total {
                    best_total = total;
                    ch.r0 = r0 as u8;
                    ch.r1 = r1 as u8;
                    ch.table = [t0, t1, t2];
                }
                r1 += 1;
            }
        }
        best_total
    } else {
        let b1 = region0_end(bt, ri).min(bv2);
        let (t0, c0) = if b1 > 0 {
            Seg::of(ix, 0, b1).best()
        } else {
            (0, 0)
        };
        let (t1, c1) = if bv2 > b1 {
            Seg::of(ix, b1, bv2).best()
        } else {
            (0, 0)
        };
        ch.table = [t0, t1, 0];
        c0 + c1
    };
    (big + c1bits, ch)
}

/// The end of region 0 for window-switching blocks: `3·(wS[0] + wS[1] +
/// wS[2])` for short blocks, `sfbL[8]` for start and stop blocks
/// [spec r05 §11.4, D-55].
pub fn region0_end(bt: u8, ri: usize) -> usize {
    if bt == 2 {
        let w = &WS[ri];
        3 * (w[0] + w[1] + w[2]) as usize
    } else {
        SFB_L[ri][8] as usize
    }
}

/// One granule and channel coded: the outer loop's result.
#[derive(Clone, Copy)]
pub struct Coded {
    pub gg: u8,
    pub sfc: Sfc,
    pub bits: u32,
    pub choice: Choice,
    pub sf: [u8; 36],
    /// The budget `B` it was coded under [spec r05 §9.4, §9.6].
    pub budget: i32,
}

impl Coded {
    pub const ZERO: Coded = Coded {
        gg: 0,
        sfc: Sfc {
            sfc: 0,
            part2: 0,
            slen: [0; 4],
            nr: [0; 4],
        },
        bits: 0,
        choice: Choice {
            big_values: 0,
            table: [0; 3],
            r0: 0,
            r1: 0,
            c1: 0,
            c1end: 0,
        },
        sf: [0; 36],
        budget: 0,
    };

    pub const fn part2_3_length(&self) -> u32 {
        self.sfc.part2 + self.bits
    }
}

/// `ok(gg)` [spec r05 §10.5]: the bit count and choices when it holds;
/// `ix` receives the quantised values.
pub fn ok(
    l: &Lines,
    sf: &[u8; 36],
    hb: i32,
    gg: i32,
    bt: u8,
    ri: usize,
    ix: &mut [i16; 576],
) -> Option<(u32, Choice)> {
    if hb < 0 || !quantize(l, gg, sf, ix) {
        return None;
    }
    let (bits, ch) = count_bits(ix, bt, ri);
    if bits as i32 <= hb {
        Some((bits, ch))
    } else {
        None
    }
}

/// The scale factors' limits for amplification [spec r05 §10.4]: 15 for
/// long bands 0 … 10 and short indices 0 … 17, 7 above.
#[inline]
pub fn sf_limit(l: &Lines, b: usize) -> u8 {
    if b < l.g2 {
        15
    } else {
        7
    }
}
