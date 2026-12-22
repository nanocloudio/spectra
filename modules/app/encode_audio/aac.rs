//! `codec = aac`: the AAC-LC path of `encode_audio`.
//!
//! Produced under the `aac_enc` clean room (`.context/clean_room/aac_enc/`;
//! released specification `spec/aac_enc_r03_released.md`, cited below as
//! "spec r03"). The encoder is the shared core `modules/common/aac_enc.rs`
//! (its header carries the provenance table); this file is its fluxor
//! wrapper, kept apart from the WAV path in `mod.rs`:
//!
//! * **`pcm`** (in[0]) is read record by record with the shared input model
//!   [spec r03 §2.7]: a format record goes to the encoder as a rate record,
//!   sample-record bytes in any split.
//! * **`file`** (out[0]) gets the ADTS file [spec r03 §2.4].
//! * **`encoded`** (out[1], optional) gets the fluxor encoded-media record
//!   stream (`abi::contracts::encoded`): `STREAM` once `fs` is fixed, one
//!   `UNIT` per frame (KEY, `pts = 1024 (t − 1)`), `END` [spec r03 §2.3].
//!   Unwired, nothing is produced or buffered for it (§2.8 Q4).
//!
//! **Bounded steps** [spec r03 §14.4, D-53]: a step runs the encoder's work
//! items (and ingests records, item I-1: at most 4096 bytes each, a larger
//! record as several items [spec r03 §14.4, C3-4]) while the sum of their stated
//! bounds stays within `aac_enc::STEP_BUDGET` (150 000 Cortex-M33
//! instructions, about 1.3 ms at 150 MHz), and always at least one. Both
//! outputs drain straight from the encoder's one output frame
//! [spec r03 §14.1]. The bytes never depend on how input arrived, how steps
//! were sliced or how fast either output drains [spec r03 §4.2, §15].
//!
//! **Quantiser table** [spec r03 §14.2, §14.3]: on a 32-bit microcontroller
//! (`target_arch = "arm"`) the compact table (4 KiB of constants, no heap);
//! elsewhere the full 128 KiB table on the heap, built at construction.
//! The bytes are the same.

use abi::contracts::encoded as enc;

use super::*;

#[path = "../../common/aac_enc.rs"]
pub mod aac_enc;

use aac_enc::{Encoder, Params, Theta, ADTS_HEADER, STEP_BUDGET};

/// The full Θ on the heap [spec r03 §14.2]: everywhere but a 32-bit
/// microcontroller, which uses the compact table.
const FULL_THETA: bool = !cfg!(target_arch = "arm");

/// Record outbox: `STREAM` (12 + 2 config) and one `UNIT` header (18), or
/// `END` (1); a unit's payload drains from the encoder's frame.
const SMALL: usize = 40;

/// `rate_control` [spec r03 §2.2].
const RC_VBR: u8 = 1;
/// `packing` [spec r03 §2.2, D-12].
const PACKING_ADTS: u8 = 1;

/// The AAC side of the module state: parameters 11–15 [spec r03 §2.2] and
/// the running encoder. Zeroed memory is a valid (idle) value.
#[repr(C)]
pub(super) struct Side {
    // ── parameters [spec r03 §2.2] ──
    pub(super) bitrate: u32,
    pub(super) cutoff: u32,
    pub(super) rate_control: u8,
    pub(super) quality: u8,
    pub(super) packing: u8,
    stream_done: bool,
    end_queued: bool,
    /// The encoder's held frame is draining to the outputs.
    frame_out: bool,
    _pad: [u8; 2],

    // ── heap: the encoder, and the full Θ where used [spec r03 §14.1] ──
    enc: *mut Encoder,
    theta: *mut Theta,
    encoded_out: i32,

    /// The held frame's ADTS bytes not yet taken by `file`.
    file_off: u16,
    file_len: u16,
    /// The `encoded` payload range of the held frame, not yet taken.
    pay_off: u16,
    pay_end: u16,
    small_off: u8,
    small_len: u8,
    small: [u8; SMALL],
}

/// Non-terminal events, logged once each [spec r03 §2.6].
const EVENTS: [(u8, &[u8]); 2] = [
    (
        aac_enc::event::RATE_CHANGE,
        b"[encode_audio] E_RATE_CHANGE: a rate record changed the stream rate",
    ),
    (
        aac_enc::event::PARTIAL_FRAME,
        b"[encode_audio] E_PARTIAL_FRAME: trailing bytes of a frame discarded",
    ),
];

