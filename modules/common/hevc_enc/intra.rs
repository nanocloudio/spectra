//! Intra prediction [spec r03 §7.1, §7.3–§7.7] (H.265 6.4.1, 8.4.4.2).

use super::tables::{ANGLE, INV_ANGLE, ZSCAN};

/// Reference samples of a TB of size `N` in the linear order of §7.3:
/// `ref[0 … 2N−1]` the left column bottom-up, `ref[2N]` the corner,
/// `ref[2N+1 …]` the row above left to right; `4N + 1` used.
pub type Refs = [u8; 129];

/// Z-scan availability [spec r03 §7.1] for the block whose top-left luma
/// sample has order key `zcur`, inside the slice whose first CTU has order
/// key `zmin` (a neighbour of an earlier slice is unavailable).
#[derive(Clone, Copy, Debug)]
pub struct Nb {
    pub wc: i32,
    pub hc: i32,
    pub wctb: i32,
    pub zcur: u32,
    pub zmin: u32,
}

/// The order key `Z(x, y)` of the 4×4 unit holding luma sample `(x, y)`
/// [spec r03 §7.1].
#[inline]
pub fn zkey(wctb: i32, x: i32, y: i32) -> u32 {
    let ctb = ((y >> 5) * wctb + (x >> 5)) as u32;
    (ctb << 6) | ZSCAN[(((y & 31) >> 2) * 8 + ((x & 31) >> 2)) as usize] as u32
}

impl Nb {
    /// Availability around `(xc, yc)` in the slice starting at CTU
    /// `first_ctb` (0 with one slice per picture).
    pub fn new(wc: usize, hc: usize, wctb: usize, xc: usize, yc: usize, first_ctb: usize) -> Self {
        let wctb = wctb as i32;
        Self {
            wc: wc as i32,
            hc: hc as i32,
            wctb,
            zcur: zkey(wctb, xc as i32, yc as i32),
            zmin: (first_ctb as u32) << 6,
        }
    }

    /// Whether luma location `(x, y)` is available.
    #[inline]
    pub fn avail(&self, x: i32, y: i32) -> bool {
        if x < 0 || y < 0 || x >= self.wc || y >= self.hc {
            return false;
        }
        let z = zkey(self.wctb, x, y);
        z < self.zcur && z >= self.zmin
    }
}

/// Gather and substitute the references of the `n × n` TB at component
/// position `(x0, y0)` of `plane` (row stride `stride`) [spec r03 §7.3].
/// `chroma` maps a component location `(x, y)` to luma `(2x, 2y)` for the
/// availability test.
#[expect(
    clippy::too_many_arguments,
    reason = "the plane, the TB's position and size, the component and the availability context are each an operand of H.265 8.4.4.2.2"
)]
pub fn gather(
    plane: &[u8],
    stride: usize,
    x0: usize,
    y0: usize,
    n: usize,
    chroma: bool,
    nb: &Nb,
    out: &mut Refs,
) {
    let sh = chroma as i32;
    let (x0, y0, n2) = (x0 as i32, y0 as i32, 2 * n as i32);
    let mut av = [false; 129];
    let mut any = false;
    let total = (2 * n2 + 1) as usize;
    for (i, a) in av.iter_mut().enumerate().take(total) {
        let i = i as i32;
        let (x, y) = if i < n2 {
            (x0 - 1, y0 + n2 - 1 - i)
        } else if i == n2 {
            (x0 - 1, y0 - 1)
        } else {
            (x0 + i - n2 - 1, y0 - 1)
        };
        if nb.avail(x << sh, y << sh) {
            *a = true;
            any = true;
            out[i as usize] = plane[y as usize * stride + x as usize];
        }
    }
    if !any {
        for v in out.iter_mut().take(total) {
            *v = 128;
        }
        return;
    }
    if !av[0] {
        let mut j = 1;
        while !av[j] {
            j += 1;
        }
        out[0] = out[j];
    }
    for i in 1..total {
        if !av[i] {
            out[i] = out[i - 1];
        }
    }
}

