//! `codec = mp3`: MPEG-1/2/2.5 Layer III, from the `mp3_enc` clean room's
//! released specification r05 (`.context/clean_room/mp3_enc/spec/
//! mp3_enc_r05_released.md`, cited as "spec r05"; core
//! `modules/common/mp3_enc.rs`), integer arithmetic only.
//!
//! The bare `.mp3` stream (an Info or Xing frame unless `info = none`, then
//! the audio frames) goes to `file`; the encoded-media record stream
//! (`STREAM`, one `KEY` unit per frame at `pts = spf·k − 1057`, `END`) to
//! `encoded` (out[1]) [spec r05 §2.1, §2.5–§2.7]. Both come from one encode:
//! `file`'s frames are the units' payloads (D-48).
//!
//! The core lives on the module heap (about 48 KiB) with the hold buffer
//! (`hold_bytes`, `info = hold` only) [spec r05 §14.4]. A step runs at most
//! one of the core's units of work [spec r05 §14.1] (or one seek-table
//! slice of the finish, U9) and otherwise moves bytes: records in (audio
//! bytes form one sequence across records, a frame taking its place at its
//! fourth byte, §2.2), frames out under backpressure. Output never depends
//! on record sizes, reads, slicing or drain rate [spec r05 §1.3].
//!
//! Parameters 21–27 [spec r05 §2.4]. Tag 26 is named `mp3_rate_control`
//! here: `rate_control` is `codec = aac`'s tag 12 in this module and a
//! parameter name is unique per module (questions.md Q6; the tag and its
//! values are the spec's).

use abi::contracts::audio_sample::format;
use abi::contracts::encoded as enc;
use abi::SyscallTable;
use fluxor_abi as abi;
use fluxor_rt::*;

use super::EncodeAudioState;

#[path = "../../common/mp3_enc.rs"]
pub mod mp3_enc;

use mp3_enc::{
    Code, FileSink, Info, Mp3Encoder, Params, RateChange, RateControl, SeekScan, Stereo, Work,
    FRAME_MAX,
};

/// Input staging for one read.
const IN_BUF: usize = 4096;
/// Record staging: a `STREAM` (12), then a `UNIT` header (18) and a frame,
/// then `END` (1).
const REC_BUF: usize = 12 + 18 + FRAME_MAX + 1;
/// I/O passes per step (each moves bytes only; the core runs one unit).
const IO_PASSES: u32 = 8;

/// The log line of each status code [spec r05 §2.8].
const fn code_text(c: Code) -> &'static [u8] {
    match c {
        Code::RateChange => b"[encode_audio] E_RATE_CHANGE: a format record changed the rate",
        Code::PartialFrame => {
            b"[encode_audio] E_PARTIAL_FRAME: trailing bytes of a frame discarded"
        }
        Code::HoldSpill => {
            b"[encode_audio] E_HOLD_SPILL: hold buffer full, streaming Info frame written"
        }
        Code::Param => b"[encode_audio] E_PARAM: a parameter outside its domain",
        Code::RateRange => b"[encode_audio] E_RATE_RANGE: the input's rate cannot be encoded",
    }
}

/// `codec = mp3`'s parameters and running state, inside the module state.
#[repr(C)]
pub struct Side {
    // ── parameters 21–27 [spec r05 §2.4] ──
    pub bitrate: u32,
    pub stereo: u8,
    pub crc: u8,
    pub info: u8,
    pub reservoir: u8,
    pub rate_control: u8,
    pub vbr_quality: u8,

    enc: *mut Mp3Encoder,
    hold: *mut u8,
    hold_len: usize,
    encoded_out: i32,
    sink: FileSink,
    /// The finish's seek-table scan (VBR, ABR full form), in progress.
    seek: SeekScan,
    seeking: bool,

    in_buf: [u8; IN_BUF],
    in_len: u16,
    in_off: u16,
    /// The head of `pcm` is the rest of a record already begun.
    mid_record: bool,

    /// `file` output owed, in order: `pre` (an Info frame), the hold flush
    /// `hold[flush_pos..flush_end]`, then `post` (a frame).
    pre: [u8; FRAME_MAX],
    pre_len: u16,
    pre_off: u16,
    flush_pos: u32,
    flush_end: u32,
    post: [u8; FRAME_MAX],
    post_len: u16,
    post_off: u16,
    /// `encoded` output owed.
    rec: [u8; REC_BUF],
    rec_len: u16,
    rec_off: u16,

