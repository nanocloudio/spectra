//! Mux PIC module: fluxor encoded-media record streams in, one per track
//! port, a Matroska, WebM or MP4 file out.
//!
//! The muxer half of remux (rfc_encode §4.3: `media_demux` → `mux`, no
//! decode). The container logic is two clean-room cores:
//! `modules/common/mkv_mux.rs` (released specification `mkv_mux` r02) and
//! `modules/common/mp4_mux.rs` (`mp4_mux` r01), chosen by `container`.
//! `reader.rs` parses each input's records with the contract's own `parse`
//! and `Sequence` and hands the chosen core events. This module only moves
//! bytes between the channels, the reader and the core.
//!
//! **In.** Four track inputs, each an encoded-media record stream
//! (`abi::contracts::encoded`): `video` (in[0]), `audio` (in[1]), `video2`
//! (in[2]) and `audio2` (in[3]). A port's TrackNumber is its index + 1
//! [spec r01 §2.2 D-1], so a file's tracks are numbered the same whichever
//! inputs delivered. An unwired input is not a track input at all (§7.6).
//!
//! **Out.** `file`: the file's bytes, forward only [spec r01 §1]. The header
//! waits until every wired input has stored its first unit or ended (§7.3);
//! clusters are written whole (D-32); the Cues come last (D-18).
//!
//! **End.** An input ends on its `END` record, or when a read finds nothing,
//! its producer has hung up and nothing of it is buffered (D-47). When every
//! input has ended, the rest is emitted, the Cues are written and drained, and
//! the module finishes, which hangs up its output. A WebM mux of a codec WebM
//! does not allow writes nothing and finishes at once (D-28).

#![cfg_attr(not(feature = "host-test"), no_std)]

use core::ffi::c_void;

use abi::SyscallTable;
use fluxor_abi as abi;

use fluxor_rt::*;

#[path = "../../common/mkv_mux.rs"]
pub mod mkv_mux;

#[path = "../../common/mp4_mux.rs"]
pub mod mp4_mux;

#[path = "reader.rs"]
pub mod reader;

use mkv_mux::{Desc, Mux, Params, Step, COLOUR_UNSET};
use mp4_mux::Mp4;
use reader::{Reader, Sink};

/// The container core in use: a tagged union of the two writers, so the
/// instance holds one or the other (the larger sets the state size).
#[allow(
    clippy::large_enum_variant,
    reason = "a union in the instance block; the variants are never moved"
)]
pub enum Core {
    Mkv(Mux),
    Mp4(Mp4),
}

macro_rules! each {
    ($c:expr, $m:ident => $e:expr) => {
        match $c {
            Core::Mkv($m) => $e,
            Core::Mp4($m) => $e,
        }
    };
}

impl Core {
    fn output<'m>(&self, mem: &'m [u8]) -> &'m [u8] {
        each!(self, m => m.output(mem))
    }
    fn consume(&mut self, n: usize) {
        each!(self, m => m.consume(n))
    }
    fn step(&mut self, mem: &mut [u8]) -> Step {
        each!(self, m => m.step(mem))
    }
    fn is_done(&self) -> bool {
        each!(self, m => m.is_done())
    }
}

impl Sink for Core {
    fn port_ended(&self, port: usize) -> bool {
        each!(self, m => Sink::port_ended(m, port))
    }
    fn halted(&self) -> bool {
        each!(self, m => Sink::halted(m))
    }
    fn fault(&mut self, port: usize) {
        each!(self, m => Sink::fault(m, port))
    }
    fn end_input(&mut self, port: usize) {
        each!(self, m => Sink::end_input(m, port))
    }
    fn stream_area<'m>(&self, mem: &'m mut [u8], port: usize) -> Option<&'m mut [u8]> {
        each!(self, m => Sink::stream_area(m, mem, port))
    }
    fn on_stream(&mut self, mem: &mut [u8], port: usize, d: Desc, cfg_len: u32) {
        each!(self, m => Sink::on_stream(m, mem, port, d, cfg_len))
    }
    fn unit_room(&self, port: usize) -> bool {
        each!(self, m => Sink::unit_room(m, port))
    }
    fn on_fragment(&mut self, port: usize, flags: u8, pts: i64, pmd: i32) {
        each!(self, m => Sink::on_fragment(m, port, flags, pts, pmd))
    }
    fn payload(&mut self, mem: &mut [u8], port: usize, data: &[u8]) -> usize {
        each!(self, m => Sink::payload(m, mem, port, data))
    }
    fn fragment_end(&mut self, mem: &mut [u8], port: usize) {
        each!(self, m => Sink::fragment_end(m, mem, port))
    }
}

