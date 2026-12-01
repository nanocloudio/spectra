//! Media demux PIC module: a Matroska or WebM file in, the fluxor encoded-media
//! record stream (`abi::contracts::encoded`) out, one port per track kind.
//!
//! The remux half of convert (rfc_encode §4.3: demux → `@muxer`, no decode).
//! The parser is Spectra's own Matroska demuxer (`modules/common/
//! mkv_demux.rs`), the same one `codec` decodes from; this module adds no
//! container knowledge of its own. It takes the first H.264 or H.265 video
//! track and the first AAC, MP3 or Opus audio track.
//!
//! **Out.** `video` carries H.264 or H.265, length-prefixed with the file's
//! avcC or hvcC as its configuration, at the file's tick clock (1 kHz for the
//! usual millisecond scale). `audio` carries AAC (raw, with the file's
//! AudioSpecificConfig), MP3 (framed) or Opus (raw, with the file's
//! OpusHead), re-clocked to its sample rate (48 kHz for Opus): a laced block
//! stores one timestamp for many frames, and only a sample clock can say
//! where each later frame starts. Opus times have the OpusHead pre-skip
//! taken off, since Matroska stores them with it (its `CodecDelay`) and
//! `pts` is presentation time. Other codecs have no record-stream codec
//! byte yet; their track is logged and dropped. An unwired port drops its
//! kind.
//!
//! **Units** are cut into fragments of `fragment` payload bytes, by content
//! alone, so the records are the same however the file's bytes arrived.
//! Matroska stores no decode time, so `pts_minus_dts` is zero and units go
//! out in the file's (decode) order. A frame with no bytes is dropped and
//! counted.
//!
//! **End.** When the input ends, a unit still open is closed `TRUNCATED`,
//! every stream that began is closed with `END`, and once both ports have
//! taken their records the module finishes, which hangs up its outputs. A
//! container error ends it the same way.

#![cfg_attr(not(feature = "host-test"), no_std)]

use core::ffi::c_void;
use core::num::NonZeroU32;

use abi::contracts::encoded as enc;
use abi::SyscallTable;
use fluxor_abi as abi;

use fluxor_rt::*;

#[allow(
    clippy::new_without_default,
    reason = "`MkvDemux::new()` is a `const fn` with no `Default`; the core is mounted verbatim"
)]
#[path = "../../common/mkv_demux.rs"]
pub mod matroska;

#[path = "../../common/ticks.rs"]
mod ticks;

use matroska::{
    AudioCodec, AudioTrackInfo, MkvDemux, MkvError, MkvSink, VideoCodec, VideoTrackInfo,
};

/// Input staging: one read's worth of file bytes.
const IN_BUF: usize = 4096;
/// Each port's record buffer.
const OUTBOX: usize = 32 * 1024;
/// Room kept for a `STREAM` record: a track's description fires on one
/// input byte and carries the whole codec private.
const RESERVE: usize = enc::STREAM_HEADER + matroska::CODEC_PRIVATE_MAX;
/// Most record bytes one input byte can produce. A fragment's header is
/// written only when its first payload byte arrives, and every payload byte
/// came from the file, so each input byte yields at most one header and one
/// payload byte. (That is why empty frames are dropped: a lace of 256 empty
/// frames would otherwise turn a few input bytes into 256 headers.)
const GROWTH: usize = enc::UNIT_HEADER + 1;
/// `fragment` bounds and default.
const FRAG_MIN: u32 = 64;
const FRAG_MAX: u32 = 16384;
const FRAG_DEFAULT: u32 = 4096;
/// Opus timestamps count 48 kHz samples whatever the coded rate (RFC 7845 §4).
const OPUS_CLOCK: u32 = 48_000;

/// How a port's unit times are found.
#[derive(Clone, Copy, PartialEq)]
enum Timing {
    /// The file's tick, as stored.
    Video,
    /// Audio re-clocked to its sample rate; a lace's later frames follow on
    /// by the frame length, read from each frame's first bytes.
    Aac(u32),
    Mp3,
    Opus,
}

/// One output port and the unit it is writing.
struct Port {
    chan: i32,
    /// A `STREAM` went out: units follow, and `END` closes it.
    live: bool,
    timing: Timing,
    /// The record stream's clock, and the file's tick in nanoseconds.
    clock: u32,
    scale_ns: u32,
    /// Subtracted from every time on the stream clock: Opus pre-skip.
    delay: u32,

