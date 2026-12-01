//! Intra and inter prediction exactly as H.264's decoding process forms it
//! (8.3.1.2, 8.3.3, 8.3.4, 8.4.2.2) [spec r01 §10].

use super::colour::clip1;

// ── Intra 4x4 (8.3.1.2) ───────────────────────────────────────────────────

/// Neighbour samples of a 4x4 block: `top[0..8]` = p[0..7, −1],
/// `left[0..4]` = p[−1, 0..3], `tl` = p[−1, −1].
#[derive(Clone, Copy, Default)]
pub struct Nb4 {
    pub top: [i32; 8],
    pub left: [i32; 4],
    pub tl: i32,
    pub has_top: bool,
    pub has_left: bool,
    pub has_tl: bool,
}

impl Nb4 {
    /// p[x, −1] for x in −1..=7.
    #[inline]
    fn t(&self, x: i32) -> i32 {
        if x < 0 {
            self.tl
        } else {
            self.top[x as usize]
        }
    }
    /// p[−1, y] for y in −1..=3.
    #[inline]
    fn l(&self, y: i32) -> i32 {
        if y < 0 {
            self.tl
        } else {
            self.left[y as usize]
        }
    }
}

/// Whether Intra 4x4 mode `m` can be used with these neighbours
/// [spec r01 §7.3 step 3].
pub fn i4_mode_ok(m: u8, n: &Nb4) -> bool {
    match m {
        2 => true,
        0 | 3 | 7 => n.has_top,
        1 | 8 => n.has_left,
        _ => n.has_top && n.has_left && n.has_tl,
    }
}

/// Intra 4x4 prediction for mode `m` (8.3.1.2.1–9), raster order.
pub fn i4_pred(m: u8, n: &Nb4) -> [i32; 16] {
    let mut p = [0i32; 16];
    for y in 0..4i32 {
        for x in 0..4i32 {
            let v = match m {
                0 => n.t(x),
                1 => n.l(y),
                2 => {
                    let st: i32 = n.top[..4].iter().sum();
                    let sl: i32 = n.left.iter().sum();
                    if n.has_top && n.has_left {
                        (st + sl + 4) >> 3
                    } else if n.has_left {
                        (sl + 2) >> 2
                    } else if n.has_top {
                        (st + 2) >> 2
                    } else {
                        128
                    }
                }
                3 => {
                    if x == 3 && y == 3 {
                        (n.t(6) + 3 * n.t(7) + 2) >> 2
                    } else {
                        (n.t(x + y) + 2 * n.t(x + y + 1) + n.t(x + y + 2) + 2) >> 2
                    }
                }
                4 => {
                    if x > y {
                        (n.t(x - y - 2) + 2 * n.t(x - y - 1) + n.t(x - y) + 2) >> 2
                    } else if x < y {
                        (n.l(y - x - 2) + 2 * n.l(y - x - 1) + n.l(y - x) + 2) >> 2
                    } else {
                        (n.t(0) + 2 * n.tl + n.l(0) + 2) >> 2
                    }
                }
                5 => {
                    let z = 2 * x - y;
                    if z >= 0 && z & 1 == 0 {
                        (n.t(x - (y >> 1) - 1) + n.t(x - (y >> 1)) + 1) >> 1
                    } else if z >= 0 {
                        (n.t(x - (y >> 1) - 2) + 2 * n.t(x - (y >> 1) - 1) + n.t(x - (y >> 1)) + 2)
                            >> 2
                    } else if z == -1 {
                        (n.l(0) + 2 * n.tl + n.t(0) + 2) >> 2
                    } else {
                        (n.l(y - 1) + 2 * n.l(y - 2) + n.l(y - 3) + 2) >> 2
                    }
                }
                6 => {
                    let z = 2 * y - x;
                    if z >= 0 && z & 1 == 0 {
                        (n.l(y - (x >> 1) - 1) + n.l(y - (x >> 1)) + 1) >> 1
                    } else if z >= 0 {
                        (n.l(y - (x >> 1) - 2) + 2 * n.l(y - (x >> 1) - 1) + n.l(y - (x >> 1)) + 2)
                            >> 2
                    } else if z == -1 {
                        (n.l(0) + 2 * n.tl + n.t(0) + 2) >> 2
                    } else {
                        (n.t(x - 1) + 2 * n.t(x - 2) + n.t(x - 3) + 2) >> 2
                    }
                }
                7 => {
                    let b = x + (y >> 1);
                    if y & 1 == 0 {
                        (n.t(b) + n.t(b + 1) + 1) >> 1
                    } else {
                        (n.t(b) + 2 * n.t(b + 1) + n.t(b + 2) + 2) >> 2
                    }
                }
                _ => {
                    let z = x + 2 * y;
                    let b = y + (x >> 1);
                    if z > 5 {
                        n.l(3)
                    } else if z == 5 {
                        (n.l(2) + 3 * n.l(3) + 2) >> 2
                    } else if z & 1 == 0 {
                        (n.l(b) + n.l(b + 1) + 1) >> 1
                    } else {
                        (n.l(b) + 2 * n.l(b + 1) + n.l(b + 2) + 2) >> 2
                    }
                }
            };
            p[(4 * y + x) as usize] = v;
        }
    }
    p
}

