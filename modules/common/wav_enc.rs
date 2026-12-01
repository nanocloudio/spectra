//! WAV writer core: audio events in, a RIFF/WAVE (or RF64/WAVE) byte stream
//! out.
//!
//! Written from the released `simple_formats` specification, revision 01
//! (`.context/clean_room/simple_formats/spec/simple_formats_r01_released.md`),
//! cited as `[spec r01 §x]`. No other implementation was consulted.
//!
//! The writer is a resumable state machine. The caller feeds it audio bytes
//! in any split ([`WavWriter::push`]), rate records ([`WavWriter::rate`]) and
//! the end of input ([`WavWriter::end_input`]); each `push` writes what it
//! can into a caller-provided output slice and stops when the slice is full
//! (backpressure). `length = hold` keeps its data in a caller-provided hold
//! buffer of [`Params::hold_len`] bytes. Nothing here allocates, divides by a
//! variable, uses floating point, or depends on the width of `usize` for a
//! result: every count the format needs is a `u32`, and the one 64-bit size
//! (RF64) is the `(high, low)` pair of [spec r01 §2.7].
//!
//! Work per call is bounded by the caller's slices: at most one frame (4
//! bytes in, 4 out) per input frame, plus slices of the header, the hold
//! flush and zero padding no larger than the output slice
//! [spec r01 §2.11, §7.3].

/// Lowest and highest sample rate a parameter or rate record may state
/// [spec r01 §2.1, §2.3].
pub const RATE_MIN: u32 = 1;
/// [spec r01 §2.1, §2.3]
pub const RATE_MAX: u32 = 768_000;
/// Largest `hold_bytes` [spec r01 §2.1, D-8].
pub const HOLD_MAX: u32 = 1 << 30;
/// Default `sample_rate` [spec r01 §2.1].
pub const DEFAULT_RATE: u32 = 48_000;
/// Default `hold_bytes` [spec r01 §2.1].
pub const DEFAULT_HOLD: u32 = 4_194_304;
/// Largest header: RF64 with the extensible format chunk
/// [spec r01 §2.11, §2.7].
pub const HEADER_MAX: usize = 104;
/// Bytes of one input frame: `L` then `R`, each `s16` LE [spec r01 §1.5, D-5].
pub const IN_FRAME: usize = 4;

/// The size written where a length is unknown, and the RF64 "see `ds64`"
/// value [spec r01 §2.6, D-16; §2.7, D-19].
const SIZE_UNKNOWN: u32 = 0xFFFF_FFFF;
/// `KSDATAFORMAT_SUBTYPE_PCM` as stored [spec r01 §2.5.2].
const SUBFORMAT_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

/// `channels` [spec r01 §2.1, §2.4].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Channels {
    /// One channel: the floor-mean downmix [spec r01 §2.4, D-12].
    Mono,
    /// Two channels, copied from the input [spec r01 §2.4].
    Stereo,
}

/// `sample_format` [spec r01 §2.1, §2.5.3]. r01 defines `s16` only.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SampleFormat {
    S16,
}

/// `header`: the format chunk variant [spec r01 §2.5, D-15].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Header {
    Pcm,
    Extensible,
}

/// `length`: the length policy [spec r01 §2.6, D-6].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Length {
    Stream,
    Hold,
    Declared,
}

/// `rate_change` [spec r01 §2.3, D-11].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RateChange {
    Stop,
    Keep,
}

/// `large` [spec r01 §2.7, D-19].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Large {
    Rf64,
    Error,
}

/// The parameters, fixed at start [spec r01 §1.7, §2.1, D-8].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Params {
    pub channels: Channels,
    pub sample_rate: u32,
    pub sample_format: SampleFormat,
    pub header: Header,
    pub length: Length,
    pub hold_bytes: u32,
    pub frames: u32,
    pub rate_change: RateChange,
    pub large: Large,
}

impl Params {
    /// The defaults of [spec r01 §2.1].
    pub const fn defaults() -> Self {
        Self {
            channels: Channels::Stereo,
            sample_rate: DEFAULT_RATE,
            sample_format: SampleFormat::S16,
            header: Header::Pcm,
            length: Length::Stream,
            hold_bytes: DEFAULT_HOLD,
            frames: 0,
            rate_change: RateChange::Stop,
            large: Large::Rf64,
        }
    }