    began: bool,
    /// The producer hung up and its input is all read.
    hung_up: bool,
    closed: bool,
    failed: bool,
    logged: u8,
    malformed: u32,
}

unsafe fn log(sys: &SyscallTable, level: u8, msg: &[u8]) {
    dev_log(sys, level, msg.as_ptr(), msg.len());
}

impl Side {
    /// The core's parameters, or `None` for a value outside its domain
    /// [spec r05 §2.4, D-5].
    fn params(&self, s: &EncodeAudioState) -> Option<Params> {
        let p = Params {
            channels: s.channels,
            sample_rate: s.sample_rate,
            bitrate: u16::try_from(self.bitrate).ok()?,
            stereo: match self.stereo {
                0 => Stereo::Joint,
                1 => Stereo::Lr,
                _ => return None,
            },
            crc: match self.crc {
                0 => false,
                1 => true,
                _ => return None,
            },
            info: match self.info {
                0 => Info::Hold,
                1 => Info::Stream,
                2 => Info::None,
                _ => return None,
            },
            hold_bytes: s.hold_bytes,
            reservoir: match self.reservoir {
                1 => true,
                0 => false,
                _ => return None,
            },
            rate_control: match self.rate_control {
                0 => RateControl::Cbr,
                1 => RateControl::Vbr,
                2 => RateControl::Abr,
                _ => return None,
            },
            vbr_quality: self.vbr_quality,
            rate_change: match s.rate_change {
                0 => RateChange::Stop,
                1 => RateChange::Keep,
                _ => return None,
            },
        };
        // `sample_format` stays `s16` [spec r05 §2.4].
        if s.sample_format != 0 || !p.valid() {
            return None;
        }
        Some(p)
    }

    fn enc(&mut self) -> &mut Mp3Encoder {
        // SAFETY: `enc` is set in `new` to a heap block of the encoder's
        // size and alignment, initialised in place, and never freed.
        unsafe { &mut *self.enc }
    }

    fn owes(&self) -> bool {
        self.pre_off < self.pre_len
            || self.flush_pos < self.flush_end
            || self.post_off < self.post_len
            || self.rec_off < self.rec_len
    }
}

/// The heap `new` takes besides the hold buffer: the encoder, with a
/// 16-byte allocation header and its alignment's slack.
pub const HEAP: usize =
    core::mem::size_of::<Mp3Encoder>() + 16 + core::mem::align_of::<Mp3Encoder>();

/// `module_new` for `codec = mp3`.
///
/// # Safety
/// `s` is the zeroed, parameter-parsed module state with `syscalls` set.
pub(super) unsafe fn new(s: &mut EncodeAudioState) -> i32 {
    let sys = &*s.syscalls;
    let p = match s.mp3.params(s) {
        Some(p) => p,
        None => {
            log(sys, 1, b"[encode_audio] E_PARAM");
            return -22;
        }
    };
    let size = core::mem::size_of::<Mp3Encoder>();
    let align = core::mem::align_of::<Mp3Encoder>();
    // Memory the host cannot provide [spec r05 §2.4, D-74]: refuse to start
    // with the host's out-of-memory status (not `E_PARAM`: every parameter
    // is valid), nothing written, no input read; never start with less
    // (a smaller hold buffer would move the spill) or change policy.
    let e = (sys.heap_alloc)(size as u32);
    if e.is_null() || !(e as usize).is_multiple_of(align) {
        log(
            sys,
            1,
            b"[encode_audio] refusing to construct: heap too small for the MP3 encoder",
        );
        return -12;
    }
    // All-zero bytes are a valid `Mp3Encoder` (numbers, bools, arrays and
    // `repr(u8)` enums with a zero variant); `init` then writes every field
    // that matters.
    core::ptr::write_bytes(e, 0, size);
    let m = &mut s.mp3;
    m.enc = e as *mut Mp3Encoder;
    if m.enc().init(p).is_err() {
        log(sys, 1, b"[encode_audio] E_PARAM");
        return -22;
    }
    let hold_len = p.hold_len() as usize;
    if hold_len > 0 {
        let h = (sys.heap_alloc)(hold_len as u32);
        if h.is_null() {
            log(
                sys,
                1,
                b"[encode_audio] refusing to construct: heap too small for hold_bytes",
            );
            return -12;
        }
        m.hold = h;
        m.hold_len = hold_len;
    }
    m.encoded_out = dev_channel_port(sys, 1, 1);
    m.sink = FileSink::new(p.info, p.hold_bytes, 0);
    0
}

