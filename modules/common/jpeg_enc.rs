//! Baseline sequential JPEG (JFIF) writer, from the `jpeg_enc` clean room's
//! released specification r01 (`.context/clean_room/jpeg_enc/`), cited as
//! `[spec r01 §x]`, and the normative documents it cites, ITU-T T.81 and
//! T.871.
//!
//! One whole frame in, one complete JPEG out (SOI to EOI). An MJPEG frame is
//! the same bytes as a still [spec r01 §11, D-18]: [`JpegWriter::start`]
//! resets every piece of per-frame state, so the writer encodes a sequence of
//! frames with nothing carried between them.
//!
//! Work runs in units of whole MCUs [spec r01 §13.1]: a unit is the headers,
//! up to [`MCUS_PER_UNIT`] MCUs, one optimal Huffman table, or the tail. The
//! state carried between units is the MCU index, the DC predictors, the RST
//! count and the bit accumulator (at most 7 pending bits), so how work is
//! sliced never changes the bytes [spec r01 §13.1, D-21]. Pure,
//! allocation-free (the caller lends the frame, the optimal mode's
//! coefficient store and the unit buffer), integer arithmetic within 32 bits
//! [spec r01 §1.1, §12].

use core::num::NonZeroU32;

/// `subsampling` [spec r01 §3.1, §5.1].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Subsampling {
    S444,
    S422,
    S420,
    Grey,
}

/// `huffman` [spec r01 §3.1, §9].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Huffman {
    /// T.81 Annex K example tables [spec r01 §9.2].
    Standard,
    /// Tables built per frame [spec r01 §9.4].
    Optimal,
}

/// Parameters [spec r01 §3.1].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct JpegParams {
    /// 1..=100 [spec r01 §3.1].
    pub quality: u8,
    pub subsampling: Subsampling,
    /// MCUs per restart interval; 0 for none [spec r01 §8.6].
    pub restart_interval: u16,
    pub huffman: Huffman,
    /// 1..=268435456; the largest `W·H` with `optimal` [spec r01 §3.1, D-19].
    pub optimal_max_pixels: u32,
    pub jfif: bool,
    /// 0..=2 [spec r01 §3.1].
    pub density_units: u8,
    /// 1..=65535 [spec r01 §3.1].
    pub x_density: u16,
    pub y_density: u16,
}

impl JpegParams {
    /// The defaults of [spec r01 §3.1].
    pub const fn defaults() -> Self {
        Self {
            quality: 75,
            subsampling: Subsampling::S420,
            restart_interval: 0,
            huffman: Huffman::Standard,
            optimal_max_pixels: 2_097_152,
            jfif: true,
            density_units: 0,
            x_density: 1,
            y_density: 1,
        }
    }

    /// The ranges of [spec r01 §3.1]; a value outside them is refused, never
    /// clamped [spec r01 §3.2].
    pub const fn valid(&self) -> bool {
        self.quality >= 1
            && self.quality <= 100
            && self.optimal_max_pixels >= 1
            && self.optimal_max_pixels <= MAX_OPTIMAL_PIXELS
            && self.density_units <= 2
            && self.x_density >= 1
            && self.y_density >= 1
    }
}

/// Largest `optimal_max_pixels` [spec r01 §3.1].
pub const MAX_OPTIMAL_PIXELS: u32 = 268_435_456;
/// Largest `W` and `H` [spec r01 §2.1, D-24].
pub const MAX_EDGE: u32 = 16384;
/// The slack `Wp·Hp` may exceed `W·H` by when `W + H ≤ 32768`:
/// `15·32768 + 225` [spec r01 §13.3].
pub const PAD_SLACK: u32 = 491_745;

/// Why a frame is refused [spec r01 §3.3]. No bytes are written for it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FrameError {
    /// `W` or `H` outside 1..16384 [spec r01 §3.3 item 1].
    Dimensions,
    /// The byte length does not match the size and format [§3.3 item 2].
    Length,
    /// `huffman = optimal` and `W·H > optimal_max_pixels` [§3.3 item 3].
    TooLarge,
    /// The lent coefficient store cannot hold the frame [spec r01 §13.3].
    NoRoom,
}

/// MCUs a unit encodes at most [spec r01 §13.1]: a bound on per-unit work.
pub const MCUS_PER_UNIT: u32 = 16;

/// Bytes one MCU can produce at most: 6 blocks of at most 64 symbols of at
/// most 16 code bits and 11 additional bits [spec r01 §7.4, §9.3], every byte
/// stuffed [spec r01 §8.5], plus the carried bits, an alignment byte and an
/// RST marker [spec r01 §8.6].
pub const MCU_MAX: usize = 6 * 2 * (64 * 27 / 8) + 2 + 2 + 2 + 16;

/// Bytes of the headers at most: SOI, APP0, DQT with two tables, SOF0 with
/// three components, DHT with four tables of at most 12 and 162 symbols, DRI
/// and SOS [spec r01 §10]: 613, rounded up.
pub const HEADER_MAX: usize = 640;

/// The unit buffer a writer needs [spec r01 §13.2]: the headers, and at
/// least one MCU. A larger buffer lets a unit hold more MCUs.
pub const fn unit_capacity() -> usize {
    4 * MCU_MAX
}

