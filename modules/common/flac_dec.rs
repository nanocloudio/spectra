//! FLAC decoder: a pure, allocation-free, bit-exact core.
//!
//! Written from RFC 9639 (Free Lossless Audio Codec, December 2024), clean
//! room; the STREAMINFO checksum from RFC 1321 (MD5). Section numbers below
//! are RFC 9639's unless marked otherwise.
//!
//! # Shape
//!
//! The caller owns all memory and does the framing it likes around four
//! pure steps:
//!
//! 1. [`MARKER`], then metadata blocks: [`parse_block_header`] on each
//!    4-byte header, [`parse_streaminfo`] on the first block's body (§8.1,
//!    §8.2). Other blocks are skipped by their length.
//! 2. [`parse_frame_header`] on bytes that start at a candidate sync code
//!    (§9.1). It checks every reserved and forbidden value and the CRC-8, so
//!    a false sync is rejected before any subframe is read.
//! 3. [`FrameScanner`] (or [`scan_frame`], in one call) on the buffered
//!    frame: it walks the subframes without reconstructing samples, finds
//!    where each starts and where the frame ends, and checks the CRC-16
//!    (§9.3). [`Error::NeedMore`] means the frame runs past the bytes given;
//!    [`Error::Invalid`] and [`Error::Crc`] mean the bytes are not a frame,
//!    and the caller resynchronises.
//! 4. [`FrameDecoder`] then reconstructs the samples of all channels in
//!    lockstep, interleaved, in as many calls as the caller likes. Lockstep
//!    is what keeps the state bounded: every channel needs only its last 32
//!    samples (the largest predictor order), so nothing scales with the
//!    block size, and samples come out interleaved without a planar buffer.
//!
//! [`decode_frame`] runs 3 and 4 in one call for a caller that has the whole
//! frame and room for the whole block.
//!
//! # Bounded steps
//!
//! Steps 3 and 4 are metered (see [`CRC_BYTES_PER_UNIT`]): both take a work
//! budget, never exceed it, and resume exactly where they stopped — mid
//! partition, mid unary code, mid inter-channel sample. A caller on a
//! scheduler tick therefore bounds its tick whatever the frame, up to the
//! largest the format allows (65535 samples × 8 channels × 33 bits).
//!
//! # Arithmetic
//!
//! Integers only, and no 64-bit division (Appendix A). Subframe samples are
//! held in `i64`: a side channel of a 32-bit stream needs 33 bits (§4.2), a
//! prediction up to 15 + 33 + 5 = 53 bits (Appendix A.3). Output samples are
//! `i32`, full depth, never scaled. Arithmetic on sample values wraps rather
//! than panics, so a stream that passes its CRCs but lies about its values
//! decodes to garbage, never to a fault.

/// The stream marker, `"fLaC"` (§6).
pub const MARKER: [u8; 4] = *b"fLaC";

/// Bytes in a metadata block header (§8.1).
pub const BLOCK_HEADER_LEN: usize = 4;

/// Bytes in a STREAMINFO body (§8.2, Table 3).
pub const STREAMINFO_LEN: usize = 34;

/// Metadata block type of STREAMINFO (§8.1, Table 2).
pub const BLOCK_STREAMINFO: u8 = 0;

/// Most channels a frame codes (§9.1.3).
pub const MAX_CHANNELS: usize = 8;

/// Largest predictor order (§9.2.6), and so the history every channel keeps.
pub const MAX_ORDER: usize = 32;

/// Longest frame header: sync and codes (4), a 7-byte coded number, a
/// 16-bit uncommon block size, a 16-bit uncommon rate and the CRC-8 (§9.1).
pub const MAX_HEADER_LEN: usize = 16;

/// Why bytes did not decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The structure runs past the bytes given; more may complete it.
    NeedMore,
    /// A reserved or forbidden value, or a structure the format rules out.
    Invalid,
    /// The structure parsed but its CRC does not match.
    Crc,
}

// ============================================================================
// CRCs (§9.1.8, §9.3)
// ============================================================================

/// CRC-8, polynomial x^8 + x^2 + x + 1, initial 0, most significant bit
/// first (§9.1.8).
const fn crc8_table() -> [u8; 256] {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x80 != 0 {
                (c << 1) ^ 0x07
            } else {
                c << 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

/// CRC-16, polynomial x^16 + x^15 + x^2 + 1, initial 0, most significant
/// bit first (§9.3).
const fn crc16_table() -> [u16; 256] {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u16) << 8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000 != 0 {
                (c << 1) ^ 0x8005
            } else {
                c << 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC8: [u8; 256] = crc8_table();
static CRC16: [u16; 256] = crc16_table();

/// The frame header CRC of `data` (§9.1.8).
pub fn crc8(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |c, &b| CRC8[(c ^ b) as usize])
}

/// The frame footer CRC of `data` (§9.3).
pub fn crc16(data: &[u8]) -> u16 {
    crc16_update(0, data)
}

/// The frame footer CRC carried on over `data` from `crc`, the CRC of the
/// bytes before it.
pub fn crc16_update(crc: u16, data: &[u8]) -> u16 {
    data.iter().fold(crc, |c, &b| {
        (c << 8) ^ CRC16[(((c >> 8) as u8) ^ b) as usize]
    })
}

// ============================================================================
// Metadata (§8)
// ============================================================================

/// A metadata block header (§8.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockHeader {
    /// No metadata block follows this one.
    pub last: bool,
    /// The block type, 0..=126.
    pub kind: u8,
    /// Body length in bytes.
    pub len: u32,
}

/// Read a metadata block header; `None` for the forbidden type 127 (§8.1).
pub fn parse_block_header(b: [u8; BLOCK_HEADER_LEN]) -> Option<BlockHeader> {
    let kind = b[0] & 0x7F;
    if kind == 0x7F {
        return None;
    }
    Some(BlockHeader {
        last: b[0] & 0x80 != 0,
        kind,
        len: (b[1] as u32) << 16 | (b[2] as u32) << 8 | b[3] as u32,
    })
}

/// The STREAMINFO block (§8.2, Table 3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamInfo {
    pub min_block: u32,
    pub max_block: u32,
    /// Bytes; 0 when unknown.
    pub min_frame: u32,
    /// Bytes; 0 when unknown.
    pub max_frame: u32,
    /// Hz; 0 for non-audio.
    pub sample_rate: u32,
    /// 1..=8.
    pub channels: u32,
    /// 4..=32.
    pub bits: u32,
    /// Inter-channel samples; 0 when unknown.
    pub total_samples: u64,
    /// MD5 of the samples (see [`md5_samples`]); all zero when unknown.
    pub md5: [u8; 16],
}

