// FLAC codec kernel for the unified decoder.
//
// Reads a native FLAC stream (RFC 9639): the `fLaC` marker, the metadata
// blocks (STREAMINFO used, the rest skipped by length), then frames, each
// checked by its CRC-8 and CRC-16 before a sample of it goes out. Decoding
// itself is the `flac_dec` core (`modules/common/flac_dec.rs`), which is
// bit-exact at full depth; this file frames the bytes for it and turns its
// samples into the AudioSample record stream: one format record stating the
// rate, then whole stereo s16 frames.
//
// What an AudioSample stream can carry is what WAV carries: 16-bit, mono
// (upmixed by duplication) or stereo. Any other depth or channel count is
// refused whole and nothing is written, as `wav.rs` refuses it, until the
// contract carries sample formats (fluxor F8). The core decodes them all.
//
// A frame that fails a check — a CRC, a reserved value, a property that
// differs from STREAMINFO — is dropped, and the decoder resynchronises on the
// next sync code one byte on. A frame cut short by the end of input is
// dropped the same way. Neither ends the stream.
//
// Work per step: a step either scans a frame (walks its subframes and CRC,
// `SCAN_BUDGET` work units at most, resuming where the last step stopped) or
// reconstructs samples (`DECODE_BUDGET` at most, likewise resumable), so no
// frame — up to 65535 samples of verbatim or order-32 LPC — makes one tick
// long. The sync search is bounded the same way (`SYNC_SEARCH` bytes).
//
// Memory: the frame being assembled is held whole (the subframes of all
// channels are needed before the first interleaved sample exists), in one
// heap buffer sized from STREAMINFO — its maximum frame size when stated, else
// what a verbatim frame of its maximum block size takes — and grown, up to
// twice the verbatim bound, for a frame larger than STREAMINFO said. The
// root frees it on reset (`flac_release`). Everything else is in the state.

use super::abi::contracts::audio_sample::format;
use super::abi::SyscallTable;
use super::flac_dec as fd;
use super::{dev_log, drain_pending, track_pending, POLL_HUP, POLL_IN};
use fluxor_rt::{dev_wake_self, StepReturn};

// ============================================================================
// Constants
// ============================================================================

/// Metadata staging: a block header, or the STREAMINFO body.
const HEAD_CAP: usize = 64;

/// Stereo frames per output write: 4096 bytes, the `audio` port's
/// `max_record`.
const OUT_FRAMES: usize = 1024;

/// Output staging in bytes.
const OUT_BUF_SIZE: usize = OUT_FRAMES * 4;

/// Largest input read a step.
const READ_CHUNK: usize = 2048;

/// Frame-header candidates tried a step before yielding, so a run of false
/// syncs costs bounded work per tick.
const CANDIDATE_BUDGET: u32 = 64;

/// Bytes searched for a sync code a step.
const SYNC_SEARCH: usize = 4096;

/// Work units (`flac_dec`'s metering: about one Rice code word each) a step
/// may spend scanning a frame. A step either scans or decodes, never both,
/// so this and [`DECODE_BUDGET`] each bound a whole step.
///
/// Sized against the MP3 and AAC decoders, which bound their steps by one
/// granule pair (1152 samples) and one block (1024). On the host harness
/// (`tests/codec_flac.rs`, `step_time_beside_mp3_and_aac`) a FLAC step at
/// these budgets takes about half the longest MP3 step and a quarter of the
/// longest AAC step, whatever the frame; scaled to a 150 MHz M33 that is
/// around a millisecond. A 4608-sample stereo frame takes about 16 steps.
pub const SCAN_BUDGET: u32 = 2048;

/// Work units a step may spend reconstructing samples: about 500 stereo
/// samples of an order-8 LPC subframe.
pub const DECODE_BUDGET: u32 = 2048;

/// Smallest frame buffer.
const MIN_FRAME_BUF: u32 = 1024;