// ── Constants ───────────────────────────────────────────────────────────

/// Zig-zag order: the natural index of zig-zag index `k` [spec r01 §1.2],
/// T.81 Figure A.6.
pub const ZZ: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, //
    12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28, //
    35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, //
    58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// The forward-DCT matrix `M[k][i]`, 13 fraction bits [spec r01 §6.3].
pub const DCT_M: [[i32; 8]; 8] = [
    [2896, 2896, 2896, 2896, 2896, 2896, 2896, 2896],
    [4017, 3406, 2276, 799, -799, -2276, -3406, -4017],
    [3784, 1567, -1567, -3784, -3784, -1567, 1567, 3784],
    [3406, -799, -4017, -2276, 2276, 4017, 799, -3406],
    [2896, -2896, -2896, 2896, 2896, -2896, -2896, 2896],
    [2276, -4017, 799, 3406, -3406, -799, 4017, -2276],
    [1567, -3784, 3784, -1567, -1567, 3784, -3784, 1567],
    [799, -2276, 3406, -4017, 4017, -3406, 2276, -799],
];

/// Base quantisation table 0, T.81 Table K.1, natural order [spec r01 §7.1].
pub const BASE_LUMA: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, //
    12, 12, 14, 19, 26, 58, 60, 55, //
    14, 13, 16, 24, 40, 57, 69, 56, //
    14, 17, 22, 29, 51, 87, 80, 62, //
    18, 22, 37, 56, 68, 109, 103, 77, //
    24, 35, 55, 64, 81, 104, 113, 92, //
    49, 64, 78, 87, 103, 121, 120, 101, //
    72, 92, 95, 98, 112, 100, 103, 99,
];

/// Base quantisation table 1, T.81 Table K.2, natural order [spec r01 §7.1].
pub const BASE_CHROMA: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, //
    18, 21, 26, 66, 99, 99, 99, 99, //
    24, 26, 56, 99, 99, 99, 99, 99, //
    47, 66, 99, 99, 99, 99, 99, 99, //
    99, 99, 99, 99, 99, 99, 99, 99, //
    99, 99, 99, 99, 99, 99, 99, 99, //
    99, 99, 99, 99, 99, 99, 99, 99, //
    99, 99, 99, 99, 99, 99, 99, 99,
];

/// DC 0, T.81 Table K.3: BITS[1..16] [spec r01 §9.2].
const K3_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
/// DC 1, T.81 Table K.4: BITS[1..16] [spec r01 §9.2].
const K4_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
/// The DC HUFFVAL of both K.3 and K.4 [spec r01 §9.2].
const DC_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
/// AC 0, T.81 Table K.5: BITS[1..16] [spec r01 §9.2].
const K5_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 125];
/// AC 0, T.81 Table K.5: HUFFVAL [spec r01 §9.2].
const K5_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];
/// AC 1, T.81 Table K.6: BITS[1..16] [spec r01 §9.2].
const K6_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 119];
/// AC 1, T.81 Table K.6: HUFFVAL [spec r01 §9.2].
const K6_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0,
    0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
    0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
    0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

/// `Tc << 4 | Th` of the four tables, in DHT order DC 0, AC 0, DC 1, AC 1
/// [spec r01 §10.6].
const TABLE_ID: [u8; 4] = [0x00, 0x10, 0x01, 0x11];

/// Huffman symbol ZRL [spec r01 §8.3].
const ZRL: usize = 0xF0;
/// Huffman symbol EOB [spec r01 §8.3].
const EOB: usize = 0x00;

// ── Pure stages, public for the known-answer vectors ────────────────────

/// RGB to `(Y, Cb, Cr)` by the fixed-point form of [spec r01 §4.2], rounded
/// once half up, Cb and Cr clamped at 255 [spec r01 §4.3, D-3].
#[inline]
pub fn ycc(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (r, g, b) = (r as i32, g as i32, b as i32);
    let y = (19595 * r + 38470 * g + 7471 * b + 32768) >> 16;
    let cb = (-11058 * r - 21710 * g + 32768 * b + 8_421_376) >> 16;
    let cr = (32768 * r - 27439 * g - 5329 * b + 8_421_376) >> 16;
    (y as u8, cb.min(255) as u8, cr.min(255) as u8)
}

/// `Y` alone [spec r01 §4.4].
#[inline]
pub fn luma(r: u8, g: u8, b: u8) -> u8 {
    ((19595 * r as i32 + 38470 * g as i32 + 7471 * b as i32 + 32768) >> 16) as u8
}

/// The forward DCT of an 8×8 block of 8-bit samples (row-major, natural
/// order) to `F8` (output scale 8) [spec r01 §6]. Each accumulator is the
/// exact integer sum of §6.4 and §6.5, formed by the even/odd split that
/// §6.6 permits; the only roundings are the two shifts.
pub fn fdct(p: &[u8; 64]) -> [i32; 64] {
    let mut t = [0i32; 64];
    // Pass 1: rows, level-shifted samples [spec r01 §6.4].
    for y in 0..8 {
        let mut s = [0i32; 8];
        for x in 0..8 {
            s[x] = p[8 * y + x] as i32 - 128;
        }
        let row = dct8(&s);
        for u in 0..8 {
            t[8 * y + u] = (row[u] + 1024) >> 11;
        }
    }
    // Pass 2: columns [spec r01 §6.5].
    let mut f = [0i32; 64];
    for u in 0..8 {
        let mut c = [0i32; 8];
        for y in 0..8 {
            c[y] = t[8 * y + u];
        }
        let col = dct8(&c);
        for v in 0..8 {
            f[8 * v + u] = (col[v] + 2048) >> 12;
        }
    }
    f
}