// ── Intra 16x16 and chroma (8.3.3, 8.3.4) ─────────────────────────────────

/// Neighbours of an N×N block (N = 16 luma or 8 chroma): `top[0..N]`,
/// `left[0..N]`, `tl`.
#[derive(Clone, Copy)]
pub struct NbN {
    pub top: [i32; 16],
    pub left: [i32; 16],
    pub tl: i32,
    pub has_top: bool,
    pub has_left: bool,
    pub has_tl: bool,
}

/// Intra 16x16 prediction, mode 0 V, 1 H, 2 DC, 3 Plane (8.3.3).
pub fn i16_pred(m: u8, n: &NbN, out: &mut [i32; 256]) {
    match m {
        0 => {
            for y in 0..16 {
                out[16 * y..16 * y + 16].copy_from_slice(&n.top);
            }
        }
        1 => {
            for y in 0..16 {
                for x in 0..16 {
                    out[16 * y + x] = n.left[y];
                }
            }
        }
        2 => {
            let st: i32 = n.top.iter().sum();
            let sl: i32 = n.left.iter().sum();
            let dc = if n.has_top && n.has_left {
                (st + sl + 16) >> 5
            } else if n.has_left {
                (sl + 8) >> 4
            } else if n.has_top {
                (st + 8) >> 4
            } else {
                128
            };
            out.fill(dc);
        }
        _ => {
            let t = |x: i32| if x < 0 { n.tl } else { n.top[x as usize] };
            let l = |y: i32| if y < 0 { n.tl } else { n.left[y as usize] };
            let mut h = 0;
            let mut v = 0;
            for k in 0..8i32 {
                h += (k + 1) * (t(8 + k) - t(6 - k));
                v += (k + 1) * (l(8 + k) - l(6 - k));
            }
            let a = 16 * (l(15) + t(15));
            let b = (5 * h + 32) >> 6;
            let c = (5 * v + 32) >> 6;
            for y in 0..16i32 {
                for x in 0..16i32 {
                    out[(16 * y + x) as usize] =
                        clip1((a + b * (x - 7) + c * (y - 7) + 16) >> 5) as i32;
                }
            }
        }
    }
}