/// Read a STREAMINFO body; `None` when it is short or states a bit depth
/// below the format's 4 (§8.2).
pub fn parse_streaminfo(b: &[u8]) -> Option<StreamInfo> {
    if b.len() < STREAMINFO_LEN {
        return None;
    }
    let u16_at = |i: usize| (b[i] as u32) << 8 | b[i + 1] as u32;
    let u24_at = |i: usize| (b[i] as u32) << 16 | (b[i + 1] as u32) << 8 | b[i + 2] as u32;
    let bits = ((((b[12] & 1) << 4) | (b[13] >> 4)) as u32) + 1;
    if bits < 4 {
        return None;
    }
    let mut md5 = [0u8; 16];
    md5.copy_from_slice(&b[18..34]);
    Some(StreamInfo {
        min_block: u16_at(0),
        max_block: u16_at(2),
        min_frame: u24_at(4),
        max_frame: u24_at(7),
        sample_rate: (b[10] as u32) << 12 | (b[11] as u32) << 4 | (b[12] >> 4) as u32,
        channels: ((b[12] >> 1) & 7) as u32 + 1,
        bits,
        total_samples: ((b[13] & 0x0F) as u64) << 32
            | (b[14] as u64) << 24
            | (b[15] as u64) << 16
            | (b[16] as u64) << 8
            | b[17] as u64,
        md5,
    })
}

// ============================================================================
// Bit reader
// ============================================================================

/// A big-endian bit cursor over a byte slice (§5: bits are read most
/// significant first).
#[derive(Clone, Copy)]
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    fn at(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }

    fn left(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.pos)
    }

    /// The 64 bits from `pos`, zero past the end of the data. The first 57
    /// are always exact (a byte boundary is at most 7 bits back).
    fn window(&self) -> u64 {
        let byte = self.pos >> 3;
        let w = match self.data.get(byte..byte + 8) {
            Some(b) => u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            None => {
                let mut w = 0u64;
                for i in 0..8 {
                    w = (w << 8) | self.data.get(byte + i).copied().unwrap_or(0) as u64;
                }
                w
            }
        };
        w << (self.pos & 7)
    }

    /// `n` bits (at most 57) as an unsigned number.
    fn read(&mut self, n: u32) -> Result<u64, Error> {
        if n == 0 {
            return Ok(0);
        }
        if self.left() < n as usize {
            return Err(Error::NeedMore);
        }
        let v = self.window() >> (64 - n);
        self.pos += n as usize;
        Ok(v)
    }

    /// `n` bits (at most 57) as a two's complement number.
    fn read_signed(&mut self, n: u32) -> Result<i64, Error> {
        if n == 0 {
            return Ok(0);
        }
        let v = self.read(n)?;
        Ok(((v << (64 - n)) as i64) >> (64 - n))
    }

    fn skip(&mut self, n: usize) -> Result<(), Error> {
        if self.left() < n {
            return Err(Error::NeedMore);
        }
        self.pos += n;
        Ok(())
    }

    /// A unary number of at most `max`: the zero bits before the next one
    /// bit, which is consumed too (§9.2.2). Longer is invalid.
    fn unary(&mut self, max: u32) -> Result<u32, Error> {
        let mut count = 0u32;
        loop {
            match self.unary_window(&mut count)? {
                Some(q) if q <= max => return Ok(q),
                Some(_) => return Err(Error::Invalid),
                None if count > max => return Err(Error::Invalid),
                None => {}
            }
        }
    }

    /// One window (up to 57 bits) of a unary number whose zero bits so far
    /// are counted in `acc`: the number once its one bit is found (and `acc`
    /// cleared), else `None` with the window's zeros added to `acc`. The
    /// unit of resumable work for a Rice code (§9.2.7.2).
    fn unary_window(&mut self, acc: &mut u32) -> Result<Option<u32>, Error> {
        let left = self.left();
        if left == 0 {
            return Err(Error::NeedMore);
        }
        let valid = left.min(57) as u32;
        let lz = self.window().leading_zeros();
        if lz < valid {
            self.pos += lz as usize + 1;
            let q = acc.saturating_add(lz);
            *acc = 0;
            return Ok(Some(q));
        }
        self.pos += valid as usize;
        *acc = acc.saturating_add(valid);
        Ok(None)
    }
}

// ============================================================================
// Work budget
// ============================================================================