/// The eight exact accumulators `Σ M[k][i]·s[i]` of one 1-D pass. For even
/// `k`, `M[k][i] = M[k][7−i]`; for odd `k`, `M[k][i] = −M[k][7−i]`
/// [spec r01 §6.3], so the sum over `i` folds to `i < 4` [spec r01 §6.6].
#[inline]
fn dct8(s: &[i32; 8]) -> [i32; 8] {
    let mut e = [0i32; 4];
    let mut o = [0i32; 4];
    for i in 0..4 {
        e[i] = s[i] + s[7 - i];
        o[i] = s[i] - s[7 - i];
    }
    let mut acc = [0i32; 8];
    for k in 0..8 {
        let m = &DCT_M[k];
        let v = if k & 1 == 0 { &e } else { &o };
        acc[k] = m[0] * v[0] + m[1] * v[1] + m[2] * v[2] + m[3] * v[3];
    }
    acc
}

/// One quantisation table at quality `q` (1..=100), natural order
/// [spec r01 §7.2, D-9, D-10].
#[expect(
    clippy::manual_clamp,
    reason = "a quality-scaled table entry held to baseline JPEG's `1..=255` (0 would divide by zero, and 8-bit tables end at 255); `Ord::clamp`'s `min <= max` assertion would bring a panic path the PIC link cannot resolve"
)]
pub fn quant_table(base: &[u8; 64], q: u8) -> [u8; 64] {
    let q = q as u32;
    let mut out = [0u8; 64];
    for (o, &b) in out.iter_mut().zip(base.iter()) {
        let b = b as u32;
        let qv = if q >= 50 {
            (b * (100 - q) + 25) / 50
        } else {
            match NonZeroU32::new(q) {
                Some(d) => (b * 50 + q / 2) / d,
                None => 255,
            }
        };
        *o = qv.max(1).min(255) as u8;
    }
    out
}

/// Quantise `F8` with table entry `Q` given as the divisor `8·Q`: nearest,
/// halves away from zero [spec r01 §7.3, D-7].
#[inline]
pub fn quantise(f8: i32, div8q: NonZeroU32) -> i32 {
    let a = f8.unsigned_abs();
    let m = ((a + div8q.get() / 2) / div8q) as i32;
    if f8 < 0 {
        -m
    } else {
        m
    }
}

/// `cat(v)` [spec r01 §8.4].
#[inline]
fn cat(v: i32) -> u32 {
    let mut a = v.unsigned_abs();
    let mut n = 0;
    while a != 0 {
        n += 1;
        a >>= 1;
    }
    n
}

/// One Huffman table: BITS, HUFFVAL and the codes of §9.3.
#[derive(Clone, Copy)]
pub struct HuffTable {
    /// `BITS[1..16]`.
    pub bits: [u8; 16],
    /// HUFFVAL, `nvals` long.
    pub vals: [u8; 256],
    pub nvals: u16,
    code: [u16; 256],
    size: [u8; 256],
}

impl HuffTable {
    const EMPTY: Self = Self {
        bits: [0; 16],
        vals: [0; 256],
        nvals: 0,
        code: [0; 256],
        size: [0; 256],
    };

    fn set(&mut self, bits: &[u8; 16], vals: &[u8]) {
        self.bits = *bits;
        self.nvals = vals.len() as u16;
        self.vals[..vals.len()].copy_from_slice(vals);
        self.assign();
    }

    /// Code assignment from BITS and HUFFVAL, T.81 Annex C [spec r01 §9.3].
    fn assign(&mut self) {
        self.size = [0; 256];
        self.code = [0; 256];
        let mut code: u32 = 0;
        let mut k = 0usize;
        for l in 1..=16u32 {
            for _ in 0..self.bits[l as usize - 1] {
                let sym = self.vals[k] as usize;
                self.code[sym] = code as u16;
                self.size[sym] = l as u8;
                code += 1;
                k += 1;
            }
            code <<= 1;
        }
    }

    /// The `(code, length)` of `sym`; length 0 when the table lacks it.
    pub fn code_of(&self, sym: u8) -> (u16, u8) {
        (self.code[sym as usize], self.size[sym as usize])
    }

    /// HUFFVAL as a slice.
    pub fn huffval(&self) -> &[u8] {
        &self.vals[..self.nvals as usize]
    }
}

/// Indices `V = 0..=256` of the Annex K.2 procedure [spec r01 §9.4.2].
const NV: usize = 257;

/// Scratch of the optimal-table build [spec r01 §9.4.2–§9.4.5], held in the
/// writer rather than on the stack.
#[derive(Clone, Copy)]
struct Build {
    freq: [u32; NV],
    codesize: [u16; NV],
    others: [i16; NV],
    /// `BITS[L]` for `L = 0..=256` (index 0 unused) [spec r01 §9.4.3].
    bits: [u32; NV],
}

