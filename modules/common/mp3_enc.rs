//! `mp3_enc` — MPEG-1/2/2.5 Audio Layer III encoder core.
//!
//! Implements the released specification
//! `.context/clean_room/mp3_enc/spec/mp3_enc_r05_released.md` (cited as
//! `[spec r05 §x.y]`). r05 keeps r02's section numbers and every r02 byte
//! (r03, r04 and r05 change the status order, the rate checks and their
//! codes only: §2.2, §2.4, §2.8, §2.9); every r01 golden is retired.
//!
//! `AudioSample` frames in (interleaved s16 L/R, with format records),
//! Layer III frames out: the nine rates of MPEG-1 (32, 44.1, 48 kHz), MPEG-2
//! LSF (16, 22.05, 24 kHz) and MPEG-2.5 (8, 11.025, 12 kHz); mono, stereo or
//! joint (M/S per frame) stereo; CBR at every bitrate of the rate's family,
//! VBR (quality 0 … 9) and ABR (a target bitrate); the bit reservoir; long,
//! start, short and stop blocks; optional CRC; and an Info (CBR) or Xing
//! (VBR, ABR) frame with the frame count, seek table and the gapless delay
//! and padding. Every byte is a pure function of the parameters and the
//! input sample values and format records, in order [spec r05 §1.3]: input
//! is taken in any split (pending bytes of a frame carry across records,
//! §2.2), and work advances by the bounded units of [spec r05 §14.1]
//! ([`Mp3Encoder::step`] runs exactly one).
//!
//! `no_std`, no allocation, no `unsafe`, and **integer arithmetic only**
//! [spec r05 §4.1, D-10]: no floating point, no division of a 64-bit value
//! by a variable (the 64-bit quotients of §10.3 and §13.2 are restoring
//! divisions and compare-and-set steps), no 128-bit arithmetic. Divisions
//! by a variable are on 32-bit operands at the places §4.1 lists.
//!
//! # Provenance (rfc_encode §3.3)
//!
//! | Part | Source | Licence / lineage |
//! |---|---|---|
//! | Decision layer: analysis as an encoder runs it, block switching, psychoacoustic model, stereo decision, allocation, reservoir, VBR and ABR, rate loops, Huffman choices, Info/Xing frame and hold policy (all files) | Released spec r05 (clean room, Team A → gatekeeper → Team B) | Spectra, Apache-2.0 |
//! | Bitstream syntax: header, CRC, side information, scale factors, Huffman coding (`bits.rs`) | Written by Team B from the spec's restatement of ISO/IEC 11172-3 and 13818-3 | Spectra, Apache-2.0 |
//! | Huffman code tables (`tables.rs`: `PAIR_CODES`, `QUAD_A`, `QUAD_B`) | Enumerated mechanically from the in-tree decoder's trees (`modules/app/codec/audio/mp3.rs`) per spec D-45; the listing hash equals the spec's | minimp3, CC0 |
//! | Synthesis window `DW_HALF` (Appendix A.1), band tables `SFB_L`/`WS` | Spec Appendix A; the window was recovered by Team A from the in-tree decoder (D-11); the MPEG-1 band rows equal the decoder's | minimp3, CC0 (via the spec) |
//! | Every other constant (cosines, powers, alias coefficients, model tables) | Spec Appendix A or computed by spec §4.4's exact integer procedures | Spectra, Apache-2.0 |
//!
//! No MP3 encoder's source was read (Team B attestation,
//! `.context/clean_room/mp3_enc/roster.md`).

#[path = "mp3_enc/analysis.rs"]
pub mod analysis;
#[path = "mp3_enc/bits.rs"]
pub mod bits;
#[path = "mp3_enc/psy.rs"]
pub mod psy;
#[path = "mp3_enc/quant.rs"]
pub mod quant;
#[path = "mp3_enc/tables.rs"]
pub mod tables;

use core::num::NonZeroU32;

use analysis::Subbands;
use bits::{Family, Header, InfoFields, InfoForm, RingWriter};
use psy::PsyState;
use quant::{Choice, Coded, Lines, Sfc};

/// Total delay `DT` for every family [spec r05 §3.2, D-7].
pub const DT: i64 = 1057;
/// The Info frame's encoder delay field, `DT − 529` [spec r05 §3.2].
pub const ENC_DELAY: u32 = 528;
/// Largest Layer III frame: 320 kb/s at 32 kHz padded, or 160 kb/s at
/// 8 kHz [spec r05 §3.5].
pub const FRAME_MAX: usize = 1441;
/// Default `hold_bytes` of the vectors [spec r05 §15.2].
pub const DEFAULT_HOLD: u32 = 4_194_304;
/// Largest `hold_bytes` [spec r05 §2.4].
pub const HOLD_MAX: u32 = 1 << 30;
/// Bytes of one input frame: L then R, s16 LE [spec r05 §2.2].
pub const IN_FRAME: usize = 4;
/// Seek-table frames gathered per unit of the finish [spec r05 §14.1 U9].
pub const SEEK_SLICE: u32 = 256;

/// The nine admissible rates by rate index: MPEG-1, LSF, MPEG-2.5, each in
/// `sampling_frequency` order [spec r05 §1.1, §4.5].
pub const RATES: [u32; 9] = [44100, 48000, 32000, 22050, 24000, 16000, 11025, 12000, 8000];
/// Layer III bitrates (kb/s) by `bitrate_index` 1 … 14, MPEG-1
/// [spec r05 §4.5].
pub const BR_MPEG1: [u16; 14] = [
    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
];
/// LSF and MPEG-2.5 bitrates (kb/s) by `bitrate_index` 1 … 14
/// [spec r05 §4.5].
pub const BR_LSF: [u16; 14] = [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];

/// VBR budget factors `VK[q]`, quality 0 … 9 [spec r05 §9.6, D-56].
const VK: [u32; 10] = [1024, 768, 640, 512, 448, 384, 320, 256, 224, 192];
/// VBR per-channel bitrate for the cutoff, quality 0 … 9 [spec r05 §5.5].
const VBR_BPC: [u16; 10] = [160, 128, 112, 96, 80, 64, 56, 48, 40, 32];
/// `M8[j]` = nearest integer to 2^(j/8)·2^16 [spec r05 §9.7, D-58].
const M8: [u32; 8] = [65536, 71468, 77936, 84990, 92682, 101070, 110218, 120194];
/// ABR controller range of `o` [spec r05 §9.7].
const ABR_O: i32 = 48;

/// Input ring per channel: the 1 488-sample look-ahead of §6 and the
/// current frame [spec r05 §14.4].
const RING: usize = 2048;
const RING_MASK: usize = RING - 1;
/// Main-data window. The frames not yet final span at most `resmax` +
/// 2 × 1 441 bytes [spec r05 §14.4]; a frame starts only when its area fits
/// behind the oldest frame not yet picked up, so a slow consumer stalls the
/// encoder instead of overwriting.
const MD_WIN: usize = 4096;
const MD_MASK: usize = MD_WIN - 1;
/// Frames awaiting emission or pickup [spec r05 §12.5, §14.4]: at most 29
/// frames are non-final (8 kb/s LSF frames carry 9 bytes of main data
/// against a 255-byte reservoir).
const QUEUE: usize = 32;

/// `stereo` [spec r05 §2.4].
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stereo {
    /// Header mode joint stereo; M/S chosen per frame [spec r05 §8].
    Joint = 0,
    /// Header mode stereo; never M/S.
    Lr = 1,
}

/// `info` [spec r05 §2.4, §13.5].
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Info {
    Hold = 0,
    Stream = 1,
    None = 2,
}

/// `rate_change` [spec r05 §2.2].
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RateChange {
    Stop = 0,
    Keep = 1,
}

/// `rate_control` [spec r05 §2.4, §9].
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RateControl {
    Cbr = 0,
    Vbr = 1,
    Abr = 2,
}

/// Parameters [spec r05 §2.4, D-5].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Params {
    /// 1 or 2 coded channels [spec r05 §2.3].
    pub channels: u8,
    /// 1 … [`RATE_MAX`]: `fs` when no format record precedes the first
    /// frame; checked against [`RATES`] (and the bitrate family) only once
    /// `fs` is fixed [spec r05 §2.2, §2.4, D-71].
    pub sample_rate: u32,
    /// kb/s: the CBR bitrate or the ABR target; ignored for VBR (but in
    /// the union of [`BR_MPEG1`] and [`BR_LSF`]).
    pub bitrate: u16,
    pub stereo: Stereo,
    pub crc: bool,
    pub info: Info,
    /// 0 … 2^30 [spec r05 §2.4].
    pub hold_bytes: u32,
    pub reservoir: bool,
    pub rate_control: RateControl,
    /// 0 (best) … 9 [spec r05 §9.6].
    pub vbr_quality: u8,
    pub rate_change: RateChange,
}