/// Intra chroma prediction for one 8x8 component, mode 0 DC, 1 H, 2 V,
/// 3 Plane (8.3.4, ChromaArrayType 1).
pub fn chroma_pred(m: u8, n: &NbN, out: &mut [i32; 64]) {
    match m {
        0 => {
            for by in 0..2usize {
                for bx in 0..2usize {
                    let st: i32 = n.top[4 * bx..4 * bx + 4].iter().sum();
                    let sl: i32 = n.left[4 * by..4 * by + 4].iter().sum();
                    let (t, l) = (n.has_top, n.has_left);
                    let dc = if (bx == 0 && by == 0) || (bx > 0 && by > 0) {
                        if t && l {
                            (st + sl + 4) >> 3
                        } else if l {
                            (sl + 2) >> 2
                        } else if t {
                            (st + 2) >> 2
                        } else {
                            128
                        }
                    } else if bx > 0 {
                        if t {
                            (st + 2) >> 2
                        } else if l {
                            (sl + 2) >> 2
                        } else {
                            128
                        }
                    } else if l {
                        (sl + 2) >> 2
                    } else if t {
                        (st + 2) >> 2
                    } else {
                        128
                    };
                    for y in 0..4 {
                        for x in 0..4 {
                            out[8 * (4 * by + y) + 4 * bx + x] = dc;
                        }
                    }
                }
            }
        }
        1 => {
            for y in 0..8 {
                for x in 0..8 {
                    out[8 * y + x] = n.left[y];
                }
            }
        }
        2 => {
            for y in 0..8 {
                out[8 * y..8 * y + 8].copy_from_slice(&n.top[..8]);
            }
        }
        _ => {
            let t = |x: i32| if x < 0 { n.tl } else { n.top[x as usize] };
            let l = |y: i32| if y < 0 { n.tl } else { n.left[y as usize] };
            let mut h = 0;
            let mut v = 0;
            for k in 0..4i32 {
                h += (k + 1) * (t(4 + k) - t(2 - k));
                v += (k + 1) * (l(4 + k) - l(2 - k));
            }
            let a = 16 * (l(7) + t(7));
            let b = (34 * h + 32) >> 6;
            let c = (34 * v + 32) >> 6;
            for y in 0..8i32 {
                for x in 0..8i32 {
                    out[(8 * y + x) as usize] =
                        clip1((a + b * (x - 3) + c * (y - 3) + 16) >> 5) as i32;
                }
            }
        }
    }
}

// ── Inter (8.4.2.2) ───────────────────────────────────────────────────────

/// A reference plane: `w × h` samples, row stride `w`.
#[derive(Clone, Copy)]
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub w: i32,
    pub h: i32,
}

impl Plane<'_> {
    /// The sample at `(x, y)` with coordinates clamped to the plane
    /// (8.4.2.2.1, equations 8-228/8-229).
    #[inline]
    pub fn at(&self, x: i32, y: i32) -> i32 {
        let x = x.max(0).min(self.w - 1);
        let y = y.max(0).min(self.h - 1);
        self.data[(y * self.w + x) as usize] as i32
    }

    /// Whether the `bw × bh` block at `(x, y)` lies inside the plane.
    #[inline]
    pub fn inside(&self, x: i32, y: i32, bw: i32, bh: i32) -> bool {
        x >= 0 && y >= 0 && x + bw <= self.w && y + bh <= self.h
    }
}

#[inline]
fn tap(a: i32, b: i32, c: i32, d: i32, e: i32, f: i32) -> i32 {
    a - 5 * b + 20 * c + 20 * d - 5 * e + f
}

/// Scratch for 16x16 luma interpolation.
pub struct LumaScratch {
    /// Integer samples x0−2 .. x0+18, y0−2 .. y0+18 (21×21).
    win: [i32; 21 * 21],
    /// b1 (horizontal half-sample intermediates), rows −2..=18, cols 0..16.
    b1: [i32; 21 * 16],
}

impl Default for LumaScratch {
    fn default() -> Self {
        Self::new()
    }
}

impl LumaScratch {
    pub const fn new() -> Self {
        Self {
            win: [0; 21 * 21],
            b1: [0; 21 * 16],
        }
    }
}

/// The 16x16 luma prediction of the MB at `(x0, y0)` with quarter-sample
/// vector `mv` (8.4.2.2.1, Table 8-12).
pub fn luma_pred16(
    r: &Plane<'_>,
    x0: i32,
    y0: i32,
    mv: [i32; 2],
    s: &mut LumaScratch,
    out: &mut [i32; 256],
) {
    luma_pred(r, x0, y0, 16, 16, mv, s, out, 0, 0);
}

