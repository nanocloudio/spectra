//! Bit and NAL-unit writers [spec r03 §4.3, §4.4].
//!
//! [`BitWriter`] writes RBSP bits most significant first into a byte sink.
//! Two sinks exist: a plain buffer (parameter sets and SEI, framed later)
//! and [`EpSink`], which applies emulation prevention to every completed
//! byte as it is produced and appends it to the access unit, so the slice
//! data is never held twice.

/// A destination for completed RBSP bytes.
pub trait ByteSink {
    fn byte(&mut self, b: u8);
}

/// A plain byte buffer; `overflow` once a byte did not fit.
pub struct Buf<'a> {
    pub data: &'a mut [u8],
    pub len: usize,
    pub overflow: bool,
}

impl<'a> Buf<'a> {
    pub fn new(data: &'a mut [u8]) -> Self {
        Self {
            data,
            len: 0,
            overflow: false,
        }
    }
}

impl ByteSink for Buf<'_> {
    fn byte(&mut self, b: u8) {
        match self.data.get_mut(self.len) {
            Some(d) => {
                *d = b;
                self.len += 1;
            }
            None => self.overflow = true,
        }
    }
}

/// Emulation prevention into an access-unit buffer [spec r03 §4.3]: a
/// `0x03` before any byte ≤ 3 that follows two zero bytes; the zero count
/// restarts after an inserted `0x03`.
pub struct EpSink<'a> {
    pub data: &'a mut [u8],
    pub len: usize,
    pub zeros: u32,
    pub overflow: bool,
}

impl<'a> EpSink<'a> {
    /// Append at `len` (the RBSP starts after a NAL header written there).
    pub fn new(data: &'a mut [u8], len: usize) -> Self {
        Self {
            data,
            len,
            zeros: 0,
            overflow: false,
        }
    }

    fn raw(&mut self, b: u8) {
        match self.data.get_mut(self.len) {
            Some(d) => {
                *d = b;
                self.len += 1;
            }
            None => self.overflow = true,
        }
    }
}

impl ByteSink for EpSink<'_> {
    fn byte(&mut self, b: u8) {
        if self.zeros >= 2 && b <= 3 {
            self.raw(3);
            self.zeros = 0;
        }
        self.raw(b);
        self.zeros = if b == 0 { self.zeros + 1 } else { 0 };
    }
}

/// MSB-first bit writer over a [`ByteSink`].
pub struct BitWriter<S: ByteSink> {
    pub sink: S,
    pub cur: u32,
    pub n: u32,
}

impl<S: ByteSink> BitWriter<S> {
    pub fn new(sink: S) -> Self {
        Self { sink, cur: 0, n: 0 }
    }

    #[inline]
    pub fn bit(&mut self, b: u32) {
        self.cur = (self.cur << 1) | (b & 1);
        self.n += 1;
        if self.n == 8 {
            self.sink.byte(self.cur as u8);
            self.cur = 0;
            self.n = 0;
        }
    }

    /// `u(n)` [spec r03 §0.3], `n ≤ 32`.
    pub fn put(&mut self, v: u32, n: u32) {
        let mut i = n;
        while i > 0 {
            i -= 1;
            self.bit((v >> i) & 1);
        }
    }

    /// `ue(v)` (H.265 9.2).
    pub fn ue(&mut self, v: u32) {
        let x = v as u64 + 1;
        let len = 63 - x.leading_zeros();
        self.put(0, len);
        let mut i = len + 1;
        while i > 0 {
            i -= 1;
            self.bit(((x >> i) & 1) as u32);
        }
    }

    /// `se(v)` (H.265 9.2.2).
    pub fn se(&mut self, v: i32) {
        let k = if v > 0 {
            (2 * v as i64 - 1) as u32
        } else {
            (-2 * v as i64) as u32
        };
        self.ue(k);
    }

    /// Whether the writer is at a byte boundary.
    pub fn aligned(&self) -> bool {
        self.n == 0
    }

    /// `rbsp_trailing_bits` / `byte_alignment`: a 1, then 0s to a byte
    /// boundary.
    pub fn trailing(&mut self) {
        self.bit(1);
        while self.n != 0 {
            self.bit(0);
        }
    }

    /// 0 bits to a byte boundary.
    pub fn align_zero(&mut self) {
        while self.n != 0 {
            self.bit(0);
        }
    }
}

/// Frame one NAL unit: the 4-byte start code or length prefix, the
/// two-byte header `(type << 1), 0x01`, and the emulation-prevented RBSP
/// [spec r03 §4.3, §4.4]. Returns the end offset, or `None` when `au` is
/// too small.
pub fn write_nal(
    au: &mut [u8],
    at: usize,
    length_prefixed: bool,
    ty: u8,
    rbsp: &[u8],
) -> Option<usize> {
    let head = au.get_mut(at..at + 6)?;
    head[0] = 0;
    head[1] = 0;
    head[2] = 0;
    head[3] = 1;
    head[4] = ty << 1;
    head[5] = 1;
    let mut s = EpSink::new(au, at + 6);
    for &b in rbsp {
        s.byte(b);
    }
    if s.overflow {
        return None;
    }
    let end = s.len;
    if length_prefixed {
        patch_length(au, at, end);
    }
    Some(end)
}

/// Write the big-endian length of the NAL unit framed at `[at, end)` into
/// its 4-byte prefix.
pub fn patch_length(au: &mut [u8], at: usize, end: usize) {
    let n = (end - at - 4) as u32;
    if let Some(p) = au.get_mut(at..at + 4) {
        p.copy_from_slice(&n.to_be_bytes());
    }
}

/// A sink that only counts bytes: the slice-size test of [spec r03 §6.2]
/// runs the closing bins on a copy of the coder through it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Count(pub usize);

impl ByteSink for Count {
    fn byte(&mut self, _b: u8) {
        self.0 += 1;
    }
}
