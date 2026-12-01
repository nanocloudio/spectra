//! Matroska / WebM muxer core: fluxor encoded-media record streams in (one per
//! track port), one forward-only Matroska or WebM file out.
//!
//! Clean-room implementation of the released specification `mkv_mux` r02
//! (`.context/clean_room/mkv_mux/spec/mkv_mux_r02_released.md`), which
//! replaces r01 and keeps its section and decision numbers. Constants and
//! rules r02 changed cite `[spec r02 §x.y]`; the rest keep their r01
//! citations, whose sections r02 leaves as they were.
//!
//! **Shape.** `no_std`, no allocation: the caller sizes one byte region with
//! [`mem_bytes`] and passes it to every call. Per bound port the region holds
//! a ring of `queue_bytes` (stored units and the unit under assembly) and the
//! held `STREAM` record with the CodecPrivate built from it; after them come
//! one output buffer (the header, then each cluster whole, then the Cues in
//! pieces) and the cue table.
//!
//! **Input** is events, one port at a time: a `STREAM` description
//! ([`Mux::stream_area`], [`Mux::on_stream`]), `UNIT` fragments
//! ([`Mux::on_fragment`], [`Mux::payload`], [`Mux::fragment_end`]), `END`
//! or end of input ([`Mux::end_input`]) and contract faults ([`Mux::fault`]).
//! The record parsing itself is the `mux` module's reader
//! (`modules/app/mux/reader.rs`), which uses the contract crate; this file is
//! compiled standalone and reads none. [`Mux::payload`] answers how many
//! bytes it took (backpressure, D-38).
//!
//! **Output.** [`Mux::step`] does one bounded unit of work; [`Mux::output`]
//! and [`Mux::consume`] hand the produced bytes over. Work is sliced by
//! [`CHUNK`]-byte pieces and no decision reads the slicing, so the bytes are
//! the same however the input was split or the output drained (D-50, D-51).
//!
//! **Arithmetic.** Integers only. The only divisions are §8.4's, done by the
//! 64-by-32 shift-and-subtract [`udiv`] with a `NonZeroU32` divisor.

use core::num::NonZeroU32;

// ── The record contract's wire values [spec r01 §2.1] ─────────────────────
//
// The core reads no contract crate (it is compiled standalone); the reader
// that does (`modules/app/mux/reader.rs`) pins these against it.

pub const CODEC_PCMU: u8 = 0;
pub const CODEC_AAC: u8 = 1;
pub const CODEC_MP3: u8 = 2;
pub const CODEC_OPUS: u8 = 3;
pub const CODEC_H264: u8 = 4;
pub const CODEC_H265: u8 = 5;
pub const CODEC_VP8: u8 = 6;
pub const CODEC_PCMA: u8 = 7;
pub const PACKING_RAW: u8 = 0;
pub const PACKING_FRAMED: u8 = 1;
pub const PACKING_ANNEXB: u8 = 2;
pub const PACKING_LENGTH_PREFIXED: u8 = 3;
pub const FLAG_KEY: u8 = 0x01;
pub const FLAG_CONTINUES: u8 = 0x04;
pub const FLAG_TRUNCATED: u8 = 0x08;
/// A `STREAM` record's fixed header [spec r01 §2.1].
pub const STREAM_HEADER: usize = 12;

/// H.264, H.265 and VP8 are video [spec r01 §3.1 TrackType].
pub fn is_video(codec: u8) -> bool {
    codec == CODEC_H264 || codec == CODEC_H265 || codec == CODEC_VP8
}

/// A held `STREAM` description [spec r01 §2.1].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Desc {
    pub codec: u8,
    pub packing: u8,
    pub channels: u8,
    pub clock_rate: u32,
}

// ── Limits and constants ──────────────────────────────────────────────────

/// Most track ports [spec r01 §1, §2.2 D-1].
pub const MAX_PORTS: usize = 15;
/// Largest `STREAM` config held [spec r01 §2.4 D-4].
pub const CONFIG_MAX: usize = 65536;
/// Bytes of the per-port description area: the 12-byte `STREAM` header, then
/// the config (or the CodecPrivate built in its place) [spec r01 §12.1].
pub const PRIV_CAP: usize = STREAM_HEADER + CONFIG_MAX;
/// Per-unit metadata counted against the queue [spec r01 §12.1: "at most 32
/// bytes each"].
const META: u32 = 32;
/// Bytes moved, scanned or written in one bounded step [spec r01 §12.2 D-51:
/// B ≤ 64 KiB, an implementation constant].
pub const CHUNK: usize = 16384;
/// Room kept in front of a cluster's data for its ID and size field
/// [spec r01 §6.4 D-32: "at most 12"].
const CL_RESERVE: usize = 12;
/// One cue table entry [spec r01 §12.1: t 8, cluster position 8, relative
/// position 4, track 1, padding].
const CUE_ENTRY: usize = 24;
/// A header's fixed part plus a TrackEntry's elements other than its
/// CodecPrivate, generously [spec r01 §12.1: "≤ 200 + N × (65536 + 160)"].
const HEADER_FIXED: usize = 512;
const HEADER_PER_TRACK: usize = 256;

/// `pts`/`dts` bound: the open interval (-2^53, 2^53) [spec r01 §2.5 step 3,
/// §8.3].
const TIME_LIMIT: i64 = 1 << 53;
/// Lowest block time written [spec r01 §2.5 step 7, §8.5 D-41].
const T_MIN: i64 = -32768;
/// Most presentation delay t − k, in ms [spec r02 §2.5 step 8, §8.8 D-54].
const REORDER_MAX: i64 = 32768;
/// Signed 16-bit block offset range [spec r01 §6.3 rule 2].
const REL_MIN: i64 = -32768;
const REL_MAX: i64 = 32767;
/// Most `clock_rate` for G.711 [spec r01 §3.8 D-12].
const G711_RATE_MAX: u32 = 384_000;
/// Opus constants [spec r01 §8.6 D-42].
const OPUS_RATE: u32 = 48_000;
const SEEK_PRE_ROLL_NS: u64 = 80_000_000;
const NANOS: u64 = 1_000_000_000;
/// The only TimestampScale written [spec r01 §5.6 D-22].
const TIMESTAMP_SCALE: u64 = 1_000_000;
/// Floats are exact below 2^24 [spec r01 §5.1.4 D-17].
const FLOAT_EXACT: u32 = 1 << 24;
/// Most distinct parameter sets of each kind in a built record
/// [spec r02 §3.2.3 D-8, §3.3.2 D-9: 31 VPS, 31 SPS, 255 PPS].
const SPS_MAX: usize = 31;
const PPS_MAX: usize = 255;
const VPS_MAX: usize = 31;
const PS_SLOTS: usize = VPS_MAX + SPS_MAX + PPS_MAX;
/// A parsed dimension above this fails the parse [spec r01 §4.1.1].
const DIM_MAX: i64 = 65535;

// ── Element IDs [spec r01 §5.14] ──────────────────────────────────────────

const ID_EBML: u32 = 0x1A45_DFA3;
const ID_EBML_VERSION: u32 = 0x4286;
const ID_EBML_READ_VERSION: u32 = 0x42F7;
const ID_EBML_MAX_ID_LENGTH: u32 = 0x42F2;
const ID_EBML_MAX_SIZE_LENGTH: u32 = 0x42F3;
const ID_DOC_TYPE: u32 = 0x4282;
const ID_DOC_TYPE_VERSION: u32 = 0x4287;
const ID_DOC_TYPE_READ_VERSION: u32 = 0x4285;
const ID_SEGMENT: u32 = 0x1853_8067;
const ID_SEEK_HEAD: u32 = 0x114D_9B74;
const ID_SEEK: u32 = 0x4DBB;
const ID_SEEK_ID: u32 = 0x53AB;
const ID_SEEK_POSITION: u32 = 0x53AC;
const ID_INFO: u32 = 0x1549_A966;
const ID_SEGMENT_UUID: u32 = 0x73A4;
const ID_TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const ID_MUXING_APP: u32 = 0x4D80;
const ID_WRITING_APP: u32 = 0x5741;
const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_UID: u32 = 0x73C5;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_FLAG_LACING: u32 = 0x9C;
const ID_LANGUAGE: u32 = 0x22_B59C;
const ID_CODEC_ID: u32 = 0x86;
const ID_CODEC_PRIVATE: u32 = 0x63A2;
const ID_CODEC_DELAY: u32 = 0x56AA;
const ID_SEEK_PRE_ROLL: u32 = 0x56BB;
const ID_VIDEO: u32 = 0xE0;
const ID_PIXEL_WIDTH: u32 = 0xB0;
const ID_PIXEL_HEIGHT: u32 = 0xBA;
const ID_COLOUR: u32 = 0x55B0;
const ID_MATRIX: u32 = 0x55B1;
const ID_RANGE: u32 = 0x55B9;
const ID_TRANSFER: u32 = 0x55BA;
const ID_PRIMARIES: u32 = 0x55BB;
const ID_AUDIO: u32 = 0xE1;
const ID_SAMPLING_FREQUENCY: u32 = 0xB5;
const ID_OUTPUT_SAMPLING_FREQUENCY: u32 = 0x78B5;
const ID_CHANNELS: u32 = 0x9F;
const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_TIMESTAMP: u32 = 0xE7;
const ID_SIMPLE_BLOCK: u32 = 0xA3;
const ID_CUES: u32 = 0x1C53_BB6B;
const ID_CUE_POINT: u32 = 0xBB;
const ID_CUE_TIME: u32 = 0xB3;
const ID_CUE_TRACK_POSITIONS: u32 = 0xB7;
const ID_CUE_TRACK: u32 = 0xF7;
const ID_CUE_CLUSTER_POSITION: u32 = 0xF1;
const ID_CUE_RELATIVE_POSITION: u32 = 0xF0;

/// The Segment's unknown size [spec r01 §5.4 D-20].
const UNKNOWN_SIZE: [u8; 8] = [0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF];
/// SeekHead size, and so the Segment position of Info [spec r01 §5.5 D-21].
const SEEK_HEAD_LEN: u64 = 39;
/// TrackType values [spec r01 §5.7 D-25].
const TRACK_VIDEO: u64 = 1;
const TRACK_AUDIO: u64 = 2;
/// CodecIDs [spec r01 §3.1], indexed by the contract's codec byte (PCMU 0,
/// AAC 1, MP3 2, Opus 3, H.264 4, H.265 5, VP8 6, PCMA 7) into one text.
const CODEC_ID_TEXT: [u8; 64] =
    *b"A_MS/ACMA_AACA_MPEG/L3A_OPUSV_MPEG4/ISO/AVCV_MPEGH/ISO/HEVCV_VP8";
const CODEC_ID_AT: [(u8, u8); 8] = [
    (0, 8),
    (8, 5),
    (13, 9),
    (22, 6),
    (28, 15),
    (43, 16),
    (59, 5),
    (0, 8),
];
/// Added to a seed's argument when mix(s + n) is 0 [spec r02 §5.6.1 D-24].
const UID_FALLBACK: u64 = 16;
/// SimpleBlock keyframe flag [spec r01 §6.1, §6.2 D-30].
const BLOCK_KEY: u8 = 0x80;

// ── Parameters [spec r01 §10] ──────────────────────────────────────────────

/// A colour parameter that is not set.
pub const COLOUR_UNSET: u8 = 0xFF;