impl Params {
    /// The defaults of [spec r05 §2.4].
    pub const fn defaults() -> Self {
        Self {
            channels: 2,
            sample_rate: 48_000,
            bitrate: 128,
            stereo: Stereo::Joint,
            crc: false,
            info: Info::Hold,
            hold_bytes: DEFAULT_HOLD,
            reservoir: true,
            rate_control: RateControl::Cbr,
            vbr_quality: 4,
            rate_change: RateChange::Stop,
        }
    }

    /// The MP3 check at `fs`, made once when `fs` is fixed
    /// [spec r05 §2.2, D-71, D-73]: `fs` must be in the MP3 rate set, the
    /// nine rates, narrowed for CBR and ABR to those whose family holds
    /// `bitrate`. Outside it is `E_RATE_RANGE` either way (the family case
    /// through [`FAMILY_REFUSAL`]).
    pub fn check_fs(&self, fs: u32) -> Result<(), Error> {
        let ri = rate_index(fs).ok_or(Error::RateRange)?;
        if self.rate_control != RateControl::Vbr
            && bitrate_index(family(ri), self.bitrate).is_none()
        {
            return Err(FAMILY_REFUSAL);
        }
        Ok(())
    }

    /// Every value in its domain, the checks that need no `fs`
    /// [spec r05 §2.4, D-71]; else `E_PARAM` at construction. `bitrate` is
    /// checked against the union of both families; `sample_rate` only
    /// against 1 … [`RATE_MAX`].
    pub fn valid(&self) -> bool {
        (self.channels == 1 || self.channels == 2)
            && (bitrate_index(Family::Mpeg1, self.bitrate).is_some()
                || bitrate_index(Family::Lsf, self.bitrate).is_some())
            && self.hold_bytes <= HOLD_MAX
            && self.vbr_quality <= 9
            && in_range(self.sample_rate)
    }

    /// The hold buffer the caller lends: `hold_bytes` for `info = hold`,
    /// else 0 [spec r05 §13.5, §14.4].
    pub const fn hold_len(&self) -> u32 {
        match self.info {
            Info::Hold => self.hold_bytes,
            _ => 0,
        }
    }
}

/// The range every codec of `encode_audio` checks a format record against
/// on arrival, and `sample_rate`'s domain: 1 … 768 000 [spec r05 §2.2,
/// §2.4, D-71].
pub const RATE_MAX: u32 = 768_000;

/// Whether `r` is inside 1 … [`RATE_MAX`] [spec r05 §2.2].
pub const fn in_range(r: u32) -> bool {
    r >= 1 && r <= RATE_MAX
}

/// The rate index of an admissible rate [spec r05 §1.1].
pub fn rate_index(r: u32) -> Option<usize> {
    RATES.iter().position(|&x| x == r)
}

/// The family of a rate index [spec r05 §1.1].
pub const fn family(ri: usize) -> Family {
    match ri / 3 {
        0 => Family::Mpeg1,
        1 => Family::Lsf,
        _ => Family::Mpeg25,
    }
}

/// The bitrate list of a family [spec r05 §4.5].
pub const fn bitrates(f: Family) -> &'static [u16; 14] {
    match f {
        Family::Mpeg1 => &BR_MPEG1,
        _ => &BR_LSF,
    }
}

/// `bitrate_index − 1` of a bitrate in a family [spec r05 §4.5].
pub fn bitrate_index(f: Family, br: u16) -> Option<usize> {
    bitrates(f).iter().position(|&x| x == br)
}

/// The cutoff `fc` in Hz from the per-channel bitrate `bpc`, 0 for none
/// [spec r05 §5.5, D-13, D-65].
pub fn cutoff_hz(bpc: u16) -> u32 {
    const BOUND: [u16; 14] = [8, 12, 16, 20, 24, 28, 32, 40, 48, 56, 64, 80, 96, 128];
    const FC: [u32; 14] = [
        3000, 4000, 5000, 6000, 7000, 8000, 10000, 11000, 13000, 14500, 15500, 17000, 18500, 20000,
    ];
    for i in 0..14 {
        if BOUND[i] >= bpc {
            return FC[i];
        }
    }
    0
}

/// A divisor known to be non-zero, as the type says: a 32-bit division by
/// a variable [spec r05 §4.1 rule 4] with no divide-by-zero path (a zero,
/// which the callers exclude, divides by 1).
pub fn nz(v: u32) -> NonZeroU32 {
    NonZeroU32::new(v).unwrap_or(NonZeroU32::MIN)
}

/// Terminal errors [spec r05 §2.8]. Either leaves no output on either port.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// `E_PARAM`: a value outside its domain, at construction only
    /// [spec r05 §2.4, D-73].
    Param = 1,
    /// `E_RATE_RANGE`: a format record before the first frame outside
    /// 1 … [`RATE_MAX`] (on arrival), or `fs` outside the MP3 rate set
    /// (when `fs` is fixed: not one of the nine, or, as
    /// [`FAMILY_REFUSAL`], outside `mp3_bitrate`'s family).
    RateRange = 2,
}

/// The code of the refusal at `fs` of a `cbr`/`abr` `mp3_bitrate` outside
/// the family of `fs`: `E_RATE_RANGE`, the one code of the check against the
/// MP3 rate set [spec r05 §2.2, §2.8, D-73; vectors V59, V61, V64]. r04
/// raised `E_PARAM` here; the owner's delegate's decision on r04 release
/// condition 5 (`questions.md`) made it `E_RATE_RANGE`, and `E_PARAM` is
/// now raised only at construction. Kept as one named constant so the
/// code of this refusal stays in one place.
pub const FAMILY_REFUSAL: Error = Error::RateRange;

/// A status code [spec r05 §2.8], in rank order: the non-terminal codes,
/// then the terminal ones (a terminal code is the last of its run).
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Code {
    RateChange = 1,
    PartialFrame = 2,
    HoldSpill = 3,
    Param = 4,
    RateRange = 5,
}

impl Code {
    /// The code's name as the spec writes it.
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

/// The status list reported so far [spec r05 §2.8]: each code at most once,
/// in rank order. It only ever grows at its end (see
/// [`Mp3Encoder::status`]), so a host may report it incrementally.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Status {
    codes: [Code; 4],
    len: u8,
}

impl Status {
    fn push(&mut self, c: Code) {
        self.codes[self.len as usize] = c;
        self.len += 1;
    }

    pub fn as_slice(&self) -> &[Code] {
        &self.codes[..self.len as usize]
    }
}

/// Non-terminal errors as bits, each raised once [spec r05 §2.8].
pub mod event {
    /// `E_RATE_CHANGE` [spec r05 §2.2].
    pub const RATE_CHANGE: u8 = 1 << 0;
    /// `E_HOLD_SPILL` [spec r05 §13.5].
    pub const HOLD_SPILL: u8 = 1 << 1;
    /// `E_PARTIAL_FRAME` [spec r05 §2.2].
    pub const PARTIAL_FRAME: u8 = 1 << 2;
}

/// The unit of work [`Mp3Encoder::step`] did [spec r05 §14.1].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Work {
    /// Nothing can be done: input is needed, or finished frames await
    /// pickup with the queue or window full, or everything is done.
    Idle,
    /// U0: frame start (block types) of frame `k`.
    Start { k: u32 },
    /// U1 (`half` 0) or U2 (`half` 1): analysis of granule `g`, channel `c`.
    Analysis { k: u32, g: u8, c: u8, half: u8 },
    /// U3: the model and stereo decision of frame `k`.
    Model { k: u32 },
    /// U4: set-up of granule `g`, channel `c`.
    Setup { k: u32, g: u8, c: u8 },
    /// U5: an outer-loop iteration's start.
    LoopStart { k: u32, g: u8, c: u8 },
    /// U6: one evaluation of `ok(gg)`.
    Probe { k: u32, g: u8, c: u8 },
    /// U7: the noise and bookkeeping of one outer iteration.
    Noise { k: u32, g: u8, c: u8 },
    /// U8: assembly of frame `k` (or, VBR/ABR, the decision to code it
    /// again with the CBR allocation, §9.7).
    Assemble { k: u32 },
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Start = 0,
    Analysis = 1,
    Model = 2,
    Setup = 3,
    LoopStart = 4,
    Probe = 5,
    Noise = 6,
    Assemble = 7,
    Done = 8,
}

