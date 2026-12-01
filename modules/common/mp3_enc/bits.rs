//! Bitstream assembly [spec r05 §12]: the frame header, CRC, side
//! information (MPEG-1 and LSF/MPEG-2.5 syntax) and main data, and the
//! Info/Xing frame [spec r05 §13].

use super::quant::{region0_end, Coded, LINBITS};
use super::tables::{PAIR_CODES, PAIR_DIM, PAIR_OFF, QUAD_A, QUAD_B, SFB_L};

/// MSB-first bit writer into a zeroed byte slice.
pub struct BitWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> BitWriter<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Bits written so far.
    pub fn bits(&self) -> usize {
        self.pos
    }

    /// Write the low `n` bits of `v` (n ≤ 32), most significant first. The
    /// slice must be zero where it is written.
    pub fn put(&mut self, v: u32, n: u32) {
        let mut left = n;
        while left > 0 {
            let byte = self.pos >> 3;
            let off = (self.pos & 7) as u32;
            let room = 8 - off;
            let take = if left < room { left } else { room };
            let chunk = (v >> (left - take)) & ((1u32 << take) - 1);
            if byte < self.buf.len() {
                self.buf[byte] |= (chunk << (room - take)) as u8;
            }
            self.pos += take as usize;
            left -= take;
        }
    }
}

/// A bit sink: [`BitWriter`] or the main-data ring's writer.
pub trait Bits {
    fn put(&mut self, v: u32, n: u32);
}

impl Bits for BitWriter<'_> {
    fn put(&mut self, v: u32, n: u32) {
        BitWriter::put(self, v, n);
    }
}

/// MSB-first writer into a ring of `2^k` bytes from byte position `start`
/// (a position in the main-data sequence, reduced by `mask`). Whole bytes
/// are stored (not or'ed); the last byte is completed with zero bits by
/// [`RingWriter::finish`].
pub struct RingWriter<'a> {
    ring: &'a mut [u8],
    mask: usize,
    at: u64,
    acc: u32,
    nacc: u32,
    bits: u64,
}

impl<'a> RingWriter<'a> {
    pub fn new(ring: &'a mut [u8], start: u64) -> Self {
        let mask = ring.len() - 1;
        Self {
            ring,
            mask,
            at: start,
            acc: 0,
            nacc: 0,
            bits: 0,
        }
    }

    /// Bits written so far.
    pub fn bits(&self) -> u64 {
        self.bits
    }

    /// Flush the last partial byte, zero-padded.
    pub fn finish(&mut self) {
        if self.nacc > 0 {
            let b = (self.acc << (8 - self.nacc)) as u8;
            self.ring[(self.at as usize) & self.mask] = b;
            self.at += 1;
            self.acc = 0;
            self.nacc = 0;
        }
    }
}

impl Bits for RingWriter<'_> {
    fn put(&mut self, v: u32, n: u32) {
        let mut left = n;
        while left > 0 {
            let take = (8 - self.nacc).min(left);
            let chunk = (v >> (left - take)) & ((1u32 << take) - 1);
            self.acc = (self.acc << take) | chunk;
            self.nacc += take;
            left -= take;
            if self.nacc == 8 {
                self.ring[(self.at as usize) & self.mask] = self.acc as u8;
                self.at += 1;
                self.acc = 0;
                self.nacc = 0;
            }
        }
        self.bits += n as u64;
    }
}

/// The MPEG family of a stream [spec r05 §0.1, §12.1].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Family {
    /// MPEG-1 (32, 44.1, 48 kHz): version `11`, two granules per frame.
    Mpeg1 = 0,
    /// MPEG-2 LSF (16, 22.05, 24 kHz): version `10`, one granule.
    Lsf = 1,
    /// MPEG-2.5 (8, 11.025, 12 kHz): version `00`, the LSF syntax.
    Mpeg25 = 2,
}

/// The frame header fields this encoder varies [spec r05 §12.1, D-37].
#[derive(Clone, Copy)]
pub struct Header {
    pub family: Family,
    pub crc: bool,
    pub bitrate_index: u8,
    /// `sampling_frequency` (0, 1, 2) [spec r05 §4.5].
    pub sfi: u8,
    pub padding: u8,
    /// 0 stereo, 1 joint, 3 mono.
    pub mode: u8,
    pub mode_ext: u8,
}

impl Header {
    pub fn bytes(&self) -> [u8; 4] {
        // 11-bit sync, 2-bit version, layer `01`, `protection_bit`.
        let version: u8 = match self.family {
            Family::Mpeg1 => 0b11,
            Family::Lsf => 0b10,
            Family::Mpeg25 => 0b00,
        };
        [
            0xFF,
            0xE0 | (version << 3) | (0b01 << 1) | if self.crc { 0 } else { 1 },
            (self.bitrate_index << 4) | (self.sfi << 2) | (self.padding << 1),
            // mode, mode_extension, copyright 0, original 1, emphasis 00.
            (self.mode << 6) | (self.mode_ext << 4) | 0x04,
        ]
    }
}