#[repr(u8)]
#[derive(Clone, Copy, PartialEq)]
enum Phase {
    /// The 4-byte `fLaC` marker.
    Marker = 0,
    /// A metadata block header.
    BlockHeader = 1,
    /// The STREAMINFO body.
    StreamInfo = 2,
    /// The rest of a metadata block, discarded.
    SkipBlock = 3,
    /// Audio frames.
    Frames = 4,
    /// Finished, or refused: input is read and dropped.
    Done = 5,
}

// ============================================================================
// State
// ============================================================================

/// An all-zero `FlacState` is a valid value; `flac_init` sets every field
/// that matters.
#[repr(C)]
pub struct FlacState {
    pub syscalls: *const SyscallTable,
    pub input: super::input::Input,
    pub out_chan: i32,
    phase: Phase,
    /// The format record has gone out.
    rate_sent: u8,
    /// Channels in the stream, 1 or 2 once accepted.
    channels: u8,
    /// The blocking strategy of the first good frame: 0 none yet, 1 fixed,
    /// 2 variable. It must not change (§9.1).
    strategy: u8,
    /// The metadata block being read is the last.
    last_block: u8,
    /// A metadata block has been read (the first must be STREAMINFO).
    blocks_seen: u8,
    /// A frame is scanned and being decoded.
    decoding: u8,
    /// A candidate frame is being scanned (`scan`).
    scanning: u8,
    /// The candidate's blocking strategy, as `strategy` codes it.
    cand_strategy: u8,
    /// The input has hung up with nothing left to read.
    eof: u8,
    sample_rate: u32,
    bits: u32,
    max_block: u32,
    max_frame: u32,
    /// Bytes of the current metadata block still to discard.
    skip: u32,
    head_len: u16,
    pending_out: u16,
    pending_offset: u16,
    _pad: u16,
    /// Frame bytes: `buf[start..end]` is held, `cap` allocated.
    buf: *mut u8,
    cap: u32,
    start: u32,
    end: u32,
    /// The most `cap` may grow to.
    ceiling: u32,
    /// Work units the last step spent scanning or decoding (at most
    /// `SCAN_BUDGET` / `DECODE_BUDGET`).
    pub last_work: u32,
    /// Length of the frame being decoded.
    frame_len: u32,
    /// Frames dropped by a failed check.
    pub bad_frames: u32,
    /// Inter-channel samples in the stream (STREAMINFO; 0: unknown).
    total: u64,
    /// Inter-channel samples written.
    pub emitted: u64,
    head: [u8; HEAD_CAP],
    scan: fd::FrameScanner,
    dec: fd::FrameDecoder,
    pcm: [i32; 2 * OUT_FRAMES],
    out_buf: [u8; OUT_BUF_SIZE],
}

// ============================================================================
// Codec API (called by the codec root)
// ============================================================================

/// Initialize FLAC codec state.
pub unsafe fn flac_init(
    s: &mut FlacState,
    syscalls: *const SyscallTable,
    input: super::input::Input,
    out_chan: i32,
) {
    s.syscalls = syscalls;
    s.input = input;
    s.out_chan = out_chan;
    s.phase = Phase::Marker;
    s.rate_sent = 0;
    s.channels = 0;
    s.strategy = 0;
    s.last_block = 0;
    s.blocks_seen = 0;
    s.decoding = 0;
    s.scanning = 0;
    s.cand_strategy = 0;
    s.eof = 0;
    s.sample_rate = 0;
    s.bits = 0;
    s.max_block = 0;
    s.max_frame = 0;
    s.skip = 0;
    s.head_len = 0;
    s.pending_out = 0;
    s.pending_offset = 0;
    s.buf = core::ptr::null_mut();
    s.cap = 0;
    s.start = 0;
    s.end = 0;
    s.ceiling = 0;
    s.last_work = 0;
    s.frame_len = 0;
    s.bad_frames = 0;
    s.total = 0;
    s.emitted = 0;
    s.scan = fd::FrameScanner::default();
    s.dec = fd::FrameDecoder::new();
}

/// Replay the bytes format detection consumed (at most the root's 16-byte
/// detection buffer, so they fit the metadata staging).
pub unsafe fn flac_feed_detect(s: &mut FlacState, buf: *const u8, len: usize) {
    let n = len.min(HEAD_CAP);
    s.head[..n].copy_from_slice(core::slice::from_raw_parts(buf, n));
    s.head_len = n as u16;
}

