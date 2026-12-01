//! Linear-prediction analysis, all integer [spec r01 §9]: window (§9.2),
//! scaling (§9.3), autocorrelation (§9.4), normalisation (§9.5), the
//! fixed-point Levinson–Durbin recursion (§9.6) with its division `tdiv`
//! (§5.3), and quantisation (§9.7). The residual and its limit (§9.8) are
//! in the encoder, which runs them in bounded slices (§12).

/// The largest LPC order any preset lists [spec r01 §11, §4.9].
pub const MAX_ORDER: usize = 12;

/// Q20: the coefficients' fixed point [spec r01 §9.6].
const Q: u32 = 20;
/// The coefficient precision budget `P` [spec r01 §9.7, §11].
const PRECISION_BUDGET: i32 = 14;
/// The largest prediction shift the 5-bit field takes [spec r01 §9.7].
const MAX_SHIFT: i32 = 15;
/// Bits the window values are scaled under [spec r01 §9.2].
const WINDOW_BITS: u32 = 15;
/// Bits of headroom `ys` leaves the scaled samples: `b − 6` [spec r01 §9.3].
const SCALE_KEEP: u32 = 6;
/// `r(0)`'s working range, `2^27 ≤ r(0) < 2^28` [spec r01 §9.5].
const NORM_BITS: u32 = 28;
/// The coefficient-sum guard, `Σ |a'_j| < 2^33` [spec r01 §9.6 step 4].
const SUM_LIMIT: i64 = 1 << 33;

/// `bitlen(x)`: the number of significant bits (0 for 0) [spec r01 §0.3].
pub const fn bitlen(x: u64) -> u32 {
    64 - x.leading_zeros()
}

/// `sw(v)`: the fewest bits holding `v` in two's complement [spec r01
/// §0.3].
pub const fn sw(v: i64) -> u32 {
    if v >= 0 {
        bitlen(v as u64) + 1
    } else {
        bitlen((-v - 1) as u64) + 1
    }
}

/// The window's shape for a block of `n` samples: `T = n >> 2` and the
/// scaling shift `sh` [spec r01 §9.2, D-20].
#[derive(Clone, Copy)]
pub struct Window {
    t: u32,
    n: u32,
    sh: u32,
}

impl Window {
    pub const fn new(n: u32) -> Self {
        let t = n >> 2;
        let top = (t + 1) * (t + 1);
        let bl = bitlen(top as u64);
        let sh = bl.saturating_sub(WINDOW_BITS);
        Self { t, n, sh }
    }

    /// `w'(i) = ((T + 1)^2 − (T − j)^2) >> sh`, `j = min(i, n − 1 − i, T)`.
    pub const fn at(&self, i: u32) -> u32 {
        let mut j = self.n - 1 - i;
        if i < j {
            j = i;
        }
        if self.t < j {
            j = self.t;
        }
        let a = self.t + 1;
        let b = self.t - j;
        (a * a - b * b) >> self.sh
    }
}

/// §9.3: the scale shift `ys` from the peak magnitude of `x`.
pub fn scale_shift(x: &[i32]) -> u32 {
    let peak = x.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0);
    bitlen(u64::from(peak)).saturating_sub(SCALE_KEEP)
}

/// §9.3: `y(i) = (x(i) · w'(i)) >> ys` for `i` in `range`, into `y`.
pub fn scale(x: &[i32], y: &mut [i32], w: &Window, ys: u32, from: usize, to: usize) {
    for i in from..to {
        let p = i64::from(x[i]) * i64::from(w.at(i as u32));
        y[i] = (p >> ys) as i32;
    }
}

/// §9.4: `R(k) = Σ_{i=k}^{n−1} y(i) · y(i − k)`, exact in `i64`.
pub fn autocorrelation(y: &[i32], k: usize) -> i64 {
    let mut acc = 0i64;
    for i in k..y.len() {
        acc += i64::from(y[i]) * i64::from(y[i - k]);
    }
    acc
}