/// A frame placed in the main-data sequence, awaiting emission.
#[derive(Clone, Copy)]
struct Pending {
    /// Header, CRC and side information.
    head: [u8; 38],
    head_len: u8,
    /// `A(k)`, the start of the frame's area.
    area: u64,
    /// `MD(k)`.
    md: u16,
}

impl Pending {
    const ZERO: Pending = Pending {
        head: [0; 38],
        head_len: 0,
        area: 0,
        md: 0,
    };
}

/// The encoder (about 48 KiB): build it in place with
/// [`Mp3Encoder::init`] on zeroed memory, or by value with
/// [`Mp3Encoder::new`].
pub struct Mp3Encoder {
    p: Params,
    // ── derived configuration ──
    nch: usize,
    rate: u32,
    /// Rate index into [`RATES`] and the tables.
    ri: usize,
    fam: Family,
    /// Granules per frame, 2 (MPEG-1) or 1.
    ngr: usize,
    /// Samples per frame, `576·ngr`.
    spf: u64,
    /// `SI` bytes.
    si: usize,
    /// Largest `main_data_begin`: 511 (MPEG-1) or 255 [spec r05 §9].
    resmax: u32,
    /// `bitrate_index − 1` of `mp3_bitrate` (CBR, ABR).
    bri: usize,
    /// Unpadded frame size by `bitrate_index − 1`, `floor(X_b / fs)`.
    sizes: [u16; 14],
    cut_l: usize,
    cut_s: usize,
    fc: u32,
    /// Header mode: 0 stereo, 1 joint, 3 mono.
    mode: u8,
    /// `floor(X/fs)` and `X mod fs` for `mp3_bitrate` [spec r05 §3.5].
    size_q: u32,
    size_r: u32,
    /// The fractional accumulator `rem` [spec r05 §3.5, D-66].
    size_acc: u32,

    // ── input [spec r05 §2.2, §2.3] ──
    started: bool,
    ended: bool,
    failed: u8,
    /// Non-terminal codes raised ([`event`] bits).
    raised: u8,
    part: [u8; IN_FRAME],
    part_len: u8,
    /// Conditioned samples by channel, `pc[n]` at `n & RING_MASK`.
    ring: [[i16; RING]; 2],
    /// Frames received (`N` once input has ended).
    n_in: u64,
    /// Frames to write `F`, known once input has ended [spec r05 §3.3].
    frames_total: u64,

    // ── frame pipeline ──
    phase: Phase,
    /// The frame in work.
    k: u64,
    /// `A(g0 − 1)` and `A(g0)` for the next frame's first granule g0.
    a_m1: bool,
    a_0: bool,
    bt: [u8; 2],
    /// Analysis position: granule, channel, half.
    ag: u8,
    ac: u8,
    half: u8,
    x: [[i16; 512]; 2],
    prev: [Subbands; 2],
    sb: Subbands,
    xr: [[[i32; 576]; 2]; 2],
    xmin: [[[u64; 39]; 2]; 2],
    psy: [PsyState; 2],
    ms: bool,
    pe: [[u32; 2]; 2],

    // ── allocation [spec r05 §9] ──
    /// Reservoir bytes at the frame start, `R`.
    res: u32,
    /// `rv` in bits.
    rv: i32,
    avail: i32,
    budget: [i32; 2],
    /// `MD` behind the CBR allocation of this pass (§9.1, or §9.7's recode).
    alloc_md: u32,
    /// VBR/ABR: the frame is being coded again with the CBR allocation.
    recode: bool,
    /// ABR controller `o`, `Ct`, `St` [spec r05 §9.7].
    abr_o: i32,
    abr_ct: u64,
    abr_st: u64,
    /// ABR nominal frame size, `floor(X/fs)`.
    nominal: u32,

    // ── the rate loops [spec r05 §10] ──
    qg: u8,
    qc: u8,
    lines: Lines,
    sf: [u8; 36],
    it: u8,
    cur_sfc: Sfc,
    hb: i32,
    lo: i32,
    hi: i32,
    probe_ix: [i16; 576],
    /// The final probe's result: gain, bits, choices.
    cur_gg: u8,
    cur_bits: u32,
    cur_choice: Choice,
    have_best: bool,
    best_over: u32,
    best_sum: u64,
    coded: [[Coded; 2]; 2],
    ix: [[[i16; 576]; 2]; 2],

    // ── bitstream [spec r05 §12] ──
    /// `A(k)` of the next frame.
    area_next: u64,
    md: [u8; MD_WIN],
    queue: [Pending; QUEUE],
    q_head: usize,
    q_len: usize,
    /// Queue entries (from the head) that are final.
    q_final: usize,
    /// The frame being picked up.
    obuf: [u8; FRAME_MAX],
    olen: usize,
    /// Audio frames emitted and their bytes; music CRC [spec r05 §13.2].
    emitted: u64,
    audio_bytes: u64,
    music_crc: u16,
}

/// What a finished frame is: its bytes are [`Mp3Encoder::frame`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FrameOut {
    /// Frame index k.
    pub index: u64,
    /// `pts = spf·k − 1057` in ticks of the sample rate [spec r05 §2.7, D-47].
    pub pts: i64,
}

impl Mp3Encoder {
    /// A new encoder, by value (about 48 KiB).
    pub fn new(p: Params) -> Result<Self, Error> {
        let mut e = Self::blank();
        e.init(p)?;
        Ok(e)
    }

    /// An encoder with every field zero, ready for [`Mp3Encoder::init`].
    pub const fn blank() -> Self {
        Self {
            p: Params::defaults(),
            nch: 0,
            rate: 0,
            ri: 0,
            fam: Family::Mpeg1,
            ngr: 2,
            spf: 1152,
            si: 0,
            resmax: 0,
            bri: 0,
            sizes: [0; 14],
            cut_l: 576,
            cut_s: 192,
            fc: 0,
            mode: 0,
            size_q: 0,
            size_r: 0,
            size_acc: 0,
            started: false,
            ended: false,
            failed: 0,
            raised: 0,
            part: [0; IN_FRAME],
            part_len: 0,
            ring: [[0; RING]; 2],
            n_in: 0,
            frames_total: 0,
            phase: Phase::Start,
            k: 0,
            a_m1: false,
            a_0: false,
            bt: [0; 2],
            ag: 0,
            ac: 0,
            half: 0,
            x: [[0; 512]; 2],
            prev: [[[0; 18]; 32]; 2],
            sb: [[0; 18]; 32],
            xr: [[[0; 576]; 2]; 2],
            xmin: [[[0; 39]; 2]; 2],
            psy: [PsyState::new(); 2],
            ms: false,
            pe: [[0; 2]; 2],
            res: 0,
            rv: 0,
            avail: 0,
            budget: [0; 2],
            alloc_md: 0,
            recode: false,
            abr_o: 0,
            abr_ct: 0,
            abr_st: 0,
            nominal: 0,
            qg: 0,
            qc: 0,
            lines: Lines::new(),
            sf: [0; 36],
            it: 0,
            cur_sfc: Sfc {
                sfc: 0,
                part2: 0,
                slen: [0; 4],
                nr: [0; 4],
            },
            hb: 0,
            lo: 0,
            hi: 0,
            probe_ix: [0; 576],
            cur_gg: 0,
            cur_bits: 0,
            cur_choice: Choice {
                big_values: 0,
                table: [0; 3],
                r0: 0,
                r1: 0,
                c1: 0,
                c1end: 0,
            },
            have_best: false,
            best_over: 0,
            best_sum: 0,
            coded: [[Coded::ZERO; 2]; 2],
            ix: [[[0; 576]; 2]; 2],
            area_next: 0,
            md: [0; MD_WIN],
            queue: [Pending::ZERO; QUEUE],
            q_head: 0,
            q_len: 0,
            q_final: 0,
            obuf: [0; FRAME_MAX],
            olen: 0,
            emitted: 0,
            audio_bytes: 0,
            music_crc: 0,
        }
    }