    // ── the unit in progress ──
    in_unit: bool,
    keyframe: bool,
    pts: i64,
    /// Fragments of this unit already closed.
    frags: u32,
    /// The open fragment: its header's offset in `buf`, and payload so far.
    frag_open: bool,
    frag_at: usize,
    frag_len: u32,
    /// The unit's first two bytes (an audio frame's header or TOC).
    head: [u8; 2],
    head_len: u8,

    // ── lace timing (audio) ──
    last_ts: i64,
    have_ts: bool,
    next_pts: i64,

    // ── records waiting for the channel: `[sent, ready)` can go now ──
    buf: [u8; OUTBOX],
    len: usize,
    sent: usize,
}

impl Port {
    /// Bytes that may be written to the channel: everything but the open
    /// fragment, whose length is not yet known.
    fn ready(&self) -> usize {
        if self.frag_open {
            self.frag_at
        } else {
            self.len
        }
    }

    fn free(&self) -> usize {
        OUTBOX - self.len
    }

    /// Close the open fragment with its final header.
    fn close_fragment(&mut self, last: bool, truncated: bool) {
        let mut flags = 0u8;
        if self.frags == 0 && self.keyframe {
            flags |= enc::FLAG_KEY;
        }
        if !last {
            flags |= enc::FLAG_CONTINUES;
        } else if truncated {
            flags |= enc::FLAG_TRUNCATED;
        }
        let at = self.frag_at;
        // Room was reserved when the fragment opened; flags are valid.
        let _ = enc::write_unit_header(
            &mut self.buf[at..at + enc::UNIT_HEADER],
            flags,
            self.frag_len,
            self.pts,
            0,
        );
        self.frag_open = false;
        self.frags += 1;
    }

    /// Append unit payload, opening and closing fragments of `frag` bytes.
    fn payload(&mut self, mut d: &[u8], frag: u32) {
        while !d.is_empty() {
            if self.frag_open && self.frag_len == frag {
                self.close_fragment(false, false);
            }
            if !self.frag_open {
                self.frag_at = self.len;
                self.len += enc::UNIT_HEADER;
                self.frag_len = 0;
                self.frag_open = true;
            }
            let n = d.len().min((frag - self.frag_len) as usize);
            self.buf[self.len..self.len + n].copy_from_slice(&d[..n]);
            self.len += n;
            self.frag_len += n as u32;
            d = &d[n..];
        }
    }

    /// Write as much as the channel takes, and compact.
    unsafe fn drain(&mut self, sys: &SyscallTable) {
        let ready = self.ready();
        if self.sent < ready && self.chan >= 0 {
            let want = ready - self.sent;
            let room = dev_channel_writable(sys, self.chan);
            let n = if room < 0 {
                want
            } else {
                want.min(room as usize)
            };
            if n > 0 {
                let w = (sys.channel_write)(self.chan, self.buf.as_ptr().add(self.sent), n);
                if w > 0 {
                    self.sent += w as usize;
                }
            }
        }
        if self.sent == self.len {
            self.sent = 0;
            self.len = 0;
        } else if self.sent > OUTBOX / 2 {
            self.buf.copy_within(self.sent..self.len, 0);
            self.len -= self.sent;
            if self.frag_open {
                self.frag_at -= self.sent;
            }
            self.sent = 0;
        }
    }

    fn idle(&self) -> bool {
        self.len == 0
    }
}

/// A track as the record stream describes it.
struct Desc<'a> {
    codec: u8,
    packing: u8,
    channels: u8,
    config: &'a [u8],
    timing: Timing,
    /// The record stream's clock, and the file's tick in nanoseconds.
    clock: u32,
    scale_ns: u32,
    delay: u32,
}

/// The parser's sink: both ports and the counters the events touch.
struct Outs {
    sys: *const SyscallTable,
    ports: [Port; 2],
    frag: u32,
    /// Frames with no bytes, dropped.
    empty: u32,
    error: bool,
}

const VIDEO: usize = 0;
const AUDIO: usize = 1;

unsafe fn log(sys: &SyscallTable, level: u8, msg: &[u8]) {
    dev_log(sys, level, msg.as_ptr(), msg.len());
}