impl Build {
    const ZERO: Self = Self {
        freq: [0; NV],
        codesize: [0; NV],
        others: [-1; NV],
        bits: [0; NV],
    };

    /// The index with the least non-zero frequency, ties to the largest
    /// index, skipping `skip` [spec r01 §9.4.2 steps 1–2].
    fn least(&self, skip: usize) -> Option<usize> {
        let mut best: Option<usize> = None;
        let mut bf = 0u32;
        for v in 0..NV {
            let f = self.freq[v];
            if v == skip || f == 0 {
                continue;
            }
            if best.is_none() || f <= bf {
                best = Some(v);
                bf = f;
            }
        }
        best
    }

    /// Build the table for `counts` into `t` [spec r01 §9.4.2–§9.4.5].
    fn build(&mut self, counts: &[u32; 256], t: &mut HuffTable) {
        *self = Self::ZERO;
        self.freq[..256].copy_from_slice(counts);
        // The reserved code point [spec r01 §9.4.2].
        self.freq[256] = 1;
        // Figure K.1 [spec r01 §9.4.2].
        while let Some(v1) = self.least(NV) {
            let Some(v2) = self.least(v1) else { break };
            self.freq[v1] += self.freq[v2];
            self.freq[v2] = 0;
            let mut e = v1;
            self.codesize[e] += 1;
            while self.others[e] >= 0 {
                e = self.others[e] as usize;
                self.codesize[e] += 1;
            }
            self.others[e] = v2 as i16;
            let mut e = v2;
            self.codesize[e] += 1;
            while self.others[e] >= 0 {
                e = self.others[e] as usize;
                self.codesize[e] += 1;
            }
        }
        // Figure K.2 [spec r01 §9.4.3]: lengths up to 256, not 32 (D-12).
        let mut maxlen = 0usize;
        for v in 0..NV {
            let l = self.codesize[v] as usize;
            if l > 0 {
                self.bits[l] += 1;
                maxlen = maxlen.max(l);
            }
        }
        // Figure K.3 [spec r01 §9.4.4], from the true maximum length.
        let mut i = maxlen;
        while i > 16 {
            while self.bits[i] > 0 {
                let mut j = i - 2;
                while self.bits[j] == 0 {
                    j -= 1;
                }
                self.bits[i] -= 2;
                self.bits[i - 1] += 1;
                self.bits[j + 1] += 2;
                self.bits[j] -= 1;
            }
            i -= 1;
        }
        // Remove the reserved code point [spec r01 §9.4.4].
        let mut i = 16;
        while i > 0 && self.bits[i] == 0 {
            i -= 1;
        }
        if i > 0 {
            self.bits[i] -= 1;
        }
        for l in 1..=16 {
            t.bits[l - 1] = self.bits[l] as u8;
        }
        // Figure K.4 [spec r01 §9.4.5]: by the length before limiting, then
        // by symbol; 256 is never listed.
        let mut n = 0usize;
        for l in 1..=maxlen {
            for v in 0..256 {
                if self.codesize[v] as usize == l {
                    t.vals[n] = v as u8;
                    n += 1;
                }
            }
        }
        t.nvals = n as u16;
        t.assign();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// No frame, or the last one is complete.
    Idle,
    /// `optimal` pass 1: transform, quantise, store, count [spec r01 §9.5].
    Count,
    /// `optimal`: build table `table` [spec r01 §9.4].
    Tables,
    /// SOI to SOS [spec r01 §10.1].
    Header,
    /// The scan, by MCUs [spec r01 §8].
    Scan,
    /// Alignment and EOI [spec r01 §8.7].
    Tail,
}

/// One JPEG frame in progress.
#[derive(Clone, Copy)]
pub struct JpegWriter {
    p: JpegParams,
    w: u32,
    h: u32,
    rgba_in: bool,
    phase: Phase,

    // ── layout [spec r01 §5] ──
    /// MCU size in pixels `MW × MH` [spec r01 §5.2].
    mw: u32,
    mh: u32,
    /// MCUs per row and in all [spec r01 §8.1].
    mcux: u32,
    mcus: u32,
    /// Blocks per MCU [spec r01 §5.1].
    bpm: u32,

    // ── quantisation [spec r01 §7] ──
    /// Tables 0 and 1, natural order.
    qt: [[u8; 64]; 2],
    /// Their divisors `8·Q` [spec r01 §7.3].
    div: [[NonZeroU32; 64]; 2],

    // ── entropy coding [spec r01 §8, §9] ──
    tables: [HuffTable; 4],
    freq: [[u32; 256]; 4],
    build: Build,
    table: u32,
    mcu: u32,
    /// The current MCU's column and row [spec r01 §8.1].
    mcol: u32,
    mrow: u32,
    pred: [i32; 3],
    /// RST markers written, modulo 8 [spec r01 §8.6].
    rst_m: u8,
    /// MCUs left in the current restart interval.
    rst_left: u32,
    acc: u32,
    nbits: u32,