    /// (Re)initialise in place for `p`, or `E_PARAM` [spec r05 §2.4]. Every
    /// field that matters is written, so `self` may be zeroed memory.
    pub fn init(&mut self, p: Params) -> Result<(), Error> {
        if !p.valid() {
            return Err(Error::Param);
        }
        self.p = p;
        self.nch = p.channels as usize;
        self.rate = p.sample_rate;
        self.started = false;
        self.ended = false;
        self.failed = 0;
        self.raised = 0;
        self.part = [0; IN_FRAME];
        self.part_len = 0;
        for c in 0..2 {
            self.ring[c] = [0; RING];
            self.x[c] = [0; 512];
            self.prev[c] = [[0; 18]; 32];
            self.psy[c] = PsyState::new();
        }
        self.n_in = 0;
        self.frames_total = 0;
        self.phase = Phase::Start;
        self.k = 0;
        self.a_m1 = false;
        self.a_0 = false;
        self.bt = [0; 2];
        self.ag = 0;
        self.ac = 0;
        self.half = 0;
        self.ms = false;
        self.pe = [[0; 2]; 2];
        self.res = 0;
        self.rv = 0;
        self.avail = 0;
        self.budget = [0; 2];
        self.alloc_md = 0;
        self.recode = false;
        self.abr_o = 0;
        self.abr_ct = 0;
        self.abr_st = 0;
        self.qg = 0;
        self.qc = 0;
        self.coded = [[Coded::ZERO; 2]; 2];
        self.area_next = 0;
        self.md = [0; MD_WIN];
        self.q_head = 0;
        self.q_len = 0;
        self.q_final = 0;
        self.olen = 0;
        self.emitted = 0;
        self.audio_bytes = 0;
        self.music_crc = 0;
        self.configure();
        Ok(())
    }

    /// Derive the rate-dependent configuration from `self.rate`. Before `fs`
    /// is fixed the rate may be any of 1 … 768 000 and this configuration is
    /// provisional (index 0); once fixed, `fs` has passed the check of
    /// [spec r05 §2.2] and this is the configuration the frames use.
    fn configure(&mut self) {
        let ri = rate_index(self.rate).unwrap_or(0);
        let fs = nz(RATES[ri]);
        self.ri = ri;
        self.fam = family(ri);
        let lsf = self.fam != Family::Mpeg1;
        self.ngr = if lsf { 1 } else { 2 };
        self.spf = 576 * self.ngr as u64;
        self.si = bits::si_len(lsf, self.nch);
        self.resmax = if lsf { 255 } else { 511 };
        // X = 144000·br (MPEG-1) or 72000·br; one 32-bit division per
        // bitrate at set-up [spec r05 §3.5, §4.1 rule 4].
        let xf: u32 = if lsf { 72_000 } else { 144_000 };
        let brs = bitrates(self.fam);
        for (size, &br) in self.sizes.iter_mut().zip(brs) {
            *size = (xf * br as u32 / fs) as u16;
        }
        self.bri = bitrate_index(self.fam, self.p.bitrate).unwrap_or(0);
        let x = xf * self.p.bitrate as u32;
        self.size_q = x / fs;
        self.size_r = x % fs;
        self.size_acc = 0;
        self.nominal = self.size_q;
        let bpc = match self.p.rate_control {
            RateControl::Vbr => VBR_BPC[self.p.vbr_quality as usize],
            _ => (self.p.bitrate as u32 / nz(self.nch as u32)) as u16,
        };
        self.fc = cutoff_hz(bpc);
        if self.fc == 0 {
            self.cut_l = 576;
            self.cut_s = 192;
        } else {
            self.cut_l = (self.fc * 1152 / fs).min(576) as usize;
            self.cut_s = (self.fc * 384 / fs).min(192) as usize;
        }
        self.mode = if self.nch == 1 {
            3
        } else if self.p.stereo == Stereo::Joint {
            1
        } else {
            0
        };
    }

    // ── status ────────────────────────────────────────────────────────

    pub const fn params(&self) -> &Params {
        &self.p
    }

    /// The terminal error, if any.
    pub fn failed(&self) -> Option<Error> {
        match self.failed {
            1 => Some(Error::Param),
            2 => Some(Error::RateRange),
            _ => None,
        }
    }

    /// Raised non-terminal codes ([`event`] bits), whether reported yet or
    /// not.
    pub const fn raised(&self) -> u8 {
        self.raised
    }

    /// The status list to report now [spec r05 §2.8, D-70, D-72]: the
    /// non-terminal codes in rank order (`E_RATE_CHANGE`, `E_PARTIAL_FRAME`,
    /// `E_HOLD_SPILL`), then the terminal code, if any. The spill's report
    /// waits for the end of input (rule 4), so the list only grows at its
    /// end: `E_RATE_CHANGE` arises only before the end, `E_PARTIAL_FRAME`
    /// only at it, and a terminal code is the last code of its run. The list
    /// is therefore a function of the parameters and the input alone,
    /// whatever the step timing, record slicing or emission timing.
    pub fn status(&self) -> Status {
        let mut s = Status {
            codes: [Code::RateChange; 4],
            len: 0,
        };
        if self.raised & event::RATE_CHANGE != 0 {
            s.push(Code::RateChange);
        }
        if self.raised & event::PARTIAL_FRAME != 0 {
            s.push(Code::PartialFrame);
        }
        if self.raised & event::HOLD_SPILL != 0 && self.ended {
            s.push(Code::HoldSpill);
        }
        match self.failed() {
            Some(Error::Param) => s.push(Code::Param),
            Some(Error::RateRange) => s.push(Code::RateRange),
            None => {}
        }
        s
    }

    fn raise(&mut self, bit: u8) {
        self.raised |= bit;
    }

    /// The host's file sink spilled [spec r05 §13.5]: raises `E_HOLD_SPILL`,
    /// reported once the input has ended (D-70).
    pub fn spilled(&mut self) {
        self.raise(event::HOLD_SPILL);
    }

    /// The encode's sample rate: final once the first frame has taken its
    /// place or input has ended [spec r05 §2.2].
    pub const fn rate(&self) -> u32 {
        self.rate
    }

    /// Coded channels.
    pub const fn channels(&self) -> u8 {
        self.nch as u8
    }

    /// Samples per frame, `spf` [spec r05 §0.3].
    pub const fn samples_per_frame(&self) -> u64 {
        self.spf
    }

    /// Input has ended (or a `stop` rate change ended it).
    pub const fn input_ended(&self) -> bool {
        self.ended
    }

    /// Output can begin: the rate is fixed (first frame or end).
    pub fn rate_fixed(&self) -> bool {
        (self.started || self.ended) && self.failed == 0
    }

    /// Every frame has been encoded and picked up.
    pub fn finished(&self) -> bool {
        self.failed == 0 && self.phase == Phase::Done && self.q_len == 0 && self.olen == 0
    }

    /// Input frames taken so far (`N` once ended).
    pub const fn samples(&self) -> u64 {
        self.n_in
    }

    // ── input [spec r05 §2.2] ─────────────────────────────────────────

    /// A format record [spec r05 §2.2, D-1, D-2, D-71]. Before the first
    /// frame takes its place, a record is checked on arrival only against
    /// 1 … 768 000 (outside: `E_RATE_RANGE`, terminal, at once, pending bytes
    /// discarded without a code); inside, it states the provisional `fs`,
    /// checked against the MP3 set and family only when `fs` is fixed.
    /// After the first frame, a different rate is `E_RATE_CHANGE` and, with
    /// `stop`, the end of input.
    pub fn set_rate(&mut self, r: u32) {
        if self.failed != 0 || self.ended {
            return;
        }
        if !self.started {
            if !in_range(r) {
                self.failed = Error::RateRange as u8;
                self.part_len = 0;
                return;
            }
            self.rate = r;
            return;
        }
        if r == self.rate {
            return;
        }
        self.raise(event::RATE_CHANGE);
        if self.p.rate_change == RateChange::Stop {
            self.end_input();
        }
    }

    /// How many more input frames the look-ahead ring can take now.
    pub fn room(&self) -> u64 {
        if self.failed != 0 || self.ended || !self.started {
            return u64::MAX;
        }
        let limit = self.spf * self.k + RING as u64;
        limit.saturating_sub(self.n_in)
    }

