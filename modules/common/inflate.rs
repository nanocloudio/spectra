//! Streaming zlib / DEFLATE inflater: a pure, resumable, allocation-free
//! core.
//!
//! Implemented in-tree from IETF RFC 1950 (zlib, cited `[RFC1950 x]`) and
//! RFC 1951 (DEFLATE, `[RFC1951 x]`); no inflater source consulted.
//!
//! # Shape
//!
//! [`Inflate::inflate`] takes compressed bytes in any split and fills an
//! output slice, answering how many bytes it took, how many it made, and why
//! it stopped. The caller lends the 32 KiB history window ([`WINDOW_LEN`]
//! bytes) on every call; its contents are the inflater's between calls.
//!
//! Decoding is resumable without a coroutine: each step (a block header, a
//! Huffman symbol with its extra bits, a stored byte, the trailer) is atomic.
//! A step that runs past the bytes offered is rolled back, and the bytes it
//! would have used are left untaken: the caller offers them again with more.
//! A dynamic block header is one step, so the caller must be able to offer
//! about 600 bytes at once. A match is copied out a byte at a time and may
//! stop at the end of the output slice, to go on in the next call.
//!
//! The Adler-32 of the output is checked against the trailer [RFC1950 §2.2].
//!
//! Integer arithmetic within 32 bits; no division.

/// Bytes of history a back-reference may reach [RFC1951 §3.2.5].
pub const WINDOW_LEN: usize = 32768;
const MASK: u32 = WINDOW_LEN as u32 - 1;

/// Why a stream was refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// Not a zlib header: CM ≠ 8, CINFO > 7, or FCHECK fails [RFC1950 §2.2].
    Header,
    /// A preset dictionary (FDICT) is asked for.
    Dictionary,
    /// Block type 3 [RFC1951 §3.2.3].
    BlockType,
    /// A stored block's LEN and NLEN disagree [RFC1951 §3.2.4].
    StoredLength,
    /// Code lengths that make no prefix code, or a code that is not in the
    /// table, or a symbol out of range [RFC1951 §3.2.7].
    Code,
    /// A distance beyond the output so far.
    Distance,
    /// The output's Adler-32 is not the trailer's.
    Adler,
    /// The input ended inside the stream.
    Truncated,
}

/// Why a call returned.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    /// Every byte offered that could be used was used; offer more (the
    /// untaken ones first).
    NeedInput,
    /// The output slice is full.
    OutputFull,
    /// The stream is complete and its trailer checked.
    Done,
    Error(Error),
}

const MAX_BITS: usize = 15;
const FAST_BITS: u32 = 9;

/// A canonical prefix code over up to `N` symbols, decoded LSB-first
/// [RFC1951 §3.1.1, §3.2.2]: a [`FAST_BITS`] lookup for short codes and a
/// length-by-length walk for the rest.
#[derive(Clone, Copy)]
struct Huff<const N: usize> {
    /// `len << 9 | symbol` by the next nine bits; 0 for a longer code.
    fast: [u16; 1 << FAST_BITS],
    count: [u16; MAX_BITS + 1],
    symbol: [u16; N],
}

impl<const N: usize> Huff<N> {
    const EMPTY: Self = Self {
        fast: [0; 1 << FAST_BITS],
        count: [0; MAX_BITS + 1],
        symbol: [0; N],
    };

