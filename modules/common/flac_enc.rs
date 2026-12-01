//! `flac_enc` — FLAC encoder core.
//!
//! Implements the released specification
//! `.context/clean_room/flac_enc/spec/flac_enc_r01_released.md` (cited as
//! `[spec r01 §x.y]`) over RFC 9639 (cited as `[RFC 9639 §x]`), with the
//! STREAMINFO checksum from RFC 1321.
//!
//! The native FLAC stream (`fLaC`, STREAMINFO, VORBIS_COMMENT, optional
//! PADDING, then fixed-block-size frames) from 1–8 channels of 8-, 12-,
//! 16-, 20- or 24-bit integer PCM at any rate of the FLAC rate set
//! [spec r01 §1.1]: constant, verbatim, fixed and LPC subframes, wasted
//! bits, all four stereo assignments, partitioned Rice coding with 4- and
//! 5-bit parameters and escaped partitions, exact STREAMINFO (with MD5) by
//! holding the output, or the spill form. Every stream is in the
//! streamable subset [spec r01 §4.9].
//!
//! Two ways in: [`Mode::Samples`] takes interleaved samples of the
//! configured depth (the core vectors, §15.2); [`Mode::Module`] takes
//! `encode_audio`'s input model, s16 stereo audio bytes and format records
//! in one ordered sequence, with its status codes [spec r01 §2.2, §2.7].
//! Either way the bytes and the status list are a pure function of the
//! parameters and the input, never of record splits, of how units group
//! into steps, or of drain speed [spec r01 §1.4]. Work advances by the
//! bounded units of [spec r01 §12]; [`FlacEncoder::step`] runs one.
//!
//! `no_std`, no allocation (the caller provides the buffers [`Params::sizes`]
//! names, [spec r01 §13]), no `unsafe`, integer arithmetic only, and no
//! 64-bit division or remainder [spec r01 §5.1, D-46]: the one division by
//! a variable is `tdiv` on 32-bit digits (§5.3); the last block is sized by
//! counting the samples taken into it (release condition C-2).
//!
//! # Provenance (rfc_encode §3.3)
//!
//! | Part | Source | Licence / lineage |
//! |---|---|---|
//! | Decision layer: block size, stereo assignment, subframe choice, LPC analysis, Rice search, metadata, hold policy, input model (all files) | Released spec r01 (clean room, Team A → gatekeeper → Team B) | Spectra, Apache-2.0 |
//! | Stream syntax, CRCs, coded numbers (`bits.rs`, the writers here) | RFC 9639, read directly | Spectra, Apache-2.0 |
//! | MD5 (`md5.rs`) | RFC 1321, read directly (its `T` table) | Spectra, Apache-2.0 |
//!
//! No FLAC encoder's or decoder's source was read (Team B attestation,
//! `.context/clean_room/flac_enc/roster.md`).

#[path = "flac_enc/bits.rs"]
pub mod bits;
#[path = "flac_enc/lpc.rs"]
pub mod lpc;
#[path = "flac_enc/md5.rs"]
pub mod md5;
#[path = "flac_enc/rice.rs"]
pub mod rice;

use bits::{block_code, coded_number, crc16_update, crc8, depth_code, rate_code, BitWriter, Tail};
use lpc::{Coefs, Quantised, Window, MAX_ORDER};
use md5::Md5;
use rice::{Choice, Rules, Table, ESCAPED, MAX_PARTS};

/// The stream marker `fLaC` [spec r01 §3.1; RFC 9639 §6].
pub const MARKER: [u8; 4] = *b"fLaC";
/// The vendor string of the VORBIS_COMMENT block [spec r01 §3.3, D-9].
pub const VENDOR: [u8; 9] = *b"Spectra01";
/// STREAMINFO data bytes [spec r01 §3.1; RFC 9639 §8.2].
const STREAMINFO_LEN: usize = 34;
/// VORBIS_COMMENT data bytes: vendor length, vendor, field count [spec r01
/// §3.3].
const VORBIS_LEN: usize = 4 + VENDOR.len() + 4;
/// Metadata block types [RFC 9639 §8.1, Table 2].
const TYPE_STREAMINFO: u8 = 0;
const TYPE_PADDING: u8 = 1;
const TYPE_VORBIS_COMMENT: u8 = 4;
/// The last-metadata-block flag [RFC 9639 §8.1].
const LAST_BLOCK: u8 = 0x80;
/// The metadata section without PADDING: 4 + 38 + 21 [spec r01 §3.1].
pub const META_LEN: u32 = 63;
/// A block header [RFC 9639 §8.1].
const BLOCK_HEADER_LEN: u32 = 4;
/// The largest metadata prefix this core writes from its own buffer: the
/// section and a PADDING block header (the padding bytes stream as zeros).
const META_MAX: usize = META_LEN as usize + BLOCK_HEADER_LEN as usize;

/// The largest `flac_padding` [spec r01 §2.4].
pub const PADDING_MAX: u32 = 65_536;
/// The largest `hold_bytes` [spec r01 §2.4].
pub const HOLD_MAX: u32 = 1 << 30;
/// The rate range of the input model's arrival check [spec r01 §2.2].
pub const RATE_MIN: u32 = 1;
pub const RATE_MAX: u32 = 768_000;
/// The largest block size allowed [spec r01 §4.1, D-5].
pub const BLOCK_MAX: u32 = 4608;
/// The most channels [spec r01 §1.1].
pub const CHANNELS_MAX: u32 = 8;
/// STREAMINFO's total field width: a total at or past 2^36 is written as 0
/// [spec r01 §3.8, D-37].
const TOTAL_LIMIT: u64 = 1 << 36;
/// The last frame number a fixed-block-size stream codes in 31 bits
/// [spec r01 §3.8; RFC 9639 §9.1.5].
const FRAME_LIMIT: u32 = (1 << 31) - 1;
/// LPC analysis needs at least this many samples [spec r01 §9, D-19].
const LPC_MIN_BLOCK: u32 = 64;
/// Fixed predictor orders 0 … 4 [spec r01 §8; RFC 9639 Table 20].
const FIXED_ORDERS: u32 = 5;
/// LPC precision (4) and shift (5) fields [spec r01 §7.3; RFC 9639 Table 22].
const LPC_FIELDS_BITS: u64 = 9;
/// A subframe header without wasted bits [spec r01 §7.1, §7.2].
const SUBFRAME_HEADER_BITS: u64 = 8;
/// Frame header bytes before the coded number [RFC 9639 §9.1].
const FRAME_SYNC: [u8; 2] = [0xFF, 0xF8];
/// Channel bits of the stereo assignments [spec r01 §6.2; RFC 9639 §9.1.3].
const CH_LEFT_SIDE: u8 = 8;
const CH_SIDE_RIGHT: u8 = 9;
const CH_MID_SIDE: u8 = 10;
/// Unit sizes [spec r01 §12.1]: sample frames per intake (U1), positions
/// per residual slice (U5), residuals per Rice-table slice (U6), samples
/// per write slice (U9), bytes per hold copy (U10), lags per
/// autocorrelation unit (U4).
const INTAKE_FRAMES: u32 = 256;
const RESIDUAL_SLICE: u32 = 2048;
const RICE_SLICE: u32 = 1024;
const WRITE_SLICE: u32 = 1024;
const COPY_SLICE: u32 = 16 * 1024;
const LAGS_PER_UNIT: u32 = 4;
/// Most bytes an `s16` frame is in the input model (`L`, `R`) [spec r01
/// §2.2].
const AUDIO_FRAME: usize = 4;

