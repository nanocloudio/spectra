//! MP4 muxer core: fluxor encoded-media record streams in (one per track
//! port, at most four), one forward-only MP4 file out, progressive with
//! faststart or fragmented.
//!
//! Clean-room implementation of the released specification `mp4_mux` r02
//! (`.context/clean_room/mp4_mux/spec/mp4_mux_r02_released.md`), which
//! replaces r01 and keeps its section and decision numbers. Rules r02 changed
//! or added cite `[mp4 r02 §x.y]`; the rest keep their `[mp4 r01 …]`
//! citations, whose text r02 leaves as it was. The `mp4` prefix keeps them
//! apart from the Matroska core's `[spec r0n …]` citations.
//!
//! **Shape.** `no_std`, no allocation, contract free (the record reader of
//! the `mux` module parses the contract and calls the event methods, exactly
//! as for `mkv_mux`). The caller sizes one region with [`mem_bytes`]. Per
//! bound port it holds the raw unit under assembly (`max_unit` bytes), two
//! description areas (the held `STREAM` and an incoming one, compared under
//! D-6) and, in fragmented mode, the port's look-ahead queue of converted
//! samples. Then come one output buffer, the faststart sample store (or, in
//! fragmented mode, the open fragment's store) and the `mfra` table.
//!
//! **Stores.** A sample is held as its converted bytes plus a 16-byte record
//! (decode time, size with track and key bits, composition offset): data grow
//! from the bottom of a store, records from the top. In faststart that is
//! exactly the held cost of §8.1, so the cap is the store's size.
//!
//! **Work.** Admission converts one completed unit (one linear pass, §12.4);
//! [`Mp4::step`] renders at most one output buffer of boxes or points the
//! output at one stored sample, so the bytes never depend on slicing.
//!
//! **Arithmetic.** Integers only; every division is a 64-by-32
//! shift-and-subtract (`mkv_mux::udiv`) through [`floor_mul_div`].

use core::num::NonZeroU32;

use super::mkv_mux as mk;
use mk::{
    Desc, CODEC_AAC, CODEC_H264, CODEC_H265, CODEC_MP3, CODEC_OPUS, CODEC_PCMA, CODEC_PCMU,
    CODEC_VP8, CONFIG_MAX, FLAG_CONTINUES, FLAG_KEY, FLAG_TRUNCATED, PACKING_ANNEXB,
    PACKING_FRAMED, PACKING_LENGTH_PREFIXED, PRIV_CAP, STREAM_HEADER,
};

// ── Limits ────────────────────────────────────────────────────────────────

/// Track ports [mp4 r01 §1.1: "at most 4 ports"].
pub const MAX_PORTS: usize = 4;
/// A held sample's record, and the per-sample charge of the held cost
/// [mp4 r01 §8.1: "The constant 16"].
const REC: usize = 16;
/// A queued sample's header in a fragmented port queue (internal: queues
/// never affect output, §12.3).
const QREC: usize = 32;
/// Output buffer: the largest single item rendered whole is a track's header
/// part with a CodecPrivate of up to 65536 bytes.
const OUT_CAP: usize = 128 * 1024;
/// Room kept for one table entry or box head while filling the buffer.
const ITEM_MAX: usize = 64;
/// `U32MAX` [mp4 r01 §0.2].
const U32MAX: u64 = 0xFFFF_FFFF;
/// The `pts` bound: −2^53 ≤ pts < 2^53 for every unit [mp4 r02 §2.3 D-56].
const PTS_LIMIT: i64 = 1 << 53;
/// Record word 1: size in bits 0..28, track index in 29..30, key in 31.
const SIZE_MASK: u32 = (1 << 29) - 1;
const TRACK_SHIFT: u32 = 29;
const KEY_BIT: u32 = 1 << 31;
/// Video single-sample duration divisor [mp4 r01 §2.5 D-5: one 25th].
const SINGLE_FPS: u32 = 25;
/// Opus roll distance [mp4 r01 §7.10: −3840].
const ROLL_DISTANCE: i16 = -3840;
/// Sample flags [mp4 r01 §9.4].
const FLAGS_SYNC: u32 = 0x0200_0000;
const FLAGS_NON_SYNC: u32 = 0x0101_0000;
/// `tfhd` flags: default-base-is-moof, default-sample-flags-present
/// [mp4 r01 §9.4].
const TFHD_FLAGS: u32 = 0x02_0020;
/// `trun` flags [mp4 r01 §9.4].
const TRUN_DATA_OFFSET: u32 = 0x1;
const TRUN_FIRST_FLAGS: u32 = 0x4;
const TRUN_DURATION: u32 = 0x100;
const TRUN_SIZE: u32 = 0x200;
const TRUN_FLAGS: u32 = 0x400;
const TRUN_CTO: u32 = 0x800;
/// Opus media clock [mp4 r01 §3.5 D-17].
const OPUS_CLOCK: u32 = 48_000;
/// Most distinct parameter sets collected from one Annex B key unit
/// [mp4 r02 §3.10 D-53]: H.264 31 SPS and 255 PPS (the avcC count fields);
/// H.265 16 VPS, 16 SPS and 64 PPS (the identifier ranges).
const H264_PS_MAX: [usize; 3] = [0, 31, 255];
const H265_PS_MAX: [usize; 3] = [16, 16, 64];
const PS_SLOTS: usize = 31 + 255;
/// Longest parameter-set NAL unit, its 16-bit length field [mp4 r02 §3.10].
const PS_LEN_MAX: usize = 65535;

const fn nz(v: u32) -> NonZeroU32 {
    match NonZeroU32::new(v) {
        Some(n) => n,
        None => panic!(),
    }
}
const MS_PER_S: u32 = 1000;

// ── Parameters [mp4 r01 §11] ───────────────────────────────────────────────

/// A colour parameter that is not set: 255, outside the 0–254 range of the
/// code-point params [mp4 r02 §3.9 D-61].
pub const UNSET: u8 = 0xFF;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Params {
    /// `fragmented` mode, else `faststart`.
    pub fragmented: bool,
    pub faststart_bytes: u32,
    pub chunk_ms: u32,
    pub fragment_ms: u32,
    pub fragment_max_ms: u32,
    pub fragment_bytes: u32,
    pub max_unit: u32,
    pub mfra_entries: u32,
    pub queue_bytes: u32,
    pub language: [u8; 3],
    /// colour_primaries, transfer_characteristics, matrix_coefficients, each
    /// [`UNSET`] when not set.
    pub colour: [u8; 3],
    /// 0 or 1, [`UNSET`] when not set.
    pub full_range: u8,
}

impl Params {
    /// The defaults [mp4 r01 §11].
    pub const DEFAULT: Params = Params {
        fragmented: false,
        // [mp4 r02 §11 D-60]: 16 MiB and 1.5 MiB (r01: 64 MiB, 8 MiB).
        faststart_bytes: 16_777_216,
        chunk_ms: 500,
        fragment_ms: 2000,
        fragment_max_ms: 10_000,
        fragment_bytes: 4_194_304,
        max_unit: 1_572_864,
        mfra_entries: 16384,
        queue_bytes: 1_048_576,
        language: *b"und",
        colour: [UNSET; 3],
        full_range: UNSET,
    };

    /// Range checks [mp4 r01 §11]; `false` refuses at configuration.
    pub fn validate(&self) -> bool {
        self.faststart_bytes >= 65536
            && (1..=60_000).contains(&self.chunk_ms)
            && self.fragment_ms <= 3_600_000
            && (1..=3_600_000).contains(&self.fragment_max_ms)
            && (1024..=268_435_456).contains(&self.fragment_bytes)
            && (1024..=268_435_456).contains(&self.max_unit)
            && self.mfra_entries <= 1_048_576
            && (65536..=67_108_864).contains(&self.queue_bytes)
            && self.language.iter().all(u8::is_ascii_lowercase)
            && (self.full_range == UNSET || self.full_range <= 1)
    }

    fn colour_set(&self) -> bool {
        self.colour.iter().any(|&c| c != UNSET) || self.full_range != UNSET
    }

    /// (primaries, transfer, matrix, full_range) with unset as 2, 2, 2, 0
    /// [mp4 r01 §3.9 D-23, §3.6].
    fn colour_values(&self) -> (u8, u8, u8, u8) {
        let v = |c: u8| if c == UNSET { 2 } else { c };
        let fr = if self.full_range == UNSET {
            0
        } else {
            self.full_range
        };
        (v(self.colour[0]), v(self.colour[1]), v(self.colour[2]), fr)
    }

    /// Largest converted sample: Annex B adds at most one byte a NAL unit,
    /// and a NAL unit takes at least four input bytes [mp4 r01 §3.1].
    fn max_conv(&self) -> usize {
        self.max_unit as usize + (self.max_unit as usize >> 2) + 8
    }
}

fn slot_bytes(p: &Params) -> usize {
    let q = if p.fragmented {
        p.queue_bytes as usize + p.max_conv() + QREC
    } else {
        0
    };
    p.max_unit as usize + 2 * PRIV_CAP + q
}

fn store_bytes(p: &Params) -> usize {
    if p.fragmented {
        p.fragment_bytes as usize + p.max_conv() + REC
    } else {
        p.faststart_bytes as usize
    }
}

fn mfra_bytes(p: &Params, slots: usize) -> usize {
    if p.fragmented {
        slots * p.mfra_entries as usize * MFRA_ENTRY
    } else {
        0
    }
}

/// One held `tfra` entry: time 8, moof offset 8, traf number 1, padding.
const MFRA_ENTRY: usize = 24;

/// The region a muxer with these parameters and bound ports needs.
pub fn mem_bytes(p: &Params, bound: u16) -> usize {
    let slots = (bound & ((1 << MAX_PORTS) - 1)).count_ones() as usize;
    slots * slot_bytes(p) + store_bytes(p) + mfra_bytes(p, slots) + OUT_CAP
}

// ── Arithmetic [mp4 r01 §5.6] ──────────────────────────────────────────────

/// `⌊n · mul / div⌋`, rounding toward −∞, exact while the result fits 64
/// bits; `None` when it does not [mp4 r01 §0.2, §5.6].
pub fn floor_mul_div(n: i64, mul: u32, div: NonZeroU32) -> Option<i64> {
    let d = u64::from(div.get());
    let mag = n.unsigned_abs();
    let q = mk::udiv(mag, div);
    let r = mag - q * d;
    let q2 = mk::udiv(r * u64::from(mul), div);
    let r2 = r * u64::from(mul) - q2 * d;
    let m = q.checked_mul(u64::from(mul))?.checked_add(q2)?;
    if n >= 0 {
        i64::try_from(m).ok()
    } else {
        let m = i64::try_from(m).ok()?;
        if r2 == 0 {
            Some(-m)
        } else {
            (-m).checked_sub(1)
        }
    }
}

// ── Byte writer ───────────────────────────────────────────────────────────

struct Bw<'a> {
    b: &'a mut [u8],
    pos: usize,
}

impl Bw<'_> {
    fn u8(&mut self, v: u8) {
        self.b[self.pos] = v;
        self.pos += 1;
    }
    fn u16(&mut self, v: u16) {
        self.bytes(&v.to_be_bytes());
    }
    fn u24(&mut self, v: u32) {
        self.bytes(&v.to_be_bytes()[1..]);
    }
    fn u32(&mut self, v: u32) {
        self.bytes(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.bytes(&v.to_be_bytes());
    }
    fn zeros(&mut self, n: usize) {
        let mut i = 0;
        while i < n {
            self.u8(0);
            i += 1;
        }
    }
    fn bytes(&mut self, d: &[u8]) {
        self.b[self.pos..self.pos + d.len()].copy_from_slice(d);
        self.pos += d.len();
    }
    fn head(&mut self, size: u64, ty: &[u8; 4]) {
        self.u32(size as u32);
        self.bytes(ty);
    }
    fn full(&mut self, size: u64, ty: &[u8; 4], version: u8, flags: u32) {
        self.head(size, ty);
        self.u8(version);
        self.u24(flags);
    }
    fn room(&self) -> usize {
        self.b.len() - self.pos
    }
    /// A 14496-1 descriptor length in its shortest form [mp4 r01 §7.9 D-39].
    fn desc_len(&mut self, n: usize) {
        let w = desc_len_bytes(n);
        let mut i = w;
        while i > 0 {
            i -= 1;
            let b = ((n >> (7 * i)) & 0x7F) as u8;
            self.u8(if i > 0 { b | 0x80 } else { b });
        }
    }
}

fn desc_len_bytes(n: usize) -> usize {
    let mut w = 1;
    while w < 4 && n >= 1 << (7 * w) {
        w += 1;
    }
    w
}

/// `hdlr` with an empty name [mp4 r02 §7.6 D-36].
const HDLR_SIZE: u64 = 33;

/// The unity matrix [mp4 r01 §7.3].
const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

// ── Per-port state ────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum St {
    Unbound,
    /// No `STREAM` yet.
    Wait,
    /// A `STREAM` is held.
    Open,
    /// `END` or close: no further records used (D-8, D-9).
    Done,
}

/// Opus description [mp4 r01 §3.5].
#[derive(Clone, Copy, Default)]
struct Opus {
    channels: u8,
    pre_skip: u16,
    in_rate: u32,
    gain: u16,
    family: u8,
    streams: u8,
    coupled: u8,
}

