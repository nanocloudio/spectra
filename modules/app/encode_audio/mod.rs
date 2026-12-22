//! Audio encoder PIC module: `AudioSample` records in, an audio file out.
//!
//! Today it writes WAV (`codec = wav`), produced under the `simple_formats`
//! clean room (`.context/clean_room/simple_formats/`; specification
//! `spec/simple_formats_r01_released.md`, cited below as "spec r01"). The
//! format work lives in the shared core `modules/common/wav_enc.rs`.
//!
//! This file is the fluxor wrapper. It reads the `AudioSample` stream
//! (`abi::contracts::audio_sample`) record by record: a format record is the
//! spec's rate record [spec r01 §1.5, D-5], handed to the writer in band; a
//! sample record's bytes are audio frames, handed over in any split. It
//! drains the writer's bytes to the `file` output under backpressure. Output
//! bytes are a pure function of the parameters and the input content
//! [spec r01 §1.3]: never of record sizes, read sizes or drain rate.
//!
//! `codec = aac` (AAC-LC, the `aac_enc` clean room, spec r03) lives in
//! `aac.rs`: an ADTS file on `file` and the encoded-media record stream on
//! `encoded` (out[1]), with parameters 11–15; its steps are bounded by the
//! spec's work items (§14.4).
//!
//! `codec = mp3` (MPEG-1/2/2.5 Layer III, the `mp3_enc` clean room, spec
//! r05, integer only) lives in `mp3.rs`: the bare `.mp3` stream on `file`
//! and the record stream on `encoded` (out[1]), with parameters 21–27; its
//! steps are bounded by the spec's units of work (§14.1).
//!
//! `codec = flac` (FLAC, the `flac_enc` clean room, spec r01, integer
//! only) lives in `flac.rs`: the native FLAC stream on `file`, with
//! parameters 31–34; `encoded` waits for a FLAC codec byte in fluxor and is
//! refused when wired. Its steps are bounded by the spec's units (§12).
//!
//! **Variants** (`manifest.toml` `[[variant]]`): the features `wav`, `aac`,
//! `mp3` and `flac` each compile one codec in. A build carries only its codecs'
//! code and state, so a small target loads one codec alone. Every build
//! accepts the same parameters, so a graph moves between variants
//! unchanged; a `codec` value the build does not carry fails construction
//! with `E_PARAM`, logged with the reason.

#![cfg_attr(not(feature = "host-test"), no_std)]

use core::ffi::c_void;

#[cfg(any(feature = "wav", feature = "aac"))]
use abi::contracts::audio_sample::format;
use abi::SyscallTable;
use fluxor_abi as abi;

use fluxor_rt::*;

// Each codec's core is mounted `pub`: the module uses part of it, the
// harness and the host tools use the rest, and a staticlib keeps its pub
// items while the link's section GC drops what the module never calls.
#[cfg(feature = "wav")]
#[path = "../../common/wav_enc.rs"]
pub mod wav_enc;

#[cfg(feature = "aac")]
#[path = "aac.rs"]
pub mod aac;

#[cfg(feature = "mp3")]
#[path = "mp3.rs"]
pub mod mp3;

#[cfg(feature = "flac")]
#[path = "flac.rs"]
pub mod flac;

#[cfg(feature = "wav")]
use wav_enc::{
    event, Channels, Header, Large, Length, Params, RateChange, SampleFormat, WavWriter,
};

#[cfg(not(any(feature = "wav", feature = "aac", feature = "mp3", feature = "flac")))]
compile_error!("encode_audio: build at least one of the features `wav`, `aac`, `mp3`, `flac`");

/// Input staging (`wav`, `aac`): one read's worth of sample-record bytes.
#[cfg(any(feature = "wav", feature = "aac"))]
const IN_BUF: usize = 4096;
/// Output staging (`wav`): the writer fills it, `drain_out` empties it.
#[cfg(feature = "wav")]
const OUT_BUF: usize = 4096;
/// WAV writer passes per step (`aac.rs` bounds its steps by the
/// `aac_enc` work items).
/// Each moves at most `IN_BUF` bytes in and
/// `OUT_BUF` out: a slice of work, never a result [spec r01 §2.11, §7.3].
#[cfg(feature = "wav")]
const STEP_BUDGET: u32 = 16;