/// Status codes [spec r01 §2.7].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Code {
    /// Non-terminal, rank 1.
    RateChange,
    /// Non-terminal, rank 2.
    PartialFrame,
    /// Non-terminal, rank 3.
    HoldSpill,
    /// Terminal, at construction.
    Param,
    /// Terminal.
    RateRange,
}

impl Code {
    pub const fn name(self) -> &'static str {
        match self {
            Code::RateChange => "E_RATE_CHANGE",
            Code::PartialFrame => "E_PARTIAL_FRAME",
            Code::HoldSpill => "E_HOLD_SPILL",
            Code::Param => "E_PARAM",
            Code::RateRange => "E_RATE_RANGE",
        }
    }
}

/// `flac_streaminfo` [spec r01 §2.4, §3.6].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StreamInfo {
    Hold,
    Stream,
}

/// `rate_change` [spec r01 §2.2].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RateChange {
    Stop,
    Keep,
}

/// How input reaches the core.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Interleaved samples of `bps` bits at the fixed rate `sample_rate`
    /// ([`FlacEncoder::push_samples`]).
    Samples,
    /// `encode_audio`'s input model: s16 stereo audio bytes and format
    /// records ([`FlacEncoder::push`], [`FlacEncoder::set_rate`])
    /// [spec r01 §2.2, §2.3].
    Module,
}

/// The encoder's parameters [spec r01 §2.4].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Params {
    /// `C`: 1–8 (the module: 1 or 2, `channels`).
    pub channels: u8,
    /// `bps`: 8, 12, 16, 20 or 24 (the module: 16) [spec r01 §1.1, D-1].
    pub bps: u8,
    /// `Mode::Samples`: the stream rate, in the FLAC rate set.
    /// `Mode::Module`: the `sample_rate` parameter, 1 … 768 000, `fs` when
    /// no format record precedes the first frame [spec r01 §2.2].
    pub sample_rate: u32,
    /// `flac_level`: 0, 1, 2 [spec r01 §11].
    pub level: u8,
    /// `flac_block_size`: 0 (the preset's) or a common size ≤ 4608.
    pub block_size: u16,
    /// `flac_padding`: 0 … 65 536 bytes.
    pub padding: u32,
    pub streaminfo: StreamInfo,
    /// `hold_bytes`: 0 … 2^30 [spec r01 §2.4, §3.6].
    pub hold_bytes: u32,
    pub rate_change: RateChange,
}

/// A preset [spec r01 §11, D-28, D-29, D-32]. The LPC order list is held
/// inline (`orders[..n_orders]`), not by reference: a module is loaded
/// without relocation, so its constant data holds no pointers.
struct Preset {
    block: u32,
    orders: [u8; MAX_ORDER],
    n_orders: u8,
    pmax: u32,
    escapes: bool,
}

impl Preset {
    fn lpc_orders(&self) -> &[u8] {
        &self.orders[..usize::from(self.n_orders)]
    }
}

static PRESETS: [Preset; 3] = [
    Preset {
        block: 1152,
        orders: [0; MAX_ORDER],
        n_orders: 0,
        pmax: 4,
        escapes: false,
    },
    Preset {
        block: 4096,
        orders: [4, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        n_orders: 2,
        pmax: 6,
        escapes: false,
    },
    Preset {
        block: 4096,
        orders: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
        n_orders: 12,
        pmax: 8,
        escapes: true,
    },
];

/// The buffer sizes a configuration needs [spec r01 §13].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Sizes {
    /// `i32`s: the block (`C·B`), the current signal `x`, the residual,
    /// and the windowed samples `y` (LPC presets).
    pub samples: usize,
    /// `u64`s: the Rice table, `2^Pmax` rows of `KM + 3`.
    pub rice: usize,
    /// Bytes: the largest possible frame.
    pub frame: usize,
    /// Bytes: the hold buffer (`hold`, `hold_bytes > 0`), else 0.
    pub hold: usize,
}

impl Params {
    /// The module's defaults with `channels` and `sample_rate` [spec r01
    /// §2.4]: level 1, the preset's block, no padding, `hold` with
    /// `hold_bytes`, `stop`.
    pub const fn module(channels: u8, sample_rate: u32, hold_bytes: u32) -> Self {
        Self {
            channels,
            bps: 16,
            sample_rate,
            level: 1,
            block_size: 0,
            padding: 0,
            streaminfo: StreamInfo::Hold,
            hold_bytes,
            rate_change: RateChange::Stop,
        }
    }

    /// Whether every value is in its domain for `mode` [spec r01 §2.4]
    /// (the rate is checked separately: §2.2, §4.4).
    pub fn valid(&self, mode: Mode) -> bool {
        let ch = u32::from(self.channels);
        let shape = match mode {
            Mode::Samples => {
                (1..=CHANNELS_MAX).contains(&ch) && depth_code(self.bps.into()).is_some()
            }
            Mode::Module => (1..=2).contains(&ch) && self.bps == 16,
        };
        shape
            && self.level <= 2
            && (self.block_size == 0
                || (u32::from(self.block_size) <= BLOCK_MAX
                    && bits::is_common_block(self.block_size.into())))
            && self.padding <= PADDING_MAX
            && self.hold_bytes <= HOLD_MAX
    }

    const fn preset(&self) -> &'static Preset {
        let l = if self.level > 2 { 2 } else { self.level };
        &PRESETS[l as usize]
    }

    /// `B` [spec r01 §4.1].
    pub const fn block(&self) -> u32 {
        if self.block_size != 0 {
            self.block_size as u32
        } else {
            self.preset().block
        }
    }

    const fn lpc(&self) -> bool {
        self.preset().n_orders > 0
    }

    const fn rules(&self) -> Rules {
        let method1 = self.bps > 16;
        Rules {
            km: if method1 {
                rice::K_MAX_5
            } else {
                rice::K_MAX_4
            },
            method1,
            escapes: self.preset().escapes,
        }
    }

    /// `H`, the metadata section's size [spec r01 §3.6].
    pub const fn meta_len(&self) -> u32 {
        if self.padding > 0 {
            META_LEN + BLOCK_HEADER_LEN + self.padding
        } else {
            META_LEN
        }
    }

    /// Whether the output is held for an exact STREAMINFO [spec r01 §3.6].
    pub const fn holds(&self) -> bool {
        matches!(self.streaminfo, StreamInfo::Hold) && self.hold_bytes > 0
    }

    /// The buffers this configuration needs [spec r01 §13].
    pub const fn sizes(&self) -> Sizes {
        let b = self.block() as usize;
        let c = self.channels as usize;
        let lanes = c + 2 + self.lpc() as usize;
        let bps = self.bps as usize;
        Sizes {
            samples: lanes * b,
            rice: (1usize << self.preset().pmax) * self.rules().stride(),
            // 17 + ceil(C·((bps + 1)·(B + 1) + 8) / 8) [spec r01 §13].
            frame: 17 + (c * ((bps + 1) * (b + 1) + 8)).div_ceil(8),
            hold: if self.holds() {
                self.hold_bytes as usize
            } else {
                0
            },
        }
    }
}

