//! zlib / DEFLATE compressor for the `png_enc` clean-room unit.
//!
//! Written by Team B from the released specification
//! `.context/clean_room/png_enc/spec/png_enc_r01_released.md` ("spec r01") and
//! the normative standards it cites (IETF RFC 1950, RFC 1951). Every constant
//! and every decision cites `[spec r01 §x]`. No deflate or zlib implementation
//! source was consulted (`.context/clean_room/png_enc/roster.md`).
//!
//! The output is a pure function of the parameters and the input bytes
//! [spec r01 §1.3]: it never depends on how the input was split across
//! `push` calls, or on how much work each `step` was given. Streaming obeys the
//! lookahead rule of [spec r01 §3.5.5], so holding input back never changes a
//! result.
//!
//! Pure, allocation-free, `unsafe`-free, and 32-bit arithmetic only
//! [spec r01 §6.4] (`tools/ci/pic_link_check.sh`). The state is large (about
//! 600 KiB, dominated by the window and the hash tables of [spec r01 §6.1]), so
//! a module holds it in its heap arena, not on a stack.

/// Compressor presets [spec r01 §1.4 `level`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Store,
    Fast,
    Default,
    Max,
}

impl Level {
    /// `FLEVEL` of the zlib header [spec r01 §2.2, D-3].
    pub const fn flevel(self) -> u32 {
        match self {
            Level::Store => 0,
            Level::Fast => 1,
            Level::Default => 2,
            Level::Max => 3,
        }
    }
}

/// One preset's search parameters [spec r01 §3.4, D-6].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Preset {
    hash_bits: u32,
    max_chain: u32,
    nice_len: u32,
    lazy: bool,
    lazy_limit: u32,
}

const fn preset(level: Level) -> Preset {
    match level {
        // [spec r01 §3.4]: fast (13, 4, 16, greedy).
        Level::Fast => Preset {
            hash_bits: 13,
            max_chain: 4,
            nice_len: 16,
            lazy: false,
            lazy_limit: 0,
        },
        // [spec r01 §3.4]: default (15, 64, 128, lazy 32).
        Level::Default => Preset {
            hash_bits: 15,
            max_chain: 64,
            nice_len: 128,
            lazy: true,
            lazy_limit: 32,
        },
        // [spec r01 §3.4]: max (15, 1024, 258, lazy 258).
        Level::Max => Preset {
            hash_bits: 15,
            max_chain: 1024,
            nice_len: 258,
            lazy: true,
            lazy_limit: 258,
        },
        // `store` builds no symbols [spec r01 §3.3]; never consulted.
        Level::Store => Preset {
            hash_bits: 15,
            max_chain: 0,
            nice_len: 0,
            lazy: false,
            lazy_limit: 0,
        },
    }
}

/// Symbols in a block before it closes [spec r01 §3.4 `S_MAX`].
const S_MAX: u32 = 16384;
/// Span after which a block closes [spec r01 §3.4 `R_MAX`].
const R_MAX: u32 = 32768;
/// Minimum and maximum match lengths [spec r01 §3.1; RFC 1951 §3.2.5].
const MIN_MATCH: u32 = 3;
const MAX_MATCH: u32 = 258;
/// Lookahead a streaming search needs before `best(p)` may run:
/// `d[p .. p+259)` [spec r01 §3.5.5].
const LOOKAHEAD: u32 = 259;
/// Largest stored-block piece for `store` [spec r01 §3.3, D-5].
const STORE_PIECE: u32 = 65535;
/// Adler-32 modulus, the largest prime below 2^16 [spec r01 §2.3].
const ADLER_MOD: u32 = 65521;
/// Multiplicative hash constant `0x9E3779B1` [spec r01 §3.5.1, D-7].
const HASH_MUL: u32 = 2_654_435_761;

/// Literal/length and distance alphabet sizes [RFC 1951 §3.2.5–§3.2.7;
/// spec r01 §3.8, §3.9].
const NUM_LL: usize = 286;
const NUM_D: usize = 30;
const NUM_CL: usize = 19;
/// End-of-block symbol [spec r01 §3.8].
const EOB: usize = 256;
/// Code-length limits Λ [spec r01 §3.9].
const LIMIT_LL: usize = 15;
const LIMIT_CL: usize = 7;
/// Code-length alphabet order `CLORD` [spec r01 §3.2.4].
const CLORD: [usize; NUM_CL] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Window buffer, sized well above the 33 284 bytes every access needs
/// [spec r01 §6.1 "Window derivation"]; the slack is input staged ahead of
/// processing. A power of two above `STORE_PIECE + 1` so `store` can hold a
/// whole piece plus the byte that proves it is not the last.
const WIN_CAP: usize = 131_072;
/// Hash heads: `2^hash_bits` for the largest preset [spec r01 §6.1].
const HEADS: usize = 1 << 15;
/// Hash links: one per window position, `Wsz ≤ 32768` [spec r01 §6.1].
const LINKS: usize = 1 << 15;
/// No position.
const NONE: u32 = u32::MAX;
/// Compressed output of one block, written whole before it is drained: at
/// most its stored cost, `8·33025 + 42` bits, or a `store` piece of
/// `65535 + 5` bytes [spec r01 §3.8 "Range", §3.3], plus the zlib header and
/// trailer.
const STAGING: usize = 66 * 1024;

