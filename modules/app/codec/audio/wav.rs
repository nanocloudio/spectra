// WAV codec kernel for the unified decoder.
//
// Walks the RIFF/WAVE (or RF64) chunks up to `data`, then streams the samples as an AudioSample
// record stream: one format record stating the file's rate, then whole
// stereo s16 frames. 16-bit PCM only (`WAVE_FORMAT_PCM`, or EXTENSIBLE with a
// PCM sub-format), mono or stereo; mono is upmixed by duplication. Any other
// format is refused whole and nothing is written, until the AudioSample
// contract carries sample formats (fluxor F8). No module boilerplate.

use super::abi::contracts::audio_sample::format;
use super::abi::SyscallTable;
use super::{dev_log, drain_pending, track_pending, POLL_IN};
use fluxor_rt::StepReturn;

// ============================================================================
// Constants
// ============================================================================

/// Input staging: raw `data` bytes not yet converted. It holds whatever
/// follows `data` in the header buffer (at most `HEADER_BUF_SIZE - 44`), so
/// it is never smaller than the header buffer.
const IN_BUF_SIZE: usize = 512;

/// Output staging: whole stereo s16 frames. Mono input doubles in size, so
/// this is twice the input staging.
const OUT_BUF_SIZE: usize = 2 * IN_BUF_SIZE;

/// Header buffer size. The walker keeps only the chunk it is reading in
/// it (at most a chunk header and a 40-byte `fmt `), and skips the bodies
/// of other chunks by count, so a header of any length fits.
const HEADER_BUF_SIZE: usize = 512;

/// The `fmt ` body bytes the decoder reads: the 16 of `WAVEFORMAT`, or the
/// 40 of `WAVEFORMATEXTENSIBLE` (its `SubFormat` starts at 24).
const FMT_READ: usize = 40;

/// RF64's `ds64` body bytes the decoder reads (EBU Tech 3306): the 64-bit
/// RIFF size, data size and sample count, and the table length.
const DS64_READ: usize = 28;

/// The 32-bit size field of an RF64 chunk whose real size is in `ds64`.
const RF64_SIZE: u32 = 0xFFFF_FFFF;

/// `WAVE_FORMAT_PCM`.
const TAG_PCM: u16 = 1;
/// `WAVE_FORMAT_EXTENSIBLE`: the real format is the first two bytes of the
/// `SubFormat` GUID, at offset 24 of a `fmt ` body of at least 40 bytes.
const TAG_EXTENSIBLE: u16 = 0xFFFE;

/// WAV codec parsing phases.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq)]
enum WavPhase {
    ParsingHeader = 0,
    SkippingToData = 1,
    StreamingData = 2,
    Done = 3,
}

/// What the header buffer holds so far.
enum Header {
    /// `fmt ` or `data` not reached yet.
    More,
    /// Both chunks parsed.
    Ready,
    /// Not a RIFF/WAVE or RF64/WAVE file, or no `fmt ` before `data`.
    Unsupported,
}

// ============================================================================
// Helpers
// ============================================================================

#[inline(always)]
fn read_u16_le(b: &[u8], at: usize) -> u16 {
    b[at] as u16 | (b[at + 1] as u16) << 8
}

#[inline(always)]
fn read_u32_le(b: &[u8], at: usize) -> u32 {
    b[at] as u32 | (b[at + 1] as u32) << 8 | (b[at + 2] as u32) << 16 | (b[at + 3] as u32) << 24
}

// ============================================================================
// State
// ============================================================================