/// `codec` values.
const CODEC_WAV: u8 = 0;
/// `codec = aac` (`aac.rs`).
const CODEC_AAC: u8 = 1;
/// `codec = mp3` (`mp3.rs`).
const CODEC_MP3: u8 = 2;
/// `codec = flac` (`flac.rs`) [flac_enc spec r01 §2.4, D-35].
const CODEC_FLAC: u8 = 3;

/// Terminal errors, as logged [spec r01 §2.10].
#[cfg(any(feature = "wav", feature = "aac"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    Param,
    RateRange,
}

#[cfg(any(feature = "wav", feature = "aac"))]
impl Fault {
    const fn text(self) -> &'static [u8] {
        match self {
            Fault::Param => b"[encode_audio] E_PARAM",
            Fault::RateRange => b"[encode_audio] E_RATE_RANGE",
        }
    }
}

/// Non-terminal errors, logged once each [spec r01 §1.6, §2.10].
#[cfg(feature = "wav")]
const EVENT_TEXT: [(u8, &[u8]); 5] = [
    (
        event::RATE_CHANGE,
        b"[encode_audio] E_RATE_CHANGE: a rate record changed the file rate",
    ),
    (
        event::HOLD_SPILL,
        b"[encode_audio] E_HOLD_SPILL: hold buffer full, sizes written as unknown",
    ),
    (
        event::EXTRA,
        b"[encode_audio] E_EXTRA: frames beyond `frames` are discarded",
    ),
    (
        event::SHORT,
        b"[encode_audio] E_SHORT: padded with silence to `frames`",
    ),
    (
        event::PARTIAL_FRAME,
        b"[encode_audio] E_PARTIAL_FRAME: trailing bytes of a frame discarded",
    ),
];

#[repr(C)]
struct EncodeAudioState {
    syscalls: *const SyscallTable,
    pcm_in: i32,
    file_out: i32,

    // ── parameters [spec r01 §2.1] ──
    codec: u8,
    channels: u8,
    sample_format: u8,
    header: u8,
    length: u8,
    rate_change: u8,
    large: u8,
    _pad0: u8,
    sample_rate: u32,
    hold_bytes: u32,
    frames: u32,

    // ── heap: the hold buffer [spec r01 §2.11] ──
    #[cfg(feature = "wav")]
    hold: *mut u8,
    #[cfg(feature = "wav")]
    hold_len: usize,

    #[cfg(feature = "wav")]
    writer: WavWriter,

    // ── staging ──
    #[cfg(any(feature = "wav", feature = "aac"))]
    in_buf: [u8; IN_BUF],
    in_len: u16,
    in_off: u16,
    #[cfg(feature = "wav")]
    out_buf: [u8; OUT_BUF],
    out_len: u16,
    out_off: u16,
    /// The head of `pcm` is the rest of a sample record already begun, so
    /// its length says nothing about its kind.
    mid_record: bool,
    input_ended: bool,
    failed: bool,
    /// Non-terminal errors already logged, as a count of
    /// [`WavWriter::raised_order`].
    logged: u8,
    /// Malformed 6-byte records dropped (not in the spec's input model).
    malformed: u32,

    /// `codec = aac`: parameters 11–15 and the running encoder (`aac.rs`).
    #[cfg(feature = "aac")]
    aac: aac::Side,

    /// `codec = mp3`: parameters 21–27 and the running encoder (`mp3.rs`).
    #[cfg(feature = "mp3")]
    mp3: mp3::Side,

    /// `codec = flac`: parameters 31–34 and the running encoder (`flac.rs`).
    #[cfg(feature = "flac")]
    flac: flac::Side,
}

/// `if_aac! { … }` / `if_mp3! { … }` / `if_flac! { … }`: the statements when the build
/// carries the codec, nothing otherwise. Parameter handlers use them, so
/// every build parses the same parameters.
#[cfg(feature = "aac")]
macro_rules! if_aac { ($($t:tt)*) => { $($t)* }; }
#[cfg(not(feature = "aac"))]
macro_rules! if_aac {
    ($($t:tt)*) => {};
}
#[cfg(feature = "mp3")]
macro_rules! if_mp3 { ($($t:tt)*) => { $($t)* }; }
#[cfg(not(feature = "mp3"))]
macro_rules! if_mp3 {
    ($($t:tt)*) => {};
}
#[cfg(feature = "flac")]
macro_rules! if_flac { ($($t:tt)*) => { $($t)* }; }
#[cfg(not(feature = "flac"))]
macro_rules! if_flac {
    ($($t:tt)*) => {};
}