    /// Build from code lengths (0: unused). `false`: over-subscribed.
    fn build(&mut self, len: &[u8]) -> bool {
        self.count = [0; MAX_BITS + 1];
        for &l in len {
            self.count[l as usize] += 1;
        }
        self.count[0] = 0;
        let mut left = 1i32;
        for l in 1..=MAX_BITS {
            left = (left << 1) - self.count[l] as i32;
            if left < 0 {
                return false;
            }
        }
        let mut offs = [0u16; MAX_BITS + 2];
        for l in 1..=MAX_BITS {
            offs[l + 1] = offs[l] + self.count[l];
        }
        for (s, &l) in len.iter().enumerate() {
            if l != 0 {
                self.symbol[offs[l as usize] as usize] = s as u16;
                offs[l as usize] += 1;
            }
        }
        // The fast table: canonical codes, bit-reversed, replicated.
        self.fast = [0; 1 << FAST_BITS];
        let mut code = 0u32;
        let mut k = 0usize;
        for l in 1..=FAST_BITS as usize {
            for _ in 0..self.count[l] {
                let mut rev = 0u32;
                for b in 0..l {
                    rev |= ((code >> b) & 1) << (l - 1 - b);
                }
                let e = ((l as u16) << 9) | self.symbol[k];
                let mut i = rev as usize;
                while i < 1 << FAST_BITS {
                    self.fast[i] = e;
                    i += 1 << l;
                }
                code += 1;
                k += 1;
            }
            code <<= 1;
        }
        true
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
/// The order code-length code lengths are sent in [RFC1951 §3.2.7].
const CLEN_ORDER: [u8; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

const ADLER_MOD: u32 = 65521;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    ZHeader,
    Block,
    Stored,
    Codes,
    Trailer,
    Done,
    Failed(Error),
}

/// Why a step stopped short.
enum Stop {
    Starved,
    Err(Error),
}

/// The reader over one call's input.
struct Rd<'a> {
    inp: &'a [u8],
    pos: usize,
    at_end: bool,
}

pub struct Inflate {
    phase: Phase,
    /// LSB-first bits not yet used [RFC1951 §3.1.1].
    bitbuf: u32,
    nbits: u32,
    last: bool,
    stored_left: u32,
    match_len: u32,
    match_dist: u32,
    lit: Huff<288>,
    dist: Huff<32>,
    /// Bytes output so far (wrapping; the window index is its low bits).
    total: u32,
    /// The output reached [`WINDOW_LEN`] bytes: every distance is in reach.
    full: bool,
    adler_a: u32,
    adler_b: u32,
}

impl Default for Inflate {
    fn default() -> Self {
        Self::new()
    }
}

impl Inflate {
    pub const fn new() -> Self {
        Self {
            phase: Phase::ZHeader,
            bitbuf: 0,
            nbits: 0,
            last: false,
            stored_left: 0,
            match_len: 0,
            match_dist: 0,
            lit: Huff::EMPTY,
            dist: Huff::EMPTY,
            total: 0,
            full: false,
            adler_a: 1,
            adler_b: 0,
        }
    }

    /// Bytes output so far, modulo 2³².
    pub fn total_out(&self) -> u32 {
        self.total
    }

    /// Inflate from `inp` into `out`. `at_end`: no input follows `inp`.
    /// `window` is at least [`WINDOW_LEN`] bytes. Answers (bytes taken,
    /// bytes made, status).
    pub fn inflate(
        &mut self,
        inp: &[u8],
        at_end: bool,
        window: &mut [u8],
        out: &mut [u8],
    ) -> (usize, usize, Status) {
        let mut rd = Rd {
            inp,
            pos: 0,
            at_end,
        };
        let mut o = 0usize;
        loop {
            // A match under way.
            while self.match_len > 0 && o < out.len() {
                let b = window[(self.total.wrapping_sub(self.match_dist) & MASK) as usize];
                self.emit(b, window, out, &mut o);
                self.match_len -= 1;
            }
            let status = match self.phase {
                Phase::Done => return (rd.pos, o, Status::Done),
                Phase::Failed(e) => return (rd.pos, o, Status::Error(e)),
                _ if o == out.len() && self.phase != Phase::Trailer => Status::OutputFull,
                _ => {
                    let mark = (rd.pos, self.bitbuf, self.nbits);
                    match self.step(&mut rd, window, out, &mut o) {
                        Ok(()) => continue,
                        Err(Stop::Starved) => {
                            (rd.pos, self.bitbuf, self.nbits) = mark;
                            if rd.at_end {
                                self.phase = Phase::Failed(Error::Truncated);
                                Status::Error(Error::Truncated)
                            } else {
                                Status::NeedInput
                            }
                        }
                        Err(Stop::Err(e)) => {
                            self.phase = Phase::Failed(e);
                            Status::Error(e)
                        }
                    }
                }
            };
            return (rd.pos, o, status);
        }
    }

