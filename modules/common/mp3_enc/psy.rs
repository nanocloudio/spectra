//! The psychoacoustic model [spec r05 §7], the stereo decision and
//! transform [spec r05 §8] and the perceptual-entropy estimate
//! [spec r05 §9.2], all in integers (`u64` energies in units of `xr`
//! squared, Q32 fractions by [`mulq32`]).

use super::analysis::rnd;
use super::tables::{AD_L, AD_S, ATH_L, ATH_S, AU_L, AU_S, SFB_L, WS};

/// `RNQ` = nearest integer to 10^−0.6·2^32 (−6 dB) [spec r05 §4.4.5].
pub const RNQ: u32 = 1_078_847_007;
/// `RTQ` = nearest integer to 10^−1.8·2^32 (−18 dB) [spec r05 §4.4.5].
pub const RTQ: u32 = 68_070_644;
/// `RS31` = nearest integer to 2^30.5, the M/S factor √½ in Q31
/// [spec r05 §4.4.5].
pub const RS31: i64 = 1_518_500_250;

/// `mulq32(a, f) = floor(a·f / 2^32)` with two 32×32→64 products
/// [spec r05 §0.3].
#[inline(always)]
pub const fn mulq32(a: u64, f: u32) -> u64 {
    (a >> 32) * f as u64 + (((a & 0xFFFF_FFFF) * f as u64) >> 32)
}

/// `bitlen(x)`: significant bits, 0 for 0 [spec r05 §0.3].
#[inline(always)]
pub const fn bitlen(x: u64) -> u32 {
    64 - x.leading_zeros()
}

/// Per-channel model state [spec r05 §7.3].
#[derive(Clone, Copy)]
pub struct PsyState {
    pub tprev: [u64; 22],
    pub have_prev: bool,
}

impl Default for PsyState {
    fn default() -> Self {
        Self::new()
    }
}

impl PsyState {
    pub const fn new() -> Self {
        Self {
            tprev: [0; 22],
            have_prev: false,
        }
    }
}

/// `oS[b]`, the start of short band b in a window [spec r05 §4.5].
pub fn short_starts(ri: usize) -> [usize; 14] {
    let mut o = [0usize; 14];
    for b in 0..13 {
        o[b + 1] = o[b] + WS[ri][b] as usize;
    }
    o
}

/// `e = Σ x²` and `pmax = max x²` of a band [spec r05 §7.1].
#[inline]
fn energy(x: &[i32]) -> (u64, u64) {
    let mut e = 0u64;
    let mut pmax = 0u64;
    for &v in x {
        let a = v.unsigned_abs() as u64;
        let p = a * a;
        e += p;
        if p > pmax {
            pmax = p;
        }
    }
    (e, pmax)
}

/// The masking energy `s` of a band [spec r05 §7.1, D-18]:
/// `mulq32(e, RNQ) − mulq32(nb·pmax − e, KB(nb))`, or 0 if negative, with
/// `KB(nb) = floor((RNQ − RTQ)/(nb − 1))` (a 32-bit division, §4.1 rule 4).
fn masking(x: &[i32]) -> u64 {
    let (e, pmax) = energy(x);
    let nb = x.len() as u32;
    let kb = (RNQ - RTQ) / super::nz(nb - 1);
    let a = mulq32(e, RNQ);
    let b = mulq32(nb as u64 * pmax - e, kb);
    a.saturating_sub(b)
}

/// Two-pass spreading of `s` into `t` [spec r05 §7.2, D-19].
fn spread(s: &[u64], au: &[u32], ad: &[u32], t: &mut [u64]) {
    let n = s.len();
    let mut u = [0u64; 22];
    let mut w = [0u64; 22];
    u[0] = s[0];
    for b in 1..n {
        u[b] = s[b] + mulq32(u[b - 1], au[b]);
    }
    w[n - 1] = 0;
    let mut b = n - 1;
    while b > 0 {
        b -= 1;
        w[b] = mulq32(s[b + 1] + w[b + 1], ad[b]);
    }
    for b in 0..n {
        t[b] = u[b] + w[b];
    }
}