/// The caller's buffers, of at least the [`Params::sizes`] lengths.
pub struct Buffers<'a> {
    pub samples: &'a mut [i32],
    pub rice: &'a mut [u64],
    pub frame: &'a mut [u8],
    pub hold: &'a mut [u8],
}

/// What [`FlacEncoder::step`] did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Work {
    /// One unit of [spec r01 §12.1].
    Unit,
    /// Nothing to do until more input, or its end, arrives.
    Idle,
    /// Nothing to do until the output is drained.
    Blocked,
    /// The stream is complete (or refused); see [`FlacEncoder::finished`].
    Done,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Kind {
    #[default]
    Constant,
    Verbatim,
    Fixed,
    Lpc,
}

/// A signal's chosen subframe [spec r01 §7.5]: everything needed to write
/// it again from the block.
#[derive(Clone, Copy, Default)]
struct Plan {
    kind: Kind,
    /// Predictor order `m`.
    order: u32,
    /// Wasted bits `w`.
    wasted: u32,
    /// Signal depth `sd`.
    sd: u32,
    /// The constant subframe's value.
    value: i32,
    lpc: Quantised,
    choice: Choice,
    /// Exact bits of the subframe.
    cost: u64,
}

impl Plan {
    /// `d = sd − w`.
    const fn depth(&self) -> u32 {
        self.sd - self.wasted
    }

    /// `Hd` [spec r01 §7.2].
    const fn header_bits(&self) -> u64 {
        SUBFRAME_HEADER_BITS + self.wasted as u64
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    /// Samples arrive until the block is full or the input ends (U1).
    Intake,
    /// U2 for signal `g`.
    Signal,
    /// U3.
    Scale,
    /// U4: the next lag.
    Autocorr(u32),
    /// Pick the next candidate of §7.3 (no work of its own).
    Candidate,
    /// U5 from block position.
    Residual(u32),
    /// U6 from block position.
    Rice(u32),
    /// U7.
    Choice,
    /// U8.
    Assign,
    /// Form subframe `sub`'s signal for writing (U2's work again).
    SubForm,
    /// Its residual again (U5).
    SubResidual(u32),
    /// U9 from block position.
    SubWrite(u32),
    /// U10.
    Close,
    /// U10, the frame into the hold buffer.
    HoldCopy(u32),
    /// The frame waits for the output to drain.
    Drain,
    /// U11.
    Finish,
    Done,
}

/// The FLAC encoder [spec r01].
pub struct FlacEncoder<'a> {
    p: Params,
    mode: Mode,
    rules: Rules,
    c: u32,
    bps: u32,
    block: u32,
    /// Signals per block: 4 for stereo, else `C` [spec r01 §6.1].
    g_count: u32,
    /// Largest LPC order, 0 without LPC [spec r01 §9].
    mx: u32,

    samples: &'a mut [i32],
    rice_t: &'a mut [u64],
    frame: &'a mut [u8],
    hold: &'a mut [u8],

    // ── input model [spec r01 §2.2] ──
    pending: [u8; AUDIO_FRAME],
    npend: u8,
    /// `fs`: provisional until `started`.
    fs: u32,
    /// The frame header's rate bits and tail for `fs`, once accepted.
    rate_bits: (u8, Tail),
    started: bool,
    ended: bool,
    failed: Option<Code>,
    rate_changed: bool,
    limit_reached: bool,

    // ── stream ──
    total: u64,
    frame_no: u32,
    frames: u32,
    min_frame: u32,
    max_frame: u32,
    md5: Md5,

    // ── the block ──
    count: u32,
    n: u32,
    stage: Stage,
    g: u32,
    /// The signal's working plan (`kind`, `wasted`, `sd`), the best so far,
    /// and the candidate under evaluation.
    best: Plan,
    cur: Plan,
    cand: u32,
    umax: u32,
    window: Window,
    rr: [i64; MAX_ORDER + 1],
    coefs: Coefs,
    table: Table,
    cur_parts: [u8; MAX_PARTS],
    plans: [Plan; CHANNELS_MAX as usize],
    parts: [[u8; MAX_PARTS]; CHANNELS_MAX as usize],
    /// The frame's channel bits and the signal of each subframe.
    ch_bits: u8,
    sub_sig: [u8; CHANNELS_MAX as usize],
    sub: u32,
    bw: BitWriter,
    crc_pos: usize,
    crc16: u16,
    part_idx: u32,
    part_end: u32,
    frame_len: u32,

    // ── output ──
    meta: [u8; META_MAX],
    meta_len: u8,
    meta_pos: u8,
    pad_left: u32,
    held: u32,
    hold_pos: u32,
    hold_end: u32,
    frame_pos: u32,
    frame_end: u32,
    spilled: bool,

    status: [Code; 5],
    nstatus: u8,
}

/// Zero bytes for PADDING data [spec r01 §3.4].
static ZEROS: [u8; 512] = [0; 512];

/// The current signal and the residual: split views of the samples buffer.
struct Lanes<'s> {
    blk: &'s mut [i32],
    x: &'s mut [i32],
    res: &'s mut [i32],
    y: &'s mut [i32],
}