    /// Feed audio bytes, in any split: a frame takes its place at its fourth
    /// byte, and pending bytes carry across calls and across format records
    /// [spec r05 §2.2, D-63]. Returns the bytes taken: all of them unless
    /// the look-ahead ring is full, when the caller runs
    /// [`Mp3Encoder::step`] and offers the rest again. After the end or a
    /// terminal error input is discarded (all taken).
    pub fn push(&mut self, input: &[u8]) -> usize {
        if self.failed != 0 || self.ended {
            return input.len();
        }
        let mut used = 0;
        while used < input.len() {
            if self.part_len == 0 && self.room() == 0 {
                break;
            }
            let need = IN_FRAME - self.part_len as usize;
            let n = need.min(input.len() - used);
            let at = self.part_len as usize;
            self.part[at..at + n].copy_from_slice(&input[used..used + n]);
            self.part_len += n as u8;
            used += n;
            if self.part_len as usize == IN_FRAME {
                self.part_len = 0;
                let f = self.part;
                let l = i16::from_le_bytes([f[0], f[1]]) as i32;
                let r = i16::from_le_bytes([f[2], f[3]]) as i32;
                if !self.started {
                    // `fs` is fixed and checked, once [spec r05 §2.2,
                    // D-71]; a refusal discards this frame with the rest.
                    if let Err(e) = self.p.check_fs(self.rate) {
                        self.failed = e as u8;
                        return input.len();
                    }
                    self.started = true;
                    self.configure();
                }
                let i = (self.n_in as usize) & RING_MASK;
                if self.nch == 1 {
                    // Floor mean [spec r05 §2.3, D-3].
                    self.ring[0][i] = ((l + r) >> 1) as i16;
                } else {
                    self.ring[0][i] = l as i16;
                    self.ring[1][i] = r as i16;
                }
                self.n_in += 1;
            }
        }
        used
    }

    /// End of input [spec r05 §2.2]: step 1, 1–3 pending bytes are
    /// discarded with `E_PARTIAL_FRAME`; step 2, with no frame, `fs` is
    /// fixed and checked (a refusal follows `E_PARTIAL_FRAME`, D-72); `F` is
    /// now known; the remaining frames read silence past `N`
    /// [spec r05 §3.3, §3.4].
    pub fn end_input(&mut self) {
        if self.failed != 0 || self.ended {
            return;
        }
        if self.part_len != 0 {
            self.part_len = 0;
            self.raise(event::PARTIAL_FRAME);
        }
        self.ended = true;
        if !self.started {
            if let Err(e) = self.p.check_fs(self.rate) {
                self.failed = e as u8;
                return;
            }
            self.configure();
        }
        // F = max(2, ceil((N + 1057)/spf)) by comparison [spec r05 §3.3, D-67].
        let need = self.n_in + DT as u64;
        let mut f = self.k.max(2);
        while self.spf * f < need {
            f += 1;
        }
        self.frames_total = f;
    }

    /// Frames written, `F` (known once input has ended).
    pub const fn frames_total(&self) -> u64 {
        self.frames_total
    }

    /// `pc[n]` for channel c, 0 outside `0 … N−1` [spec r05 §2.3].
    #[inline]
    fn pc(&self, c: usize, n: i64) -> i32 {
        if n < 0 || n as u64 >= self.n_in {
            0
        } else {
            self.ring[c][(n as usize) & RING_MASK] as i32
        }
    }

    /// `E(q)` [spec r05 §6.1, D-14].
    fn seg_energy(&self, q: i64) -> i64 {
        let lo = 64 * q - 240;
        let mut e = 0i64;
        for c in 0..self.nch {
            let mut prev = self.pc(c, lo - 1);
            for n in lo..lo + 64 {
                let v = self.pc(c, n);
                let d = (v - prev) as i64;
                e += d * d;
                prev = v;
            }
        }
        e
    }

    /// `A(g)` [spec r05 §6.1, D-15].
    fn attack(&self, g: i64) -> bool {
        if g < 0 {
            return false;
        }
        let mut hist = [0i64; 4];
        for (i, h) in hist.iter_mut().enumerate() {
            // E(9g − 4 + i), i = 0 … 3.
            *h = self.seg_energy(9 * g - 4 + i as i64);
        }
        for q in 9 * g..9 * g + 9 {
            let e = self.seg_energy(q);
            let prev4 = hist[0] + hist[1] + hist[2] + hist[3];
            if e > (1 << 20) && e > 2 * prev4 {
                return true;
            }
            hist = [hist[1], hist[2], hist[3], e];
        }
        false
    }

    /// Block type from `A(g−1), A(g), A(g+1)` [spec r05 §6.2, D-16, D-17].
    fn block_type(am1: bool, a0: bool, a1: bool) -> u8 {
        if a0 || (am1 && a1) {
            2
        } else if a1 {
            1
        } else if am1 {
            3
        } else {
            0
        }
    }

    // ── work [spec r05 §14.1] ─────────────────────────────────────────

    /// Whether frame `k` can start: its look-ahead is in (deciding granule
    /// g needs input up to sample 576g + 911, §6.2), or input has ended and
    /// `k < F` [spec r05 §3.3].
    fn can_start(&self) -> bool {
        if self.ended {
            self.k < self.frames_total
        } else {
            let g_last = self.ngr as u64 * (self.k + 1) - 1;
            self.started && self.n_in >= 576 * g_last + 912
        }
    }

    /// `MD` of a frame of `size` bytes [spec r05 §3.5].
    fn md_of(&self, size: u32) -> u32 {
        size - 4 - if self.p.crc { 2 } else { 0 } - self.si as u32
    }

    /// `size(k)` and `padding_bit` of the CBR frame in work, without
    /// advancing the accumulator [spec r05 §3.5, D-9, D-66].
    fn peek_size(&self) -> (u32, u8) {
        let fs = RATES[self.ri];
        if self.size_acc + self.size_r >= fs {
            (self.size_q + 1, 1)
        } else {
            (self.size_q, 0)
        }
    }

    fn advance_size(&mut self) {
        let fs = RATES[self.ri];
        let acc = self.size_acc + self.size_r;
        self.size_acc = if acc >= fs { acc - fs } else { acc };
    }

    /// Run exactly one unit of work, or none [spec r05 §14.1, D-60].
    pub fn step(&mut self) -> Work {
        if self.failed != 0 {
            return Work::Idle;
        }
        let k = self.k as u32;
        let (g, c) = (self.qg, self.qc);
        match self.phase {
            Phase::Start => {
                let oldest = if self.q_len > 0 {
                    self.queue[self.q_head].area
                } else {
                    self.area_next
                };
                if self.q_len >= QUEUE - 1
                    || self.area_next + FRAME_MAX as u64 - oldest > MD_WIN as u64
                {
                    return Work::Idle;
                }
                if !self.can_start() {
                    if self.ended {
                        // Every frame is placed: all are final.
                        self.phase = Phase::Done;
                        self.q_final = self.q_len;
                    }
                    return Work::Idle;
                }
                self.frame_start();
                self.ag = 0;
                self.ac = 0;
                self.half = 0;
                self.phase = Phase::Analysis;
                Work::Start { k }
            }
            Phase::Analysis => {
                let (ag, ac, half) = (self.ag, self.ac, self.half);
                self.analyse(ag as usize, ac as usize, half);
                if half == 0 {
                    self.half = 1;
                } else {
                    self.half = 0;
                    if (ac as usize) + 1 < self.nch {
                        self.ac += 1;
                    } else if (ag as usize) + 1 < self.ngr {
                        self.ag += 1;
                        self.ac = 0;
                    } else {
                        self.phase = Phase::Model;
                    }
                }
                Work::Analysis {
                    k,
                    g: ag,
                    c: ac,
                    half,
                }
            }
            Phase::Model => {
                self.model();
                self.begin_alloc(false);
                self.phase = Phase::Setup;
                Work::Model { k }
            }
            Phase::Setup => {
                self.setup();
                self.phase = Phase::LoopStart;
                Work::Setup { k, g, c }
            }
            Phase::LoopStart => {
                // §10.4 for the current sf; the search range of §10.5.
                self.cur_sfc =
                    quant::scalefac_compress(self.fam != Family::Mpeg1, &self.lines, &self.sf);
                self.hb = self.budget[c as usize] - self.cur_sfc.part2 as i32;
                self.lo = 0;
                self.hi = 255;
                self.phase = Phase::Probe;
                Work::LoopStart { k, g, c }
            }
            Phase::Probe => {
                self.probe();
                Work::Probe { k, g, c }
            }
            Phase::Noise => {
                self.noise_step();
                Work::Noise { k, g, c }
            }
            Phase::Assemble => {
                if self.p.rate_control != RateControl::Cbr
                    && !self.recode
                    && self.vbr_fit().is_none()
                {
                    // No bitrate holds the frame: code it again with the
                    // CBR allocation at index 14 [spec r05 §9.7, D-57].
                    self.begin_alloc(true);
                    self.phase = Phase::Setup;
                    return Work::Assemble { k };
                }
                self.assemble();
                self.k += 1;
                self.phase = Phase::Start;
                if self.ended && self.k >= self.frames_total {
                    self.q_final = self.q_len;
                    self.phase = Phase::Done;
                }
                Work::Assemble { k }
            }
            Phase::Done => Work::Idle,
        }
    }