/// Work is metered in units of roughly one Rice code word: one unary window
/// (at most 57 bits), one partition or subframe header, one escaped or
/// verbatim run skipped, [`CRC_BYTES_PER_UNIT`] bytes of CRC-16, or one
/// reconstructed channel sample (plus one per [`LPC_TAPS_PER_UNIT`]
/// predictor taps). [`FrameScanner::step`] and [`FrameDecoder::decode`] take a
/// budget in these units and never spend more than it: a caller that steps
/// on a tick bounds the tick, whatever the frame.
pub const CRC_BYTES_PER_UNIT: usize = 4;

/// Predictor taps reconstructing a sample costs, per unit.
pub const LPC_TAPS_PER_UNIT: u32 = 8;

/// The most a subframe's header item costs: its header, warm-up skip,
/// coefficient skip and residual header are read as one item.
pub const HEADER_COST: u32 = 2;

/// Spend `cost` from `budget`, or say it is not there.
fn spend(budget: &mut u32, cost: u32) -> bool {
    if *budget < cost {
        return false;
    }
    *budget -= cost;
    true
}

// ============================================================================
// Frame header (§9.1)
// ============================================================================

/// Interchannel decorrelation (§4.2, §9.1.3).
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Assignment {
    /// Every channel coded as itself.
    #[default]
    Independent = 0,
    /// Left, then side (left minus right).
    LeftSide = 1,
    /// Side, then right.
    SideRight = 2,
    /// Mid (the sum shifted right), then side.
    MidSide = 3,
}

/// A parsed frame header (§9.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameHeader {
    /// The blocking strategy bit: the coded number is a sample number (true)
    /// or a frame number (false) (§9.1, §9.1.5).
    pub variable: bool,
    /// Inter-channel samples in the frame, 1..=65535 (§9.1.1, §9.1.6).
    pub block_size: u32,
    /// Hz; 0 when only STREAMINFO states it (§9.1.2).
    pub sample_rate: u32,
    /// 1..=8 (§9.1.3).
    pub channels: u32,
    pub assignment: Assignment,
    /// Bits per sample; 0 when only STREAMINFO states it (§9.1.4).
    pub bits: u32,
    /// The frame or sample number (§9.1.5).
    pub number: u64,
    /// Header bytes, CRC-8 included.
    pub len: usize,
}

impl FrameHeader {
    /// The bit depth the frame's samples have: the header's, or `stream`
    /// (STREAMINFO's) when the header defers to it.
    pub fn bits_or(&self, stream: u32) -> u32 {
        if self.bits == 0 {
            stream
        } else {
            self.bits
        }
    }

    /// Whether channel `ch` is a side channel, one bit deeper (§9.2.3).
    fn is_side(&self, ch: usize) -> bool {
        match self.assignment {
            Assignment::Independent => false,
            Assignment::LeftSide | Assignment::MidSide => ch == 1,
            Assignment::SideRight => ch == 0,
        }
    }
}

/// Whether `b` start with a frame sync code, either blocking strategy (§9.1).
pub fn is_sync(b: &[u8]) -> bool {
    b.len() >= 2 && b[0] == 0xFF && b[1] & 0xFE == 0xF8
}

/// Parse the frame header at the start of `buf`, CRC-8 checked.
pub fn parse_frame_header(buf: &[u8]) -> Result<FrameHeader, Error> {
    if buf.len() < 2 {
        return Err(Error::NeedMore);
    }
    if !is_sync(buf) {
        return Err(Error::Invalid);
    }
    if buf.len() < 5 {
        return Err(Error::NeedMore);
    }
    let variable = buf[1] & 1 != 0;
    let bs_code = buf[2] >> 4;
    let sr_code = buf[2] & 0x0F;
    let ch_code = buf[3] >> 4;
    let bd_code = (buf[3] >> 1) & 7;
    // Reserved block size, forbidden rate, reserved channel codes, reserved
    // depth, and the reserved bit that must be zero (§9.1.1–§9.1.4).
    if bs_code == 0 || sr_code == 0x0F || ch_code > 0x0A || bd_code == 3 || buf[3] & 1 != 0 {
        return Err(Error::Invalid);
    }

    // The coded number: UTF-8-like, extended to 7 bytes / 36 bits (§9.1.5).
    let first = buf[4];
    let ones = first.leading_ones();
    let (extra, mut number) = match ones {
        0 => (0usize, first as u64),
        2..=6 => (ones as usize - 1, (first & (0x7F >> ones)) as u64),
        7 => (6, 0),
        _ => return Err(Error::Invalid),
    };
    // A frame number fits 31 bits, 6 bytes coded.
    if !variable && extra > 5 {
        return Err(Error::Invalid);
    }
    let mut at = 5;
    if buf.len() < at + extra {
        return Err(Error::NeedMore);
    }
    for &b in &buf[at..at + extra] {
        if b & 0xC0 != 0x80 {
            return Err(Error::Invalid);
        }
        number = (number << 6) | (b & 0x3F) as u64;
    }
    at += extra;

    let block_bytes = match bs_code {
        6 => 1,
        7 => 2,
        _ => 0,
    };
    let rate_bytes = match sr_code {
        0x0C => 1,
        0x0D | 0x0E => 2,
        _ => 0,
    };
    if buf.len() < at + block_bytes + rate_bytes + 1 {
        return Err(Error::NeedMore);
    }
    let block_size = match bs_code {
        1 => 192,
        2..=5 => 144u32 << bs_code,
        6 => buf[at] as u32 + 1,
        7 => {
            let v = (buf[at] as u32) << 8 | buf[at + 1] as u32;
            // 65536 cannot be stated in STREAMINFO (§9.1.6).
            if v == 0xFFFF {
                return Err(Error::Invalid);
            }
            v + 1
        }
        _ => 1u32 << bs_code,
    };
    at += block_bytes;
    let sample_rate = match sr_code {
        0 => 0,
        1 => 88_200,
        2 => 176_400,
        3 => 192_000,
        4 => 8_000,
        5 => 16_000,
        6 => 22_050,
        7 => 24_000,
        8 => 32_000,
        9 => 44_100,
        10 => 48_000,
        11 => 96_000,
        12 => buf[at] as u32 * 1000,
        13 => (buf[at] as u32) << 8 | buf[at + 1] as u32,
        _ => ((buf[at] as u32) << 8 | buf[at + 1] as u32) * 10,
    };
    at += rate_bytes;
    if crc8(&buf[..at]) != buf[at] {
        return Err(Error::Crc);
    }
    let (channels, assignment) = match ch_code {
        0..=7 => (ch_code as u32 + 1, Assignment::Independent),
        8 => (2, Assignment::LeftSide),
        9 => (2, Assignment::SideRight),
        _ => (2, Assignment::MidSide),
    };
    let bits = match bd_code {
        0 => 0,
        1 => 8,
        2 => 12,
        4 => 16,
        5 => 20,
        6 => 24,
        _ => 32,
    };
    Ok(FrameHeader {
        variable,
        block_size,
        sample_rate,
        channels,
        assignment,
        bits,
        number,
        len: at + 1,
    })
}