    // ── one MCU of working state [spec r01 §13.2] ──
    /// Full-resolution planes of the MCU, `MW × MH`, Y, Cb, Cr.
    plane: [[u8; 256]; 3],
    /// The MCU's quantised blocks in zig-zag order.
    blk: [[i32; 64]; 6],
}

impl JpegWriter {
    pub const fn new(p: JpegParams) -> Self {
        Self {
            p,
            w: 0,
            h: 0,
            rgba_in: false,
            phase: Phase::Idle,
            mw: 8,
            mh: 8,
            mcux: 0,
            mcus: 0,
            bpm: 1,
            qt: [[1; 64]; 2],
            div: [[NonZeroU32::MIN; 64]; 2],
            tables: [HuffTable::EMPTY; 4],
            freq: [[0; 256]; 4],
            build: Build::ZERO,
            table: 0,
            mcu: 0,
            mcol: 0,
            mrow: 0,
            pred: [0; 3],
            rst_m: 0,
            rst_left: 0,
            acc: 0,
            nbits: 0,
            plane: [[0; 256]; 3],
            blk: [[0; 64]; 6],
        }
    }

    pub fn params(&self) -> JpegParams {
        self.p
    }

    /// `(Hmax·8, Vmax·8, blocks per MCU)` of a layout [spec r01 §5.1].
    const fn layout(s: Subsampling) -> (u32, u32, u32) {
        match s {
            Subsampling::S444 => (8, 8, 3),
            Subsampling::S422 => (16, 8, 4),
            Subsampling::S420 => (16, 16, 6),
            Subsampling::Grey => (8, 8, 1),
        }
    }

    /// Coefficients (`i16`) the `optimal` store needs for a `w`×`h` frame
    /// [spec r01 §13.3]: 64 per block. 0 with `standard`.
    pub const fn coef_len(p: &JpegParams, w: u32, h: u32) -> usize {
        if matches!(p.huffman, Huffman::Standard) {
            return 0;
        }
        let (mw, mh, bpm) = Self::layout(p.subsampling);
        let mx = (w as usize).div_ceil(mw as usize);
        let my = (h as usize).div_ceil(mh as usize);
        mx * my * bpm as usize * 64
    }

    /// Coefficients the `optimal` store needs at most for frames up to
    /// `max_w`×`max_h` under `optimal_max_pixels` [spec r01 §13.3]: the
    /// smaller of the padded size and `c·(N + 491745)`, `c` coefficients per
    /// padded pixel (3, 2, 1.5 or 1).
    pub const fn coef_cap(p: &JpegParams, max_w: u32, max_h: u32) -> usize {
        let by_size = Self::coef_len(p, max_w, max_h);
        let (mw, mh, bpm) = Self::layout(p.subsampling);
        let px = p.optimal_max_pixels as usize + PAD_SLACK as usize;
        let per = (64 * bpm) as usize; // coefficients per MCU
        let area = (mw * mh) as usize; // padded pixels per MCU
        let by_n = (px * per).div_ceil(area);
        if by_n < by_size {
            by_n
        } else {
            by_size
        }
    }

    /// The frame is complete (or none was started).
    pub fn is_idle(&self) -> bool {
        self.phase == Phase::Idle
    }

    /// Begin a frame of `w`×`h` (RGBA8 when `rgba_in`, else RGB565) whose
    /// `frame_len` bytes the caller keeps valid until the writer is idle,
    /// with a coefficient store of `coef_cap` entries. A refused frame
    /// writes nothing [spec r01 §3.3]. Nothing carries over from an earlier
    /// frame [spec r01 §11].
    pub fn start(
        &mut self,
        w: u32,
        h: u32,
        rgba_in: bool,
        frame_len: usize,
        coef_cap: usize,
    ) -> Result<(), FrameError> {
        if !(1..=MAX_EDGE).contains(&w) || !(1..=MAX_EDGE).contains(&h) {
            return Err(FrameError::Dimensions);
        }
        let bpp = if rgba_in { 4 } else { 2 };
        if frame_len != w as usize * h as usize * bpp {
            return Err(FrameError::Length);
        }
        let optimal = self.p.huffman == Huffman::Optimal;
        if optimal && w * h > self.p.optimal_max_pixels {
            return Err(FrameError::TooLarge);
        }
        if Self::coef_len(&self.p, w, h) > coef_cap {
            return Err(FrameError::NoRoom);
        }
        let (mw, mh, bpm) = Self::layout(self.p.subsampling);
        self.w = w;
        self.h = h;
        self.rgba_in = rgba_in;
        self.mw = mw;
        self.mh = mh;
        self.bpm = bpm;
        self.mcux = w.div_ceil(mw);
        self.mcus = self.mcux * h.div_ceil(mh);
        // [spec r01 §7.2].
        self.qt[0] = quant_table(&BASE_LUMA, self.p.quality);
        self.qt[1] = quant_table(&BASE_CHROMA, self.p.quality);
        for t in 0..2 {
            for i in 0..64 {
                self.div[t][i] =
                    NonZeroU32::new(8 * self.qt[t][i] as u32).unwrap_or(NonZeroU32::MIN);
            }
        }
        if optimal {
            self.freq = [[0; 256]; 4];
            self.table = 0;
            self.phase = Phase::Count;
        } else {
            // [spec r01 §9.2, D-11].
            self.tables[0].set(&K3_BITS, &DC_VALS);
            self.tables[1].set(&K5_BITS, &K5_VALS);
            self.tables[2].set(&K4_BITS, &DC_VALS);
            self.tables[3].set(&K6_BITS, &K6_VALS);
            self.phase = Phase::Header;
        }
        self.begin_scan();
        Ok(())
    }