    /// `E_PARAM` for a value out of its domain or a forbidden combination
    /// [spec r01 §1.7, §2.1, §2.10].
    pub fn validate(&self) -> Result<(), Error> {
        if !(RATE_MIN..=RATE_MAX).contains(&self.sample_rate) || self.hold_bytes > HOLD_MAX {
            return Err(Error::Param);
        }
        // A declared size that RIFF cannot hold, with `large = error`
        // [spec r01 §2.1 "Forbidden combination", §2.7].
        if self.length == Length::Declared
            && self.large == Large::Error
            && !self.declared_size().fits_riff(self.k())
        {
            return Err(Error::Param);
        }
        Ok(())
    }

    /// Bytes of hold buffer the caller provides: `hold_bytes` for
    /// `length = hold`, else 0 [spec r01 §2.11].
    pub const fn hold_len(&self) -> u32 {
        match self.length {
            Length::Hold => self.hold_bytes,
            _ => 0,
        }
    }

    /// `B`, the output block size: `2·channels` [spec r01 §2.1].
    const fn block(&self) -> u32 {
        match self.channels {
            Channels::Mono => 2,
            Channels::Stereo => 4,
        }
    }

    /// `s` with `B = 2^s` [spec r01 §2.7].
    const fn shift(&self) -> u32 {
        match self.channels {
            Channels::Mono => 1,
            Channels::Stereo => 2,
        }
    }

    /// `K`: RIFF data bytes other than the `data` chunk's data
    /// [spec r01 §2.6]: 36 for `pcm`, 60 for `extensible`.
    const fn k(&self) -> u32 {
        match self.header {
            Header::Pcm => 4 + 24 + 8,
            Header::Extensible => 4 + 48 + 8,
        }
    }

    /// The declared data size `frames·B` as a `(high, low)` pair
    /// [spec r01 §2.7].
    const fn declared_size(&self) -> Size {
        Size::of_frames(self.frames, self.shift())
    }
}

/// A data size `D` of up to 34 bits as `(high, low)` 32-bit halves, with
/// its frame count [spec r01 §2.7, §7.4].
#[derive(Clone, Copy)]
struct Size {
    low: u32,
    high: u32,
    count: u32,
}

impl Size {
    /// `dataLow = (frames << s) mod 2^32`, `dataHigh = frames >> (32 − s)`
    /// [spec r01 §2.7].
    const fn of_frames(frames: u32, s: u32) -> Self {
        Self {
            low: frames << s,
            high: frames >> (32 - s),
            count: frames,
        }
    }

    /// The RIFF form is chosen exactly when `dataHigh = 0` and
    /// `dataLow ≤ 0xFFFFFFFF − K` [spec r01 §2.7].
    const fn fits_riff(&self, k: u32) -> bool {
        self.high == 0 && self.low <= SIZE_UNKNOWN - k
    }
}

/// Terminal errors [spec r01 §2.10, D-7].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// `E_PARAM`: no output [spec r01 §1.7, §2.10].
    Param,
    /// `E_RATE_RANGE`: a rate record outside 1 … 768 000 before the first
    /// audio frame; no output [spec r01 §2.3, §2.10].
    RateRange,
}

impl Error {
    /// The code as the spec names it [spec r01 §2.10].
    pub const fn code(self) -> &'static str {
        match self {
            Error::Param => "E_PARAM",
            Error::RateRange => "E_RATE_RANGE",
        }
    }
}

/// Non-terminal errors, as bits of [`WavWriter::raised`]. Each is raised
/// once, at its first occurrence [spec r01 §1.6, §2.10, D-7].
pub mod event {
    /// `E_RATE_CHANGE` [spec r01 §2.3].
    pub const RATE_CHANGE: u8 = 1 << 0;
    /// `E_HOLD_SPILL` [spec r01 §2.6, D-17].
    pub const HOLD_SPILL: u8 = 1 << 1;
    /// `E_EXTRA` [spec r01 §2.6, D-18].
    pub const EXTRA: u8 = 1 << 2;
    /// `E_SHORT` [spec r01 §2.6, D-18].
    pub const SHORT: u8 = 1 << 3;
    /// `E_PARTIAL_FRAME` [spec r01 §2.9].
    pub const PARTIAL_FRAME: u8 = 1 << 4;
    /// Every bit, in table order, with its code [spec r01 §2.10].
    pub const ALL: [(u8, &str); 5] = [
        (RATE_CHANGE, "E_RATE_CHANGE"),
        (HOLD_SPILL, "E_HOLD_SPILL"),
        (EXTRA, "E_EXTRA"),
        (SHORT, "E_SHORT"),
        (PARTIAL_FRAME, "E_PARTIAL_FRAME"),
    ];
}