/// An all-zero `WavState` is a valid value; `wav_init` sets every field
/// that matters.
#[repr(C)]
pub struct WavState {
    pub syscalls: *const SyscallTable,
    pub input: super::input::Input,
    pub out_chan: i32,
    /// Parsing phase
    phase: WavPhase,
    /// The AudioSample format record has gone out (it precedes every frame).
    rate_sent: u8,
    /// Number of audio channels in WAV file (1 or 2 once accepted)
    channels: u16,
    /// Bits per sample
    bits_per_sample: u16,
    /// Block alignment (bytes per frame)
    block_align: u16,
    /// Sample rate from WAV header
    sample_rate: u32,
    /// Byte offset where audio data begins (from start of file)
    data_offset: u32,
    /// Total audio data size in bytes (0: unknown, stream to end of input)
    data_size: u32,
    /// Bytes of audio data read so far (into `in_buf`)
    data_read: u32,
    /// Total bytes consumed from input (for tracking position during skip)
    bytes_consumed: u32,
    /// How many header bytes we've collected
    header_len: u16,
    /// File offset of `header_buf[0]`.
    header_base: u32,
    /// File offset of the next chunk header to read (0: the 12-byte
    /// RIFF/RF64 header has not been checked yet).
    walk: u32,
    /// Bytes of a skipped chunk body still to discard.
    skip: u32,
    /// The file is RF64: a `data` size of `RF64_SIZE` defers to `ds64`.
    rf64: u8,
    /// A `fmt ` chunk has been parsed.
    fmt_seen: u8,
    /// The `ds64` data size when it fits 32 bits (0: absent or larger,
    /// which streams to the end of input).
    ds64_data: u32,
    /// Pending output tracking, over `out_buf`
    pending_out: u16,
    pending_offset: u16,
    /// Unconverted bytes at the front of `in_buf` (less than one frame
    /// between steps, unless output is backed up)
    in_len: u16,
    /// Header buffer for accumulating initial bytes
    header_buf: [u8; HEADER_BUF_SIZE],
    /// Raw `data` bytes awaiting conversion; also the skip scratch
    in_buf: [u8; IN_BUF_SIZE],
    /// Converted stereo s16 frames awaiting the output channel
    out_buf: [u8; OUT_BUF_SIZE],
}

// ============================================================================
// WAV Header Parsing
// ============================================================================

/// Drop the header bytes before the chunk at `walk`.
fn compact(s: &mut WavState) {
    let rel = (s.walk - s.header_base) as usize;
    let len = s.header_len as usize;
    s.header_buf.copy_within(rel..len, 0);
    s.header_len = (len - rel) as u16;
    s.header_base = s.walk;
}

/// Walk the chunks for `fmt ` (and RF64's `ds64`) up to `data`. Only the
/// chunk being read is held in `header_buf`: the walk compacts the buffer to
/// it, and sets `skip` to discard the rest of a body it does not read.
fn parse_wav_header(s: &mut WavState) -> Header {
    if s.walk == 0 {
        if (s.header_len as usize) < 12 {
            return Header::More;
        }
        let b = &s.header_buf;
        let rf64 = &b[0..4] == b"RF64";
        if !(rf64 || &b[0..4] == b"RIFF") || &b[8..12] != b"WAVE" {
            return Header::Unsupported;
        }
        s.rf64 = rf64 as u8;
        s.walk = 12;
    }

    loop {
        let len = s.header_len as usize;
        let rel = (s.walk - s.header_base) as usize;
        if rel + 8 > len {
            compact(s);
            return Header::More;
        }
        let buf = &s.header_buf[..len];
        let id = [buf[rel], buf[rel + 1], buf[rel + 2], buf[rel + 3]];
        let size = read_u32_le(buf, rel + 4);
        let body = rel + 8;

        // The body bytes this chunk needs buffered before it can be read.
        let need = match &id {
            b"fmt " => {
                if size < 16 {
                    return Header::Unsupported;
                }
                (size as usize).min(FMT_READ)
            }
            b"ds64" if s.rf64 != 0 => {
                if (size as usize) < DS64_READ {
                    return Header::Unsupported;
                }
                DS64_READ
            }
            _ => 0,
        };
        if body + need > len {
            compact(s);
            return Header::More;
        }

        match &id {
            b"fmt " => {
                let tag = read_u16_le(buf, body);
                let tag = if tag == TAG_EXTENSIBLE {
                    if (size as usize) < FMT_READ {
                        return Header::Unsupported;
                    }
                    read_u16_le(buf, body + 24)
                } else {
                    tag
                };
                if tag != TAG_PCM {
                    return Header::Unsupported;
                }
                s.channels = read_u16_le(buf, body + 2);
                s.sample_rate = read_u32_le(buf, body + 4);
                s.block_align = read_u16_le(buf, body + 12);
                s.bits_per_sample = read_u16_le(buf, body + 14);
                s.fmt_seen = 1;
            }
            b"ds64" if s.rf64 != 0 => {
                // The 64-bit data size at body offset 8 [EBU Tech 3306].
                let high = read_u32_le(buf, body + 12);
                s.ds64_data = if high == 0 {
                    read_u32_le(buf, body + 8)
                } else {
                    0
                };
            }
            b"data" => {
                if s.fmt_seen == 0 {
                    // `fmt ` must precede `data`: without it the data cannot be read.
                    return Header::Unsupported;
                }
                s.data_offset = s.walk + 8;
                s.data_size = if s.rf64 != 0 && size == RF64_SIZE {
                    s.ds64_data
                } else {
                    size
                };
                return Header::Ready;
            }
            _ => {}
        }

        // RIFF chunks are word-aligned, so an odd size carries a pad byte.
        // `size` comes straight from the file, so the sums saturate: a chunk
        // that runs past 4 GiB is malformed here, and the walk then skips
        // until input ends.
        let padded = size.saturating_add(size & 1);
        let next = s.walk.saturating_add(8).saturating_add(padded);
        let end = s.header_base + len as u32;
        if next <= end {
            s.walk = next;
            continue;
        }
        // The body runs past the buffer: drop it all and skip the rest.
        s.skip = next - end;
        s.header_base = next;
        s.header_len = 0;
        s.walk = next;
        return Header::More;
    }
}