    /// Reset the scan state: MCU 0, predictors, RST count, accumulator.
    fn begin_scan(&mut self) {
        self.mcu = 0;
        self.mcol = 0;
        self.mrow = 0;
        self.pred = [0; 3];
        self.rst_m = 0;
        self.rst_left = self.p.restart_interval as u32;
        self.acc = 0;
        self.nbits = 0;
    }

    /// The tables of the current frame, DC 0, AC 0, DC 1, AC 1 (valid once
    /// the headers are written).
    pub fn tables(&self) -> &[HuffTable; 4] {
        &self.tables
    }

    /// Write the next unit into `out` (at least [`unit_capacity`] bytes) and
    /// return its length, or `None` when the frame is complete. `coef` is the
    /// `optimal` store (empty with `standard`).
    pub fn next_unit(&mut self, frame: &[u8], coef: &mut [i16], out: &mut [u8]) -> Option<usize> {
        match self.phase {
            Phase::Idle => None,
            Phase::Count => {
                let mut n = 0;
                while n < MCUS_PER_UNIT && self.mcu < self.mcus {
                    self.mcu_blocks(frame);
                    self.count_mcu(coef);
                    n += 1;
                }
                if self.mcu == self.mcus {
                    self.phase = Phase::Tables;
                }
                Some(0)
            }
            Phase::Tables => {
                let t = self.table as usize;
                let counts = self.freq[t];
                self.build.build(&counts, &mut self.tables[t]);
                self.table += if self.p.subsampling == Subsampling::Grey && t == 1 {
                    3
                } else {
                    1
                };
                if self.table >= 4 {
                    self.phase = Phase::Header;
                    self.begin_scan();
                }
                Some(0)
            }
            Phase::Header => {
                let n = self.headers(out);
                self.phase = Phase::Scan;
                Some(n)
            }
            Phase::Scan => {
                let mut pos = 0usize;
                let mut n = 0;
                while n < MCUS_PER_UNIT && self.mcu < self.mcus && pos + MCU_MAX <= out.len() {
                    if self.p.huffman == Huffman::Optimal {
                        self.load_mcu(coef);
                    } else {
                        self.mcu_blocks(frame);
                    }
                    self.emit_mcu(out, &mut pos);
                    n += 1;
                }
                if self.mcu == self.mcus {
                    self.phase = Phase::Tail;
                }
                Some(pos)
            }
            Phase::Tail => {
                // [spec r01 §8.7].
                let mut pos = 0;
                self.align(out, &mut pos);
                out[pos] = 0xFF;
                out[pos + 1] = 0xD9;
                self.phase = Phase::Idle;
                Some(pos + 2)
            }
        }
    }

    // ── Headers [spec r01 §10] ───────────────────────────────────────────

    fn headers(&self, out: &mut [u8]) -> usize {
        let grey = self.p.subsampling == Subsampling::Grey;
        let mut o = 0usize;
        let mut put = |b: &[u8]| {
            out[o..o + b.len()].copy_from_slice(b);
            o += b.len();
        };
        // SOI [spec r01 §10.2].
        put(&[0xFF, 0xD8]);
        if self.p.jfif {
            // APP0 [spec r01 §10.3, D-14].
            let (x, y) = (
                self.p.x_density.to_be_bytes(),
                self.p.y_density.to_be_bytes(),
            );
            put(&[
                0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x02,
            ]);
            put(&[self.p.density_units, x[0], x[1], y[0], y[1], 0x00, 0x00]);
        }
        // DQT [spec r01 §10.4].
        let nq: usize = if grey { 1 } else { 2 };
        let lq = (2 + 65 * nq) as u16;
        put(&[0xFF, 0xDB]);
        put(&lq.to_be_bytes());
        for t in 0..nq {
            put(&[t as u8]);
            let mut zz = [0u8; 64];
            for k in 0..64 {
                zz[k] = self.qt[t][ZZ[k] as usize];
            }
            put(&zz);
        }
        // SOF0 [spec r01 §10.5].
        let nf: u8 = if grey { 1 } else { 3 };
        put(&[0xFF, 0xC0]);
        put(&(8 + 3 * nf as u16).to_be_bytes());
        put(&[8]);
        put(&(self.h as u16).to_be_bytes());
        put(&(self.w as u16).to_be_bytes());
        put(&[nf]);
        let y_samp = match self.p.subsampling {
            Subsampling::S444 | Subsampling::Grey => 0x11,
            Subsampling::S422 => 0x21,
            Subsampling::S420 => 0x22,
        };
        put(&[1, y_samp, 0]);
        if !grey {
            put(&[2, 0x11, 1, 3, 0x11, 1]);
        }
        // DHT [spec r01 §10.6].
        let nt = if grey { 2 } else { 4 };
        let mut lh = 2u16;
        for t in &self.tables[..nt] {
            lh += 17 + t.nvals;
        }
        put(&[0xFF, 0xC4]);
        put(&lh.to_be_bytes());
        for (i, t) in self.tables[..nt].iter().enumerate() {
            put(&[TABLE_ID[i]]);
            put(&t.bits);
            put(t.huffval());
        }
        // DRI [spec r01 §10.7].
        if self.p.restart_interval > 0 {
            put(&[0xFF, 0xDD, 0x00, 0x04]);
            put(&self.p.restart_interval.to_be_bytes());
        }
        // SOS [spec r01 §10.8].
        put(&[0xFF, 0xDA]);
        put(&(6 + 2 * nf as u16).to_be_bytes());
        put(&[nf]);
        put(&[1, 0x00]);
        if !grey {
            put(&[2, 0x11, 3, 0x11]);
        }
        put(&[0x00, 0x3F, 0x00]);
        o
    }