/// The stream is over: every sample STREAMINFO counts has gone out, or the
/// stream was refused.
pub unsafe fn flac_is_done(s: &FlacState) -> bool {
    s.phase == Phase::Done
}

/// Free the frame buffer. The root calls this before it clears the state.
pub unsafe fn flac_release(s: &mut FlacState) {
    if !s.buf.is_null() && !s.syscalls.is_null() {
        ((*s.syscalls).heap_free)(s.buf);
    }
    s.buf = core::ptr::null_mut();
    s.cap = 0;
}

// ============================================================================
// Metadata
// ============================================================================

/// Top `head` up to `want` bytes from the input; true once it holds them.
/// Reads no further than `want`, so no frame byte lands here.
unsafe fn fill_head(s: &mut FlacState, sys: &SyscallTable, want: usize) -> bool {
    let have = s.head_len as usize;
    if have >= want {
        return true;
    }
    let poll = s.input.poll(sys, POLL_IN);
    if poll > 0 && (poll as u32) & POLL_IN != 0 {
        let read = s
            .input
            .read(sys, s.head.as_mut_ptr().add(have), want - have);
        if read > 0 {
            s.head_len += read as u16;
        }
    }
    s.head_len as usize >= want
}

fn consume_head(s: &mut FlacState, n: usize) {
    let len = s.head_len as usize;
    s.head.copy_within(n..len, 0);
    s.head_len = (len - n) as u16;
}

unsafe fn refuse(s: &mut FlacState, sys: &SyscallTable, why: &[u8]) {
    dev_log(sys, 1, why.as_ptr(), why.len());
    s.phase = Phase::Done;
}

/// Whether STREAMINFO describes a stream an AudioSample stream can carry:
/// 16-bit, mono or stereo, at a stated rate — what `wav.rs` admits.
fn carriable(info: &fd::StreamInfo) -> bool {
    (info.channels == 1 || info.channels == 2) && info.bits == 16 && info.sample_rate > 0
}

/// Bytes a frame of `block` samples takes with every subframe verbatim: the
/// longest header and the footer, and per channel the subframe header, a
/// wasted-bits count as long as the depth, and the side channel's extra bit.
fn verbatim_bound(block: u32, channels: u32, bits: u32) -> u32 {
    let per_channel = 1 + 5 + (block * (bits + 1)).div_ceil(8);
    fd::MAX_HEADER_LEN as u32 + 2 + channels * per_channel
}

/// Allocate the frame buffer and move to the frames, with whatever bytes
/// the metadata staging still holds.
unsafe fn begin_frames(s: &mut FlacState, sys: &SyscallTable) {
    let block = if s.max_block == 0 { 65535 } else { s.max_block };
    let bound = verbatim_bound(block, s.channels as u32, s.bits);
    s.ceiling = bound.saturating_mul(2);
    let want = if s.max_frame != 0 {
        s.max_frame.min(s.ceiling)
    } else {
        bound
    };
    let cap = want.max(MIN_FRAME_BUF);
    let p = (sys.heap_alloc)(cap);
    if p.is_null() {
        return refuse(s, sys, b"[flac] frame buffer alloc failed");
    }
    s.buf = p;
    s.cap = cap;
    let n = s.head_len as usize;
    core::ptr::copy_nonoverlapping(s.head.as_ptr(), p, n);
    s.start = 0;
    s.end = n as u32;
    s.head_len = 0;
    s.phase = Phase::Frames;
    dev_log(sys, 3, b"[flac] hdr ok".as_ptr(), 13);
}