#[derive(Clone, Copy)]
struct Port {
    st: St,
    slot: u32,
    /// The port refused: in fragmented mode its refusal takes effect once its
    /// queued samples are placed (§10.2).
    refused: bool,
    /// Which of the two description areas holds the `STREAM`.
    held: u8,
    codec: u8,
    packing: u8,
    channels: u8,
    clock: NonZeroU32,
    raw_len: u32,
    // ── sample-entry facts ──
    /// Configuration record bytes (verbatim or built) at the held area + 12.
    cfg_len: u32,
    width: u32,
    height: u32,
    rate: u32,
    hev1: bool,
    /// D-5 frame length and rate, 0 when not applicable.
    frame_f: u32,
    frame_r: u32,
    adts: Option<(u8, u8, u8)>,
    mp3: Option<(u8, u32)>,
    opus: Opus,
    /// Annex B parameter sets collected (the record is built).
    ps_ready: bool,
    // ── the unit under assembly ──
    asm: bool,
    asm_len: u32,
    asm_flags: u8,
    asm_pts: i64,
    asm_pmd: i32,
    asm_trunc: bool,
    asm_last: bool,
    // ── written samples ──
    seen_key: bool,
    n: u32,
    dts0: i64,
    prev_dts: i64,
    prev2_dts: i64,
    last_toc: u32,
    // ── fragmented queue: `[q_head, q_head + q_used)` holds `q_count` ──
    q_head: u32,
    q_used: u32,
    q_count: u32,
}

impl Port {
    const fn new() -> Self {
        Port {
            st: St::Unbound,
            slot: 0,
            refused: false,
            held: 0,
            codec: 0,
            packing: 0,
            channels: 0,
            clock: nz(1),
            raw_len: 0,
            cfg_len: 0,
            width: 0,
            height: 0,
            rate: 0,
            hev1: false,
            frame_f: 0,
            frame_r: 0,
            adts: None,
            mp3: None,
            opus: Opus {
                channels: 0,
                pre_skip: 0,
                in_rate: 0,
                gain: 0,
                family: 0,
                streams: 0,
                coupled: 0,
            },
            ps_ready: false,
            asm: false,
            asm_len: 0,
            asm_flags: 0,
            asm_pts: 0,
            asm_pmd: 0,
            asm_trunc: false,
            asm_last: false,
            seen_key: false,
            n: 0,
            dts0: 0,
            prev_dts: 0,
            prev2_dts: 0,
            last_toc: 0,
            q_head: 0,
            q_used: 0,
            q_count: 0,
        }
    }

    fn video(&self) -> bool {
        mk::is_video(self.codec)
    }
}

/// One held sample.
#[derive(Clone, Copy, Default)]
struct Smp {
    dts: i64,
    size: u32,
    cto: u32,
    key: bool,
    /// Offset of its bytes from the store's base.
    data: u64,
}

/// A linear store: data from the bottom, records from the top.
#[derive(Clone, Copy, Default)]
struct Store {
    base: usize,
    cap: usize,
    data: u64,
    n: u32,
}

impl Store {
    fn rec_at(&self, i: u32) -> usize {
        self.base + self.cap - REC * (i as usize + 1)
    }
    fn get(&self, mem: &[u8], i: u32) -> (i64, u32, u32) {
        let at = self.rec_at(i);
        let mut d = [0u8; 8];
        d.copy_from_slice(&mem[at..at + 8]);
        let w1 = u32::from_le_bytes([mem[at + 8], mem[at + 9], mem[at + 10], mem[at + 11]]);
        let w2 = u32::from_le_bytes([mem[at + 12], mem[at + 13], mem[at + 14], mem[at + 15]]);
        (i64::from_le_bytes(d), w1, w2)
    }
    /// Whether a sample of `size` fits (held cost, §8.1).
    fn fits(&self, size: u32) -> bool {
        self.data + u64::from(size) + REC as u64 * (u64::from(self.n) + 1) <= self.cap as u64
    }
    /// Append a record; the sample's bytes go at `base + data`.
    fn push(&mut self, mem: &mut [u8], dts: i64, size: u32, track: u8, key: bool, cto: u32) {
        let at = self.rec_at(self.n);
        mem[at..at + 8].copy_from_slice(&dts.to_le_bytes());
        let w1 = size | (u32::from(track) << TRACK_SHIFT) | if key { KEY_BIT } else { 0 };
        mem[at + 8..at + 12].copy_from_slice(&w1.to_le_bytes());
        mem[at + 12..at + 16].copy_from_slice(&cto.to_le_bytes());
        self.data += u64::from(size);
        self.n += 1;
    }
}

/// A walk over one track's samples in a store.
#[derive(Clone, Copy, Default)]
struct Cur {
    idx: u32,
    data: u64,
}

impl Cur {
    fn next(&mut self, mem: &[u8], st: &Store, track: u8) -> Option<Smp> {
        while self.idx < st.n {
            let (dts, w1, cto) = st.get(mem, self.idx);
            let size = w1 & SIZE_MASK;
            let t = ((w1 >> TRACK_SHIFT) & 3) as u8;
            let data = self.data;
            self.idx += 1;
            self.data += u64::from(size);
            if t == track {
                return Some(Smp {
                    dts,
                    size,
                    cto,
                    key: w1 & KEY_BIT != 0,
                    data,
                });
            }
        }
        None
    }
}

/// A track's samples with their durations (§2.5).
#[derive(Clone, Copy, Default)]
struct TrackIter {
    cur: Cur,
    look: Option<Smp>,
    primed: bool,
    /// Decode time after the walk's last sample, when known; else `last`.
    tail: Option<i64>,
    last: u32,
}

impl TrackIter {
    fn new(tail: Option<i64>, last: u32) -> Self {
        TrackIter {
            tail,
            last,
            ..Self::default()
        }
    }
    fn next(&mut self, mem: &[u8], st: &Store, track: u8) -> Option<(Smp, u32)> {
        if !self.primed {
            self.look = self.cur.next(mem, st, track);
            self.primed = true;
        }
        let s = self.look?;
        self.look = self.cur.next(mem, st, track);
        let dur = match (self.look, self.tail) {
            (Some(n), _) => (n.dts - s.dts) as u32,
            (None, Some(t)) => (t - s.dts) as u32,
            (None, None) => self.last,
        };
        Some((s, dur))
    }
}

/// Per-track summary for faststart (§8.3, §5.4).
#[derive(Clone, Copy, Default)]
struct Sum {
    n: u32,
    bytes: u64,
    stts: u32,
    ctts: u32,
    any_cto: bool,
    sync: u32,
    chunks: u32,
    stsc: u32,
    uniform: bool,
    first_size: u32,
    dm: u64,
    pe: i64,
}

/// Box versions, durations and edits of one track.
#[derive(Clone, Copy, Default)]
struct Lay {
    tkhd_dur: u64,
    mdhd_dur: u64,
    edits: [(u64, i64); 2],
    ne: u8,
    entry: u64,
    stbl: u64,
    minf: u64,
    mdia: u64,
    trak: u64,
}

/// Why a mux was refused [mp4 r01 §10.1]. Diagnostic only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A track's records (contract fault, codec rule, time check, STREAM
    /// change, unit too big).
    Track(u8),
    /// The faststart held cost would exceed `faststart_bytes`.
    Cap,
    /// The faststart `moov` cannot be written: over `U32MAX` bytes, or a
    /// movie duration of 2^63 or more [mp4 r02 §8.4 D-59].
    Layout,
    /// No port yielded a sample.
    Nothing,
}

/// What a [`Mp4::step`] did.
pub use mk::Step;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Collect,
    /// Faststart: rendering parts of the file.
    Fast,
    /// Fragmented: initial segment, then fragments, then `mfra`.
    Init,
    Merge,
    Frag,
    Mfra,
    Done,
}

/// Fragment under construction or being written.
#[derive(Clone, Copy, Default)]
struct Frag {
    start_ms: i64,
    /// Decode time of each track's next sample after this fragment, as known
    /// when it closed (None: the track ended, use D-5).
    next: [Option<i64>; MAX_PORTS],
    /// Samples and bytes per track in this fragment.
    count: [u32; MAX_PORTS],
    bytes: [u64; MAX_PORTS],
    /// Cost of the open fragment (§9.3).
    cost: u64,
}

/// Rendering state.
#[derive(Clone, Copy, Default)]
struct Gen {
    part: u8,
    t: usize,
    it: TrackIter,
    // runs and counters
    run_val: u64,
    run_n: u32,
    k: u32,
    // chunk state for one track (stsc)
    cw: i64,
    cn: u32,
    have_c: bool,
    prev_cn: u32,
    // merge walk over all tracks (stco, mdat)
    mc: [Cur; MAX_PORTS],
    mh: [Option<(Smp, i64)>; MAX_PORTS],
    m_primed: bool,
    m_t: usize,
    m_w: i64,
    m_open: bool,
    acc: u64,
    // fragment rendering
    moof_size: u64,
    data_off: u64,
    flags_mode: [u8; MAX_PORTS],
}

pub struct Mp4 {
    p: Params,
    ports: [Port; MAX_PORTS],
    nports: usize,
    phase: Phase,
    refusal: Option<Refusal>,
    // layout
    slot_len: usize,
    out_at: usize,
    store: Store,
    mfra_at: usize,
    // output: `[out_off, out_len)` of the out buffer, or a direct segment
    out_off: usize,
    out_len: usize,
    seg_at: usize,
    seg_len: usize,
    /// File bytes produced (rendered or pointed at) so far.
    file_pos: u64,
    // tracks of the file
    tracks: [u8; MAX_PORTS],
    ntracks: usize,
    mt: NonZeroU32,
    sums: [Sum; MAX_PORTS],
    lays: [Lay; MAX_PORTS],
    co64: bool,
    mdat_large: bool,
    moov_size: u64,
    gen: Gen,
    // fragmented
    frag: Frag,
    seq: u32,
    bmin: [i64; MAX_PORTS],
    mfra_n: [u32; MAX_PORTS],
    ps: [(u32, u32, u8); PS_SLOTS],
}

impl Mp4 {
    /// A muxer over the ports set in `bound` (bit p is port p). `p` must have
    /// passed [`Params::validate`].
    pub fn new(p: Params, bound: u16) -> Self {
        let bound = bound & ((1 << MAX_PORTS) - 1);
        let slots = bound.count_ones() as usize;
        let slot_len = slot_bytes(&p);
        // slots | store | mfra table | output buffer: everything a render
        // reads lies below the buffer it writes.
        let store_at = slots * slot_len;
        let mfra_at = store_at + store_bytes(&p);
        let out_at = mfra_at + mfra_bytes(&p, slots);
        let mut m = Mp4 {
            p,
            ports: [Port::new(); MAX_PORTS],
            nports: (16 - bound.leading_zeros()) as usize,
            phase: Phase::Collect,
            refusal: None,
            slot_len,
            out_at,
            store: Store {
                base: store_at,
                cap: store_bytes(&p),
                data: 0,
                n: 0,
            },
            mfra_at,
            out_off: 0,
            out_len: 0,
            seg_at: 0,
            seg_len: 0,
            file_pos: 0,
            tracks: [0; MAX_PORTS],
            ntracks: 0,
            mt: nz(1),
            sums: [Sum::default(); MAX_PORTS],
            lays: [Lay::default(); MAX_PORTS],
            co64: false,
            mdat_large: false,
            moov_size: 0,
            gen: Gen::default(),
            frag: Frag::default(),
            seq: 0,
            bmin: [0; MAX_PORTS],
            mfra_n: [0; MAX_PORTS],
            ps: [(0, 0, 0); PS_SLOTS],
        };
        let mut slot = 0;
        let mut i = 0;
        while i < MAX_PORTS {
            if bound & (1 << i) != 0 {
                m.ports[i].st = St::Wait;
                m.ports[i].slot = slot;
                slot += 1;
            }
            i += 1;
        }
        m
    }

    /// Why the mux was refused, if it was.
    pub fn refusal(&self) -> Option<Refusal> {
        self.refusal
    }

    /// Finished (or refused) and all output taken.
    pub fn is_done(&self) -> bool {
        self.phase == Phase::Done && self.pending() == 0
    }

    fn pending(&self) -> usize {
        (self.out_len - self.out_off) + self.seg_len
    }