// ============================================================================
// Subframes (§9.2)
// ============================================================================

/// Subframe types (§9.2.1, Table 19).
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Kind {
    #[default]
    Constant = 0,
    Verbatim = 1,
    Fixed = 2,
    Lpc = 3,
}

/// A subframe header: its type, predictor order, and sample depth once the
/// wasted bits are taken off (§9.2.1–§9.2.3).
struct SubHeader {
    kind: Kind,
    order: u32,
    wasted: u32,
    bits: u32,
}

fn sub_header(r: &mut Bits, channel_bits: u32) -> Result<SubHeader, Error> {
    let v = r.read(8)? as u32;
    if v & 0x80 != 0 {
        return Err(Error::Invalid);
    }
    let t = (v >> 1) & 0x3F;
    let (kind, order) = match t {
        0 => (Kind::Constant, 0),
        1 => (Kind::Verbatim, 0),
        8..=12 => (Kind::Fixed, t - 8),
        32..=63 => (Kind::Lpc, t - 31),
        _ => return Err(Error::Invalid),
    };
    let wasted = if v & 1 != 0 {
        r.unary(channel_bits)? + 1
    } else {
        0
    };
    // The subframe must keep at least one bit (§9.2.2).
    if wasted >= channel_bits {
        return Err(Error::Invalid);
    }
    Ok(SubHeader {
        kind,
        order,
        wasted,
        bits: channel_bits - wasted,
    })
}

/// The coded residual's header (§9.2.7): the Rice parameter width and the
/// samples per partition. Checks the partition order against the block.
fn residual_header(r: &mut Bits, block: u32, order: u32) -> Result<(u32, u32, u32), Error> {
    let method = r.read(2)? as u32;
    let param_bits = match method {
        0 => 4,
        1 => 5,
        _ => return Err(Error::Invalid),
    };
    let porder = r.read(4)? as u32;
    let per = block >> porder;
    if per << porder != block || per < order {
        return Err(Error::Invalid);
    }
    Ok((param_bits, porder, per))
}

/// Read one partition's parameter: `(escaped, rice parameter or escaped
/// sample width)` (§9.2.7, §9.2.7.1).
fn partition_param(r: &mut Bits, param_bits: u32) -> Result<(bool, u32), Error> {
    let p = r.read(param_bits)? as u32;
    if p == (1 << param_bits) - 1 {
        Ok((true, r.read(5)? as u32))
    } else {
        Ok((false, p))
    }
}

/// Unfold a Rice code word (§9.2.7.2). The folded value must fit 32 bits
/// (§9.2.7.3).
fn unfold(q: u32, k: u32, low: u64) -> Result<i64, Error> {
    if k < 32 && q > (u32::MAX >> k) {
        return Err(Error::Invalid);
    }
    let folded = ((q as u64) << k) | low;
    if folded > u32::MAX as u64 {
        return Err(Error::Invalid);
    }
    Ok(((folded >> 1) as i64) ^ -((folded & 1) as i64))
}

/// Where a scanned frame's subframes start, and its length.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    /// Bit offset of each channel's subframe from the frame start.
    starts: [usize; MAX_CHANNELS],
    /// Frame bytes, header to CRC-16 inclusive.
    pub len: usize,
}

/// The sample depth of channel `ch`'s subframe: the frame's, one more for a
/// side channel (§9.2.3).
fn channel_bits(h: &FrameHeader, bits: u32, ch: usize) -> u32 {
    bits + h.is_side(ch) as u32
}

/// Where a [`FrameScanner`] is in its frame.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Stage {
    /// At a subframe header (or past the last subframe).
    #[default]
    Subframe = 0,
    /// At a partition's parameter (or past the last partition).
    Partition = 1,
    /// An escaped partition's samples, skipped whole.
    Escaped = 2,
    /// Inside a partition's Rice code words.
    Rice = 3,
    /// Past the subframes: the CRC-16 over the frame.
    Footer = 4,
}