/// Track inputs [spec r01 §1 allows 15; a module has 16 ports, and four
/// cover a video and an audio track twice over].
const PORTS: usize = 4;
/// Input staging per port: one read's worth of record bytes.
const IN_BUF: usize = 4096;
/// Bounded core steps per module step.
const STEPS: u32 = 64;
/// `language` and `uid_seed` text bounds: 15 codes and 14 commas; 20 digits.
const LANG_MAX: usize = 59;
const SEED_MAX: usize = 20;

#[repr(C)]
struct MuxState {
    syscalls: *const SyscallTable,
    file_out: i32,
    chans: [i32; PORTS],

    // ── parameters, as given ──
    container: u8,
    cluster_ms: u32,
    cluster_bytes: u32,
    max_unit_bytes: u32,
    queue_bytes: u32,
    cues: u8,
    cues_max: u32,
    colour: [u8; 4],
    faststart_bytes: u32,
    chunk_ms: u32,
    fragment_ms: u32,
    fragment_max_ms: u32,
    fragment_bytes: u32,
    max_unit: u32,
    mfra_entries: u32,
    full_range: u8,
    lang: [u8; LANG_MAX],
    lang_len: u8,
    lang_bad: bool,
    seed: [u8; SEED_MAX],
    seed_len: u8,
    seed_bad: bool,

    // ── the core and its region ──
    mem: *mut u8,
    mem_len: usize,
    core: Core,
    reader: Reader,

    // ── input staging: `[off, len)` of each port's buffer is unpushed ──
    stage: [[u8; IN_BUF]; PORTS],
    stage_len: [u16; PORTS],
    stage_off: [u16; PORTS],
    in_done: [bool; PORTS],
    reported: bool,
}

mod params_def {
    use super::mp4_mux::UNSET;
    use super::{p_u32, p_u8, MuxState, COLOUR_UNSET, LANG_MAX, SEED_MAX};