/// What one [`WavWriter::push`] did.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Progress {
    /// Input bytes taken.
    pub consumed: usize,
    /// Output bytes written to the front of `out`.
    pub written: usize,
}

/// The WAV writer.
pub struct WavWriter {
    p: Params,
    /// The rate in effect: the latest valid rate record before the first
    /// frame, else `sample_rate` [spec r01 §2.3, D-11]. After the first
    /// frame it is `Fs`, fixed.
    rate: u32,
    /// The first audio frame has arrived; `rate` is now `Fs`.
    started: bool,
    /// `hold` spilled: the rest is written as `stream` [spec r01 §2.6, D-17].
    spilled: bool,
    /// Input has ended (or a `stop` rate change ended it): later events are
    /// discarded [spec r01 §2.3, §2.9].
    ended: bool,
    failed: Option<Error>,
    raised: u8,
    /// The raised codes in the order their conditions first arose
    /// [spec r02 §1.6, D-7].
    order: [u8; 5],
    n_order: u8,

    /// An incomplete input frame (0–3 bytes) [spec r01 §1.5, §2.11].
    part: [u8; IN_FRAME],
    part_len: u8,
    /// Frames accepted in `declared` mode [spec r01 §2.6, D-18].
    accepted: u32,
    /// Bytes held in `hold` mode, ≤ `hold_bytes` ≤ 2^30 [spec r01 §2.6, §7.4].
    held: u32,

    // ── output owed, emitted strictly in this order ──
    /// Header assembly [spec r01 §2.11].
    hdr: [u8; HEADER_MAX],
    hdr_len: u8,
    hdr_pos: u8,
    /// Hold bytes still to flush: `hold[flush_pos..flush_end]`.
    flush_pos: u32,
    flush_end: u32,
    /// One output frame (data or a zero pad frame) being written.
    fbuf: [u8; 4],
    flen: u8,
    fpos: u8,
    /// Zero pad frames still owed [spec r01 §2.6, D-18].
    pad: u32,
}

impl WavWriter {
    /// A writer for `p`, or `E_PARAM` [spec r01 §1.7].
    pub fn new(p: Params) -> Result<Self, Error> {
        p.validate()?;
        Ok(Self {
            p,
            rate: p.sample_rate,
            started: false,
            spilled: false,
            ended: false,
            failed: None,
            raised: 0,
            order: [0; 5],
            n_order: 0,
            part: [0; IN_FRAME],
            part_len: 0,
            accepted: 0,
            held: 0,
            hdr: [0; HEADER_MAX],
            hdr_len: 0,
            hdr_pos: 0,
            flush_pos: 0,
            flush_end: 0,
            fbuf: [0; 4],
            flen: 0,
            fpos: 0,
            pad: 0,
        })
    }

    /// The parameters.
    pub const fn params(&self) -> &Params {
        &self.p
    }

    /// The terminal error, once one has occurred.
    pub const fn failed(&self) -> Option<Error> {
        self.failed
    }

    /// The non-terminal errors raised so far (bits of [`event`]).
    pub const fn raised(&self) -> u8 {
        self.raised
    }

    /// The raised codes, one bit each, in the order their conditions first
    /// arose: the order they are reported in [spec r02 §1.6, D-7].
    pub fn raised_order(&self) -> &[u8] {
        &self.order[..self.n_order as usize]
    }

    /// Raise a non-terminal code, once [spec r01 §1.6; spec r02 §1.6].
    fn raise(&mut self, bit: u8) {
        if self.raised & bit == 0 {
            self.raised |= bit;
            self.order[self.n_order as usize] = bit;
            self.n_order += 1;
        }
    }

    /// The file is complete: input has ended and every byte is written
    /// [spec r01 §2.9].
    pub fn finished(&self) -> bool {
        self.ended && self.failed.is_none() && !self.owes()
    }