/// Whether the parsed `fmt ` is one an AudioSample stream can carry: 16-bit
/// PCM, mono or stereo, at a stated rate. Mono is upmixed to stereo. Other
/// widths and channel counts wait for the sample-format fact (fluxor F8).
fn carriable(s: &WavState) -> bool {
    (s.channels == 1 || s.channels == 2)
        && s.bits_per_sample == 16
        && s.block_align == s.channels * 2
        && s.sample_rate > 0
}

// ============================================================================
// Codec API (called by the codec root)
// ============================================================================

/// Initialize WAV codec state.
pub unsafe fn wav_init(
    s: &mut WavState,
    syscalls: *const SyscallTable,
    input: super::input::Input,
    out_chan: i32,
) {
    s.syscalls = syscalls;
    s.input = input;
    s.out_chan = out_chan;
    s.phase = WavPhase::ParsingHeader;
    s.rate_sent = 0;
    s.channels = 0;
    s.bits_per_sample = 0;
    s.block_align = 0;
    s.sample_rate = 0;
    s.data_offset = 0;
    s.data_size = 0;
    s.data_read = 0;
    s.bytes_consumed = 0;
    s.header_len = 0;
    s.header_base = 0;
    s.walk = 0;
    s.skip = 0;
    s.rf64 = 0;
    s.fmt_seen = 0;
    s.ds64_data = 0;
    s.pending_out = 0;
    s.pending_offset = 0;
    s.in_len = 0;
}

/// Feed initial detection bytes into WAV header buffer.
/// Call after wav_init, before first wav_step, to provide bytes
/// already consumed during format detection.
pub unsafe fn wav_feed_detect(s: &mut WavState, buf: *const u8, len: usize) {
    let to_copy = len.min(HEADER_BUF_SIZE);
    s.header_buf[..to_copy].copy_from_slice(core::slice::from_raw_parts(buf, to_copy));
    s.header_len = to_copy as u16;
    s.bytes_consumed = to_copy as u32;
}

/// Returns true if the WAV codec has finished (DONE state): the declared
/// `data` has all been read and written, or the file was refused.
pub unsafe fn wav_is_done(s: &WavState) -> bool {
    s.phase == WavPhase::Done
}