    fluxor_rt::define_params! {
        MuxState;
        1, container, u8, 0, enum { matroska = 0, webm = 1, mp4 = 2, mp4_fragmented = 3 } => |s, d, len| {
            s.container = p_u8(d, len, 0, 0);
        };
        2, cluster_ms, u32, 5000, range 1..=32767 => |s, d, len| {
            s.cluster_ms = p_u32(d, len, 0, 5000);
        };
        3, cluster_bytes, u32, 2097152, range 64..=268435455 => |s, d, len| {
            s.cluster_bytes = p_u32(d, len, 0, 2_097_152);
        };
        4, max_unit_bytes, u32, 1048576, range 16..=16777216 => |s, d, len| {
            s.max_unit_bytes = p_u32(d, len, 0, 1_048_576);
        };
        5, queue_bytes, u32, 4194304, range 80..=268435455 => |s, d, len| {
            s.queue_bytes = p_u32(d, len, 0, 4_194_304);
        };
        6, cues, u8, 1, enum { off = 0, on = 1 } => |s, d, len| {
            s.cues = p_u8(d, len, 0, 1);
        };
        7, cues_max, u32, 4096, range 2..=65536 => |s, d, len| {
            s.cues_max = p_u32(d, len, 0, 4096);
        };
        8, language, str, 0, max LANG_MAX => |s, d, len| {
            if len > LANG_MAX {
                s.lang_bad = true;
            } else {
                core::ptr::copy_nonoverlapping(d, s.lang.as_mut_ptr(), len);
                s.lang_len = len as u8;
            }
        };
        9, colour_matrix, u8, 255 => |s, d, len| {
            s.colour[0] = p_u8(d, len, 0, COLOUR_UNSET);
        };
        10, colour_range, u8, 255 => |s, d, len| {
            s.colour[1] = p_u8(d, len, 0, COLOUR_UNSET);
        };
        11, colour_transfer, u8, 255 => |s, d, len| {
            s.colour[2] = p_u8(d, len, 0, COLOUR_UNSET);
        };
        12, colour_primaries, u8, 255 => |s, d, len| {
            s.colour[3] = p_u8(d, len, 0, COLOUR_UNSET);
        };
        13, uid_seed, str, 0, max SEED_MAX => |s, d, len| {
            if len > SEED_MAX {
                s.seed_bad = true;
            } else {
                core::ptr::copy_nonoverlapping(d, s.seed.as_mut_ptr(), len);
                s.seed_len = len as u8;
            }
        };
        // MP4 [mp4 r02 §11]; r02's defaults (D-60).
        14, faststart_bytes, u32, 16777216, range 65536..=4294967295 => |s, d, len| {
            s.faststart_bytes = p_u32(d, len, 0, 16_777_216);
        };
        15, chunk_ms, u32, 500, range 1..=60000 => |s, d, len| {
            s.chunk_ms = p_u32(d, len, 0, 500);
        };
        16, fragment_ms, u32, 2000, range 0..=3600000 => |s, d, len| {
            s.fragment_ms = p_u32(d, len, 0, 2000);
        };
        17, fragment_max_ms, u32, 10000, range 1..=3600000 => |s, d, len| {
            s.fragment_max_ms = p_u32(d, len, 0, 10_000);
        };
        18, fragment_bytes, u32, 4194304, range 1024..=268435456 => |s, d, len| {
            s.fragment_bytes = p_u32(d, len, 0, 4_194_304);
        };
        19, max_unit, u32, 1572864, range 1024..=268435456 => |s, d, len| {
            s.max_unit = p_u32(d, len, 0, 1_572_864);
        };
        20, mfra_entries, u32, 16384, range 0..=1048576 => |s, d, len| {
            s.mfra_entries = p_u32(d, len, 0, 16384);
        };
        21, full_range, u8, 255 => |s, d, len| {
            s.full_range = p_u8(d, len, 0, UNSET);
        };
    }
}

unsafe fn log(sys: &SyscallTable, level: u8, msg: &[u8]) {
    dev_log(sys, level, msg.as_ptr(), msg.len());
}

/// A decimal unsigned 64-bit value, digits only.
fn parse_u64(t: &[u8]) -> Option<u64> {
    if t.is_empty() {
        return None;
    }
    let mut v: u64 = 0;
    for &c in t {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(u64::from(c - b'0'))?;
    }
    Some(v)
}

/// The MP4 core's parameters [mp4 r01 §11]. The colour tags map onto its
/// code points (primaries, transfer, matrix); `colour_range` is Matroska's
/// and refused here; `queue_bytes` is shared. `None` refuses them.
fn mp4_params(s: &MuxState) -> Option<mp4_mux::Params> {
    let mut p = mp4_mux::Params::DEFAULT;
    if s.lang_bad || s.colour[1] != COLOUR_UNSET || s.cues > 1 || s.seed_bad {
        return None;
    }
    p.fragmented = s.container == 3;
    p.faststart_bytes = s.faststart_bytes;
    p.chunk_ms = s.chunk_ms;
    p.fragment_ms = s.fragment_ms;
    p.fragment_max_ms = s.fragment_max_ms;
    p.fragment_bytes = s.fragment_bytes;
    p.max_unit = s.max_unit;
    p.mfra_entries = s.mfra_entries;
    p.queue_bytes = s.queue_bytes;
    p.colour = [s.colour[3], s.colour[2], s.colour[0]];
    p.full_range = s.full_range;
    if s.lang_len != 0 {
        if s.lang_len != 3 {
            return None;
        }
        p.language.copy_from_slice(&s.lang[..3]);
    }
    p.validate().then_some(p)
}

