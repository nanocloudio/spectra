//! Input conditioning [spec r03 §3.2–§3.6]: pixel unpacking, even
//! extension, RGB → YCbCr 4:2:0 and padding to whole minimum coding blocks.

use super::tables::COLOUR;

/// The RGB→YCbCr matrix [spec r03 §2.2, §3.4].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Matrix {
    Bt601,
    Bt709,
}

/// The quantisation range [spec r03 §2.2, §3.4].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Range {
    Limited,
    Full,
}

/// The coefficients of Table 3-1 for a matrix and range.
pub fn coeffs(m: Matrix, r: Range) -> [i32; 10] {
    COLOUR[(m == Matrix::Bt709) as usize][(r == Range::Full) as usize]
}

/// An assembled input surface: `w × h` pixels, RGBA8 or RGB565.
#[derive(Clone, Copy)]
pub struct Surface<'a> {
    pub data: &'a [u8],
    pub w: u32,
    pub h: u32,
    pub rgba: bool,
}

impl Surface<'_> {
    /// `(R, G, B)` of the even-extended plane at `(x, y)` [spec r03 §3.2,
    /// §3.3]: coordinates past the last column or row repeat it.
    #[inline]
    fn rgb(&self, x: u32, y: u32) -> (i32, i32, i32) {
        let x = x.min(self.w - 1) as usize;
        let y = y.min(self.h - 1) as usize;
        let i = y * self.w as usize + x;
        if self.rgba {
            let p = &self.data[4 * i..4 * i + 3];
            (p[0] as i32, p[1] as i32, p[2] as i32)
        } else {
            // D-2: RGB565 widened by bit replication.
            let v = u16::from_le_bytes([self.data[2 * i], self.data[2 * i + 1]]) as i32;
            let (r5, g6, b5) = ((v >> 11) & 31, (v >> 5) & 63, v & 31);
            (
                (r5 << 3) | (r5 >> 2),
                (g6 << 2) | (g6 >> 4),
                (b5 << 3) | (b5 >> 2),
            )
        }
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

/// Picture geometry: the extended size `We × He` and the coded size
/// `Wc × Hc` [spec r03 §3.3, §3.6].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dims {
    pub we: usize,
    pub he: usize,
    pub wc: usize,
    pub hc: usize,
}

impl Dims {
    pub fn ysz(&self) -> usize {
        self.wc * self.hc
    }
    pub fn csz(&self) -> usize {
        (self.wc / 2) * (self.hc / 2)
    }
    /// Bytes of a 4:2:0 picture at the coded size.
    pub fn pic(&self) -> usize {
        self.ysz() + 2 * self.csz()
    }
}

/// Convert luma rows `[y0, y1)` (`y0`, `y1` even, `y1 ≤ Hc`) of the coded
/// picture, and the chroma rows they cover, into `dst` (`Y`, then `Cb`,
/// then `Cr`, each at the coded size) [spec r03 §3.4, §3.6].
pub fn convert_rows(
    s: &Surface<'_>,
    c: &[i32; 10],
    d: &Dims,
    y0: usize,
    y1: usize,
    dst: &mut [u8],
) {
    let (we, he, wc) = (d.we, d.he, d.wc);
    let (ysz, csz, cw) = (d.ysz(), d.csz(), wc / 2);
    let yoff = c[3] << 16;
    for y in y0..y1 {
        let ys = y.min(he - 1) as u32;
        let row = &mut dst[y * wc..(y + 1) * wc];
        for (x, o) in row.iter_mut().enumerate().take(we) {
            let (r, g, b) = s.rgb(x as u32, ys);
            *o = clip1((c[0] * r + c[1] * g + c[2] * b + yoff + 32768) >> 16);
        }
        let last = row[we - 1];
        for o in row[we..].iter_mut() {
            *o = last;
        }
    }
    let (cwe, che) = (we / 2, he / 2);
    for j in y0 / 2..y1 / 2 {
        let js = j.min(che - 1) as u32;
        for i in 0..cwe {
            let (mut scb, mut scr) = (0i32, 0i32);
            for k in 0..4u32 {
                let (r, g, b) = s.rgb(2 * i as u32 + (k & 1), 2 * js + (k >> 1));
                scb += c[4] * r + c[5] * g + c[6] * b;
                scr += c[7] * r + c[8] * g + c[9] * b;
            }
            dst[ysz + j * cw + i] = clip1((scb + (128 << 18) + (1 << 17)) >> 18);
            dst[ysz + csz + j * cw + i] = clip1((scr + (128 << 18) + (1 << 17)) >> 18);
        }
        for plane in 0..2 {
            let base = ysz + plane * csz + j * cw;
            let last = dst[base + cwe - 1];
            for o in dst[base + cwe..base + cw].iter_mut() {
                *o = last;
            }
        }
    }
}