/// `hold_bytes`'s default, resolved for the silicon (mirrored in the
/// manifest's `heap_per_param`): 4 MiB [spec r01 §2.11] where memory is
/// counted in gigabytes; none on a 32-bit microcontroller, whose whole
/// module budget is smaller than one such buffer. There a graph that wants
/// a held header sets `hold_bytes` and pays for it in its heap.
#[cfg(not(target_arch = "arm"))]
pub const HOLD_DEFAULT: u32 = 4_194_304;
#[cfg(target_arch = "arm")]
pub const HOLD_DEFAULT: u32 = 0;

mod params_def {
    use super::{p_u32, p_u8, EncodeAudioState, HOLD_DEFAULT};

    fluxor_rt::define_params! {
        EncodeAudioState;
        1, codec, u8, 0, enum { wav = 0, aac = 1, mp3 = 2, flac = 3 } => |s, d, len| {
            s.codec = p_u8(d, len, 0, 0);
        };
        2, channels, u8, 2, range 1..=2 => |s, d, len| {
            s.channels = p_u8(d, len, 0, 2);
        };
        3, sample_rate, u32, 48000, range 1..=768000 => |s, d, len| {
            s.sample_rate = p_u32(d, len, 0, 48_000);
        };
        4, sample_format, u8, 0, enum { s16 = 0 } => |s, d, len| {
            s.sample_format = p_u8(d, len, 0, 0);
        };
        5, header, u8, 0, enum { pcm = 0, extensible = 1 } => |s, d, len| {
            s.header = p_u8(d, len, 0, 0);
        };
        6, length, u8, 0, enum { stream = 0, hold = 1, declared = 2 } => |s, d, len| {
            s.length = p_u8(d, len, 0, 0);
        };
        7, hold_bytes, u32, HOLD_DEFAULT, range 0..=1073741824 => |s, d, len| {
            s.hold_bytes = p_u32(d, len, 0, super::HOLD_DEFAULT);
        };
        8, frames, u32, 0 => |s, d, len| {
            s.frames = p_u32(d, len, 0, 0);
        };
        9, rate_change, u8, 0, enum { stop = 0, keep = 1 } => |s, d, len| {
            s.rate_change = p_u8(d, len, 0, 0);
        };
        10, large, u8, 0, enum { rf64 = 0, error = 1 } => |s, d, len| {
            s.large = p_u8(d, len, 0, 0);
        };
        // ── codec = aac (aac_enc spec r03 §2.2) ──
        11, bitrate, u32, 0 => |s, d, len| {
            if_aac! { s.aac.bitrate = p_u32(d, len, 0, 0); }
        };
        12, rate_control, u8, 0, enum { cbr = 0, vbr = 1 } => |s, d, len| {
            if_aac! { s.aac.rate_control = p_u8(d, len, 0, 0); }
        };
        13, quality, u8, 3, range 1..=5 => |s, d, len| {
            if_aac! { s.aac.quality = p_u8(d, len, 0, 3); }
        };
        14, packing, u8, 0, enum { raw = 0, adts = 1 } => |s, d, len| {
            if_aac! { s.aac.packing = p_u8(d, len, 0, 0); }
        };
        15, cutoff, u32, 0 => |s, d, len| {
            if_aac! { s.aac.cutoff = p_u32(d, len, 0, 0); }
        };
        // ── codec = mp3 (mp3_enc spec r05 §2.4, ids 21–27) ──
        21, mp3_bitrate, u32, 128 => |s, d, len| {
            if_mp3! { s.mp3.bitrate = p_u32(d, len, 0, 128); }
        };
        22, stereo, u8, 0, enum { joint = 0, lr = 1 } => |s, d, len| {
            if_mp3! { s.mp3.stereo = p_u8(d, len, 0, 0); }
        };
        23, crc, u8, 0, enum { off = 0, on = 1 } => |s, d, len| {
            if_mp3! { s.mp3.crc = p_u8(d, len, 0, 0); }
        };
        24, info, u8, 0, enum { hold = 0, stream = 1, none = 2 } => |s, d, len| {
            if_mp3! { s.mp3.info = p_u8(d, len, 0, 0); }
        };
        25, reservoir, u8, 1, enum { off = 0, on = 1 } => |s, d, len| {
            if_mp3! { s.mp3.reservoir = p_u8(d, len, 0, 1); }
        };
        // `rate_control` in spec r02 §2.4; the name is AAC's tag 12 here
        // (questions.md Q6), so `mp3_` as for `mp3_bitrate`.
        26, mp3_rate_control, u8, 0, enum { cbr = 0, vbr = 1, abr = 2 } => |s, d, len| {
            if_mp3! { s.mp3.rate_control = p_u8(d, len, 0, 0); }
        };
        27, vbr_quality, u8, 4, range 0..=9 => |s, d, len| {
            if_mp3! { s.mp3.vbr_quality = p_u8(d, len, 0, 4); }
        };
        // ── codec = flac (flac_enc spec r01 §2.4, D-35, ids 31–34) ──
        31, flac_level, u8, 1, range 0..=2 => |s, d, len| {
            if_flac! { s.flac.level = p_u8(d, len, 0, 1); }
        };
        32, flac_streaminfo, u8, 0, enum { hold = 0, stream = 1 } => |s, d, len| {
            if_flac! { s.flac.streaminfo = p_u8(d, len, 0, 0); }
        };
        // 0 (the preset's), 192, 256, 512, 576, 1024, 1152, 2048, 2304,
        // 4096 or 4608: a value outside the list refuses construction.
        33, flac_block_size, u32, 0, range 0..=4608 => |s, d, len| {
            if_flac! { s.flac.block_size = p_u32(d, len, 0, 0); }
        };
        34, flac_padding, u32, 0, range 0..=65536 => |s, d, len| {
            if_flac! { s.flac.padding = p_u32(d, len, 0, 0); }
        };
    }
}