    // ── One MCU: samples to quantised blocks [spec r01 §4–§7] ────────────

    /// 8-bit RGB of the padded position `(x, y)` [spec r01 §2.2–§2.4, §5.3].
    #[inline]
    fn rgb(&self, frame: &[u8], x: u32, y: u32) -> (u8, u8, u8) {
        let i = (y.min(self.h - 1) * self.w + x.min(self.w - 1)) as usize;
        if self.rgba_in {
            // Alpha is read and ignored [spec r01 §2.4, D-1].
            (frame[4 * i], frame[4 * i + 1], frame[4 * i + 2])
        } else {
            let v = frame[2 * i] as u32 | (frame[2 * i + 1] as u32) << 8;
            let (r5, g6, b5) = ((v >> 11) & 31, (v >> 5) & 63, v & 31);
            // Left bit replication [spec r01 §2.2, D-2].
            (
                ((r5 << 3) | (r5 >> 2)) as u8,
                ((g6 << 2) | (g6 >> 4)) as u8,
                ((b5 << 3) | (b5 >> 2)) as u8,
            )
        }
    }

    /// Fill `blk` with the current MCU's quantised blocks, zig-zag order, in
    /// coding order [spec r01 §8.1].
    fn mcu_blocks(&mut self, frame: &[u8]) {
        let (mw, mh) = (self.mw, self.mh);
        let x0 = self.mcol * mw;
        let y0 = self.mrow * mh;
        let grey = self.p.subsampling == Subsampling::Grey;
        // Colour conversion of the padded MCU [spec r01 §4, §5.3].
        for y in 0..mh {
            for x in 0..mw {
                let (r, g, b) = self.rgb(frame, x0 + x, y0 + y);
                let i = (y * mw + x) as usize;
                if grey {
                    self.plane[0][i] = luma(r, g, b);
                } else {
                    let (yy, cb, cr) = ycc(r, g, b);
                    self.plane[0][i] = yy;
                    self.plane[1][i] = cb;
                    self.plane[2][i] = cr;
                }
            }
        }
        let mut px = [0u8; 64];
        let mut b = 0usize;
        // Y blocks in raster order within the MCU [spec r01 §8.1].
        for by in 0..mh / 8 {
            for bx in 0..mw / 8 {
                for r in 0..8 {
                    for c in 0..8 {
                        px[8 * r + c] =
                            self.plane[0][((by * 8 + r as u32) * mw + bx * 8 + c as u32) as usize];
                    }
                }
                self.block(&px, 0, b);
                b += 1;
            }
        }
        if grey {
            return;
        }
        // Cb, Cr, box-downsampled [spec r01 §5.4, D-4].
        for comp in 1..3 {
            let p = &self.plane[comp];
            for r in 0..8usize {
                for c in 0..8usize {
                    let w = mw as usize;
                    px[8 * r + c] = match self.p.subsampling {
                        Subsampling::S422 => {
                            ((p[r * w + 2 * c] as u32 + p[r * w + 2 * c + 1] as u32 + 1) >> 1) as u8
                        }
                        Subsampling::S420 => {
                            let (a, d) = (2 * r * w + 2 * c, (2 * r + 1) * w + 2 * c);
                            ((p[a] as u32 + p[a + 1] as u32 + p[d] as u32 + p[d + 1] as u32 + 2)
                                >> 2) as u8
                        }
                        _ => p[r * w + c],
                    };
                }
            }
            self.block(&px, 1, b);
            b += 1;
        }
    }

    /// Transform, quantise with table `tq` and zig-zag one block into
    /// `blk[b]` [spec r01 §6, §7.3, §7.5].
    fn block(&mut self, px: &[u8; 64], tq: usize, b: usize) {
        let f = fdct(px);
        for (k, &n) in ZZ.iter().enumerate() {
            let n = n as usize;
            self.blk[b][k] = quantise(f[n], self.div[tq][n]);
        }
    }

    /// The component (0 Y, 1 Cb, 2 Cr) of block `b` of an MCU.
    #[inline]
    fn comp_of(&self, b: usize) -> usize {
        let ny = (self.bpm - 2 * (self.p.subsampling != Subsampling::Grey) as u32) as usize;
        if b < ny {
            0
        } else {
            1 + b - ny
        }
    }