/// The `bw × bh` luma prediction (each at most 16) of the block whose
/// top-left sample is `(x0, y0)`, with quarter-sample vector `mv`
/// (8.4.2.2.1, Table 8-12), written into the 16-wide `out` at `(ox, oy)`.
#[expect(
    clippy::too_many_arguments,
    reason = "luma inter prediction of one partition: its `(x0, y0)` and `bw`x`bh` in the picture, its quarter-sample motion vector, and the `(ox, oy)` where it lands in the macroblock's `out`, named as Table 8-12's inputs"
)]
pub fn luma_pred(
    r: &Plane<'_>,
    x0: i32,
    y0: i32,
    bw: i32,
    bh: i32,
    mv: [i32; 2],
    s: &mut LumaScratch,
    out: &mut [i32; 256],
    ox: i32,
    oy: i32,
) {
    let xi = x0 + (mv[0] >> 2);
    let yi = y0 + (mv[1] >> 2);
    let (xf, yf) = (mv[0] & 3, mv[1] & 3);
    let win = &mut s.win;
    if r.inside(xi - 2, yi - 2, bw + 5, bh + 5) {
        for y in 0..bh + 5 {
            let base = ((yi - 2 + y) * r.w + xi - 2) as usize;
            let src = &r.data[base..base + (bw + 5) as usize];
            for x in 0..bw + 5 {
                win[(21 * y + x) as usize] = src[x as usize] as i32;
            }
        }
    } else {
        for y in 0..bh + 5 {
            for x in 0..bw + 5 {
                win[(21 * y + x) as usize] = r.at(xi - 2 + x, yi - 2 + y);
            }
        }
    }
    // G(x, y) for x, y in −2..=18.
    let g = |win: &[i32; 441], x: i32, y: i32| win[(21 * (y + 2) + x + 2) as usize];
    if xf == 0 && yf == 0 {
        for y in 0..bh {
            for x in 0..bw {
                out[(16 * (oy + y) + ox + x) as usize] = g(win, x, y);
            }
        }
        return;
    }
    // Horizontal half samples b at (x + 1/2, y): b1 for rows −2..=18.
    let b1 = &mut s.b1;
    for y in -2..bh + 3 {
        for x in 0..bw {
            b1[(16 * (y + 2) + x) as usize] = tap(
                g(win, x - 2, y),
                g(win, x - 1, y),
                g(win, x, y),
                g(win, x + 1, y),
                g(win, x + 2, y),
                g(win, x + 3, y),
            );
        }
    }
    let bb = |b1: &[i32; 336], x: i32, y: i32| b1[(16 * (y + 2) + x) as usize];
    let half_b = |b1: &[i32; 336], x: i32, y: i32| clip1((bb(b1, x, y) + 16) >> 5) as i32;
    // Vertical half samples h at (x, y + 1/2).
    let h1 = |win: &[i32; 441], x: i32, y: i32| {
        tap(
            g(win, x, y - 2),
            g(win, x, y - 1),
            g(win, x, y),
            g(win, x, y + 1),
            g(win, x, y + 2),
            g(win, x, y + 3),
        )
    };
    let half_h = |win: &[i32; 441], x: i32, y: i32| clip1((h1(win, x, y) + 16) >> 5) as i32;
    let half_j = |b1: &[i32; 336], x: i32, y: i32| {
        let j1 = tap(
            bb(b1, x, y - 2),
            bb(b1, x, y - 1),
            bb(b1, x, y),
            bb(b1, x, y + 1),
            bb(b1, x, y + 2),
            bb(b1, x, y + 3),
        );
        clip1((j1 + 512) >> 10) as i32
    };
    for y in 0..bh {
        for x in 0..bw {
            let v = match (xf, yf) {
                (1, 0) => (g(win, x, y) + half_b(b1, x, y) + 1) >> 1,
                (2, 0) => half_b(b1, x, y),
                (3, 0) => (g(win, x + 1, y) + half_b(b1, x, y) + 1) >> 1,
                (0, 1) => (g(win, x, y) + half_h(win, x, y) + 1) >> 1,
                (0, 2) => half_h(win, x, y),
                (0, 3) => (g(win, x, y + 1) + half_h(win, x, y) + 1) >> 1,
                (1, 1) => (half_b(b1, x, y) + half_h(win, x, y) + 1) >> 1,
                (3, 1) => (half_b(b1, x, y) + half_h(win, x + 1, y) + 1) >> 1,
                (1, 3) => (half_h(win, x, y) + half_b(b1, x, y + 1) + 1) >> 1,
                (3, 3) => (half_h(win, x + 1, y) + half_b(b1, x, y + 1) + 1) >> 1,
                (2, 1) => (half_b(b1, x, y) + half_j(b1, x, y) + 1) >> 1,
                (2, 2) => half_j(b1, x, y),
                (2, 3) => (half_j(b1, x, y) + half_b(b1, x, y + 1) + 1) >> 1,
                (1, 2) => (half_h(win, x, y) + half_j(b1, x, y) + 1) >> 1,
                _ => (half_j(b1, x, y) + half_h(win, x + 1, y) + 1) >> 1, // (3, 2)
            };
            out[(16 * (oy + y) + ox + x) as usize] = v;
        }
    }
}