impl Outs {
    fn log(&self, level: u8, msg: &[u8]) {
        // SAFETY: `sys` is the kernel's table, set at `module_new`.
        unsafe { log(&*self.sys, level, msg) }
    }

    /// Write a port's `STREAM`, or log and leave the port silent.
    fn open(&mut self, p: usize, d: &Desc<'_>) {
        let port = &mut self.ports[p];
        if port.chan < 0 || port.live {
            return;
        }
        let at = port.len;
        match enc::write_stream(
            &mut port.buf[at..],
            d.codec,
            d.packing,
            d.channels,
            d.clock,
            d.config,
        ) {
            Some(n) => {
                port.len += n;
                port.live = true;
                port.timing = d.timing;
                port.clock = d.clock;
                port.scale_ns = d.scale_ns;
                port.delay = d.delay;
            }
            None => self.log(
                1,
                b"[media_demux] track description refused by the record contract; dropped",
            ),
        }
    }

    fn begin(&mut self, p: usize, ts: i64, keyframe: bool) {
        let port = &mut self.ports[p];
        if !port.live {
            return;
        }
        if port.in_unit {
            // A begin without an end: the parser lost the unit.
            Self::end_unit(port, true, &mut self.empty);
        }
        port.pts = if port.have_ts && ts == port.last_ts && port.timing != Timing::Video {
            // A later frame of a lace follows the one before it.
            port.next_pts
        } else {
            rescale(ts, port.scale_ns, port.clock) - i64::from(port.delay)
        };
        port.last_ts = ts;
        port.have_ts = true;
        // Every audio unit decodes alone (the contract's `KEY` rule).
        port.keyframe = keyframe || port.timing != Timing::Video;
        port.in_unit = true;
        port.frags = 0;
        port.head_len = 0;
    }

    fn data(&mut self, p: usize, d: &[u8]) {
        let frag = self.frag;
        let port = &mut self.ports[p];
        if !port.live || !port.in_unit {
            return;
        }
        let mut k = 0;
        while (port.head_len as usize) < 2 && k < d.len() {
            port.head[port.head_len as usize] = d[k];
            port.head_len += 1;
            k += 1;
        }
        port.payload(d, frag);
    }

    fn end(&mut self, p: usize) {
        let port = &mut self.ports[p];
        if !port.live || !port.in_unit {
            return;
        }
        Self::end_unit(port, false, &mut self.empty);
    }

    fn end_unit(port: &mut Port, truncated: bool, empty: &mut u32) {
        if port.frag_open {
            port.close_fragment(true, truncated);
        } else if port.frags == 0 {
            *empty = empty.saturating_add(1);
        }
        port.in_unit = false;
        let dur = frame_samples(port.timing, &port.head[..port.head_len as usize]);
        port.next_pts = port.pts.wrapping_add(i64::from(dur));
    }
}

/// Samples in one audio frame, from its first bytes; 0 when unknown (a later
/// laced frame then repeats the time).
fn frame_samples(timing: Timing, head: &[u8]) -> u32 {
    match timing {
        Timing::Video => 0,
        Timing::Aac(n) => n,
        Timing::Mp3 => {
            // ISO/IEC 11172-3 §2.4.1.3 and 13818-3: sync, version, layer.
            if head.len() < 2 || head[0] != 0xFF || head[1] & 0xE0 != 0xE0 {
                return 0;
            }
            let mpeg1 = (head[1] >> 3) & 3 == 3;
            match (head[1] >> 1) & 3 {
                3 => 384,
                2 => 1152,
                1 if mpeg1 => 1152,
                1 => 576,
                _ => 0,
            }
        }
        Timing::Opus => {
            // RFC 6716 §3.1: the TOC byte's configuration and frame count.
            let Some(&toc) = head.first() else {
                return 0;
            };
            let config = toc >> 3;
            // Frame length in 48 kHz samples.
            let per = if config < 12 {
                [480, 960, 1920, 2880][(config & 3) as usize]
            } else if config < 16 {
                [480, 960][(config & 1) as usize]
            } else {
                [120, 240, 480, 960][(config & 3) as usize]
            };
            let frames = match toc & 3 {
                0 => 1,
                1 | 2 => 2,
                _ => match head.get(1) {
                    Some(&b) => u32::from(b & 0x3F),
                    None => return 0,
                },
            };
            per * frames
        }
    }
}