impl<'a> FlacEncoder<'a> {
    /// A new encoder, or the code that refuses it: `Param` for a value
    /// outside its domain or a buffer shorter than [`Params::sizes`];
    /// `RateRange` for a `Mode::Samples` rate outside the FLAC rate set
    /// [spec r01 §2.4, §4.4].
    pub fn new(p: Params, mode: Mode, buf: Buffers<'a>) -> Result<Self, Code> {
        if !p.valid(mode) {
            return Err(Code::Param);
        }
        match mode {
            Mode::Samples if rate_code(p.sample_rate).is_none() => return Err(Code::RateRange),
            Mode::Module if !(RATE_MIN..=RATE_MAX).contains(&p.sample_rate) => {
                return Err(Code::Param)
            }
            _ => {}
        }
        let sz = p.sizes();
        if buf.samples.len() < sz.samples
            || buf.rice.len() < sz.rice
            || buf.frame.len() < sz.frame
            || buf.hold.len() < sz.hold
        {
            return Err(Code::Param);
        }
        let c = u32::from(p.channels);
        let mut e = Self {
            p,
            mode,
            rules: p.rules(),
            c,
            bps: p.bps.into(),
            block: p.block(),
            g_count: if c == 2 { 4 } else { c },
            mx: p
                .preset()
                .lpc_orders()
                .iter()
                .copied()
                .max()
                .map_or(0, u32::from),
            samples: buf.samples,
            rice_t: buf.rice,
            frame: buf.frame,
            hold: buf.hold,
            pending: [0; AUDIO_FRAME],
            npend: 0,
            fs: p.sample_rate,
            rate_bits: (0, Tail::None),
            started: false,
            ended: false,
            failed: None,
            rate_changed: false,
            limit_reached: false,
            total: 0,
            frame_no: 0,
            frames: 0,
            min_frame: 0,
            max_frame: 0,
            md5: Md5::new(),
            count: 0,
            n: 0,
            stage: Stage::Intake,
            g: 0,
            best: Plan::default(),
            cur: Plan::default(),
            cand: 0,
            umax: 0,
            window: Window::new(LPC_MIN_BLOCK),
            rr: [0; MAX_ORDER + 1],
            coefs: Coefs::default(),
            table: Table::default(),
            cur_parts: [0; MAX_PARTS],
            plans: [Plan::default(); CHANNELS_MAX as usize],
            parts: [[0; MAX_PARTS]; CHANNELS_MAX as usize],
            ch_bits: 0,
            sub_sig: [0; CHANNELS_MAX as usize],
            sub: 0,
            bw: BitWriter::new(),
            crc_pos: 0,
            crc16: 0,
            part_idx: 0,
            part_end: 0,
            frame_len: 0,
            meta: [0; META_MAX],
            meta_len: 0,
            meta_pos: 0,
            pad_left: 0,
            held: 0,
            hold_pos: 0,
            hold_end: 0,
            frame_pos: 0,
            frame_end: 0,
            spilled: false,
            status: [Code::Param; 5],
            nstatus: 0,
        };
        if mode == Mode::Samples {
            // The rate is fixed and accepted at construction.
            e.fix_rate();
        }
        Ok(e)
    }

    pub fn params(&self) -> &Params {
        &self.p
    }

    /// `fs` (provisional until the first frame takes its place).
    pub fn rate(&self) -> u32 {
        self.fs
    }

    /// The status codes raised so far, in the order of [spec r01 §2.7]. The
    /// list only grows at its end.
    pub fn status(&self) -> &[Code] {
        &self.status[..usize::from(self.nstatus)]
    }

    /// The terminal code, once raised.
    pub fn failed(&self) -> Option<Code> {
        self.failed
    }

    /// Whether the input has ended (its end, a `stop` record, or the frame
    /// limit).
    pub fn input_ended(&self) -> bool {
        self.ended || self.failed.is_some()
    }

    /// Whether the stream reached the FLAC frame limit and the rest of the
    /// input is discarded [spec r01 §3.8, D-37].
    pub fn frame_limit_reached(&self) -> bool {
        self.limit_reached
    }

    /// Frames written so far.
    pub fn frames(&self) -> u32 {
        self.frames
    }

    /// Samples per channel taken so far.
    pub fn total(&self) -> u64 {
        self.total
    }

    /// Whether every byte has been produced and drained.
    pub fn finished(&self) -> bool {
        (self.stage == Stage::Done || self.failed.is_some()) && self.output().is_empty()
    }

    /// The best subframe cost of each signal of the last block analysed
    /// (`L`, `R`, `S`, `M` for stereo) [spec r01 §6.2, §15.4.8].
    pub fn signal_costs(&self) -> [u64; CHANNELS_MAX as usize] {
        let mut out = [0; CHANNELS_MAX as usize];
        for (o, p) in out.iter_mut().zip(&self.plans[..self.g_count as usize]) {
            *o = p.cost;
        }
        out
    }

    fn raise(&mut self, c: Code) {
        if self.status().contains(&c) {
            return;
        }
        self.status[usize::from(self.nstatus)] = c;
        self.nstatus += 1;
    }

    /// A terminal code: the last of its run; nothing is written
    /// [spec r01 §2.7 rule 2].
    fn fail(&mut self, c: Code) {
        self.raise(c);
        self.failed = Some(c);
        self.ended = true;
    }

    /// Writes the metadata now in the stream form [spec r01 §3.6].
    fn direct(&self) -> bool {
        !self.p.holds() || self.spilled
    }

    /// `fs` is fixed and accepted [spec r01 §2.2, §2.5].
    fn start(&mut self) {
        self.started = true;
        if !self.p.holds() {
            self.queue_meta(false);
        }
    }

    /// Fix `fs` and make the FLAC check [spec r01 §2.2, §4.4].
    fn fix_rate(&mut self) -> bool {
        let Some(rb) = rate_code(self.fs) else {
            self.fail(Code::RateRange);
            return false;
        };
        self.rate_bits = rb;
        self.start();
        true
    }

    // ── input ────────────────────────────────────────────────────────────

    /// A format record [spec r01 §2.2]. `Mode::Module` only.
    pub fn set_rate(&mut self, r: u32) {
        if self.mode != Mode::Module || self.input_ended() {
            return;
        }
        if !self.started {
            if !(RATE_MIN..=RATE_MAX).contains(&r) {
                self.fail(Code::RateRange);
                return;
            }
            self.fs = r;
        } else if r != self.fs {
            if !self.rate_changed {
                self.rate_changed = true;
                self.raise(Code::RateChange);
            }
            if self.p.rate_change == RateChange::Stop {
                self.end_input();
            }
        }
    }

    /// Whether intake can take a sample frame now.
    fn room(&self) -> bool {
        self.stage == Stage::Intake && self.count < self.block && !self.ended
    }

    /// Audio bytes of the input model [spec r01 §2.2, §2.3]: returns how
    /// many were taken. After the input has ended, or a terminal code,
    /// everything is taken and discarded. At most `INTAKE_FRAMES` sample
    /// frames per call (U1).
    pub fn push(&mut self, bytes: &[u8]) -> usize {
        if self.mode != Mode::Module || self.input_ended() {
            return bytes.len();
        }
        let mut used = 0;
        let mut frames = 0;
        while used < bytes.len() && frames < INTAKE_FRAMES && self.room() {
            self.pending[usize::from(self.npend)] = bytes[used];
            self.npend += 1;
            used += 1;
            if usize::from(self.npend) < AUDIO_FRAME {
                continue;
            }
            self.npend = 0;
            // The frame takes its place [spec r01 §2.2].
            if !self.started && !self.fix_rate() {
                // Refused at the first frame: discard it with the rest.
                return bytes.len();
            }
            let pd = self.pending;
            let l = i32::from(i16::from_le_bytes([pd[0], pd[1]]));
            let r = i32::from(i16::from_le_bytes([pd[2], pd[3]]));
            // [spec r01 §2.3, D-12]: stereo as it is; mono the floor mean.
            if self.c == 2 {
                self.take(&[l, r]);
            } else {
                self.take(&[(l + r) >> 1]);
            }
            frames += 1;
            if self.ended {
                return bytes.len();
            }
        }
        used
    }

