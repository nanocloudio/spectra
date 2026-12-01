//! Inter prediction [spec r03 §7.13] (H.265 8.5, specialised to P slices,
//! one reference, 2N×2N inter CUs: release condition C-2), the motion-vector
//! bit estimates of the decision layer [spec r03 §9.16, D-58] and the P-slice
//! inter syntax [spec r03 §8.5.2, §8.5.3].

use super::cabac::Bins;
use super::tables::{CTX_MERGE_IDX, CTX_MVD_G0, CTX_MVD_G1, FC, FL};

/// A motion vector in quarter luma samples `(x, y)` [spec r03 §7.13.1].
pub type Mv = (i32, i32);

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

/// A reference plane: `w × h` samples, row stride `w`.
#[derive(Clone, Copy)]
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub w: usize,
    pub h: usize,
}

impl Plane<'_> {
    /// Copy the `bw × bh` window whose top-left is `(x, y)` (any position)
    /// into `out`, clipping coordinates to the plane [spec r03 §7.13.5].
    #[inline]
    fn window(&self, x: i32, y: i32, bw: usize, bh: usize, out: &mut [u8]) {
        let (w, h) = (self.w as i32, self.h as i32);
        if x >= 0 && y >= 0 && x + bw as i32 <= w && y + bh as i32 <= h {
            for r in 0..bh {
                let at = (y as usize + r) * self.w + x as usize;
                out[r * bw..r * bw + bw].copy_from_slice(&self.data[at..at + bw]);
            }
            return;
        }
        for r in 0..bh {
            let yy = clampi(y + r as i32, 0, h - 1) as usize * self.w;
            for c in 0..bw {
                out[r * bw + c] = self.data[yy + clampi(x + c as i32, 0, w - 1) as usize];
            }
        }
    }
}

/// Scratch for interpolation.
pub struct Interp {
    win: [u8; 39 * 39],
    tmp: [i32; 39 * 32],
}

impl Default for Interp {
    fn default() -> Self {
        Self::new()
    }
}

impl Interp {
    pub const fn new() -> Self {
        Self {
            win: [0; 39 * 39],
            tmp: [0; 39 * 32],
        }
    }

