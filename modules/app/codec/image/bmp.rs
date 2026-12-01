// BMP decoder: uncompressed Windows DIBs.
//
// Written from Microsoft's published documentation of the bitmap file
// format (`BITMAPFILEHEADER`, `BITMAPINFOHEADER`, `BITMAPV4HEADER`,
// `BITMAPV5HEADER`). Takes:
// - 24-bit `BI_RGB`;
// - 32-bit `BI_RGB` (B, G, R, unused) and 16-bit `BI_RGB` (5-5-5);
// - 16- and 32-bit `BI_BITFIELDS` / `BI_ALPHABITFIELDS`, any contiguous masks
//   (so RGB565 and the V5 RGBA layout Spectra's own writer emits);
// - 1-, 4- and 8-bit palettes.
// RLE and the OS/2 core header are refused. Alpha is dropped: the family
// emits RGB565. Shares the family chassis in `mod.rs` (encoded accumulator,
// `pending[]` RGB565 output, nearest-neighbour scaling, logging).

use super::super::scale::Nearest;
use super::{
    ensure_pending, le_i32, le_u16, le_u32, log, log_dims, store_rgb565, ImageState,
    BMP_HEADER_LEN, BMP_MAGIC,
};

/// `biCompression` values.
const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;

/// Where the colour masks sit: right after the 40-byte info header, which is
/// also inside a V4/V5 header.
const MASKS_AT: usize = 14 + 40;

/// One channel mask: its shift and width in bits.
#[derive(Clone, Copy)]
struct Mask {
    shift: u32,
    bits: u32,
}

impl Mask {
    /// A contiguous mask, or `None`.
    fn new(m: u32) -> Option<Self> {
        if m == 0 {
            return Some(Self { shift: 0, bits: 0 });
        }
        let shift = m.trailing_zeros();
        let bits = (m >> shift).trailing_ones();
        ((m >> shift) >> bits == 0).then_some(Self { shift, bits })
    }

    /// The channel's value widened (by bit replication) or narrowed to 8 bits.
    fn get(self, px: u32) -> u8 {
        if self.bits == 0 {
            return 0;
        }
        let v = (px >> self.shift) & ((1u32 << self.bits) - 1);
        if self.bits >= 8 {
            return (v >> (self.bits - 8)) as u8;
        }
        let (mut acc, mut n) = (0u32, 0u32);
        while n < 8 {
            acc = (acc << self.bits) | v;
            n += self.bits;
        }
        (acc >> (n - 8)) as u8
    }
}

/// How a pixel is read.
enum Layout {
    /// B, G, R bytes.
    Bgr24,
    /// A 16- or 32-bit little-endian word and its red, green and blue masks.
    Masked {
        bytes: usize,
        r: Mask,
        g: Mask,
        b: Mask,
    },
    /// 1, 4 or 8 bits of palette index, most significant first.
    Indexed { bits: usize },
}