/// The muxer's parameters [spec r01 §10]. `Params::DEFAULT` holds the
/// defaults; [`Params::validate`] applies D-49.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Params {
    /// DocType `webm` and its restrictions [spec r01 §5.13 D-28].
    pub webm: bool,
    pub cluster_ms: u32,
    pub cluster_bytes: u32,
    pub max_unit_bytes: u32,
    pub queue_bytes: u32,
    pub cues: bool,
    pub cues_max: u32,
    /// Language codes; `lang_count` 0 means "one code for every track",
    /// `languages[0]`; otherwise the codes of ports 0.. in order.
    pub languages: [[u8; 3]; MAX_PORTS],
    pub lang_count: u8,
    /// MatrixCoefficients, Range, TransferCharacteristics, Primaries, each
    /// [`COLOUR_UNSET`] when not set.
    pub colour: [u8; 4],
    pub uid_seed: Option<u64>,
}

impl Params {
    /// The defaults [spec r01 §10].
    pub const DEFAULT: Params = Params {
        webm: false,
        cluster_ms: 5000,
        cluster_bytes: 2_097_152,
        max_unit_bytes: 1_048_576,
        queue_bytes: 4_194_304,
        cues: true,
        cues_max: 4096,
        languages: [*b"und"; MAX_PORTS],
        lang_count: 0,
        colour: [COLOUR_UNSET; 4],
        uid_seed: None,
    };

    /// Refuse a value outside its range or a broken combination
    /// [spec r01 §10, D-49].
    pub fn validate(&self) -> Result<(), ParamError> {
        if !(1..=32767).contains(&self.cluster_ms) {
            return Err(ParamError::ClusterMs);
        }
        if !(64..=268_435_455).contains(&self.cluster_bytes) {
            return Err(ParamError::ClusterBytes);
        }
        if !(16..=16_777_216).contains(&self.max_unit_bytes) {
            return Err(ParamError::MaxUnitBytes);
        }
        if self.queue_bytes < self.max_unit_bytes + 64 || self.queue_bytes > 268_435_455 {
            return Err(ParamError::QueueBytes);
        }
        if !(2..=65536).contains(&self.cues_max) {
            return Err(ParamError::CuesMax);
        }
        // cluster_bytes ≥ max_unit_bytes + floor(max_unit_bytes / 4) + 32.
        let need = self.max_unit_bytes + (self.max_unit_bytes >> 2) + 32;
        if self.cluster_bytes < need {
            return Err(ParamError::ClusterBytes);
        }
        if self.lang_count as usize > MAX_PORTS {
            return Err(ParamError::Language);
        }
        let n = if self.lang_count == 0 {
            1
        } else {
            self.lang_count as usize
        };
        for code in &self.languages[..n] {
            if !code.iter().all(u8::is_ascii_lowercase) {
                return Err(ParamError::Language);
            }
        }
        let [m, r, t, p] = self.colour;
        // ITU-T H.273 code points as RFC 9559 adopts them; reserved refused.
        if m != COLOUR_UNSET && !(m <= 2 || (4..=14).contains(&m)) {
            return Err(ParamError::Colour);
        }
        if r != COLOUR_UNSET && r > 3 {
            return Err(ParamError::Colour);
        }
        if t != COLOUR_UNSET && !(t == 1 || t == 2 || (4..=18).contains(&t)) {
            return Err(ParamError::Colour);
        }
        if p != COLOUR_UNSET && !(p == 1 || p == 2 || (4..=12).contains(&p) || p == 22) {
            return Err(ParamError::Colour);
        }
        Ok(())
    }

    /// Parse the `language` parameter: one code, or a comma-separated list of
    /// up to 15 [spec r01 §10]. `Err` refuses it (D-49).
    pub fn set_language(&mut self, text: &[u8]) -> Result<(), ParamError> {
        let mut count = 0usize;
        let mut i = 0;
        loop {
            if i + 3 > text.len() || count == MAX_PORTS {
                return Err(ParamError::Language);
            }
            let code = [text[i], text[i + 1], text[i + 2]];
            if !code.iter().all(u8::is_ascii_lowercase) {
                return Err(ParamError::Language);
            }
            self.languages[count] = code;
            count += 1;
            i += 3;
            if i == text.len() {
                break;
            }
            if text[i] != b',' {
                return Err(ParamError::Language);
            }
            i += 1;
        }
        if count == 1 {
            self.lang_count = 0;
        } else {
            self.lang_count = count as u8;
        }
        Ok(())
    }

    fn language(&self, port: usize) -> [u8; 3] {
        if self.lang_count == 0 {
            self.languages[0]
        } else if port < self.lang_count as usize {
            self.languages[port]
        } else {
            *b"und"
        }
    }
}

/// Which parameter was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamError {
    ClusterMs,
    ClusterBytes,
    MaxUnitBytes,
    QueueBytes,
    CuesMax,
    Language,
    Colour,
}

// ── Memory layout ─────────────────────────────────────────────────────────

/// Bytes of one bound port's slot: its queue, then its description area.
fn slot_bytes(p: &Params) -> usize {
    p.queue_bytes as usize + PRIV_CAP
}

/// Bytes of the shared output buffer: a whole cluster with its ID and size,
/// or the whole header, whichever is larger.
fn out_bytes(p: &Params, slots: usize) -> usize {
    let cluster = p.cluster_bytes as usize + CL_RESERVE;
    let header = HEADER_FIXED + slots * (PRIV_CAP + HEADER_PER_TRACK);
    if cluster > header {
        cluster
    } else {
        header
    }
}

/// The region a muxer with these parameters and bound ports needs
/// [spec r01 §12.1].
pub fn mem_bytes(p: &Params, bound: u16) -> usize {
    let slots = (bound & ((1 << MAX_PORTS) - 1)).count_ones() as usize;
    slots * slot_bytes(p) + out_bytes(p, slots) + p.cues_max as usize * CUE_ENTRY
}

// ── Integer helpers ───────────────────────────────────────────────────────

/// `floor(n / d)` by restoring shift-and-subtract [spec r01 §8.4].
pub fn udiv(mut n: u64, d: NonZeroU32) -> u64 {
    let d = u64::from(d.get());
    let (mut q, mut r) = (0u64, 0u64);
    let mut i = 0;
    while i < 64 {
        r = (r << 1) | (n >> 63);
        n <<= 1;
        q <<= 1;
        if r >= d {
            r -= d;
            q |= 1;
        }
        i += 1;
    }
    q
}

/// Signed floor division by a positive 32-bit value [spec r01 §8.4].
fn floor_div(n: i64, d: NonZeroU32) -> i64 {
    if n >= 0 {
        udiv(n as u64, d) as i64
    } else {
        let m = n.unsigned_abs() + u64::from(d.get() - 1);
        -(udiv(m, d) as i64)
    }
}

/// `ms(x, r) = floor((x × 1000 + floor(r / 2)) / r)` [spec r01 §8.3 D-40].
pub fn ms(x: i64, r: NonZeroU32) -> i64 {
    floor_div(x * 1000 + i64::from(r.get() >> 1), r)
}

/// The Opus divisor 48000 [spec r01 §8.4, §8.6].
const RATE_48K: NonZeroU32 = match NonZeroU32::new(OPUS_RATE) {
    Some(v) => v,
    None => unreachable!(),
};

/// splitmix64's output function [spec r01 §5.6.1 D-24].
pub fn mix(x: u64) -> u64 {
    let x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Bytes in the minimal unsigned encoding, at least one [spec r01 §5.1.3].
fn uint_len(v: u64) -> usize {
    let mut n = 1;
    while n < 8 && v >> (8 * n) != 0 {
        n += 1;
    }
    n
}

/// Width of the shortest size VINT whose value is not all ones
/// [spec r01 §5.1.2 D-16].
fn vint_len(n: u64) -> usize {
    let mut w = 1;
    while w < 8 && n >= (1u64 << (7 * w)) - 1 {
        w += 1;
    }
    w
}

/// Bytes of an element ID, marker bits included [spec r01 §5.1.1].
fn id_len(id: u32) -> usize {
    if id >= 0x0100_0000 {
        4
    } else if id >= 0x1_0000 {
        3
    } else if id >= 0x100 {
        2
    } else {
        1
    }
}

/// Bytes of a whole element with `data` bytes of data.
fn el_len(id: u32, data: u64) -> u64 {
    id_len(id) as u64 + vint_len(data) as u64 + data
}

fn uint_el_len(id: u32, v: u64) -> u64 {
    el_len(id, uint_len(v) as u64)
}

/// binary32 bits of an integer rate 0 < n < 2^24 [spec r01 §5.1.4 D-17].
fn float_bits(n: u32) -> u32 {
    let e = 31 - n.leading_zeros();
    let mantissa = (n << (23 - e)) & 0x7F_FFFF;
    ((127 + e) << 23) | mantissa
}

/// A byte writer over a slice.
struct W<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl W<'_> {
    fn byte(&mut self, b: u8) {
        self.buf[self.pos] = b;
        self.pos += 1;
    }

    fn bytes(&mut self, d: &[u8]) {
        self.buf[self.pos..self.pos + d.len()].copy_from_slice(d);
        self.pos += d.len();
    }

    fn be(&mut self, v: u64, n: usize) {
        let mut i = n;
        while i > 0 {
            i -= 1;
            self.byte((v >> (8 * i)) as u8);
        }
    }

    fn id(&mut self, id: u32) {
        self.be(u64::from(id), id_len(id));
    }

    fn vint(&mut self, n: u64) {
        let w = vint_len(n);
        // First byte: the width marker and the value's top bits.
        let top = if w == 8 { 0 } else { n >> (8 * (w - 1)) };
        self.byte(((1u32 << (8 - w)) as u64 | top) as u8);
        self.be(n, w - 1);
    }

    fn uint_el(&mut self, id: u32, v: u64) {
        self.id(id);
        let n = uint_len(v);
        self.vint(n as u64);
        self.be(v, n);
    }

    fn bin_el(&mut self, id: u32, d: &[u8]) {
        self.id(id);
        self.vint(d.len() as u64);
        self.bytes(d);
    }

    fn float_el(&mut self, id: u32, rate: u32) {
        self.id(id);
        self.vint(4);
        self.be(u64::from(float_bits(rate)), 4);
    }

    /// Open a master element: reserve room for its ID and size.
    fn begin(&mut self) -> usize {
        let mark = self.pos;
        self.pos += CL_RESERVE;
        mark
    }

    /// Close a master element opened at `mark`: write its ID and minimal size
    /// and move its data down behind them.
    fn end(&mut self, mark: usize, id: u32) {
        let data_at = mark + CL_RESERVE;
        let len = self.pos - data_at;
        let head = id_len(id) + vint_len(len as u64);
        self.pos = mark;
        self.id(id);
        self.vint(len as u64);
        // Move the data down (`head` ≤ 12, so the copy runs low to high).
        // A loop, not `copy_within`, whose panic message is a table of
        // string references a PIC module cannot hold.
        let mut i = 0;
        while i < len {
            self.buf[mark + head + i] = self.buf[data_at + i];
            i += 1;
        }
        self.pos = mark + head + len;
    }
}

// ── Bit reading (SPS, AudioSpecificConfig) ────────────────────────────────

/// MSB-first bit reader; with `ep`, an emulation-prevention `03` after two
/// `00` bytes is skipped [spec r01 §4.1.1].
pub struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
    cur: u8,
    left: u8,
    zeros: u8,
    ep: bool,
}

impl<'a> Bits<'a> {
    pub fn new(d: &'a [u8], ep: bool) -> Self {
        Bits {
            d,
            pos: 0,
            cur: 0,
            left: 0,
            zeros: 0,
            ep,
        }
    }

    fn load(&mut self) -> Option<()> {
        let mut b = *self.d.get(self.pos)?;
        self.pos += 1;
        if self.ep && self.zeros >= 2 && b == 0x03 {
            self.zeros = 0;
            b = *self.d.get(self.pos)?;
            self.pos += 1;
        }
        self.zeros = if b == 0 {
            self.zeros.saturating_add(1)
        } else {
            0
        };
        self.cur = b;
        self.left = 8;
        Some(())
    }