/// Walks a frame's subframes without reconstructing them, finds where each
/// starts and where the frame ends, and checks its CRC-16 (§9.2, §9.3) — in
/// as many budgeted steps as the caller likes, over a buffer that may grow
/// between them. An all-zero value is a valid idle scanner.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameScanner {
    header: FrameHeader,
    bits: u32,
    layout: Layout,
    stage: Stage,
    /// Bit offset of the next unread bit.
    pos: usize,
    ch: u32,
    order: u32,
    param_bits: u32,
    per: u32,
    parts: u32,
    part: u32,
    /// Residuals left in the partition.
    left: u32,
    k: u32,
    /// Zero bits of the current unary code read so far.
    acc: u32,
    /// The current code word's unary part is read: `q` holds it.
    have_q: bool,
    q: u32,
    crc: u16,
    /// Bytes the CRC covers so far.
    crc_at: usize,
}

impl FrameScanner {
    /// Begin the frame whose header is `h` and whose samples are `bits` deep
    /// (`h.bits_or` STREAMINFO's).
    pub fn start(&mut self, h: &FrameHeader, bits: u32) -> Result<(), Error> {
        if !(1..=32).contains(&bits)
            || h.channels as usize > MAX_CHANNELS
            || h.channels == 0
            || h.block_size == 0
        {
            return Err(Error::Invalid);
        }
        *self = Self {
            header: *h,
            bits,
            pos: h.len * 8,
            ..Self::default()
        };
        Ok(())
    }

    /// The frame being scanned.
    pub fn header(&self) -> &FrameHeader {
        &self.header
    }

    /// Advance over `buf` (the frame from its first byte, as much of it as
    /// is held), spending at most `budget` units. `Ok(Some(layout))` once
    /// the frame is whole and its CRC-16 matches; `Ok(None)` when the budget
    /// ran out first; [`Error::NeedMore`] when `buf` ends first (call again
    /// with more of the frame: the scan resumes where it stopped).
    pub fn step(&mut self, buf: &[u8], budget: &mut u32) -> Result<Option<Layout>, Error> {
        let block = self.header.block_size;
        loop {
            let mut r = Bits::at(buf, self.pos);
            match self.stage {
                Stage::Subframe => {
                    if self.ch == self.header.channels {
                        self.stage = Stage::Footer;
                        continue;
                    }
                    if *budget < HEADER_COST {
                        return Ok(None);
                    }
                    let cbits = channel_bits(&self.header, self.bits, self.ch as usize);
                    let h = sub_header(&mut r, cbits)?;
                    let bits = h.bits as usize;
                    match h.kind {
                        Kind::Constant => r.skip(bits)?,
                        Kind::Verbatim => r.skip(bits * block as usize)?,
                        Kind::Fixed | Kind::Lpc => {
                            if h.order > block {
                                return Err(Error::Invalid);
                            }
                            r.skip(bits * h.order as usize)?;
                            if h.kind == Kind::Lpc {
                                let precision = r.read(4)? as u32 + 1;
                                // 0b1111 is forbidden, a negative shift too
                                // (§9.2.6).
                                if precision == 16 || r.read(5)? & 0x10 != 0 {
                                    return Err(Error::Invalid);
                                }
                                r.skip(precision as usize * h.order as usize)?;
                            }
                            let (param_bits, porder, per) =
                                residual_header(&mut r, block, h.order)?;
                            self.order = h.order;
                            self.param_bits = param_bits;
                            self.per = per;
                            self.parts = 1 << porder;
                            self.part = 0;
                            self.stage = Stage::Partition;
                        }
                    }
                    self.layout.starts[self.ch as usize] = self.pos;
                    if self.stage == Stage::Subframe {
                        self.ch += 1;
                    }
                    *budget -= HEADER_COST;
                }
                Stage::Partition => {
                    if self.part == self.parts {
                        self.ch += 1;
                        self.stage = Stage::Subframe;
                        continue;
                    }
                    if *budget < 1 {
                        return Ok(None);
                    }
                    let (escaped, k) = partition_param(&mut r, self.param_bits)?;
                    // The first partition is short by the warm-up samples.
                    self.left = if self.part == 0 {
                        self.per - self.order
                    } else {
                        self.per
                    };
                    self.k = k;
                    self.part += 1;
                    self.stage = if escaped { Stage::Escaped } else { Stage::Rice };
                    *budget -= 1;
                }
                Stage::Escaped => {
                    if *budget < 1 {
                        return Ok(None);
                    }
                    r.skip(self.k as usize * self.left as usize)?;
                    self.stage = Stage::Partition;
                    *budget -= 1;
                }
                Stage::Rice => {
                    if self.left == 0 {
                        self.stage = Stage::Partition;
                        continue;
                    }
                    if !self.have_q {
                        if *budget < 1 {
                            return Ok(None);
                        }
                        let got = r.unary_window(&mut self.acc);
                        // Zero bits read are consumed whatever came of it.
                        self.pos = r.pos;
                        *budget -= 1;
                        let limit = if self.k < 32 {
                            u32::MAX >> self.k
                        } else {
                            u32::MAX
                        };
                        match got? {
                            Some(q) if q > limit => return Err(Error::Invalid),
                            Some(q) => {
                                self.q = q;
                                self.have_q = true;
                            }
                            None if self.acc > limit => return Err(Error::Invalid),
                            None => continue,
                        }
                    }
                    let low = r.read(self.k)?;
                    unfold(self.q, self.k, low)?;
                    self.have_q = false;
                    self.left -= 1;
                }
                Stage::Footer => {
                    // Zero padding to a byte boundary, then the CRC-16 (§9.3).
                    let data_end = self.pos.div_ceil(8);
                    while self.crc_at < data_end {
                        if *budget < 1 {
                            return Ok(None);
                        }
                        let n = (data_end - self.crc_at).min(CRC_BYTES_PER_UNIT);
                        let to = (self.crc_at + n).min(buf.len());
                        if to == self.crc_at {
                            return Err(Error::NeedMore);
                        }
                        self.crc = crc16_update(self.crc, &buf[self.crc_at..to]);
                        self.crc_at = to;
                        *budget -= 1;
                    }
                    let end = data_end + 2;
                    if buf.len() < end {
                        return Err(Error::NeedMore);
                    }
                    let stated = (buf[end - 2] as u16) << 8 | buf[end - 1] as u16;
                    if self.crc != stated {
                        return Err(Error::Crc);
                    }
                    self.layout.len = end;
                    return Ok(Some(self.layout));
                }
            }
            self.pos = r.pos;
        }
    }
}