/// OpusHead's pre-skip (RFC 7845 §5.1: a little-endian u16 at byte 10), in
/// 48 kHz samples. Matroska stores Opus block times with it included (its
/// `CodecDelay`); the record stream's `pts` is presentation time.
fn opus_pre_skip(head: &[u8]) -> u32 {
    match head.get(10..12) {
        Some(b) if head.starts_with(b"OpusHead") => u32::from(u16::from_le_bytes([b[0], b[1]])),
        _ => 0,
    }
}

/// Samples per AAC frame from an AudioSpecificConfig (ISO/IEC 14496-3
/// §1.6.2.1): 960 when the GA frame-length flag is set, else 1024.
fn aac_frame_samples(asc: &[u8]) -> u32 {
    let mut r = Bits { data: asc, pos: 0 };
    aac_frame_flag(&mut r).map_or(1024, |short| if short { 960 } else { 1024 })
}

fn aac_frame_flag(r: &mut Bits<'_>) -> Option<bool> {
    let mut aot = r.object_type()?;
    r.rate()?;
    r.take(4)?; // channel configuration
    if aot == 5 || aot == 29 {
        // SBR / PS: the extension rate, then the core object type.
        r.rate()?;
        aot = r.object_type()?;
    }
    // GASpecificConfig's first bit, for the object types that carry one.
    match aot {
        1..=4 | 6 | 7 | 17 | 19..=23 => Some(r.take(1)? == 1),
        _ => Some(false),
    }
}

/// A big-endian bit reader over a configuration record.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn take(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self.data.get(self.pos / 8)?;
            v = (v << 1) | u32::from((byte >> (7 - self.pos % 8)) & 1);
            self.pos += 1;
        }
        Some(v)
    }

    fn object_type(&mut self) -> Option<u32> {
        let t = self.take(5)?;
        if t == 31 {
            Some(32 + self.take(6)?)
        } else {
            Some(t)
        }
    }

    /// A sampling-frequency index, and the explicit rate an escape carries.
    fn rate(&mut self) -> Option<()> {
        if self.take(4)? == 15 {
            self.take(24)?;
        }
        Some(())
    }
}

impl MkvSink for Outs {
    fn on_video_track(&mut self, info: &VideoTrackInfo<'_>) {
        let codec = match info.codec {
            VideoCodec::H264 => enc::CODEC_H264,
            VideoCodec::H265 => enc::CODEC_H265,
            VideoCodec::Unknown => return,
        };
        let Some(scale_ns) = scale(info.timestamp_scale) else {
            self.log(
                1,
                b"[media_demux] video track timestamp scale unusable; dropped",
            );
            return;
        };
        let d = Desc {
            codec,
            packing: enc::PACKING_LENGTH_PREFIXED,
            channels: 0,
            config: info.codec_private,
            timing: Timing::Video,
            clock: video_clock(scale_ns),
            scale_ns,
            delay: 0,
        };
        self.open(VIDEO, &d);
    }

    fn on_audio_track(&mut self, info: &AudioTrackInfo<'_>) {
        let (codec, packing, config, timing, clock) = match info.codec {
            AudioCodec::AacLc => (
                enc::CODEC_AAC,
                enc::PACKING_RAW,
                info.codec_private,
                Timing::Aac(aac_frame_samples(info.codec_private)),
                info.sample_rate_hz,
            ),
            AudioCodec::Mp3 => (
                enc::CODEC_MP3,
                enc::PACKING_FRAMED,
                &[][..],
                Timing::Mp3,
                info.sample_rate_hz,
            ),
            AudioCodec::Opus => (
                enc::CODEC_OPUS,
                enc::PACKING_RAW,
                info.codec_private,
                Timing::Opus,
                OPUS_CLOCK,
            ),
            _ => {
                self.log(
                    2,
                    b"[media_demux] audio codec has no encoded-stream mapping; track dropped",
                );
                return;
            }
        };
        let Some(scale_ns) =
            scale(info.timestamp_scale).filter(|_| clock != 0 && info.channels != 0)
        else {
            self.log(
                1,
                b"[media_demux] audio track lacks a usable scale, rate or channel count; dropped",
            );
            return;
        };
        let d = Desc {
            codec,
            packing,
            channels: info.channels,
            config,
            timing,
            clock,
            scale_ns,
            delay: if timing == Timing::Opus {
                opus_pre_skip(config)
            } else {
                0
            },
        };
        self.open(AUDIO, &d);
    }