unsafe fn step_metadata(s: &mut FlacState, sys: &SyscallTable) {
    match s.phase {
        Phase::Marker => {
            if !fill_head(s, sys, 4) {
                return;
            }
            if s.head[..4] != fd::MARKER {
                return refuse(s, sys, b"[flac] no marker");
            }
            consume_head(s, 4);
            s.phase = Phase::BlockHeader;
        }
        Phase::BlockHeader => {
            if !fill_head(s, sys, fd::BLOCK_HEADER_LEN) {
                return;
            }
            let h = match fd::parse_block_header([s.head[0], s.head[1], s.head[2], s.head[3]]) {
                Some(h) => h,
                None => return refuse(s, sys, b"[flac] bad metadata"),
            };
            consume_head(s, fd::BLOCK_HEADER_LEN);
            let first = s.blocks_seen == 0;
            s.blocks_seen = 1;
            s.last_block = h.last as u8;
            if first != (h.kind == fd::BLOCK_STREAMINFO) {
                // STREAMINFO first, and only once (§8.2).
                return refuse(s, sys, b"[flac] streaminfo not first");
            }
            if first {
                if (h.len as usize) < fd::STREAMINFO_LEN {
                    return refuse(s, sys, b"[flac] short streaminfo");
                }
                s.skip = h.len - fd::STREAMINFO_LEN as u32;
                s.phase = Phase::StreamInfo;
            } else {
                s.skip = h.len;
                s.phase = Phase::SkipBlock;
            }
        }
        Phase::StreamInfo => {
            if !fill_head(s, sys, fd::STREAMINFO_LEN) {
                return;
            }
            let info = fd::parse_streaminfo(&s.head[..fd::STREAMINFO_LEN]);
            consume_head(s, fd::STREAMINFO_LEN);
            let info = match info {
                Some(i) if carriable(&i) => i,
                // Refused whole: nothing is written, so a sink never plays
                // a depth or layout it cannot take as stereo s16.
                _ => return refuse(s, sys, b"[flac] fmt refused"),
            };
            s.channels = info.channels as u8;
            s.bits = info.bits;
            s.sample_rate = info.sample_rate;
            s.max_block = info.max_block;
            s.max_frame = info.max_frame;
            s.total = info.total_samples;
            s.phase = Phase::SkipBlock;
        }
        Phase::SkipBlock => {
            let from_head = (s.skip as usize).min(s.head_len as usize);
            consume_head(s, from_head);
            s.skip -= from_head as u32;
            if s.skip > 0 {
                let poll = s.input.poll(sys, POLL_IN);
                if poll > 0 && (poll as u32) & POLL_IN != 0 {
                    // Nothing is owed to the output yet, so its staging is
                    // free to take the discarded bytes.
                    let n = (s.skip as usize).min(OUT_BUF_SIZE);
                    let read = s.input.read(sys, s.out_buf.as_mut_ptr(), n);
                    if read > 0 {
                        s.skip -= read as u32;
                    }
                }
            }
            if s.skip == 0 {
                if s.last_block != 0 {
                    begin_frames(s, sys);
                } else {
                    s.phase = Phase::BlockHeader;
                }
            }
        }
        Phase::Frames | Phase::Done => {}
    }
}

// ============================================================================
// Frames
// ============================================================================

/// Read input onto the end of the frame buffer, first moving the held bytes
/// to its front when the end is reached.
unsafe fn refill(s: &mut FlacState, sys: &SyscallTable) {
    if s.start == s.end {
        s.start = 0;
        s.end = 0;
    } else if s.end == s.cap && s.start > 0 {
        let held = (s.end - s.start) as usize;
        core::ptr::copy(s.buf.add(s.start as usize), s.buf, held);
        s.start = 0;
        s.end = held as u32;
    }
    let room = ((s.cap - s.end) as usize).min(READ_CHUNK);
    if room == 0 {
        return;
    }
    let poll = s.input.poll(sys, POLL_IN | POLL_HUP);
    if poll <= 0 {
        return;
    }
    let poll = poll as u32;
    if poll & POLL_IN != 0 {
        let read = s.input.read(sys, s.buf.add(s.end as usize), room);
        if read > 0 {
            s.end += read as u32;
            s.eof = 0;
        }
    } else if poll & POLL_HUP != 0 {
        s.eof = 1;
    }
}

/// Double the frame buffer, up to the ceiling. False when it cannot grow.
unsafe fn grow(s: &mut FlacState, sys: &SyscallTable) -> bool {
    if s.cap >= s.ceiling {
        return false;
    }
    let cap = s.cap.saturating_mul(2).min(s.ceiling);
    let p = (sys.heap_realloc)(s.buf, cap);
    if p.is_null() {
        return false;
    }
    s.buf = p;
    s.cap = cap;
    true
}