/// Each heap block's slack: 16 bytes of alignment and a 16-byte header.
const SLACK: usize = 16 + 16;

/// The heap `new` takes [spec r03 §14.1, §14.2]: the encoder, and the full
/// Θ unless the build uses the compact table.
pub(super) const HEAP: usize = core::mem::size_of::<Encoder>()
    + SLACK
    + if FULL_THETA {
        core::mem::size_of::<Theta>() + SLACK
    } else {
        0
    };

/// The encoder's own state (no Θ), for the sizing report.
pub(super) const STATE: usize = core::mem::size_of::<Encoder>();

/// A heap block of `size` bytes aligned to 16, zeroed.
unsafe fn alloc_zeroed(sys: &SyscallTable, size: usize) -> *mut u8 {
    let p = (sys.heap_alloc)((size + 16) as u32);
    if p.is_null() {
        return p;
    }
    let a = p.add(p.align_offset(16));
    core::ptr::write_bytes(a, 0, size);
    a
}

/// Construction for `codec = aac` [spec r03 §2.2, §2.8 Q1]: `E_PARAM` (and
/// no output) for a value outside its domain; the host's out-of-memory
/// status, not `E_PARAM`, when the heap cannot hold the encoder
/// [spec r03 §2.7 item 9].
pub(super) unsafe fn new(s: &mut EncodeAudioState, out_chan: i32) -> i32 {
    let sys = &*s.syscalls;
    let p = Params {
        channels: s.channels,
        sample_rate: s.sample_rate,
        rate_change_keep: s.rate_change == 1,
        bitrate: s.aac.bitrate,
        vbr: s.aac.rate_control == RC_VBR,
        quality: s.aac.quality,
        cutoff: s.aac.cutoff,
    };
    let ok = s.sample_format == 0
        && s.rate_change <= 1
        && s.aac.rate_control <= 1
        && s.aac.packing <= 1
        && p.validate().is_ok();
    if !ok {
        log(sys, 1, Fault::Param.text());
        return -22;
    }
    let e = alloc_zeroed(sys, core::mem::size_of::<Encoder>()) as *mut Encoder;
    let t = if FULL_THETA {
        alloc_zeroed(sys, core::mem::size_of::<Theta>()) as *mut Theta
    } else {
        core::ptr::null_mut()
    };
    if e.is_null() || (FULL_THETA && t.is_null()) {
        log(
            sys,
            1,
            b"[encode_audio] refusing to construct: heap too small for the AAC encoder",
        );
        return -12;
    }
    // Zeroed memory is a valid `Encoder` and `Theta` (integers only).
    if (*e).reset(p).is_err() {
        log(sys, 1, Fault::Param.text());
        return -22;
    }
    if !t.is_null() {
        (*t).fill();
    }
    s.aac.enc = e;
    s.aac.theta = t;
    s.file_out = out_chan;
    s.aac.encoded_out = dev_channel_port(sys, 1, 1);
    0
}

/// Write as much of `buf[*off..len]` to `chan` as it takes now.
unsafe fn drain(sys: &SyscallTable, chan: i32, buf: &[u8], off: &mut usize, len: usize) {
    if *off >= len {
        return;
    }
    let pending = &buf[*off..len];
    let room = dev_channel_writable(sys, chan);
    let n = if room < 0 {
        pending.len()
    } else {
        pending.len().min(room as usize)
    };
    if n > 0 {
        let w = (sys.channel_write)(chan, pending.as_ptr(), n);
        if w > 0 {
            *off += w as usize;
        }
    }
}

unsafe fn log_events(s: &mut EncodeAudioState) {
    let order = (*s.aac.enc).raised_order();
    for &bit in &order[s.logged as usize..] {
        for (b, text) in EVENTS {
            if b == bit {
                log(&*s.syscalls, 2, text);
            }
        }
    }
    s.logged = order.len() as u8;
}

/// A terminal fault from the encoder, logged once (after any non-terminal
/// one, [spec r03 §2.7 item 7]).
unsafe fn check_failed(s: &mut EncodeAudioState) -> bool {
    log_events(s);
    match (*s.aac.enc).failed() {
        Some(aac_enc::Error::RateRange) => {
            fail(s, Fault::RateRange);
            true
        }
        // `E_PARAM` is raised at construction only [spec r03 §2.6, D-57];
        // a running encoder reports `E_RATE_RANGE` alone.
        Some(aac_enc::Error::Param) => {
            fail(s, Fault::Param);
            true
        }
        None => false,
    }
}