    fn on_audio_frame_begin(&mut self, ts: i64, keyframe: bool) {
        self.begin(AUDIO, ts, keyframe);
    }
    fn on_audio_frame_data(&mut self, data: &[u8]) {
        self.data(AUDIO, data);
    }
    fn on_audio_frame_end(&mut self) {
        self.end(AUDIO);
    }
    fn on_frame_begin(&mut self, ts: i64, keyframe: bool) {
        self.begin(VIDEO, ts, keyframe);
    }
    fn on_frame_data(&mut self, data: &[u8]) {
        self.data(VIDEO, data);
    }
    fn on_frame_end(&mut self) {
        self.end(VIDEO);
    }
    fn on_error(&mut self, _err: MkvError) {
        self.error = true;
    }
}

const NANOS: NonZeroU32 = match NonZeroU32::new(1_000_000_000) {
    Some(v) => v,
    None => unreachable!(),
};

/// Matroska's TimestampScale (nanoseconds a tick), when it is usable.
fn scale(scale_ns: u64) -> Option<u32> {
    u32::try_from(scale_ns).ok().filter(|&v| v != 0)
}

/// A video stream's clock: the file's own tick when it is a whole rate
/// (1 kHz for the usual millisecond scale), else microseconds.
fn video_clock(scale_ns: u32) -> u32 {
    if 1_000_000_000 % scale_ns == 0 {
        1_000_000_000 / scale_ns
    } else {
        1_000_000
    }
}

/// `floor(ts · scale_ns · clock / 10^9)`: a file tick on the stream's clock,
/// exact (a laced MP3 file's 22674 ns tick is not a whole rate, so going
/// through ticks a second would drift).
fn rescale(ts: i64, scale_ns: u32, clock: u32) -> i64 {
    ticks::mul_div_floor(ts.saturating_mul(i64::from(scale_ns)), clock, NANOS)
}

#[repr(C)]
struct DemuxState {
    syscalls: *const SyscallTable,
    file_in: i32,
    demux: MkvDemux,
    outs: Outs,
    in_buf: [u8; IN_BUF],
    in_len: u16,
    in_off: u16,
    /// The input ended (or the file failed): units closed, `END`s queued.
    closed: bool,
    frag_param: u32,
}

mod params_def {
    use super::{p_u32, DemuxState, FRAG_DEFAULT};

    fluxor_rt::define_params! {
        DemuxState;
        1, fragment, u32, 4096 => |s, d, len| {
            s.frag_param = p_u32(d, len, 0, FRAG_DEFAULT);
        };
    }
}

/// Close what is open and queue `END` on every stream that began.
fn close(s: &mut DemuxState) {
    let o = &mut s.outs;
    for port in o.ports.iter_mut() {
        if !port.live {
            continue;
        }
        if port.in_unit {
            Outs::end_unit(port, true, &mut o.empty);
        }
        let at = port.len;
        if let Some(n) = enc::write_end(&mut port.buf[at..]) {
            port.len += n;
        }
    }
    s.closed = true;
    // SAFETY: the kernel's table, set at `module_new`.
    let sys = unsafe { &*o.sys };
    if o.empty > 0 {
        unsafe { log(sys, 2, b"[media_demux] frames with no bytes were dropped") };
    }
}

/// Feed buffered input while every wired port has room for what it can
/// produce.
fn feed(s: &mut DemuxState) {
    while s.in_off < s.in_len && !s.outs.error {
        let room = s
            .outs
            .ports
            .iter()
            .filter(|p| p.chan >= 0)
            .map(Port::free)
            .min()
            .unwrap_or(OUTBOX);
        let n = room.saturating_sub(RESERVE) / GROWTH;
        if n == 0 {
            return;
        }
        let (a, b) = (
            s.in_off as usize,
            (s.in_len as usize).min(s.in_off as usize + n),
        );
        s.demux.feed(&s.in_buf[a..b], &mut s.outs);
        s.in_off = b as u16;
    }
    if s.in_off == s.in_len {
        s.in_off = 0;
        s.in_len = 0;
    }
}