/// Walk the frame at the start of `buf`, whose header is `h` and whose
/// samples are `bits` deep (`h.bits_or` STREAMINFO's), and check its
/// CRC-16 (§9.2, §9.3): [`FrameScanner`] in one unbounded call.
pub fn scan_frame(buf: &[u8], h: &FrameHeader, bits: u32) -> Result<Layout, Error> {
    let mut scan = FrameScanner::default();
    scan.start(h, bits)?;
    loop {
        let mut budget = u32::MAX;
        if let Some(layout) = scan.step(buf, &mut budget)? {
            return Ok(layout);
        }
    }
}

// ============================================================================
// Reconstruction (§9.2.3–§9.2.7, §4.2)
// ============================================================================

/// One channel's subframe cursor: where its bits are, and the state that
/// reconstructs the next sample, resumable mid-sample.
#[derive(Clone, Copy)]
struct Chan {
    /// Bit offset of the next unread bit.
    pos: usize,
    kind: Kind,
    order: u32,
    bits: u32,
    wasted: u32,
    shift: u32,
    constant: i64,
    coefs: [i32; MAX_ORDER],
    /// The last `MAX_ORDER` samples, indexed by sample number mod 32.
    hist: [i64; MAX_ORDER],
    param_bits: u32,
    per: u32,
    /// Residuals left in the current partition.
    part_left: u32,
    escaped: bool,
    /// The partition's Rice parameter, or its escaped sample width.
    k: u32,
    /// Zero bits of the current unary code read so far.
    acc: u32,
    /// The current sample's residual is read: `res` holds it.
    have_res: bool,
    res: i64,
}

impl Chan {
    const EMPTY: Chan = Chan {
        pos: 0,
        kind: Kind::Constant,
        order: 0,
        bits: 0,
        wasted: 0,
        shift: 0,
        constant: 0,
        coefs: [0; MAX_ORDER],
        hist: [0; MAX_ORDER],
        param_bits: 0,
        per: 0,
        part_left: 0,
        escaped: false,
        k: 0,
        acc: 0,
        have_res: false,
        res: 0,
    };

    /// Read the subframe header and everything before the first residual.
    fn start(
        &mut self,
        buf: &[u8],
        pos: usize,
        block: u32,
        channel_bits: u32,
    ) -> Result<(), Error> {
        let mut r = Bits::at(buf, pos);
        let h = sub_header(&mut r, channel_bits)?;
        self.kind = h.kind;
        self.order = h.order;
        self.bits = h.bits;
        self.wasted = h.wasted;
        self.part_left = 0;
        self.acc = 0;
        self.have_res = false;
        match h.kind {
            Kind::Constant => self.constant = r.read_signed(h.bits)?,
            Kind::Verbatim => {}
            Kind::Fixed | Kind::Lpc => {
                if h.order > block {
                    return Err(Error::Invalid);
                }
                for slot in &mut self.hist[..h.order as usize] {
                    *slot = r.read_signed(h.bits)?;
                }
                if h.kind == Kind::Lpc {
                    let precision = r.read(4)? as u32 + 1;
                    let shift = r.read_signed(5)?;
                    if precision == 16 || shift < 0 {
                        return Err(Error::Invalid);
                    }
                    self.shift = shift as u32;
                    for c in &mut self.coefs[..h.order as usize] {
                        *c = r.read_signed(precision)? as i32;
                    }
                }
                let (param_bits, _, per) = residual_header(&mut r, block, h.order)?;
                self.param_bits = param_bits;
                self.per = per;
                // The first partition is short by the warm-up samples.
                let (escaped, k) = partition_param(&mut r, param_bits)?;
                self.escaped = escaped;
                self.k = k;
                self.part_left = per - h.order;
            }
        }
        self.pos = r.pos;
        Ok(())
    }

    /// Read the next residual into `res`, opening the next partition when
    /// this one is spent. False when the budget ran out first; the read
    /// resumes on the next call. The frame was scanned, so its bits are
    /// all there and well formed.
    fn residual(&mut self, buf: &[u8], budget: &mut u32) -> bool {
        let mut r = Bits::at(buf, self.pos);
        if self.part_left == 0 {
            if !spend(budget, 1) {
                return false;
            }
            let (escaped, k) = partition_param(&mut r, self.param_bits).unwrap_or((true, 0));
            self.escaped = escaped;
            self.k = k;
            self.part_left = self.per;
            self.pos = r.pos;
        }
        let res = if self.escaped {
            r.read_signed(self.k).unwrap_or(0)
        } else {
            let q = loop {
                if !spend(budget, 1) {
                    self.pos = r.pos;
                    return false;
                }
                match r.unary_window(&mut self.acc) {
                    Ok(Some(q)) => break q,
                    Ok(None) => {}
                    Err(_) => break 0,
                }
            };
            let low = r.read(self.k).unwrap_or(0);
            unfold(q, self.k, low).unwrap_or(0)
        };
        self.pos = r.pos;
        self.part_left -= 1;
        self.res = res;
        self.have_res = true;
        true
    }