/// The allowed noise `xmin` of one granule and channel, from the L/R `xr`
/// after §5.5 [spec r05 §7]. Long types fill `xmin[0 … 21]`; short fills
/// `xmin[3b + w]`, 0 … 38. `ri` is the rate index of the tables.
pub fn allowed_noise(xr: &[i32; 576], bt: u8, ri: usize, st: &mut PsyState, xmin: &mut [u64; 39]) {
    if bt != 2 {
        let sfb = &SFB_L[ri];
        let mut s = [0u64; 22];
        for (b, sb) in s.iter_mut().enumerate() {
            *sb = masking(&xr[sfb[b] as usize..sfb[b + 1] as usize]);
        }
        let mut t = [0u64; 22];
        spread(&s, &AU_L[ri], &AD_L[ri], &mut t);
        // Pre-echo limit [spec r05 §7.3, D-20].
        if st.have_prev {
            for (tb, &prev) in t.iter_mut().zip(&st.tprev) {
                let lim = 2 * prev;
                if lim < *tb {
                    *tb = lim;
                }
            }
        }
        st.tprev = t;
        st.have_prev = true;
        // Threshold in quiet [spec r05 §7.4, D-21].
        let ath = &ATH_L[ri];
        for b in 0..22 {
            xmin[b] = ath[b].max(t[b]);
        }
    } else {
        st.have_prev = false;
        let o = short_starts(ri);
        let ath = &ATH_S[ri];
        for w in 0..3 {
            let win = &xr[192 * w..192 * w + 192];
            let mut s = [0u64; 13];
            for (b, sb) in s.iter_mut().enumerate() {
                *sb = masking(&win[o[b]..o[b + 1]]);
            }
            let mut t = [0u64; 13];
            spread(&s, &AU_S[ri], &AD_S[ri], &mut t);
            for b in 0..13 {
                xmin[3 * b + w] = ath[b].max(t[b]);
            }
        }
    }
}

/// `(rnd((x + y)·RS31, 31), rnd((x − y)·RS31, 31))` [spec r05 §8.1, §8.2].
#[inline(always)]
fn ms(x: i32, y: i32) -> (i64, i64) {
    let (x, y) = (x as i64, y as i64);
    (rnd((x + y) * RS31, 31), rnd((x - y) * RS31, 31))
}

/// The M/S decision of one frame [spec r05 §8.1, D-22]: the L/R `xr` of its
/// `ngr` granules.
pub fn choose_ms(xr: &[[[i32; 576]; 2]; 2], ngr: usize) -> bool {
    let (mut el, mut er, mut em, mut es) = (0u64, 0u64, 0u64, 0u64);
    for g in xr.iter().take(ngr) {
        for (&x, &y) in g[0].iter().zip(g[1].iter()) {
            let (m, s) = ms(x, y);
            let (ax, ay) = (x.unsigned_abs() as u64, y.unsigned_abs() as u64);
            el += ax * ax;
            er += ay * ay;
            let (am, as_) = (m.unsigned_abs(), s.unsigned_abs());
            em += am * am;
            es += as_ * as_;
        }
    }
    let top = el.max(er).max(em).max(es);
    let k = bitlen(top).saturating_sub(31);
    let (el, er, em, es) = (el >> k, er >> k, em >> k, es >> k);
    let (lmin, lmax) = if el < er { (el, er) } else { (er, el) };
    let (mmin, mmax) = if em < es { (em, es) } else { (es, em) };
    2 * mmin * lmax < lmin * mmax
}

/// The M/S transform of one granule [spec r05 §8.2, D-23]: `xr` to M/S and
/// both channels' `xmin` to the smaller of the two (`n` band indices).
pub fn to_ms(xr: &mut [[i32; 576]; 2], xmin: &mut [[u64; 39]; 2], n: usize) {
    let [l0, l1] = xr;
    for (a, b) in l0.iter_mut().zip(l1.iter_mut()) {
        let (m, s) = ms(*a, *b);
        *a = m as i32;
        *b = s as i32;
    }
    let [x0, x1] = xmin;
    for (a, b) in x0.iter_mut().zip(x1.iter_mut()).take(n) {
        let m = (*a).min(*b);
        *a = m;
        *b = m;
    }
}

/// `L2` of a band [spec r05 §9.2, D-24]: 0 if `e ≤ xmin`, else
/// `floor(log2(e/xmin)) + 1` by bit lengths, without division.
#[inline]
fn l2(e: u64, xmin: u64) -> u32 {
    if e <= xmin {
        return 0;
    }
    let mut j = bitlen(e) - bitlen(xmin);
    if (xmin << j) > e {
        j -= 1;
    }
    j + 1
}

/// `pe[c]` of one granule and coded channel [spec r05 §9.2, D-24].
pub fn pe(xr: &[i32; 576], xmin: &[u64; 39], bt: u8, ri: usize) -> u32 {
    let mut sum = 0u32;
    if bt != 2 {
        let sfb = &SFB_L[ri];
        for b in 0..22 {
            let band = &xr[sfb[b] as usize..sfb[b + 1] as usize];
            let (e, _) = energy(band);
            sum += band.len() as u32 * l2(e, xmin[b]);
        }
    } else {
        let o = short_starts(ri);
        for b in 0..13 {
            for w in 0..3 {
                let band = &xr[192 * w + o[b]..192 * w + o[b + 1]];
                let (e, _) = energy(band);
                sum += band.len() as u32 * l2(e, xmin[3 * b + w]);
            }
        }
    }
    sum >> 1
}