/// Length code table [spec r01 §3.2.1]: `(code, extra bits, base)` for
/// lengths 3..=258, indexed by `L − 3`.
const LEN_TABLE: [(u16, u8, u16); 256] = build_len_table();

const fn build_len_table() -> [(u16, u8, u16); 256] {
    let mut t = [(0u16, 0u8, 0u16); 256];
    let mut code = 257u32;
    while code <= 285 {
        let i = code - 257;
        // Closed form of [spec r01 §3.2.1].
        let (extra, base, last) = if code == 285 {
            (0u32, 258u32, 258u32)
        } else if i < 8 {
            (0, i + 3, i + 3)
        } else {
            let e = (i - 4) / 4;
            let base = ((4 + (i % 4)) << e) + 3;
            let last = if code == 284 {
                257
            } else {
                base + (1 << e) - 1
            };
            (e, base, last)
        };
        let mut l = base;
        while l <= last {
            t[(l - 3) as usize] = (code as u16, extra as u8, base as u16);
            l += 1;
        }
        code += 1;
    }
    t
}

/// Distance code bases and extra bits [spec r01 §3.2.2].
const DIST_TABLE: [(u8, u16); NUM_D] = build_dist_table();

const fn build_dist_table() -> [(u8, u16); NUM_D] {
    let mut t = [(0u8, 0u16); NUM_D];
    let mut c = 0u32;
    while c < NUM_D as u32 {
        // Closed form of [spec r01 §3.2.2].
        t[c as usize] = if c < 4 {
            (0, (c + 1) as u16)
        } else {
            let e = (c - 2) / 2;
            (e as u8, (((2 + (c % 2)) << e) + 1) as u16)
        };
        c += 1;
    }
    t
}

/// Distance code of `d` (1..=32768): the last code whose base is ≤ `d`.
fn dist_code(d: u32) -> usize {
    let mut c = NUM_D - 1;
    while DIST_TABLE[c].1 as u32 > d {
        c -= 1;
    }
    c
}

/// Fixed literal/length code lengths [spec r01 §3.2.3].
const fn fixed_ll_len(sym: usize) -> u8 {
    if sym <= 143 {
        8
    } else if sym <= 255 {
        9
    } else if sym <= 279 {
        7
    } else {
        8
    }
}

/// Literal/length symbols the fixed code is defined over: 0..=287
/// [spec r01 §3.2.3].
const FIXED_LL: usize = 288;

/// Fixed distance code length [spec r01 §3.2.3].
const FIXED_D_LEN: u8 = 5;

/// Why a parameter set is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamError {
    /// `window_bits` outside 8..=15 [spec r01 §1.4].
    WindowBits,
}

/// Progress of `step`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// More work is possible now; call `step` again.
    Working,
    /// Waiting for input (`push`) or for the end of input (`finish`).
    NeedInput,
    /// Waiting for the caller to drain `output`.
    NeedDrain,
    /// The zlib datastream is complete, trailer included, and drained
    /// output may still be pending in `output`.
    Done,
}

/// LSB-first bit writer into the staging buffer [spec r01 §3.12].
#[derive(Clone, Copy)]
struct Bits {
    buf: u32,
    n: u32,
}