fluxor_rt::module_facts! { state: DemuxState }

/// # Safety
/// Kernel module-ABI entry point: `state` is the loader-owned instance block
/// of `state_size` bytes, `syscalls` the kernel's syscall table, and `params`
/// the config TLV blob of `params_len` bytes (may be null when it is empty).
#[cfg_attr(not(feature = "host-test"), no_mangle)]
#[link_section = ".text.module_new"]
pub unsafe extern "C" fn module_new(
    in_chan: i32,
    out_chan: i32,
    _ctrl_chan: i32,
    params: *const u8,
    params_len: usize,
    state: *mut u8,
    state_size: usize,
    syscalls: *const c_void,
) -> i32 {
    unsafe {
        if syscalls.is_null() {
            return -2;
        }
        if state.is_null() || state_size < core::mem::size_of::<DemuxState>() {
            return -5;
        }
        core::ptr::write_bytes(state, 0, core::mem::size_of::<DemuxState>());
        let s = &mut *(state as *mut DemuxState);
        s.syscalls = syscalls as *const SyscallTable;
        let sys = &*s.syscalls;
        s.file_in = in_chan;

        params_def::set_defaults(s);
        let is_tlv =
            !params.is_null() && params_len >= 4 && *params == 0xFE && *params.add(1) == 0x01;
        if is_tlv {
            params_def::parse_tlv(s, params, params_len);
        }
        if !(FRAG_MIN..=FRAG_MAX).contains(&s.frag_param) {
            log(sys, 1, b"[media_demux] E_PARAM: fragment is 64..16384");
            return -22;
        }

        core::ptr::write(&mut s.demux, MkvDemux::new());
        // Only audio this module can carry, so a leading AC-3 or DTS track
        // does not hide a later AAC one.
        s.demux.accept_audio(
            matroska::audio_bit(AudioCodec::AacLc)
                | matroska::audio_bit(AudioCodec::Mp3)
                | matroska::audio_bit(AudioCodec::Opus),
        );
        let o = &mut s.outs;
        o.sys = s.syscalls;
        o.frag = s.frag_param;
        o.ports[VIDEO].chan = out_chan;
        o.ports[AUDIO].chan = dev_channel_port(sys, 1, 1);
        0
    }
}

#[cfg_attr(not(feature = "host-test"), no_mangle)]
#[link_section = ".text.module_step"]
pub extern "C" fn module_step(state: *mut u8) -> StepReturn {
    unsafe {
        if state.is_null() {
            return StepReturn::error(-1);
        }
        let s = &mut *(state as *mut DemuxState);
        if s.syscalls.is_null() {
            return StepReturn::error(-1);
        }
        let sys = &*s.syscalls;

        for p in s.outs.ports.iter_mut() {
            p.drain(sys);
        }
        if s.closed {
            if s.outs.ports.iter().all(Port::idle) {
                return StepReturn::Done;
            }
            return StepReturn::Continue;
        }
        if s.outs.error {
            log(sys, 1, b"[media_demux] container error; the file ends here");
            close(s);
            return StepReturn::Burst;
        }

        let mut read = None;
        if s.in_len == 0 {
            let n = (sys.channel_read)(s.file_in, s.in_buf.as_mut_ptr(), IN_BUF);
            if n > 0 {
                s.in_len = n as u16;
            }
            read = Some(n);
        }
        let before = s.in_off;
        let had = s.in_len;
        feed(s);
        for p in s.outs.ports.iter_mut() {
            p.drain(sys);
        }
        if s.in_len != had || s.in_off != before {
            return StepReturn::Burst;
        }
        // Input has ended when a read found nothing, the producer has hung
        // up, and nothing is buffered.
        let empty_read = matches!(read, Some(n) if n <= 0);
        if empty_read && s.in_len == 0 && stream_status(sys, s.file_in) != StreamStatus::Open {
            close(s);
            return StepReturn::Burst;
        }
        StepReturn::Continue
    }
}

// The browser runtime's entry points (`module_init_wasm` and
// `module_step_wasm`), wrapping the ABI entries above.
fluxor_rt::wasm_entry!();
