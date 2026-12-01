//! Input conditioning: pixel unpacking, RGB → YCbCr 4:2:0, even extension
//! and padding to whole macroblocks [spec r01 §3.2–§3.6].

/// Matrix and range [spec r01 §3.4, Table 3-1].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Matrix {
    Bt601,
    Bt709,
}

/// Quantisation range [spec r01 §3.4].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Range {
    Limited,
    Full,
}

/// Q16 coefficients `(yr, yg, yb, yoff, cbr, cbg, cbb, crr, crg, crb)`
/// [spec r01 §3.4 Table 3-1, D-4].
#[derive(Clone, Copy)]
pub struct Coeffs {
    pub yr: i32,
    pub yg: i32,
    pub yb: i32,
    pub yoff: i32,
    pub cbr: i32,
    pub cbg: i32,
    pub cbb: i32,
    pub crr: i32,
    pub crg: i32,
    pub crb: i32,
}

const fn co(t: [i32; 10]) -> Coeffs {
    Coeffs {
        yr: t[0],
        yg: t[1],
        yb: t[2],
        yoff: t[3],
        cbr: t[4],
        cbg: t[5],
        cbb: t[6],
        crr: t[7],
        crg: t[8],
        crb: t[9],
    }
}

const BT601_LIMITED: Coeffs = co([
    16829, 33039, 6416, 16, -9714, -19070, 28784, 28784, -24103, -4681,
]);
const BT601_FULL: Coeffs = co([
    19595, 38470, 7471, 0, -11058, -21710, 32768, 32768, -27439, -5329,
]);
const BT709_LIMITED: Coeffs = co([
    11966, 40254, 4064, 16, -6596, -22188, 28784, 28784, -26145, -2639,
]);
const BT709_FULL: Coeffs = co([
    13933, 46871, 4732, 0, -7509, -25259, 32768, 32768, -29763, -3005,
]);

/// The coefficient row for `matrix`, `range` [spec r01 Table 3-1]. By
/// value: a `match` returning references lowers to a table of absolute
/// pointers, which a position-independent module cannot carry.
pub fn coeffs(matrix: Matrix, range: Range) -> Coeffs {
    let row = (matrix == Matrix::Bt709) as usize * 2 + (range == Range::Full) as usize;
    TABLE_3_1[row]
}

/// [spec r01 Table 3-1] rows: bt601 limited, bt601 full, bt709 limited,
/// bt709 full.
static TABLE_3_1: [Coeffs; 4] = [BT601_LIMITED, BT601_FULL, BT709_LIMITED, BT709_FULL];

#[inline]
pub fn clip1(v: i32) -> u8 {
    if v < 0 {
        0
    } else if v > 255 {
        255
    } else {
        v as u8
    }
}

/// Y of one pixel [spec r01 §3.4].
#[inline]
pub fn luma(c: &Coeffs, r: i32, g: i32, b: i32) -> u8 {
    clip1((c.yr * r + c.yg * g + c.yb * b + (c.yoff << 16) + 32768) >> 16)
}

/// Cb and Cr of a 2x2 block from the sums over its four pixels
/// [spec r01 §3.4]: `Σ R`, `Σ G`, `Σ B`.
#[inline]
pub fn chroma(c: &Coeffs, sr: i32, sg: i32, sb: i32) -> (u8, u8) {
    let scb = c.cbr * sr + c.cbg * sg + c.cbb * sb;
    let scr = c.crr * sr + c.crg * sg + c.crb * sb;
    (
        clip1((scb + (128 << 18) + (1 << 17)) >> 18),
        clip1((scr + (128 << 18) + (1 << 17)) >> 18),
    )
}

/// RGB565 widening by bit replication [spec r01 §3.2, D-2].
#[inline]
pub fn rgb565(v: u16) -> (u8, u8, u8) {
    let r5 = ((v >> 11) & 31) as u8;
    let g6 = ((v >> 5) & 63) as u8;
    let b5 = (v & 31) as u8;
    (
        (r5 << 3) | (r5 >> 2),
        (g6 << 2) | (g6 >> 4),
        (b5 << 3) | (b5 >> 2),
    )
}

/// A source surface: `w × h` pixels, RGBA8 (`bpp` 4) or RGB565 (`bpp` 2),
/// tightly packed.
#[derive(Clone, Copy)]
pub struct Surface<'a> {
    pub data: &'a [u8],
    pub w: u32,
    pub h: u32,
    pub rgba: bool,
}

impl Surface<'_> {
    /// RGB of pixel `(x, y)` of the extended surface: the even extension
    /// (§3.3) and the padding (§3.6) both repeat the last column and row,
    /// so every sample outside `W × H` takes the nearest edge pixel.
    #[inline]
    fn rgb(&self, x: u32, y: u32) -> (i32, i32, i32) {
        let x = if x >= self.w { self.w - 1 } else { x };
        let y = if y >= self.h { self.h - 1 } else { y };
        let i = (y * self.w + x) as usize;
        if self.rgba {
            let p = &self.data[i * 4..i * 4 + 3];
            (p[0] as i32, p[1] as i32, p[2] as i32)
        } else {
            let v = u16::from_le_bytes([self.data[i * 2], self.data[i * 2 + 1]]);
            let (r, g, b) = rgb565(v);
            (r as i32, g as i32, b as i32)
        }
    }
}

/// Convert MB row `my` of the surface into the padded 4:2:0 picture `dst`
/// of `wc × hc` luma samples, then Cb, then Cr [spec r01 §3.3–§3.6]. `we`,
/// `he` are the even extents.
#[allow(
    clippy::too_many_arguments,
    reason = "plain geometry, no struct to bundle it in"
)]
pub fn convert_row(
    s: &Surface<'_>,
    c: &Coeffs,
    we: u32,
    he: u32,
    wc: u32,
    hc: u32,
    my: u32,
    dst: &mut [u8],
) {
    let ysz = (wc * hc) as usize;
    let csz = ysz / 4;
    for y in my * 16..my * 16 + 16 {
        let row = &mut dst[(y * wc) as usize..((y + 1) * wc) as usize];
        // Padding repeats the extended plane's last column and row, whose
        // samples equal those of the clamped pixel.
        let sy = if y >= he { he - 1 } else { y };
        let mut last = 0u8;
        for x in 0..wc {
            if x < we {
                let (r, g, b) = s.rgb(x, sy);
                last = luma(c, r, g, b);
            }
            row[x as usize] = last;
        }
    }
    let cw = wc / 2;
    let (cwe, che) = (we / 2, he / 2);
    for j in my * 8..my * 8 + 8 {
        let cj = if j >= che { che - 1 } else { j };
        for i in 0..cw {
            let ci = if i >= cwe { cwe - 1 } else { i };
            let (mut sr, mut sg, mut sb) = (0, 0, 0);
            for dy in 0..2 {
                for dx in 0..2 {
                    let (r, g, b) = s.rgb(2 * ci + dx, 2 * cj + dy);
                    sr += r;
                    sg += g;
                    sb += b;
                }
            }
            let (u, v) = chroma(c, sr, sg, sb);
            let k = (j * cw + i) as usize;
            dst[ysz + k] = u;
            dst[ysz + csz + k] = v;
        }
    }
}