    /// Bytes ready to write.
    pub fn output<'m>(&self, mem: &'m [u8]) -> &'m [u8] {
        if self.out_off < self.out_len {
            &mem[self.out_at + self.out_off..self.out_at + self.out_len]
        } else {
            &mem[self.seg_at..self.seg_at + self.seg_len]
        }
    }

    /// `n` bytes of [`Mp4::output`] were written.
    pub fn consume(&mut self, n: usize) {
        if self.out_off < self.out_len {
            self.out_off = (self.out_off + n).min(self.out_len);
            if self.out_off == self.out_len {
                self.out_off = 0;
                self.out_len = 0;
            }
        } else {
            let n = n.min(self.seg_len);
            self.seg_at += n;
            self.seg_len -= n;
        }
    }

    /// Whether `port`'s further bytes are discarded.
    pub fn port_ended(&self, port: usize) -> bool {
        port >= MAX_PORTS
            || matches!(self.ports[port].st, St::Done | St::Unbound)
            || self.ports[port].refused
    }

    /// Whether the whole mux has stopped.
    pub fn halted(&self) -> bool {
        self.refusal.is_some()
    }

    // ── layout helpers ──

    fn slot_base(&self, port: usize) -> usize {
        self.ports[port].slot as usize * self.slot_len
    }
    fn staging(&self, port: usize) -> usize {
        self.slot_base(port)
    }
    fn area(&self, port: usize, which: u8) -> usize {
        self.slot_base(port) + self.p.max_unit as usize + which as usize * PRIV_CAP
    }
    /// The held configuration record (verbatim or built).
    fn cfg_at(&self, port: usize) -> usize {
        self.area(port, self.ports[port].held) + STREAM_HEADER
    }
    fn queue_at(&self, port: usize) -> usize {
        self.slot_base(port) + self.p.max_unit as usize + 2 * PRIV_CAP
    }
    fn queue_cap(&self) -> u32 {
        (self.p.queue_bytes as usize + self.p.max_conv() + QREC) as u32
    }

    // ── refusals [mp4 r02 §10] ──

    /// A refusal caused by `port`'s records. Faststart: the whole mux, now
    /// (no byte was written). Fragmented: once the port's queued samples are
    /// placed (§10.2); a port that has written no sample never resolves, so
    /// the refusal takes effect at once and the output is empty
    /// [mp4 r02 §9.1 D-52].
    fn refuse(&mut self, port: usize) {
        let q = &mut self.ports[port];
        q.refused = true;
        q.asm = false;
        if !self.p.fragmented || q.n == 0 {
            self.halt(Refusal::Track(port as u8));
        }
    }

    fn halt(&mut self, why: Refusal) {
        if self.refusal.is_none() {
            self.refusal = Some(why);
        }
        self.phase = Phase::Done;
    }

    // ── input events (driven by the `mux` module's reader) ──

    pub fn fault(&mut self, port: usize) {
        if port < MAX_PORTS {
            self.refuse(port);
        }
    }

    /// `END`, or the producer closed (D-9: a unit under assembly is dropped).
    pub fn end_input(&mut self, port: usize) {
        if port < MAX_PORTS && matches!(self.ports[port].st, St::Wait | St::Open) {
            let q = &mut self.ports[port];
            q.asm = false;
            q.st = St::Done;
        }
    }

    /// The incoming description area.
    pub fn stream_area<'m>(&self, mem: &'m mut [u8], port: usize) -> Option<&'m mut [u8]> {
        if self.port_ended(port) || self.halted() {
            return None;
        }
        let at = self.area(port, 1 - self.ports[port].held);
        Some(&mut mem[at..at + PRIV_CAP])
    }

    /// A `STREAM` record [mp4 r01 §2.1, §2.6 D-6].
    pub fn on_stream(&mut self, mem: &mut [u8], port: usize, d: Desc, cfg_len: u32) {
        if self.port_ended(port) {
            return;
        }
        let incoming = 1 - self.ports[port].held;
        if self.ports[port].st == St::Open {
            // D-6: identical (codec, packing, channels, clock, config) is
            // ignored; any difference refuses.
            let q = &self.ports[port];
            let same = q.codec == d.codec
                && q.packing == d.packing
                && q.channels == d.channels
                && q.clock.get() == d.clock_rate
                && q.raw_len == cfg_len
                && {
                    let a = self.area(port, q.held) + STREAM_HEADER;
                    let b = self.area(port, incoming) + STREAM_HEADER;
                    mem[a..a + cfg_len as usize] == mem[b..b + cfg_len as usize]
                };
            if !same {
                self.refuse(port);
            }
            return;
        }
        // The first STREAM: the incoming area becomes the held one.
        let Some(clock) = NonZeroU32::new(d.clock_rate) else {
            return self.refuse(port);
        };
        let q = &mut self.ports[port];
        q.held = incoming;
        q.st = St::Open;
        q.codec = d.codec;
        q.packing = d.packing;
        q.channels = d.channels;
        q.clock = clock;
        q.raw_len = cfg_len;
        if self.stream_facts(mem, port).is_none() {
            self.refuse(port);
        }
    }

    /// Facts from the `STREAM` (§3, §4). `None` refuses.
    fn stream_facts(&mut self, mem: &mut [u8], port: usize) -> Option<()> {
        let at = self.cfg_at(port);
        let q = self.ports[port];
        let cfg = &mem[at..at + q.raw_len as usize];
        let mut f = q;
        f.cfg_len = q.raw_len;
        match q.codec {
            // D-22: G.711 has no ISO BMFF sample entry.
            CODEC_PCMU | CODEC_PCMA => return None,
            CODEC_H264 if q.packing == PACKING_LENGTH_PREFIXED => {
                // A record without a readable first SPS refuses
                // [mp4 r02 §4.4 D-26].
                if cfg.len() < 8 || cfg[5] & 0x1F == 0 {
                    return None;
                }
                let n = u16::from_be_bytes([cfg[6], cfg[7]]) as usize;
                let s = mk::h264_sps(cfg.get(8..8 + n)?)?;
                f.width = s.width;
                f.height = s.height;
            }
            CODEC_H265 if q.packing == PACKING_LENGTH_PREFIXED => {
                // D-26 (a record the walk cannot finish, or no readable SPS,
                // refuses) and D-13 [mp4 r02 §3.2, §4.4].
                f.hev1 = hvcc_hev1(cfg)?;
                let s = mk::h265_sps(mk::hvcc_sps(cfg)?)?;
                f.width = s.width;
                f.height = s.height;
            }
            CODEC_AAC if cfg.len() >= 2 => {
                let (r, ff) = asc(cfg)?;
                f.rate = r;
                f.frame_r = r;
                f.frame_f = ff;
            }
            CODEC_OPUS => {
                // D-17: the clock must be 48000.
                if q.clock.get() != OPUS_CLOCK {
                    return None;
                }
                f.opus = opus_head(cfg, q.channels)?;
                f.rate = OPUS_CLOCK;
            }
            _ => {}
        }
        self.ports[port] = f;
        Some(())
    }

    /// Backpressure (§12.3): a fragmented port whose queue holds
    /// `queue_bytes` waits.
    pub fn unit_room(&self, port: usize) -> bool {
        !self.p.fragmented || port >= MAX_PORTS || self.ports[port].q_used <= self.p.queue_bytes
    }

    /// A `UNIT` fragment header.
    pub fn on_fragment(&mut self, port: usize, flags: u8, pts: i64, pmd: i32) {
        if self.port_ended(port) {
            return;
        }
        let q = &mut self.ports[port];
        if !q.asm {
            q.asm = true;
            q.asm_len = 0;
            q.asm_flags = flags;
            q.asm_pts = pts;
            q.asm_pmd = pmd;
            q.asm_trunc = false;
        }
        q.asm_last = flags & FLAG_CONTINUES == 0;
        if flags & FLAG_TRUNCATED != 0 {
            q.asm_trunc = true;
        }
    }

    /// Payload bytes into the port's staging area. A unit over `max_unit`
    /// refuses (D-3).
    pub fn payload(&mut self, mem: &mut [u8], port: usize, data: &[u8]) -> usize {
        if self.port_ended(port) || !self.ports[port].asm {
            return data.len();
        }
        let q = self.ports[port];
        if u64::from(q.asm_len) + data.len() as u64 > u64::from(self.p.max_unit) {
            self.refuse(port);
            return data.len();
        }
        let at = self.staging(port) + q.asm_len as usize;
        mem[at..at + data.len()].copy_from_slice(data);
        self.ports[port].asm_len += data.len() as u32;
        data.len()
    }

    /// A fragment's payload is complete.
    pub fn fragment_end(&mut self, mem: &mut [u8], port: usize) {
        if self.port_ended(port) {
            return;
        }
        let q = self.ports[port];
        if !q.asm || !q.asm_last {
            return;
        }
        self.ports[port].asm = false;
        if q.asm_trunc {
            // Contract: discarded, not decoded; §2.5 absorbs the gap.
            return;
        }
        if self.admit(mem, port).is_none() {
            self.refuse(port);
        }
    }

    /// Checks and conversion of one completed unit [mp4 r02 §2.7 D-54, §2.3,
    /// §2.4, §3].
    /// `None` refuses; `Some(())` covers both written and discarded units.
    fn admit(&mut self, mem: &mut [u8], port: usize) -> Option<()> {
        let q = self.ports[port];
        let key = q.asm_flags & FLAG_KEY != 0;
        // D-4: leading non-key video is discarded, before any check
        // [mp4 r02 §2.7 D-54].
        if q.video() && !q.seen_key && !key {
            return Some(());
        }
        // §2.3.
        if q.asm_pmd < 0 || q.asm_pts < -PTS_LIMIT || q.asm_pts >= PTS_LIMIT {
            return None;
        }
        let dts = q.asm_pts - i64::from(q.asm_pmd);
        if q.n > 0 && (dts <= q.prev_dts || (dts - q.prev_dts) as u64 > U32MAX) {
            return None;
        }
        let len = q.asm_len as usize;
        let st = self.staging(port);
        // The stored sample's size and the header bytes skipped.
        let (size, skip) = if q.packing == PACKING_ANNEXB {
            if !q.ps_ready {
                self.collect_ps(mem, port)?;
            }
            (self.annexb_size(mem, port)?, 0)
        } else if q.codec == CODEC_AAC && q.packing == PACKING_FRAMED {
            self.adts_check(mem, port)?
        } else if q.codec == CODEC_MP3 {
            if len < 4 {
                return None;
            }
            let h = u32::from_be_bytes([mem[st], mem[st + 1], mem[st + 2], mem[st + 3]]);
            let version = ((h >> 19) & 3) as u8;
            let s = ((h >> 10) & 3) as usize;
            // Version 1 is reserved and 0 (MPEG-2.5) refuses
            // [mp4 r02 §3.4 D-16].
            if h >> 21 != 0x7FF || version <= 1 || (h >> 17) & 3 != 1 || s == 3 {
                return None;
            }
            const RATES: [[u32; 3]; 4] = [
                [11025, 12000, 8000],
                [0, 0, 0],
                [22050, 24000, 16000],
                [44100, 48000, 32000],
            ];
            let rate = RATES[version as usize][s];
            match q.mp3 {
                Some(m) if m != (version, rate) => return None,
                Some(_) => {}
                None => {
                    let p = &mut self.ports[port];
                    p.mp3 = Some((version, rate));
                    p.rate = rate;
                    p.frame_r = rate;
                    p.frame_f = if version == 3 { 1152 } else { 576 };
                }
            }
            (len as u32, 0)
        } else if q.codec == CODEC_VP8 {
            // D-20, and a payload under 3 bytes refuses [mp4 r02 §3.6].
            if len < 3 || mem[st] & 0x10 == 0 {
                return None;
            }
            if q.n == 0 {
                if len < 10 || mem[st] & 1 != 0 || mem[st + 3..st + 6] != [0x9D, 0x01, 0x2A] {
                    return None;
                }
                let p = &mut self.ports[port];
                p.width = u32::from(u16::from_le_bytes([mem[st + 6], mem[st + 7]]) & 0x3FFF);
                p.height = u32::from(u16::from_le_bytes([mem[st + 8], mem[st + 9]]) & 0x3FFF);
            }
            (len as u32, 0)
        } else {
            (len as u32, 0)
        };
        if q.codec == CODEC_OPUS {
            self.ports[port].last_toc = if len == 0 {
                0
            } else {
                toc_samples(mem[st], mem.get(st + 1).copied().filter(|_| len > 1))
            };
        }
        // Store.
        let cto = q.asm_pmd as u32;
        let annexb = q.packing == PACKING_ANNEXB;
        if self.p.fragmented {
            let at = self.queue_put(mem, port, dts, size, key, cto)?;
            self.convert(mem, port, at, size, skip, annexb, true);
        } else {
            if !self.store.fits(size) {
                self.halt(Refusal::Cap);
                return Some(());
            }
            let at = self.store.base + self.store.data as usize;
            self.convert(mem, port, at, size, skip, annexb, false);
            let mut s = self.store;
            s.push(mem, dts, size, port as u8, key || !q.video(), cto);
            self.store = s;
        }
        let p = &mut self.ports[port];
        if p.n == 0 {
            p.dts0 = dts;
        }
        p.prev2_dts = p.prev_dts;
        p.prev_dts = dts;
        p.n += 1;
        p.seen_key = true;
        Some(())
    }

    /// Write the converted sample from the staging area to `at` (a store,
    /// or a position in the port's queue ring when `ring`).
    #[expect(
        clippy::too_many_arguments,
        reason = "one unit's conversion to length-prefixed NALs: where it sits (`port`, `at`, in staging or the queue ring per `ring`), its `size`, the bytes to `skip` and whether it is Annex B; the source lives in `mem`, which `self` does not own"
    )]
    fn convert(
        &mut self,
        mem: &mut [u8],
        port: usize,
        at: usize,
        size: u32,
        skip: u32,
        annexb: bool,
        ring: bool,
    ) {
        let st = self.staging(port);
        let len = self.ports[port].asm_len as usize;
        let mut w = Ring {
            at,
            pos: 0,
            ring_base: if ring { self.queue_at(port) } else { 0 },
            ring_cap: if ring { self.queue_cap() as usize } else { 0 },
        };
        if !annexb {
            w.copy(mem, st + skip as usize, len - skip as usize);
            return;
        }
        let h265 = self.ports[port].codec == CODEC_H265;
        let mut it = NalIter::new(len);
        while let Some(Ok((s, l))) = it.next(&mem[st..st + len]) {
            let ty = nal_type(mem[st + s], h265);
            if self.drop_nal(mem, port, ty, st + s, l) != Some(false) {
                continue;
            }
            w.put(mem, &(l as u32).to_be_bytes());
            w.copy(mem, st + s, l);
        }
        debug_assert_eq!(w.pos, size as usize);
    }

    /// Whether a NAL unit is dropped (AUD, or a parameter set identical to a
    /// collected one); `None` when it is a parameter set that differs
    /// (refuse) [mp4 r01 §3.1 step 3].
    fn drop_nal(&self, mem: &[u8], port: usize, ty: u8, at: usize, len: usize) -> Option<bool> {
        let h265 = self.ports[port].codec == CODEC_H265;
        let (aud, ps) = if h265 {
            (ty == 35, ty == 32 || ty == 33 || ty == 34)
        } else {
            (ty == 9, ty == 7 || ty == 8)
        };
        if aud {
            return Some(true);
        }
        if !ps {
            return Some(false);
        }
        let cfg = &mem[self.cfg_at(port)..self.cfg_at(port) + self.ports[port].cfg_len as usize];
        if record_has(cfg, h265, &mem[at..at + len]) {
            Some(true)
        } else {
            None
        }
    }

    /// The stored size of an Annex B unit; `None` refuses (leading garbage,
    /// a changed parameter set, nothing left to write).
    fn annexb_size(&self, mem: &[u8], port: usize) -> Option<u32> {
        let st = self.staging(port);
        let len = self.ports[port].asm_len as usize;
        let h265 = self.ports[port].codec == CODEC_H265;
        let mut it = NalIter::new(len);
        let mut size = 0u64;
        while let Some(r) = it.next(&mem[st..st + len]) {
            let (s, l) = r.ok()?;
            let ty = nal_type(mem[st + s], h265);
            if !self.drop_nal(mem, port, ty, st + s, l)? {
                size += 4 + l as u64;
            }
        }
        // A unit with nothing to write refuses [mp4 r02 §3.1 D-55].
        if size == 0 {
            return None;
        }
        u32::try_from(size).ok()
    }

    /// Collect the first key unit's parameter sets and build the record
    /// [mp4 r01 §3.1 step 2, §3.2]. `None` refuses.
    fn collect_ps(&mut self, mem: &mut [u8], port: usize) -> Option<()> {
        let st = self.staging(port);
        let len = self.ports[port].asm_len as usize;
        let h265 = self.ports[port].codec == CODEC_H265;
        let mut counts = [0usize; 3];
        let mut n = 0usize;
        let mut it = NalIter::new(len);
        while let Some(r) = it.next(&mem[st..st + len]) {
            let (s, l) = r.ok()?;
            let ty = nal_type(mem[st + s], h265);
            let kind = if h265 {
                match ty {
                    32 => 0,
                    33 => 1,
                    34 => 2,
                    _ => 3,
                }
            } else {
                match ty {
                    7 => 1,
                    8 => 2,
                    _ => 3,
                }
            };
            if kind == 3 {
                continue;
            }
            let mut seen = false;
            let mut i = 0;
            while i < n {
                let (s2, l2, k2) = self.ps[i];
                if k2 == kind
                    && l2 as usize == l
                    && mem[st + s2 as usize..st + s2 as usize + l] == mem[st + s..st + s + l]
                {
                    seen = true;
                    break;
                }
                i += 1;
            }
            if seen {
                continue;
            }
            let cap = if h265 {
                H265_PS_MAX[kind as usize]
            } else {
                H264_PS_MAX[kind as usize]
            };
            if counts[kind as usize] == cap || l > PS_LEN_MAX {
                return None;
            }
            counts[kind as usize] += 1;
            self.ps[n] = (s as u32, l as u32, kind);
            n += 1;
        }
        if counts[1] == 0 || counts[2] == 0 || (h265 && counts[0] == 0) {
            return None;
        }
        let first = (0..n).find(|&i| self.ps[i].2 == 1)?;
        let (fs, fl, _) = self.ps[first];
        let sps = &mem[st + fs as usize..st + (fs + fl) as usize];
        let s = if h265 {
            mk::h265_sps(sps)?
        } else {
            mk::h264_sps(sps)?
        };
        let ptl = if h265 { mk::h265_ptl(sps)? } else { [0; 12] };
        if sps.len() < 4 {
            return None;
        }
        let prof = [sps[1], sps[2], sps[3]];
        let high = !h265 && matches!(prof[0], 100 | 110 | 122 | 144);
        let mut total = if h265 {
            23 + 9
        } else {
            7 + if high { 4 } else { 0 }
        };
        let mut i = 0;
        while i < n {
            total += 2 + self.ps[i].1 as usize;
            i += 1;
        }
        // A built record is at most 65536 bytes [mp4 r02 §3.10 D-53].
        if total > CONFIG_MAX || self.ports[port].raw_len != 0 {
            return None;
        }
        let at = self.cfg_at(port);
        // `split_at_mut_checked`: the panicking form's message would be a
        // table of string references a PIC module cannot hold.
        let (lo, hi) = mem.split_at_mut_checked(at)?;
        let mut w = Bw {
            b: &mut hi[..total],
            pos: 0,
        };
        if h265 {
            // §3.2 table.
            w.u8(1);
            w.bytes(&ptl);
            w.u16(0xF000);
            w.u8(0xFC);
            w.u8(0xFC | s.chroma as u8);
            w.u8(0xF8 | s.depth_luma as u8);
            w.u8(0xF8 | s.depth_chroma as u8);
            w.u16(0);
            w.u8((((s.max_sub_layers_minus1 + 1) as u8 & 7) << 3)
                | ((s.nesting as u8 & 1) << 2)
                | 3);
            w.u8(3);
            let mut kind = 0u8;
            while kind < 3 {
                // array_completeness 1 [mp4 r01 §3.2 table].
                w.u8(0x80 | (32 + kind));
                w.u16(counts[kind as usize] as u16);
                self.write_sets(lo, &mut w, st, n, kind);
                kind += 1;
            }
        } else {
            // §3.1 table.
            w.bytes(&[1, prof[0], prof[1], prof[2], 0xFF, 0xE0 | counts[1] as u8]);
            self.write_sets(lo, &mut w, st, n, 1);
            w.u8(counts[2] as u8);
            self.write_sets(lo, &mut w, st, n, 2);
            if high {
                w.bytes(&[
                    0xFC | s.chroma as u8,
                    0xF8 | s.depth_luma as u8,
                    0xF8 | s.depth_chroma as u8,
                    0,
                ]);
            }
        }
        let q = &mut self.ports[port];
        q.cfg_len = total as u32;
        q.width = s.width;
        q.height = s.height;
        q.ps_ready = true;
        Some(())
    }

    fn write_sets(&self, lo: &[u8], w: &mut Bw<'_>, st: usize, n: usize, kind: u8) {
        let mut i = 0;
        while i < n {
            let (s, l, k) = self.ps[i];
            if k == kind {
                w.u16(l as u16);
                w.bytes(&lo[st + s as usize..st + (s + l) as usize]);
            }
            i += 1;
        }
    }

    /// ADTS checks; (stored size, header bytes) [mp4 r01 §3.3].
    fn adts_check(&mut self, mem: &[u8], port: usize) -> Option<(u32, u32)> {
        let st = self.staging(port);
        let len = self.ports[port].asm_len;
        if len < 7 {
            return None;
        }
        let h = &mem[st..st + 7];
        let frame_len = (u32::from(h[3] & 3) << 11) | (u32::from(h[4]) << 3) | u32::from(h[5] >> 5);
        let sfi = (h[2] >> 2) & 0x0F;
        if h[0] != 0xFF || h[1] & 0xF6 != 0xF0 || frame_len != len || h[6] & 3 != 0 || sfi >= 13 {
            return None;
        }
        let hdr = if h[1] & 1 == 1 { 7 } else { 9 };
        if len < hdr {
            return None;
        }
        let triple = (h[2] >> 6, sfi, ((h[2] & 1) << 2) | (h[3] >> 6));
        // channel_configuration 0 (a layout in a PCE) refuses
        // [mp4 r02 §3.3 D-58].
        if triple.2 == 0 {
            return None;
        }
        let q = &mut self.ports[port];
        match q.adts {
            Some(t) if t != triple => return None,
            Some(_) => {}
            None => {
                // D-15: the minimal AudioSpecificConfig.
                q.adts = Some(triple);
                q.rate = mk::AAC_RATES[sfi as usize];
                q.frame_r = q.rate;
                q.frame_f = 1024;
            }
        }
        Some((len - hdr, hdr))
    }

    /// Reserve a queue entry; its data offset in `mem`.
    fn queue_put(
        &mut self,
        mem: &mut [u8],
        port: usize,
        dts: i64,
        size: u32,
        key: bool,
        cto: u32,
    ) -> Option<usize> {
        let q = self.ports[port];
        let ms = floor_mul_div(dts, MS_PER_S, q.clock)?;
        let cap = self.queue_cap();
        let at = ring_wrap(q.q_head + q.q_used, cap);
        let mut h = [0u8; QREC];
        h[0..8].copy_from_slice(&dts.to_le_bytes());
        h[8..16].copy_from_slice(&ms.to_le_bytes());
        h[16..20].copy_from_slice(&size.to_le_bytes());
        h[20..24].copy_from_slice(&cto.to_le_bytes());
        h[24] = (key || !q.video()) as u8;
        let base = self.queue_at(port);
        let mut w = Ring {
            at: base + at as usize,
            pos: 0,
            ring_base: base,
            ring_cap: cap as usize,
        };
        w.put(mem, &h);
        let _ = ring_wrap;
        let p = &mut self.ports[port];
        p.q_used += QREC as u32 + size;
        p.q_count += 1;
        Some(w.cur())
    }

    /// The head of a port's queue: (dts, dts_ms, size, cto, key).
    fn queue_head(&self, mem: &[u8], port: usize) -> Option<(i64, i64, u32, u32, bool)> {
        let q = &self.ports[port];
        if q.q_count == 0 {
            return None;
        }
        let mut h = [0u8; QREC];
        ring_read(
            mem,
            self.queue_at(port),
            self.queue_cap() as usize,
            q.q_head as usize,
            &mut h,
        );
        Some((
            i64::from_le_bytes(h[0..8].try_into().ok()?),
            i64::from_le_bytes(h[8..16].try_into().ok()?),
            u32::from_le_bytes(h[16..20].try_into().ok()?),
            u32::from_le_bytes(h[20..24].try_into().ok()?),
            h[24] != 0,
        ))
    }

    /// D-5: the last sample's duration of a track.
    fn last_dur(&self, port: usize) -> u32 {
        let q = &self.ports[port];
        let nominal = if q.codec == CODEC_OPUS {
            q.last_toc
        } else if q.frame_f != 0 && q.frame_r != 0 {
            floor_mul_div(i64::from(q.frame_f), q.clock.get(), nz_or1(q.frame_r)).unwrap_or(0)
                as u32
        } else {
            0
        };
        if nominal != 0 && !q.video() {
            return nominal;
        }
        if q.n >= 2 {
            (q.prev_dts - q.prev2_dts) as u32
        } else if q.video() {
            floor_mul_div(1, q.clock.get(), nz(SINGLE_FPS)).unwrap_or(0) as u32
        } else {
            0
        }
    }

    // ── output ──

    /// One bounded unit of work.
    pub fn step(&mut self, mem: &mut [u8]) -> Step {
        if self.pending() != 0 {
            return Step::Drain;
        }
        match self.phase {
            Phase::Done => {
                if self.refusal.is_none() && self.p.fragmented {
                    // unreachable: mfra writes then Done
                }
                Step::Done
            }
            Phase::Collect => self.collect(mem),
            Phase::Fast => self.fast(mem),
            Phase::Init => self.init(mem),
            Phase::Merge => self.merge(mem),
            Phase::Frag => self.frag_out(mem),
            Phase::Mfra => self.mfra_out(mem),
        }
    }

    fn collect(&mut self, mem: &mut [u8]) -> Step {
        let mut i = 0;
        while i < self.nports {
            let q = &self.ports[i];
            if q.st != St::Unbound {
                let resolved = if self.p.fragmented {
                    q.n > 0 || q.st == St::Done
                } else {
                    q.st == St::Done
                };
                if !resolved {
                    return Step::Idle;
                }
            }
            i += 1;
        }
        // The tracks: ports with a written sample (D-1, D-2).
        self.ntracks = 0;
        let mut i = 0;
        while i < self.nports {
            if self.ports[i].n > 0 {
                self.tracks[self.ntracks] = i as u8;
                self.ntracks += 1;
            }
            i += 1;
        }
        if self.ntracks == 0 {
            self.halt(Refusal::Nothing);
            return Step::Done;
        }
        // D-27: the lowest-port audio track's clock, else the lowest track's.
        let mut mt = self.ports[self.tracks[0] as usize].clock;
        let mut j = 0;
        while j < self.ntracks {
            let q = &self.ports[self.tracks[j] as usize];
            if !q.video() {
                mt = q.clock;
                break;
            }
            j += 1;
        }
        self.mt = mt;
        if self.p.fragmented {
            let mut j = 0;
            while j < self.ntracks {
                let t = self.tracks[j] as usize;
                self.bmin[t] = self.ports[t].dts0.min(0);
                j += 1;
            }
            self.layout_fragmented();
            self.gen = Gen::default();
            self.phase = Phase::Init;
        } else {
            if self.summarise(mem).is_none() {
                self.halt(Refusal::Layout);
                return Step::Done;
            }
            self.gen = Gen::default();
            self.phase = Phase::Fast;
        }
        Step::Progress
    }

    // ── faststart [mp4 r01 §8] ──

    fn window(&self, t: usize, dts: i64) -> i64 {
        let ms = floor_mul_div(dts, MS_PER_S, self.ports[t].clock).unwrap_or(0);
        floor_mul_div(ms, 1, nz_or1(self.p.chunk_ms)).unwrap_or(0)
    }

    /// Per-track counts, durations, edits, sizes and the `co64` choice.
    fn summarise(&mut self, mem: &[u8]) -> Option<()> {
        let st = self.store;
        let mut j = 0;
        while j < self.ntracks {
            let t = self.tracks[j] as usize;
            let mut s = Sum {
                uniform: true,
                pe: i64::MIN,
                ..Sum::default()
            };
            let mut it = TrackIter::new(None, self.last_dur(t));
            let (mut prev_dur, mut prev_cto) = (u64::MAX, u64::MAX);
            let (mut cw, mut cn, mut prev_cn) = (0i64, 0u32, u32::MAX);
            while let Some((x, dur)) = it.next(mem, &st, t as u8) {
                if s.n == 0 {
                    s.first_size = x.size;
                } else if x.size != s.first_size {
                    s.uniform = false;
                }
                s.n += 1;
                s.bytes += u64::from(x.size);
                if u64::from(dur) != prev_dur {
                    s.stts += 1;
                    prev_dur = u64::from(dur);
                }
                if u64::from(x.cto) != prev_cto {
                    s.ctts += 1;
                    prev_cto = u64::from(x.cto);
                }
                s.any_cto |= x.cto != 0;
                s.sync += x.key as u32;
                s.dm += u64::from(dur);
                let end = x.dts + i64::from(x.cto) + i64::from(dur);
                s.pe = s.pe.max(end);
                let w = self.window(t, x.dts);
                if cn == 0 || w != cw {
                    if cn != 0 {
                        if cn != prev_cn {
                            s.stsc += 1;
                        }
                        prev_cn = cn;
                    }
                    s.chunks += 1;
                    cw = w;
                    cn = 0;
                }
                cn += 1;
            }
            if cn != 0 && cn != prev_cn {
                s.stsc += 1;
            }
            self.sums[t] = s;
            // §5.4 edits.
            let q = &self.ports[t];
            let conv = |x: i64| -> Option<u64> {
                floor_mul_div(x, self.mt.get(), q.clock).map(|v| v as u64)
            };
            let mut l = Lay {
                mdhd_dur: s.dm,
                ..Lay::default()
            };
            let dts0 = q.dts0;
            let opus = q.codec == CODEC_OPUS;
            if dts0 == 0 && s.pe == s.dm as i64 && !opus {
                l.tkhd_dur = conv(s.dm as i64)?;
            } else if dts0 == 0 && s.pe == s.dm as i64 {
                // An Opus track always has an edit [mp4 r02 §3.5 D-63].
                let seg = conv(s.dm as i64)?;
                l.edits[0] = (seg, 0);
                l.ne = 1;
                l.tkhd_dur = seg;
            } else if dts0 <= 0 {
                let seg = conv(s.pe.max(0))?;
                l.edits[0] = (seg, -dts0);
                l.ne = 1;
                l.tkhd_dur = seg;
            } else {
                let a = conv(dts0)?;
                let b = conv(s.pe - dts0)?;
                l.edits = [(a, -1), (b, 0)];
                l.ne = 2;
                l.tkhd_dur = a.checked_add(b)?;
            }
            self.lays[t] = l;
            j += 1;
        }
        // Sizes with stco, then co64 if an offset needs it (D-45).
        self.co64 = false;
        self.sizes();
        let total: u64 = (0..self.ntracks)
            .map(|j| self.sums[self.tracks[j] as usize].bytes)
            .sum();
        self.mdat_large = 8 + total > U32MAX;
        let h = if self.mdat_large { 16 } else { 8 };
        let last = self.last_chunk_start(mem);
        if 28 + self.moov_size + h + last > U32MAX {
            self.co64 = true;
            self.sizes();
        }
        // A moov over U32MAX bytes cannot be written [mp4 r02 §8.4 D-59].
        if self.moov_size > U32MAX {
            return None;
        }
        Some(())
    }

    /// Relative mdat offset of the last chunk in §8.2 order.
    fn last_chunk_start(&mut self, mem: &[u8]) -> u64 {
        let mut g = Gen::default();
        let mut last = 0;
        while let Some((_, x, start)) = self.walk(mem, &mut g) {
            if start {
                last = g.acc;
            }
            g.acc += u64::from(x.size);
        }
        last
    }

    /// The next sample in mdat order: (track, sample, starts a chunk).
    fn walk(&self, mem: &[u8], g: &mut Gen) -> Option<(usize, Smp, bool)> {
        let st = self.store;
        if !g.m_primed {
            let mut j = 0;
            while j < self.ntracks {
                let t = self.tracks[j] as usize;
                g.mh[t] = g.mc[t]
                    .next(mem, &st, t as u8)
                    .map(|x| (x, self.window(t, x.dts)));
                j += 1;
            }
            g.m_primed = true;
        }
        let mut start = false;
        let cont = g.m_open && matches!(g.mh[g.m_t], Some((_, w)) if w == g.m_w);
        if !cont {
            let mut best: Option<(usize, i64)> = None;
            let mut j = 0;
            while j < self.ntracks {
                let t = self.tracks[j] as usize;
                if let Some((_, w)) = g.mh[t] {
                    if best.is_none_or(|(_, bw)| w < bw) {
                        best = Some((t, w));
                    }
                }
                j += 1;
            }
            let (t, w) = best?;
            g.m_t = t;
            g.m_w = w;
            g.m_open = true;
            start = true;
        }
        let t = g.m_t;
        let (x, _) = g.mh[t]?;
        g.mh[t] = g.mc[t]
            .next(mem, &st, t as u8)
            .map(|y| (y, self.window(t, y.dts)));
        Some((t, x, start))
    }

    fn entry_size(&self, t: usize) -> u64 {
        let q = &self.ports[t];
        if q.video() {
            let cfg = match q.codec {
                CODEC_VP8 => 20,
                _ => 8 + u64::from(q.cfg_len),
            };
            86 + cfg + if self.p.colour_set() { 19 } else { 0 }
        } else if q.codec == CODEC_OPUS {
            36 + 8
                + 11
                + if q.opus.family != 0 {
                    2 + u64::from(q.opus.channels)
                } else {
                    0
                }
        } else {
            36 + self.esds_size(t)
        }
    }

    fn asc_len(&self, t: usize) -> usize {
        let q = &self.ports[t];
        if q.codec != CODEC_AAC {
            0
        } else if q.adts.is_some() {
            2
        } else {
            q.cfg_len as usize
        }
    }

    /// (ES body, DCD body, DSI total) and the esds box size [mp4 r01 §7.9].
    fn esds_parts(&self, t: usize) -> (usize, usize, usize) {
        let a = self.asc_len(t);
        let dsi = if a > 0 { 1 + desc_len_bytes(a) + a } else { 0 };
        let dcd = 13 + dsi;
        let es = 3 + (1 + desc_len_bytes(dcd) + dcd) + 3;
        (es, dcd, dsi)
    }

    fn esds_size(&self, t: usize) -> u64 {
        let (es, _, _) = self.esds_parts(t);
        12 + (1 + desc_len_bytes(es) + es) as u64
    }

    fn elst_v1(&self, l: &Lay) -> bool {
        (0..l.ne as usize).any(|i| {
            l.edits[i].0 > U32MAX
                || l.edits[i].1 < i64::from(i32::MIN)
                || l.edits[i].1 > i64::from(i32::MAX)
        })
    }

    fn sizes(&mut self) {
        let mut moov = 8 + self.mvhd_size();
        let mut j = 0;
        while j < self.ntracks {
            let t = self.tracks[j] as usize;
            let s = self.sums[t];
            let q = self.ports[t];
            let mut l = self.lays[t];
            l.entry = self.entry_size(t);
            let mut stbl = 8 + (16 + l.entry) + 16 + 8 * u64::from(s.stts);
            if s.any_cto {
                stbl += 16 + 8 * u64::from(s.ctts);
            }
            if q.video() && s.sync < s.n {
                stbl += 16 + 4 * u64::from(s.sync);
            }
            stbl += 16 + 12 * u64::from(s.stsc);
            stbl += 20 + if s.uniform { 0 } else { 4 * u64::from(s.n) };
            stbl += 16 + u64::from(s.chunks) * if self.co64 { 8 } else { 4 };
            if q.codec == CODEC_OPUS {
                stbl += 26 + 28;
            }
            l.stbl = stbl;
            self.finish_lay(t, &mut l);
            moov += l.trak;
            self.lays[t] = l;
            j += 1;
        }
        self.moov_size = moov;
    }

    fn finish_lay(&self, t: usize, l: &mut Lay) {
        let q = &self.ports[t];
        l.minf = 8 + if q.video() { 20 } else { 16 } + 36 + l.stbl;
        let mdhd = if l.mdhd_dur > U32MAX { 44 } else { 32 };
        l.mdia = 8 + mdhd + HDLR_SIZE + l.minf;
        let tkhd = if l.tkhd_dur > U32MAX { 104 } else { 92 };
        let edts = if l.ne > 0 {
            8 + 16 + u64::from(l.ne) * if self.elst_v1(l) { 20 } else { 12 }
        } else {
            0
        };
        l.trak = 8 + tkhd + edts + l.mdia;
    }

    fn mvhd_dur(&self) -> u64 {
        if self.p.fragmented {
            return 0;
        }
        (0..self.ntracks)
            .map(|j| self.lays[self.tracks[j] as usize].tkhd_dur)
            .max()
            .unwrap_or(0)
    }

    fn mvhd_size(&self) -> u64 {
        if self.mvhd_dur() > U32MAX {
            120
        } else {
            108
        }
    }

    fn layout_fragmented(&mut self) {
        let mut moov = 8 + self.mvhd_size() + 8 + 32 * self.ntracks as u64;
        let mut j = 0;
        while j < self.ntracks {
            let t = self.tracks[j] as usize;
            let mut l = Lay::default();
            // B < 0, or any Opus track (D-63) [mp4 r02 §5.5].
            if self.bmin[t] < 0 || self.ports[t].codec == CODEC_OPUS {
                l.edits[0] = (0, -self.bmin[t]);
                l.ne = 1;
            }
            l.entry = self.entry_size(t);
            l.stbl = 8 + (16 + l.entry) + 16 + 16 + 20 + 16;
            if self.ports[t].codec == CODEC_OPUS {
                l.stbl += 26;
            }
            self.finish_lay(t, &mut l);
            moov += l.trak;
            self.lays[t] = l;
            j += 1;
        }
        self.moov_size = moov;
    }

    /// Begin filling the output buffer.
    fn out_begin(&mut self) {
        self.out_off = 0;
        self.out_len = 0;
    }

    fn out_end(&mut self, n: usize) -> Step {
        self.out_len = n;
        self.file_pos += n as u64;
        if n == 0 {
            Step::Progress
        } else {
            Step::Drain
        }
    }

    /// Point the output at stored bytes.
    fn out_seg(&mut self, at: usize, len: usize) {
        self.seg_at = at;
        self.seg_len = len;
        self.file_pos += len as u64;
    }

    fn fast(&mut self, mem: &mut [u8]) -> Step {
        self.out_begin();
        let out_at = self.out_at;
        let Some((lo, hi)) = mem.split_at_mut_checked(out_at) else {
            return Step::Done;
        };
        let mut w = Bw {
            b: &mut hi[..OUT_CAP],
            pos: 0,
        };
        loop {
            let g = self.gen.part;
            if g == 20 {
                // mdat payload: one sample a step.
                let n = w.pos;
                if n > 0 {
                    return self.out_end(n);
                }
                let mut gen = self.gen;
                let r = self.walk(lo, &mut gen);
                self.gen = gen;
                return match r {
                    Some((_, x, _)) => {
                        self.out_seg(self.store.base + x.data as usize, x.size as usize);
                        if x.size == 0 {
                            Step::Progress
                        } else {
                            Step::Drain
                        }
                    }
                    None => {
                        self.phase = Phase::Done;
                        Step::Done
                    }
                };
            }
            if !self.fast_part(lo, &mut w) {
                break;
            }
        }
        let n = w.pos;
        self.out_end(n)
    }

    /// Render the next faststart item; `false` when the buffer is too full.
    fn fast_part(&mut self, lo: &[u8], w: &mut Bw<'_>) -> bool {
        let tcount = self.ntracks;
        match self.gen.part {
            0 => {
                if w.room() < 512 {
                    return false;
                }
                self.w_ftyp(w);
                w.head(self.moov_size, b"moov");
                self.w_mvhd(w);
                self.gen.part = 1;
                self.gen.t = 0;
            }
            1 => {
                let t = self.tracks[self.gen.t] as usize;
                if w.room() < 1024 + self.ports[t].cfg_len as usize {
                    return false;
                }
                self.w_trak_head(lo, w, t);
                self.enter(2, w, t);
            }
            2..=7 => return self.fast_table(lo, w),
            8 => {
                // Opus sample groups (§7.10).
                let t = self.tracks[self.gen.t] as usize;
                if w.room() < ITEM_MAX {
                    return false;
                }
                if self.ports[t].codec == CODEC_OPUS {
                    w_roll(w, Some(self.sums[t].n));
                }
                self.gen.t += 1;
                self.gen.part = if self.gen.t < tcount { 1 } else { 9 };
            }
            9 => {
                if w.room() < ITEM_MAX {
                    return false;
                }
                let total: u64 = (0..tcount)
                    .map(|j| self.sums[self.tracks[j] as usize].bytes)
                    .sum();
                if self.mdat_large {
                    w.u32(1);
                    w.bytes(b"mdat");
                    w.u64(16 + total);
                } else {
                    w.head(8 + total, b"mdat");
                }
                self.gen = Gen {
                    part: 20,
                    ..Gen::default()
                };
                return false;
            }
            _ => return false,
        }
        true
    }

    /// Start sample-table part `part` of track `t` (§8.3), skipping the
    /// boxes the track does not have, and write its header.
    fn enter(&mut self, mut part: u8, w: &mut Bw<'_>, t: usize) {
        let s = self.sums[t];
        let q = self.ports[t];
        let ti = self.gen.t;
        loop {
            let last = if part == 2 { self.last_dur(t) } else { 0 };
            self.gen = Gen {
                part,
                t: ti,
                it: TrackIter::new(None, last),
                prev_cn: u32::MAX,
                ..Gen::default()
            };
            match part {
                2 => {
                    w.full(16 + 8 * u64::from(s.stts), b"stts", 0, 0);
                    w.u32(s.stts);
                    return;
                }
                3 => {
                    if !s.any_cto {
                        part = 4;
                        continue;
                    }
                    w.full(16 + 8 * u64::from(s.ctts), b"ctts", 0, 0);
                    w.u32(s.ctts);
                    return;
                }
                4 => {
                    if !(q.video() && s.sync < s.n) {
                        part = 5;
                        continue;
                    }
                    w.full(16 + 4 * u64::from(s.sync), b"stss", 0, 0);
                    w.u32(s.sync);
                    return;
                }
                5 => {
                    w.full(16 + 12 * u64::from(s.stsc), b"stsc", 0, 0);
                    w.u32(s.stsc);
                    return;
                }
                6 => {
                    w.full(
                        20 + if s.uniform { 0 } else { 4 * u64::from(s.n) },
                        b"stsz",
                        0,
                        0,
                    );
                    w.u32(if s.uniform { s.first_size } else { 0 });
                    w.u32(s.n);
                    if s.uniform {
                        part = 7;
                        continue;
                    }
                    return;
                }
                7 => {
                    let e = if self.co64 { 8 } else { 4 };
                    if self.co64 {
                        w.full(16 + e * u64::from(s.chunks), b"co64", 0, 0);
                    } else {
                        w.full(16 + e * u64::from(s.chunks), b"stco", 0, 0);
                    }
                    w.u32(s.chunks);
                    return;
                }
                _ => return,
            }
        }
    }

    /// One table entry of parts 2..7, or the move to the next part.
    fn fast_table(&mut self, lo: &[u8], w: &mut Bw<'_>) -> bool {
        if w.room() < ITEM_MAX {
            return false;
        }
        let t = self.tracks[self.gen.t] as usize;
        let st = self.store;
        let mut g = self.gen;
        let part = g.part;
        if part == 7 {
            // stco/co64: the mdat walk; offsets of this track's chunks.
            let base = 28 + self.moov_size + if self.mdat_large { 16 } else { 8 };
            match self.walk(lo, &mut g) {
                Some((tt, x, start)) => {
                    if start && tt == t {
                        let off = base + g.acc;
                        if self.co64 {
                            w.u64(off);
                        } else {
                            w.u32(off as u32);
                        }
                    }
                    g.acc += u64::from(x.size);
                    self.gen = g;
                }
                None => {
                    self.gen = Gen {
                        part: 8,
                        t: g.t,
                        ..Gen::default()
                    };
                }
            }
            return true;
        }
        let next = g.it.next(lo, &st, t as u8);
        let Some((x, dur)) = next else {
            // Flush and move on.
            match part {
                2 | 3 => {
                    if g.run_n > 0 {
                        w.u32(g.run_n);
                        w.u32(g.run_val as u32);
                    }
                }
                5 => {
                    if g.have_c {
                        g.k += 1;
                        if g.cn != g.prev_cn {
                            w.u32(g.k);
                            w.u32(g.cn);
                            w.u32(1);
                        }
                    }
                }
                _ => {}
            }
            self.gen = g;
            self.enter(part + 1, w, t);
            return true;
        };
        match part {
            2 | 3 => {
                // Run-length of durations (stts) or offsets (ctts).
                let v = if part == 2 {
                    u64::from(dur)
                } else {
                    u64::from(x.cto)
                };
                if g.run_n > 0 && v != g.run_val {
                    w.u32(g.run_n);
                    w.u32(g.run_val as u32);
                    g.run_n = 0;
                }
                g.run_val = v;
                g.run_n += 1;
            }
            4 => {
                g.k += 1;
                if x.key {
                    w.u32(g.k);
                }
            }
            5 => {
                let wdw = self.window(t, x.dts);
                if g.have_c && wdw != g.cw {
                    g.k += 1;
                    if g.cn != g.prev_cn {
                        w.u32(g.k);
                        w.u32(g.cn);
                        w.u32(1);
                        g.prev_cn = g.cn;
                    }
                    g.cn = 0;
                }
                g.have_c = true;
                g.cw = wdw;
                g.cn += 1;
            }
            _ => w.u32(x.size),
        }
        self.gen = g;
        true
    }

    // ── shared boxes [mp4 r01 §7] ──

    fn w_ftyp(&self, w: &mut Bw<'_>) {
        // Brands, minor version 0 [mp4 r02 §7.2 D-35].
        w.head(28, b"ftyp");
        if self.p.fragmented {
            w.bytes(b"iso6");
            w.u32(0);
            w.bytes(b"iso6iso5mp42");
        } else {
            w.bytes(b"isom");
            w.u32(0);
            w.bytes(b"isomiso2mp42");
        }
    }

    fn w_mvhd(&self, w: &mut Bw<'_>) {
        // §7.3.
        let dur = self.mvhd_dur();
        let v1 = dur > U32MAX;
        w.full(self.mvhd_size(), b"mvhd", v1 as u8, 0);
        if v1 {
            w.u64(0);
            w.u64(0);
            w.u32(self.mt.get());
            w.u64(dur);
        } else {
            w.u32(0);
            w.u32(0);
            w.u32(self.mt.get());
            w.u32(dur as u32);
        }
        w.u32(0x0001_0000);
        w.u16(0x0100);
        w.zeros(10);
        for m in MATRIX {
            w.u32(m);
        }
        w.zeros(24);
        w.u32(u32::from(self.tracks[self.ntracks - 1]) + 2);
    }

    /// trak … stsd: everything before the sample tables.
    fn w_trak_head(&self, lo: &[u8], w: &mut Bw<'_>, t: usize) {
        let q = &self.ports[t];
        let l = &self.lays[t];
        w.head(l.trak, b"trak");
        // tkhd §7.4.
        let v1 = l.tkhd_dur > U32MAX;
        w.full(if v1 { 104 } else { 92 }, b"tkhd", v1 as u8, 3);
        if v1 {
            w.u64(0);
            w.u64(0);
            w.u32(t as u32 + 1);
            w.u32(0);
            w.u64(l.tkhd_dur);
        } else {
            w.u32(0);
            w.u32(0);
            w.u32(t as u32 + 1);
            w.u32(0);
            w.u32(l.tkhd_dur as u32);
        }
        w.zeros(8);
        w.u16(0);
        w.u16(0);
        w.u16(if q.video() { 0 } else { 0x0100 });
        w.u16(0);
        for m in MATRIX {
            w.u32(m);
        }
        if q.video() {
            w.u32(q.width << 16);
            w.u32(q.height << 16);
        } else {
            w.u32(0);
            w.u32(0);
        }
        // edts §7.5.
        if l.ne > 0 {
            let ev1 = self.elst_v1(l);
            let n = u64::from(l.ne);
            let elst = 16 + n * if ev1 { 20 } else { 12 };
            w.head(8 + elst, b"edts");
            w.full(elst, b"elst", ev1 as u8, 0);
            w.u32(l.ne as u32);
            let mut i = 0;
            while i < l.ne as usize {
                let (d, m) = l.edits[i];
                if ev1 {
                    w.u64(d);
                    w.u64(m as u64);
                } else {
                    w.u32(d as u32);
                    w.u32(m as i32 as u32);
                }
                w.u16(1);
                w.u16(0);
                i += 1;
            }
        }
        // mdia §7.6.
        w.head(l.mdia, b"mdia");
        let mv1 = l.mdhd_dur > U32MAX;
        w.full(if mv1 { 44 } else { 32 }, b"mdhd", mv1 as u8, 0);
        if mv1 {
            w.u64(0);
            w.u64(0);
            w.u32(q.clock.get());
            w.u64(l.mdhd_dur);
        } else {
            w.u32(0);
            w.u32(0);
            w.u32(q.clock.get());
            w.u32(l.mdhd_dur as u32);
        }
        let lang = self.p.language;
        w.u16(
            (u16::from(lang[0] - 0x60) << 10)
                | (u16::from(lang[1] - 0x60) << 5)
                | u16::from(lang[2] - 0x60),
        );
        w.u16(0);
        // An empty handler name [mp4 r02 §7.6 D-36].
        w.full(HDLR_SIZE, b"hdlr", 0, 0);
        w.u32(0);
        if q.video() {
            w.bytes(b"vide");
        } else {
            w.bytes(b"soun");
        }
        w.zeros(13);
        // minf §7.7.
        w.head(l.minf, b"minf");
        if q.video() {
            w.full(20, b"vmhd", 0, 1);
            w.zeros(8);
        } else {
            w.full(16, b"smhd", 0, 0);
            w.zeros(4);
        }
        w.head(36, b"dinf");
        w.full(28, b"dref", 0, 0);
        w.u32(1);
        w.full(12, b"url ", 0, 1);
        w.head(l.stbl, b"stbl");
        w.full(16 + l.entry, b"stsd", 0, 0);
        w.u32(1);
        self.w_entry(lo, w, t);
    }

    /// The sample entry [mp4 r01 §7.8].
    fn w_entry(&self, lo: &[u8], w: &mut Bw<'_>, t: usize) {
        let q = &self.ports[t];
        let l = &self.lays[t];
        let cfg_at = self.cfg_at(t);
        let cfg = &lo[cfg_at..cfg_at + q.cfg_len as usize];
        if q.video() {
            // Four-character codes as integers: a `match` returning byte-string
            // references would be a table of pointers a PIC module cannot hold.
            let ty = match q.codec {
                CODEC_H264 => u32::from_be_bytes(*b"avc1"),
                CODEC_VP8 => u32::from_be_bytes(*b"vp08"),
                _ if q.hev1 => u32::from_be_bytes(*b"hev1"),
                _ => u32::from_be_bytes(*b"hvc1"),
            };
            w.u32(l.entry as u32);
            w.u32(ty);
            w.zeros(6);
            w.u16(1);
            w.u16(0);
            w.u16(0);
            w.zeros(12);
            w.u16(q.width as u16);
            w.u16(q.height as u16);
            w.u32(0x0048_0000);
            w.u32(0x0048_0000);
            w.u32(0);
            w.u16(1);
            w.zeros(32);
            w.u16(0x0018);
            w.u16(0xFFFF);
            let (pr, tr, mx, fr) = self.p.colour_values();
            match q.codec {
                CODEC_VP8 => {
                    // vpcC §3.6.
                    w.full(20, b"vpcC", 1, 0);
                    w.u8(0);
                    w.u8(0);
                    // chromaSubsampling 1 [mp4 r02 §3.6 D-21].
                    w.u8((8 << 4) | (1 << 1) | fr);
                    w.u8(pr);
                    w.u8(tr);
                    w.u8(mx);
                    w.u16(0);
                }
                CODEC_H264 => {
                    w.head(8 + cfg.len() as u64, b"avcC");
                    w.bytes(cfg);
                }
                _ => {
                    w.head(8 + cfg.len() as u64, b"hvcC");
                    w.bytes(cfg);
                }
            }
            if self.p.colour_set() {
                // colr nclx §3.9 D-23.
                w.head(19, b"colr");
                w.bytes(b"nclx");
                w.u16(u16::from(pr));
                w.u16(u16::from(tr));
                w.u16(u16::from(mx));
                w.u8(fr << 7);
            }
            return;
        }
        let opus = q.codec == CODEC_OPUS;
        if opus {
            w.head(l.entry, b"Opus");
        } else {
            w.head(l.entry, b"mp4a");
        }
        w.zeros(6);
        w.u16(1);
        w.zeros(8);
        let ch = if opus {
            u16::from(q.opus.streams) + u16::from(q.opus.coupled)
        } else {
            u16::from(q.channels)
        };
        w.u16(ch);
        w.u16(16);
        w.u16(0);
        w.u16(0);
        // D-25: a rate above 65535 does not fit 16.16.
        w.u32(if q.rate > 0xFFFF { 0 } else { q.rate << 16 });
        if opus {
            let o = q.opus;
            let extra = if o.family != 0 {
                2 + o.channels as u64
            } else {
                0
            };
            w.head(8 + 11 + extra, b"dOps");
            w.u8(0);
            w.u8(o.channels);
            w.u16(o.pre_skip);
            w.u32(o.in_rate);
            w.u16(o.gain);
            w.u8(o.family);
            if o.family != 0 {
                w.u8(o.streams);
                w.u8(o.coupled);
                w.bytes(&cfg[21..21 + o.channels as usize]);
            }
            return;
        }
        // esds §7.9.
        let (es, dcd, dsi) = self.esds_parts(t);
        w.full(self.esds_size(t), b"esds", 0, 0);
        w.u8(3);
        w.desc_len(es);
        w.u16(0);
        w.u8(0);
        w.u8(4);
        w.desc_len(dcd);
        let oti = if q.codec == CODEC_AAC {
            0x40
        } else if matches!(q.mp3, Some((3, _))) {
            0x6B
        } else {
            0x69
        };
        w.u8(oti);
        w.u8(0x15);
        w.u24(0);
        w.u32(0);
        w.u32(0);
        if dsi > 0 {
            w.u8(5);
            let a = self.asc_len(t);
            w.desc_len(a);
            match q.adts {
                Some((profile, sfi, ch)) => {
                    let v = (u16::from(profile + 1) << 11)
                        | (u16::from(sfi) << 7)
                        | (u16::from(ch) << 3);
                    w.u16(v);
                }
                None => w.bytes(cfg),
            }
        }
        w.u8(6);
        w.u8(1);
        w.u8(2);
    }

    // ── fragmented [mp4 r01 §9] ──

    fn init(&mut self, mem: &mut [u8]) -> Step {
        self.out_begin();
        let Some((lo, hi)) = mem.split_at_mut_checked(self.out_at) else {
            return Step::Done;
        };
        let mut w = Bw {
            b: &mut hi[..OUT_CAP],
            pos: 0,
        };
        loop {
            match self.gen.part {
                0 => {
                    self.w_ftyp(&mut w);
                    w.head(self.moov_size, b"moov");
                    self.w_mvhd(&mut w);
                    self.gen.part = 1;
                }
                1 => {
                    let t = self.tracks[self.gen.t] as usize;
                    if w.room() < 1024 + self.ports[t].cfg_len as usize {
                        break;
                    }
                    self.w_trak_head(lo, &mut w, t);
                    w.full(16, b"stts", 0, 0);
                    w.u32(0);
                    w.full(16, b"stsc", 0, 0);
                    w.u32(0);
                    w.full(20, b"stsz", 0, 0);
                    w.u32(0);
                    w.u32(0);
                    w.full(16, b"stco", 0, 0);
                    w.u32(0);
                    if self.ports[t].codec == CODEC_OPUS {
                        w_roll(&mut w, None);
                    }
                    self.gen.t += 1;
                    if self.gen.t == self.ntracks {
                        self.gen.part = 2;
                    }
                }
                _ => {
                    w.head(8 + 32 * self.ntracks as u64, b"mvex");
                    let mut j = 0;
                    while j < self.ntracks {
                        w.full(32, b"trex", 0, 0);
                        w.u32(u32::from(self.tracks[j]) + 1);
                        w.u32(1);
                        w.zeros(12);
                        j += 1;
                    }
                    self.phase = Phase::Merge;
                    self.store.n = 0;
                    self.store.data = 0;
                    self.frag = Frag::default();
                    break;
                }
            }
        }
        let n = w.pos;
        self.out_end(n)
    }

    /// One merge step (§6.2, §9.3).
    fn merge(&mut self, mem: &mut [u8]) -> Step {
        // A refusal takes effect once its port's queued samples are placed.
        let mut j = 0;
        while j < self.ntracks {
            let t = self.tracks[j] as usize;
            if self.ports[t].refused && self.ports[t].q_count == 0 {
                self.halt(Refusal::Track(t as u8));
                return Step::Done;
            }
            j += 1;
        }
        // Wait for a head from every unfinished track.
        let mut best: Option<(usize, i64)> = None;
        let mut j = 0;
        while j < self.ntracks {
            let t = self.tracks[j] as usize;
            match self.queue_head(mem, t) {
                Some((_, ms, _, _, _)) => {
                    if best.is_none_or(|(_, bm)| ms < bm) {
                        best = Some((t, ms));
                    }
                }
                None => {
                    if self.ports[t].st != St::Done {
                        return Step::Idle;
                    }
                }
            }
            j += 1;
        }
        let Some((t, ms)) = best else {
            // Every track finished: the open fragment is complete.
            if self.store.n > 0 {
                self.close_fragment(mem, None);
                return self.frag_out(mem);
            }
            self.gen = Gen::default();
            self.phase = Phase::Mfra;
            return Step::Progress;
        };
        let (dts, _, size, cto, key) = self.queue_head(mem, t).unwrap_or_default();
        if self.store.n > 0 {
            // The cut track: lowest-port video track with samples, else the
            // lowest-port track with samples.
            let mut cut = None;
            let mut j = 0;
            while j < self.ntracks {
                let u = self.tracks[j] as usize;
                if self.ports[u].q_count > 0 && self.ports[u].video() {
                    cut = Some(u);
                    break;
                }
                j += 1;
            }
            if cut.is_none() {
                let mut j = 0;
                while j < self.ntracks {
                    let u = self.tracks[j] as usize;
                    if self.ports[u].q_count > 0 {
                        cut = Some(u);
                        break;
                    }
                    j += 1;
                }
            }
            let span = ms - self.frag.start_ms;
            // Audio samples are stored as sync (D-4), so `key` covers both.
            if (cut == Some(t) && key && span >= i64::from(self.p.fragment_ms))
                || span >= i64::from(self.p.fragment_max_ms)
                || self.frag.cost + u64::from(size) + REC as u64 > u64::from(self.p.fragment_bytes)
            {
                self.close_fragment(mem, Some(t));
                return self.frag_out(mem);
            }
        }
        // Place S.
        if self.store.n == 0 {
            self.frag.start_ms = ms;
        }
        let at = self.store.base + self.store.data as usize;
        let base = self.queue_at(t);
        let cap = self.queue_cap() as usize;
        let mut src = Ring {
            at: base + ring_wrap(self.ports[t].q_head + QREC as u32, cap as u32) as usize,
            pos: 0,
            ring_base: base,
            ring_cap: cap,
        };
        let mut i = 0;
        while i < size as usize {
            let n = (size as usize - i).min(src.span());
            copy_apart(mem, src.at, at + i, n);
            src.advance(n);
            i += n;
        }
        let mut st = self.store;
        st.push(mem, dts, size, t as u8, key, cto);
        self.store = st;
        self.frag.cost += u64::from(size) + REC as u64;
        self.frag.count[t] += 1;
        self.frag.bytes[t] += u64::from(size);
        let p = &mut self.ports[t];
        p.q_head = (src.at - base) as u32;
        p.q_used -= QREC as u32 + size;
        p.q_count -= 1;
        Step::Progress
    }

    /// Close the open fragment; `s_track` is the track of the sample that
    /// closed it (its head is the next decode time for that track).
    fn close_fragment(&mut self, mem: &[u8], _s_track: Option<usize>) {
        let mut j = 0;
        while j < self.ntracks {
            let t = self.tracks[j] as usize;
            self.frag.next[t] = self.queue_head(mem, t).map(|h| h.0);
            j += 1;
        }
        self.seq += 1;
        self.phase = Phase::Frag;
        self.gen = Gen::default();
    }

    fn traf_flags(&self, mem: &[u8], t: usize) -> (u32, u8, bool) {
        // (trun flags, flags mode 0 none / 1 first / 2 all, any cto).
        let st = self.store;
        let mut c = Cur::default();
        let video = self.ports[t].video();
        let def = if video { FLAGS_NON_SYNC } else { FLAGS_SYNC };
        let (mut first_diff, mut later_diff, mut any_cto, mut i) = (false, false, false, 0);
        while let Some(x) = c.next(mem, &st, t as u8) {
            let f = if !video || x.key {
                FLAGS_SYNC
            } else {
                FLAGS_NON_SYNC
            };
            if f != def {
                if i == 0 {
                    first_diff = true;
                } else {
                    later_diff = true;
                }
            }
            any_cto |= x.cto != 0;
            i += 1;
        }
        let mode = if later_diff {
            2
        } else if first_diff {
            1
        } else {
            0
        };
        let mut fl = TRUN_DATA_OFFSET | TRUN_DURATION | TRUN_SIZE;
        if any_cto {
            fl |= TRUN_CTO;
        }
        fl |= match mode {
            1 => TRUN_FIRST_FLAGS,
            2 => TRUN_FLAGS,
            _ => 0,
        };
        (fl, mode, any_cto)
    }

    fn traf_size(&self, mem: &[u8], t: usize) -> u64 {
        let (_, mode, cto) = self.traf_flags(mem, t);
        let n = u64::from(self.frag.count[t]);
        let per = 8 + if mode == 2 { 4 } else { 0 } + if cto { 4 } else { 0 };
        let trun = 12 + 8 + if mode == 1 { 4 } else { 0 } + n * per;
        8 + 20
            + 20
            + trun
            + if self.ports[t].codec == CODEC_OPUS {
                28
            } else {
                0
            }
    }

    fn frag_out(&mut self, mem: &mut [u8]) -> Step {
        self.out_begin();
        let Some((lo, hi)) = mem.split_at_mut_checked(self.out_at) else {
            return Step::Done;
        };
        let mut w = Bw {
            b: &mut hi[..OUT_CAP],
            pos: 0,
        };
        loop {
            match self.gen.part {
                0 => {
                    // moof head, mfhd; mfra entries.
                    let mut size = 8 + 16;
                    let mut j = 0;
                    while j < self.ntracks {
                        let t = self.tracks[j] as usize;
                        if self.frag.count[t] > 0 {
                            size += self.traf_size(lo, t);
                        }
                        j += 1;
                    }
                    self.gen.moof_size = size;
                    let moof_pos = self.file_pos;
                    self.record_tfra(lo, moof_pos);
                    w.head(size, b"moof");
                    w.full(16, b"mfhd", 0, 0);
                    w.u32(self.seq);
                    self.gen.part = 1;
                    self.gen.t = 0;
                    self.gen.data_off = size + 8;
                }
                1 => {
                    // Next traf head.
                    while self.gen.t < self.ntracks
                        && self.frag.count[self.tracks[self.gen.t] as usize] == 0
                    {
                        self.gen.t += 1;
                    }
                    if self.gen.t == self.ntracks {
                        let total: u64 = self.frag.bytes.iter().sum();
                        if w.room() < ITEM_MAX {
                            break;
                        }
                        w.head(8 + total, b"mdat");
                        self.gen.part = 3;
                        self.gen.t = 0;
                        self.gen.it = TrackIter::default();
                        break;
                    }
                    if w.room() < 128 {
                        break;
                    }
                    let t = self.tracks[self.gen.t] as usize;
                    let (fl, mode, _) = self.traf_flags(lo, t);
                    w.head(self.traf_size(lo, t), b"traf");
                    w.full(20, b"tfhd", 0, TFHD_FLAGS);
                    w.u32(t as u32 + 1);
                    w.u32(if self.ports[t].video() {
                        FLAGS_NON_SYNC
                    } else {
                        FLAGS_SYNC
                    });
                    let mut c = Cur::default();
                    let first = c.next(lo, &self.store, t as u8).unwrap_or_default();
                    w.full(20, b"tfdt", 1, 0);
                    w.u64((first.dts - self.bmin[t]) as u64);
                    let trun = self.traf_size(lo, t)
                        - 8
                        - 40
                        - if self.ports[t].codec == CODEC_OPUS {
                            28
                        } else {
                            0
                        };
                    w.full(trun, b"trun", 0, fl);
                    w.u32(self.frag.count[t]);
                    w.u32(self.gen.data_off as u32);
                    if mode == 1 {
                        w.u32(FLAGS_SYNC);
                    }
                    self.gen.data_off += self.frag.bytes[t];
                    self.gen.flags_mode[t] = mode;
                    self.gen.run_val = u64::from(fl);
                    let tail = self.frag.next[t];
                    self.gen.it = TrackIter::new(tail, self.last_dur(t));
                    self.gen.part = 2;
                }
                2 => {
                    // trun entries.
                    if w.room() < ITEM_MAX {
                        break;
                    }
                    let t = self.tracks[self.gen.t] as usize;
                    let st = self.store;
                    let fl = self.gen.run_val as u32;
                    match self.gen.it.next(lo, &st, t as u8) {
                        Some((x, dur)) => {
                            w.u32(dur);
                            w.u32(x.size);
                            if fl & TRUN_FLAGS != 0 {
                                let video = self.ports[t].video();
                                w.u32(if !video || x.key {
                                    FLAGS_SYNC
                                } else {
                                    FLAGS_NON_SYNC
                                });
                            }
                            if fl & TRUN_CTO != 0 {
                                w.u32(x.cto);
                            }
                        }
                        None => {
                            if self.ports[t].codec == CODEC_OPUS {
                                w_roll_sbgp(&mut w, self.frag.count[t]);
                            }
                            self.gen.t += 1;
                            self.gen.part = 1;
                        }
                    }
                }
                _ => break,
            }
        }
        let n = w.pos;
        if self.gen.part == 3 && n == 0 {
            // mdat payload: traf order, then decode order.
            loop {
                if self.gen.t == self.ntracks {
                    // Fragment written.
                    self.store.n = 0;
                    self.store.data = 0;
                    self.frag = Frag::default();
                    self.phase = Phase::Merge;
                    self.gen = Gen::default();
                    return Step::Progress;
                }
                let t = self.tracks[self.gen.t] as usize;
                let st = self.store;
                match self.gen.it.cur.next(mem, &st, t as u8) {
                    Some(x) => {
                        self.out_seg(st.base + x.data as usize, x.size as usize);
                        if x.size > 0 {
                            return Step::Drain;
                        }
                    }
                    None => {
                        self.gen.t += 1;
                        self.gen.it = TrackIter::default();
                    }
                }
            }
        }
        self.out_end(n)
    }

    /// `tfra` entries for this fragment (§9.6).
    fn record_tfra(&mut self, mem: &mut [u8], moof_pos: u64) {
        let mut traf = 0u8;
        let mut j = 0;
        while j < self.ntracks {
            let t = self.tracks[j] as usize;
            if self.frag.count[t] > 0 {
                traf += 1;
                let mut c = Cur::default();
                let st = self.store;
                if let Some(x) = c.next(mem, &st, t as u8) {
                    let sync = !self.ports[t].video() || x.key;
                    if sync && self.mfra_n[t] < self.p.mfra_entries {
                        let slot = self.ports[t].slot as usize;
                        let at = self.mfra_at
                            + (slot * self.p.mfra_entries as usize + self.mfra_n[t] as usize)
                                * MFRA_ENTRY;
                        let time = (x.dts - self.bmin[t] + i64::from(x.cto)) as u64;
                        mem[at..at + 8].copy_from_slice(&time.to_le_bytes());
                        mem[at + 8..at + 16].copy_from_slice(&moof_pos.to_le_bytes());
                        mem[at + 16] = traf;
                        self.mfra_n[t] += 1;
                    }
                }
            }
            j += 1;
        }
    }

    fn mfra_out(&mut self, mem: &mut [u8]) -> Step {
        if self.p.mfra_entries == 0 {
            self.phase = Phase::Done;
            return Step::Done;
        }
        self.out_begin();
        let Some((lo, hi)) = mem.split_at_mut_checked(self.out_at) else {
            return Step::Done;
        };
        let lo = &*lo;
        let mut w = Bw {
            b: &mut hi[..OUT_CAP],
            pos: 0,
        };
        let tfra = |n: u32| 24 + 19 * u64::from(n);
        loop {
            if w.room() < ITEM_MAX {
                break;
            }
            match self.gen.part {
                0 => {
                    let mut size = 8 + 16;
                    let mut j = 0;
                    while j < self.ntracks {
                        size += tfra(self.mfra_n[self.tracks[j] as usize]);
                        j += 1;
                    }
                    self.gen.acc = size;
                    w.head(size, b"mfra");
                    self.gen.part = 1;
                    self.gen.t = 0;
                    self.gen.k = 0;
                }
                1 => {
                    if self.gen.t == self.ntracks {
                        w.full(16, b"mfro", 0, 0);
                        w.u32(self.gen.acc as u32);
                        self.phase = Phase::Done;
                        break;
                    }
                    let t = self.tracks[self.gen.t] as usize;
                    if self.gen.k == 0 {
                        w.full(tfra(self.mfra_n[t]), b"tfra", 1, 0);
                        w.u32(t as u32 + 1);
                        w.u32(0);
                        w.u32(self.mfra_n[t]);
                    }
                    if self.gen.k < self.mfra_n[t] {
                        let slot = self.ports[t].slot as usize;
                        let at = self.mfra_at
                            + (slot * self.p.mfra_entries as usize + self.gen.k as usize)
                                * MFRA_ENTRY;
                        w.bytes(&le_to_be8(&lo[at..at + 8]));
                        w.bytes(&le_to_be8(&lo[at + 8..at + 16]));
                        w.u8(lo[at + 16]);
                        w.u8(1);
                        w.u8(1);
                        self.gen.k += 1;
                    }
                    if self.gen.k >= self.mfra_n[t] {
                        self.gen.t += 1;
                        self.gen.k = 0;
                    }
                }
                _ => break,
            }
        }
        let n = w.pos;
        self.out_end(n)
    }
}