    /// Output is owed that does not wait for input.
    pub fn owes(&self) -> bool {
        self.hdr_pos < self.hdr_len
            || self.flush_pos < self.flush_end
            || self.fpos < self.flen
            || self.pad > 0
    }

    /// Feed audio bytes (any split) and write output into `out`. Owed output
    /// goes first; input is taken only while nothing is owed, so a full
    /// `out` stops consumption (backpressure). `hold` is the hold buffer of
    /// [`Params::hold_len`] bytes (empty unless `length = hold`). An empty
    /// `input` only writes owed output.
    pub fn push(&mut self, input: &[u8], out: &mut [u8], hold: &mut [u8]) -> Progress {
        let mut pr = Progress::default();
        if self.failed.is_some() {
            // Terminal: no further byte; input is discarded [spec r01 §1.6].
            pr.consumed = input.len();
            return pr;
        }
        loop {
            self.emit(out, &mut pr.written, hold);
            if self.owes() || pr.consumed == input.len() {
                return pr;
            }
            if self.ended {
                // Every event after the end is discarded [spec r01 §2.3].
                pr.consumed = input.len();
                return pr;
            }
            // Gather one frame [spec r01 §1.5].
            let need = IN_FRAME - self.part_len as usize;
            let rest = &input[pr.consumed..];
            let n = need.min(rest.len());
            let at = self.part_len as usize;
            self.part[at..at + n].copy_from_slice(&rest[..n]);
            self.part_len += n as u8;
            pr.consumed += n;
            if self.part_len as usize == IN_FRAME {
                self.part_len = 0;
                let f = self.part;
                self.frame(
                    i16::from_le_bytes([f[0], f[1]]),
                    i16::from_le_bytes([f[2], f[3]]),
                    hold,
                );
            }
        }
    }

    /// A rate record [spec r01 §1.5, §2.3, D-11]. It takes effect at once,
    /// between the audio bytes before it and after it.
    pub fn rate(&mut self, r: u32) {
        if self.failed.is_some() || self.ended {
            return;
        }
        if !self.started {
            if !(RATE_MIN..=RATE_MAX).contains(&r) {
                // Terminal; nothing has been written [spec r01 §2.3, §2.10].
                self.failed = Some(Error::RateRange);
                return;
            }
            self.rate = r;
            return;
        }
        // After the first frame `rate` is `Fs`; an equal record has no
        // effect [spec r01 §2.3].
        if r == self.rate {
            return;
        }
        self.raise(event::RATE_CHANGE);
        match self.p.rate_change {
            // Treat the input as ended here [spec r01 §2.3].
            RateChange::Stop => self.end_input(),
            // Ignored; later frames continue at `Fs` [spec r01 §2.3].
            RateChange::Keep => {}
        }
    }

    /// End of input [spec r01 §2.9]. The rest of the file becomes owed
    /// output; [`finished`](Self::finished) turns true once it is written.
    pub fn end_input(&mut self) {
        if self.failed.is_some() || self.ended {
            return;
        }
        self.ended = true;
        // 1. A trailing 1–3 bytes are discarded [spec r01 §2.9, §1.5].
        if self.part_len != 0 {
            self.part_len = 0;
            self.raise(event::PARTIAL_FRAME);
        }
        // 2. By mode [spec r01 §2.9]. With no audio frame, `Fs` is the rate
        // in effect now [spec r01 §2.3].
        match self.p.length {
            Length::Stream => {
                if !self.started {
                    self.header_unknown();
                }
            }
            Length::Hold if self.spilled => {
                if !self.started {
                    self.header_unknown();
                }
            }
            Length::Hold => {
                // `H_exact(Fs, D)` then the held bytes; D ≤ 2^30, so the
                // RIFF form [spec r01 §2.6, §2.7].
                let size = Size::of_frames(self.held >> self.p.shift(), self.p.shift());
                self.header_exact(size);
                self.flush_pos = 0;
                self.flush_end = self.held;
            }
            Length::Declared => {
                if !self.started {
                    self.header_exact(self.p.declared_size());
                }
                // Zero padding up to `frames` [spec r01 §2.6, D-18].
                let short = self.p.frames - self.accepted;
                if short > 0 {
                    self.raise(event::SHORT);
                    self.pad = short;
                }
            }
        }
    }