    /// Interleaved samples of `C` channels at `bps` bits, each inside
    /// `[−2^(bps−1), 2^(bps−1) − 1]`; `Mode::Samples` only. Returns how many
    /// values were taken (whole sample frames, at most `INTAKE_FRAMES`).
    pub fn push_samples(&mut self, s: &[i32]) -> usize {
        if self.mode != Mode::Samples || self.input_ended() {
            return s.len();
        }
        let c = self.c as usize;
        let mut used = 0;
        let mut frames = 0;
        while used + c <= s.len() && frames < INTAKE_FRAMES && self.room() {
            let mut f = [0i32; CHANNELS_MAX as usize];
            f[..c].copy_from_slice(&s[used..used + c]);
            self.take(&f[..c]);
            used += c;
            frames += 1;
        }
        used
    }

    /// One sample frame into the block and the MD5 message [spec r01 §3.7].
    fn take(&mut self, f: &[i32]) {
        let b = self.block as usize;
        let at = self.count as usize;
        let nb = self.bps.div_ceil(8) as usize;
        let mut msg = [0u8; 3 * CHANNELS_MAX as usize];
        for (ch, &v) in f.iter().enumerate() {
            self.samples[ch * b + at] = v;
            msg[ch * nb..ch * nb + nb].copy_from_slice(&v.to_le_bytes()[..nb]);
        }
        self.md5.update(&msg[..f.len() * nb]);
        self.count += 1;
        self.total += 1;
        if self.count == self.block && self.frame_no == FRAME_LIMIT {
            // [spec r01 §3.8, D-37]: the input ends with this frame, with
            // no code; the rest is discarded.
            self.limit_reached = true;
            self.ended = true;
            self.npend = 0;
        }
    }

    /// The producer hung up [spec r01 §2.2]: pending bytes are discarded
    /// with `E_PARTIAL_FRAME`; with no frame, `fs` is fixed and checked.
    pub fn end_input(&mut self) {
        if self.input_ended() {
            return;
        }
        self.ended = true;
        if self.npend > 0 {
            self.npend = 0;
            self.raise(Code::PartialFrame);
        }
        if !self.started && !self.fix_rate() {
            return;
        }
        if self.spilled {
            // Raised at the spill, reported once the input has ended.
            self.raise(Code::HoldSpill);
        }
    }

    // ── output ───────────────────────────────────────────────────────────

    /// The next bytes owed to `file`, in order (empty when none).
    pub fn output(&self) -> &[u8] {
        if self.meta_pos < self.meta_len {
            &self.meta[usize::from(self.meta_pos)..usize::from(self.meta_len)]
        } else if self.pad_left > 0 {
            &ZEROS[..(self.pad_left as usize).min(ZEROS.len())]
        } else if self.hold_pos < self.hold_end {
            &self.hold[self.hold_pos as usize..self.hold_end as usize]
        } else if self.frame_pos < self.frame_end {
            &self.frame[self.frame_pos as usize..self.frame_end as usize]
        } else {
            &[]
        }
    }

    /// `n` bytes of [`Self::output`] were written.
    pub fn consume(&mut self, n: usize) {
        let n = n as u32;
        if self.meta_pos < self.meta_len {
            self.meta_pos += n as u8;
        } else if self.pad_left > 0 {
            self.pad_left -= n;
        } else if self.hold_pos < self.hold_end {
            self.hold_pos += n;
        } else if self.frame_pos < self.frame_end {
            self.frame_pos += n;
        }
    }

    /// Queue the metadata section, exact or spill form [spec r01 §3.1–§3.4].
    fn queue_meta(&mut self, exact: bool) {
        let m = &mut self.meta;
        m[..4].copy_from_slice(&MARKER);
        m[4] = TYPE_STREAMINFO;
        m[5..8].copy_from_slice(&(STREAMINFO_LEN as u32).to_be_bytes()[1..]);
        let si = &mut m[8..8 + STREAMINFO_LEN];
        let b = self.block as u16;
        si[0..2].copy_from_slice(&b.to_be_bytes());
        si[2..4].copy_from_slice(&b.to_be_bytes());
        let (fmin, fmax, total, md5) = if exact {
            let t = if self.total < TOTAL_LIMIT {
                self.total
            } else {
                0
            };
            (self.min_frame, self.max_frame, t, self.md5.finish())
        } else {
            (0, 0, 0, [0; 16])
        };
        si[4..7].copy_from_slice(&fmin.to_be_bytes()[1..]);
        si[7..10].copy_from_slice(&fmax.to_be_bytes()[1..]);
        // rate u(20), channels − 1 u(3), bits − 1 u(5), total u(36)
        // [RFC 9639 §8.2, Table 3].
        let packed = (u64::from(self.fs) << 44)
            | (u64::from(self.c - 1) << 41)
            | (u64::from(self.bps - 1) << 36)
            | total;
        si[10..18].copy_from_slice(&packed.to_be_bytes());
        si[18..34].copy_from_slice(&md5);
        let mut at = 8 + STREAMINFO_LEN;
        let pad = self.p.padding;
        m[at] = if pad > 0 { 0 } else { LAST_BLOCK } | TYPE_VORBIS_COMMENT;
        m[at + 1..at + 4].copy_from_slice(&(VORBIS_LEN as u32).to_be_bytes()[1..]);
        at += 4;
        // Vorbis comment lengths are little-endian [RFC 9639 §8.6].
        m[at..at + 4].copy_from_slice(&(VENDOR.len() as u32).to_le_bytes());
        m[at + 4..at + 4 + VENDOR.len()].copy_from_slice(&VENDOR);
        m[at + 4 + VENDOR.len()..at + VORBIS_LEN].copy_from_slice(&0u32.to_le_bytes());
        at += VORBIS_LEN;
        if pad > 0 {
            m[at] = LAST_BLOCK | TYPE_PADDING;
            m[at + 1..at + 4].copy_from_slice(&pad.to_be_bytes()[1..]);
            at += 4;
        }
        self.meta_len = at as u8;
        self.meta_pos = 0;
        self.pad_left = pad;
    }

    // ── the units ────────────────────────────────────────────────────────