    /// Separable interpolation of an `n × n` block whose integer position
    /// is `(xi, yi)` with fractions `(fx, fy)`, `taps` of filter `f`, final
    /// samples after default weighting [spec r03 §7.13.5–§7.13.7].
    #[expect(
        clippy::too_many_arguments,
        reason = "the plane, the integer position, the size, the two fractions and the filter are each an operand of H.265 8.5.3.3.3"
    )]
    fn run<const T: usize>(
        &mut self,
        p: &Plane<'_>,
        xi: i32,
        yi: i32,
        n: usize,
        fx: usize,
        fy: usize,
        f: &[[i32; T]],
        out: &mut [u8],
    ) {
        let back = (T / 2 - 1) as i32;
        let wn = n + T - 1;
        p.window(xi - back, yi - back, wn, wn, &mut self.win);
        let win = &self.win;
        match (fx, fy) {
            (0, 0) => {
                let o = T / 2 - 1;
                for r in 0..n {
                    out[r * n..r * n + n]
                        .copy_from_slice(&win[(r + o) * wn + o..(r + o) * wn + o + n]);
                }
            }
            (_, 0) => {
                let k = &f[fx];
                let o = T / 2 - 1;
                for r in 0..n {
                    let row = &win[(r + o) * wn..(r + o) * wn + wn];
                    for c in 0..n {
                        let mut v = 0;
                        for i in 0..T {
                            v += k[i] * row[c + i] as i32;
                        }
                        out[r * n + c] = clip1((v + 32) >> 6);
                    }
                }
            }
            (0, _) => {
                let k = &f[fy];
                let o = T / 2 - 1;
                for r in 0..n {
                    for c in 0..n {
                        let mut v = 0;
                        for i in 0..T {
                            v += k[i] * win[(r + i) * wn + c + o] as i32;
                        }
                        out[r * n + c] = clip1((v + 32) >> 6);
                    }
                }
            }
            _ => {
                let kx = &f[fx];
                let ky = &f[fy];
                for r in 0..wn {
                    let row = &win[r * wn..r * wn + wn];
                    for c in 0..n {
                        let mut v = 0;
                        for i in 0..T {
                            v += kx[i] * row[c + i] as i32;
                        }
                        self.tmp[r * n + c] = v;
                    }
                }
                for r in 0..n {
                    for c in 0..n {
                        let mut v = 0;
                        for (i, k) in ky.iter().enumerate() {
                            v += k * self.tmp[(r + i) * n + c];
                        }
                        out[r * n + c] = clip1(((v >> 6) + 32) >> 6);
                    }
                }
            }
        }
    }

    /// The luma prediction of the `n × n` PB at `(xp, yp)` with vector `mv`
    /// [spec r03 §7.13.5, §7.13.7].
    pub fn luma(&mut self, p: &Plane<'_>, xp: usize, yp: usize, n: usize, mv: Mv, out: &mut [u8]) {
        let xi = xp as i32 + (mv.0 >> 2);
        let yi = yp as i32 + (mv.1 >> 2);
        self.run::<8>(
            p,
            xi,
            yi,
            n,
            (mv.0 & 3) as usize,
            (mv.1 & 3) as usize,
            &FL,
            out,
        );
    }

    /// The prediction of the `n × n` chroma PB at chroma `(xc, yc)` with the
    /// luma vector `mv` (eighths of a chroma sample) [spec r03 §7.13.6].
    pub fn chroma(
        &mut self,
        p: &Plane<'_>,
        xc: usize,
        yc: usize,
        n: usize,
        mv: Mv,
        out: &mut [u8],
    ) {
        let xi = xc as i32 + (mv.0 >> 3);
        let yi = yc as i32 + (mv.1 >> 3);
        self.run::<4>(
            p,
            xi,
            yi,
            n,
            (mv.0 & 7) as usize,
            (mv.1 & 7) as usize,
            &FC,
            out,
        );
    }
}

/// `SAD` between the source block `src` (stride `ss`, `n × n`) and the
/// reference block at integer `(x, y)`, clipped to the plane [spec r03
/// §9.16].
pub fn sad(src: &[u8], ss: usize, p: &Plane<'_>, x: i32, y: i32, n: usize) -> u32 {
    let (w, h) = (p.w as i32, p.h as i32);
    let mut s = 0u32;
    if x >= 0 && y >= 0 && x + n as i32 <= w && y + n as i32 <= h {
        for r in 0..n {
            let a = &src[r * ss..r * ss + n];
            let at = (y as usize + r) * p.w + x as usize;
            let b = &p.data[at..at + n];
            for (u, v) in a.iter().zip(b) {
                s += (*u as i32 - *v as i32).unsigned_abs();
            }
        }
        return s;
    }
    for r in 0..n {
        let yy = clampi(y + r as i32, 0, h - 1) as usize * p.w;
        for c in 0..n {
            let v = p.data[yy + clampi(x + c as i32, 0, w - 1) as usize];
            s += (src[r * ss + c] as i32 - v as i32).unsigned_abs();
        }
    }
    s
}

/// The merge candidate list of the PB at `(xp, yp)` of size `s`
/// [spec r03 §7.13.2]; `m(x, y)` is the motion of the CU covering luma
/// `(x, y)` when it is available for motion prediction (§7.13.1).
pub fn merge_list(m: impl Fn(i32, i32) -> Option<Mv>, xp: i32, yp: i32, s: i32) -> [Mv; 5] {
    let a0 = m(xp - 1, yp + s);
    let a1 = m(xp - 1, yp + s - 1);
    let b0 = m(xp + s, yp - 1);
    let b1 = m(xp + s - 1, yp - 1);
    let b2 = m(xp - 1, yp - 1);
    let same = |a: Option<Mv>, b: Option<Mv>| matches!((a, b), (Some(x), Some(y)) if x == y);
    let fa1 = a1.is_some();
    let fb1 = b1.is_some() && !same(b1, a1);
    let fb0 = b0.is_some() && !same(b0, b1);
    let fa0 = a0.is_some() && !same(a0, a1);
    let mut fb2 = b2.is_some() && !same(b2, a1) && !same(b2, b1);
    if fa1 as u32 + fb1 as u32 + fb0 as u32 + fa0 as u32 == 4 {
        fb2 = false;
    }
    let mut out = [(0, 0); 5];
    let mut n = 0;
    for (f, v) in [(fa1, a1), (fb1, b1), (fb0, b0), (fa0, a0), (fb2, b2)] {
        if f {
            if let Some(v) = v {
                out[n] = v;
                n += 1;
            }
        }
    }
    out
}