    /// Subframe sample `n`, wasted bits restored (§9.2.2), or `None` when
    /// the budget ran out first.
    fn sample(&mut self, buf: &[u8], n: u32, budget: &mut u32) -> Option<i64> {
        let v = match self.kind {
            Kind::Constant => {
                if !spend(budget, 1) {
                    return None;
                }
                self.constant
            }
            Kind::Verbatim => {
                if !spend(budget, 1) {
                    return None;
                }
                let mut r = Bits::at(buf, self.pos);
                let v = r.read_signed(self.bits).unwrap_or(0);
                self.pos = r.pos;
                v
            }
            Kind::Fixed | Kind::Lpc if n < self.order => {
                if !spend(budget, 1) {
                    return None;
                }
                self.hist[n as usize]
            }
            Kind::Fixed | Kind::Lpc => {
                if !self.have_res && !self.residual(buf, budget) {
                    return None;
                }
                let taps = if self.kind == Kind::Lpc {
                    self.order
                } else {
                    0
                };
                if !spend(budget, 1 + taps / LPC_TAPS_PER_UNIT) {
                    return None;
                }
                self.have_res = false;
                let n = n as usize;
                let h = |back: usize| self.hist[(n - back) % MAX_ORDER];
                let pred = if self.kind == Kind::Fixed {
                    // Table 20.
                    match self.order {
                        0 => 0,
                        1 => h(1),
                        2 => h(1).wrapping_mul(2).wrapping_sub(h(2)),
                        3 => h(1).wrapping_sub(h(2)).wrapping_mul(3).wrapping_add(h(3)),
                        _ => h(1)
                            .wrapping_add(h(3))
                            .wrapping_mul(4)
                            .wrapping_sub(h(2).wrapping_mul(6))
                            .wrapping_sub(h(4)),
                    }
                } else {
                    // §9.2.6: the first coefficient weighs the newest sample.
                    let mut sum = 0i64;
                    for (j, &c) in self.coefs[..self.order as usize].iter().enumerate() {
                        sum = sum.wrapping_add((c as i64).wrapping_mul(h(j + 1)));
                    }
                    sum >> self.shift
                };
                let v = pred.wrapping_add(self.res);
                self.hist[n % MAX_ORDER] = v;
                v
            }
        };
        Some(v.wrapping_shl(self.wasted))
    }
}