fn le_to_be8(b: &[u8]) -> [u8; 8] {
    let mut v = [0u8; 8];
    v.copy_from_slice(b);
    u64::from_le_bytes(v).to_be_bytes()
}

fn nz_or1(v: u32) -> NonZeroU32 {
    NonZeroU32::new(v).unwrap_or(nz(1))
}

fn ring_wrap(x: u32, cap: u32) -> u32 {
    if x >= cap {
        x - cap
    } else {
        x
    }
}

/// A writer into a store (linear, `ring_cap` 0) or a ring.
struct Ring {
    at: usize,
    pos: usize,
    ring_base: usize,
    ring_cap: usize,
}

impl Ring {
    fn cur(&self) -> usize {
        self.at
    }
    /// Bytes before the ring wraps (or all, for a store).
    fn span(&self) -> usize {
        if self.ring_cap == 0 {
            usize::MAX
        } else {
            self.ring_base + self.ring_cap - self.at
        }
    }
    fn advance(&mut self, n: usize) {
        self.pos += n;
        self.at += n;
        if self.ring_cap != 0 && self.at >= self.ring_base + self.ring_cap {
            self.at -= self.ring_cap;
        }
    }
    fn put(&mut self, mem: &mut [u8], d: &[u8]) {
        let mut i = 0;
        while i < d.len() {
            let n = (d.len() - i).min(self.span());
            mem[self.at..self.at + n].copy_from_slice(&d[i..i + n]);
            self.advance(n);
            i += n;
        }
    }
    /// Copy `n` bytes from `src` in `mem` (a region apart from the target).
    fn copy(&mut self, mem: &mut [u8], src: usize, n: usize) {
        let mut i = 0;
        while i < n {
            let k = (n - i).min(self.span());
            copy_apart(mem, src + i, self.at, k);
            self.advance(k);
            i += k;
        }
    }
}