/// The core's parameters from the given ones; `None` refuses them (D-49).
fn core_params(s: &MuxState) -> Option<Params> {
    let mut p = Params::DEFAULT;
    if s.container > 1 || s.cues > 1 || s.lang_bad || s.seed_bad || s.full_range != COLOUR_UNSET {
        return None;
    }
    p.webm = s.container == 1;
    p.cluster_ms = s.cluster_ms;
    p.cluster_bytes = s.cluster_bytes;
    p.max_unit_bytes = s.max_unit_bytes;
    p.queue_bytes = s.queue_bytes;
    p.cues = s.cues == 1;
    p.cues_max = s.cues_max;
    p.colour = s.colour;
    if s.lang_len != 0 {
        p.set_language(&s.lang[..s.lang_len as usize]).ok()?;
    }
    if s.seed_len != 0 {
        p.uid_seed = Some(parse_u64(&s.seed[..s.seed_len as usize])?);
    }
    p.validate().ok()?;
    Some(p)
}

/// Write as much pending output as the channel takes.
unsafe fn drain(s: &mut MuxState, sys: &SyscallTable) {
    let mem = core::slice::from_raw_parts_mut(s.mem, s.mem_len);
    loop {
        let out = s.core.output(mem);
        if out.is_empty() {
            return;
        }
        // A ring refuses a write it cannot hold whole: offer what it takes.
        let room = dev_channel_writable(sys, s.file_out);
        let n = if room < 0 {
            out.len()
        } else {
            out.len().min(room as usize)
        };
        if n == 0 {
            return;
        }
        let w = (sys.channel_write)(s.file_out, out.as_ptr(), n);
        if w <= 0 {
            return;
        }
        s.core.consume(w as usize);
    }
}

/// Read and push one port's input; end it when its producer is gone.
/// Whether anything moved.
unsafe fn feed(s: &mut MuxState, sys: &SyscallTable, p: usize) -> bool {
    if s.in_done[p] {
        return false;
    }
    let mut moved = false;
    let mut read = None;
    if s.stage_off[p] == s.stage_len[p] {
        s.stage_off[p] = 0;
        s.stage_len[p] = 0;
        let n = (sys.channel_read)(s.chans[p], s.stage[p].as_mut_ptr(), IN_BUF);
        if n > 0 {
            s.stage_len[p] = n as u16;
        }
        read = Some(n);
    }
    let (off, len) = (s.stage_off[p] as usize, s.stage_len[p] as usize);
    if off < len {
        let mem = core::slice::from_raw_parts_mut(s.mem, s.mem_len);
        let took = s.reader.push(&mut s.core, mem, p, &s.stage[p][off..len]);
        s.stage_off[p] += took as u16;
        moved = took > 0;
    }
    // Input has ended when a read found nothing, the producer has hung up,
    // and nothing is buffered (D-47).
    let empty_read = matches!(read, Some(n) if n <= 0);
    if empty_read
        && s.stage_off[p] == s.stage_len[p]
        && stream_status(sys, s.chans[p]) != StreamStatus::Open
    {
        s.core.end_input(p);
        s.in_done[p] = true;
        moved = true;
    }
    moved
}