#[cfg(feature = "wav")]
impl EncodeAudioState {
    /// The writer's parameters, or `None` for a value outside its domain
    /// [spec r01 §1.7, §2.1].
    fn params(&self) -> Option<Params> {
        if self.codec != CODEC_WAV {
            return None;
        }
        Some(Params {
            channels: match self.channels {
                1 => Channels::Mono,
                2 => Channels::Stereo,
                _ => return None,
            },
            sample_rate: self.sample_rate,
            // r01 defines `s16` only [spec r01 §2.1, §2.5.3].
            sample_format: match self.sample_format {
                0 => SampleFormat::S16,
                _ => return None,
            },
            header: match self.header {
                0 => Header::Pcm,
                1 => Header::Extensible,
                _ => return None,
            },
            length: match self.length {
                0 => Length::Stream,
                1 => Length::Hold,
                2 => Length::Declared,
                _ => return None,
            },
            hold_bytes: self.hold_bytes,
            frames: self.frames,
            rate_change: match self.rate_change {
                0 => RateChange::Stop,
                1 => RateChange::Keep,
                _ => return None,
            },
            large: match self.large {
                0 => Large::Rf64,
                1 => Large::Error,
                _ => return None,
            },
        })
    }
}

unsafe fn log(sys: &SyscallTable, level: u8, msg: &[u8]) {
    dev_log(sys, level, msg.as_ptr(), msg.len());
}

/// A terminal fault: log it once, stop output, discard input to the end
/// [spec r01 §1.6, D-7].
#[cfg(any(feature = "wav", feature = "aac"))]
unsafe fn fail(s: &mut EncodeAudioState, f: Fault) {
    if !s.failed {
        log(&*s.syscalls, 1, f.text());
    }
    s.failed = true;
}

#[cfg(feature = "wav")]
/// Log each non-terminal error the writer has newly raised, once, in the
/// order its condition first arose [spec r01 §1.6; spec r02 §1.6].
unsafe fn log_events(s: &mut EncodeAudioState) {
    let order = s.writer.raised_order();
    for &bit in &order[s.logged as usize..] {
        for (b, text) in EVENT_TEXT {
            if b == bit {
                log(&*s.syscalls, 2, text);
            }
        }
    }
    s.logged = order.len() as u8;
}