/// The Layer III CRC [spec r05 §12.2]: generator 0x8005, initial 0xFFFF,
/// MSB first, no final inversion.
pub fn crc_8005(crc: u16, data: &[u8]) -> u16 {
    let mut c = crc;
    for &b in data {
        let mut i = 0;
        while i < 8 {
            let bit = ((b >> (7 - i)) & 1) as u16;
            let top = (c >> 15) & 1;
            c <<= 1;
            if (top ^ bit) != 0 {
                c ^= 0x8005;
            }
            i += 1;
        }
    }
    c
}

/// The Info tag's CRC-16 [spec r05 §13.2]: reflected generator 0xA001,
/// initial 0, no final inversion.
pub fn crc_a001(crc: u16, data: &[u8]) -> u16 {
    let mut c = crc;
    for &b in data {
        c ^= b as u16;
        let mut i = 0;
        while i < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xA001
            } else {
                c >> 1
            };
            i += 1;
        }
    }
    c
}

/// Side-information bytes `SI` [spec r05 §3.5, §12.3].
pub const fn si_len(lsf: bool, nch: usize) -> usize {
    match (lsf, nch) {
        (false, 1) => 17,
        (false, _) => 32,
        (true, 1) => 9,
        (true, _) => 17,
    }
}

/// One granule-channel's side information [spec r05 §12.3].
fn gc_side(w: &mut BitWriter, lsf: bool, bt: u8, coded: &Coded) {
    let c = &coded.choice;
    w.put(coded.part2_3_length(), 12);
    w.put(c.big_values as u32, 9);
    w.put(coded.gg as u32, 8);
    w.put(coded.sfc.sfc as u32, if lsf { 9 } else { 4 });
    if bt != 0 {
        w.put(1, 1);
        w.put(bt as u32, 2);
        w.put(0, 1); // mixed_block_flag
        w.put(c.table[0] as u32, 5);
        w.put(c.table[1] as u32, 5);
        w.put(0, 9); // subblock_gain[0..2]
    } else {
        w.put(0, 1);
        w.put(c.table[0] as u32, 5);
        w.put(c.table[1] as u32, 5);
        w.put(c.table[2] as u32, 5);
        w.put(c.r0 as u32, 4);
        w.put(c.r1 as u32, 3);
    }
    if !lsf {
        w.put(0, 1); // preflag
    }
    w.put(0, 1); // scalefac_scale
    w.put(c.c1 as u32, 1);
}

/// Side information [spec r05 §12.3]: `gc[g][c]` and `bt[g]` for `ngr`
/// granules; writes `SI` bytes into `out`, which must be zeroed.
pub fn side_info(
    out: &mut [u8],
    lsf: bool,
    nch: usize,
    mdb: u32,
    bt: &[u8; 2],
    gc: &[[Coded; 2]; 2],
) {
    let mut w = BitWriter::new(out);
    if lsf {
        w.put(mdb, 8);
        w.put(0, if nch == 1 { 1 } else { 2 });
        for coded in gc[0].iter().take(nch) {
            gc_side(&mut w, true, bt[0], coded);
        }
    } else {
        w.put(mdb, 9);
        w.put(0, if nch == 1 { 5 } else { 3 });
        w.put(0, 4 * nch as u32); // scfsi
        for g in 0..2 {
            for coded in gc[g].iter().take(nch) {
                gc_side(&mut w, false, bt[g], coded);
            }
        }
    }
}

fn put_value<W: Bits>(w: &mut W, v: i16, lb: u32) {
    let a = v.unsigned_abs() as u32;
    if lb > 0 && a >= 15 {
        w.put(a - 15, lb);
    }
    if a != 0 {
        w.put((v < 0) as u32, 1);
    }
}