/// The AMVP list of the PB at `(xp, yp)` of size `s` [spec r03 §7.13.3].
pub fn amvp_list(m: impl Fn(i32, i32) -> Option<Mv>, xp: i32, yp: i32, s: i32) -> [Mv; 2] {
    let a0 = m(xp - 1, yp + s);
    let a1 = m(xp - 1, yp + s - 1);
    let b0 = m(xp + s, yp - 1);
    let b1 = m(xp + s - 1, yp - 1);
    let b2 = m(xp - 1, yp - 1);
    let is_scaled = a0.is_some() || a1.is_some();
    let mut mva = a0.or(a1);
    let mvb = b0.or(b1).or(b2);
    if !is_scaled && mvb.is_some() {
        mva = mvb;
    }
    let mut out = [(0, 0); 2];
    let mut n = 0;
    if let Some(a) = mva {
        out[n] = a;
        n += 1;
    }
    if let Some(b) = mvb {
        if mva != Some(b) {
            out[n] = b;
        }
    }
    out
}

/// `EG1len(a)` [spec r03 §9.16].
#[inline]
fn eg1_len(a: u32) -> u32 {
    let v = (a >> 1) + 1;
    2 * (31 - v.leading_zeros()) + 2
}

/// `vbits(d)` [spec r03 §9.16, D-58].
#[inline]
pub fn vbits(d: i32) -> u32 {
    match d.unsigned_abs() {
        0 => 1,
        1 => 3,
        a => 3 + eg1_len(a - 2),
    }
}

/// `vhalf(d)` [spec r03 §9.16, D-58].
#[inline]
pub fn vhalf(d: i32) -> u32 {
    match d.unsigned_abs() {
        0 => 1,
        1 => 4,
        a => 4 + 2 * eg1_len(a - 2),
    }
}

/// The k-th order Exp-Golomb code of `a`, bypass [spec r03 §8.4.5].
fn write_egk<B: Bins>(b: &mut B, mut a: u32, k: u32) {
    let mut j = k;
    loop {
        if a >= 1 << j {
            b.bypass(1);
            a -= 1 << j;
            j += 1;
        } else {
            b.bypass(0);
            b.bypass_bits(a, j);
            return;
        }
    }
}

/// `mvd_coding` [spec r03 §8.5.2].
pub fn write_mvd<B: Bins>(b: &mut B, d: Mv) {
    let (ax, ay) = (d.0.unsigned_abs(), d.1.unsigned_abs());
    b.regular(CTX_MVD_G0, (ax > 0) as u32);
    b.regular(CTX_MVD_G0, (ay > 0) as u32);
    if ax > 0 {
        b.regular(CTX_MVD_G1, (ax > 1) as u32);
    }
    if ay > 0 {
        b.regular(CTX_MVD_G1, (ay > 1) as u32);
    }
    for (a, v) in [(ax, d.0), (ay, d.1)] {
        if a > 0 {
            if a > 1 {
                write_egk(b, a - 2, 1);
            }
            b.bypass((v < 0) as u32);
        }
    }
}

/// `merge_idx` [spec r03 §8.5.3]: TR, `cMax = 4`, first bin context-coded.
pub fn write_merge_idx<B: Bins>(b: &mut B, i: u32) {
    for j in 0..4 {
        let bin = (i > j) as u32;
        if j == 0 {
            b.regular(CTX_MERGE_IDX, bin);
        } else {
            b.bypass(bin);
        }
        if bin == 0 {
            return;
        }
    }
}