/// The compressor.
pub struct Deflate {
    level: Level,
    p: Preset,
    wsz: u32,
    // ── input window ──
    win: [u8; WIN_CAP],
    /// Absolute position of `win[0]`.
    base: u32,
    /// Absolute end of the bytes pushed so far.
    avail: u32,
    /// `finish` was called: `avail` is the input length `n`.
    ended: bool,
    adler_s1: u32,
    adler_s2: u32,
    // ── LZ state ──
    /// Next position to code.
    pos: u32,
    /// Next position to insert into the hash chains.
    inserted: u32,
    heads: [u32; HEADS],
    links: [u32; LINKS],
    // ── the current block ──
    block_start: u32,
    syms: [u32; S_MAX as usize],
    nsyms: u32,
    f_ll: [u32; NUM_LL],
    f_d: [u32; NUM_D],
    /// Extra bits of the block's matches [spec r01 §3.8 `X`].
    extra_bits: u32,
    // ── Huffman scratch [spec r01 §3.9–§3.11] ──
    len_ll: [u8; NUM_LL],
    len_d: [u8; NUM_D],
    code_ll: [u16; NUM_LL],
    code_d: [u16; NUM_D],
    len_cl: [u8; NUM_CL],
    code_cl: [u16; NUM_CL],
    rle: [(u8, u8); NUM_LL + NUM_D],
    nrle: usize,
    pm: PackageMerge,
    // ── output ──
    bits: Bits,
    staging: [u8; STAGING],
    out_len: usize,
    out_read: usize,
    header_done: bool,
    final_done: bool,
    trailer_done: bool,
}

impl Deflate {
    /// A compressor ready for one zlib datastream. Construct it in place (a
    /// heap allocation) and call `reset`; this constructor exists for tests
    /// and for callers with a large stack.
    pub fn new(level: Level, window_bits: u32) -> Result<Self, ParamError> {
        let mut d = Deflate {
            level,
            p: preset(level),
            wsz: 0,
            win: [0; WIN_CAP],
            base: 0,
            avail: 0,
            ended: false,
            adler_s1: 1,
            adler_s2: 0,
            pos: 0,
            inserted: 0,
            heads: [NONE; HEADS],
            links: [NONE; LINKS],
            block_start: 0,
            syms: [0; S_MAX as usize],
            nsyms: 0,
            f_ll: [0; NUM_LL],
            f_d: [0; NUM_D],
            extra_bits: 0,
            len_ll: [0; NUM_LL],
            len_d: [0; NUM_D],
            code_ll: [0; NUM_LL],
            code_d: [0; NUM_D],
            len_cl: [0; NUM_CL],
            code_cl: [0; NUM_CL],
            rle: [(0, 0); NUM_LL + NUM_D],
            nrle: 0,
            pm: PackageMerge::new(),
            bits: Bits { buf: 0, n: 0 },
            staging: [0; STAGING],
            out_len: 0,
            out_read: 0,
            header_done: false,
            final_done: false,
            trailer_done: false,
        };
        d.reset(level, window_bits)?;
        Ok(d)
    }

    /// Start a new, independent zlib datastream [spec r01 §2.1]. Every field
    /// that the output depends on is reinitialised; buffers' contents are
    /// not needed again.
    pub fn reset(&mut self, level: Level, window_bits: u32) -> Result<(), ParamError> {
        if !(8..=15).contains(&window_bits) {
            return Err(ParamError::WindowBits);
        }
        self.level = level;
        self.p = preset(level);
        self.wsz = 1 << window_bits;
        self.base = 0;
        self.avail = 0;
        self.ended = false;
        // Adler-32 starts at s1 = 1, s2 = 0 [spec r01 §2.3].
        self.adler_s1 = 1;
        self.adler_s2 = 0;
        self.pos = 0;
        self.inserted = 0;
        self.heads = [NONE; HEADS];
        self.block_start = 0;
        self.clear_block();
        self.bits = Bits { buf: 0, n: 0 };
        self.out_len = 0;
        self.out_read = 0;
        self.header_done = false;
        self.final_done = false;
        self.trailer_done = false;
        // The header depends only on the parameters [spec r01 §2.2, D-4].
        let cinfo = window_bits - 8;
        let cmf = (cinfo << 4) | 8;
        let v = cmf * 256 + level.flevel() * 64;
        let fcheck = (31 - (v % 31)) % 31;
        let flg = (level.flevel() << 6) | fcheck;
        self.staging[0] = cmf as u8;
        self.staging[1] = flg as u8;
        self.out_len = 2;
        self.header_done = true;
        Ok(())
    }

    fn clear_block(&mut self) {
        self.nsyms = 0;
        self.f_ll = [0; NUM_LL];
        self.f_d = [0; NUM_D];
        self.extra_bits = 0;
    }

    /// Bytes `push` would accept now.
    pub fn room(&self) -> usize {
        if self.ended {
            return 0;
        }
        let keep = self.keep_from();
        WIN_CAP - (self.avail - keep) as usize
    }

    /// The oldest absolute position the window must still hold: the start
    /// of the open block (stored option, [spec r01 §3.8]) and the reach of
    /// matches from the next position [spec r01 §3.5.2].
    fn keep_from(&self) -> u32 {
        let reach = self.pos.saturating_sub(self.wsz);
        if self.block_start < reach {
            self.block_start
        } else {
            reach
        }
    }