/// Copy `n` bytes between two regions of `mem` that do not overlap, without
/// `copy_within` (whose panic message would be a table of string references
/// a PIC module cannot hold).
fn copy_apart(mem: &mut [u8], src: usize, dst: usize, n: usize) {
    if n == 0 {
        return;
    }
    if src < dst {
        if let Some((a, b)) = mem.split_at_mut_checked(dst) {
            b[..n].copy_from_slice(&a[src..src + n]);
        }
    } else if let Some((a, b)) = mem.split_at_mut_checked(src) {
        a[dst..dst + n].copy_from_slice(&b[..n]);
    }
}

/// Read `out.len()` bytes of a ring from offset `at`.
fn ring_read(mem: &[u8], base: usize, cap: usize, at: usize, out: &mut [u8]) {
    let first = out.len().min(cap - at);
    out[..first].copy_from_slice(&mem[base + at..base + at + first]);
    let rest = out.len() - first;
    out[first..].copy_from_slice(&mem[base..base + rest]);
}

/// `roll` sample group description, and (faststart) the mapping of all
/// samples [mp4 r01 §7.10].
fn w_roll(w: &mut Bw<'_>, n: Option<u32>) {
    w.full(26, b"sgpd", 1, 0);
    w.bytes(b"roll");
    w.u32(2);
    w.u32(1);
    w.u16(ROLL_DISTANCE as u16);
    if let Some(n) = n {
        w_roll_sbgp(w, n);
    }
}