/// Read the record at the head of `pcm`: a format record goes to the
/// encoder; sample-record bytes go to the input staging, never past the end
/// of their record [spec r03 §2.7 items 1, 8].
unsafe fn read_record(s: &mut EncodeAudioState) -> bool {
    let sys = &*s.syscalls;
    let rec = dev_channel_record_len(sys, s.pcm_in);
    if rec <= 0 {
        return false;
    }
    let rec = rec as usize;
    if !s.mid_record && rec == format::LEN {
        let mut r = [0u8; format::LEN];
        if (sys.channel_read)(s.pcm_in, r.as_mut_ptr(), format::LEN) != format::LEN as i32 {
            return false;
        }
        match format::parse(&r) {
            Some(rate) => (*s.aac.enc).rate(rate),
            None => {
                if s.malformed == 0 {
                    log(sys, 2, b"[encode_audio] malformed 6-byte record dropped");
                }
                s.malformed = s.malformed.wrapping_add(1);
            }
        }
        return true;
    }
    let n = (sys.channel_read)(s.pcm_in, s.in_buf.as_mut_ptr(), IN_BUF.min(rec));
    if n <= 0 {
        return false;
    }
    s.in_off = 0;
    s.in_len = n as u16;
    s.mid_record = (n as usize) < rec;
    true
}

/// Append a record to the outbox; nothing when `encoded` is unwired
/// [spec r03 §2.8 Q4].
fn queue_small(a: &mut Side, f: impl FnOnce(&mut [u8]) -> Option<usize>) {
    if a.encoded_out < 0 {
        return;
    }
    let at = a.small_len as usize;
    if let Some(n) = f(&mut a.small[at..]) {
        a.small_len += n as u8;
    }
}

/// Queue `STREAM` [spec r03 §2.3 item 1, §2.5].
unsafe fn queue_stream(s: &mut EncodeAudioState) -> bool {
    let Some(si) = (*s.aac.enc).stream_info() else {
        return false;
    };
    let a = &mut s.aac;
    let adts = a.packing == PACKING_ADTS;
    queue_small(a, |b| {
        if adts {
            enc::write_stream(
                b,
                enc::CODEC_AAC,
                enc::PACKING_FRAMED,
                si.channels,
                si.fs,
                &[],
            )
        } else {
            enc::write_stream(
                b,
                enc::CODEC_AAC,
                enc::PACKING_RAW,
                si.channels,
                si.fs,
                &si.asc,
            )
        }
    });
    a.stream_done = true;
    true
}

/// A coded frame: the file takes its ADTS frame, `encoded` a `UNIT` header
/// and the payload, both from the encoder's frame [spec r03 §2.3 item 2,
/// §2.4, D-44].
fn frame_out(a: &mut Side, f: &aac_enc::Frame) {
    a.file_off = 0;
    a.file_len = (ADTS_HEADER + f.len) as u16;
    let (start, plen) = if a.packing == PACKING_ADTS {
        (0, ADTS_HEADER + f.len)
    } else {
        (ADTS_HEADER, f.len)
    };
    a.pay_off = start as u16;
    a.pay_end = (start + plen) as u16;
    if a.encoded_out < 0 {
        a.pay_off = a.pay_end;
    }
    // Every AAC unit is KEY, never fragmented, `pts_minus_dts = 0`.
    queue_small(a, |b| {
        enc::write_unit_header(b, enc::FLAG_KEY, plen as u32, f.pts, 0)
    });
    a.frame_out = true;
}

/// Drain both outputs; release the encoder's frame once both took it.
/// True when something moved.
unsafe fn drain_all(s: &mut EncodeAudioState) -> bool {
    let sys = &*s.syscalls;
    let file_out = s.file_out;
    let a = &mut s.aac;
    let e = &mut *a.enc;
    let before = (a.file_off, a.small_off, a.pay_off);
    if a.frame_out {
        let mut off = a.file_off as usize;
        drain(sys, file_out, e.adts_frame(), &mut off, a.file_len as usize);
        a.file_off = off as u16;
    }
    if a.encoded_out >= 0 {
        let mut off = a.small_off as usize;
        drain(sys, a.encoded_out, &a.small, &mut off, a.small_len as usize);
        a.small_off = off as u8;
        if a.small_off == a.small_len {
            a.small_off = 0;
            a.small_len = 0;
            if a.frame_out {
                let mut off = a.pay_off as usize;
                drain(
                    sys,
                    a.encoded_out,
                    e.adts_frame(),
                    &mut off,
                    a.pay_end as usize,
                );
                a.pay_off = off as u16;
            }
        }
    }
    if a.frame_out && a.file_off == a.file_len && a.pay_off == a.pay_end && a.small_len == 0 {
        a.frame_out = false;
        e.release();
    }
    before != (a.file_off, a.small_off, a.pay_off)
}