/// Whether luma mode `m` at size `n` uses the filtered references
/// [spec r03 §7.4] (H.265 Table 8-3).
#[inline]
pub fn luma_filtered(m: u32, n: usize) -> bool {
    if m == 1 || n == 4 {
        return false;
    }
    let d = (m as i32 - 26).abs().min((m as i32 - 10).abs());
    let thr = match n {
        8 => 7,
        16 => 1,
        _ => 0,
    };
    d > thr
}

/// The filtered references [spec r03 §7.4]: strong (bilinear) smoothing
/// for `N = 32` when its flatness test holds (`strong` enabled), else the
/// [1 2 1] filter.
pub fn filter(r: &Refs, n: usize, strong: bool, f: &mut Refs) {
    let n4 = 4 * n;
    if strong && n == 32 {
        let (c, bl, tr) = (r[64] as i32, r[0] as i32, r[128] as i32);
        if (c + tr - 2 * r[96] as i32).abs() < 8 && (c + bl - 2 * r[32] as i32).abs() < 8 {
            for y in 0..63 {
                f[63 - y] = (((63 - y as i32) * c + (y as i32 + 1) * bl + 32) >> 6) as u8;
            }
            for x in 0..63 {
                f[65 + x] = (((63 - x as i32) * c + (x as i32 + 1) * tr + 32) >> 6) as u8;
            }
            f[0] = bl as u8;
            f[64] = c as u8;
            f[128] = tr as u8;
            return;
        }
    }
    f[0] = r[0];
    f[n4] = r[n4];
    for i in 1..n4 {
        f[i] = ((r[i - 1] as u32 + 2 * r[i] as u32 + r[i + 1] as u32 + 2) >> 2) as u8;
    }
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

/// Predict the `n × n` block for mode `m` from references `f` into `pred`
/// (row-major) [spec r03 §7.5–§7.7]. `edge` enables the luma boundary
/// filters (DC, modes 10 and 26), which apply to luma with `N < 32`.
pub fn predict(f: &Refs, n: usize, m: u32, edge: bool, pred: &mut [u8]) {
    if predict_lines(f, n, m, edge, pred) {
        transpose(pred, n);
    }
}

/// Transpose an `n × n` block in place.
pub fn transpose(b: &mut [u8], n: usize) {
    for y in 0..n {
        for x in y + 1..n {
            b.swap(y * n + x, x * n + y);
        }
    }
}

/// [`predict`] in line order: for the horizontal angular modes (2…17) the
/// block is left transposed (line `i` holds column `i`) and the function
/// returns `true`. SATD is invariant under transposing both operands, so the
/// mode decision measures it against a transposed source.
pub fn predict_lines(f: &Refs, n: usize, m: u32, edge: bool, pred: &mut [u8]) -> bool {
    let n2 = 2 * n;
    let l = |y: usize| f[n2 - 1 - y] as i32;
    let t = |x: usize| f[n2 + 1 + x] as i32;
    let k = n.trailing_zeros();
    match m {
        0 => {
            let (tn, ln) = (t(n), l(n));
            for y in 0..n {
                let ly = l(y);
                for x in 0..n {
                    let v = (n - 1 - x) as i32 * ly
                        + (x + 1) as i32 * tn
                        + (n - 1 - y) as i32 * t(x)
                        + (y + 1) as i32 * ln
                        + n as i32;
                    pred[y * n + x] = (v >> (k + 1)) as u8;
                }
            }
        }
        1 => {
            let mut s = n as i32;
            for i in 0..n {
                s += t(i) + l(i);
            }
            let dc = s >> (k + 1);
            for p in pred[..n * n].iter_mut() {
                *p = dc as u8;
            }
            if edge {
                pred[0] = ((l(0) + 2 * dc + t(0) + 2) >> 2) as u8;
                for (x, p) in pred.iter_mut().enumerate().take(n).skip(1) {
                    *p = ((t(x) + 3 * dc + 2) >> 2) as u8;
                }
                for y in 1..n {
                    pred[y * n] = ((l(y) + 3 * dc + 2) >> 2) as u8;
                }
            }
        }
        _ => {
            angular(f, n, m, edge, pred);
            return m < 18;
        }
    }
    false
}

/// Angular prediction [spec r03 §7.7].
fn angular(f: &Refs, n: usize, m: u32, edge: bool, pred: &mut [u8]) {
    let n2 = 2 * n;
    let vertical = m >= 18;
    let a = ANGLE[m as usize];
    // Main side `mn(i)` (T for vertical, L for horizontal), side `sd(i)`;
    // index −1 of either is the corner.
    let mn = |i: i32| -> i32 {
        if i < 0 {
            f[n2] as i32
        } else if vertical {
            f[n2 + 1 + i as usize] as i32
        } else {
            f[n2 - 1 - i as usize] as i32
        }
    };
    let sd = |i: i32| -> i32 {
        if i < 0 {
            f[n2] as i32
        } else if vertical {
            f[n2 - 1 - i as usize] as i32
        } else {
            f[n2 + 1 + i as usize] as i32
        }
    };
    // r[j] for j = −N … 2N, stored at j + N.
    // One spare entry past `2N`: a whole-line slice at `ι = N` reads it
    // (with weight 0).
    let mut r = [0i32; 98];
    let ni = n as i32;
    r[n] = f[n2] as i32;
    for j in 1..=ni {
        r[(j + ni) as usize] = mn(j - 1);
    }
    if a < 0 {
        let lo = (ni * a) >> 5;
        if lo < -1 {
            let inv = INV_ANGLE[m as usize];
            for j in lo..=-1 {
                r[(j + ni) as usize] = sd(-1 + ((j * inv + 128) >> 8));
            }
        }
    } else {
        for j in ni + 1..=2 * ni {
            r[(j + ni) as usize] = mn(j - 1);
        }
    }
    for i in 0..n {
        let p = (i as i32 + 1) * a;
        let (iota, phi) = (p >> 5, p & 31);
        let base = (iota + 1 + ni) as usize;
        let src = &r[base..base + n + 1];
        // Line i: row i (vertical) or column i (horizontal, transposed).
        let line = &mut pred[i * n..i * n + n];
        if phi == 0 {
            for (o, v) in line.iter_mut().zip(src) {
                *o = *v as u8;
            }
        } else {
            let (wa, wb) = (32 - phi, phi);
            for (o, w) in line.iter_mut().zip(src.windows(2)) {
                *o = ((wa * w[0] + wb * w[1] + 16) >> 5) as u8;
            }
        }
    }
    if edge && (m == 26 || m == 10) {
        // The first sample of every line: column 0 (mode 26) or row 0
        // (mode 10, transposed).
        let c = f[n2] as i32;
        for i in 0..n {
            pred[i * n] = clip1(mn(0) + ((sd(i as i32) - c) >> 1));
        }
    }
}

/// The luma MPM candidates [spec r03 §7.2] from neighbour modes `a`, `b`.
pub fn candidates(a: u32, b: u32) -> [u32; 3] {
    if a == b {
        if a < 2 {
            [0, 1, 26]
        } else {
            [a, 2 + ((a + 29) % 32), 2 + ((a - 2 + 1) % 32)]
        }
    } else {
        let c2 = if a != 0 && b != 0 {
            0
        } else if a != 1 && b != 1 {
            1
        } else {
            26
        };
        [a, b, c2]
    }
}

/// The chroma prediction mode [spec r03 §7.2] of `intra_chroma_pred_mode
/// = c` with first-PU luma mode `x`.
pub fn chroma_mode(c: u32, x: u32) -> u32 {
    let m = match c {
        0 => 0,
        1 => 26,
        2 => 10,
        3 => 1,
        _ => return x,
    };
    if m == x {
        34
    } else {
        m
    }
}