#[cfg(feature = "wav")]
/// Drain staged output to `file`.
unsafe fn drain_out(s: &mut EncodeAudioState) {
    let sys = &*s.syscalls;
    let pending = &s.out_buf[s.out_off as usize..s.out_len as usize];
    if pending.is_empty() {
        return;
    }
    // A ring refuses a write it cannot hold whole, so offer no more than it
    // takes now; a negative answer means no limit is known.
    let room = dev_channel_writable(sys, s.file_out);
    let len = if room < 0 {
        pending.len()
    } else {
        pending.len().min(room as usize)
    };
    if len == 0 {
        return;
    }
    let n = (sys.channel_write)(s.file_out, pending.as_ptr(), len);
    if n > 0 {
        s.out_off += n as u16;
        if s.out_off == s.out_len {
            s.out_off = 0;
            s.out_len = 0;
        }
    }
}

#[cfg(feature = "wav")]
/// One writer pass: hand it the staged input, take its output into the
/// empty output staging.
unsafe fn run_writer(s: &mut EncodeAudioState) {
    let hold: &mut [u8] = if s.hold.is_null() {
        &mut []
    } else {
        core::slice::from_raw_parts_mut(s.hold, s.hold_len)
    };
    let input = &s.in_buf[s.in_off as usize..s.in_len as usize];
    let pr = s.writer.push(input, &mut s.out_buf, hold);
    s.in_off += pr.consumed as u16;
    if s.in_off == s.in_len {
        s.in_off = 0;
        s.in_len = 0;
    }
    s.out_off = 0;
    s.out_len = pr.written as u16;
}

#[cfg(feature = "wav")]
/// What reading the next record found.
enum Read {
    /// Bytes or a rate record were taken.
    Took,
    /// Nothing is buffered on `pcm`.
    Empty,
}

#[cfg(feature = "wav")]
/// Read the record at the head of `pcm` (`abi::contracts::audio_sample`):
/// a format record goes to the writer as a rate record; sample-record bytes
/// go to the input staging, never past the end of their record, so a read
/// never runs into a format record [spec r01 §1.5, D-5].
unsafe fn read_record(s: &mut EncodeAudioState) -> Read {
    let sys = &*s.syscalls;
    let rec = dev_channel_record_len(sys, s.pcm_in);
    if rec <= 0 {
        return Read::Empty;
    }
    let rec = rec as usize;
    if !s.mid_record && rec == format::LEN {
        let mut r = [0u8; format::LEN];
        if (sys.channel_read)(s.pcm_in, r.as_mut_ptr(), format::LEN) != format::LEN as i32 {
            return Read::Empty;
        }
        match format::parse(&r) {
            Some(rate) => s.writer.rate(rate),
            None => {
                // Six bytes is never a sample record, and this is no format
                // record either: outside the input model, so dropped.
                if s.malformed == 0 {
                    log(sys, 2, b"[encode_audio] malformed 6-byte record dropped");
                }
                s.malformed = s.malformed.wrapping_add(1);
            }
        }
        return Read::Took;
    }
    let n = (sys.channel_read)(s.pcm_in, s.in_buf.as_mut_ptr(), IN_BUF.min(rec));
    if n <= 0 {
        return Read::Empty;
    }
    s.in_off = 0;
    s.in_len = n as u16;
    s.mid_record = (n as usize) < rec;
    Read::Took
}

/// The heap a build needs besides the hold buffer: the encoder blocks of
/// the largest codec it carries (one instance runs one codec), plus
/// allocation headers and alignment. The manifest's `heap_per_param` adds
/// `hold_bytes` on top, per instance; its `base` for each variant is this
/// figure (`tests/encode_audio_variants.rs` holds the two equal).
pub const HEAP_BASE: usize = max(
    WAV_HEAP,
    max(
        max(
            if cfg!(feature = "aac") { AAC_HEAP } else { 0 },
            if cfg!(feature = "mp3") { MP3_HEAP } else { 0 },
        ),
        if cfg!(feature = "flac") { FLAC_HEAP } else { 0 },
    ),
);

