//! Bit writing: fixed-length fields, Exp-Golomb codes (H.264 9.1) and NAL
//! unit framing with emulation prevention (H.264 7.4.1) [spec r01 §4.3].

/// A big-endian bit writer over a caller's buffer. A write past the end sets
/// `overflow` and is dropped; callers size buffers so that it cannot happen
/// for a conforming coding, and treat it as "too large" when it does.
pub struct BitWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
    overflow: bool,
}

impl<'a> BitWriter<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self {
            buf,
            pos: 0,
            overflow: false,
        }
    }

    /// Resume writing at bit `pos` of `buf` (bits before it are kept).
    pub fn at(buf: &'a mut [u8], pos: usize) -> Self {
        Self {
            buf,
            pos,
            overflow: false,
        }
    }

    /// Bits written.
    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn overflow(&self) -> bool {
        self.overflow
    }

    /// Write the low `n` bits of `v`, most significant first (`n ≤ 32`).
    pub fn put(&mut self, v: u32, n: u32) {
        let mut n = n;
        while n > 0 {
            let byte = self.pos >> 3;
            let used = (self.pos & 7) as u32;
            let room = 8 - used;
            let take = if room < n { room } else { n };
            let bits = (v >> (n - take)) & ((1u32 << take) - 1);
            match self.buf.get_mut(byte) {
                Some(b) => {
                    if used == 0 {
                        *b = 0;
                    }
                    *b |= (bits << (room - take)) as u8;
                }
                None => self.overflow = true,
            }
            self.pos += take as usize;
            n -= take;
        }
    }

    pub fn bit(&mut self, b: bool) {
        self.put(b as u32, 1);
    }

    /// ue(v) (H.264 9.1).
    pub fn ue(&mut self, v: u32) {
        let x = v as u64 + 1;
        let len = 64 - x.leading_zeros(); // bits in v + 1
                                          // len − 1 leading zeros, then v + 1 in len bits.
        if len > 32 {
            self.put(0, len - 1);
            self.put((x >> 32) as u32, len - 32);
            self.put(x as u32, 32);
        } else {
            self.put(0, len - 1);
            self.put(x as u32, len);
        }
    }

    /// se(v) (H.264 9.1.1).
    pub fn se(&mut self, v: i32) {
        let k = if v > 0 {
            (v as u32) * 2 - 1
        } else {
            v.unsigned_abs() * 2
        };
        self.ue(k);
    }

    /// Append the first `nbits` bits of `src`.
    pub fn append(&mut self, src: &[u8], nbits: usize) {
        let full = nbits >> 3;
        for &b in &src[..full] {
            self.put(b as u32, 8);
        }
        let rest = (nbits & 7) as u32;
        if rest > 0 {
            self.put((src[full] >> (8 - rest)) as u32, rest);
        }
    }

    /// rbsp_trailing_bits (7.3.2.11): a 1, then 0s to the byte boundary.
    pub fn trailing(&mut self) {
        self.put(1, 1);
        while self.pos & 7 != 0 {
            self.put(0, 1);
        }
    }

    /// Zero bits to the next byte boundary.
    pub fn align_zero(&mut self) {
        while self.pos & 7 != 0 {
            self.put(0, 1);
        }
    }

    /// Bytes holding the bits written so far.
    pub fn bytes(&self) -> usize {
        self.pos.div_ceil(8)
    }
}

/// `ue_len(v)` [spec r01 §0.3]: the length of the Exp-Golomb code of `v`.
pub fn ue_len(v: u32) -> u32 {
    let x = v as u64 + 1;
    2 * (63 - x.leading_zeros()) + 1
}

/// `se_len(v)` [spec r01 §0.3].
pub fn se_len(v: i32) -> u32 {
    if v > 0 {
        ue_len((v as u32) * 2 - 1)
    } else {
        ue_len(v.unsigned_abs() * 2)
    }
}

/// Write one NAL unit into `out` at `at`: a 4-byte start code or a 4-byte
/// big-endian length [spec r01 §4.4], the header byte, then `rbsp` with
/// emulation prevention (7.4.1) [spec r01 §4.3]. Returns the new end, or
/// `None` when `out` is too small.
pub fn write_nal(
    out: &mut [u8],
    at: usize,
    length_prefixed: bool,
    nal_ref_idc: u8,
    nal_type: u8,
    rbsp: &[u8],
) -> Option<usize> {
    let mut p = at + 4;
    *out.get_mut(p)? = (nal_ref_idc << 5) | nal_type;
    p += 1;
    let mut zeros = 0u32;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            *out.get_mut(p)? = 3;
            p += 1;
            zeros = 0;
        }
        *out.get_mut(p)? = b;
        p += 1;
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    let prefix = if length_prefixed {
        ((p - at - 4) as u32).to_be_bytes()
    } else {
        [0, 0, 0, 1]
    };
    out.get_mut(at..at + 4)?.copy_from_slice(&prefix);
    Some(p)
}
