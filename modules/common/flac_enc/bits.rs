//! Bit packing, the two FLAC CRCs and the frame-header field codes
//! [spec r01 §4.3–§4.8].
//!
//! The FLAC stream is written most significant bit first, multi-byte fields
//! big-endian [spec r01 §0.3; RFC 9639 §5].

/// Big-endian bit packer over a caller's byte buffer. It keeps fewer than
/// 8 pending bits between calls, so a value of up to 32 bits fits its
/// 64-bit accumulator.
#[derive(Clone, Copy)]
pub struct BitWriter {
    acc: u64,
    nbits: u32,
    /// Bytes completed so far.
    pub pos: usize,
}

impl Default for BitWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl BitWriter {
    pub const fn new() -> Self {
        Self {
            acc: 0,
            nbits: 0,
            pos: 0,
        }
    }

    /// Write the low `n` bits of `v` (`n ≤ 32`).
    pub fn put(&mut self, buf: &mut [u8], v: u32, n: u32) {
        if n == 0 {
            return;
        }
        let v = if n == 32 { v } else { v & ((1u32 << n) - 1) };
        self.acc = (self.acc << n) | u64::from(v);
        self.nbits += n;
        while self.nbits >= 8 {
            self.nbits -= 8;
            buf[self.pos] = (self.acc >> self.nbits) as u8;
            self.pos += 1;
        }
    }

    /// Write `v` as an `n`-bit two's complement number (`1 ≤ n ≤ 32`).
    pub fn put_signed(&mut self, buf: &mut [u8], v: i32, n: u32) {
        self.put(buf, v as u32, n);
    }

    /// Write `n` zero bits.
    pub fn zeros(&mut self, buf: &mut [u8], mut n: u32) {
        while n > 0 {
            let k = n.min(32);
            self.put(buf, 0, k);
            n -= k;
        }
    }

    /// Zero bits up to the next byte boundary [RFC 9639 §9.3].
    pub fn align(&mut self, buf: &mut [u8]) {
        if self.nbits > 0 {
            self.put(buf, 0, 8 - self.nbits);
        }
    }
}

/// CRC-8 of the frame header: polynomial x^8 + x^2 + x + 1 (0x07), initial
/// 0, unreflected, no final XOR [spec r01 §4.7; RFC 9639 §9.1.8].
const CRC8_POLY: u8 = 0x07;
/// CRC-16 of the frame: polynomial x^16 + x^15 + x^2 + 1 (0x8005), initial
/// 0, unreflected, no final XOR [spec r01 §4.8; RFC 9639 §9.3].
const CRC16_POLY: u16 = 0x8005;