/// Write as much of `buf[*off..len]` to `chan` as it takes now.
unsafe fn drain(sys: &SyscallTable, chan: i32, buf: *const u8, off: &mut u32, len: u32) {
    if *off >= len {
        return;
    }
    let pending = (len - *off) as usize;
    let room = dev_channel_writable(sys, chan);
    let n = if room < 0 {
        pending
    } else {
        pending.min(room as usize)
    };
    if n == 0 {
        return;
    }
    let w = (sys.channel_write)(chan, buf.add(*off as usize), n);
    if w > 0 {
        *off += w as u32;
    }
}

/// Drain every owed byte that the outputs take now, in order.
unsafe fn drain_all(s: &mut EncodeAudioState) {
    let sys = &*s.syscalls;
    let file = s.file_out;
    let m = &mut s.mp3;
    // file: pre, then the hold flush, then post.
    let mut off = m.pre_off as u32;
    drain(sys, file, m.pre.as_ptr(), &mut off, m.pre_len as u32);
    m.pre_off = off as u16;
    if m.pre_off >= m.pre_len {
        if m.flush_pos < m.flush_end {
            let mut pos = m.flush_pos;
            drain(sys, file, m.hold, &mut pos, m.flush_end);
            m.flush_pos = pos;
        }
        if m.flush_pos >= m.flush_end {
            let mut off = m.post_off as u32;
            drain(sys, file, m.post.as_ptr(), &mut off, m.post_len as u32);
            m.post_off = off as u16;
        }
    }
    if m.encoded_out >= 0 {
        let mut off = m.rec_off as u32;
        drain(
            sys,
            m.encoded_out,
            m.rec.as_ptr(),
            &mut off,
            m.rec_len as u32,
        );
        m.rec_off = off as u16;
    } else {
        m.rec_off = m.rec_len;
    }
    if m.pre_off >= m.pre_len {
        m.pre_off = 0;
        m.pre_len = 0;
    }
    if m.flush_pos >= m.flush_end {
        m.flush_pos = 0;
        m.flush_end = 0;
    }
    if m.post_off >= m.post_len {
        m.post_off = 0;
        m.post_len = 0;
    }
    if m.rec_off >= m.rec_len {
        m.rec_off = 0;
        m.rec_len = 0;
    }
}

/// Stage the `file` bytes the sink asks for, the frame in `frame`.
fn stage_file(m: &mut Side, e: mp3_enc::Emit, frame: Option<&[u8]>) {
    if let Some(form) = e.info {
        let enc = m.enc;
        let seek = if m.seeking { Some(&m.seek) } else { None };
        // SAFETY: see `Side::enc`; the encoder is a separate heap block.
        let n = unsafe { (*enc).info_frame(form, seek, &mut m.pre) };
        m.pre_len = n as u16;
        m.pre_off = 0;
    }
    if e.flush > 0 {
        m.flush_pos = 0;
        m.flush_end = e.flush;
    }
    if let Some(f) = frame {
        if e.frame {
            m.post[..f.len()].copy_from_slice(f);
            m.post_len = f.len() as u16;
            m.post_off = 0;
        }
        if let Some(at) = e.keep {
            // SAFETY: the sink keeps `at + len ≤ hold_bytes − Info size`,
            // inside the `hold_len`-byte buffer.
            unsafe {
                core::ptr::copy_nonoverlapping(f.as_ptr(), m.hold.add(at as usize), f.len());
            }
        }
    }
}

