//! BMP writer (Windows DIB), from the `simple_formats` clean room's released
//! specification r01 (`.context/clean_room/simple_formats/`), cited as
//! `[spec r01 §x]`.
//!
//! One whole frame in, one file out. All sizes are known before the first
//! byte [spec r01 §1.6], so the file streams: the header is one unit, then one
//! row per unit in file order [spec r01 §3.7]. Pure, allocation-free, 32-bit
//! arithmetic only (`tools/ci/pic_link_check.sh`).

/// Pixel layout and header [spec r01 §3.1, §3.2].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BmpFormat {
    /// `BITMAPINFOHEADER`, 24 bits, `BI_RGB` (the default) [D-21].
    Rgb24,
    /// `BITMAPV5HEADER`, 32 bits, `BI_BITFIELDS` with alpha [D-21].
    Rgba32,
    /// `BITMAPINFOHEADER`, 16 bits, `BI_BITFIELDS` 5-6-5 [D-21].
    Rgb565,
}

/// Parameters [spec r01 §3.1].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct BmpParams {
    pub format: BmpFormat,
    /// `top_down` (rows in input order) rather than `bottom_up` [D-25].
    pub top_down: bool,
    /// Pixels per metre in both resolution fields [D-26].
    pub ppm: u32,
}

impl BmpParams {
    /// The defaults of [spec r01 §3.1].
    pub const fn defaults() -> Self {
        Self {
            format: BmpFormat::Rgb24,
            top_down: false,
            ppm: 2835,
        }
    }

    /// `E_PARAM` [spec r01 §3.1]: `ppm` is 0 to 2^31 − 1.
    pub const fn valid(&self) -> bool {
        self.ppm <= 0x7FFF_FFFF
    }
}

/// Refusals the writer makes itself; the frame checks of [spec r01 §1.4]
/// are the caller's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BmpError {
    /// `rgb565` with an RGBA8 frame [spec r01 §3.1, frame check 5].
    FormatParam,
}

/// Header bytes before the pixels, `bfOffBits` [spec r01 §3.2 table].
const fn off_bits(f: BmpFormat) -> u32 {
    match f {
        BmpFormat::Rgb24 => 54,
        BmpFormat::Rgb565 => 66,
        BmpFormat::Rgba32 => 138,
    }
}

/// `biBitCount` [spec r01 §3.2 table].
const fn bit_count(f: BmpFormat) -> u32 {
    match f {
        BmpFormat::Rgb24 => 24,
        BmpFormat::Rgb565 => 16,
        BmpFormat::Rgba32 => 32,
    }
}

/// Row stride: padded to 4 bytes [spec r01 §3.4].
pub const fn stride(w: u32, f: BmpFormat) -> u32 {
    (w * bit_count(f)).div_ceil(32) * 4
}

/// The unit buffer a writer of frames up to `max_w` wide needs: the larger of
/// the header and one row [spec r01 §3.7].
pub const fn unit_capacity(max_w: u32) -> usize {
    let row = stride(max_w, BmpFormat::Rgba32) as usize;
    if row > 138 {
        row
    } else {
        138
    }
}

/// 8-bit `(r, g, b, a)` of pixel `i`: RGB565 by left bit replication with
/// alpha 255 [spec r01 §1.4, D-3], or RGBA8 as stored.
#[inline]
fn rgba(frame: &[u8], rgba_in: bool, i: usize) -> [u8; 4] {
    if rgba_in {
        let p = &frame[i * 4..i * 4 + 4];
        [p[0], p[1], p[2], p[3]]
    } else {
        let u = frame[i * 2] as u32 | (frame[i * 2 + 1] as u32) << 8;
        let (r5, g6, b5) = (u >> 11, (u >> 5) & 63, u & 31);
        [
            ((r5 << 3) | (r5 >> 2)) as u8,
            ((g6 << 2) | (g6 >> 4)) as u8,
            ((b5 << 3) | (b5 >> 2)) as u8,
            255,
        ]
    }
}

fn put16(out: &mut [u8], at: usize, v: u32) {
    out[at..at + 2].copy_from_slice(&(v as u16).to_le_bytes());
}