const CRC8_TABLE: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u8;
        let mut b = 0;
        while b < 8 {
            c = if c & 0x80 != 0 {
                (c << 1) ^ CRC8_POLY
            } else {
                c << 1
            };
            b += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

const CRC16_TABLE: [u16; 256] = {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u16) << 8;
        let mut b = 0;
        while b < 8 {
            c = if c & 0x8000 != 0 {
                (c << 1) ^ CRC16_POLY
            } else {
                c << 1
            };
            b += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

/// CRC-8 of `data` [spec r01 §4.7].
pub fn crc8(data: &[u8]) -> u8 {
    data.iter()
        .fold(0u8, |c, &b| CRC8_TABLE[usize::from(c ^ b)])
}

/// Continue a CRC-16 over `data` [spec r01 §4.8].
pub fn crc16_update(crc: u16, data: &[u8]) -> u16 {
    data.iter().fold(crc, |c, &b| {
        (c << 8) ^ CRC16_TABLE[usize::from((c >> 8) as u8 ^ b)]
    })
}

/// CRC-16 of `data` from the initial value 0.
pub fn crc16(data: &[u8]) -> u16 {
    crc16_update(0, data)
}

/// The coded frame number: the shortest UTF-8-like sequence for `k`
/// (`k < 2^31`, at most 6 bytes) [spec r01 §4.6; RFC 9639 §9.1.5,
/// Table 18]. Returns the bytes used.
pub fn coded_number(k: u32, out: &mut [u8; 6]) -> usize {
    if k < 0x80 {
        out[0] = k as u8;
        return 1;
    }
    // Continuation bytes after the lead: 1 below 2^11, 2 below 2^16, 3
    // below 2^21, 4 below 2^26, else 5 (Table 18).
    let extra = if k < 1 << 11 {
        1
    } else if k < 1 << 16 {
        2
    } else if k < 1 << 21 {
        3
    } else if k < 1 << 26 {
        4
    } else {
        5
    };
    // Lead byte: `extra + 1` one bits, a zero, then the top value bits.
    let lead_ones = (0xFF00u32 >> (extra + 1)) as u8;
    out[0] = lead_ones | (k >> (6 * extra)) as u8;
    for i in 0..extra {
        let shift = 6 * (extra - 1 - i);
        out[1 + i] = 0x80 | ((k >> shift) & 0x3F) as u8;
    }
    1 + extra
}

/// A frame header's trailing field for an uncommon block size or rate.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tail {
    None,
    U8(u8),
    U16(u16),
}

impl Tail {
    pub fn write(self, out: &mut [u8], at: usize) -> usize {
        match self {
            Tail::None => 0,
            Tail::U8(v) => {
                out[at] = v;
                1
            }
            Tail::U16(v) => {
                out[at..at + 2].copy_from_slice(&v.to_be_bytes());
                2
            }
        }
    }
}

/// The rates of RFC 9639 Table 15 with their codes 1–11 [spec r01 §4.4
/// rule 1].
const RATE_TABLE: [(u32, u8); 11] = [
    (88_200, 1),
    (176_400, 2),
    (192_000, 3),
    (8_000, 4),
    (16_000, 5),
    (22_050, 6),
    (24_000, 7),
    (32_000, 8),
    (44_100, 9),
    (48_000, 10),
    (96_000, 11),
];

/// The sample-rate bits of the frame header and their tail, or `None` for
/// a rate outside the FLAC rate set [spec r01 §4.4, D-2, D-3]. Divisions
/// are by the constants 10 and 1000 on a 32-bit value (§5.1).
pub fn rate_code(fs: u32) -> Option<(u8, Tail)> {
    if let Some(&(_, c)) = RATE_TABLE.iter().find(|&&(r, _)| r == fs) {
        return Some((c, Tail::None));
    }
    if fs == 0 {
        return None;
    }
    if fs.is_multiple_of(1000) && fs / 1000 <= 255 {
        return Some((12, Tail::U8((fs / 1000) as u8)));
    }
    if fs <= 65_535 {
        return Some((13, Tail::U16(fs as u16)));
    }
    if fs.is_multiple_of(10) && fs / 10 <= 65_535 {
        return Some((14, Tail::U16((fs / 10) as u16)));
    }
    None
}

/// The common block sizes of RFC 9639 Table 14 with their codes [spec r01
/// §4.5 rule 1].
const BLOCK_TABLE: [(u32, u8); 10] = [
    (192, 1),
    (576, 2),
    (1152, 3),
    (2304, 4),
    (4608, 5),
    (256, 8),
    (512, 9),
    (1024, 10),
    (2048, 11),
    (4096, 12),
];

/// Whether `b` is a common block size of RFC 9639 Table 14.
pub fn is_common_block(b: u32) -> bool {
    BLOCK_TABLE.iter().any(|&(s, _)| s == b)
}

/// The block-size bits for a block of `n` samples and their tail [spec r01
/// §4.5, D-6].
pub fn block_code(n: u32) -> (u8, Tail) {
    if let Some(&(_, c)) = BLOCK_TABLE.iter().find(|&&(s, _)| s == n) {
        (c, Tail::None)
    } else if n <= 256 {
        (6, Tail::U8((n - 1) as u8))
    } else {
        (7, Tail::U16((n - 1) as u16))
    }
}

/// The bit-depth bits for `bps`, or `None` outside D-1's depths [spec r01
/// §4.3; RFC 9639 Table 17].
pub fn depth_code(bps: u32) -> Option<u8> {
    match bps {
        8 => Some(1),
        12 => Some(2),
        16 => Some(4),
        20 => Some(5),
        24 => Some(6),
        _ => None,
    }
}