/// The 8x8 chroma prediction of the MB whose chroma origin is `(cx0, cy0)`
/// with luma vector `mv` (8.4.1.4 for frames: mvC = mvL in eighth samples;
/// 8.4.2.2.2).
pub fn chroma_pred8(r: &Plane<'_>, cx0: i32, cy0: i32, mv: [i32; 2], out: &mut [i32; 64]) {
    chroma_inter(r, cx0, cy0, 8, 8, mv, out, 0, 0);
}

/// The `bw × bh` chroma prediction of the block whose top-left chroma
/// sample is `(cx0, cy0)`, written into the 8-wide `out` at `(ox, oy)`
/// (8.4.2.2.2).
#[expect(
    clippy::too_many_arguments,
    reason = "chroma inter prediction of one partition: its chroma-plane `(cx0, cy0)` and `bw`x`bh`, its eighth-sample motion vector, and the `(ox, oy)` where it lands in the 8x8 `out`, as 8.4.2.2.2 lists them"
)]
pub fn chroma_inter(
    r: &Plane<'_>,
    cx0: i32,
    cy0: i32,
    bw: i32,
    bh: i32,
    mv: [i32; 2],
    out: &mut [i32; 64],
    ox: i32,
    oy: i32,
) {
    let xi = cx0 + (mv[0] >> 3);
    let yi = cy0 + (mv[1] >> 3);
    let (xf, yf) = (mv[0] & 7, mv[1] & 7);
    let (w00, w10, w01, w11) = ((8 - xf) * (8 - yf), xf * (8 - yf), (8 - xf) * yf, xf * yf);
    let inside = r.inside(xi, yi, bw + 1, bh + 1);
    for y in 0..bh {
        for x in 0..bw {
            let (a, b, c, d) = if inside {
                let i = ((yi + y) * r.w + xi + x) as usize;
                let w = r.w as usize;
                (
                    r.data[i] as i32,
                    r.data[i + 1] as i32,
                    r.data[i + w] as i32,
                    r.data[i + w + 1] as i32,
                )
            } else {
                (
                    r.at(xi + x, yi + y),
                    r.at(xi + x + 1, yi + y),
                    r.at(xi + x, yi + y + 1),
                    r.at(xi + x + 1, yi + y + 1),
                )
            };
            out[(8 * (oy + y) + ox + x) as usize] =
                (w00 * a + w10 * b + w01 * c + w11 * d + 32) >> 6;
        }
    }
}