    fn bit(&mut self) -> Option<u32> {
        if self.left == 0 {
            self.load()?;
        }
        self.left -= 1;
        Some(u32::from((self.cur >> self.left) & 1))
    }

    pub fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        let mut i = 0;
        while i < n {
            v = (v << 1) | self.bit()?;
            i += 1;
        }
        Some(v)
    }

    pub fn skip(&mut self, n: u32) -> Option<()> {
        let mut i = 0;
        while i < n {
            self.bit()?;
            i += 1;
        }
        Some(())
    }

    /// ue(v); more than 31 leading zeros fails [spec r01 §4.1.1].
    pub fn ue(&mut self) -> Option<u64> {
        let mut lz = 0u32;
        while self.bit()? == 0 {
            lz += 1;
            if lz > 31 {
                return None;
            }
        }
        Some((1u64 << lz) - 1 + u64::from(self.u(lz)?))
    }

    pub fn se(&mut self) -> Option<i64> {
        let k = self.ue()?;
        if k & 1 == 1 {
            Some(((k + 1) >> 1) as i64)
        } else {
            Some(-((k >> 1) as i64))
        }
    }
}

/// What an SPS yields.
#[derive(Clone, Copy, Default)]
pub struct Sps {
    pub width: u32,
    pub height: u32,
    pub chroma: u32,
    pub depth_luma: u32,
    pub depth_chroma: u32,
    /// H.265 only.
    pub max_sub_layers_minus1: u32,
    pub nesting: u32,
}

fn dim(v: i64) -> Option<u32> {
    if v <= 0 || v > DIM_MAX {
        None
    } else {
        Some(v as u32)
    }
}

/// H.264 SPS facts [spec r01 §4.1.1]. `nal` includes its 1-byte header.
pub fn h264_sps(nal: &[u8]) -> Option<Sps> {
    let mut r = Bits::new(nal.get(1..)?, true);
    let profile = r.u(8)?;
    r.skip(16)?; // constraint flags and reserved, level_idc
    r.ue()?; // seq_parameter_set_id
    let mut s = Sps {
        chroma: 1,
        ..Sps::default()
    };
    let mut separate = 0;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma = r.ue()?;
        if chroma > 3 {
            return None;
        }
        s.chroma = chroma as u32;
        if chroma == 3 {
            separate = r.u(1)?;
        }
        s.depth_luma = r.ue()? as u32;
        s.depth_chroma = r.ue()? as u32;
        r.skip(1)?; // qpprime_y_zero_transform_bypass_flag
        if r.u(1)? == 1 {
            let lists = if chroma != 3 { 8 } else { 12 };
            let mut i = 0;
            while i < lists {
                if r.u(1)? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i64, 8i64);
                    let mut j = 0;
                    while j < size {
                        if next != 0 {
                            let delta = r.se()?;
                            next = (last + delta + 256) & 0xFF;
                        }
                        if next != 0 {
                            last = next;
                        }
                        j += 1;
                    }
                }
                i += 1;
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    let poc_type = r.ue()?;
    if poc_type == 0 {
        r.ue()?;
    } else if poc_type == 1 {
        r.skip(1)?;
        r.se()?;
        r.se()?;
        let n = r.ue()?;
        let mut i = 0;
        while i < n {
            r.se()?;
            i += 1;
        }
    }
    r.ue()?; // max_num_ref_frames
    r.skip(1)?; // gaps_in_frame_num_value_allowed_flag
    let w_mbs = r.ue()? as i64 + 1;
    let h_map = r.ue()? as i64 + 1;
    let frame_mbs_only = r.u(1)? as i64;
    if frame_mbs_only == 0 {
        r.skip(1)?;
    }
    r.skip(1)?; // direct_8x8_inference_flag
    let (mut cl, mut cr, mut ct, mut cb) = (0i64, 0i64, 0i64, 0i64);
    if r.u(1)? == 1 {
        cl = r.ue()? as i64;
        cr = r.ue()? as i64;
        ct = r.ue()? as i64;
        cb = r.ue()? as i64;
    }
    let array_type = if separate == 1 { 0 } else { s.chroma };
    let (crop_x, crop_y) = if array_type == 0 {
        (1, 2 - frame_mbs_only)
    } else {
        let sub_w = if s.chroma == 3 { 1 } else { 2 };
        let sub_h = if s.chroma == 1 { 2 } else { 1 };
        (sub_w, sub_h * (2 - frame_mbs_only))
    };
    s.width = dim(w_mbs * 16 - crop_x * (cl + cr))?;
    s.height = dim((2 - frame_mbs_only) * h_map * 16 - crop_y * (ct + cb))?;
    Some(s)
}

/// The 12 general profile_tier_level bytes of an H.265 SPS [spec r01 §3.3.2].
pub fn h265_ptl(nal: &[u8]) -> Option<[u8; 12]> {
    let mut r = Bits::new(nal.get(2..)?, true);
    r.skip(8)?;
    let mut out = [0u8; 12];
    for b in out.iter_mut() {
        *b = r.u(8)? as u8;
    }
    Some(out)
}

/// H.265 SPS facts [spec r01 §4.1.2]. `nal` includes its 2-byte header.
pub fn h265_sps(nal: &[u8]) -> Option<Sps> {
    let mut r = Bits::new(nal.get(2..)?, true);
    r.skip(4)?; // sps_video_parameter_set_id
    let msl = r.u(3)?;
    let nesting = r.u(1)?;
    r.skip(96)?; // general profile_tier_level
    let mut flags = [(0u32, 0u32); 8];
    let mut i = 0;
    while i < msl {
        flags[i as usize] = (r.u(1)?, r.u(1)?);
        i += 1;
    }
    if msl > 0 {
        let mut i = msl;
        while i < 8 {
            r.skip(2)?;
            i += 1;
        }
    }
    let mut i = 0;
    while i < msl {
        let (pp, lp) = flags[i as usize];
        if pp == 1 {
            r.skip(88)?;
        }
        if lp == 1 {
            r.skip(8)?;
        }
        i += 1;
    }
    r.ue()?; // sps_seq_parameter_set_id
    let chroma = r.ue()?;
    if chroma > 3 {
        return None;
    }
    let mut separate = 0;
    if chroma == 3 {
        separate = r.u(1)?;
    }
    let w = r.ue()? as i64;
    let h = r.ue()? as i64;
    let (mut cl, mut cr, mut ct, mut cb) = (0i64, 0i64, 0i64, 0i64);
    if r.u(1)? == 1 {
        cl = r.ue()? as i64;
        cr = r.ue()? as i64;
        ct = r.ue()? as i64;
        cb = r.ue()? as i64;
    }
    let depth_luma = r.ue()? as u32;
    let depth_chroma = r.ue()? as u32;
    // H.265 Table 6-1.
    let (sub_w, sub_h) = if chroma == 0 || separate == 1 {
        (1, 1)
    } else if chroma == 1 {
        (2, 2)
    } else if chroma == 2 {
        (2, 1)
    } else {
        (1, 1)
    };
    Some(Sps {
        width: dim(w - sub_w * (cl + cr))?,
        height: dim(h - sub_h * (ct + cb))?,
        chroma: chroma as u32,
        depth_luma,
        depth_chroma,
        max_sub_layers_minus1: msl,
        nesting,
    })
}

/// AAC sampling-frequency index table [spec r01 §4.2.1].
pub const AAC_RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

fn aac_rate(r: &mut Bits<'_>) -> Option<u32> {
    let i = r.u(4)?;
    let rate = if i == 15 {
        r.u(24)?
    } else if (i as usize) < AAC_RATES.len() {
        AAC_RATES[i as usize]
    } else {
        return None;
    };
    // An explicit rate of 0 is a parse failure: the fact is not found
    // [spec r02 §4.2.1, C-5].
    if rate == 0 {
        None
    } else {
        Some(rate)
    }
}

/// Channels from channelConfiguration [spec r01 §4.2.1 D-14].
fn aac_channels(cfg: u32, record: u8) -> u32 {
    if (1..=6).contains(&cfg) {
        cfg
    } else if cfg == 7 {
        8
    } else {
        u32::from(record)
    }
}

/// AudioSpecificConfig facts: (rate, output rate or 0, channels)
/// [spec r01 §4.2.1].
fn asc_facts(asc: &[u8], record_channels: u8) -> Option<(u32, u32, u32)> {
    let mut r = Bits::new(asc, false);
    let mut aot = r.u(5)?;
    if aot == 31 {
        aot = 32 + r.u(6)?;
    }
    let rate = aac_rate(&mut r)?;
    let cfg = r.u(4)?;
    let out = if aot == 5 || aot == 29 {
        aac_rate(&mut r)?
    } else {
        0
    };
    Some((rate, out, aac_channels(cfg, record_channels)))
}

/// MP3 header facts: (rate, channels) [spec r01 §4.2.3 D-15].
fn mp3_facts(h: [u8; 4]) -> Option<(u32, u32)> {
    let h = u32::from_be_bytes(h);
    let version = (h >> 19) & 3;
    let s = ((h >> 10) & 3) as usize;
    if h >> 21 != 0x7FF || version == 1 || (h >> 17) & 3 != 1 || (h >> 12) & 0xF == 0xF || s == 3 {
        return None;
    }
    // By version: 0 MPEG-2.5, 1 reserved (refused above), 2 MPEG-2, 3 MPEG-1.
    const RATES: [[u32; 3]; 4] = [
        [11025, 12000, 8000],
        [0, 0, 0],
        [22050, 24000, 16000],
        [44100, 48000, 32000],
    ];
    let rate = RATES[version as usize][s];
    let channels = if (h >> 6) & 3 == 3 { 1 } else { 2 };
    Some((rate, channels))
}

/// An ADTS header's (profile, sfi, channel_configuration, header length)
/// [spec r01 §3.5.2 D-10].
fn adts(h: &[u8; 9], len: u32) -> Option<(u8, u8, u8, u32)> {
    if h[0] != 0xFF || h[1] & 0xF6 != 0xF0 {
        return None;
    }
    let profile = h[2] >> 6;
    let sfi = (h[2] >> 2) & 0x0F;
    let ch = ((h[2] & 1) << 2) | (h[3] >> 6);
    let frame_len = (u32::from(h[3] & 3) << 11) | (u32::from(h[4]) << 3) | u32::from(h[5] >> 5);
    let hdr = if h[1] & 1 == 1 { 7 } else { 9 };
    if profile == 3 || sfi >= 13 || frame_len != len || h[6] & 3 != 0 || hdr >= frame_len {
        return None;
    }
    Some((profile, sfi, ch, hdr))
}

/// VP8 key-frame dimensions [spec r01 §4.1.3].
fn vp8_facts(h: &[u8; 10]) -> Option<(u32, u32)> {
    if h[0] & 1 != 0 || h[3] != 0x9D || h[4] != 0x01 || h[5] != 0x2A {
        return None;
    }
    let w = (u32::from(h[6]) | u32::from(h[7]) << 8) & 0x3FFF;
    let hh = (u32::from(h[8]) | u32::from(h[9]) << 8) & 0x3FFF;
    if w == 0 || hh == 0 {
        None
    } else {
        Some((w, hh))
    }
}

// ── Annex B scanning [spec r01 §3.2.2 D-7] ────────────────────────────────

/// Start-code scanner: fed one byte at a time, it reports each NAL unit as
/// (offset, length) once the next start code (or [`Scan::finish`]) ends it,
/// with trailing zero bytes removed and empty units skipped.
#[derive(Clone, Copy, Default)]
struct Scan {
    zeros: u8,
    started: bool,
    start: u32,
    nz_end: u32,
}