/// Drop the candidate frame at `start`: resynchronise one byte on.
unsafe fn drop_candidate(s: &mut FlacState, sys: &SyscallTable, counted: bool) {
    s.start += 1;
    s.scanning = 0;
    if counted {
        s.bad_frames = s.bad_frames.saturating_add(1);
        let m = b"[flac] bad frame, resync";
        dev_log(sys, 2, m.as_ptr(), m.len());
    }
}

/// A frame runs past the buffered bytes. Once the input has ended it never
/// completes: drop it.
unsafe fn truncated(s: &mut FlacState, sys: &SyscallTable) {
    if s.eof != 0 {
        let m = b"[flac] truncated frame dropped";
        dev_log(sys, 2, m.as_ptr(), m.len());
        s.start = s.end;
        s.scanning = 0;
    }
}

/// Look for the next good frame in the buffer, scan it within `budget`
/// work units — resuming a scan an earlier step began — and, once it is
/// whole and its CRC holds, start decoding it. True when the budget ran out
/// with the scan unfinished.
unsafe fn find_frame(s: &mut FlacState, sys: &SyscallTable, budget: &mut u32) -> bool {
    for _ in 0..CANDIDATE_BUDGET {
        let held =
            core::slice::from_raw_parts(s.buf.add(s.start as usize), (s.end - s.start) as usize);
        if s.scanning == 0 {
            // Skip to the next sync code; a trailing 0xFF may begin one.
            let look = &held[..held.len().min(SYNC_SEARCH + 1)];
            match look.windows(2).position(fd::is_sync) {
                Some(0) => {}
                Some(i) => {
                    s.start += i as u32;
                    continue;
                }
                None => {
                    let keep = u32::from(look.last() == Some(&0xFF));
                    s.start += look.len() as u32 - keep;
                    return false;
                }
            }
            let h = match fd::parse_frame_header(held) {
                Ok(h) => h,
                Err(fd::Error::NeedMore) => {
                    truncated(s, sys);
                    return false;
                }
                // A false sync, most likely: not counted as a bad frame.
                Err(_) => {
                    drop_candidate(s, sys, false);
                    continue;
                }
            };
            let strategy = 1 + h.variable as u8;
            let same = h.channels == s.channels as u32
                && h.bits_or(s.bits) == s.bits
                && (h.sample_rate == 0 || h.sample_rate == s.sample_rate)
                && (s.strategy == 0 || s.strategy == strategy);
            if !same || s.scan.start(&h, s.bits).is_err() {
                drop_candidate(s, sys, false);
                continue;
            }
            s.scanning = 1;
            s.cand_strategy = strategy;
        }
        match s.scan.step(held, budget) {
            Ok(Some(layout)) => {
                let h = *s.scan.header();
                s.scanning = 0;
                if s.dec.start(held, &h, s.bits, &layout).is_err() {
                    drop_candidate(s, sys, true);
                    continue;
                }
                s.strategy = s.cand_strategy;
                s.decoding = 1;
                s.frame_len = layout.len as u32;
                return false;
            }
            // Out of budget: the scan resumes next step.
            Ok(None) => return true,
            Err(fd::Error::NeedMore) => {
                if s.eof != 0 {
                    truncated(s, sys);
                    return false;
                }
                if s.start == 0 && s.end == s.cap && !grow(s, sys) {
                    // Larger than any frame this stream can have.
                    drop_candidate(s, sys, true);
                    continue;
                }
                // The scan resumes when more of the frame is held.
                return false;
            }
            Err(_) => {
                drop_candidate(s, sys, true);
                continue;
            }
        }
    }
    // Every candidate this step may try was tried.
    true
}