fluxor_rt::module_facts! {
    state: MuxState,
    // One container's memory at a time (the core is a union). At the
    // defaults with all four inputs wired: Matroska 4 × (4 MiB queue + 64 KiB)
    // + a 2 MiB cluster + 96 KiB of cues ≈ 18.6 MiB [spec r01 §12.1]; MP4
    // faststart 16 MiB of samples + 4 × (1.5 MiB staging + 128 KiB of
    // configurations) + a 128 KiB output buffer = 23 724 128 B ≈ 22.6 MiB;
    // MP4 fragmented 4 × (staging, configurations, the shared 4 MiB
    // `queue_bytes` + one converted unit) + the open fragment + `mfra`
    // entries + the buffer = 39 321 880 B ≈ 37.5 MiB [mp4 r02 §12.2 D-60].
    // 40 MiB on every target is within the wasm ceiling. Larger parameters
    // fail `module_new` cleanly.
    arena: 40 * 1024 * 1024,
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
        if state.is_null() || state_size < core::mem::size_of::<MuxState>() {
            return -5;
        }
        core::ptr::write_bytes(state, 0, core::mem::size_of::<MuxState>());
        let s = &mut *(state as *mut MuxState);
        s.syscalls = syscalls as *const SyscallTable;
        let sys = &*s.syscalls;
        s.file_out = out_chan;

        params_def::set_defaults(s);
        let is_tlv =
            !params.is_null() && params_len >= 4 && *params == 0xFE && *params.add(1) == 0x01;
        if is_tlv {
            params_def::parse_tlv(s, params, params_len);
        }
        let mp4 = s.container >= 2;
        let (p, p4) = if mp4 {
            (Params::DEFAULT, mp4_params(s))
        } else {
            (core_params(s).unwrap_or(Params::DEFAULT), None)
        };
        if (mp4 && p4.is_none()) || (!mp4 && core_params(s).is_none()) {
            log(
                sys,
                1,
                b"[mux] E_PARAM: a parameter is outside its range (see the README)",
            );
            return -22;
        }

        s.chans[0] = in_chan;
        let mut i = 1;
        while i < PORTS {
            s.chans[i] = dev_channel_port(sys, 0, i as u8);
            i += 1;
        }
        let mut bound = 0u16;
        for (i, &c) in s.chans.iter().enumerate() {
            if c >= 0 {
                bound |= 1 << i;
            } else {
                s.in_done[i] = true;
            }
        }
        s.mem_len = match p4 {
            Some(p4) => mp4_mux::mem_bytes(&p4, bound),
            None => mkv_mux::mem_bytes(&p, bound),
        };
        if s.mem_len > 0 {
            s.mem = (sys.heap_alloc)(s.mem_len as u32);
            if s.mem.is_null() {
                log(sys, 1, b"[mux] refusing to construct: heap too small for the container's buffers (see the README)");
                return -12;
            }
        }
        let core = match p4 {
            Some(p4) => Core::Mp4(Mp4::new(p4, bound)),
            None => Core::Mkv(Mux::new(p, bound)),
        };
        core::ptr::write(&mut s.core, core);
        core::ptr::write(&mut s.reader, Reader::new());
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
        let s = &mut *(state as *mut MuxState);
        if s.syscalls.is_null() {
            return StepReturn::error(-1);
        }
        let sys = &*s.syscalls;

        drain(s, sys);
        let mut moved = false;
        let mut p = 0;
        while p < PORTS {
            moved |= feed(s, sys, p);
            p += 1;
        }
        let mut n = 0;
        while n < STEPS {
            let mem = core::slice::from_raw_parts_mut(s.mem, s.mem_len);
            match s.core.step(mem) {
                Step::Progress => moved = true,
                Step::Drain => {
                    moved = true;
                    drain(s, sys);
                    if !s
                        .core
                        .output(core::slice::from_raw_parts(s.mem, s.mem_len))
                        .is_empty()
                    {
                        break;
                    }
                }
                Step::Idle | Step::Done => break,
            }
            n += 1;
        }
        if s.core.is_done() {
            if !s.reported {
                s.reported = true;
                match &s.core {
                    Core::Mkv(m) => {
                        if m.refusal().is_some() {
                            log(sys, 1, b"[mux] refused: a codec WebM does not allow (VP8 and Opus only); nothing written");
                        } else if m.stats.dropped > 0 || m.stats.faults > 0 {
                            log(
                                sys,
                                2,
                                b"[mux] units were dropped or a track input faulted; see the README",
                            );
                        }
                    }
                    Core::Mp4(m) => {
                        if m.refusal().is_some() {
                            log(sys, 1, b"[mux] MP4 refused (an input broke a rule of the MP4 mapping, or faststart_bytes was exceeded); the file is empty or ends at its last whole fragment");
                        }
                    }
                }
            }
            return StepReturn::Done;
        }
        if moved {
            StepReturn::Burst
        } else {
            StepReturn::Continue
        }
    }
}

// The browser runtime's entry points (`module_init_wasm` and
// `module_step_wasm`), wrapping the ABI entries above.
fluxor_rt::wasm_entry!();