    /// Append input bytes, returning how many were accepted (fewer when the
    /// window is full: drain output and `step`, then push the rest).
    pub fn push(&mut self, data: &[u8]) -> usize {
        if self.ended {
            return 0;
        }
        let keep = self.keep_from();
        if self.avail - self.base + data.len() as u32 > WIN_CAP as u32 && keep > self.base {
            // Slide: drop bytes before `keep`.
            let shift = (keep - self.base) as usize;
            let used = (self.avail - self.base) as usize;
            self.win.copy_within(shift..used, 0);
            self.base = keep;
        }
        let free = WIN_CAP - (self.avail - self.base) as usize;
        let n = data.len().min(free);
        let at = (self.avail - self.base) as usize;
        self.win[at..at + n].copy_from_slice(&data[..n]);
        // Adler-32 over the uncompressed bytes [spec r01 §2.3], reduced by
        // conditional subtraction: each step adds less than the modulus, so
        // one subtraction keeps each sum in range and no division runs.
        for &b in &data[..n] {
            self.adler_s1 += b as u32;
            if self.adler_s1 >= ADLER_MOD {
                self.adler_s1 -= ADLER_MOD;
            }
            self.adler_s2 += self.adler_s1;
            if self.adler_s2 >= ADLER_MOD {
                self.adler_s2 -= ADLER_MOD;
            }
        }
        self.avail += n as u32;
        n
    }

    /// No more input: `avail` is now `n`.
    pub fn finish(&mut self) {
        self.ended = true;
    }

    /// Compressed bytes ready to drain.
    pub fn output(&self) -> &[u8] {
        &self.staging[self.out_read..self.out_len]
    }

    /// Mark `n` bytes of `output` drained.
    pub fn consume(&mut self, n: usize) {
        self.out_read = (self.out_read + n).min(self.out_len);
        if self.out_read == self.out_len {
            self.out_read = 0;
            self.out_len = 0;
        }
    }

    /// Whether the whole datastream has been produced and drained.
    pub fn is_drained_done(&self) -> bool {
        self.trailer_done && self.out_len == 0
    }

    /// Advance, doing at most `budget` units of work (positions coded or
    /// blocks written). The result never depends on the budget.
    pub fn step(&mut self, budget: u32) -> Progress {
        if self.trailer_done {
            return Progress::Done;
        }
        if self.level == Level::Store {
            return self.step_store();
        }
        let mut work = 0;
        while work < budget {
            let n_known = self.avail;
            let more_symbols = self.pos < n_known;
            if !more_symbols && !self.ended {
                return Progress::NeedInput;
            }
            if more_symbols && !self.ended && n_known - self.pos < LOOKAHEAD {
                return Progress::NeedInput;
            }
            if !more_symbols {
                // End of input: close the final block, then the trailer.
                if !self.final_done {
                    if self.out_len != 0 {
                        return Progress::NeedDrain;
                    }
                    self.close_block(true);
                    self.final_done = true;
                }
                return self.write_trailer();
            }
            // A symbol follows: close the block first if it is full
            // [spec r01 §3.7].
            if self.nsyms == S_MAX || self.pos - self.block_start >= R_MAX {
                if self.out_len != 0 {
                    return Progress::NeedDrain;
                }
                self.close_block(false);
                work += 1;
                continue;
            }
            self.code_one();
            work += 1;
        }
        Progress::Working
    }

    /// The `store` preset [spec r01 §3.3].
    fn step_store(&mut self) -> Progress {
        if self.final_done {
            return self.write_trailer();
        }
        let buffered = self.avail - self.block_start;
        // A full piece may go out only once a further byte proves it is not
        // the last [spec r01 §3.3 "Streaming consequence"].
        let full = buffered > STORE_PIECE;
        if !full && !self.ended {
            return Progress::NeedInput;
        }
        if self.out_len != 0 {
            return Progress::NeedDrain;
        }
        let piece = if full { STORE_PIECE } else { buffered };
        let last = !full;
        // Every block starts byte-aligned here: header and pad are one
        // byte, `01` for the last block and `00` otherwise [spec r01 §3.3].
        self.put_bits(u32::from(last), 1);
        self.put_bits(0, 2);
        self.write_stored_body(self.block_start, piece);
        self.block_start += piece;
        // The stored bytes are no longer needed: let the window slide.
        self.pos = self.block_start;
        if last {
            self.final_done = true;
        }
        Progress::Working
    }