/// Each codec's heap budget besides the hold buffer. Fixed figures rather
/// than `size_of` sums, so a variant's base is one number per target class
/// (`pack` holds it equal to the declared arena per target); the
/// assertions below keep each at least what its `new` takes.
pub const WAV_HEAP: usize = 256;
/// AAC (`aac_enc` spec r03 §14.1, §14.2): the encoder state (about 56 KiB
/// for stereo), plus the full 128 KiB quantiser table where memory is
/// counted in gigabytes; a 32-bit microcontroller uses the compact table,
/// which is constant data, not heap (`aac.rs`). The manifest states both
/// (`base = { default = …, thumbv8m = … }`).
pub const AAC_HEAP_HOST: usize = 184 * 1024;
pub const AAC_HEAP_MCU: usize = 56 * 1024;
#[cfg(not(target_arch = "arm"))]
pub const AAC_HEAP: usize = AAC_HEAP_HOST;
#[cfg(target_arch = "arm")]
pub const AAC_HEAP: usize = AAC_HEAP_MCU;
/// MP3 (`mp3_enc` spec r05 §14.4): the encoder state, 48 152 bytes on a
/// 32-bit target and 48 208 on a 64-bit one, the same on every ABI.
pub const MP3_HEAP: usize = 48 * 1024;
/// FLAC (`flac_enc` spec r01 §13): the encoder state and its buffers at
/// the module's largest configuration (stereo, level 2, a 4608-sample
/// block), the same on every ABI; smaller configurations take less.
pub const FLAC_HEAP: usize = 152 * 1024;
/// What each codec's `new` takes, for the budget assertions and tests.
#[cfg(feature = "aac")]
pub const AAC_HEAP_NEED: usize = aac::HEAP;
/// The AAC encoder's own state on this target (`aac_enc` spec r03 §14.1).
#[cfg(feature = "aac")]
pub const AAC_STATE: usize = aac::STATE;
#[cfg(feature = "mp3")]
pub const MP3_HEAP_NEED: usize = mp3::HEAP;
#[cfg(feature = "flac")]
pub const FLAC_HEAP_NEED: usize = flac::HEAP;
#[cfg(feature = "aac")]
const _: () = assert!(
    AAC_HEAP_NEED <= AAC_HEAP,
    "raise AAC_HEAP and the manifest's bases"
);
#[cfg(feature = "mp3")]
const _: () = assert!(
    MP3_HEAP_NEED <= MP3_HEAP,
    "raise MP3_HEAP and the manifest's bases"
);
#[cfg(feature = "flac")]
const _: () = assert!(
    FLAC_HEAP_NEED <= FLAC_HEAP,
    "raise FLAC_HEAP and the manifest's bases"
);

const fn max(a: usize, b: usize) -> usize {
    if a > b {
        a
    } else {
        b
    }
}

fluxor_rt::module_facts! {
    state: EncodeAudioState,
    // `heap_per_param`'s base (`HEAP_BASE`); the hold buffer comes on top.
    arena: HEAP_BASE,
}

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
        if state.is_null() || state_size < core::mem::size_of::<EncodeAudioState>() {
            return -5;
        }
        // Every field is written before it is read: zero the block so the
        // pointers and flags start null and false.
        core::ptr::write_bytes(state, 0, core::mem::size_of::<EncodeAudioState>());
        let s = &mut *(state as *mut EncodeAudioState);
        s.syscalls = syscalls as *const SyscallTable;
        let sys = &*s.syscalls;
        s.pcm_in = in_chan;
        s.file_out = out_chan;

        params_def::set_defaults(s);
        let is_tlv =
            !params.is_null() && params_len >= 4 && *params == 0xFE && *params.add(1) == 0x01;
        if is_tlv {
            params_def::parse_tlv(s, params, params_len);
        }
        match s.codec {
            #[cfg(feature = "aac")]
            CODEC_AAC => aac::new(s, out_chan),
            #[cfg(feature = "mp3")]
            CODEC_MP3 => mp3::new(s),
            #[cfg(feature = "flac")]
            CODEC_FLAC => flac::new(s),
            #[cfg(feature = "wav")]
            CODEC_WAV => new_wav(s),
            // A codec value this build compiled out.
            #[allow(unreachable_patterns, reason = "the full build carries every codec")]
            CODEC_WAV | CODEC_AAC | CODEC_MP3 | CODEC_FLAC => {
                log(
                    sys,
                    1,
                    b"[encode_audio] E_PARAM: this variant does not carry the codec",
                );
                -22
            }
            // Out of the enum's domain [spec r01 §1.7, §2.10 E_PARAM].
            _ => {
                log(sys, 1, b"[encode_audio] E_PARAM");
                -22
            }
        }
    }
}