fn w_roll_sbgp(w: &mut Bw<'_>, n: u32) {
    w.full(28, b"sbgp", 0, 0);
    w.bytes(b"roll");
    w.u32(1);
    w.u32(n);
    w.u32(1);
}

/// The sample entry type of a verbatim hvcC: `Some(false)` for `hvc1` when
/// each of VPS, SPS and PPS has an array holding at least one NAL unit and
/// every array of those types has array_completeness 1, `Some(true)` for
/// `hev1` otherwise; other arrays do not count. `None` when the record ends
/// inside its own structure (refuse) [mp4 r02 §3.2 D-13, §4.4 D-26].
fn hvcc_hev1(cfg: &[u8]) -> Option<bool> {
    let arrays = *cfg.get(22)?;
    let mut present = [false; 3];
    let mut complete = [true; 3];
    let mut p = 23usize;
    let mut a = 0;
    while a < arrays {
        let ty = *cfg.get(p)?;
        let c = cfg.get(p + 1..p + 3)?;
        let count = u16::from_be_bytes([c[0], c[1]]);
        p += 3;
        let mut i = 0;
        while i < count {
            let l = cfg.get(p..p + 2)?;
            p += 2 + u16::from_be_bytes([l[0], l[1]]) as usize;
            cfg.get(..p)?;
            i += 1;
        }
        let t = ty & 0x3F;
        if (32..=34).contains(&t) {
            let k = (t - 32) as usize;
            if count > 0 {
                present[k] = true;
            }
            if ty & 0x80 == 0 {
                complete[k] = false;
            }
        }
        a += 1;
    }
    Some(!(present.iter().all(|&x| x) && complete.iter().all(|&x| x)))
}