    /// U0: block types of the frame's granules [spec r05 §6].
    fn frame_start(&mut self) {
        let ngr = self.ngr;
        let g0 = (ngr as u64 * self.k) as i64;
        if self.k == 0 {
            self.a_m1 = false;
            self.a_0 = self.attack(0);
        }
        // att = A(g0 − 1), A(g0), A(g0 + 1) … A(g0 + ngr).
        let mut att = [false; 4];
        att[0] = self.a_m1;
        att[1] = self.a_0;
        for i in 1..=ngr {
            att[i + 1] = self.attack(g0 + i as i64);
        }
        for i in 0..ngr {
            self.bt[i] = Self::block_type(att[i], att[i + 1], att[i + 2]);
        }
        self.a_m1 = att[ngr];
        self.a_0 = att[ngr + 1];
    }

    /// U1 (`half` 0: slots 0 … 8) or U2 (`half` 1: slots 9 … 17, then §5.2,
    /// §5.3, §5.4, §5.5) of granule `gi`, channel `c` [spec r05 §5].
    fn analyse(&mut self, gi: usize, c: usize, half: u8) {
        let g = (self.ngr as u64 * self.k) as i64 + gi as i64;
        let t0 = if half == 0 { 0 } else { 9 };
        for tau in t0..t0 + 9 {
            let t = 18 * g + tau as i64;
            let mut pcm = [0i16; 32];
            for (j, v) in pcm.iter_mut().enumerate() {
                *v = self.pc(c, 32 * t + j as i64) as i16;
            }
            let mut s = [0i32; 32];
            analysis::polyphase_slot(&mut self.x[c], &pcm, &mut s);
            for (row, &v) in self.sb.iter_mut().zip(&s) {
                row[tau] = v;
            }
        }
        if half == 1 {
            analysis::invert(&mut self.sb);
            analysis::mdct_granule(
                &self.prev[c],
                &self.sb,
                self.bt[gi],
                self.cut_l,
                self.cut_s,
                &mut self.xr[gi][c],
            );
            self.prev[c] = self.sb;
        }
    }

    /// U3 [spec r05 §7, §8].
    fn model(&mut self) {
        for gi in 0..self.ngr {
            for c in 0..self.nch {
                psy::allowed_noise(
                    &self.xr[gi][c],
                    self.bt[gi],
                    self.ri,
                    &mut self.psy[c],
                    &mut self.xmin[gi][c],
                );
            }
        }
        self.ms =
            self.nch == 2 && self.p.stereo == Stereo::Joint && psy::choose_ms(&self.xr, self.ngr);
        if self.ms {
            for gi in 0..self.ngr {
                let n = if self.bt[gi] == 2 { 39 } else { 22 };
                psy::to_ms(&mut self.xr[gi], &mut self.xmin[gi], n);
            }
        }
    }

    /// The frame's allocation pass: `rv = 8R` and the `MD` behind the CBR
    /// budget (§9.1, or index 14 unpadded for §9.7's second coding).
    fn begin_alloc(&mut self, recode: bool) {
        self.recode = recode;
        self.rv = 8 * self.res as i32;
        self.alloc_md = if recode {
            self.md_of(self.sizes[13] as u32)
        } else {
            self.md_of(self.peek_size().0)
        };
        self.qg = 0;
        self.qc = 0;
    }

    /// U4: for the first channel of a granule, §9.2 and the budgets (§9.3,
    /// §9.4, or §9.6); then §10.1 for this channel and the outer loop's
    /// start [spec r05 §14.1].
    fn setup(&mut self) {
        let (g, c) = (self.qg as usize, self.qc as usize);
        let bt = self.bt[g];
        if c == 0 {
            for cc in 0..self.nch {
                self.pe[g][cc] = psy::pe(&self.xr[g][cc], &self.xmin[g][cc], bt, self.ri);
            }
            if self.p.rate_control == RateControl::Cbr || self.recode {
                self.cbr_budget(g);
            } else {
                let kf = match self.p.rate_control {
                    RateControl::Vbr => VK[self.p.vbr_quality as usize],
                    _ => self.abr_k(),
                };
                for cc in 0..self.nch {
                    // B = min(4095, (pe·K) >> 8) [spec r05 §9.6, D-56].
                    let b = (self.pe[g][cc] as u64 * kf as u64) >> 8;
                    self.budget[cc] = b.min(quant::P23_MAX as u64) as i32;
                }
            }
        }
        self.lines.load(&self.xr[g][c], bt, self.ri);
        self.sf = [0; 36];
        self.it = 0;
        self.have_best = false;
        self.best_over = 0;
        self.best_sum = 0;
    }

    /// The ABR `K` from the controller's `o` [spec r05 §9.7, D-58].
    fn abr_k(&self) -> u32 {
        let o = self.abr_o;
        let base = (256 * M8[o.rem_euclid(8) as usize]) >> 16;
        let sh = o.div_euclid(8);
        if sh >= 0 {
            base << sh
        } else {
            base >> (-sh)
        }
    }

    /// Granule target and channel split [spec r05 §9.1, §9.3, §9.4, D-25,
    /// D-26].
    fn cbr_budget(&mut self, gi: usize) {
        // Mb = 8·MD/ngr bits per granule.
        let mb = (8 * self.alloc_md / nz(self.ngr as u32)) as i32;
        let rv = self.rv;
        let avail = rv + mb;
        let d: u32 = self.pe[gi][..self.nch].iter().sum();
        let di = d as i64;
        let mut t: i64 = if di > mb as i64 {
            mb as i64 + (rv as i64).min(di - mb as i64)
        } else {
            mb as i64 - ((mb / 8) as i64).min(mb as i64 - di)
        };
        if gi + 1 == self.ngr {
            let cap = if self.p.reservoir {
                8 * self.resmax as i32
            } else {
                0
            };
            t = t.max((avail - cap) as i64);
        }
        t = t.min(avail as i64);
        let t = t as i32;
        self.avail = avail;
        if self.nch == 1 {
            self.budget[0] = t.min(quant::P23_MAX);
        } else {
            // T0 = floor(T·pe[0]/D): 32-bit (T < 2^14, pe < 2^16).
            let t0 = if d > 0 {
                (t as u32 * self.pe[gi][0] / nz(d)) as i32
            } else {
                t / 2
            };
            let t1 = t - t0;
            self.budget[0] = t0.min(quant::P23_MAX);
            self.budget[1] = t1.min(quant::P23_MAX);
        }
    }

    /// U6: one evaluation of `ok(gg)` [spec r05 §10.5, D-32]: a step of the
    /// binary search, or the final probe at `lo`.
    fn probe(&mut self) {
        let bt = self.bt[self.qg as usize];
        if self.lo < self.hi {
            let mid = (self.lo + self.hi) >> 1;
            let ok = quant::ok(
                &self.lines,
                &self.sf,
                self.hb,
                mid,
                bt,
                self.ri,
                &mut self.probe_ix,
            );
            if ok.is_some() {
                self.hi = mid;
            } else {
                self.lo = mid + 1;
            }
            return;
        }
        match quant::ok(
            &self.lines,
            &self.sf,
            self.hb,
            self.lo,
            bt,
            self.ri,
            &mut self.probe_ix,
        ) {
            Some((bits, ch)) => {
                self.cur_gg = self.lo as u8;
                self.cur_bits = bits;
                self.cur_choice = ch;
            }
            None => {
                // Every ix 0, the all-zero granule's count (0), gain 255;
                // the noise of §10.3 from these zero values (Q3).
                self.probe_ix = [0; 576];
                let (bits, ch) = quant::count_bits(&self.probe_ix, bt, self.ri);
                self.cur_gg = 255;
                self.cur_bits = bits;
                self.cur_choice = ch;
            }
        }
        self.phase = Phase::Noise;
    }

    /// U7: §10.3 and the bookkeeping of one outer iteration
    /// [spec r05 §10.6, D-33].
    fn noise_step(&mut self) {
        let (g, c) = (self.qg as usize, self.qc as usize);
        let nz = quant::noise(
            &self.lines,
            self.cur_gg as i32,
            &self.sf,
            &self.probe_ix,
            &self.xmin[g][c],
        );
        if !self.have_best
            || nz.n_over < self.best_over
            || (nz.n_over == self.best_over && nz.over_sum < self.best_sum)
        {
            self.have_best = true;
            self.best_over = nz.n_over;
            self.best_sum = nz.over_sum;
            self.coded[g][c] = Coded {
                gg: self.cur_gg,
                sfc: self.cur_sfc,
                bits: self.cur_bits,
                choice: self.cur_choice,
                sf: self.sf,
                budget: self.budget[c],
            };
            self.ix[g][c] = self.probe_ix;
        }
        if !(nz.n_over == 0 || self.it == quant::MAX_ITER - 1) && self.amplify(&nz.over) {
            self.it += 1;
            self.phase = Phase::LoopStart;
            return;
        }
        self.end_gc();
    }