    /// Count the symbols of the current MCU and store its blocks; advance
    /// to the next MCU [spec r01 §9.4.1, §9.5].
    fn count_mcu(&mut self, coef: &mut [i16]) {
        let base = (self.mcu * self.bpm) as usize * 64;
        for b in 0..self.bpm as usize {
            let c = self.comp_of(b);
            let (dc, ac) = if c == 0 { (0, 1) } else { (2, 3) };
            let blk = self.blk[b];
            for k in 0..64 {
                coef[base + 64 * b + k] = blk[k] as i16;
            }
            let d = blk[0] - self.pred[c];
            self.pred[c] = blk[0];
            self.freq[dc][cat(d) as usize] += 1;
            let mut r = 0u32;
            for &z in &blk[1..] {
                if z == 0 {
                    r += 1;
                    continue;
                }
                while r > 15 {
                    self.freq[ac][ZRL] += 1;
                    r -= 16;
                }
                self.freq[ac][((r << 4) | cat(z)) as usize] += 1;
                r = 0;
            }
            if r > 0 {
                self.freq[ac][EOB] += 1;
            }
        }
        // Restarts reset the predictors here too [spec r01 §9.4.1].
        self.advance();
        if self.restart_due() {
            self.pred = [0; 3];
        }
    }

    /// Step to the next MCU in coding order [spec r01 §8.1].
    fn advance(&mut self) {
        self.mcu += 1;
        self.mcol += 1;
        if self.mcol == self.mcux {
            self.mcol = 0;
            self.mrow += 1;
        }
    }

    /// Whether an RST marker follows the MCU just finished
    /// [spec r01 §8.6]; reloads the interval when it does.
    fn restart_due(&mut self) -> bool {
        if self.p.restart_interval == 0 {
            return false;
        }
        self.rst_left -= 1;
        if self.rst_left > 0 {
            return false;
        }
        self.rst_left = self.p.restart_interval as u32;
        // Never after the last MCU [spec r01 §8.6].
        self.mcu < self.mcus
    }

    /// Load the current MCU's stored blocks [spec r01 §9.5 pass 2].
    fn load_mcu(&mut self, coef: &[i16]) {
        let base = (self.mcu * self.bpm) as usize * 64;
        for b in 0..self.bpm as usize {
            for k in 0..64 {
                self.blk[b][k] = coef[base + 64 * b + k] as i32;
            }
        }
    }

    // ── Entropy coding [spec r01 §8] ─────────────────────────────────────

    /// Append `len` bits of `v`, most significant first; stuff `0x00` after
    /// every `0xFF` [spec r01 §8.5].
    #[inline]
    fn put_bits(&mut self, out: &mut [u8], pos: &mut usize, v: u32, len: u32) {
        self.acc = (self.acc << len) | (v & ((1u32 << len) - 1));
        self.nbits += len;
        while self.nbits >= 8 {
            self.nbits -= 8;
            let byte = (self.acc >> self.nbits) as u8;
            out[*pos] = byte;
            *pos += 1;
            if byte == 0xFF {
                out[*pos] = 0x00;
                *pos += 1;
            }
        }
        self.acc &= (1u32 << self.nbits) - 1;
    }

    /// Complete pending bits with 1-bits [spec r01 §8.5, D-16].
    fn align(&mut self, out: &mut [u8], pos: &mut usize) {
        if self.nbits > 0 {
            let n = 8 - self.nbits;
            self.put_bits(out, pos, (1 << n) - 1, n);
        }
    }

    #[inline]
    fn put_sym(&mut self, out: &mut [u8], pos: &mut usize, t: usize, sym: usize) {
        let code = self.tables[t].code[sym] as u32;
        let len = self.tables[t].size[sym] as u32;
        self.put_bits(out, pos, code, len);
    }

    /// The symbol and its additional bits [spec r01 §8.4].
    #[inline]
    fn put_value(&mut self, out: &mut [u8], pos: &mut usize, v: i32, n: u32) {
        if n > 0 {
            let bits = if v < 0 { v - 1 } else { v };
            self.put_bits(out, pos, bits as u32, n);
        }
    }

    /// Emit the current MCU's blocks, then an RST marker if one is due
    /// [spec r01 §8.2, §8.3, §8.6].
    fn emit_mcu(&mut self, out: &mut [u8], pos: &mut usize) {
        for b in 0..self.bpm as usize {
            let c = self.comp_of(b);
            let (dc, ac) = if c == 0 { (0, 1) } else { (2, 3) };
            let blk = self.blk[b];
            let d = blk[0] - self.pred[c];
            self.pred[c] = blk[0];
            let n = cat(d);
            self.put_sym(out, pos, dc, n as usize);
            self.put_value(out, pos, d, n);
            let mut r = 0u32;
            for &z in &blk[1..] {
                if z == 0 {
                    r += 1;
                    continue;
                }
                while r > 15 {
                    self.put_sym(out, pos, ac, ZRL);
                    r -= 16;
                }
                let n = cat(z);
                self.put_sym(out, pos, ac, ((r << 4) | n) as usize);
                self.put_value(out, pos, z, n);
                r = 0;
            }
            if r > 0 {
                self.put_sym(out, pos, ac, EOB);
            }
        }
        self.advance();
        if self.restart_due() {
            self.align(out, pos);
            out[*pos] = 0xFF;
            out[*pos + 1] = 0xD0 + self.rst_m;
            *pos += 2;
            self.rst_m = (self.rst_m + 1) & 7;
            self.pred = [0; 3];
        }
    }
}
