//! `codec = flac`: FLAC, from the `flac_enc` clean room's released
//! specification r01 (`.context/clean_room/flac_enc/spec/
//! flac_enc_r01_released.md`, cited as "spec r01"; core
//! `modules/common/flac_enc.rs`), integer arithmetic only.
//!
//! The native FLAC stream (`fLaC`, STREAMINFO, VORBIS_COMMENT, optional
//! PADDING, the frames) goes to `file` [spec r01 §2.5]. STREAMINFO is exact
//! (frame sizes, total, MD5) when the stream fits `hold_bytes` and
//! `flac_streaminfo = hold`; otherwise it carries the spill form
//! [spec r01 §3.6]. fluxor has no FLAC codec byte yet (questions.md F-1),
//! so a graph that wires `encoded` with `codec = flac` is refused at
//! construction with `E_PARAM` [spec r01 §2.6, D-42].
//!
//! The core lives on the module heap: its state, the block and analysis
//! buffers sized by the parameters [spec r01 §13], and the hold buffer
//! (`hold_bytes`, `hold` only). A step runs at most one of the core's
//! units of work [spec r01 §12.1] and otherwise moves bytes: records in
//! (audio bytes form one sequence across records, a frame taking its place
//! at its fourth byte, §2.2), the stream out under backpressure. Output
//! never depends on record sizes, reads, slicing or drain rate
//! [spec r01 §1.4].
//!
//! Parameters 31–34 [spec r01 §2.4, D-35].

use abi::contracts::audio_sample::format;
use abi::SyscallTable;
use fluxor_abi as abi;
use fluxor_rt::*;

use super::EncodeAudioState;

#[path = "../../common/flac_enc.rs"]
pub mod flac_enc;

use flac_enc::{Buffers, Code, FlacEncoder, Mode, Params, RateChange, StreamInfo, Work};

/// Input staging for one read.
const IN_BUF: usize = 4096;
/// I/O passes per step (each moves bytes only; the core runs one unit).
const IO_PASSES: u32 = 8;

// The log line of each status code [spec r01 §2.7], one run of bytes
// rather than a table of pointers a position-independent module cannot
// hold; indexed by `code_index`.
name_table!(
    CODE_TEXT = [
        b"[encode_audio] E_RATE_CHANGE: a format record changed the rate",
        b"[encode_audio] E_PARTIAL_FRAME: trailing bytes of a frame discarded",
        b"[encode_audio] E_HOLD_SPILL: hold buffer full, STREAMINFO written as unknown",
        b"[encode_audio] E_PARAM: a parameter outside its domain",
        b"[encode_audio] E_RATE_RANGE: the input's rate is outside the FLAC rate set",
    ]
);

fn code_text(c: Code) -> &'static [u8] {
    CODE_TEXT.get(match c {
        Code::RateChange => 0,
        Code::PartialFrame => 1,
        Code::HoldSpill => 2,
        Code::Param => 3,
        Code::RateRange => 4,
    })
}

/// `codec = flac`'s parameters and running state, inside the module state.
#[repr(C)]
pub struct Side {
    // ── parameters 31–34 [spec r01 §2.4] ──
    pub level: u8,
    pub streaminfo: u8,
    pub block_size: u32,
    pub padding: u32,

    enc: *mut FlacEncoder<'static>,

    in_buf: [u8; IN_BUF],
    in_len: u16,
    in_off: u16,
    /// The head of `pcm` is the rest of a record already begun.
    mid_record: bool,
    /// The producer hung up and its input is all read.
    hung_up: bool,
    failed: bool,
    limit_logged: bool,
    logged: u8,
    malformed: u32,
}

unsafe fn log(sys: &SyscallTable, level: u8, msg: &[u8]) {
    dev_log(sys, level, msg.as_ptr(), msg.len());
}

impl Side {
    /// The core's parameters, or `None` for a value outside its domain
    /// [spec r01 §2.4].
    fn params(&self, s: &EncodeAudioState) -> Option<Params> {
        let p = Params {
            channels: s.channels,
            bps: 16,
            sample_rate: s.sample_rate,
            level: self.level,
            block_size: u16::try_from(self.block_size).ok()?,
            padding: self.padding,
            streaminfo: match self.streaminfo {
                0 => StreamInfo::Hold,
                1 => StreamInfo::Stream,
                _ => return None,
            },
            hold_bytes: s.hold_bytes,
            rate_change: match s.rate_change {
                0 => RateChange::Stop,
                1 => RateChange::Keep,
                _ => return None,
            },
        };
        // `sample_format` stays `s16` [spec r01 §2.4].
        if s.sample_format != 0 || !p.valid(Mode::Module) {
            return None;
        }
        Some(p)
    }

    fn enc(&mut self) -> &mut FlacEncoder<'static> {
        // SAFETY: `enc` is set in `new` to a heap block of the encoder's
        // size and alignment, written in place, and never freed.
        unsafe { &mut *self.enc }
    }
}