/// `module_new` for `codec = wav`.
#[cfg(feature = "wav")]
unsafe fn new_wav(s: &mut EncodeAudioState) -> i32 {
    unsafe {
        let sys = &*s.syscalls;
        // A value out of its domain or a forbidden combination: no output
        // [spec r01 §1.7, §2.10 E_PARAM].
        let writer = match s.params().map(WavWriter::new) {
            Some(Ok(w)) => w,
            _ => {
                log(sys, 1, Fault::Param.text());
                return -22;
            }
        };
        let hold_len = writer.params().hold_len() as usize;
        if hold_len > 0 {
            let p = (sys.heap_alloc)(hold_len as u32);
            if p.is_null() {
                log(
                    sys,
                    1,
                    b"[encode_audio] refusing to construct: heap too small for hold_bytes",
                );
                return -12;
            }
            s.hold = p;
            s.hold_len = hold_len;
        }
        core::ptr::write(&mut s.writer, writer);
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
        let s = &mut *(state as *mut EncodeAudioState);
        if s.syscalls.is_null() {
            return StepReturn::error(-1);
        }
        match s.codec {
            #[cfg(feature = "aac")]
            CODEC_AAC => aac::step(s),
            #[cfg(feature = "mp3")]
            CODEC_MP3 => mp3::step(s),
            #[cfg(feature = "flac")]
            CODEC_FLAC => flac::step(s),
            #[cfg(feature = "wav")]
            CODEC_WAV => step_wav(s),
            // `module_new` refused every other value.
            _ => StepReturn::Done,
        }
    }
}

/// After a terminal fault: discard what input there is, then wait for more
/// (a write wakes the module, and a read that leaves bytes unread is owed a
/// pass) or, once the producer has hung up and nothing is left, finish.
#[cfg(feature = "wav")]
unsafe fn discard_step(s: &mut EncodeAudioState) -> StepReturn {
    // [spec r01 §1.6]
    let sys = &*s.syscalls;
    let n = (sys.channel_read)(s.pcm_in, s.in_buf.as_mut_ptr(), IN_BUF);
    if n <= 0 && stream_status(sys, s.pcm_in) != StreamStatus::Open {
        return StepReturn::Done;
    }
    StepReturn::Continue
}

/// `module_step` for `codec = wav`.
#[cfg(feature = "wav")]
unsafe fn step_wav(s: &mut EncodeAudioState) -> StepReturn {
    unsafe {
        let sys = &*s.syscalls;
        if s.failed {
            return discard_step(s);
        }

        for _ in 0..STEP_BUDGET {
            drain_out(s);
            if s.out_len != 0 {
                // The consumer is behind: wait for it.
                return StepReturn::Continue;
            }
            if s.in_off < s.in_len || s.writer.owes() {
                run_writer(s);
                log_events(s);
                continue;
            }
            if s.writer.finished() {
                return StepReturn::Done;
            }
            if s.input_ended {
                continue;
            }
            // Staging is empty: read the next record. The hang-up is seen
            // BEFORE the read, so a read that finds nothing after it is the
            // true end: nothing can arrive once the producer has hung up.
            let hung_up = stream_status(sys, s.pcm_in) != StreamStatus::Open;
            match read_record(s) {
                Read::Took => {
                    if let Some(e) = s.writer.failed() {
                        let f = match e {
                            wav_enc::Error::RateRange => Fault::RateRange,
                            wav_enc::Error::Param => Fault::Param,
                        };
                        fail(s, f);
                        return discard_step(s);
                    }
                    // A `stop` rate change may have ended the input.
                    log_events(s);
                }
                Read::Empty if hung_up => {
                    // End of input [spec r01 §2.9].
                    s.input_ended = true;
                    s.writer.end_input();
                    log_events(s);
                }
                Read::Empty => return StepReturn::Continue,
            }
        }
        StepReturn::Burst
    }
}

// The browser runtime's entry points (`module_init_wasm` and
// `module_step_wasm`), wrapping the ABI entries above.
fluxor_rt::wasm_entry!();