impl Scan {
    fn feed(&mut self, at: u32, b: u8) -> Option<(u32, u32)> {
        if b == 1 && self.zeros >= 2 {
            let ev = self.finish();
            self.started = true;
            self.start = at + 1;
            self.nz_end = at + 1;
            self.zeros = 0;
            return ev;
        }
        if b == 0 {
            self.zeros = self.zeros.saturating_add(1);
        } else {
            self.zeros = 0;
            if self.started {
                self.nz_end = at + 1;
            }
        }
        None
    }

    fn finish(&self) -> Option<(u32, u32)> {
        if self.started && self.nz_end > self.start {
            Some((self.start, self.nz_end - self.start))
        } else {
            None
        }
    }
}

// ── Per-port state ────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PState {
    WaitStream,
    WaitFacts,
    Live,
    Ended,
}

/// What a track's facts are and where its CodecPrivate is.
#[derive(Clone, Copy, Default)]
struct Facts {
    width: u32,
    height: u32,
    rate: u32,
    out_rate: u32,
    channels: u32,
    /// CodecPrivate bytes at the description area's offset 12; `None` when
    /// the mapping has none.
    private: Option<u32>,
    /// ADTS: (profile, sfi, channel_configuration) of the first stored unit.
    adts: (u8, u8, u8),
}

struct Port {
    state: PState,
    bound: bool,
    slot: u32,
    /// Ever stored a unit: the track appears in the file (D-2).
    present: bool,

    // ── the held description ──
    codec: u8,
    packing: u8,
    channels: u8,
    clock: NonZeroU32,
    /// Opus: track offset D in ticks and CodecDelay in ns [spec r01 §8.6].
    offset: i64,
    codec_delay: u64,
    facts: Facts,
    facts_known: bool,
    resync: bool,
    last_dts: Option<i64>,

    // ── the queue: `[head, head + stored)` holds `count` units ──
    head: u32,
    stored: u32,
    count: u32,

    // ── the unit under assembly, after the stored ones ──
    asm: bool,
    asm_len: u32,
    asm_flags: u8,
    asm_pts: i64,
    asm_pmd: i32,
    asm_truncated: bool,
    asm_oversize: bool,
    asm_last: bool,
    scan: Scan,
    nals: u32,
    conv_len: u32,
}

impl Port {
    const fn new() -> Self {
        Port {
            state: PState::Ended,
            bound: false,
            slot: 0,
            present: false,
            codec: 0,
            packing: 0,
            channels: 0,
            clock: RATE_48K,
            offset: 0,
            codec_delay: 0,
            facts: Facts {
                width: 0,
                height: 0,
                rate: 0,
                out_rate: 0,
                channels: 0,
                private: None,
                adts: (0, 0, 0),
            },
            facts_known: false,
            resync: false,
            last_dts: None,
            head: 0,
            stored: 0,
            count: 0,
            asm: false,
            asm_len: 0,
            asm_flags: 0,
            asm_pts: 0,
            asm_pmd: 0,
            asm_truncated: false,
            asm_oversize: false,
            asm_last: false,
            scan: Scan {
                zeros: 0,
                started: false,
                start: 0,
                nz_end: 0,
            },
            nals: 0,
            conv_len: 0,
        }
    }

    fn video(&self) -> bool {
        is_video(self.codec)
    }

    fn annexb(&self) -> bool {
        self.packing == PACKING_ANNEXB
    }
}

/// A stored unit's metadata, 32 bytes in the queue before its payload.
#[derive(Clone, Copy, Default)]
struct Meta {
    t: i64,
    k: i64,
    payload: u32,
    frame: u32,
    skip: u16,
    key: bool,
}

impl Meta {
    fn encode(&self) -> [u8; META as usize] {
        let mut b = [0u8; META as usize];
        b[0..8].copy_from_slice(&self.t.to_le_bytes());
        b[8..16].copy_from_slice(&self.k.to_le_bytes());
        b[16..20].copy_from_slice(&self.payload.to_le_bytes());
        b[20..24].copy_from_slice(&self.frame.to_le_bytes());
        b[24..26].copy_from_slice(&self.skip.to_le_bytes());
        b[26] = self.key as u8;
        b
    }

    fn decode(b: &[u8; META as usize]) -> Self {
        let mut t = [0u8; 8];
        t.copy_from_slice(&b[0..8]);
        let mut k = [0u8; 8];
        k.copy_from_slice(&b[8..16]);
        Meta {
            t: i64::from_le_bytes(t),
            k: i64::from_le_bytes(k),
            payload: u32::from_le_bytes([b[16], b[17], b[18], b[19]]),
            frame: u32::from_le_bytes([b[20], b[21], b[22], b[23]]),
            skip: u16::from_le_bytes([b[24], b[25]]),
            key: b[26] != 0,
        }
    }
}

/// The muxer's phase.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// Waiting for every port to resolve (§7.3).
    Collect,
    /// Header written; emitting blocks.
    Run,
    /// Writing the Cues: the next point to serialise.
    Cues,
    Done,
    /// Whole-mux refusal: nothing is written (D-28).
    Refused,
}

/// The block being appended to the cluster.
#[derive(Clone, Copy, Default)]
struct Emit {
    active: bool,
    port: u8,
    /// Ring offset of the unit's first payload byte.
    base: u32,
    payload: u32,
    /// Payload bytes processed so far (copied or scanned).
    done: u32,
    conv: bool,
    scan: Scan,
    /// Annex B: a NAL unit waiting to be copied (offset, bytes left).
    pend_at: u32,
    pend_left: u32,
    /// The whole unit, meta included, to free when done.
    total: u32,
}

/// Why a whole mux was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A codec WebM does not allow [spec r01 §5.13 D-28].
    WebmCodec,
}

/// What a [`Mux::step`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Work was done; call again.
    Progress,
    /// Output is pending: drain it, then call again.
    Drain,
    /// Nothing to do until more input arrives (or ports end).
    Idle,
    /// Finished (or refused): no more output will appear.
    Done,
}

/// Counters a caller may log.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Stats {
    pub stored: u32,
    pub dropped: u32,
    pub faults: u32,
    pub blocks: u32,
    pub clusters: u32,
    pub cue_points: u32,
}

/// The muxer.
pub struct Mux {
    p: Params,
    ports: [Port; MAX_PORTS],
    nports: usize,
    phase: Phase,
    refusal: Option<Refusal>,
    // ── layout ──
    slot_len: u32,
    out_at: u32,
    out_cap: u32,
    cue_at: u32,
    // ── output: `[out_off, out_end)` of the out buffer is pending ──
    out_off: u32,
    out_end: u32,
    /// Segment position where the next element begins.
    seg_end: u64,
    // ── the open cluster ──
    cl_open: bool,
    cl_ts: i64,
    cl_len: u32,
    cl_pos: u64,
    cl_blocks: u32,
    lead_video: Option<u8>,
    has_video: bool,
    emit: Emit,
    // ── cues ──
    cue_n: u32,
    cue_c: u32,
    /// The previous cue candidate's time [spec r02 §6.6 D-34].
    cue_prev: Option<i64>,
    cue_s: u32,
    cue_total: u64,
    cue_next: u32,
    cue_head_out: bool,
    // ── parameter-set scratch for building avcC/hvcC: (offset, len, type) ──
    ps: [(u32, u32, u8); PS_SLOTS],
    pub stats: Stats,
}

impl Mux {
    /// A muxer over the ports whose bits are set in `bound` (port p is bit
    /// p). Unbound ports are not track inputs (§7.6). `p` must have passed
    /// [`Params::validate`].
    pub fn new(p: Params, bound: u16) -> Self {
        let bound = bound & ((1 << MAX_PORTS) - 1);
        let nports = (16 - bound.leading_zeros()) as usize;
        let slots = bound.count_ones() as usize;
        let slot_len = slot_bytes(&p) as u32;
        let out_at = slots as u32 * slot_len;
        let out_cap = out_bytes(&p, slots) as u32;
        let mut m = Mux {
            p,
            ports: [const { Port::new() }; MAX_PORTS],
            nports,
            phase: Phase::Collect,
            refusal: None,
            slot_len,
            out_at,
            out_cap,
            cue_at: out_at + out_cap,
            out_off: 0,
            out_end: 0,
            seg_end: 0,
            cl_open: false,
            cl_ts: 0,
            cl_len: 0,
            cl_pos: 0,
            cl_blocks: 0,
            lead_video: None,
            has_video: false,
            emit: Emit::default(),
            cue_n: 0,
            cue_c: 0,
            cue_prev: None,
            cue_s: 1,
            cue_total: 0,
            cue_next: 0,
            cue_head_out: false,
            ps: [(0, 0, 0); PS_SLOTS],
            stats: Stats::default(),
        };
        let mut slot = 0;
        for (i, port) in m.ports.iter_mut().enumerate() {
            if bound & (1 << i) != 0 {
                port.bound = true;
                port.slot = slot;
                port.state = PState::WaitStream;
                slot += 1;
            }
        }
        m
    }

    /// The whole-mux refusal, if any.
    pub fn refusal(&self) -> Option<Refusal> {
        self.refusal
    }

    /// Whether the muxer has finished (or refused) and all output is taken.
    pub fn is_done(&self) -> bool {
        matches!(self.phase, Phase::Done | Phase::Refused) && self.out_off == self.out_end
    }

    /// Whether `port` has ended (its further bytes are discarded).
    pub fn port_ended(&self, port: usize) -> bool {
        port >= MAX_PORTS || self.ports[port].state == PState::Ended
    }