/// The module's largest configuration: stereo, level 2, the largest
/// block, so the most of every buffer [spec r01 §13].
const WORST: Params = Params {
    channels: 2,
    bps: 16,
    sample_rate: 48_000,
    level: 2,
    block_size: flac_enc::BLOCK_MAX as u16,
    padding: 0,
    streaminfo: StreamInfo::Hold,
    hold_bytes: 0,
    rate_change: RateChange::Stop,
};

/// One heap block: a 16-byte allocation header and alignment slack.
const fn block(bytes: usize, align: usize) -> usize {
    bytes + 16 + align
}

/// The heap `new` takes at most besides the hold buffer: the encoder and
/// its three buffers at the largest configuration.
pub const HEAP: usize = {
    let s = WORST.sizes();
    block(
        core::mem::size_of::<FlacEncoder<'static>>(),
        core::mem::align_of::<FlacEncoder<'static>>(),
    ) + block(s.samples * 4, 4)
        + block(s.rice * 8, 8)
        + block(s.frame, 1)
};

/// Allocate `n` values of `T`, aligned; null when the host cannot.
unsafe fn alloc<T>(sys: &SyscallTable, n: usize) -> *mut T {
    let bytes = n * core::mem::size_of::<T>();
    let p = (sys.heap_alloc)(bytes.max(1) as u32);
    if p.is_null() || !(p as usize).is_multiple_of(core::mem::align_of::<T>()) {
        return core::ptr::null_mut();
    }
    core::ptr::write_bytes(p, 0, bytes);
    p as *mut T
}

/// `module_new` for `codec = flac`.
///
/// # Safety
/// `s` is the zeroed, parameter-parsed module state with `syscalls` set.
pub(super) unsafe fn new(s: &mut EncodeAudioState) -> i32 {
    let sys = &*s.syscalls;
    let Some(p) = s.flac.params(s) else {
        log(sys, 1, code_text(Code::Param));
        return -22;
    };
    // [spec r01 §2.6, D-42]: no FLAC codec byte in fluxor yet (F-1), so a
    // wired `encoded` output cannot be honoured: refused before any input.
    if dev_channel_port(sys, 1, 1) >= 0 {
        log(
            sys,
            1,
            b"[encode_audio] E_PARAM: flac: the encoded output needs a FLAC codec id in fluxor (F-1); use the file output",
        );
        return -22;
    }
    // Memory the host cannot provide [spec r01 §2.4]: refuse to start with
    // the host's out-of-memory status, nothing written, no input read;
    // never start with less or change policy.
    let sz = p.sizes();
    let e = alloc::<FlacEncoder<'static>>(sys, 1);
    let samples = alloc::<i32>(sys, sz.samples);
    let rice = alloc::<u64>(sys, sz.rice);
    let frame = alloc::<u8>(sys, sz.frame);
    let hold = if sz.hold > 0 {
        alloc::<u8>(sys, sz.hold)
    } else {
        core::ptr::NonNull::<u8>::dangling().as_ptr()
    };
    if e.is_null() || samples.is_null() || rice.is_null() || frame.is_null() || hold.is_null() {
        log(
            sys,
            1,
            b"[encode_audio] refusing to construct: heap too small for the FLAC encoder",
        );
        return -12;
    }
    // SAFETY: each block is the heap's, of the size asked, aligned for its
    // type, zeroed, and never freed: the slices live as long as the module.
    let buf = Buffers {
        samples: core::slice::from_raw_parts_mut(samples, sz.samples),
        rice: core::slice::from_raw_parts_mut(rice, sz.rice),
        frame: core::slice::from_raw_parts_mut(frame, sz.frame),
        hold: core::slice::from_raw_parts_mut(hold, sz.hold),
    };
    match FlacEncoder::new(p, Mode::Module, buf) {
        Ok(enc) => core::ptr::write(e, enc),
        Err(c) => {
            log(sys, 1, code_text(c));
            return -22;
        }
    }
    s.flac.enc = e;
    0
}

/// Write as much of the core's owed output to `file` as it takes now.
unsafe fn drain(s: &mut EncodeAudioState) {
    let sys = &*s.syscalls;
    let file = s.file_out;
    let enc = s.flac.enc();
    loop {
        let out = enc.output();
        if out.is_empty() {
            return;
        }
        let room = dev_channel_writable(sys, file);
        let n = if room < 0 {
            out.len()
        } else {
            out.len().min(room as usize)
        };
        if n == 0 {
            return;
        }
        let w = (sys.channel_write)(file, out.as_ptr(), n);
        if w <= 0 {
            return;
        }
        enc.consume(w as usize);
    }
}

/// Log the status codes not yet logged, each once, in the core's order
/// [spec r01 §2.7], and the frame limit once [spec r01 §3.8].
unsafe fn log_events(s: &mut EncodeAudioState) {
    let sys = &*s.syscalls;
    let f = &mut s.flac;
    // SAFETY: see `Side::enc`.
    let enc = &*f.enc;
    let list = enc.status();
    for &c in list.get(usize::from(f.logged)..).unwrap_or(&[]) {
        let level = match c {
            Code::Param | Code::RateRange => 1,
            _ => 2,
        };
        log(sys, level, code_text(c));
    }
    f.logged = list.len() as u8;
    if enc.frame_limit_reached() && !f.limit_logged {
        f.limit_logged = true;
        log(
            sys,
            2,
            b"[encode_audio] flac: the stream reached the FLAC frame limit; the rest of the input is discarded",
        );
    }
}