    fn lanes(&mut self) -> Lanes<'_> {
        let b = self.block as usize;
        let (blk, rest) = split(self.samples, self.c as usize * b);
        let (x, rest) = split(rest, b);
        let (res, y) = split(rest, b);
        Lanes { blk, x, res, y }
    }

    /// The signal depth of signal `g` [spec r01 §6.1].
    fn signal_depth(&self, g: u32) -> u32 {
        if self.c == 2 && g == 2 {
            self.bps + 1
        } else {
            self.bps
        }
    }

    /// Form signal `g` of the block into `x` [spec r01 §6.1]; returns the
    /// OR of its samples and whether they are all equal.
    fn form(&mut self, g: u32) -> (i32, bool) {
        let n = self.n as usize;
        let b = self.block as usize;
        let stereo = self.c == 2;
        let ln = self.lanes();
        let (mut or, mut same) = (0i32, true);
        for i in 0..n {
            let v = if stereo {
                let (l, r) = (ln.blk[i], ln.blk[b + i]);
                match g {
                    0 => l,
                    1 => r,
                    2 => l - r,
                    _ => (l + r) >> 1,
                }
            } else {
                ln.blk[g as usize * b + i]
            };
            ln.x[i] = v;
            or |= v;
            same &= v == ln.x[0];
        }
        (or, same)
    }

    /// Shift `x` right by the wasted bits [spec r01 §7.2].
    fn shift_x(&mut self, w: u32) {
        if w == 0 {
            return;
        }
        let n = self.n as usize;
        for v in &mut self.lanes().x[..n] {
            *v >>= w;
        }
    }

    /// Residual of the candidate `cur` over block positions `from … to`
    /// [spec r01 §8, §9.8]; the largest folded value, or `None` when an LPC
    /// residual leaves the limit of [RFC 9639 §9.2.7.3].
    fn residual(&mut self, plan: &Plan, from: u32, to: u32) -> Option<u32> {
        let ln = self.lanes();
        let (x, res) = (&*ln.x, ln.res);
        let mut umax = 0u32;
        let m = plan.order as usize;
        for i in from as usize..to as usize {
            let e: i64 = match plan.kind {
                Kind::Fixed => {
                    let v = |k: usize| i64::from(x[i - k]);
                    match m {
                        0 => v(0),
                        1 => v(0) - v(1),
                        2 => v(0) - 2 * v(1) + v(2),
                        3 => v(0) - 3 * v(1) + 3 * v(2) - v(3),
                        _ => v(0) - 4 * v(1) + 6 * v(2) - 4 * v(3) + v(4),
                    }
                }
                _ => {
                    let mut pr = 0i64;
                    for (j, &q) in plan.lpc.q[..m].iter().enumerate() {
                        pr += i64::from(q) * i64::from(x[i - 1 - j]);
                    }
                    let e = i64::from(x[i]) - (pr >> plan.lpc.shift);
                    // −2^31 < e < 2^31 [spec r01 §9.8, D-27].
                    if e <= -(1i64 << 31) || e >= 1i64 << 31 {
                        return None;
                    }
                    e
                }
            };
            res[i] = e as i32;
            umax = umax.max(rice::fold(e as i32));
        }
        Some(umax)
    }

    /// Run one unit of [spec r01 §12.1].
    pub fn step(&mut self) -> Work {
        if self.failed.is_some() {
            return Work::Done;
        }
        loop {
            match self.stage {
                Stage::Intake => {
                    if self.count == self.block || (self.ended && self.count > 0) {
                        self.begin_block();
                        continue;
                    }
                    if self.ended && self.started {
                        self.stage = Stage::Finish;
                        continue;
                    }
                    return Work::Idle;
                }
                Stage::Signal => {
                    self.unit_signal();
                    return Work::Unit;
                }
                Stage::Scale => {
                    self.unit_scale();
                    return Work::Unit;
                }
                Stage::Autocorr(lag) => {
                    self.unit_autocorr(lag);
                    return Work::Unit;
                }
                Stage::Candidate => self.next_candidate(),
                Stage::Residual(pos) => {
                    self.unit_residual(pos);
                    return Work::Unit;
                }
                Stage::Rice(pos) => {
                    self.unit_rice(pos);
                    return Work::Unit;
                }
                Stage::Choice => {
                    self.unit_choice();
                    return Work::Unit;
                }
                Stage::Assign => {
                    self.unit_assign();
                    return Work::Unit;
                }
                Stage::SubForm => {
                    self.unit_sub_form();
                    return Work::Unit;
                }
                Stage::SubResidual(pos) => {
                    let plan = self.plans[usize::from(self.sub_sig[self.sub as usize])];
                    let to = (pos + RESIDUAL_SLICE).min(self.n);
                    // The plan's residual passed its limit when chosen.
                    let _ = self.residual(&plan, pos, to);
                    self.stage = if to == self.n {
                        Stage::SubWrite(0)
                    } else {
                        Stage::SubResidual(to)
                    };
                    return Work::Unit;
                }
                Stage::SubWrite(pos) => {
                    self.unit_write(pos);
                    return Work::Unit;
                }
                Stage::Close => {
                    self.unit_close();
                    return Work::Unit;
                }
                Stage::HoldCopy(pos) => {
                    let len = self.frame_len;
                    let to = (pos + COPY_SLICE).min(len);
                    let at = self.held as usize;
                    self.hold[at + pos as usize..at + to as usize]
                        .copy_from_slice(&self.frame[pos as usize..to as usize]);
                    if to == len {
                        self.held += len;
                        self.next_block();
                    } else {
                        self.stage = Stage::HoldCopy(to);
                    }
                    return Work::Unit;
                }
                Stage::Drain => {
                    if !self.output().is_empty() {
                        return Work::Blocked;
                    }
                    self.next_block();
                }
                Stage::Finish => {
                    self.unit_finish();
                    return Work::Unit;
                }
                Stage::Done => return Work::Done,
            }
        }
    }

    fn begin_block(&mut self) {
        // C-2: the block's length is the count of samples taken into it.
        self.n = self.count;
        self.g = 0;
        self.stage = Stage::Signal;
        if self.p.lpc() && self.n >= LPC_MIN_BLOCK {
            self.window = Window::new(self.n);
        }
    }

    fn next_block(&mut self) {
        self.count = 0;
        self.stage = Stage::Intake;
    }

    /// U2: form signal `g`, the constant test and wasted bits
    /// [spec r01 §7.1, §7.2], and the verbatim candidate [spec r01 §7.3].
    fn unit_signal(&mut self) {
        let g = self.g;
        let sd = self.signal_depth(g);
        let (or, same) = self.form(g);
        if same {
            let value = self.lanes().x[0];
            self.plans[g as usize] = Plan {
                kind: Kind::Constant,
                sd,
                value,
                cost: SUBFRAME_HEADER_BITS + u64::from(sd),
                ..Plan::default()
            };
            self.end_signal();
            return;
        }
        let w = or.trailing_zeros();
        self.shift_x(w);
        let mut best = Plan {
            kind: Kind::Verbatim,
            wasted: w,
            sd,
            ..Plan::default()
        };
        best.cost = best.header_bits() + u64::from(self.n) * u64::from(best.depth());
        self.best = best;
        self.cand = 0;
        self.coefs.mv = 0;
        self.stage = if self.p.lpc() && self.n >= LPC_MIN_BLOCK {
            Stage::Scale
        } else {
            Stage::Candidate
        };
    }

    /// The signal's plan is final.
    fn end_signal(&mut self) {
        self.g += 1;
        self.stage = if self.g < self.g_count {
            Stage::Signal
        } else {
            Stage::Assign
        };
    }

    /// U3 [spec r01 §9.3].
    fn unit_scale(&mut self) {
        let n = self.n as usize;
        let w = self.window;
        let ln = self.lanes();
        let ys = lpc::scale_shift(&ln.x[..n]);
        lpc::scale(ln.x, ln.y, &w, ys, 0, n);
        self.stage = Stage::Autocorr(0);
    }

    /// U4: up to four lags [spec r01 §9.4]; the last also normalises and
    /// runs the recursion [spec r01 §9.5, §9.6].
    fn unit_autocorr(&mut self, lag: u32) {
        let n = self.n as usize;
        let to = (lag + LAGS_PER_UNIT).min(self.mx + 1);
        for k in lag..to {
            let v = lpc::autocorrelation(&self.lanes().y[..n], k as usize);
            self.rr[k as usize] = v;
        }
        if to <= self.mx {
            self.stage = Stage::Autocorr(to);
            return;
        }
        self.coefs.mv = 0;
        // R(0) = 0: no LPC candidate [spec r01 §9.4].
        if self.rr[0] > 0 {
            let mx = self.mx as usize;
            let mut r = [0i64; MAX_ORDER + 1];
            lpc::normalise(&self.rr[..=mx], &mut r[..=mx]);
            self.coefs = lpc::levinson(&r[..=mx], mx);
        }
        self.stage = Stage::Candidate;
    }

    /// Move to the next candidate of §7.3 that exists, or end the signal.
    fn next_candidate(&mut self) {
        let orders = self.p.preset().lpc_orders();
        loop {
            let c = self.cand;
            self.cand += 1;
            let mut plan = Plan {
                wasted: self.best.wasted,
                sd: self.best.sd,
                ..Plan::default()
            };
            if c < FIXED_ORDERS {
                // Fixed order `c`, if N > c [spec r01 §7.3].
                if self.n <= c {
                    continue;
                }
                plan.kind = Kind::Fixed;
                plan.order = c;
            } else {
                let Some(&m) = orders.get((c - FIXED_ORDERS) as usize) else {
                    self.plans[self.g as usize] = self.best;
                    self.end_signal();
                    return;
                };
                let m = u32::from(m);
                // An order that exists and quantises [spec r01 §9.6, §9.7].
                if self.n < LPC_MIN_BLOCK || m > self.coefs.mv {
                    continue;
                }
                let Some(q) = lpc::quantise(&self.coefs.a[m as usize - 1][..m as usize]) else {
                    continue;
                };
                plan.kind = Kind::Lpc;
                plan.order = m;
                plan.lpc = q;
            }
            self.cur = plan;
            self.umax = 0;
            self.stage = Stage::Residual(plan.order);
            return;
        }
    }

    /// U5 [spec r01 §8, §9.8].
    fn unit_residual(&mut self, pos: u32) {
        let plan = self.cur;
        let to = (pos + RESIDUAL_SLICE).min(self.n);
        match self.residual(&plan, pos, to) {
            None => self.stage = Stage::Candidate,
            Some(u) => {
                self.umax = self.umax.max(u);
                self.stage = if to == self.n {
                    Stage::Rice(plan.order)
                } else {
                    Stage::Residual(to)
                };
            }
        }
    }

    /// U6 [spec r01 §10.3].
    fn unit_rice(&mut self, pos: u32) {
        let m = self.cur.order;
        if pos == m {
            self.table = Table {
                pstar: rice::finest_order(self.n, m, self.p.preset().pmax),
                kc: rice::kc_for(self.umax, &self.rules),
                n: self.n,
                m,
            };
            self.table.clear(self.rice_t, &self.rules);
        }
        let to = (pos + RICE_SLICE).min(self.n);
        let b = self.block as usize;
        let c = self.c as usize;
        let res = &self.samples[(c + 1) * b..(c + 2) * b];
        self.table.add(self.rice_t, &self.rules, res, pos, to);
        self.stage = if to == self.n {
            Stage::Choice
        } else {
            Stage::Rice(to)
        };
    }

    /// U7 [spec r01 §10.4, §10.5, §7.3, §7.4].
    fn unit_choice(&mut self) {
        let ch = rice::choose(&self.table, self.rice_t, &self.rules, &mut self.cur_parts);
        let mut plan = self.cur;
        plan.choice = ch;
        let m = u64::from(plan.order);
        plan.cost = plan.header_bits() + m * u64::from(plan.depth()) + ch.res;
        if plan.kind == Kind::Lpc {
            plan.cost += LPC_FIELDS_BITS + m * u64::from(plan.lpc.precision);
        }
        // The earliest candidate wins a tie [spec r01 §7.4, D-17].
        if plan.cost < self.best.cost {
            self.best = plan;
            self.parts[self.g as usize] = self.cur_parts;
        }
        self.stage = Stage::Candidate;
    }

    /// U8: the stereo assignment [spec r01 §6.2] and the frame header
    /// [spec r01 §4.3–§4.7].
    fn unit_assign(&mut self) {
        let c = self.c as usize;
        if c == 2 {
            let cost = |g: usize| self.plans[g].cost;
            // In tie order: independent, left-side, side-right, mid-side.
            let options: [(u8, [u8; 2], u64); 4] = [
                (1, [0, 1], cost(0) + cost(1)),
                (CH_LEFT_SIDE, [0, 2], cost(0) + cost(2)),
                (CH_SIDE_RIGHT, [2, 1], cost(2) + cost(1)),
                (CH_MID_SIDE, [3, 2], cost(3) + cost(2)),
            ];
            let mut best = options[0];
            for o in &options[1..] {
                if o.2 < best.2 {
                    best = *o;
                }
            }
            self.ch_bits = best.0;
            self.sub_sig[..2].copy_from_slice(&best.1);
        } else {
            self.ch_bits = (c - 1) as u8;
            for (i, s) in self.sub_sig[..c].iter_mut().enumerate() {
                *s = i as u8;
            }
        }
        let f = &mut *self.frame;
        let (bc, btail) = block_code(self.n);
        let (rc, rtail) = self.rate_bits;
        let dc = depth_code(self.bps).unwrap_or(0);
        f[..2].copy_from_slice(&FRAME_SYNC);
        f[2] = (bc << 4) | rc;
        f[3] = (self.ch_bits << 4) | (dc << 1);
        let mut num = [0u8; 6];
        let k = coded_number(self.frame_no, &mut num);
        f[4..4 + k].copy_from_slice(&num[..k]);
        let mut at = 4 + k;
        at += btail.write(f, at);
        at += rtail.write(f, at);
        f[at] = crc8(&f[..at]);
        at += 1;
        self.crc16 = crc16_update(0, &f[..at]);
        self.crc_pos = at;
        self.bw = BitWriter::new();
        self.bw.pos = at;
        self.sub = 0;
        self.stage = Stage::SubForm;
    }

    /// Form subframe `sub`'s signal again, as chosen.
    fn unit_sub_form(&mut self) {
        let g = u32::from(self.sub_sig[self.sub as usize]);
        let plan = self.plans[g as usize];
        if plan.kind != Kind::Constant {
            self.form(g);
            self.shift_x(plan.wasted);
        }
        self.stage = match plan.kind {
            Kind::Fixed | Kind::Lpc => Stage::SubResidual(plan.order),
            _ => Stage::SubWrite(0),
        };
    }

    /// U9: the subframe header at its start, then up to `WRITE_SLICE`
    /// samples or residuals [spec r01 §7.5, §10.7].
    fn unit_write(&mut self, pos: u32) {
        let g = usize::from(self.sub_sig[self.sub as usize]);
        let plan = self.plans[g];
        let m = plan.order;
        let d = plan.depth();
        let n = self.n;
        let b = self.block as usize;
        let c = self.c as usize;
        let (_, lanes) = split(self.samples, c * b);
        let (x, rest) = split(lanes, b);
        let res = &rest[..b];
        let f = &mut *self.frame;
        let bw = &mut self.bw;
        let parts = &self.parts[g];
        let mut start = pos;
        if pos == 0 {
            // Subframe header [RFC 9639 §9.2.1, Table 19].
            let ty = match plan.kind {
                Kind::Constant => 0,
                Kind::Verbatim => 1,
                Kind::Fixed => 8 + m,
                Kind::Lpc => 31 + m,
            };
            bw.put(f, ty, 7);
            if plan.wasted > 0 {
                bw.put(f, 1, 1);
                bw.zeros(f, plan.wasted - 1);
                bw.put(f, 1, 1);
            } else {
                bw.put(f, 0, 1);
            }
            match plan.kind {
                Kind::Constant => {
                    bw.put_signed(f, plan.value, plan.sd);
                    start = n;
                }
                Kind::Verbatim => {}
                Kind::Fixed | Kind::Lpc => {
                    for &v in &x[..m as usize] {
                        bw.put_signed(f, v, d);
                    }
                    if plan.kind == Kind::Lpc {
                        bw.put(f, plan.lpc.precision - 1, 4);
                        bw.put_signed(f, plan.lpc.shift as i32, 5);
                        for &q in &plan.lpc.q[..m as usize] {
                            bw.put_signed(f, q, plan.lpc.precision);
                        }
                    }
                    bw.put(f, plan.choice.method, 2);
                    bw.put(f, plan.choice.order, 4);
                    self.part_idx = 0;
                    self.part_end = n >> plan.choice.order;
                    write_param(bw, f, plan.choice.method, parts[0]);
                    start = m;
                }
            }
        }
        let to = (start + WRITE_SLICE).min(n);
        match plan.kind {
            Kind::Constant => {}
            Kind::Verbatim => {
                for &v in &x[start as usize..to as usize] {
                    bw.put_signed(f, v, d);
                }
            }
            Kind::Fixed | Kind::Lpc => {
                let plen = n >> plan.choice.order;
                for i in start..to {
                    if i == self.part_end {
                        self.part_idx += 1;
                        self.part_end += plen;
                        write_param(bw, f, plan.choice.method, parts[self.part_idx as usize]);
                    }
                    let par = parts[self.part_idx as usize];
                    let e = res[i as usize];
                    if par & ESCAPED != 0 {
                        let ew = u32::from(par & !ESCAPED);
                        if ew > 0 {
                            bw.put_signed(f, e, ew);
                        }
                    } else {
                        let k = u32::from(par);
                        let u = rice::fold(e);
                        bw.zeros(f, u >> k);
                        let low = if k == 0 { 0 } else { u & ((1u32 << k) - 1) };
                        bw.put(f, (1 << k) | low, k + 1);
                    }
                }
            }
        }
        self.crc16 = crc16_update(self.crc16, &f[self.crc_pos..bw.pos]);
        self.crc_pos = bw.pos;
        if to < n {
            self.stage = Stage::SubWrite(to);
        } else {
            self.sub += 1;
            self.stage = if self.sub < self.c {
                Stage::SubForm
            } else {
                Stage::Close
            };
        }
    }

    /// U10: alignment, CRC-16, statistics, and emission, hold or spill
    /// [spec r01 §4.8, §3.6].
    fn unit_close(&mut self) {
        let f = &mut *self.frame;
        self.bw.align(f);
        let at = self.bw.pos;
        let crc = crc16_update(self.crc16, &f[self.crc_pos..at]);
        f[at..at + 2].copy_from_slice(&crc.to_be_bytes());
        let len = (at + 2) as u32;
        self.frame_len = len;
        self.min_frame = if self.frames == 0 {
            len
        } else {
            self.min_frame.min(len)
        };
        self.max_frame = self.max_frame.max(len);
        self.frames += 1;
        self.frame_no = self.frame_no.wrapping_add(1);
        if self.direct() {
            self.queue_frame();
        } else if u64::from(self.p.meta_len()) + u64::from(self.held) + u64::from(len)
            > u64::from(self.p.hold_bytes)
        {
            // The spill [spec r01 §3.6]: the metadata in the spill form,
            // the held frames, this frame, and every later frame directly.
            self.spilled = true;
            self.queue_meta(false);
            self.hold_pos = 0;
            self.hold_end = self.held;
            self.queue_frame();
            if self.ended {
                self.raise(Code::HoldSpill);
            }
        } else {
            self.stage = Stage::HoldCopy(0);
        }
    }

    fn queue_frame(&mut self) {
        self.frame_pos = 0;
        self.frame_end = self.frame_len;
        self.stage = Stage::Drain;
    }

    /// U11: the metadata at the end of a held stream [spec r01 §3.6, §3.7];
    /// release condition C-1 for a spill with no frame.
    fn unit_finish(&mut self) {
        if self.p.holds() && !self.spilled {
            if self.p.meta_len() > self.p.hold_bytes {
                self.spilled = true;
                self.raise(Code::HoldSpill);
                self.queue_meta(false);
            } else {
                self.queue_meta(true);
                self.hold_pos = 0;
                self.hold_end = self.held;
            }
        }
        self.stage = Stage::Done;
    }
}

/// `s` split at `at`. The buffers are sized by [`Params::sizes`], so `at`
/// is in range; a checked split keeps the panic message (a pointer in
/// constant data, which a module loaded without relocation cannot hold)
/// out of the build, and an out-of-range split leaves empty lanes whose
/// first index fails.
fn split(s: &mut [i32], at: usize) -> (&mut [i32], &mut [i32]) {
    s.split_at_mut_checked(at).unwrap_or_default()
}

/// A partition's parameter field: a Rice parameter, or the escape code and
/// the width [spec r01 §10.7; RFC 9639 §9.2.7.1].
fn write_param(bw: &mut BitWriter, f: &mut [u8], method: u32, par: u8) {
    let field = 4 + method;
    if par & ESCAPED != 0 {
        bw.put(f, (1 << field) - 1, field);
        bw.put(f, u32::from(par & !ESCAPED), 5);
    } else {
        bw.put(f, u32::from(par), field);
    }
}