/// The fields a step moves when it does work; the root steps the decoder
/// again while the mark changes.
pub fn wav_wake_mark(s: &WavState) -> u32 {
    let mut m = s.phase as u32;
    for v in [
        u32::from(s.rate_sent),
        s.data_read,
        s.bytes_consumed,
        u32::from(s.header_len),
        s.walk,
        s.skip,
        u32::from(s.pending_out),
        u32::from(s.pending_offset),
        u32::from(s.in_len),
    ] {
        m = super::super::wake_mix(m, v);
    }
    m
}

/// Bytes of `data` still to read (`u32::MAX` when the size is unknown).
fn data_remaining(s: &WavState) -> u32 {
    if s.data_size == 0 {
        u32::MAX
    } else {
        s.data_size.saturating_sub(s.data_read)
    }
}

/// Convert the whole input frames staged in `in_buf` into stereo s16
/// frames in `out_buf`, returning the output length. Mono duplicates each
/// sample into both channels; stereo is copied as it is.
fn convert(s: &mut WavState) -> usize {
    // `carriable` admitted 1 or 2 channels; constant divisors keep the
    // division free of a divide-by-zero panic path (PIC link rule).
    let (in_frame, frames) = if s.channels == 1 {
        (2, s.in_len as usize / 2)
    } else {
        (4, s.in_len as usize / 4)
    };
    let frames = frames.min(OUT_BUF_SIZE / 4);
    let used = frames * in_frame;
    if s.channels == 1 {
        for (i, smp) in s.in_buf[..used].chunks_exact(2).enumerate() {
            s.out_buf[i * 4..i * 4 + 2].copy_from_slice(smp);
            s.out_buf[i * 4 + 2..i * 4 + 4].copy_from_slice(smp);
        }
    } else {
        s.out_buf[..used].copy_from_slice(&s.in_buf[..used]);
    }
    s.in_buf.copy_within(used..s.in_len as usize, 0);
    s.in_len -= used as u16;
    frames * 4
}