/// Whether the record (avcC or hvcC) holds a parameter set equal to `nal`.
fn record_has(cfg: &[u8], h265: bool, nal: &[u8]) -> bool {
    let mut p;
    let mut groups: u32;
    if h265 {
        groups = u32::from(*cfg.get(22).unwrap_or(&0));
        p = 23;
    } else {
        groups = 2;
        p = 5;
    }
    let mut g = 0;
    while g < groups {
        let count = if h265 {
            let Some(c) = cfg.get(p + 1..p + 3) else {
                return false;
            };
            p += 3;
            u32::from(u16::from_be_bytes([c[0], c[1]]))
        } else {
            let Some(&c) = cfg.get(p) else {
                return false;
            };
            p += 1;
            u32::from(if g == 0 { c & 0x1F } else { c })
        };
        let mut i = 0;
        while i < count {
            let Some(l) = cfg.get(p..p + 2) else {
                return false;
            };
            let l = u16::from_be_bytes([l[0], l[1]]) as usize;
            p += 2;
            if cfg.get(p..p + l) == Some(nal) {
                return true;
            }
            p += l;
            i += 1;
        }
        g += 1;
        if !h265 && g == 2 {
            groups = 2;
        }
    }
    false
}

fn nal_type(b0: u8, h265: bool) -> u8 {
    if h265 {
        (b0 >> 1) & 0x3F
    } else {
        b0 & 0x1F
    }
}