pub unsafe fn bmp_decode(s: &mut ImageState) -> bool {
    let buf = core::slice::from_raw_parts(s.encoded, s.encoded_used as usize);
    if buf.len() < BMP_HEADER_LEN {
        log(s, b"[img] truncated header");
        return false;
    }
    if buf[0] != BMP_MAGIC[0] || buf[1] != BMP_MAGIC[1] {
        log(s, b"[img] missing BM magic");
        return false;
    }
    let pixel_offset = le_u32(buf, 10) as usize;
    let header_size = le_u32(buf, 14) as usize;
    let src_w = le_i32(buf, 18);
    let src_h_signed = le_i32(buf, 22);
    let bpp = le_u16(buf, 28) as usize;
    let compression = le_u32(buf, 30);

    if header_size < 40 {
        log(s, b"[img] BMP core header not supported");
        return false;
    }
    if src_w <= 0 || src_h_signed == 0 {
        log(s, b"[img] invalid dimensions");
        return false;
    }

    let masks = |n: usize| -> Option<(Mask, Mask, Mask)> {
        if MASKS_AT + 4 * n > buf.len() {
            return None;
        }
        Some((
            Mask::new(le_u32(buf, MASKS_AT))?,
            Mask::new(le_u32(buf, MASKS_AT + 4))?,
            Mask::new(le_u32(buf, MASKS_AT + 8))?,
        ))
    };
    let layout = match (bpp, compression) {
        (24, BI_RGB) => Some(Layout::Bgr24),
        (32, BI_RGB) => Some(Layout::Masked {
            bytes: 4,
            r: Mask { shift: 16, bits: 8 },
            g: Mask { shift: 8, bits: 8 },
            b: Mask { shift: 0, bits: 8 },
        }),
        (16, BI_RGB) => Some(Layout::Masked {
            bytes: 2,
            r: Mask { shift: 10, bits: 5 },
            g: Mask { shift: 5, bits: 5 },
            b: Mask { shift: 0, bits: 5 },
        }),
        (16 | 32, BI_BITFIELDS | BI_ALPHABITFIELDS) => masks(3).map(|(r, g, b)| Layout::Masked {
            bytes: bpp / 8,
            r,
            g,
            b,
        }),
        (1 | 4 | 8, BI_RGB) => Some(Layout::Indexed { bits: bpp }),
        _ => None,
    };
    let Some(layout) = layout else {
        log(s, b"[img] BMP layout not supported (RLE, or bad masks)");
        return false;
    };

    // The colour table of a palette image follows the info header.
    let mut palette = [(0u8, 0u8, 0u8); 256];
    if let Layout::Indexed { bits } = layout {
        let used = le_u32(buf, 46) as usize;
        let n = if used == 0 || used > 1 << bits {
            1 << bits
        } else {
            used
        };
        let at = 14 + header_size;
        if at + 4 * n > buf.len() {
            log(s, b"[img] BMP colour table truncated");
            return false;
        }
        for (i, e) in palette.iter_mut().take(n).enumerate() {
            let p = at + 4 * i;
            *e = (buf[p + 2], buf[p + 1], buf[p]);
        }
    }

    let src_w = src_w as usize;
    let src_h = src_h_signed.unsigned_abs() as usize;
    let bottom_up = src_h_signed > 0;
    let row_stride = (src_w * bpp).div_ceil(32) * 4;
    let needed = pixel_offset + row_stride * src_h;
    if needed > buf.len() {
        log(s, b"[img] pixel data truncated");
        return false;
    }

    let dst_w = s.dst_w as usize;
    let dst_h = s.dst_h as usize;
    if !ensure_pending(s, dst_w, dst_h) {
        return false;
    }

    let pixel_data = &buf[pixel_offset..pixel_offset + row_stride * src_h];

    // stretch only; the root warns at init when fit/fill was asked for.
    let _ = s.scale_mode;

    let mut ymap = Nearest::new(src_h, dst_h);
    let mut xmap = Nearest::new(src_w, dst_w);

    for dy in 0..dst_h {
        let sy_raw = ymap.index();
        // BMP rows run bottom-up unless the height was negative.
        let sy = if bottom_up {
            (src_h - 1).saturating_sub(sy_raw)
        } else {
            sy_raw
        };
        let row = &pixel_data[sy * row_stride..(sy + 1) * row_stride];
        let dst_row_off = dy * dst_w * 2;
        xmap.restart();
        for dx in 0..dst_w {
            let sx = xmap.index();
            let (r, g, b) = match layout {
                Layout::Bgr24 => (row[sx * 3 + 2], row[sx * 3 + 1], row[sx * 3]),
                Layout::Masked { bytes, r, g, b } => {
                    let p = &row[sx * bytes..sx * bytes + bytes];
                    let px = if bytes == 2 {
                        p[0] as u32 | (p[1] as u32) << 8
                    } else {
                        le_u32(p, 0)
                    };
                    (r.get(px), g.get(px), b.get(px))
                }
                Layout::Indexed { bits } => {
                    let bit = sx * bits;
                    let byte = row[bit / 8];
                    let idx = (byte >> (8 - bits - bit % 8)) & ((1u16 << bits) - 1) as u8;
                    palette[idx as usize]
                }
            };
            store_rgb565(s.pending, dst_row_off + dx * 2, r, g, b);
            xmap.advance();
        }
        ymap.advance();
    }

    log_dims(
        s,
        b"[img] decoded ",
        src_w as u32,
        src_h as u32,
        dst_w as u32,
        dst_h as u32,
    );
    true
}