/// A terminal code: logged once, after any code before it; no output
/// [spec r01 §2.7 rule 2].
unsafe fn check_failed(s: &mut EncodeAudioState) -> bool {
    if s.flac.failed {
        return true;
    }
    if s.flac.enc().failed().is_some() {
        s.flac.failed = true;
        log_events(s);
        return true;
    }
    false
}

enum Read {
    Took,
    Empty,
}

/// Read the record at the head of `pcm` [spec r01 §2.8]: a 6-byte record
/// beginning `F0 A5` is a format record and goes to the core as a rate; a
/// 6-byte record without the magic is malformed, discarded with no status
/// code (pending bytes stay pending) and logged once; every other record
/// is audio bytes, staged, never past their record.
unsafe fn read_record(s: &mut EncodeAudioState) -> Read {
    let sys = &*s.syscalls;
    let pcm = s.pcm_in;
    let f = &mut s.flac;
    let rec = dev_channel_record_len(sys, pcm);
    if rec <= 0 {
        return Read::Empty;
    }
    let rec = rec as usize;
    if !f.mid_record && rec == format::LEN {
        let mut r = [0u8; format::LEN];
        if (sys.channel_read)(pcm, r.as_mut_ptr(), format::LEN) != format::LEN as i32 {
            return Read::Empty;
        }
        match format::parse(&r) {
            Some(rate) => f.enc().set_rate(rate),
            None => {
                if f.malformed == 0 {
                    log(sys, 2, b"[encode_audio] malformed 6-byte record dropped");
                }
                f.malformed = f.malformed.wrapping_add(1);
            }
        }
        return Read::Took;
    }
    let n = (sys.channel_read)(pcm, f.in_buf.as_mut_ptr(), IN_BUF.min(rec));
    if n <= 0 {
        return Read::Empty;
    }
    f.in_off = 0;
    f.in_len = n as u16;
    f.mid_record = (n as usize) < rec;
    Read::Took
}

/// After a terminal fault: discard what input there is, then wait for more
/// (a write wakes the module, and a read that leaves bytes unread is owed a
/// pass) or, once the producer has hung up and nothing is left, finish.
unsafe fn discard_step(s: &mut EncodeAudioState) -> StepReturn {
    // [spec r01 §2.2]
    if discard(s) {
        StepReturn::Done
    } else {
        StepReturn::Continue
    }
}

/// Discard input until the producer hangs up; whether it has.
unsafe fn discard(s: &mut EncodeAudioState) -> bool {
    let sys = &*s.syscalls;
    if s.flac.hung_up {
        return true;
    }
    let n = (sys.channel_read)(s.pcm_in, s.flac.in_buf.as_mut_ptr(), IN_BUF);
    n <= 0 && stream_status(sys, s.pcm_in) != StreamStatus::Open
}

/// `module_step` for `codec = flac`.
///
/// # Safety
/// `s` is a state `new` returned 0 for.
pub(super) unsafe fn step(s: &mut EncodeAudioState) -> StepReturn {
    let sys = &*s.syscalls;
    if s.flac.failed {
        return discard_step(s);
    }
    for _ in 0..IO_PASSES {
        drain(s);
        if !s.flac.enc().output().is_empty() {
            // The consumer is behind: wait for it.
            return StepReturn::Continue;
        }
        if s.flac.enc().finished() {
            // The stream is complete; discard input until the producer
            // hangs up [spec r01 §2.2: a `stop` rate change discards the
            // rest of the input].
            return if discard(s) {
                StepReturn::Done
            } else {
                StepReturn::Continue
            };
        }
        // Input: hand staged bytes to the core.
        let f = &mut s.flac;
        if f.in_off < f.in_len {
            let (lo, hi) = (usize::from(f.in_off), usize::from(f.in_len));
            // SAFETY: see `Side::enc`; the encoder is a separate heap
            // block, so it does not alias `in_buf`.
            let took = (*f.enc).push(&f.in_buf[lo..hi]);
            f.in_off += took as u16;
            if f.in_off < f.in_len {
                // The block is full: work first.
                break;
            }
            f.in_off = 0;
            f.in_len = 0;
        }
        if check_failed(s) {
            return discard_step(s);
        }
        log_events(s);
        if s.flac.hung_up || s.flac.enc().input_ended() {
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
                s.flac.hung_up = true;
                s.flac.enc().end_input();
                if check_failed(s) {
                    return discard_step(s);
                }
                log_events(s);
            }
            Read::Empty => break,
        }
    }
    // One unit of the core's work per step [spec r01 §12.1].
    let w = s.flac.enc().step();
    log_events(s);
    drain(s);
    if w == Work::Unit || !s.flac.enc().output().is_empty() || s.flac.enc().finished() {
        StepReturn::Burst
    } else {
        StepReturn::Continue
    }
}