/// NAL units of an Annex B payload [mp4 r01 §3.1 step 1]: (offset, length)
/// with trailing zeros removed, empty units skipped; `Err` when a byte before
/// the first start code is not zero.
struct NalIter {
    i: usize,
    len: usize,
    started: bool,
    start: usize,
}

impl NalIter {
    fn new(len: usize) -> Self {
        NalIter {
            i: 0,
            len,
            started: false,
            start: 0,
        }
    }

    /// The index of the next `00 00 01` at or after `from`.
    fn find(d: &[u8], from: usize) -> Option<usize> {
        let mut j = from;
        while j + 2 < d.len() {
            if d[j + 2] > 1 {
                j += 3;
            } else if d[j] == 0 && d[j + 1] == 0 && d[j + 2] == 1 {
                return Some(j);
            } else {
                j += 1;
            }
        }
        None
    }

    fn next(&mut self, d: &[u8]) -> Option<Result<(usize, usize), ()>> {
        let d = &d[..self.len];
        loop {
            if !self.started {
                let sc = Self::find(d, 0);
                let end = sc.unwrap_or(d.len());
                if d[..end].iter().any(|&b| b != 0) {
                    self.i = d.len();
                    self.started = true;
                    return Some(Err(()));
                }
                self.started = true;
                match sc {
                    Some(j) => {
                        self.start = j + 3;
                        self.i = j + 3;
                    }
                    None => {
                        self.i = d.len();
                        return None;
                    }
                }
            }
            if self.start > d.len() || self.i > d.len() {
                return None;
            }
            let sc = Self::find(d, self.i);
            let end = sc.unwrap_or(d.len());
            let s = self.start;
            let mut e = end;
            while e > s && d[e - 1] == 0 {
                e -= 1;
            }
            match sc {
                Some(j) => {
                    self.start = j + 3;
                    self.i = j + 3;
                }
                None => {
                    self.start = d.len() + 1;
                    self.i = d.len() + 1;
                }
            }
            if e > s {
                return Some(Ok((s, e - s)));
            }
            sc?;
        }
    }
}

/// AudioSpecificConfig: (core rate, frame length) [mp4 r02 §3.3]. `None`
/// refuses: index 13 or 14, too short, or an explicit rate of 0 in the core
/// or the extension position (D-62).
fn asc(cfg: &[u8]) -> Option<(u32, u32)> {
    let mut r = mk::Bits::new(cfg, false);
    let mut aot = r.u(5)?;
    if aot == 31 {
        aot = 32 + r.u(6)?;
    }
    let rate = rate_idx(&mut r)?;
    r.u(4)?;
    if aot == 5 || aot == 29 {
        if rate_idx(&mut r)? == 0 {
            return None;
        }
        aot = r.u(5)?;
        if aot == 31 {
            aot = 32 + r.u(6)?;
        }
    }
    let f = if matches!(aot, 1..=4 | 6 | 7 | 17 | 19..=23) && r.u(1)? == 1 {
        960
    } else {
        1024
    };
    if rate == 0 {
        return None;
    }
    Some((rate, f))
}

fn rate_idx(r: &mut mk::Bits<'_>) -> Option<u32> {
    let i = r.u(4)?;
    if i == 15 {
        r.u(24)
    } else if (i as usize) < mk::AAC_RATES.len() {
        Some(mk::AAC_RATES[i as usize])
    } else {
        None
    }
}

/// The OpusHead (or the RTP form) [mp4 r01 §3.5]. `None` refuses.
fn opus_head(cfg: &[u8], channels: u8) -> Option<Opus> {
    if cfg.is_empty() {
        if !(1..=2).contains(&channels) {
            return None;
        }
        return Some(Opus {
            channels,
            pre_skip: 0,
            in_rate: 48_000,
            gain: 0,
            family: 0,
            streams: 1,
            coupled: channels - 1,
        });
    }
    if cfg.len() < 19 {
        return None;
    }
    let c = cfg[9];
    let mut o = Opus {
        channels: c,
        pre_skip: u16::from_le_bytes([cfg[10], cfg[11]]),
        in_rate: u32::from_le_bytes([cfg[12], cfg[13], cfg[14], cfg[15]]),
        gain: u16::from_le_bytes([cfg[16], cfg[17]]),
        family: cfg[18],
        streams: 1,
        coupled: 0,
    };
    if o.family == 0 {
        if !(1..=2).contains(&c) {
            return None;
        }
        o.coupled = c - 1;
    } else {
        if cfg.len() < 21 + c as usize {
            return None;
        }
        o.streams = cfg[19];
        o.coupled = cfg[20];
    }
    Some(o)
}

/// An Opus packet's samples at 48 kHz from its TOC [mp4 r01 §3.5].
fn toc_samples(toc: u8, byte1: Option<u8>) -> u32 {
    let c = toc >> 3;
    let per: u32 = if c < 12 {
        [480, 960, 1920, 2880][(c & 3) as usize]
    } else if c < 16 {
        [480, 960][(c & 1) as usize]
    } else {
        [120, 240, 480, 960][(c & 3) as usize]
    };
    let count = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => byte1.map_or(0, |b| u32::from(b & 0x3F)),
    };
    per * count
}