/// Step the WAV codec. Returns 0 on success.
pub unsafe fn wav_step(s: &mut WavState) -> StepReturn {
    if s.syscalls.is_null() {
        return StepReturn::error(-1);
    }

    let sys = &*s.syscalls;
    let input = s.input;
    let out_chan = s.out_chan;

    if s.phase == WavPhase::Done {
        // Bytes after `data` (trailing chunks, padding, or a refused file's
        // body) are read and dropped, so the producer can finish and hang
        // up; the root's end-of-stream reset waits for that hang-up.
        if s.pending_out == 0 {
            let in_poll = input.poll(sys, POLL_IN);
            if in_poll > 0 && ((in_poll as u32) & POLL_IN) != 0 {
                input.read(sys, s.in_buf.as_mut_ptr(), IN_BUF_SIZE);
            }
        }
        return StepReturn::Continue;
    }

    // Converted frames still owed to the output go first.
    if !drain_pending(
        sys,
        out_chan,
        s.out_buf.as_ptr(),
        &mut s.pending_out,
        &mut s.pending_offset,
    ) {
        return StepReturn::Continue;
    }

    match s.phase {
        WavPhase::ParsingHeader => {
            let in_poll = input.poll(sys, POLL_IN);
            if s.skip > 0 {
                // Discard a chunk body the walk does not read.
                if in_poll > 0 && ((in_poll as u32) & POLL_IN) != 0 {
                    let n = (s.skip as usize).min(IN_BUF_SIZE);
                    let read = input.read(sys, s.in_buf.as_mut_ptr(), n);
                    if read > 0 {
                        s.skip -= read as u32;
                        s.bytes_consumed += read as u32;
                    }
                }
                return StepReturn::Continue;
            }
            if in_poll > 0 && ((in_poll as u32) & POLL_IN) != 0 {
                let space = HEADER_BUF_SIZE - s.header_len as usize;
                if space > 0 {
                    let read = input.read(
                        sys,
                        s.header_buf.as_mut_ptr().add(s.header_len as usize),
                        space,
                    );
                    if read > 0 {
                        s.header_len += read as u16;
                        s.bytes_consumed += read as u32;
                    }
                }
            }
            match parse_wav_header(s) {
                Header::More => {
                    if s.header_len as usize >= HEADER_BUF_SIZE {
                        dev_log(sys, 1, b"[wav] hdr too big".as_ptr(), 16);
                        s.phase = WavPhase::Done;
                    }
                }
                Header::Unsupported => {
                    dev_log(sys, 1, b"[wav] not pcm".as_ptr(), 13);
                    s.phase = WavPhase::Done;
                }
                Header::Ready if !carriable(s) => {
                    // Refused whole: nothing is written, so a sink never
                    // plays another format's bytes as stereo s16.
                    dev_log(sys, 1, b"[wav] fmt refused".as_ptr(), 17);
                    s.phase = WavPhase::Done;
                }
                Header::Ready => {
                    dev_log(sys, 3, b"[wav] hdr ok".as_ptr(), 12);
                    if s.bytes_consumed >= s.data_offset {
                        // `data` bytes already in the header buffer.
                        let start = (s.data_offset - s.header_base) as usize;
                        let excess = (s.bytes_consumed - s.data_offset).min(data_remaining(s));
                        let n = excess as usize;
                        s.in_buf[..n].copy_from_slice(&s.header_buf[start..start + n]);
                        s.in_len = n as u16;
                        s.data_read = excess;
                        s.phase = WavPhase::StreamingData;
                    } else {
                        s.phase = WavPhase::SkippingToData;
                    }
                }
            }
            StepReturn::Continue
        }

        WavPhase::SkippingToData => {
            let in_poll = input.poll(sys, POLL_IN);
            if in_poll <= 0 || ((in_poll as u32) & POLL_IN) == 0 {
                return StepReturn::Continue;
            }
            let remaining = s.data_offset - s.bytes_consumed;
            let to_read = (remaining as usize).min(IN_BUF_SIZE);
            if to_read > 0 {
                let read = input.read(sys, s.in_buf.as_mut_ptr(), to_read);
                if read <= 0 {
                    return StepReturn::Continue;
                }
                s.bytes_consumed += read as u32;
            }
            if s.bytes_consumed >= s.data_offset {
                s.phase = WavPhase::StreamingData;
            }
            StepReturn::Continue
        }

        WavPhase::StreamingData => {
            // The format record states the rate of every frame after it, so
            // it goes out, whole, before the first one.
            if s.rate_sent == 0 {
                let rec = format::encode(s.sample_rate);
                if (sys.channel_write)(out_chan, rec.as_ptr(), format::LEN) != format::LEN as i32 {
                    return StepReturn::Continue;
                }
                s.rate_sent = 1;
            }

            // Top up the input staging.
            let room = (IN_BUF_SIZE - s.in_len as usize).min(data_remaining(s) as usize);
            if room > 0 {
                let in_poll = input.poll(sys, POLL_IN);
                if in_poll > 0 && ((in_poll as u32) & POLL_IN) != 0 {
                    let read = input.read(sys, s.in_buf.as_mut_ptr().add(s.in_len as usize), room);
                    if read > 0 {
                        s.in_len += read as u16;
                        s.data_read += read as u32;
                    }
                }
            }

            // Whole frames out; a partial frame waits for its remainder.
            let out_len = convert(s);
            if out_len > 0 {
                let written = (sys.channel_write)(out_chan, s.out_buf.as_ptr(), out_len);
                track_pending(written, out_len, &mut s.pending_out, &mut s.pending_offset);
                return StepReturn::Continue;
            }

            if data_remaining(s) == 0 {
                // A trailing partial frame (a malformed `data` size) is dropped.
                s.phase = WavPhase::Done;
                dev_log(sys, 3, b"[wav] done".as_ptr(), 10);
            }
            StepReturn::Continue
        }

        WavPhase::Done => StepReturn::Continue,
    }
}