    fn write_trailer(&mut self) -> Progress {
        if !self.trailer_done {
            if STAGING - self.out_len < 5 {
                return Progress::NeedDrain;
            }
            // Pad to a byte, then Adler-32 big-endian [spec r01 §2.4].
            self.flush_bits_to_byte();
            let adler = (self.adler_s2 << 16) | self.adler_s1;
            for b in adler.to_be_bytes() {
                self.put_byte(b);
            }
            self.trailer_done = true;
        }
        Progress::Done
    }

    // ── match finding [spec r01 §3.5] ──

    fn byte(&self, abs: u32) -> u8 {
        self.win[(abs - self.base) as usize]
    }

    /// `h(p)` [spec r01 §3.5.1]. Requires `p + 3 ≤ n`.
    fn hash(&self, p: u32) -> u32 {
        let v =
            self.byte(p) as u32 | (self.byte(p + 1) as u32) << 8 | (self.byte(p + 2) as u32) << 16;
        v.wrapping_mul(HASH_MUL) >> (32 - self.p.hash_bits)
    }

    /// Insert every position below `upto` into the chains, in increasing
    /// order [spec r01 §3.5.2 realisation note]. Positions with no hash
    /// (`q + 3 > n`) are never candidates.
    fn insert_upto(&mut self, upto: u32) {
        while self.inserted < upto {
            let q = self.inserted;
            if q + MIN_MATCH <= self.avail {
                let h = self.hash(q) as usize;
                self.links[(q & (self.wsz - 1)) as usize] = self.heads[h];
                self.heads[h] = q;
            }
            self.inserted += 1;
        }
    }

    /// `best(p)` [spec r01 §3.5.4]: `(L, D)`, or `(0, 0)`.
    fn best(&mut self, p: u32) -> (u32, u32) {
        let n = self.avail;
        if p + MIN_MATCH > n {
            return (0, 0);
        }
        self.insert_upto(p);
        // `len(p, q) ≤ min(258, n − p)` [spec r01 §3.5.3]. Before the end
        // is known, the lookahead rule guarantees `n − p ≥ 259`.
        let limit = (n - p).min(MAX_MATCH);
        let (mut best_l, mut best_d) = (0u32, 0u32);
        let mut cand = self.heads[self.hash(p) as usize];
        let mut examined = 0;
        while cand != NONE && examined < self.p.max_chain {
            if p - cand > self.wsz {
                break;
            }
            examined += 1;
            let mut l = 0;
            while l < limit && self.byte(cand + l) == self.byte(p + l) {
                l += 1;
            }
            // Strictly greater: ties keep the earlier, nearer candidate
            // [spec r01 §3.5.4].
            if l > best_l {
                best_l = l;
                best_d = p - cand;
                if l >= self.p.nice_len {
                    break;
                }
            }
            cand = self.links[(cand & (self.wsz - 1)) as usize];
        }
        if best_l < MIN_MATCH {
            (0, 0)
        } else {
            (best_l, best_d)
        }
    }

    /// One turn of the selection loop [spec r01 §3.6].
    fn code_one(&mut self) {
        let p = self.pos;
        let n = self.avail;
        let (l, d) = self.best(p);
        if l < MIN_MATCH {
            self.add_literal(self.byte(p));
            return;
        }
        if self.p.lazy && l < self.p.lazy_limit && p + 1 < n {
            let (l2, _) = self.best(p + 1);
            // Strictly longer only; a tie keeps the match at p
            // [spec r01 §3.6].
            if l2 > l {
                self.add_literal(self.byte(p));
                return;
            }
        }
        self.add_match(l, d);
    }

    fn add_literal(&mut self, b: u8) {
        self.syms[self.nsyms as usize] = b as u32;
        self.nsyms += 1;
        self.f_ll[b as usize] += 1;
        self.pos += 1;
    }

    fn add_match(&mut self, l: u32, d: u32) {
        // A match packs as (L − 3, D − 1) [spec r01 §6.1 "Symbol buffer"].
        self.syms[self.nsyms as usize] = 0x8000_0000 | ((l - 3) << 15) | (d - 1);
        self.nsyms += 1;
        let (lc, lx, _) = LEN_TABLE[(l - 3) as usize];
        let dc = dist_code(d);
        self.f_ll[lc as usize] += 1;
        self.f_d[dc] += 1;
        self.extra_bits += lx as u32 + DIST_TABLE[dc].0 as u32;
        self.pos += l;
    }

    // ── block close [spec r01 §3.8–§3.11] ──