/// §5.3: `tdiv(a, d)`, the quotient truncated toward zero, for
/// `0 < d < 2^28`, without a 64-bit division: a 32-bit division on each
/// 4-bit digit of `|a|`, whose partial remainder times 16 plus a digit
/// stays below 2^32 because `d < 2^28`.
pub fn tdiv(a: i64, d: u32) -> i64 {
    let m = a.unsigned_abs();
    let mut rem: u32 = 0;
    let mut q: u64 = 0;
    let mut i = 16;
    while i > 0 {
        i -= 1;
        let cur = (rem << 4) | ((m >> (4 * i)) & 15) as u32;
        // `d > 0` (§5.3); checked so that no division-by-zero panic links.
        let digit = cur.checked_div(d).unwrap_or(0);
        rem = cur - digit * d;
        q = (q << 4) | u64::from(digit);
    }
    if a < 0 {
        -(q as i64)
    } else {
        q as i64
    }
}

/// The recursion's result: Q20 coefficients of every order `1 … mv`
/// [spec r01 §9.6].
#[derive(Clone, Copy)]
pub struct Coefs {
    /// `a[i − 1][j − 1]`: coefficient `a_j` of order `i`.
    pub a: [[i64; MAX_ORDER]; MAX_ORDER],
    /// `Mv`, the last order that exists (0: none).
    pub mv: u32,
}

impl Default for Coefs {
    fn default() -> Self {
        Self {
            a: [[0; MAX_ORDER]; MAX_ORDER],
            mv: 0,
        }
    }
}

/// §9.5: normalise `R(0 … mx)` to `r` with `2^27 ≤ r(0) < 2^28`. `R(0) > 0`.
pub fn normalise(rr: &[i64], r: &mut [i64]) {
    let t = bitlen(rr[0] as u64) as i32 - NORM_BITS as i32;
    for (o, &v) in r.iter_mut().zip(rr) {
        *o = if t > 0 { v >> t } else { v << -t };
    }
}

/// §9.6: the fixed-point Levinson–Durbin recursion over `r(0 … mx)`.
pub fn levinson(r: &[i64], mx: usize) -> Coefs {
    let mut out = Coefs::default();
    let mut a = [0i64; MAX_ORDER];
    let mut err = r[0];
    for i in 1..=mx {
        // Step 1.
        let mut acc = r[i] << Q;
        for j in 1..i {
            acc -= a[j - 1] * r[i - j];
        }
        // Step 2: `0 < err < 2^28`, so it fits the 32-bit divisor.
        let kq = tdiv(acc, err as u32);
        if kq.unsigned_abs() >= 1 << Q {
            break;
        }
        // Step 3.
        let mut na = [0i64; MAX_ORDER];
        for j in 1..i {
            na[j - 1] = a[j - 1] - ((kq * a[i - j - 1] + (1 << (Q - 1))) >> Q);
        }
        na[i - 1] = kq;
        // Step 4.
        let sum: i64 = na[..i].iter().map(|v| v.abs()).sum();
        if sum >= SUM_LIMIT {
            break;
        }
        // Step 5.
        a = na;
        out.a[i - 1] = na;
        out.mv = i as u32;
        // Step 6.
        let q = (kq * kq) >> Q;
        err -= (err * q) >> Q;
        if err <= 0 {
            break;
        }
    }
    out
}

/// A quantised predictor [spec r01 §9.7].
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Quantised {
    /// `q_1 … q_m`, `q_1` the coefficient of the most recent sample.
    pub q: [i32; MAX_ORDER],
    /// The shift `s` (0 … 15).
    pub shift: u32,
    /// The written precision `p` (1 … 14).
    pub precision: u32,
}

/// §9.7: quantise order `m`'s Q20 coefficients, or `None` when the order
/// has no candidate.
pub fn quantise(a: &[i64]) -> Option<Quantised> {
    let amax = a.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0);
    if amax == 0 {
        return None;
    }
    // `s = min(15, P + 19 − bitlen(amax))`.
    let s = (PRECISION_BUDGET + Q as i32 - 1 - bitlen(amax) as i32).min(MAX_SHIFT);
    if s < 0 {
        return None;
    }
    let lim = 1i64 << (PRECISION_BUDGET - 1);
    let mut out = Quantised {
        shift: s as u32,
        ..Quantised::default()
    };
    let mut any = false;
    let mut p = 0;
    for (o, &v) in out.q.iter_mut().zip(a) {
        let qj = (((v << s) + (1 << (Q - 1))) >> Q).clamp(-lim, lim - 1);
        any |= qj != 0;
        p = p.max(sw(qj));
        *o = qj as i32;
    }
    if !any {
        return None;
    }
    out.precision = p;
    Some(out)
}