/// Take one finished frame to both outputs. Whether one was taken.
fn take_frame(m: &mut Side) -> bool {
    let Some(f) = m.enc().next_frame() else {
        return false;
    };
    let mut at = 0usize;
    if !m.began {
        m.began = true;
        let (ch, rate, size) = {
            let e = m.enc();
            (e.channels(), e.rate(), e.info_size() as u32)
        };
        let p = *m.enc().params();
        m.sink = FileSink::new(p.info, p.hold_bytes, size);
        // [spec r05 §2.6]: MP3, framed, nch, the rate, no config.
        at += enc::write_stream(
            &mut m.rec,
            enc::CODEC_MP3,
            enc::PACKING_FRAMED,
            ch,
            rate,
            &[],
        )
        .unwrap_or(0);
    }
    let mut frame = [0u8; FRAME_MAX];
    let len = {
        let b = m.enc().frame();
        frame[..b.len()].copy_from_slice(b);
        b.len()
    };
    let frame = &frame[..len];
    // [spec r05 §2.7, D-47]: KEY, never fragmented, pts = spf·k − 1057.
    at += enc::write_unit(&mut m.rec[at..], enc::FLAG_KEY, f.pts, 0, frame).unwrap_or(0);
    m.rec_len = at as u16;
    m.rec_off = 0;
    let e = m.sink.frame(len as u32);
    if e.spill {
        // Raised at the spill, reported once the input has ended
        // [spec r05 §2.8 rule 4, D-70].
        m.enc().spilled();
    }
    stage_file(m, e, Some(frame));
    m.enc().release();
    true
}

/// Log the status codes not yet logged, each once. The core's list is in
/// rank order and only grows at its end, so the log carries the spec's
/// status list in its order [spec r05 §2.8, D-70, D-72].
unsafe fn log_events(s: &mut EncodeAudioState) {
    let sys = &*s.syscalls;
    let m = &mut s.mp3;
    let status = m.enc().status();
    let list = status.as_slice();
    for &c in list.get(m.logged as usize..).unwrap_or(&[]) {
        let level = match c {
            Code::Param | Code::RateRange => 1,
            _ => 2,
        };
        log(sys, level, code_text(c));
    }
    m.logged = list.len() as u8;
}

/// A terminal error: logged once, after any code before it; no output
/// [spec r05 §2.8 rule 2].
unsafe fn check_failed(s: &mut EncodeAudioState) -> bool {
    if s.mp3.failed {
        return true;
    }
    if s.mp3.enc().failed().is_some() {
        s.mp3.failed = true;
        log_events(s);
        return true;
    }
    false
}

enum Read {
    Took,
    Empty,
}

/// Read the record at the head of `pcm` [spec r05 §2.9, D-69]: a 6-byte
/// record is a format record by its length and goes to the core as a rate
/// (whatever the rate); a 6-byte record without the magic is malformed,
/// discarded with no status code (pending bytes stay pending) and logged
/// once; every other record is audio bytes, staged, never past their
/// record, and joined into one sequence by the core (§2.2).
unsafe fn read_record(s: &mut EncodeAudioState) -> Read {
    let sys = &*s.syscalls;
    let pcm = s.pcm_in;
    let m = &mut s.mp3;
    let rec = dev_channel_record_len(sys, pcm);
    if rec <= 0 {
        return Read::Empty;
    }
    let rec = rec as usize;
    if !m.mid_record && rec == format::LEN {
        let mut r = [0u8; format::LEN];
        if (sys.channel_read)(pcm, r.as_mut_ptr(), format::LEN) != format::LEN as i32 {
            return Read::Empty;
        }
        match format::parse(&r) {
            Some(rate) => m.enc().set_rate(rate),
            None => {
                if m.malformed == 0 {
                    log(sys, 2, b"[encode_audio] malformed 6-byte record dropped");
                }
                m.malformed = m.malformed.wrapping_add(1);
            }
        }
        return Read::Took;
    }
    let n = (sys.channel_read)(pcm, m.in_buf.as_mut_ptr(), IN_BUF.min(rec));
    if n <= 0 {
        return Read::Empty;
    }
    m.in_off = 0;
    m.in_len = n as u16;
    m.mid_record = (n as usize) < rec;
    Read::Took
}