    fn close_block(&mut self, last: bool) {
        let span = self.pos - self.block_start;
        // Exactly one end-of-block [spec r01 §3.8 `f_LL`].
        self.f_ll[EOB] = 1;

        // Dynamic lengths are computed for every block [spec r01 §3.8].
        self.pm.lengths(&self.f_ll, LIMIT_LL, &mut self.len_ll);
        self.pm.lengths(&self.f_d, LIMIT_LL, &mut self.len_d);
        let hlit = 1 + last_nonzero(&self.len_ll).max(256);
        let hdist = (1 + last_nonzero(&self.len_d)).max(1);
        self.build_rle(hlit, hdist);
        let mut f_cl = [0u32; NUM_CL];
        for &(sym, _) in &self.rle[..self.nrle] {
            f_cl[sym as usize] += 1;
        }
        self.pm.lengths(&f_cl, LIMIT_CL, &mut self.len_cl);
        let mut hclen = 4;
        for (k, &s) in CLORD.iter().enumerate() {
            if self.len_cl[s] > 0 {
                hclen = hclen.max(k + 1);
            }
        }

        // Costs in bits [spec r01 §3.8].
        let pad = (8 - ((self.bits.n + 3) % 8)) % 8;
        let cost_s = 3 + pad + 32 + 8 * span;
        let mut cost_f = 3 + self.extra_bits;
        let mut cost_y = 3 + 5 + 5 + 4 + 3 * hclen as u32 + self.extra_bits;
        for c in 0..NUM_LL {
            cost_f += self.f_ll[c] * fixed_ll_len(c) as u32;
            cost_y += self.f_ll[c] * self.len_ll[c] as u32;
        }
        for c in 0..NUM_D {
            cost_f += self.f_d[c] * FIXED_D_LEN as u32;
            cost_y += self.f_d[c] * self.len_d[c] as u32;
        }
        for &(sym, _) in &self.rle[..self.nrle] {
            cost_y += self.len_cl[sym as usize] as u32 + rle_extra_bits(sym);
        }

        // Smallest wins; ties: stored, then fixed, then dynamic [D-10].
        let bfinal = u32::from(last);
        if cost_s <= cost_f && cost_s <= cost_y {
            self.put_bits(bfinal, 1);
            self.put_bits(0, 2);
            self.write_stored_body(self.block_start, span);
        } else if cost_f <= cost_y {
            self.put_bits(bfinal, 1);
            self.put_bits(1, 2);
            // The fixed code is canonical over all 288 literal/length
            // symbols, 286 and 287 included, and all 30 distance codes
            // [spec r01 §3.2.3; RFC 1951 §3.2.6]: build it over the full
            // table, then keep the symbols a block can use.
            let mut len288 = [0u8; FIXED_LL];
            let mut code288 = [0u16; FIXED_LL];
            for (c, l) in len288.iter_mut().enumerate() {
                *l = fixed_ll_len(c);
            }
            canonical(&len288, &mut code288);
            self.len_ll.copy_from_slice(&len288[..NUM_LL]);
            self.code_ll.copy_from_slice(&code288[..NUM_LL]);
            self.len_d = [FIXED_D_LEN; NUM_D];
            canonical(&self.len_d, &mut self.code_d);
            self.write_symbols();
        } else {
            self.put_bits(bfinal, 1);
            self.put_bits(2, 2);
            canonical(&self.len_cl, &mut self.code_cl);
            canonical(&self.len_ll, &mut self.code_ll);
            canonical(&self.len_d, &mut self.code_d);
            // Header [spec r01 §3.11 step 5].
            self.put_bits(hlit as u32 - 257, 5);
            self.put_bits(hdist as u32 - 1, 5);
            self.put_bits(hclen as u32 - 4, 4);
            for &s in &CLORD[..hclen] {
                self.put_bits(self.len_cl[s] as u32, 3);
            }
            for i in 0..self.nrle {
                let (sym, extra) = self.rle[i];
                self.put_huff(self.code_cl[sym as usize], self.len_cl[sym as usize]);
                let xb = rle_extra_bits(sym);
                if xb > 0 {
                    self.put_bits(extra as u32, xb);
                }
            }
            self.write_symbols();
        }
        self.block_start = self.pos;
        self.clear_block();
    }

    /// `Q` and its run-length encoding [spec r01 §3.11 steps 2–3].
    fn build_rle(&mut self, hlit: usize, hdist: usize) {
        let mut q = [0u8; NUM_LL + NUM_D];
        q[..hlit].copy_from_slice(&self.len_ll[..hlit]);
        q[hlit..hlit + hdist].copy_from_slice(&self.len_d[..hdist]);
        self.nrle = rle_encode(&q[..hlit + hdist], &mut self.rle);
    }

