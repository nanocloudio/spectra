//! MD5 [RFC 1321], incremental, for STREAMINFO's checksum of the encoded
//! samples [spec r01 §3.7, D-11]. One 64-byte block of buffer; integer
//! 32-bit word arithmetic only.

/// `T[1 … 64]`, the integer part of 2^32 · |sin(i)| [RFC 1321 §3.4], as
/// the RFC's appendix lists them.
const T: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

/// Per-round rotation amounts, four per round [RFC 1321 §3.4].
const S: [[u32; 4]; 4] = [
    [7, 12, 17, 22],
    [5, 9, 14, 20],
    [4, 11, 16, 23],
    [6, 10, 15, 21],
];

/// The initial MD buffer A, B, C, D [RFC 1321 §3.3].
const INIT: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];

#[derive(Clone, Copy)]
pub struct Md5 {
    state: [u32; 4],
    buf: [u8; 64],
    /// Message length in bytes so far (the bit length is 8 times it).
    len: u64,
}

impl Default for Md5 {
    fn default() -> Self {
        Self::new()
    }
}

impl Md5 {
    pub const fn new() -> Self {
        Self {
            state: INIT,
            buf: [0; 64],
            len: 0,
        }
    }

    /// Process one 16-word block [RFC 1321 §3.4].
    fn block(&mut self, b: &[u8; 64]) {
        let mut x = [0u32; 16];
        for (j, w) in x.iter_mut().enumerate() {
            *w = u32::from_le_bytes([b[4 * j], b[4 * j + 1], b[4 * j + 2], b[4 * j + 3]]);
        }
        let [mut a, mut bb, mut c, mut d] = self.state;
        for i in 0..64 {
            let round = i / 16;
            let (f, k) = match round {
                // F(X,Y,Z) = XY v not(X) Z; k = i.
                0 => ((bb & c) | (!bb & d), i),
                // G(X,Y,Z) = XZ v Y not(Z); k = (1 + 5i) mod 16.
                1 => ((bb & d) | (c & !d), (1 + 5 * i) % 16),
                // H(X,Y,Z) = X xor Y xor Z; k = (5 + 3i) mod 16.
                2 => (bb ^ c ^ d, (5 + 3 * i) % 16),
                // I(X,Y,Z) = Y xor (X v not(Z)); k = 7i mod 16.
                _ => (c ^ (bb | !d), (7 * i) % 16),
            };
            let t = a
                .wrapping_add(f)
                .wrapping_add(x[k])
                .wrapping_add(T[i])
                .rotate_left(S[round][i % 4]);
            a = d;
            d = c;
            c = bb;
            bb = bb.wrapping_add(t);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(bb);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
    }

    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let at = (self.len & 63) as usize;
            let take = (64 - at).min(data.len());
            self.buf[at..at + take].copy_from_slice(&data[..take]);
            self.len = self.len.wrapping_add(take as u64);
            data = &data[take..];
            if at + take == 64 {
                let b = self.buf;
                self.block(&b);
            }
        }
    }

    /// Pad, append the bit length and return the digest, low-order byte of
    /// A first [RFC 1321 §3.1, §3.2, §3.5].
    pub fn finish(mut self) -> [u8; 16] {
        let bits = self.len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.len & 63 != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_le_bytes());
        let mut out = [0u8; 16];
        for (i, w) in self.state.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }
}