    fn emit(&mut self, b: u8, window: &mut [u8], out: &mut [u8], o: &mut usize) {
        window[(self.total & MASK) as usize] = b;
        out[*o] = b;
        *o += 1;
        self.total = self.total.wrapping_add(1);
        if self.total == WINDOW_LEN as u32 {
            self.full = true;
        }
        // Adler-32 [RFC1950 §8.2], reduced by conditional subtraction.
        self.adler_a += b as u32;
        if self.adler_a >= ADLER_MOD {
            self.adler_a -= ADLER_MOD;
        }
        self.adler_b += self.adler_a;
        if self.adler_b >= ADLER_MOD {
            self.adler_b -= ADLER_MOD;
        }
    }

    // ── Bits ────────────────────────────────────────────────────────────

    fn need(&mut self, rd: &mut Rd, n: u32) -> Result<(), Stop> {
        while self.nbits < n {
            if rd.pos >= rd.inp.len() {
                return Err(Stop::Starved);
            }
            self.bitbuf |= (rd.inp[rd.pos] as u32) << self.nbits;
            rd.pos += 1;
            self.nbits += 8;
        }
        Ok(())
    }

    fn bits(&mut self, rd: &mut Rd, n: u32) -> Result<u32, Stop> {
        if n == 0 {
            return Ok(0);
        }
        self.need(rd, n)?;
        let v = self.bitbuf & ((1u32 << n) - 1);
        self.bitbuf >>= n;
        self.nbits -= n;
        Ok(v)
    }