/// Decode the next stretch of the current frame, within `budget` work
/// units, into `out_buf` as stereo s16. Returns the bytes staged.
unsafe fn decode_some(s: &mut FlacState, budget: &mut u32) -> usize {
    let frame = core::slice::from_raw_parts(s.buf.add(s.start as usize), s.frame_len as usize);
    let chs = s.channels as usize;
    let n = s.dec.decode(frame, &mut s.pcm[..OUT_FRAMES * chs], budget);
    // 16-bit samples (`carriable`), so each is an i16 as it stands.
    for i in 0..n {
        let (l, r) = if chs == 1 {
            (s.pcm[i], s.pcm[i])
        } else {
            (s.pcm[2 * i], s.pcm[2 * i + 1])
        };
        s.out_buf[4 * i..4 * i + 2].copy_from_slice(&(l as i16).to_le_bytes());
        s.out_buf[4 * i + 2..4 * i + 4].copy_from_slice(&(r as i16).to_le_bytes());
    }
    s.emitted += n as u64;
    if s.dec.remaining() == 0 {
        s.start += s.frame_len;
        s.decoding = 0;
    }
    n * 4
}

/// Step the FLAC codec.
pub unsafe fn flac_step(s: &mut FlacState) -> StepReturn {
    if s.syscalls.is_null() {
        return StepReturn::error(-1);
    }
    let sys = &*s.syscalls;

    if s.phase == Phase::Done {
        // Bytes after the last sample, or a refused stream's, are read and
        // dropped so the producer can finish and hang up.
        if s.pending_out == 0 {
            let poll = s.input.poll(sys, POLL_IN);
            if poll > 0 && (poll as u32) & POLL_IN != 0 {
                s.input.read(sys, s.out_buf.as_mut_ptr(), OUT_BUF_SIZE);
            }
        }
        return StepReturn::Continue;
    }
    if s.phase != Phase::Frames {
        step_metadata(s, sys);
        return StepReturn::Continue;
    }

    if !drain_pending(
        sys,
        s.out_chan,
        s.out_buf.as_ptr(),
        &mut s.pending_out,
        &mut s.pending_offset,
    ) {
        return StepReturn::Continue;
    }

    // The format record states the rate of every frame after it, so it
    // goes out, whole, before the first one.
    if s.rate_sent == 0 {
        let rec = format::encode(s.sample_rate);
        if (sys.channel_write)(s.out_chan, rec.as_ptr(), format::LEN) != format::LEN as i32 {
            return StepReturn::Continue;
        }
        s.rate_sent = 1;
    }

    if s.decoding == 0 {
        if s.total != 0 && s.emitted >= s.total {
            s.phase = Phase::Done;
            dev_log(sys, 3, b"[flac] done".as_ptr(), 11);
            return StepReturn::Continue;
        }
        // A step scans or decodes, never both, so each budget bounds it.
        refill(s, sys);
        let mut budget = SCAN_BUDGET;
        let bounded = find_frame(s, sys, &mut budget);
        s.last_work = SCAN_BUDGET - budget;
        if bounded {
            // The scan stopped at its bound with the frame unfinished.
            dev_wake_self(sys);
        }
        return StepReturn::Continue;
    }

    let mut budget = DECODE_BUDGET;
    let out_len = decode_some(s, &mut budget);
    s.last_work = DECODE_BUDGET - budget;
    if out_len > 0 {
        let written = (sys.channel_write)(s.out_chan, s.out_buf.as_ptr(), out_len);
        track_pending(written, out_len, &mut s.pending_out, &mut s.pending_offset);
    }
    if s.decoding != 0 && s.pending_out == 0 {
        // The decode stopped at its bound with the frame unfinished.
        dev_wake_self(sys);
    }
    StepReturn::Continue
}

/// The fields a step moves when it does work; the root steps the decoder
/// again while the mark changes.
pub fn flac_wake_mark(s: &FlacState) -> u32 {
    let mut m = s.phase as u32;
    for v in [
        u32::from(s.rate_sent),
        u32::from(s.decoding),
        u32::from(s.scanning),
        u32::from(s.eof),
        s.skip,
        u32::from(s.head_len),
        u32::from(s.pending_out),
        u32::from(s.pending_offset),
        s.start,
        s.end,
        s.emitted as u32,
    ] {
        m = super::super::wake_mix(m, v);
    }
    m
}