/// Reconstructs one scanned frame, interleaved, over as many budgeted calls
/// as the caller likes. An all-zero value is a valid idle decoder.
#[derive(Clone, Copy)]
pub struct FrameDecoder {
    header: FrameHeader,
    /// The next inter-channel sample.
    next: u32,
    /// Channels of sample `next` already reconstructed, into `cur`.
    cur_ch: u32,
    cur: [i64; MAX_CHANNELS],
    chans: [Chan; MAX_CHANNELS],
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameDecoder {
    pub const fn new() -> Self {
        Self {
            header: FrameHeader {
                variable: false,
                block_size: 0,
                sample_rate: 0,
                channels: 0,
                assignment: Assignment::Independent,
                bits: 0,
                number: 0,
                len: 0,
            },
            next: 0,
            cur_ch: 0,
            cur: [0; MAX_CHANNELS],
            chans: [Chan::EMPTY; MAX_CHANNELS],
        }
    }

    /// Begin the frame in `buf` that [`scan_frame`] or [`FrameScanner`]
    /// accepted as `layout`, with the same `h` and `bits`. Reads each
    /// subframe's header, warm-up samples and coefficients: bounded work
    /// (at most 8 × 65 fields).
    pub fn start(
        &mut self,
        buf: &[u8],
        h: &FrameHeader,
        bits: u32,
        layout: &Layout,
    ) -> Result<(), Error> {
        self.header = *h;
        self.next = h.block_size;
        self.cur_ch = 0;
        if h.channels == 0 || h.channels as usize > MAX_CHANNELS {
            return Err(Error::Invalid);
        }
        let n = h.channels as usize;
        for (ch, (chan, &at)) in self.chans[..n]
            .iter_mut()
            .zip(&layout.starts[..n])
            .enumerate()
        {
            chan.start(buf, at, h.block_size, channel_bits(h, bits, ch))?;
        }
        self.next = 0;
        Ok(())
    }

    /// Inter-channel samples not yet decoded.
    pub fn remaining(&self) -> u32 {
        self.header.block_size - self.next
    }

    /// The frame being decoded.
    pub fn header(&self) -> &FrameHeader {
        &self.header
    }

    /// Decode into `out`, interleaved in channel order at full depth, as
    /// many inter-channel samples as it holds whole, the frame has left, and
    /// `budget` pays for (it never spends more). `buf` is the frame given to
    /// [`FrameDecoder::start`]. Returns the inter-channel samples written; a
    /// sample the budget ran out inside resumes on the next call.
    pub fn decode(&mut self, buf: &[u8], out: &mut [i32], budget: &mut u32) -> usize {
        let chs = self.header.channels as usize;
        if chs == 0 {
            return 0;
        }
        let mut done = 0;
        for frame in out.chunks_exact_mut(chs) {
            if self.next >= self.header.block_size {
                break;
            }
            let n = self.next;
            while (self.cur_ch as usize) < chs {
                let c = self.cur_ch as usize;
                match self.chans[c].sample(buf, n, budget) {
                    Some(v) => self.cur[c] = v,
                    None => return done,
                }
                self.cur_ch += 1;
            }
            self.cur_ch = 0;
            let mut v = self.cur;
            // §4.2: undo the stereo decorrelation.
            match self.header.assignment {
                Assignment::Independent => {}
                Assignment::LeftSide => v[1] = v[0].wrapping_sub(v[1]),
                Assignment::SideRight => v[0] = v[0].wrapping_add(v[1]),
                Assignment::MidSide => {
                    let side = v[1];
                    let mid = v[0].wrapping_shl(1) | (side & 1);
                    v[0] = mid.wrapping_add(side) >> 1;
                    v[1] = mid.wrapping_sub(side) >> 1;
                }
            }
            for (o, &s) in frame.iter_mut().zip(&v[..chs]) {
                *o = s as i32;
            }
            self.next += 1;
            done += 1;
        }
        done
    }
}

/// Scan and decode the whole frame at the start of `buf` into `out`
/// (interleaved, full depth), which must hold `block_size * channels`
/// samples, without a budget. Returns the header and the frame's length in
/// bytes.
pub fn decode_frame(
    buf: &[u8],
    stream_bits: u32,
    out: &mut [i32],
) -> Result<(FrameHeader, usize), Error> {
    let h = parse_frame_header(buf)?;
    let bits = h.bits_or(stream_bits);
    let layout = scan_frame(buf, &h, bits)?;
    if out.len() < (h.block_size * h.channels) as usize {
        return Err(Error::Invalid);
    }
    let mut dec = FrameDecoder::new();
    dec.start(buf, &h, bits, &layout)?;
    while dec.remaining() > 0 {
        let mut budget = u32::MAX;
        let at = (h.block_size - dec.remaining()) as usize * h.channels as usize;
        dec.decode(buf, &mut out[at..], &mut budget);
    }
    Ok((h, layout.len))
}

// ============================================================================
// MD5 (RFC 1321) — STREAMINFO's checksum (§8.2)
// ============================================================================

/// RFC 1321 §3.4: T[i] = floor(2^32 * |sin(i)|), i = 1..64.
const MD5_T: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

/// RFC 1321 §3.4: the per-step rotations, four per round.
const MD5_S: [[u32; 4]; 4] = [
    [7, 12, 17, 22],
    [5, 9, 14, 20],
    [4, 11, 16, 23],
    [6, 10, 15, 21],
];

/// An MD5 digest in progress (RFC 1321).
#[derive(Clone, Copy)]
pub struct Md5 {
    state: [u32; 4],
    buf: [u8; 64],
    /// Message bytes so far.
    len: u64,
}

impl Default for Md5 {
    fn default() -> Self {
        Self::new()
    }
}

impl Md5 {
    /// RFC 1321 §3.3: the initial words A, B, C, D.
    pub const fn new() -> Self {
        Self {
            state: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476],
            buf: [0; 64],
            len: 0,
        }
    }

    /// RFC 1321 §3.4: one 16-word block.
    fn block(&mut self, block: &[u8; 64]) {
        let mut x = [0u32; 16];
        for (w, b) in x.iter_mut().zip(block.chunks_exact(4)) {
            *w = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        }
        let [mut a, mut b, mut c, mut d] = self.state;
        for (i, &k) in MD5_T.iter().enumerate() {
            let round = i >> 4;
            let (f, g) = match round {
                0 => ((b & c) | (!b & d), i),
                1 => ((b & d) | (c & !d), (5 * i + 1) & 15),
                2 => (b ^ c ^ d, (3 * i + 5) & 15),
                _ => (c ^ (b | !d), (7 * i) & 15),
            };
            let t = a
                .wrapping_add(f)
                .wrapping_add(x[g])
                .wrapping_add(k)
                .rotate_left(MD5_S[round][i & 3]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(t);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
    }

    pub fn update(&mut self, mut data: &[u8]) {
        let mut fill = (self.len & 63) as usize;
        self.len = self.len.wrapping_add(data.len() as u64);
        while !data.is_empty() {
            let take = (64 - fill).min(data.len());
            self.buf[fill..fill + take].copy_from_slice(&data[..take]);
            fill += take;
            data = &data[take..];
            if fill == 64 {
                let block = self.buf;
                self.block(&block);
                fill = 0;
            }
        }
    }

    /// RFC 1321 §3.1–§3.2, §3.5: pad, append the bit length, emit A..D.
    pub fn finish(mut self) -> [u8; 16] {
        let bit_len = self.len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.len & 63 != 56 {
            self.update(&[0]);
        }
        self.update(&bit_len.to_le_bytes());
        let mut out = [0u8; 16];
        for (o, w) in out.chunks_exact_mut(4).zip(self.state) {
            o.copy_from_slice(&w.to_le_bytes());
        }
        out
    }
}

/// Feed interleaved samples of depth `bits` to `md5` as §8.2 states them:
/// little-endian, sign-extended to whole bytes.
pub fn md5_samples(md5: &mut Md5, samples: &[i32], bits: u32) {
    let width = (bits.clamp(1, 32) as usize).div_ceil(8);
    for &s in samples {
        md5.update(&s.to_le_bytes()[..width]);
    }
}