    fn write_symbols(&mut self) {
        for i in 0..self.nsyms as usize {
            let s = self.syms[i];
            if s & 0x8000_0000 == 0 {
                let b = s as usize;
                self.put_huff(self.code_ll[b], self.len_ll[b]);
            } else {
                let l = ((s >> 15) & 0xFF) + 3;
                let d = (s & 0x7FFF) + 1;
                let (lc, lx, lbase) = LEN_TABLE[(l - 3) as usize];
                self.put_huff(self.code_ll[lc as usize], self.len_ll[lc as usize]);
                if lx > 0 {
                    self.put_bits(l - lbase as u32, lx as u32);
                }
                let dc = dist_code(d);
                let (dx, dbase) = DIST_TABLE[dc];
                self.put_huff(self.code_d[dc], self.len_d[dc]);
                if dx > 0 {
                    self.put_bits(d - dbase as u32, dx as u32);
                }
            }
        }
        self.put_huff(self.code_ll[EOB], self.len_ll[EOB]);
    }

    /// Pad to a byte, `LEN`, `NLEN`, and the raw bytes [spec r01 §3.12;
    /// RFC 1951 §3.2.4].
    fn write_stored_body(&mut self, from: u32, len: u32) {
        self.flush_bits_to_byte();
        let len16 = len as u16;
        for b in len16.to_le_bytes() {
            self.put_byte(b);
        }
        for b in (len16 ^ 0xFFFF).to_le_bytes() {
            self.put_byte(b);
        }
        let start = (from - self.base) as usize;
        let end = start + len as usize;
        let at = self.out_len;
        self.staging[at..at + len as usize].copy_from_slice(&self.win[start..end]);
        self.out_len += len as usize;
    }

    // ── bit output [spec r01 §3.12] ──

    fn put_byte(&mut self, b: u8) {
        self.staging[self.out_len] = b;
        self.out_len += 1;
    }

    /// A non-Huffman field, least significant bit first.
    fn put_bits(&mut self, v: u32, n: u32) {
        self.bits.buf |= v << self.bits.n;
        self.bits.n += n;
        while self.bits.n >= 8 {
            self.put_byte(self.bits.buf as u8);
            self.bits.buf >>= 8;
            self.bits.n -= 8;
        }
    }

    /// A Huffman code, most significant bit of the code first.
    fn put_huff(&mut self, code: u16, len: u8) {
        let mut rev = 0u32;
        for i in 0..len as u32 {
            rev |= ((code as u32 >> i) & 1) << (len as u32 - 1 - i);
        }
        self.put_bits(rev, len as u32);
    }

    fn flush_bits_to_byte(&mut self) {
        if self.bits.n > 0 {
            let n = 8 - self.bits.n;
            self.put_bits(0, n);
        }
    }
}

/// Run-length encoding of a code-length sequence `q` into `(symbol, extra
/// value)` pairs, returning how many were written [spec r01 §3.11 step 3,
/// D-12]. `out` holds at least `q.len()` entries.
pub fn rle_encode(q: &[u8], out: &mut [(u8, u8)]) -> usize {
    let total = q.len();
    let mut n = 0;
    let mut i = 0;
    while i < total {
        let v = q[i];
        let mut r = 1;
        while i + r < total && q[i + r] == v {
            r += 1;
        }
        if v == 0 {
            if r >= 11 {
                let k = r.min(138);
                out[n] = (18, (k - 11) as u8);
                i += k;
            } else if r >= 3 {
                out[n] = (17, (r - 3) as u8);
                i += r;
            } else {
                out[n] = (0, 0);
                i += 1;
            }
            n += 1;
        } else {
            out[n] = (v, 0);
            n += 1;
            i += 1;
            r -= 1;
            while r >= 3 {
                let k = r.min(6);
                out[n] = (16, (k - 3) as u8);
                n += 1;
                i += k;
                r -= k;
            }
        }
    }
    n
}

/// Extra bits after a code-length symbol [spec r01 §3.8 `xb_k`].
const fn rle_extra_bits(sym: u8) -> u32 {
    match sym {
        16 => 2,
        17 => 3,
        18 => 7,
        _ => 0,
    }
}

/// Index of the last non-zero length, or 0 when all are zero.
fn last_nonzero(len: &[u8]) -> usize {
    let mut i = len.len();
    while i > 0 {
        i -= 1;
        if len[i] != 0 {
            return i;
        }
    }
    0
}

/// Canonical codes from lengths [spec r01 §3.10; RFC 1951 §3.2.2].
pub fn canonical(len: &[u8], code: &mut [u16]) {
    let mut count = [0u16; 16];
    for &l in len {
        count[l as usize] += 1;
    }
    count[0] = 0;
    let mut next = [0u16; 16];
    let mut c = 0u16;
    for b in 1..16 {
        c = (c + count[b - 1]) << 1;
        next[b] = c;
    }
    for (s, &l) in len.iter().enumerate() {
        if l > 0 {
            code[s] = next[l as usize];
            next[l as usize] += 1;
        } else {
            code[s] = 0;
        }
    }
}