    /// One complete input frame [spec r01 §2.4, §2.6].
    fn frame(&mut self, l: i16, r: i16, hold: &mut [u8]) {
        let first = !self.started;
        // `Fs` is the rate in effect at the first audio frame
        // [spec r01 §2.3, D-11].
        self.started = true;
        let b = self.p.block() as usize;
        let mut bytes = [0u8; 4];
        match self.p.channels {
            // `LE16(L)`, `LE16(R)` [spec r01 §2.4].
            Channels::Stereo => {
                bytes[..2].copy_from_slice(&l.to_le_bytes());
                bytes[2..].copy_from_slice(&r.to_le_bytes());
            }
            // `M = (L + R) >> 1`, arithmetic, always within s16
            // [spec r01 §2.4, D-12].
            Channels::Mono => {
                let m = ((l as i32 + r as i32) >> 1) as i16;
                bytes[..2].copy_from_slice(&m.to_le_bytes());
            }
        }
        match self.p.length {
            Length::Stream => {
                // The header goes immediately before the first data byte
                // [spec r01 §2.6].
                if first {
                    self.header_unknown();
                }
                self.stage(bytes, b);
            }
            Length::Hold if self.spilled => self.stage(bytes, b),
            Length::Hold => {
                let at = self.held;
                // Spill when the held data would exceed `hold_bytes`
                // [spec r01 §2.6, D-17].
                let fits = self.p.hold_bytes - at >= b as u32;
                let dst = hold.get_mut(at as usize..at as usize + b);
                match dst {
                    Some(dst) if fits => {
                        dst.copy_from_slice(&bytes[..b]);
                        self.held = at + b as u32;
                    }
                    _ => {
                        // `H_unknown(Fs)`, the held bytes, this frame, then
                        // as `stream` [spec r01 §2.6, D-17].
                        self.raise(event::HOLD_SPILL);
                        self.spilled = true;
                        self.header_unknown();
                        self.flush_pos = 0;
                        self.flush_end = at;
                        self.stage(bytes, b);
                    }
                }
            }
            Length::Declared => {
                if first {
                    self.header_exact(self.p.declared_size());
                }
                if self.accepted < self.p.frames {
                    self.accepted += 1;
                    self.stage(bytes, b);
                } else {
                    // Frames beyond `frames` are discarded
                    // [spec r01 §2.6, D-18].
                    self.raise(event::EXTRA);
                }
            }
        }
    }

    fn stage(&mut self, bytes: [u8; 4], b: usize) {
        self.fbuf = bytes;
        self.flen = b as u8;
        self.fpos = 0;
    }

    /// Write owed output into `out[*at..]`, in order: header, hold flush,
    /// staged frame, zero padding [spec r01 §2.6, §2.9].
    fn emit(&mut self, out: &mut [u8], at: &mut usize, hold: &[u8]) {
        if self.hdr_pos < self.hdr_len {
            let src = &self.hdr[self.hdr_pos as usize..self.hdr_len as usize];
            let n = copy_into(out, at, src);
            self.hdr_pos += n as u8;
            if self.hdr_pos < self.hdr_len {
                return;
            }
        }
        if self.flush_pos < self.flush_end {
            let src = hold
                .get(self.flush_pos as usize..self.flush_end as usize)
                .unwrap_or(&[]);
            let n = copy_into(out, at, src);
            self.flush_pos += n as u32;
            if self.flush_pos < self.flush_end {
                return;
            }
        }
        loop {
            if self.fpos < self.flen {
                let src = &self.fbuf[self.fpos as usize..self.flen as usize];
                let n = copy_into(out, at, src);
                self.fpos += n as u8;
                if self.fpos < self.flen {
                    return;
                }
            }
            if self.pad == 0 {
                return;
            }
            // Zero padding in whole frames while they fit; the last partial
            // one goes through the frame stage. Any slicing gives the same
            // bytes [spec r01 §2.11].
            let room = (out.len() - *at).min(1 << 20) as u32;
            let whole = (room >> self.p.shift()).min(self.pad);
            if whole > 0 {
                let n = (whole << self.p.shift()) as usize;
                out[*at..*at + n].fill(0);
                *at += n;
                self.pad -= whole;
                continue;
            }
            if room == 0 {
                return;
            }
            self.pad -= 1;
            self.stage([0; 4], self.p.block() as usize);
        }
    }