    /// Bytes ready to write.
    pub fn output<'m>(&self, mem: &'m [u8]) -> &'m [u8] {
        let at = self.out_at as usize;
        &mem[at + self.out_off as usize..at + self.out_end as usize]
    }

    /// `n` bytes of [`Mux::output`] were written.
    pub fn consume(&mut self, n: usize) {
        let n = (n as u32).min(self.out_end - self.out_off);
        self.out_off += n;
        if self.out_off == self.out_end {
            self.out_off = 0;
            self.out_end = 0;
        }
    }

    /// The port's producer will deliver nothing more (D-47).
    pub fn end_input(&mut self, port: usize) {
        if port < MAX_PORTS && self.ports[port].state != PState::Ended {
            self.end_port(port);
        }
    }

    /// The runtime asks the mux to stop: finalise with what is stored, every
    /// port treated as ended (D-39).
    pub fn stop(&mut self) {
        let mut i = 0;
        while i < MAX_PORTS {
            self.end_input(i);
            i += 1;
        }
    }

    // ── ring access ──

    fn ring_base(&self, port: usize) -> usize {
        self.ports[port].slot as usize * self.slot_len as usize
    }

    fn priv_base(&self, port: usize) -> usize {
        self.ring_base(port) + self.p.queue_bytes as usize
    }

    fn wrap(&self, x: u32) -> u32 {
        if x >= self.p.queue_bytes {
            x - self.p.queue_bytes
        } else {
            x
        }
    }

    fn ring_put(&self, mem: &mut [u8], port: usize, at: u32, d: &[u8]) {
        let base = self.ring_base(port);
        let cap = self.p.queue_bytes as usize;
        let at = at as usize;
        let first = d.len().min(cap - at);
        mem[base + at..base + at + first].copy_from_slice(&d[..first]);
        let rest = d.len() - first;
        mem[base..base + rest].copy_from_slice(&d[first..]);
    }

    fn ring_get(&self, mem: &[u8], port: usize, at: u32, out: &mut [u8]) {
        let base = self.ring_base(port);
        let cap = self.p.queue_bytes as usize;
        let at = at as usize;
        let first = out.len().min(cap - at);
        out[..first].copy_from_slice(&mem[base + at..base + at + first]);
        let rest = out.len() - first;
        out[first..].copy_from_slice(&mem[base..base + rest]);
    }

    fn ring_byte(&self, mem: &[u8], port: usize, at: u32) -> u8 {
        mem[self.ring_base(port) + at as usize]
    }

    /// Free queue bytes on `port`.
    fn free(&self, port: usize) -> u32 {
        let q = &self.ports[port];
        let used = q.stored + if q.asm { META + q.asm_len } else { 0 };
        self.p.queue_bytes - used
    }

    /// Ring offset of the unit under assembly's first payload byte.
    fn asm_base(&self, port: usize) -> u32 {
        let q = &self.ports[port];
        self.wrap(self.wrap(q.head + q.stored) + META)
    }

    // ── input events ──
    //
    // The record reader (`modules/app/mux/reader.rs`) parses each port's byte
    // stream with the contract's own `parse` and `Sequence` and reports what
    // it finds here. A contract fault calls [`Mux::fault`]; `END` and end of
    // input call [`Mux::end_input`].

    /// The description area a `STREAM` record (its 12-byte header, then its
    /// config of at most [`CONFIG_MAX`] bytes) is gathered into, or `None`
    /// when the port must not take one: it has stored a unit, so a `STREAM`
    /// ends it (D-45) and must not overwrite the CodecPrivate the header is
    /// still to carry, or it has ended.
    pub fn stream_area<'m>(&self, mem: &'m mut [u8], port: usize) -> Option<&'m mut [u8]> {
        let q = self.ports.get(port)?;
        if q.state == PState::Ended || q.present || self.phase == Phase::Refused {
            return None;
        }
        let at = self.priv_base(port);
        Some(&mut mem[at..at + PRIV_CAP])
    }

    /// A `STREAM` record the contract admits, in sequence, its config
    /// (`cfg_len` bytes) in the description area [spec r01 §9].
    pub fn on_stream(&mut self, mem: &mut [u8], port: usize, d: Desc, cfg_len: u32) {
        if port >= MAX_PORTS {
            return;
        }
        match self.ports[port].state {
            // D-45: a STREAM after a stored unit ends the port.
            PState::Live => {
                self.end_port(port);
                return;
            }
            PState::Ended => return,
            _ => {}
        }
        // Held (first, or replacing one before any unit: D-44).
        if self.p.webm && d.codec != CODEC_VP8 && d.codec != CODEC_OPUS {
            self.refusal = Some(Refusal::WebmCodec);
            self.phase = Phase::Refused;
            return;
        }
        let Some(clock) = NonZeroU32::new(d.clock_rate) else {
            self.fault(port);
            return;
        };
        let q = &mut self.ports[port];
        q.state = PState::WaitFacts;
        q.codec = d.codec;
        q.packing = d.packing;
        q.channels = d.channels;
        q.clock = clock;
        q.resync = is_video(d.codec);
        q.last_dts = None;
        q.facts_known = false;
        q.facts = Facts::default();
        q.offset = 0;
        q.codec_delay = 0;
        if self.stream_facts(mem, port, cfg_len).is_none() {
            self.fault(port);
        }
    }

    /// Whether `port` can begin a new unit now: its queue has room for the
    /// unit's metadata. When it cannot, the reader waits (D-38).
    pub fn unit_room(&self, port: usize) -> bool {
        port < MAX_PORTS && self.free(port) >= META
    }

    /// A `UNIT` fragment header, admitted by the contract's `Sequence`. Its
    /// payload follows through [`Mux::payload`], then [`Mux::fragment_end`].
    pub fn on_fragment(&mut self, port: usize, flags: u8, pts: i64, pts_minus_dts: i32) {
        if port >= MAX_PORTS || self.ports[port].state == PState::Ended {
            return;
        }
        let q = &mut self.ports[port];
        if !q.asm {
            q.asm = true;
            q.asm_len = 0;
            q.asm_flags = flags;
            q.asm_pts = pts;
            q.asm_pmd = pts_minus_dts;
            q.asm_truncated = false;
            q.asm_oversize = false;
            q.scan = Scan::default();
            q.nals = 0;
            q.conv_len = 0;
        }
        q.asm_last = flags & FLAG_CONTINUES == 0;
        if flags & FLAG_TRUNCATED != 0 {
            q.asm_truncated = true;
        }
    }

    /// Payload bytes of the current fragment. Returns how many were taken;
    /// 0 for a non-empty `data` means the queue is full (backpressure, D-38):
    /// offer them again after [`Mux::step`] has emitted.
    pub fn payload(&mut self, mem: &mut [u8], port: usize, data: &[u8]) -> usize {
        if port >= MAX_PORTS {
            return data.len();
        }
        let q = &self.ports[port];
        if !q.asm || q.asm_oversize {
            return data.len();
        }
        if u64::from(q.asm_len) + data.len() as u64 > u64::from(self.p.max_unit_bytes) {
            // Over the cap: stop keeping this unit's bytes; the rest of its
            // fragments are read and discarded, and it is dropped (D-3).
            self.ports[port].asm_oversize = true;
            return data.len();
        }
        let took = (data.len() as u32).min(self.free(port));
        if took == 0 {
            return 0;
        }
        let at = self.wrap(self.asm_base(port) + q.asm_len);
        let chunk = &data[..took as usize];
        self.ring_put(mem, port, at, chunk);
        let q = &mut self.ports[port];
        if q.packing == PACKING_ANNEXB {
            // The Annex B frame size, scanned as the bytes arrive (§3.2.2).
            let mut off = q.asm_len;
            for &b in chunk {
                if let Some((_, len)) = q.scan.feed(off, b) {
                    q.nals += 1;
                    q.conv_len = q.conv_len.saturating_add(4 + len);
                }
                off += 1;
            }
        }
        q.asm_len += took;
        took as usize
    }

    /// The current fragment's payload is complete.
    pub fn fragment_end(&mut self, mem: &mut [u8], port: usize) {
        if port >= MAX_PORTS {
            return;
        }
        let q = &self.ports[port];
        if q.asm && q.asm_last && q.state != PState::Ended {
            self.admit(mem, port);
        }
    }

    /// Facts due from the `STREAM` config [spec r01 §4]. `None` faults the
    /// port (D-13). Facts due from a unit are left unknown.
    fn stream_facts(&mut self, mem: &mut [u8], port: usize, cfg_len: u32) -> Option<()> {
        let at = self.priv_base(port) + STREAM_HEADER;
        let q = &self.ports[port];
        let (codec, packing, channels, clock) = (q.codec, q.packing, q.channels, q.clock);
        let cfg = &mem[at..at + cfg_len as usize];
        let mut f = Facts::default();
        if packing == PACKING_LENGTH_PREFIXED {
            let sps = if codec == CODEC_H264 {
                // avcC: byte 5 & 1F SPS count, then 2-byte length, SPS.
                if cfg.len() < 8 || cfg[5] & 0x1F == 0 {
                    return None;
                }
                let n = u16::from_be_bytes([cfg[6], cfg[7]]) as usize;
                h264_sps(cfg.get(8..8 + n)?)?
            } else {
                h265_sps(hvcc_sps(cfg)?)?
            };
            f.width = sps.width;
            f.height = sps.height;
            f.private = Some(cfg_len);
        } else if codec == CODEC_AAC && packing == PACKING_RAW {
            let (rate, out, ch) = asc_facts(cfg, channels)?;
            f.rate = rate;
            f.out_rate = out;
            f.channels = ch;
            f.private = Some(cfg_len);
        } else if codec == CODEC_OPUS {
            let p = if cfg_len == 0 {
                // D-11: family 0 cannot describe more than two channels.
                if channels > 2 {
                    return None;
                }
                let head: [u8; 19] = [
                    b'O', b'p', b'u', b's', b'H', b'e', b'a', b'd', 1, channels, 0, 0, 0x80, 0xBB,
                    0, 0, 0, 0, 0,
                ];
                mem[at..at + 19].copy_from_slice(&head);
                f.private = Some(19);
                0
            } else {
                f.private = Some(cfg_len);
                u32::from(u16::from_le_bytes([cfg[10], cfg[11]]))
            };
            let head = &mem[at..at + 19];
            // §4.2.2: channels from byte 9 (0 faults); rate from 12..15.
            if head[9] == 0 {
                return None;
            }
            f.channels = u32::from(head[9]);
            let rate = u32::from_le_bytes([head[12], head[13], head[14], head[15]]);
            f.rate = if rate == 0 || rate >= FLOAT_EXACT {
                OPUS_RATE
            } else {
                rate
            };
            let q = &mut self.ports[port];
            // D-42: CodecDelay and the track offset D.
            q.codec_delay = udiv(u64::from(p) * NANOS + 24000, RATE_48K);
            q.offset = if clock.get() == OPUS_RATE {
                i64::from(p)
            } else {
                udiv(u64::from(p) * u64::from(clock.get()) + 24000, RATE_48K) as i64
            };
        } else if codec == CODEC_PCMU || codec == CODEC_PCMA {
            if clock.get() > G711_RATE_MAX {
                return None;
            }
            // D-12: WAVEFORMATEX, little-endian.
            let tag: u16 = if codec == CODEC_PCMU { 7 } else { 6 };
            let ch = u16::from(channels);
            let rate = clock.get();
            let mut w = W {
                buf: &mut mem[at..at + 18],
                pos: 0,
            };
            w.bytes(&tag.to_le_bytes());
            w.bytes(&ch.to_le_bytes());
            w.bytes(&rate.to_le_bytes());
            w.bytes(&(rate * u32::from(channels)).to_le_bytes());
            w.bytes(&ch.to_le_bytes());
            w.bytes(&8u16.to_le_bytes());
            w.bytes(&0u16.to_le_bytes());
            f.rate = rate;
            f.channels = u32::from(channels);
            f.private = Some(18);
        } else {
            // Annex B, VP8, ADTS, MP3: facts from the first stored unit.
            self.ports[port].facts = f;
            return Some(());
        }
        let q = &mut self.ports[port];
        q.facts = f;
        q.facts_known = true;
        Some(())
    }

    fn drop_unit(&mut self, port: usize) {
        let q = &mut self.ports[port];
        q.asm = false;
        // Rule R: a dropped video unit sets resync (§5.12, D-5).
        if q.video() {
            q.resync = true;
        }
        self.stats.dropped = self.stats.dropped.saturating_add(1);
    }

    /// Admission of a complete unit [spec r01 §2.5].
    fn admit(&mut self, mem: &mut [u8], port: usize) {
        let q = &self.ports[port];
        // 1. TRUNCATED; 2. over the cap.
        if q.asm_truncated || q.asm_oversize {
            return self.drop_unit(port);
        }
        // 3. pts and dts inside (-2^53, 2^53).
        let pts = q.asm_pts;
        if pts <= -TIME_LIMIT || pts >= TIME_LIMIT {
            return self.drop_unit(port);
        }
        let dts = pts - i64::from(q.asm_pmd);
        if dts <= -TIME_LIMIT || dts >= TIME_LIMIT {
            return self.drop_unit(port);
        }
        // 4. decode order.
        if let Some(last) = q.last_dts {
            if dts < last {
                return self.drop_unit(port);
            }
        }
        let key = q.asm_flags & FLAG_KEY != 0;
        // 5. resync.
        if q.video() && q.resync && !key {
            return self.drop_unit(port);
        }
        // 6. codec-specific admission. An empty stored frame is no usable
        // frame, for every codec [spec r02 §2.5 step 6, D-52].
        if q.asm_len == 0 {
            return self.drop_unit(port);
        }
        let Some((frame, skip, facts)) = self.codec_admit(mem, port) else {
            return self.drop_unit(port);
        };
        if frame == 0 {
            return self.drop_unit(port);
        }
        // 7. block time.
        let q = &self.ports[port];
        let t = ms(pts + q.offset, q.clock);
        let k = ms(dts + q.offset, q.clock);
        if t < T_MIN {
            return self.drop_unit(port);
        }
        // 8. reorder bound: t ≥ k and t − k ≤ 32768 [spec r02 §2.5 step 8,
        // §8.8 D-54].
        if t < k || t - k > REORDER_MAX {
            return self.drop_unit(port);
        }
        // Store: the payload as received; §3's conversion is applied at
        // emission [spec r02 §2.5, D-55].
        let meta = Meta {
            t,
            k,
            payload: q.asm_len,
            frame,
            skip,
            key,
        };
        let at = self.wrap(q.head + q.stored);
        self.ring_put(mem, port, at, &meta.encode());
        let q = &mut self.ports[port];
        if let Some(f) = facts {
            q.facts = f;
            q.facts_known = true;
        }
        q.stored += META + q.asm_len;
        q.count += 1;
        q.asm = false;
        q.resync = false;
        q.last_dts = Some(dts);
        q.present = true;
        if q.state == PState::WaitFacts {
            q.state = PState::Live;
        }
        self.stats.stored = self.stats.stored.saturating_add(1);
    }

    /// Codec-specific admission [spec r01 §2.5 step 6, §3, §4]: the stored
    /// frame's length, the header bytes skipped, and the facts this unit
    /// fixes if it is the first stored. `None` drops the unit.
    fn codec_admit(&mut self, mem: &mut [u8], port: usize) -> Option<(u32, u16, Option<Facts>)> {
        let base = self.asm_base(port);
        let q = &self.ports[port];
        let len = q.asm_len;
        let known = q.facts_known;
        let mut head = [0u8; 10];
        let n = (len as usize).min(10);
        self.ring_get(mem, port, base, &mut head[..n]);
        if q.packing == PACKING_ANNEXB {
            let mut nals = q.nals;
            let mut conv = q.conv_len;
            if let Some((_, l)) = q.scan.finish() {
                nals += 1;
                conv = conv.saturating_add(4 + l);
            }
            // §3.2.2 step 6: no NAL unit, no frame.
            if nals == 0 {
                return None;
            }
            if known {
                return Some((conv, 0, None));
            }
            let f = self.build_ps_record(mem, port)?;
            return Some((conv, 0, Some(f)));
        }
        if q.codec == CODEC_VP8 {
            if known {
                return Some((len, 0, None));
            }
            if len < 10 {
                return None;
            }
            let (w, h) = vp8_facts(&head)?;
            let f = Facts {
                width: w,
                height: h,
                ..Facts::default()
            };
            return Some((len, 0, Some(f)));
        }
        if q.codec == CODEC_AAC && q.packing == PACKING_FRAMED {
            // Bytes past the unit read as zero; only the CRC could lie there,
            // and §3.5.2's header-length test refuses such a unit anyway.
            if len < 7 {
                return None;
            }
            let mut h = [0u8; 9];
            h.copy_from_slice(&head[..9]);
            let (profile, sfi, ch, hdr) = adts(&h, len)?;
            if known {
                if q.facts.adts != (profile, sfi, ch) {
                    return None;
                }
                return Some((len - hdr, hdr as u16, None));
            }
            let aot = u16::from(profile) + 1;
            let asc = (aot << 11) | (u16::from(sfi) << 7) | (u16::from(ch) << 3);
            let at = self.priv_base(port) + STREAM_HEADER;
            mem[at..at + 2].copy_from_slice(&asc.to_be_bytes());
            let f = Facts {
                rate: AAC_RATES[sfi as usize],
                channels: aac_channels(u32::from(ch), q.channels),
                private: Some(2),
                adts: (profile, sfi, ch),
                ..Facts::default()
            };
            return Some((len - hdr, hdr as u16, Some(f)));
        }
        if q.codec == CODEC_MP3 {
            if known {
                return Some((len, 0, None));
            }
            if len < 4 {
                return None;
            }
            let (rate, ch) = mp3_facts([head[0], head[1], head[2], head[3]])?;
            let f = Facts {
                rate,
                channels: ch,
                ..Facts::default()
            };
            return Some((len, 0, Some(f)));
        }
        // Length-prefixed H.264/H.265, raw AAC, Opus, G.711: verbatim, facts
        // known at STREAM.
        if !known {
            return None;
        }
        Some((len, 0, None))
    }

    /// Build avcC / hvcC from the unit's in-band parameter sets and parse
    /// the first SPS [spec r02 §3.2.3 D-8, D-53, §3.3.2 D-9].
    fn build_ps_record(&mut self, mem: &mut [u8], port: usize) -> Option<Facts> {
        let base = self.asm_base(port);
        let q = &self.ports[port];
        let len = q.asm_len;
        let h265 = q.codec == CODEC_H265;
        // Collect (offset, len, type) of every parameter set, deduplicated.
        let mut counts = [0usize; 3];
        let mut n = 0usize;
        let mut scan = Scan::default();
        let mut off = 0u32;
        let mut at = base;
        loop {
            let end = off >= len;
            let ev = if end {
                scan.finish()
            } else {
                let b = self.ring_byte(mem, port, at);
                at = self.wrap(at + 1);
                off += 1;
                scan.feed(off - 1, b)
            };
            if let Some((s, l)) = ev {
                let b0 = self.ring_byte(mem, port, self.wrap(base + s));
                let kind = if h265 {
                    match (b0 >> 1) & 0x3F {
                        32 => 0,
                        33 => 1,
                        34 => 2,
                        _ => 3,
                    }
                } else {
                    match b0 & 0x1F {
                        7 => 1,
                        8 => 2,
                        _ => 3,
                    }
                };
                if kind < 3 && !self.ps_seen(mem, port, base, n, s, l, kind) {
                    let cap = [VPS_MAX, SPS_MAX, PPS_MAX][kind as usize];
                    if counts[kind as usize] == cap {
                        return None;
                    }
                    counts[kind as usize] += 1;
                    self.ps[n] = (s, l, kind);
                    n += 1;
                }
            }
            if end {
                break;
            }
        }
        if counts[1] == 0 || counts[2] == 0 || (h265 && counts[0] == 0) {
            return None;
        }
        // The first SPS: its offset in the unit, its length, and (H.264)
        // its profile_idc, constraint flags and level_idc (bytes 1..3).
        let first_sps = (0..n).find(|&i| self.ps[i].2 == 1)?;
        let (sps_at, sps_len, _) = self.ps[first_sps];
        if sps_len < 4 {
            return None;
        }
        let mut profile = [0u8; 4];
        let mut j = 0;
        while j < 4 {
            profile[j as usize] =
                self.ring_byte(mem, port, self.wrap(self.wrap(base + sps_at) + j));
            j += 1;
        }
        let high = !h265 && matches!(profile[1], 100 | 110 | 122 | 144);
        // The record's own length, exactly as it would be written
        // [spec r02 §3.2.3 D-53]: avcC 6 + sets + 1 (+ 4 for the high
        // profiles); hvcC 23 + three 3-byte array heads + sets.
        let mut total = if h265 {
            23 + 9
        } else {
            6 + 1 + if high { 4 } else { 0 }
        };
        let mut i = 0;
        while i < n {
            total += 2 + self.ps[i].1 as usize;
            i += 1;
        }
        // D-53: longer than 65536 bytes is a fact not found; the unit is
        // dropped and the track waits. Nothing else counts toward the bound:
        // the SPS is parsed in place, inside the record, below.
        if total > CONFIG_MAX {
            return None;
        }
        let at0 = self.priv_base(port) + STREAM_HEADER;
        // Write the parameter sets, the header and tail left for after the
        // SPS is parsed; remember where the first SPS's bytes landed.
        let mut pos = at0;
        let sps_in_record;
        if h265 {
            pos += 23;
            let mut sps_pos = 0;
            let mut kind = 0u8;
            while kind < 3 {
                // array_completeness 0, reserved 0, NAL_unit_type: the byte is
                // the type itself [spec r02 §3.3.2 D-9, C-1].
                mem[pos] = 32 + kind;
                mem[pos + 1..pos + 3]
                    .copy_from_slice(&(counts[kind as usize] as u16).to_be_bytes());
                pos += 3;
                if kind == 1 {
                    sps_pos = pos + 2;
                }
                pos = self.write_sets(mem, port, base, n, kind, pos);
                kind += 1;
            }
            sps_in_record = sps_pos;
        } else {
            pos += 6;
            sps_in_record = pos + 2;
            pos = self.write_sets(mem, port, base, n, 1, pos);
            mem[pos] = counts[2] as u8;
            pos += 1;
            pos = self.write_sets(mem, port, base, n, 2, pos);
            if high {
                pos += 4;
            }
        }
        let sps_bytes = &mem[sps_in_record..sps_in_record + sps_len as usize];
        let (sps, ptl) = if h265 {
            (h265_sps(sps_bytes)?, h265_ptl(sps_bytes)?)
        } else {
            (h264_sps(sps_bytes)?, [0u8; 12])
        };
        if h265 {
            let mut hd = [0u8; 23];
            hd[0] = 1;
            hd[1..13].copy_from_slice(&ptl);
            hd[13] = 0xF0;
            hd[14] = 0x00;
            hd[15] = 0xFC;
            hd[16] = 0xFC | sps.chroma as u8;
            hd[17] = 0xF8 | sps.depth_luma as u8;
            hd[18] = 0xF8 | sps.depth_chroma as u8;
            hd[19] = 0;
            hd[20] = 0;
            hd[21] = (((sps.max_sub_layers_minus1 + 1) as u8 & 7) << 3)
                | ((sps.nesting as u8 & 1) << 2)
                | 3;
            hd[22] = 3;
            mem[at0..at0 + 23].copy_from_slice(&hd);
        } else {
            let hd = [
                1u8,
                profile[1],
                profile[2],
                profile[3],
                0xFF,
                0xE0 | counts[1] as u8,
            ];
            mem[at0..at0 + 6].copy_from_slice(&hd);
            if high {
                let tail = [
                    0xFC | sps.chroma as u8,
                    0xF8 | sps.depth_luma as u8,
                    0xF8 | sps.depth_chroma as u8,
                    0,
                ];
                mem[pos - 4..pos].copy_from_slice(&tail);
            }
        }
        debug_assert_eq!(pos - at0, total);
        Some(Facts {
            width: sps.width,
            height: sps.height,
            private: Some((pos - at0) as u32),
            ..Facts::default()
        })
    }

    /// Whether a parameter set equal to (s, l) of `kind` is already among the
    /// first `n` collected.
    #[expect(
        clippy::too_many_arguments,
        reason = "a parameter-set lookup: the candidate's position `s`, length `l` and kind, and the port's ring (`mem`, `port`, `base`) holding the `n` sets collected so far, which `self` does not own"
    )]
    fn ps_seen(
        &self,
        mem: &[u8],
        port: usize,
        base: u32,
        n: usize,
        s: u32,
        l: u32,
        kind: u8,
    ) -> bool {
        let mut i = 0;
        while i < n {
            let (s2, l2, k2) = self.ps[i];
            if k2 == kind && l2 == l {
                let mut j = 0;
                let mut same = true;
                while j < l {
                    let a = self.ring_byte(mem, port, self.wrap(self.wrap(base + s) + j));
                    let b = self.ring_byte(mem, port, self.wrap(self.wrap(base + s2) + j));
                    if a != b {
                        same = false;
                        break;
                    }
                    j += 1;
                }
                if same {
                    return true;
                }
            }
            i += 1;
        }
        false
    }

    /// Write each collected set of `kind` as a 2-byte length and its bytes.
    fn write_sets(
        &self,
        mem: &mut [u8],
        port: usize,
        base: u32,
        n: usize,
        kind: u8,
        mut pos: usize,
    ) -> usize {
        let mut i = 0;
        while i < n {
            let (s, l, k) = self.ps[i];
            if k == kind {
                mem[pos..pos + 2].copy_from_slice(&(l as u16).to_be_bytes());
                pos += 2;
                let mut j = 0;
                while j < l {
                    mem[pos] = self.ring_byte(mem, port, self.wrap(self.wrap(base + s) + j));
                    pos += 1;
                    j += 1;
                }
            }
            i += 1;
        }
        pos
    }

    /// A contract fault: the port ends (§9, D-48).
    pub fn fault(&mut self, port: usize) {
        self.stats.faults = self.stats.faults.saturating_add(1);
        self.end_port(port);
    }

    /// The port ends; a unit under assembly is discarded (§7.5).
    fn end_port(&mut self, port: usize) {
        let q = &mut self.ports[port];
        q.asm = false;
        q.state = PState::Ended;
    }

    // ── output ──

    /// One bounded unit of work [spec r01 §12.2 D-51].
    pub fn step(&mut self, mem: &mut [u8]) -> Step {
        if self.out_off != self.out_end {
            return Step::Drain;
        }
        match self.phase {
            Phase::Done | Phase::Refused => Step::Done,
            Phase::Collect => self.step_collect(mem),
            Phase::Run => self.step_run(mem),
            Phase::Cues => self.step_cues(mem),
        }
    }

    fn step_collect(&mut self, mem: &mut [u8]) -> Step {
        // §7.3: every port LIVE (stored its first unit) or ENDED.
        let mut any = false;
        let mut i = 0;
        while i < self.nports {
            let q = &self.ports[i];
            if q.state != PState::Ended && !q.present {
                return Step::Idle;
            }
            any |= q.present;
            i += 1;
        }
        if !any {
            // D-2: no track, no file.
            self.phase = Phase::Done;
            return Step::Done;
        }
        self.write_header(mem);
        self.phase = Phase::Run;
        Step::Drain
    }

    /// Items 1–5 of D-18 into the out buffer.
    fn write_header(&mut self, mem: &mut [u8]) {
        let mut i = 0;
        while i < self.nports {
            let q = &self.ports[i];
            if q.present && q.video() {
                self.has_video = true;
                if self.lead_video.is_none() {
                    self.lead_video = Some(i as u8);
                }
            }
            i += 1;
        }
        let out_at = self.out_at as usize;
        let out_cap = self.out_cap as usize;
        // Copy the CodecPrivates in turn while writing: the out buffer is
        // separate from the description areas.
        // `split_at_mut_checked`: the panicking form's message is a table of
        // string references a PIC module cannot hold.
        let Some((slots, rest)) = mem.split_at_mut_checked(out_at) else {
            return;
        };
        let buf = &mut rest[..out_cap];
        let mut w = W { buf, pos: 0 };
        // 1. EBML header [spec r01 §5.3].
        let m = w.begin();
        w.uint_el(ID_EBML_VERSION, 1);
        w.uint_el(ID_EBML_READ_VERSION, 1);
        w.uint_el(ID_EBML_MAX_ID_LENGTH, 4);
        w.uint_el(ID_EBML_MAX_SIZE_LENGTH, 8);
        if self.p.webm {
            w.bin_el(ID_DOC_TYPE, b"webm");
        } else {
            w.bin_el(ID_DOC_TYPE, b"matroska");
        }
        w.uint_el(ID_DOC_TYPE_VERSION, 4);
        w.uint_el(ID_DOC_TYPE_READ_VERSION, 2);
        w.end(m, ID_EBML);
        // 2. Segment, unknown size [spec r01 §5.4].
        w.id(ID_SEGMENT);
        w.bytes(&UNKNOWN_SIZE);
        let seg_start = w.pos;
        // 3. SeekHead, its Tracks position patched below [spec r01 §5.5].
        let seek_at = w.pos;
        let m = w.begin();
        for id in [ID_INFO, ID_TRACKS] {
            let s = w.begin();
            w.id(ID_SEEK_ID);
            w.vint(4);
            w.be(u64::from(id), 4);
            w.id(ID_SEEK_POSITION);
            w.vint(4);
            w.be(0, 4);
            w.end(s, ID_SEEK);
        }
        w.end(m, ID_SEEK_HEAD);
        // 4. Info [spec r01 §5.6].
        let info_at = w.pos;
        let m = w.begin();
        if let Some(seed) = self.p.uid_seed {
            let a = mix(seed);
            let b = mix(a);
            let mut uuid = [0u8; 16];
            uuid[..8].copy_from_slice(&a.to_be_bytes());
            uuid[8..].copy_from_slice(&b.to_be_bytes());
            if uuid.iter().all(|&x| x == 0) {
                uuid[15] = 1;
            }
            w.bin_el(ID_SEGMENT_UUID, &uuid);
        }
        w.uint_el(ID_TIMESTAMP_SCALE, TIMESTAMP_SCALE);
        w.bin_el(ID_MUXING_APP, b"Spectra mkv_mux");
        w.bin_el(ID_WRITING_APP, b"Spectra mux");
        w.end(m, ID_INFO);
        let tracks_at = w.pos;
        // 5. Tracks [spec r01 §5.7].
        let m = w.begin();
        let mut i = 0;
        while i < self.nports {
            let q = &self.ports[i];
            if q.present {
                let pb = q.slot as usize * self.slot_len as usize + self.p.queue_bytes as usize;
                let cp = q
                    .facts
                    .private
                    .map(|l| &slots[pb + STREAM_HEADER..pb + STREAM_HEADER + l as usize]);
                self.track_entry(&mut w, i, cp);
            }
            i += 1;
        }
        w.end(m, ID_TRACKS);
        // The Tracks position: 39 + size of Info.
        let tracks_pos = (tracks_at - seg_start) as u64;
        debug_assert_eq!((info_at - seg_start) as u64, SEEK_HEAD_LEN);
        // SeekHead layout: 5 + 17 + 17; the Tracks SeekPosition data is the
        // last 4 bytes.
        let p = seek_at + SEEK_HEAD_LEN as usize - 4;
        w.buf[p..p + 4].copy_from_slice(&(tracks_pos as u32).to_be_bytes());
        let p = seek_at + 5 + 17 - 4;
        w.buf[p..p + 4].copy_from_slice(&(SEEK_HEAD_LEN as u32).to_be_bytes());
        self.seg_end = (w.pos - seg_start) as u64;
        self.out_off = 0;
        self.out_end = w.pos as u32;
    }

    fn track_entry(&self, w: &mut W<'_>, port: usize, cp: Option<&[u8]>) {
        let q = &self.ports[port];
        let tn = port as u64 + 1;
        let uid = match self.p.uid_seed {
            Some(s) => {
                let u = mix(s.wrapping_add(tn));
                if u == 0 {
                    // The distinct fallback [spec r02 §5.6.1 D-24, C-14].
                    mix(s.wrapping_add(tn).wrapping_add(UID_FALLBACK))
                } else {
                    u
                }
            }
            None => tn,
        };
        let m = w.begin();
        w.uint_el(ID_TRACK_NUMBER, tn);
        w.uint_el(ID_TRACK_UID, uid);
        w.uint_el(
            ID_TRACK_TYPE,
            if q.video() { TRACK_VIDEO } else { TRACK_AUDIO },
        );
        w.uint_el(ID_FLAG_LACING, 0);
        w.bin_el(ID_LANGUAGE, &self.p.language(port));
        // CodecID [spec r01 §3.1], from one text by (offset, length): a table
        // of string references would need relocation in a PIC module.
        let c = q.codec;
        let (at, n) = CODEC_ID_AT[c as usize];
        w.bin_el(
            ID_CODEC_ID,
            &CODEC_ID_TEXT[at as usize..at as usize + n as usize],
        );
        if let Some(cp) = cp {
            w.bin_el(ID_CODEC_PRIVATE, cp);
        }
        if c == CODEC_OPUS {
            w.uint_el(ID_CODEC_DELAY, q.codec_delay);
            w.uint_el(ID_SEEK_PRE_ROLL, SEEK_PRE_ROLL_NS);
        }
        let f = &q.facts;
        if q.video() {
            let v = w.begin();
            w.uint_el(ID_PIXEL_WIDTH, u64::from(f.width));
            w.uint_el(ID_PIXEL_HEIGHT, u64::from(f.height));
            if self.p.colour.iter().any(|&x| x != COLOUR_UNSET) {
                let col = w.begin();
                let ids = [ID_MATRIX, ID_RANGE, ID_TRANSFER, ID_PRIMARIES];
                let mut j = 0;
                while j < 4 {
                    if self.p.colour[j] != COLOUR_UNSET {
                        w.uint_el(ids[j], u64::from(self.p.colour[j]));
                    }
                    j += 1;
                }
                w.end(col, ID_COLOUR);
            }
            w.end(v, ID_VIDEO);
        } else {
            let a = w.begin();
            w.float_el(ID_SAMPLING_FREQUENCY, f.rate);
            if f.out_rate != 0 {
                w.float_el(ID_OUTPUT_SAMPLING_FREQUENCY, f.out_rate);
            }
            w.uint_el(ID_CHANNELS, u64::from(f.channels));
            w.end(a, ID_AUDIO);
        }
        w.end(m, ID_TRACK_ENTRY);
    }

    /// The next unit to emit (§7.2): the head with the smallest (k, port),
    /// once every present, not-ENDED track has a unit queued.
    fn next_unit(&self, mem: &[u8]) -> Option<(usize, Meta)> {
        let mut best: Option<(usize, Meta)> = None;
        let mut i = 0;
        while i < self.nports {
            let q = &self.ports[i];
            if q.present {
                if q.count == 0 {
                    if q.state != PState::Ended {
                        return None;
                    }
                } else {
                    let mut b = [0u8; META as usize];
                    self.ring_get(mem, i, q.head, &mut b);
                    let m = Meta::decode(&b);
                    // Strictly smaller k replaces: ties keep the lower port.
                    if best.is_none_or(|(_, bm)| m.k < bm.k) {
                        best = Some((i, m));
                    }
                }
            }
            i += 1;
        }
        best
    }

    fn step_run(&mut self, mem: &mut [u8]) -> Step {
        if self.emit.active {
            self.emit_chunk(mem);
            return Step::Progress;
        }
        let Some((port, m)) = self.next_unit(mem) else {
            // Nothing can go out. Finished when every port has ended and
            // every queue is empty (§7.7).
            let all_done = (0..self.nports)
                .all(|i| self.ports[i].state == PState::Ended && self.ports[i].count == 0);
            if !all_done {
                return Step::Idle;
            }
            if self.cl_open {
                self.close_cluster(mem);
            }
            self.phase = Phase::Cues;
            return if self.out_off != self.out_end {
                Step::Drain
            } else {
                Step::Progress
            };
        };
        let frame = u64::from(m.frame);
        // L: the whole SimpleBlock element [spec r01 §6.3].
        let l = el_len(ID_SIMPLE_BLOCK, 4 + frame);
        if self.cl_open {
            let rel = m.t - self.cl_ts;
            let key_video = m.key && self.lead_video == Some(port as u8);
            if (key_video && self.cl_blocks > 0)
                || !(REL_MIN..=REL_MAX).contains(&rel)
                || rel >= i64::from(self.p.cluster_ms)
                || u64::from(self.cl_len) + l > u64::from(self.p.cluster_bytes)
            {
                self.close_cluster(mem);
                return Step::Drain;
            }
        }
        if !self.cl_open {
            // C = max(P, t), P the previous cluster's timestamp (0 before
            // the first): timestamps never decrease [spec r02 §6.3, C-8].
            let c = if m.t > self.cl_ts { m.t } else { self.cl_ts };
            self.cl_open = true;
            self.cl_ts = c;
            self.cl_pos = self.seg_end;
            self.cl_blocks = 0;
            let at = self.out_at as usize + CL_RESERVE;
            let mut w = W {
                buf: &mut mem[at..],
                pos: 0,
            };
            w.uint_el(ID_TIMESTAMP, c as u64);
            self.cl_len = w.pos as u32;
        }
        // Cue candidate [spec r02 §6.6 D-34]: a keyframe of the lead video
        // track (or, with no video, a cluster's first block), at a time after
        // the previous candidate's, so CueTimes strictly increase (D-35).
        let candidate = m.t >= 0
            && self.cue_prev.is_none_or(|p| m.t > p)
            && if self.has_video {
                m.key && self.lead_video == Some(port as u8)
            } else {
                self.cl_blocks == 0
            };
        if candidate {
            self.cue_prev = Some(m.t);
        }
        if candidate && self.p.cues {
            self.cue_candidate(mem, m.t as u64, port as u8 + 1, self.cl_pos, self.cl_len);
        }
        // The SimpleBlock's head [spec r01 §6.1].
        let at = self.out_at as usize + CL_RESERVE + self.cl_len as usize;
        let mut w = W {
            buf: &mut mem[at..],
            pos: 0,
        };
        w.id(ID_SIMPLE_BLOCK);
        w.vint(4 + frame);
        w.byte(0x80 | (port as u8 + 1));
        let rel = (m.t - self.cl_ts) as i16;
        w.bytes(&rel.to_be_bytes());
        w.byte(if m.key { BLOCK_KEY } else { 0 });
        self.cl_len += w.pos as u32;
        self.cl_blocks += 1;
        self.stats.blocks = self.stats.blocks.saturating_add(1);
        let q = &self.ports[port];
        let base = self.wrap(q.head + META);
        self.emit = Emit {
            active: true,
            port: port as u8,
            base: self.wrap(base + u32::from(m.skip)),
            payload: m.payload - u32::from(m.skip),
            done: 0,
            conv: q.annexb(),
            scan: Scan::default(),
            pend_at: 0,
            pend_left: 0,
            total: META + m.payload,
        };
        self.emit_chunk(mem);
        Step::Progress
    }

    /// Copy (or convert) up to [`CHUNK`] bytes of the block being emitted.
    fn emit_chunk(&mut self, mem: &mut [u8]) {
        let port = self.emit.port as usize;
        let mut budget = CHUNK as u32;
        while budget > 0 {
            let e = self.emit;
            if e.pend_left > 0 {
                // Copy a pending NAL unit's bytes.
                let n = e.pend_left.min(budget);
                let src = self.wrap(e.base + e.pend_at);
                self.copy_out(mem, port, src, n);
                self.emit.pend_at += n;
                self.emit.pend_left -= n;
                budget -= n;
                continue;
            }
            if e.done >= e.payload {
                if e.conv {
                    // The last NAL unit, once.
                    let ev = e.scan.finish();
                    self.emit.conv = false;
                    if let Some((s, l)) = ev {
                        self.nal_prefix(mem, s, l);
                        continue;
                    }
                }
                // Block done: free the unit.
                let head = self.wrap(self.ports[port].head + e.total);
                let q = &mut self.ports[port];
                q.head = head;
                q.stored -= e.total;
                q.count -= 1;
                self.emit.active = false;
                return;
            }
            if !e.conv {
                let n = (e.payload - e.done).min(budget);
                let src = self.wrap(e.base + e.done);
                self.copy_out(mem, port, src, n);
                self.emit.done += n;
                budget -= n;
                continue;
            }
            // Annex B: scan until a NAL unit ends.
            let mut found = None;
            let mut done = e.done;
            let mut scan = e.scan;
            let mut at = self.wrap(e.base + done);
            while done < e.payload && budget > 0 {
                let b = self.ring_byte(mem, port, at);
                at = self.wrap(at + 1);
                let ev = scan.feed(done, b);
                done += 1;
                budget -= 1;
                if ev.is_some() {
                    found = ev;
                    break;
                }
            }
            self.emit.done = done;
            self.emit.scan = scan;
            if let Some((s, l)) = found {
                self.nal_prefix(mem, s, l);
            }
        }
    }

    /// Append `n` queue bytes of `port` from ring offset `src` to the cluster.
    fn copy_out(&mut self, mem: &mut [u8], port: usize, src: u32, n: u32) {
        let out_at = self.out_at as usize;
        let dst = CL_RESERVE + self.cl_len as usize;
        let Some((slots, out)) = mem.split_at_mut_checked(out_at) else {
            return;
        };
        let out = &mut out[dst..dst + n as usize];
        let base = self.ring_base(port);
        let cap = self.p.queue_bytes as usize;
        let src = src as usize;
        let first = (n as usize).min(cap - src);
        out[..first].copy_from_slice(&slots[base + src..base + src + first]);
        out[first..].copy_from_slice(&slots[base..base + n as usize - first]);
        self.cl_len += n;
    }

    /// Write a NAL unit's 4-byte length and queue its bytes for copying.
    fn nal_prefix(&mut self, mem: &mut [u8], s: u32, l: u32) {
        let at = self.out_at as usize + CL_RESERVE + self.cl_len as usize;
        mem[at..at + 4].copy_from_slice(&l.to_be_bytes());
        self.cl_len += 4;
        self.emit.pend_at = s;
        self.emit.pend_left = l;
    }

    /// Write the open cluster's ID and size in front of its data and hand
    /// the whole element to the output [spec r01 §6.4 D-32].
    fn close_cluster(&mut self, mem: &mut [u8]) {
        let len = u64::from(self.cl_len);
        let head = id_len(ID_CLUSTER) + vint_len(len);
        let start = CL_RESERVE - head;
        let at = self.out_at as usize + start;
        let mut w = W {
            buf: &mut mem[at..at + head],
            pos: 0,
        };
        w.id(ID_CLUSTER);
        w.vint(len);
        self.out_off = start as u32;
        self.out_end = (CL_RESERVE as u64 + len) as u32;
        self.seg_end += head as u64 + len;
        self.cl_open = false;
        self.stats.clusters = self.stats.clusters.saturating_add(1);
    }

    // ── cues [spec r01 §5.9, §6.6] ──

    fn cue_get(&self, mem: &[u8], i: u32) -> (u64, u64, u32, u8) {
        let at = self.cue_at as usize + i as usize * CUE_ENTRY;
        let e = &mem[at..at + CUE_ENTRY];
        let mut t = [0u8; 8];
        t.copy_from_slice(&e[0..8]);
        let mut c = [0u8; 8];
        c.copy_from_slice(&e[8..16]);
        (
            u64::from_le_bytes(t),
            u64::from_le_bytes(c),
            u32::from_le_bytes([e[16], e[17], e[18], e[19]]),
            e[20],
        )
    }

    fn cue_put(&self, mem: &mut [u8], i: u32, v: (u64, u64, u32, u8)) {
        let at = self.cue_at as usize + i as usize * CUE_ENTRY;
        let e = &mut mem[at..at + CUE_ENTRY];
        e[0..8].copy_from_slice(&v.0.to_le_bytes());
        e[8..16].copy_from_slice(&v.1.to_le_bytes());
        e[16..20].copy_from_slice(&v.2.to_le_bytes());
        e[20] = v.3;
    }

    /// Bytes of a CuePoint element.
    fn cue_point_len(v: (u64, u64, u32, u8)) -> u64 {
        let tp = uint_el_len(ID_CUE_TRACK, u64::from(v.3))
            + uint_el_len(ID_CUE_CLUSTER_POSITION, v.1)
            + uint_el_len(ID_CUE_RELATIVE_POSITION, u64::from(v.2));
        let data = uint_el_len(ID_CUE_TIME, v.0) + el_len(ID_CUE_TRACK_POSITIONS, tp);
        el_len(ID_CUE_POINT, data)
    }

    /// One cue candidate, with the cap and decimation of §6.6.
    fn cue_candidate(&mut self, mem: &mut [u8], t: u64, track: u8, cpos: u64, rel: u32) {
        let c = self.cue_c;
        if c & (self.cue_s - 1) == 0 {
            if self.cue_n == self.p.cues_max {
                // Keep the points at even indexes, and double the stride.
                let kept = (self.cue_n + 1) >> 1;
                let mut total = 0;
                let mut i = 0;
                while i < kept {
                    let v = self.cue_get(mem, 2 * i);
                    self.cue_put(mem, i, v);
                    total += Self::cue_point_len(v);
                    i += 1;
                }
                self.cue_n = kept;
                self.cue_total = total;
                self.cue_s <<= 1;
            }
            if c & (self.cue_s - 1) == 0 {
                let v = (t, cpos, rel, track);
                self.cue_put(mem, self.cue_n, v);
                self.cue_n += 1;
                self.cue_total += Self::cue_point_len(v);
            }
        }
        self.cue_c = c.wrapping_add(1);
    }

    fn step_cues(&mut self, mem: &mut [u8]) -> Step {
        if !self.p.cues || self.cue_n == 0 || self.cue_next == self.cue_n {
            self.phase = Phase::Done;
            self.stats.cue_points = self.cue_n;
            return Step::Done;
        }
        let at = self.out_at as usize;
        let cap = self.out_cap as usize;
        let mut pos = 0usize;
        if !self.cue_head_out {
            let mut w = W {
                buf: &mut mem[at..at + cap],
                pos: 0,
            };
            w.id(ID_CUES);
            w.vint(self.cue_total);
            pos = w.pos;
            self.cue_head_out = true;
        }
        let mut budget = CHUNK;
        while self.cue_next < self.cue_n && budget > 0 {
            let v = self.cue_get(mem, self.cue_next);
            let len = Self::cue_point_len(v) as usize;
            if pos + len > cap || len > budget {
                break;
            }
            let mut w = W {
                buf: &mut mem[at + pos..at + cap],
                pos: 0,
            };
            let m = w.begin();
            w.uint_el(ID_CUE_TIME, v.0);
            let tp = w.begin();
            w.uint_el(ID_CUE_TRACK, u64::from(v.3));
            w.uint_el(ID_CUE_CLUSTER_POSITION, v.1);
            w.uint_el(ID_CUE_RELATIVE_POSITION, u64::from(v.2));
            w.end(tp, ID_CUE_TRACK_POSITIONS);
            w.end(m, ID_CUE_POINT);
            pos += w.pos;
            budget -= len;
            self.cue_next += 1;
        }
        self.out_off = 0;
        self.out_end = pos as u32;
        Step::Drain
    }
}

/// The first SPS of an hvcC record [spec r01 §3.3.1]: arrays from byte 22.
pub fn hvcc_sps(cfg: &[u8]) -> Option<&[u8]> {
    let arrays = *cfg.get(22)?;
    let mut p = 23usize;
    let mut a = 0;
    while a < arrays {
        let ty = *cfg.get(p)? & 0x3F;
        let count = u16::from_be_bytes([*cfg.get(p + 1)?, *cfg.get(p + 2)?]);
        p += 3;
        let mut i = 0;
        while i < count {
            let len = u16::from_be_bytes([*cfg.get(p)?, *cfg.get(p + 1)?]) as usize;
            p += 2;
            let nal = cfg.get(p..p + len)?;
            if ty == 33 {
                return Some(nal);
            }
            p += len;
            i += 1;
        }
        a += 1;
    }
    None
}