/// The finish [spec r05 §13.5, §14.1 U9]: the Info/Xing frame and the held
/// frames, then `END`. A VBR/ABR full form first gathers its seek table
/// from the held frames, one slice per step. Whether a slice ran (the
/// step's unit of work).
fn finish(m: &mut Side) -> bool {
    let full_scan = m.sink.full_at_end() && m.enc().needs_seek_scan();
    if full_scan {
        if !m.seeking {
            m.seeking = true;
            m.seek = m.enc().seek_begin();
        }
        let held_len = m.sink.held() as usize;
        // SAFETY: the held frames are the first `held` bytes of the
        // `hold_len`-byte buffer (the sink keeps them within it).
        let held = unsafe { core::slice::from_raw_parts(m.hold, held_len) };
        let enc = m.enc;
        // SAFETY: see `Side::enc`.
        let done = unsafe { (*enc).seek_step(&mut m.seek, held) };
        if !done {
            return true;
        }
    }
    let e = m.sink.finish();
    stage_file(m, e, None);
    m.rec_len = enc::write_end(&mut m.rec).unwrap_or(0) as u16;
    m.rec_off = 0;
    m.closed = true;
    full_scan
}

/// After a terminal fault: discard what input there is, then wait for more
/// (a write wakes the module, and a read that leaves bytes unread is owed a
/// pass) or, once the producer has hung up and nothing is left, finish.
unsafe fn discard_step(s: &mut EncodeAudioState) -> StepReturn {
    // [spec r05 §2.2]
    let sys = &*s.syscalls;
    let n = (sys.channel_read)(s.pcm_in, s.mp3.in_buf.as_mut_ptr(), IN_BUF);
    if n <= 0 && stream_status(sys, s.pcm_in) != StreamStatus::Open {
        return StepReturn::Done;
    }
    StepReturn::Continue
}

/// `module_step` for `codec = mp3`.
///
/// # Safety
/// `s` is a state `new` returned 0 for.
pub(super) unsafe fn step(s: &mut EncodeAudioState) -> StepReturn {
    let sys = &*s.syscalls;
    if s.mp3.failed {
        return discard_step(s);
    }
    for _ in 0..IO_PASSES {
        drain_all(s);
        if s.mp3.owes() {
            // The consumer is behind: wait for it.
            return StepReturn::Continue;
        }
        if s.mp3.closed {
            // Every output is complete; discard input until the producer
            // hangs up [spec r05 §2.2: a `stop` rate change discards the
            // rest of the input].
            if !s.mp3.hung_up {
                let n = (sys.channel_read)(s.pcm_in, s.mp3.in_buf.as_mut_ptr(), IN_BUF);
                if n > 0 || stream_status(sys, s.pcm_in) == StreamStatus::Open {
                    return StepReturn::Continue;
                }
            }
            return StepReturn::Done;
        }
        if take_frame(&mut s.mp3) {
            log_events(s);
            continue;
        }
        if s.mp3.enc().finished() {
            if finish(&mut s.mp3) {
                // A seek-table slice was this step's unit.
                drain_all(s);
                return StepReturn::Burst;
            }
            continue;
        }
        // Input: hand staged bytes to the core.
        let m = &mut s.mp3;
        if m.in_off < m.in_len {
            let (lo, hi) = (m.in_off as usize, m.in_len as usize);
            // SAFETY: see `Side::enc`; the encoder is a separate heap block,
            // so it does not alias `in_buf`.
            let took = unsafe { (*m.enc).push(&m.in_buf[lo..hi]) };
            m.in_off += took as u16;
            if m.in_off < m.in_len {
                // The look-ahead is full: work first.
                break;
            }
            m.in_off = 0;
            m.in_len = 0;
        }
        if check_failed(s) {
            return discard_step(s);
        }
        log_events(s);
        if s.mp3.hung_up || s.mp3.enc().input_ended() || s.mp3.enc().room() == 0 {
            break;
        }
        // The hang-up is seen before the read, so a read that then finds
        // nothing is the true end.
        let hung_up = stream_status(sys, s.pcm_in) != StreamStatus::Open;
        match read_record(s) {
            Read::Took => {
                if check_failed(s) {
                    return discard_step(s);
                }
                log_events(s);
            }
            Read::Empty if hung_up => {
                s.mp3.hung_up = true;
                s.mp3.enc().end_input();
                if check_failed(s) {
                    return discard_step(s);
                }
                log_events(s);
            }
            Read::Empty => break,
        }
    }
    // One unit of the core's work per step [spec r05 §14.1].
    let did = s.mp3.enc().step() != Work::Idle;
    log_events(s);
    drain_all(s);
    if did || s.mp3.owes() {
        StepReturn::Burst
    } else {
        StepReturn::Continue
    }
}