fn put32(out: &mut [u8], at: usize, v: u32) {
    out[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// One file in progress.
#[derive(Clone, Copy, Debug)]
pub struct BmpWriter {
    p: BmpParams,
    w: u32,
    h: u32,
    rgba_in: bool,
    /// The next unit: 0 is the header, `1 + k` is the file's row `k`.
    unit: u32,
}

impl BmpWriter {
    pub const fn new(p: BmpParams) -> Self {
        Self {
            p,
            w: 0,
            h: 0,
            rgba_in: false,
            unit: 0,
        }
    }

    /// Start the one frame. The caller has made the checks of
    /// [spec r01 §1.4] 1–4; this is check 5.
    pub fn start(&mut self, w: u32, h: u32, rgba_in: bool) -> Result<(), BmpError> {
        if self.p.format == BmpFormat::Rgb565 && rgba_in {
            return Err(BmpError::FormatParam);
        }
        self.w = w;
        self.h = h;
        self.rgba_in = rgba_in;
        self.unit = 0;
        Ok(())
    }

    /// Write the next unit into `out` (at least `unit_capacity` bytes) and
    /// return its length, or `None` when the file is complete.
    pub fn next_unit(&mut self, frame: &[u8], out: &mut [u8]) -> Option<usize> {
        if self.unit > self.h {
            return None;
        }
        let n = if self.unit == 0 {
            self.header(out)
        } else {
            self.row(frame, out, self.unit - 1)
        };
        self.unit += 1;
        Some(n)
    }

    /// File header, information header and masks [spec r01 §3.2].
    fn header(&self, out: &mut [u8]) -> usize {
        let f = self.p.format;
        let off = off_bits(f);
        let s = stride(self.w, f) * self.h; // ≤ 2^30 [spec r01 §7.4]
        let len = off as usize;
        out[..len].fill(0);
        // BITMAPFILEHEADER [spec r01 §3.2].
        out[0] = b'B';
        out[1] = b'M';
        put32(out, 2, off + s);
        put32(out, 10, off);
        // BITMAPINFOHEADER, or the first 40 bytes of BITMAPV5HEADER.
        let b = 14;
        put32(out, b, if f == BmpFormat::Rgba32 { 124 } else { 40 });
        put32(out, b + 4, self.w);
        // −H as s32 for top-down [spec r01 §3.2, §3.4, D-25].
        put32(
            out,
            b + 8,
            if self.p.top_down {
                self.h.wrapping_neg()
            } else {
                self.h
            },
        );
        put16(out, b + 12, 1);
        put16(out, b + 14, bit_count(f));
        put32(out, b + 16, if f == BmpFormat::Rgb24 { 0 } else { 3 });
        put32(out, b + 20, s); // exact `biSizeImage` [D-22]
        put32(out, b + 24, self.p.ppm);
        put32(out, b + 28, self.p.ppm);
        match f {
            BmpFormat::Rgb24 => {}
            // Masks after the header [spec r01 §3.2].
            BmpFormat::Rgb565 => {
                put32(out, 54, 0x0000_F800);
                put32(out, 58, 0x0000_07E0);
                put32(out, 62, 0x0000_001F);
            }
            // The V5 remainder [spec r01 §3.2, D-23].
            BmpFormat::Rgba32 => {
                put32(out, b + 40, 0x00FF_0000);
                put32(out, b + 44, 0x0000_FF00);
                put32(out, b + 48, 0x0000_00FF);
                put32(out, b + 52, 0xFF00_0000);
                put32(out, b + 56, 0x7352_4742); // LCS_sRGB
                put32(out, b + 108, 4); // LCS_GM_IMAGES
            }
        }
        len
    }

    /// The file's row `k`, padded [spec r01 §3.3, §3.4].
    fn row(&self, frame: &[u8], out: &mut [u8], k: u32) -> usize {
        let f = self.p.format;
        let y = if self.p.top_down { k } else { self.h - 1 - k };
        let base = (y * self.w) as usize;
        let st = stride(self.w, f) as usize;
        let mut o = 0;
        for x in 0..self.w as usize {
            match f {
                BmpFormat::Rgb24 => {
                    let [r, g, b, _] = rgba(frame, self.rgba_in, base + x);
                    out[o..o + 3].copy_from_slice(&[b, g, r]);
                    o += 3;
                }
                BmpFormat::Rgba32 => {
                    let [r, g, b, a] = rgba(frame, self.rgba_in, base + x);
                    out[o..o + 4].copy_from_slice(&[b, g, r, a]);
                    o += 4;
                }
                // The input's two bytes, unchanged [spec r01 §3.3].
                BmpFormat::Rgb565 => {
                    let i = (base + x) * 2;
                    out[o..o + 2].copy_from_slice(&frame[i..i + 2]);
                    o += 2;
                }
            }
        }
        out[o..st].fill(0);
        st
    }
}