    /// One symbol of `h` [RFC1951 §3.2.2].
    fn decode<const N: usize>(&mut self, rd: &mut Rd, h: &Huff<N>) -> Result<u16, Stop> {
        // Up to 15 bits, fewer where the stream (validly) ends sooner.
        let _ = self.need(rd, MAX_BITS as u32);
        let e = h.fast[(self.bitbuf & ((1 << FAST_BITS) - 1)) as usize];
        if e != 0 && (e >> 9) as u32 <= self.nbits {
            let l = (e >> 9) as u32;
            self.bitbuf >>= l;
            self.nbits -= l;
            return Ok(e & 511);
        }
        // Longer codes: the canonical walk.
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for l in 1..=MAX_BITS as u32 {
            if l > self.nbits {
                return Err(Stop::Starved);
            }
            code |= ((self.bitbuf >> (l - 1)) & 1) as i32;
            let count = h.count[l as usize] as i32;
            if code - first < count {
                self.bitbuf >>= l;
                self.nbits -= l;
                return Ok(h.symbol[(index + code - first) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(Stop::Err(Error::Code))
    }

    // ── Steps ───────────────────────────────────────────────────────────

    fn step(
        &mut self,
        rd: &mut Rd,
        window: &mut [u8],
        out: &mut [u8],
        o: &mut usize,
    ) -> Result<(), Stop> {
        match self.phase {
            Phase::ZHeader => {
                // CMF, FLG [RFC1950 §2.2].
                let cmf = self.bits(rd, 8)?;
                let flg = self.bits(rd, 8)?;
                if cmf & 15 != 8 || cmf >> 4 > 7 || (cmf << 8 | flg) % 31 != 0 {
                    return Err(Stop::Err(Error::Header));
                }
                if flg & 0x20 != 0 {
                    return Err(Stop::Err(Error::Dictionary));
                }
                self.phase = Phase::Block;
            }
            Phase::Block => {
                if self.last {
                    self.phase = Phase::Trailer;
                    return Ok(());
                }
                let h = self.bits(rd, 3)?;
                match h >> 1 {
                    0 => {
                        // Stored [RFC1951 §3.2.4]: to a byte boundary, LEN, NLEN.
                        let skip = self.nbits & 7;
                        self.bits(rd, skip)?;
                        let len = self.bits(rd, 16)?;
                        let nlen = self.bits(rd, 16)?;
                        if len != !nlen & 0xFFFF {
                            return Err(Stop::Err(Error::StoredLength));
                        }
                        self.stored_left = len;
                        self.phase = Phase::Stored;
                    }
                    1 => {
                        self.fixed();
                        self.phase = Phase::Codes;
                    }
                    2 => {
                        self.dynamic(rd)?;
                        self.phase = Phase::Codes;
                    }
                    _ => return Err(Stop::Err(Error::BlockType)),
                }
                self.last = h & 1 == 1;
            }
            Phase::Stored => {
                if self.stored_left == 0 {
                    self.phase = Phase::Block;
                    return Ok(());
                }
                let b = self.bits(rd, 8)? as u8;
                self.emit(b, window, out, o);
                self.stored_left -= 1;
            }
            Phase::Codes => {
                let lit = self.lit;
                let sym = self.decode(rd, &lit)? as usize;
                if sym < 256 {
                    self.emit(sym as u8, window, out, o);
                } else if sym == 256 {
                    self.phase = Phase::Block;
                } else {
                    let i = sym - 257;
                    if i >= 29 {
                        return Err(Stop::Err(Error::Code));
                    }
                    let len = LEN_BASE[i] as u32 + self.bits(rd, LEN_EXTRA[i] as u32)?;
                    let dist = self.dist;
                    let ds = self.decode(rd, &dist)? as usize;
                    if ds >= 30 {
                        return Err(Stop::Err(Error::Code));
                    }
                    let d = DIST_BASE[ds] as u32 + self.bits(rd, DIST_EXTRA[ds] as u32)?;
                    if !self.full && d > self.total {
                        return Err(Stop::Err(Error::Distance));
                    }
                    self.match_len = len;
                    self.match_dist = d;
                }
            }
            Phase::Trailer => {
                // To a byte boundary, then ADLER32 big-endian [RFC1950 §2.2].
                let skip = self.nbits & 7;
                self.bits(rd, skip)?;
                let mut v = 0u32;
                for _ in 0..4 {
                    v = (v << 8) | self.bits(rd, 8)?;
                }
                if v != (self.adler_b << 16 | self.adler_a) {
                    return Err(Stop::Err(Error::Adler));
                }
                self.phase = Phase::Done;
            }
            Phase::Done | Phase::Failed(_) => {}
        }
        Ok(())
    }

    /// The fixed codes [RFC1951 §3.2.6].
    fn fixed(&mut self) {
        let mut len = [0u8; 288];
        len[..144].fill(8);
        len[144..256].fill(9);
        len[256..280].fill(7);
        len[280..].fill(8);
        self.lit.build(&len);
        self.dist.build(&[5u8; 30]);
    }

    /// A dynamic block's code definitions [RFC1951 §3.2.7], as one step.
    fn dynamic(&mut self, rd: &mut Rd) -> Result<(), Stop> {
        let hlit = self.bits(rd, 5)? as usize + 257;
        let hdist = self.bits(rd, 5)? as usize + 1;
        let hclen = self.bits(rd, 4)? as usize + 4;
        if hlit > 286 || hdist > 30 {
            return Err(Stop::Err(Error::Code));
        }
        let mut cl = [0u8; 19];
        for &k in &CLEN_ORDER[..hclen] {
            cl[k as usize] = self.bits(rd, 3)? as u8;
        }
        let mut clh = Huff::<19>::EMPTY;
        if !clh.build(&cl) {
            return Err(Stop::Err(Error::Code));
        }
        let mut len = [0u8; 286 + 30];
        let n = hlit + hdist;
        let mut i = 0;
        while i < n {
            let sym = self.decode(rd, &clh)?;
            let (v, rep) = match sym {
                0..=15 => (sym as u8, 1),
                16 => {
                    if i == 0 {
                        return Err(Stop::Err(Error::Code));
                    }
                    (len[i - 1], 3 + self.bits(rd, 2)? as usize)
                }
                17 => (0, 3 + self.bits(rd, 3)? as usize),
                _ => (0, 11 + self.bits(rd, 7)? as usize),
            };
            if i + rep > n {
                return Err(Stop::Err(Error::Code));
            }
            len[i..i + rep].fill(v);
            i += rep;
        }
        if len[256] == 0 {
            // No end-of-block code.
            return Err(Stop::Err(Error::Code));
        }
        if !self.lit.build(&len[..hlit]) || !self.dist.build(&len[hlit..n]) {
            return Err(Stop::Err(Error::Code));
        }
        Ok(())
    }
}