/// After a terminal fault: discard what input there is, then wait for more
/// (a write wakes the module, and a read that leaves bytes unread is owed a
/// pass) or, once the producer has hung up and nothing is left, finish.
unsafe fn discard_step(s: &mut EncodeAudioState) -> StepReturn {
    // [spec r03 §2.7 items 2, 4]
    let sys = &*s.syscalls;
    let n = (sys.channel_read)(s.pcm_in, s.in_buf.as_mut_ptr(), IN_BUF);
    if n <= 0 && stream_status(sys, s.pcm_in) != StreamStatus::Open {
        return StepReturn::Done;
    }
    StepReturn::Continue
}

/// One step of `codec = aac` [spec r03 §14.4].
pub(super) unsafe fn step(s: &mut EncodeAudioState) -> StepReturn {
    let sys = &*s.syscalls;
    if s.failed {
        return discard_step(s);
    }
    let theta: Option<&Theta> = if s.aac.theta.is_null() {
        None
    } else {
        Some(&*s.aac.theta)
    };
    let full = theta.is_some();
    // Instructions of the items run so far in this step [spec r03 §14.4].
    let mut spent: u32 = 0;
    loop {
        let moved = drain_all(s);
        if !s.aac.stream_done && queue_stream(s) {
            continue;
        }
        // Encoder work, item by item.
        if let Some(b) = (*s.aac.enc).next_bound(full) {
            if spent > 0 && spent + b > STEP_BUDGET {
                return StepReturn::Burst;
            }
            spent += b;
            if let Some(f) = (*s.aac.enc).run_item(theta) {
                frame_out(&mut s.aac, &f);
            }
            continue;
        }
        if (*s.aac.enc).finished() {
            if s.aac.frame_out || s.aac.small_len != 0 {
                if moved {
                    continue;
                }
                // A consumer is behind: wait for it.
                return StepReturn::Continue;
            }
            if !s.aac.end_queued {
                if !s.aac.stream_done {
                    queue_stream(s);
                }
                queue_small(&mut s.aac, enc::write_end);
                s.aac.end_queued = true;
                continue;
            }
            // A `stop` rate change ends the stream before the producer
            // does: discard the rest of the input until it hangs up
            // [spec r03 §2.1 item 3].
            if !s.input_ended {
                let hung_up = stream_status(sys, s.pcm_in) != StreamStatus::Open;
                let n = (sys.channel_read)(s.pcm_in, s.in_buf.as_mut_ptr(), IN_BUF);
                if n > 0 {
                    continue;
                }
                if hung_up {
                    s.input_ended = true;
                    continue;
                }
                return StepReturn::Continue;
            }
            return StepReturn::Done;
        }
        // Input: ingest staged bytes (item I-1), else read a record.
        if s.in_off < s.in_len {
            let b = aac_enc::bound(aac_enc::item::INGEST);
            if spent > 0 && spent + b > STEP_BUDGET {
                return StepReturn::Burst;
            }
            let used = (*s.aac.enc).push(&s.in_buf[s.in_off as usize..s.in_len as usize]);
            if used == 0 {
                // The ring is full until the frame in progress is coded,
                // which waits for an output: wait for the consumer.
                if moved {
                    continue;
                }
                return StepReturn::Continue;
            }
            spent += b;
            s.in_off += used as u16;
            if s.in_off == s.in_len {
                s.in_off = 0;
                s.in_len = 0;
            }
            if check_failed(s) {
                return discard_step(s);
            }
            continue;
        }
        if s.input_ended {
            if moved {
                continue;
            }
            return StepReturn::Continue;
        }
        // The hang-up is seen BEFORE the read, so a read that finds nothing
        // after it is the true end [spec r03 §4.3].
        let hung_up = stream_status(sys, s.pcm_in) != StreamStatus::Open;
        if read_record(s) {
            if check_failed(s) {
                return discard_step(s);
            }
        } else if hung_up {
            s.input_ended = true;
            (*s.aac.enc).end_input();
            if check_failed(s) {
                return discard_step(s);
            }
        } else {
            if moved {
                continue;
            }
            return StepReturn::Continue;
        }
    }
}