/// Largest alphabet any construction sees.
const PM_MAX_SYMS: usize = NUM_LL;
/// Items in one package-merge level: at most `2m − 1`.
const PM_MAX_ITEMS: usize = 2 * PM_MAX_SYMS;

/// Length-limited Huffman code lengths by package-merge
/// [spec r01 §3.9, D-11; Larmore and Hirschberg 1990].
pub struct PackageMerge {
    /// Sorted leaves: symbol and weight.
    leaf_sym: [u16; PM_MAX_SYMS],
    leaf_w: [u32; PM_MAX_SYMS],
    /// Per level (index `j − 1`): item weights and whether each is a leaf.
    w: [[u32; PM_MAX_ITEMS]; LIMIT_LL],
    is_leaf: [[bool; PM_MAX_ITEMS]; LIMIT_LL],
    count: [usize; LIMIT_LL],
}

impl Default for PackageMerge {
    fn default() -> Self {
        Self::new()
    }
}

impl PackageMerge {
    pub const fn new() -> Self {
        Self {
            leaf_sym: [0; PM_MAX_SYMS],
            leaf_w: [0; PM_MAX_SYMS],
            w: [[0; PM_MAX_ITEMS]; LIMIT_LL],
            is_leaf: [[false; PM_MAX_ITEMS]; LIMIT_LL],
            count: [0; LIMIT_LL],
        }
    }

    /// `lengths(f, Λ)` [spec r01 §3.9]: writes `len[s]` for every symbol of
    /// `f`. `f.len() ≤ 286`, `limit ≤ 15`.
    pub fn lengths(&mut self, f: &[u32], limit: usize, len: &mut [u8]) {
        for l in len.iter_mut() {
            *l = 0;
        }
        // Leaf order: ascending frequency, then ascending symbol
        // [spec r01 §3.9 step 1]. Insertion sort keeps it stable.
        let mut m = 0;
        for (s, &fs) in f.iter().enumerate() {
            if fs > 0 {
                let mut i = m;
                while i > 0 && self.leaf_w[i - 1] > fs {
                    self.leaf_w[i] = self.leaf_w[i - 1];
                    self.leaf_sym[i] = self.leaf_sym[i - 1];
                    i -= 1;
                }
                self.leaf_w[i] = fs;
                self.leaf_sym[i] = s as u16;
                m += 1;
            }
        }
        // Degenerate cases [spec r01 §3.9].
        if m == 0 {
            len[0] = 1;
            len[1] = 1;
            return;
        }
        if m == 1 {
            let s = self.leaf_sym[0] as usize;
            len[s] = 1;
            len[if s != 0 { 0 } else { 1 }] = 1;
            return;
        }
        // Level lists, from Λ down to 1 [spec r01 §3.9 step 2].
        let top = limit - 1;
        for i in 0..m {
            self.w[top][i] = self.leaf_w[i];
            self.is_leaf[top][i] = true;
        }
        self.count[top] = m;
        let mut j = top;
        while j > 0 {
            let below = j;
            j -= 1;
            // Packages from pairs of the level above, in order.
            let pairs = self.count[below] / 2;
            let (mut li, mut pi, mut out) = (0, 0, 0);
            while li < m || pi < pairs {
                let take_leaf = if pi >= pairs {
                    true
                } else if li >= m {
                    false
                } else {
                    let pw = self.w[below][2 * pi] + self.w[below][2 * pi + 1];
                    // Equal weight: the leaf comes first [spec r01 §3.9].
                    self.leaf_w[li] <= pw
                };
                if take_leaf {
                    self.w[j][out] = self.leaf_w[li];
                    self.is_leaf[j][out] = true;
                    li += 1;
                } else {
                    self.w[j][out] = self.w[below][2 * pi] + self.w[below][2 * pi + 1];
                    self.is_leaf[j][out] = false;
                    pi += 1;
                }
                out += 1;
            }
            self.count[j] = out;
        }
        // Selection [spec r01 §3.9 step 3]; lengths [step 4].
        let mut c = 2 * m - 2;
        for lvl in 0..limit {
            let take = c.min(self.count[lvl]);
            let mut leaves = 0;
            for k in 0..take {
                if self.is_leaf[lvl][k] {
                    leaves += 1;
                }
            }
            // The selected leaves are s_0 .. s_{λ−1}: each gains one bit.
            for i in 0..leaves {
                len[self.leaf_sym[i] as usize] += 1;
            }
            c = 2 * (take - leaves);
        }
    }
}