    /// `sf' = sf + 1` in every over band, unless a stop rule of §10.6
    /// holds; whether the loop goes on.
    fn amplify(&mut self, over: &[bool; 36]) -> bool {
        let l = &self.lines;
        let mut next = self.sf;
        for b in 0..l.nsf {
            if over[b] {
                next[b] += 1;
            }
        }
        let mut all = true;
        for (b, &n) in next.iter().enumerate().take(l.nsf) {
            if n > quant::sf_limit(l, b) {
                return false;
            }
            if n == 0 {
                all = false;
            }
        }
        if all {
            return false;
        }
        let s = quant::scalefac_compress(self.fam != Family::Mpeg1, l, &next);
        if s.part2 as i32 > self.budget[self.qc as usize] {
            return false;
        }
        self.sf = next;
        true
    }

    /// A granule-channel is coded: the next one, or the frame's assembly.
    fn end_gc(&mut self) {
        let (g, c) = (self.qg as usize, self.qc as usize);
        if c + 1 < self.nch {
            self.qc += 1;
            self.phase = Phase::Setup;
            return;
        }
        // rv = avail − used [spec r05 §9.4].
        let used: u32 = (0..self.nch)
            .map(|cc| self.coded[g][cc].part2_3_length())
            .sum();
        self.rv = self.avail - used as i32;
        if g + 1 < self.ngr {
            self.qg += 1;
            self.qc = 0;
            self.phase = Phase::Setup;
        } else {
            self.phase = Phase::Assemble;
        }
    }

    /// The frame's main-data bits.
    fn frame_bits(&self) -> u32 {
        let mut bits = 0;
        for g in 0..self.ngr {
            for c in 0..self.nch {
                bits += self.coded[g][c].part2_3_length();
            }
        }
        bits
    }

    /// The VBR/ABR frame's bitrate index (0-based): the smallest whose
    /// unpadded `MD` plus the reservoir holds the frame [spec r05 §9.7,
    /// D-57].
    fn vbr_fit(&self) -> Option<usize> {
        let need = self.frame_bits().div_ceil(8);
        let r = if self.p.reservoir { self.res } else { 0 };
        (0..14).find(|&b| self.md_of(self.sizes[b] as u32) + r >= need)
    }

    /// U8 [spec r05 §9.5, §9.7, §12]: side information, main-data placement,
    /// `R` for the next frame, emission of final frames, the ABR update.
    fn assemble(&mut self) {
        let (size, pad, bri) = if self.p.rate_control == RateControl::Cbr {
            let (size, pad) = self.peek_size();
            self.advance_size();
            (size, pad, self.bri)
        } else {
            // One always fits after the second coding [spec r05 §9.7].
            let b = self.vbr_fit().unwrap_or(13);
            (self.sizes[b] as u32, 0, b)
        };
        let md = self.md_of(size);
        let area = self.area_next;
        let r = self.res as u64;
        // Open this frame's area (unclaimed bytes are zero).
        for i in 0..md as usize {
            self.md[((area as usize) + i) & MD_MASK] = 0;
        }
        // Main data from A(k) − R: granule 0 ch 0, ch 1, granule 1 ch 0, ch 1.
        let start = area - r;
        let nbytes = {
            let mut w = RingWriter::new(&mut self.md, start);
            for gi in 0..self.ngr {
                for c in 0..self.nch {
                    bits::main_data(
                        &mut w,
                        &self.coded[gi][c],
                        &self.ix[gi][c],
                        self.bt[gi],
                        self.ri,
                    );
                }
            }
            let n = (w.bits() + 7) >> 3;
            w.finish();
            n
        };
        let end = start + nbytes;
        debug_assert!(end <= area + md as u64, "spec r05 §9.5: left ≥ 0");
        let left = (area + md as u64).saturating_sub(end);
        self.res = if self.p.reservoir {
            (left as u32).min(self.resmax)
        } else {
            0
        };
        // Header, CRC and side information.
        let mut head = [0u8; 38];
        let h = Header {
            family: self.fam,
            crc: self.p.crc,
            bitrate_index: bri as u8 + 1,
            sfi: (self.ri % 3) as u8,
            padding: pad,
            mode: self.mode,
            mode_ext: if self.ms { 2 } else { 0 },
        };
        head[..4].copy_from_slice(&h.bytes());
        let si_at = if self.p.crc { 6 } else { 4 };
        let si = self.si;
        bits::side_info(
            &mut head[si_at..si_at + si],
            self.fam != Family::Mpeg1,
            self.nch,
            r as u32,
            &self.bt,
            &self.coded,
        );
        if self.p.crc {
            let c1 = bits::crc_8005(0xFFFF, &head[2..4]);
            let c2 = bits::crc_8005(c1, &head[6..6 + si]);
            head[4..6].copy_from_slice(&c2.to_be_bytes());
        }
        let slot = (self.q_head + self.q_len) % QUEUE;
        self.queue[slot] = Pending {
            head,
            head_len: (si_at + si) as u8,
            area,
            md: md as u16,
        };
        self.q_len += 1;
        self.area_next = area + md as u64;
        // Final: every frame no later frame can still write into:
        // A(i) + MD(i) ≤ A(k+1) − resmax [spec r05 §12.5].
        while self.q_final < self.q_len {
            let p = &self.queue[(self.q_head + self.q_final) % QUEUE];
            if p.area + p.md as u64 + self.resmax as u64 <= self.area_next {
                self.q_final += 1;
            } else {
                break;
            }
        }
        // The ABR controller [spec r05 §9.7, D-58].
        if self.p.rate_control == RateControl::Abr {
            let nominal = self.nominal as u64;
            self.abr_ct += nominal;
            self.abr_st += size as u64;
            if self.abr_st > self.abr_ct + nominal {
                self.abr_o = (self.abr_o - 1).max(-ABR_O);
            } else if self.abr_st + nominal < self.abr_ct {
                self.abr_o = (self.abr_o + 1).min(ABR_O);
            }
        }
    }

    // ── output ────────────────────────────────────────────────────────

    /// The next finished audio frame, if any: its index and pts; the bytes
    /// are [`Mp3Encoder::frame`] until [`Mp3Encoder::release`].
    pub fn next_frame(&mut self) -> Option<FrameOut> {
        if self.olen == 0 {
            if self.q_final == 0 {
                return None;
            }
            let p = self.queue[self.q_head];
            let hl = p.head_len as usize;
            self.obuf[..hl].copy_from_slice(&p.head[..hl]);
            for i in 0..p.md as usize {
                self.obuf[hl + i] = self.md[((p.area as usize) + i) & MD_MASK];
            }
            self.olen = hl + p.md as usize;
            self.music_crc = bits::crc_a001(self.music_crc, &self.obuf[..self.olen]);
            self.audio_bytes += self.olen as u64;
            self.q_head = (self.q_head + 1) % QUEUE;
            self.q_len -= 1;
            self.q_final -= 1;
        }
        Some(FrameOut {
            index: self.emitted,
            pts: (self.spf * self.emitted) as i64 - DT,
        })
    }

    /// The bytes of the frame [`Mp3Encoder::next_frame`] returned.
    pub fn frame(&self) -> &[u8] {
        &self.obuf[..self.olen]
    }

    /// Done with the current frame.
    pub fn release(&mut self) {
        if self.olen != 0 {
            self.olen = 0;
            self.emitted += 1;
        }
    }

    /// Audio frames picked up so far and their bytes.
    pub const fn emitted(&self) -> (u64, u64) {
        (self.emitted, self.audio_bytes)
    }

    /// The Info/Xing frame's bitrate index (0-based) and size
    /// [spec r05 §13.1, D-40].
    fn info_index(&self) -> (usize, u32) {
        let need = (4 + self.si + 156) as u16;
        if self.p.rate_control == RateControl::Cbr && self.sizes[self.bri] >= need {
            return (self.bri, self.sizes[self.bri] as u32);
        }
        let b = (0..14).find(|&b| self.sizes[b] >= need).unwrap_or(13);
        (b, self.sizes[b] as u32)
    }