    /// The format chunk [spec r01 §2.5.1, §2.5.2, D-13, D-14].
    fn fmt_chunk(&self, h: &mut Asm) {
        let ch = match self.p.channels {
            Channels::Mono => 1u16,
            Channels::Stereo => 2,
        };
        let b = self.p.block();
        h.put(b"fmt ");
        match self.p.header {
            Header::Pcm => {
                // 16 data bytes, no `cbSize` [spec r01 §2.5.1, D-13].
                h.le32(16);
                h.le16(0x0001);
            }
            Header::Extensible => {
                // 40 data bytes [spec r01 §2.5.2].
                h.le32(40);
                h.le16(0xFFFE);
            }
        }
        h.le16(ch);
        h.le32(self.rate);
        // `Fs·B` ≤ 3 072 000 [spec r01 §2.5.1, §7.4].
        h.le32(self.rate * b);
        h.le16(b as u16);
        h.le16(16);
        if self.p.header == Header::Extensible {
            // `cbSize`, `wValidBitsPerSample`, `dwChannelMask`, `SubFormat`
            // [spec r01 §2.5.2, D-14].
            h.le16(22);
            h.le16(16);
            h.le32(match self.p.channels {
                Channels::Mono => 0x0000_0004,
                Channels::Stereo => 0x0000_0003,
            });
            h.put(&SUBFORMAT_PCM);
        }
    }

    /// `H_unknown(Fs)` [spec r01 §2.6, D-16].
    fn header_unknown(&mut self) {
        let mut h = Asm::new();
        h.put(b"RIFF");
        h.le32(SIZE_UNKNOWN);
        h.put(b"WAVE");
        self.fmt_chunk(&mut h);
        h.put(b"data");
        h.le32(SIZE_UNKNOWN);
        self.set_header(h);
    }

    /// `H_exact(Fs, D)`: RIFF when it fits, else RF64
    /// [spec r01 §2.6, §2.7, D-19].
    fn header_exact(&mut self, d: Size) {
        let k = self.p.k();
        let mut h = Asm::new();
        if d.fits_riff(k) {
            h.put(b"RIFF");
            h.le32(d.low + k);
            h.put(b"WAVE");
            self.fmt_chunk(&mut h);
            h.put(b"data");
            h.le32(d.low);
        } else {
            // `riffSize = D + K + 36` with carry; `sampleCount = frames`;
            // no table entries [spec r01 §2.7, D-19].
            let riff_low = d.low.wrapping_add(k + 36);
            let riff_high = d.high + u32::from(riff_low < d.low);
            h.put(b"RF64");
            h.le32(SIZE_UNKNOWN);
            h.put(b"WAVE");
            h.put(b"ds64");
            h.le32(28);
            h.le32(riff_low);
            h.le32(riff_high);
            h.le32(d.low);
            h.le32(d.high);
            h.le32(d.count);
            h.le32(0);
            h.le32(0);
            self.fmt_chunk(&mut h);
            h.put(b"data");
            h.le32(SIZE_UNKNOWN);
        }
        self.set_header(h);
    }

    fn set_header(&mut self, h: Asm) {
        self.hdr = h.buf;
        self.hdr_len = h.len;
        self.hdr_pos = 0;
    }
}

/// Header assembly, at most [`HEADER_MAX`] bytes [spec r01 §2.11].
struct Asm {
    buf: [u8; HEADER_MAX],
    len: u8,
}

impl Asm {
    const fn new() -> Self {
        Self {
            buf: [0; HEADER_MAX],
            len: 0,
        }
    }

    fn put(&mut self, b: &[u8]) {
        let at = self.len as usize;
        self.buf[at..at + b.len()].copy_from_slice(b);
        self.len += b.len() as u8;
    }

    /// `LE16(v)` [spec r01 §0].
    fn le16(&mut self, v: u16) {
        self.put(&v.to_le_bytes());
    }

    /// `LE32(v)` [spec r01 §0].
    fn le32(&mut self, v: u32) {
        self.put(&v.to_le_bytes());
    }
}

/// Copy as much of `src` as fits into `out[*at..]`; the count copied.
fn copy_into(out: &mut [u8], at: &mut usize, src: &[u8]) -> usize {
    let n = src.len().min(out.len() - *at);
    out[*at..*at + n].copy_from_slice(&src[..n]);
    *at += n;
    n
}