/// The main data of one granule and channel [spec r05 §12.4].
pub fn main_data<W: Bits>(w: &mut W, coded: &Coded, ix: &[i16; 576], bt: u8, ri: usize) {
    // 1. Scale factors, group by group (MPEG-1) or partition by partition.
    let s = &coded.sfc;
    let mut b = 0usize;
    for p in 0..4 {
        for _ in 0..s.nr[p] {
            w.put(coded.sf[b] as u32, s.slen[p] as u32);
            b += 1;
        }
    }
    // 2. Big values, pair by pair.
    let c = &coded.choice;
    let bv2 = 2 * c.big_values as usize;
    let (b1, b2) = if bt == 0 {
        let sfb = &SFB_L[ri];
        (
            (sfb[c.r0 as usize + 1] as usize).min(bv2),
            (sfb[c.r0 as usize + c.r1 as usize + 2] as usize).min(bv2),
        )
    } else {
        (region0_end(bt, ri).min(bv2), bv2)
    };
    let mut p = 0;
    while p < bv2 {
        let t = if p < b1 {
            c.table[0]
        } else if p < b2 {
            c.table[1]
        } else {
            c.table[2]
        } as usize;
        if t != 0 {
            let (x, y) = (ix[p], ix[p + 1]);
            let lb = LINBITS[t] as u32;
            let (mut cx, mut cy) = (x.unsigned_abs() as u32, y.unsigned_abs() as u32);
            if t >= 16 {
                cx = cx.min(15);
                cy = cy.min(15);
            }
            let e = PAIR_CODES[PAIR_OFF[t] as usize + (cx * PAIR_DIM[t] as u32 + cy) as usize];
            w.put(e & 0x00FF_FFFF, e >> 24);
            put_value(w, x, lb);
            put_value(w, y, lb);
        }
        p += 2;
    }
    // 3. Count1 quads.
    let quad = if c.c1 == 1 { &QUAD_B } else { &QUAD_A };
    while p < c.c1end as usize {
        let q = [ix[p], ix[p + 1], ix[p + 2], ix[p + 3]];
        let k = (8 * q[0].unsigned_abs()
            + 4 * q[1].unsigned_abs()
            + 2 * q[2].unsigned_abs()
            + q[3].unsigned_abs()) as usize;
        let e = quad[k];
        w.put(e & 0x00FF_FFFF, e >> 24);
        for &v in &q {
            if v != 0 {
                w.put((v < 0) as u32, 1);
            }
        }
        p += 4;
    }
}

/// The Info/Xing frame's form [spec r05 §13.2, §13.3].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InfoForm {
    Full,
    Streaming,
}

/// What the Info/Xing frame states [spec r05 §13].
#[derive(Clone, Copy)]
pub struct InfoFields {
    pub form: InfoForm,
    pub header: Header,
    /// The frame's size in bytes.
    pub size: usize,
    /// `SI` of the stream.
    pub si: usize,
    /// `Xing` (VBR, ABR) rather than `Info` (CBR).
    pub xing: bool,
    /// The quality field (VBR `100 − 10·q`, else 0).
    pub quality: u32,
    /// `0x10 + method`.
    pub method: u8,
    /// Cutoff in Hz, 0 for none [spec r05 §5.5].
    pub fc: u32,
    /// The bitrate byte (o+140).
    pub bitrate: u16,
    pub frames: u32,
    /// This frame's size plus every audio frame's bytes.
    pub file_bytes: u32,
    /// `spf·F − N − 528`.
    pub padding: u32,
    /// The misc byte (o+144).
    pub misc: u8,
    pub music_crc: u16,
}

/// Write the Info/Xing frame into `out` (at least its size) with the seek
/// table `seek` (full form); its size [spec r05 §13].
pub fn info_frame(f: &InfoFields, seek: &[u8; 100], out: &mut [u8]) -> usize {
    let size = f.size;
    for b in out[..size].iter_mut() {
        *b = 0;
    }
    out[..4].copy_from_slice(&f.header.bytes());
    let o = 4 + f.si;
    out[o..o + 4].copy_from_slice(if f.xing { b"Xing" } else { b"Info" });
    let full = f.form == InfoForm::Full;
    let mut p = o + 8;
    if full {
        out[o + 4..o + 8].copy_from_slice(&0x0000_000Fu32.to_be_bytes());
        out[o + 8..o + 12].copy_from_slice(&f.frames.to_be_bytes());
        out[o + 12..o + 16].copy_from_slice(&f.file_bytes.to_be_bytes());
        out[o + 16..o + 116].copy_from_slice(seek);
        out[o + 116..o + 120].copy_from_slice(&f.quality.to_be_bytes());
        p = o + 120;
    }
    // From the encoder string on; `p` is o+120 (full) or o+8 (streaming).
    out[p..p + 9].copy_from_slice(b"Spectra01");
    out[p + 9] = f.method;
    let lowpass = if f.fc == 0 { 0 } else { (f.fc / 100).min(255) };
    out[p + 10] = lowpass as u8;
    // p+11 … p+19: peak, gains and the byte after them: 0.
    out[p + 20] = f.bitrate.min(255) as u8;
    let pad = if full { f.padding } else { 0 };
    let dp = (528u32 << 12) | (pad & 0xFFF);
    out[p + 21] = (dp >> 16) as u8;
    out[p + 22] = (dp >> 8) as u8;
    out[p + 23] = dp as u8;
    out[p + 24] = f.misc;
    // p+25 … p+27: 0.
    if full {
        out[p + 28..p + 32].copy_from_slice(&f.file_bytes.to_be_bytes());
        out[p + 32..p + 34].copy_from_slice(&f.music_crc.to_be_bytes());
    }
    let tag_crc = crc_a001(0, &out[..p + 34]);
    out[p + 34..p + 36].copy_from_slice(&tag_crc.to_be_bytes());
    size
}