    /// The Info/Xing frame's size for this stream [spec r05 §13.1].
    pub fn info_size(&self) -> usize {
        self.info_index().1 as usize
    }

    /// Whether the full form needs the seek table gathered from the held
    /// frames (VBR, ABR) [spec r05 §13.2].
    pub fn needs_seek_scan(&self) -> bool {
        self.p.rate_control != RateControl::Cbr
    }

    /// A seek-table scan over the held audio frames [spec r05 §13.2, D-59].
    pub fn seek_begin(&self) -> SeekScan {
        SeekScan {
            pos: 0,
            j: 0,
            i: 0,
            table: [0; 100],
        }
    }

    /// Gather up to [`SEEK_SLICE`] frames of the seek table from `held`
    /// (the audio frames, back to back, from frame 0) [spec r05 §13.2,
    /// §14.1 U9]. Whether the table is complete. Needs every frame picked
    /// up.
    pub fn seek_step(&self, s: &mut SeekScan, held: &[u8]) -> bool {
        let f = self.frames_total;
        let info = self.info_size() as u64;
        let total = info + self.audio_bytes;
        let mut n = 0;
        while s.i < 100 && n < SEEK_SLICE {
            // Entries i with j = floor(i·F/100) = s.j: i·F < 100·(j + 1).
            let off = info + s.pos as u64;
            while s.i < 100 && (s.i as u64) * f < 100 * (s.j as u64 + 1) {
                // min(255, floor(256·off/total)) by 9 compare-and-set steps.
                let mut v = 0u64;
                let mut b = 9;
                while b > 0 {
                    b -= 1;
                    if (v | (1 << b)) * total <= 256 * off {
                        v |= 1 << b;
                    }
                }
                s.table[s.i as usize] = v.min(255) as u8;
                s.i += 1;
            }
            if s.i >= 100 {
                break;
            }
            // Advance past frame j: its size from its header.
            let at = s.pos as usize;
            if at + 3 > held.len() {
                break;
            }
            let b2 = held[at + 2];
            let bi = ((b2 >> 4) as usize).clamp(1, 14);
            let pad = ((b2 >> 1) & 1) as u32;
            s.pos += self.sizes[bi - 1] as u32 + pad;
            s.j += 1;
            n += 1;
        }
        s.i >= 100
    }

    /// Write the Info/Xing frame of `form` into `out` (≥ [`FRAME_MAX`]
    /// bytes); its size [spec r05 §13]. The full form needs every frame
    /// picked up and, for VBR and ABR, the finished seek scan.
    pub fn info_frame(&self, form: InfoForm, seek: Option<&SeekScan>, out: &mut [u8]) -> usize {
        let (b, size) = self.info_index();
        let pad = (self.spf * self.frames_total)
            .wrapping_sub(self.n_in)
            .wrapping_sub(ENC_DELAY as u64);
        let mut table = [0u8; 100];
        match (self.p.rate_control, seek) {
            (RateControl::Cbr, _) => {
                // Entry i = floor(256·i/100) [spec r05 §13.2].
                for (i, t) in table.iter_mut().enumerate() {
                    *t = (256 * i as u32 / 100) as u8;
                }
            }
            (_, Some(s)) => table = s.table,
            _ => {}
        }
        let (method, quality, bitrate) = match self.p.rate_control {
            RateControl::Cbr => (0x11, 0, self.p.bitrate),
            RateControl::Abr => (0x12, 0, self.p.bitrate),
            RateControl::Vbr => (
                0x13,
                100 - 10 * self.p.vbr_quality as u32,
                bitrates(self.fam)[0],
            ),
        };
        let src: u8 = match self.rate {
            44100 => 1,
            48000 => 2,
            _ => 0,
        };
        let st: u8 = match self.mode {
            3 => 0,
            0 => 1,
            _ => 3,
        };
        let f = InfoFields {
            form,
            header: Header {
                family: self.fam,
                crc: false,
                bitrate_index: b as u8 + 1,
                sfi: (self.ri % 3) as u8,
                padding: 0,
                mode: self.mode,
                mode_ext: 0,
            },
            size: size as usize,
            si: self.si,
            xing: self.p.rate_control != RateControl::Cbr,
            quality,
            method,
            fc: self.fc,
            bitrate,
            frames: self.frames_total as u32,
            file_bytes: (size as u64 + self.audio_bytes) as u32,
            padding: pad as u32,
            misc: (src << 6) | (st << 2),
            music_crc: self.music_crc,
        };
        bits::info_frame(&f, &table, out)
    }

    // ── inspection (tests; [spec r05 §15.4]) ─────────────────────────

    /// Subbands of the granule last analysed, channel c, after inversion.
    pub fn last_subbands(&self, c: usize) -> &Subbands {
        &self.prev[c]
    }

    /// `xr` of granule `gi` of the frame in work, channel c.
    pub fn xr(&self, gi: usize, c: usize) -> &[i32; 576] {
        &self.xr[gi][c]
    }

    /// `xmin` of granule `gi`, channel c.
    pub fn xmin(&self, gi: usize, c: usize) -> &[u64; 39] {
        &self.xmin[gi][c]
    }

    /// Block types of the frame in work.
    pub const fn block_types(&self) -> [u8; 2] {
        self.bt
    }

    /// Whether the frame in work is M/S.
    pub const fn ms(&self) -> bool {
        self.ms
    }

    /// The coded result of granule `gi`, channel c, and its `ix`.
    pub fn coded(&self, gi: usize, c: usize) -> (&Coded, &[i16; 576]) {
        (&self.coded[gi][c], &self.ix[gi][c])
    }
}

/// A seek-table scan in progress [spec r05 §13.2, §14.1 U9].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SeekScan {
    /// Byte offset of frame `j` in the held audio bytes.
    pos: u32,
    j: u32,
    /// The next entry.
    i: u32,
    table: [u8; 100],
}

/// The `file` output's hold policy [spec r05 §13.5, D-44, D-61]: what to
/// write for each audio frame and at the end.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FileSink {
    info: Info,
    hold_bytes: u32,
    info_size: u32,
    held: u32,
    spilled: bool,
    began: bool,
}

/// What [`FileSink`] says to write, in this order: an Info frame of the
/// form given, then `hold[..flush]`, then (`frame`) the frame itself; or
/// (`keep`) append the frame to `hold` at the offset given.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Emit {
    pub info: Option<InfoForm>,
    pub flush: u32,
    pub frame: bool,
    pub keep: Option<u32>,
    /// The spill happened here: raise `E_HOLD_SPILL`.
    pub spill: bool,
}

impl FileSink {
    /// `info = hold` with `hold_bytes = 0` is a deliberate configuration:
    /// the streaming form, no spill and no error, the same `file` bytes as
    /// `info = stream` [spec r05 §13.5, D-61].
    pub const fn new(info: Info, hold_bytes: u32, info_size: u32) -> Self {
        let info = match (info, hold_bytes) {
            (Info::Hold, 0) => Info::Stream,
            (i, _) => i,
        };
        Self {
            info,
            hold_bytes,
            info_size,
            held: 0,
            spilled: false,
            began: false,
        }
    }

    /// An audio frame of `len` bytes.
    pub fn frame(&mut self, len: u32) -> Emit {
        let mut e = Emit::default();
        match self.info {
            Info::None => e.frame = true,
            Info::Stream => {
                if !self.began {
                    e.info = Some(InfoForm::Streaming);
                }
                e.frame = true;
            }
            Info::Hold => {
                if self.spilled {
                    e.frame = true;
                } else if self.info_size as u64 + self.held as u64 + len as u64
                    > self.hold_bytes as u64
                {
                    // Info frame + held + this frame > hold_bytes: spill now.
                    self.spilled = true;
                    e.spill = true;
                    e.info = Some(InfoForm::Streaming);
                    e.flush = self.held;
                    e.frame = true;
                    self.held = 0;
                } else {
                    e.keep = Some(self.held);
                    self.held += len;
                }
            }
        }
        self.began = true;
        e
    }

    /// Whether the end writes the full form (no spill): the held frames are
    /// all of the stream, and VBR/ABR gather the seek table from them.
    pub const fn full_at_end(&self) -> bool {
        matches!(self.info, Info::Hold) && !self.spilled
    }

    /// The bytes held so far.
    pub const fn held(&self) -> u32 {
        self.held
    }

    /// End of the stream.
    pub fn finish(&mut self) -> Emit {
        let mut e = Emit::default();
        if self.full_at_end() {
            e.info = Some(InfoForm::Full);
            e.flush = self.held;
            self.held = 0;
        }
        e
    }
}
