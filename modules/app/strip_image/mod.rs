//! Strip picture builder PIC module: jobs in, pictures out as `VideoRaster`
//! regions, read from `storage.object` a window at a time.
//!
//! It is the builder of Truffle RFC 0010 §5.5 on a node: a job names a byte
//! range of an object and an Appendix B.2 recipe, and the picture arrives on
//! `pixels` a line at a time at the recipe's extent, never held whole, a
//! progressive JPEG's later scans read where they lie. A result record on
//! `results` closes each job.
//!
//! The work is the shared cores, mounted from `modules/common`:
//!
//!   * `strip_job` — job and result records, the recipe, the regions, and
//!     the job loop that drives a decoder against a source and a sink;
//!   * `jpeg_strip`, `png_strip` — the decoders (`inflate` under PNG);
//!   * `strip_out` — crop, area downscale, dither and orientation.
//!
//! **Variants** (`manifest.toml` `[[variant]]`): `full`, the default, reads
//! JPEG and PNG; `jpeg` (the feature `jpeg_only`) carries no PNG decoder and
//! no inflate: less code, and buffers that no longer grow with the source
//! width, for a node whose PNGs another node builds. A PNG given to it ends
//! `UNSUPPORTED` before any region.
//!
//! This file is the fluxor wrapper: it reads job records from `jobs`, opens
//! the object (`GET`) on the job's first read and reads it with `RANGE_GET`
//! (a `RETRY` is asked again on a later step, the same request), writes the
//! job's regions to `pixels` as the ring takes them, its result to
//! `results`, and closes the handle. One job runs at a time; the rest wait
//! in the ring.

#![cfg_attr(not(feature = "host-test"), no_std)]

use core::ffi::c_void;

use abi::contracts::storage::object as obj;
use abi::contracts::video_raster as vr;
use abi::SyscallTable;
use fluxor_abi as abi;

use fluxor_rt::*;

#[cfg(not(feature = "jpeg_only"))]
#[path = "../../common/inflate.rs"]
pub mod inflate;
#[path = "../../common/jpeg_strip.rs"]
pub mod jpeg_strip;
#[cfg(not(feature = "jpeg_only"))]
#[path = "../../common/png_strip.rs"]
pub mod png_strip;
#[path = "../../common/strip_job.rs"]
pub mod strip_job;
#[path = "../../common/strip_out.rs"]
pub mod strip_out;

use strip_job::{
    outcome, raster, Bufs, Job, JobRecord, JobResult, Parsed, Progress, Read, Settings, Sink,
    Source, JOB_MAX, MAX_KEY, RESULT_LEN,
};

// The core restates the raster header so it needs no ABI crate; hold it to
// the contract. (The magic it takes from `Settings`.)
const _: () = {
    assert!(raster::HEADER == vr::HEADER);
    assert!(raster::FORMAT_RGB565 == vr::FORMAT_RGB565);
    assert!(raster::FORMAT_RGBA8 == vr::FORMAT_RGBA8);
    assert!(raster::FLAG_LAST == vr::FLAG_LAST);
    assert!(raster::FLAG_DAMAGE == vr::FLAG_DAMAGE);
};

const OBJ_GET: u32 = abi::registry::storage_object::GET;
const OBJ_RANGE_GET: u32 = abi::registry::storage_object::RANGE_GET;
const OBJ_CLOSE: u32 = abi::registry::storage_object::CLOSE;
const RETRY: i32 = abi::registry::answer::RETRY;

/// The `GET` request for the longest key.
const KEY_ARG: usize = obj::key::arg_len(MAX_KEY);

/// Where the instance is.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Phase {
    /// Waiting for a job record.
    Idle,
    /// A job is running.
    Run,
    /// The job is over; its result waits for room on `results`.
    Report,
}

#[repr(C)]
struct StripImageState {
    syscalls: *const SyscallTable,
    jobs_in: i32,
    pixels_out: i32,
    results_out: i32,
    /// The open object handle, or -1.
    handle: i32,

    // ── parameters ──
    max_extent: u16,
    max_source_width: u16,
    input_bytes: u16,
    units_per_pause: u16,
    step_budget: u16,
    _pad0: u16,
    max_pixels: u32,
    strip_bytes: u32,
    background: u32,

    // ── heap buffers, sized from the parameters ──
    input: *mut u8,
    bytes: *mut u8,
    words: *mut u32,
    halves: *mut i16,
    region: *mut u8,
    input_len: usize,
    bytes_len: usize,
    words_len: usize,
    halves_len: usize,
    region_len: usize,

    // ── jobs ──
    phase: Phase,
    jobs_ended: bool,
    /// Bytes of `jobs` that were not a record: skipped to the next magic.
    skipped: u32,
    jbuf_len: u16,
    key_len: u16,
    jbuf: [u8; JOB_MAX],
    key: [u8; MAX_KEY],
    result: [u8; RESULT_LEN],
    job: Job,
}

mod params_def {
    use super::{p_u16, p_u32, StripImageState};

    fluxor_rt::define_params! {
        StripImageState;
        1, max_extent, u16, 640, range 1..=4096 => |s, d, len| {
            s.max_extent = p_u16(d, len, 0, 640);
        };
        2, max_source_width, u16, 4096, range 8..=65535 => |s, d, len| {
            s.max_source_width = p_u16(d, len, 0, 4096);
        };
        3, max_pixels, u32, 67108864 => |s, d, len| {
            s.max_pixels = p_u32(d, len, 0, 67_108_864);
        };
        4, units_per_pause, u16, 8 => |s, d, len| {
            s.units_per_pause = p_u16(d, len, 0, 8);
        };
        5, step_budget, u16, 32, range 1..=65535 => |s, d, len| {
            s.step_budget = p_u16(d, len, 0, 32);
        };
        6, input_bytes, u16, 2048, range 64..=32768 => |s, d, len| {
            s.input_bytes = p_u16(d, len, 0, 2048);
        };
        7, background, u32, 0 => |s, d, len| {
            s.background = p_u32(d, len, 0, 0);
        };
        8, strip_bytes, u32, 30720, range 6..=1048576 => |s, d, len| {
            s.strip_bytes = p_u32(d, len, 0, 30_720);
        };
    }
}

/// Allocate `n` zeroed bytes from the module heap, or null.
unsafe fn alloc_zeroed(sys: &SyscallTable, n: usize) -> *mut u8 {
    if n == 0 || n > u32::MAX as usize {
        return core::ptr::null_mut();
    }
    let p = (sys.heap_alloc)(n as u32);
    if !p.is_null() {
        core::ptr::write_bytes(p, 0, n);
    }
    p
}

unsafe fn log(sys: &SyscallTable, level: u8, msg: &[u8]) {
    dev_log(sys, level, msg.as_ptr(), msg.len());
}

/// The object a job reads: opened on its first read, read by range.
struct Store<'a> {
    sys: &'a SyscallTable,
    key: &'a [u8],
    handle: &'a mut i32,
}

impl Source for Store<'_> {
    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Read {
        // SAFETY: the kernel's syscall table, called with buffers that live
        // through the call and lengths that are theirs.
        unsafe {
            if *self.handle < 0 {
                let mut arg = [0u8; KEY_ARG];
                let n = match obj::key::encode(&mut arg, self.key) {
                    Some(n) => n,
                    None => return Read::Fail(abi::registry::answer::INVALID),
                };
                let h = (self.sys.provider_call)(
                    -1,
                    OBJ_GET,
                    arg.as_mut_ptr(),
                    n,
                    core::ptr::null_mut(),
                    0,
                );
                if h == RETRY {
                    return Read::Retry;
                }
                if h < 0 {
                    return Read::Fail(h);
                }
                *self.handle = h;
            }
            let mut arg = obj::range_get::encode(offset);
            let n = (self.sys.provider_call)(
                *self.handle,
                OBJ_RANGE_GET,
                arg.as_mut_ptr(),
                arg.len(),
                buf.as_mut_ptr(),
                buf.len(),
            );
            if n == RETRY {
                Read::Retry
            } else if n < 0 {
                Read::Fail(n)
            } else {
                Read::Bytes(n as usize)
            }
        }
    }
}

/// `pixels`: as much as the ring takes now.
struct Pixels<'a> {
    sys: &'a SyscallTable,
    chan: i32,
}

impl Sink for Pixels<'_> {
    fn write(&mut self, bytes: &[u8]) -> usize {
        // SAFETY: as for `Store::read`.
        unsafe {
            let room = dev_channel_writable(self.sys, self.chan);
            let len = if room < 0 {
                bytes.len()
            } else {
                bytes.len().min(room as usize)
            };
            if len == 0 {
                return 0;
            }
            let n = (self.sys.channel_write)(self.chan, bytes.as_ptr(), len);
            if n > 0 {
                n as usize
            } else {
                0
            }
        }
    }
}

/// Close the job's object handle, if one is open: the contract's `CLOSE`
/// and the kernel's handle both.
unsafe fn close_handle(s: &mut StripImageState) {
    if s.handle >= 0 {
        let sys = &*s.syscalls;
        (sys.provider_call)(
            s.handle,
            OBJ_CLOSE,
            core::ptr::null_mut(),
            0,
            core::ptr::null_mut(),
            0,
        );
        (sys.provider_close)(s.handle);
        s.handle = -1;
    }
}

/// Read `jobs` and start the next job when a whole record is in.
unsafe fn take_job(s: &mut StripImageState) -> bool {
    let sys = &*s.syscalls;
    let have = s.jbuf_len as usize;
    if have < JOB_MAX && !s.jobs_ended {
        let n = (sys.channel_read)(s.jobs_in, s.jbuf.as_mut_ptr().add(have), JOB_MAX - have);
        if n > 0 {
            s.jbuf_len += n as u16;
        } else if stream_status(sys, s.jobs_in) != StreamStatus::Open {
            s.jobs_ended = true;
        }
    }
    loop {
        let len = s.jbuf_len as usize;
        if len == 0 {
            return false;
        }
        match JobRecord::parse(&s.jbuf[..len]) {
            Parsed::Job(rec, used) => {
                let settings = Settings {
                    max_pixels: s.max_pixels,
                    units_per_pause: s.units_per_pause,
                    background: [
                        (s.background >> 16) as u8,
                        (s.background >> 8) as u8,
                        s.background as u8,
                    ],
                    raster_magic: vr::MAGIC,
                };
                s.key[..rec.key.len()].copy_from_slice(rec.key);
                s.key_len = rec.key.len() as u16;
                s.job.restart(&rec, settings);
                strip_out::move_down(&mut s.jbuf, used, len, 0);
                s.jbuf_len = (len - used) as u16;
                return true;
            }
            Parsed::Need(_) => {
                if s.jobs_ended {
                    // A record cut short by the end of the stream.
                    s.jbuf_len = 0;
                    s.result = JobResult::refused(0, outcome::BAD_JOB).encode();
                    s.phase = Phase::Report;
                }
                return false;
            }
            Parsed::Bad => {
                // Not a record: skip to the next byte that could start one.
                let at = s.jbuf[1..len]
                    .iter()
                    .position(|&c| c == b'S')
                    .map_or(len, |p| p + 1);
                if s.skipped == 0 {
                    log(
                        sys,
                        1,
                        b"[strip_image] skipping bytes that are not a job record",
                    );
                }
                s.skipped = s.skipped.saturating_add(at as u32);
                strip_out::move_down(&mut s.jbuf, at, len, 0);
                s.jbuf_len = (len - at) as u16;
            }
        }
    }
}

/// Write the pending result, whole, when `results` has room (or is not
/// wired).
unsafe fn report(s: &mut StripImageState) -> bool {
    let sys = &*s.syscalls;
    if s.results_out >= 0 {
        let room = dev_channel_writable(sys, s.results_out);
        if room >= 0 && (room as usize) < RESULT_LEN {
            return false;
        }
        let n = (sys.channel_write)(s.results_out, s.result.as_ptr(), RESULT_LEN);
        if n < RESULT_LEN as i32 {
            return false;
        }
    }
    if s.result[8] != outcome::OK {
        let mut line = *b"[strip_image] job failed: outcome 00";
        let o = s.result[8];
        line[34] = b'0' + o / 10 % 10;
        line[35] = b'0' + o % 10;
        log(sys, 2, &line);
    }
    true
}

unsafe fn run_job(s: &mut StripImageState) -> StepReturn {
    let sys = &*s.syscalls;
    let mut src = Store {
        sys,
        key: &s.key[..s.key_len as usize],
        handle: &mut s.handle,
    };
    let mut sink = Pixels {
        sys,
        chan: s.pixels_out,
    };
    let mut b = Bufs {
        input: core::slice::from_raw_parts_mut(s.input, s.input_len),
        bytes: core::slice::from_raw_parts_mut(s.bytes, s.bytes_len),
        words: core::slice::from_raw_parts_mut(s.words, s.words_len),
        halves: core::slice::from_raw_parts_mut(s.halves, s.halves_len),
        region: core::slice::from_raw_parts_mut(s.region, s.region_len),
    };
    match s
        .job
        .step(&mut src, &mut sink, &mut b, s.step_budget as u32)
    {
        Progress::Working => StepReturn::Burst,
        Progress::Blocked => StepReturn::Continue,
        Progress::Done(r) => {
            s.result = r.encode();
            close_handle(s);
            s.phase = Phase::Report;
            StepReturn::Burst
        }
    }
}

// ── the heap ──
//
// Five buffers from the parameters (`Bufs`), so the heap is the manifest's
// `heap_per_param` rule: `HEAP_BASE`, plus `HEAP_PER_LINE` bytes for each
// pixel of `max_extent` (tag 1), `HEAP_PER_SOURCE_PX` for each of
// `max_source_width` (tag 2), and one for each of `input_bytes` (tag 6) and
// of `strip_bytes` (tag 8). The manifest states the same numbers, the
// `jpeg` variant's restated; the assertions below hold the rule over every
// buffer this file allocates, at every corner of the parameters' ranges
// (each buffer is linear in them, or the larger of two linear terms, so the
// corners bound the rest).

/// Per pixel of line: the row (3) and, where the build reads PNG, its own
/// strip line (3); the vertical accumulators (12), the dither error (6),
/// the region (4).
pub const HEAP_PER_LINE: usize = if strip_job::PNG { 28 } else { 25 };
/// Per pixel of source width: the widest PNG scanline, twice (16), where
/// the build reads PNG; a progressive JPEG's row of DC (1.5, as 2).
pub const HEAP_PER_SOURCE_PX: usize = if strip_job::PNG { 18 } else { 2 };
/// What does not grow: the inflate history where the build reads PNG, and
/// slack for the fixed terms and the allocator's headers and rounding.
pub const HEAP_BASE: usize = 256 + if strip_job::PNG { 32_768 + 2 } else { 0 };

/// The heap's rule, for the parameters.
pub const fn heap_rule(line: usize, src_w: usize, input: usize, strip: usize) -> usize {
    HEAP_BASE + HEAP_PER_LINE * line + HEAP_PER_SOURCE_PX * src_w + input + strip
}

/// What `module_new` takes from the heap for the parameters: each buffer
/// as the module allocator charges it (an 8-byte header; the request and a
/// 4-byte canary rounded up to 16).
pub const fn heap_need(line: usize, src_w: usize, input: usize, strip: usize) -> usize {
    const fn block(n: usize) -> usize {
        8 + (n + 4).div_ceil(16) * 16
    }
    block(input)
        + block(Bufs::bytes_for(line, src_w, strip))
        + block(Bufs::words_for(line) * 4)
        + block(Bufs::halves_for(line, src_w) * 2)
        + block(Bufs::region_for(line))
}

const _: () = {
    let lines = [1, 4096];
    let widths = [8, 65535];
    let inputs = [64, 32768];
    let strips = [6, 1_048_576];
    let mut i = 0;
    while i < 16 {
        let l = lines[i & 1];
        let w = widths[(i >> 1) & 1];
        let n = inputs[(i >> 2) & 1];
        let k = strips[i >> 3];
        assert!(
            heap_need(l, w, n, k) <= heap_rule(l, w, n, k),
            "raise the heap rule here and in the manifest"
        );
        i += 1;
    }
    // The PNG terms' crossover with JPEG's strip, inside the corners.
    assert!(heap_need(640, 4096, 2048, 30_720) <= heap_rule(640, 4096, 2048, 30_720));
    assert!(heap_need(480, 4096, 2048, 5760) <= heap_rule(480, 4096, 2048, 5760));
};

fluxor_rt::module_facts! {
    state: StripImageState,
    // `heap_per_param`'s base; the buffers come on top, by the parameters
    // (`heap_rule`). Larger parameters than the graph's heap holds fail
    // `module_new` cleanly.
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
        if state.is_null() || state_size < core::mem::size_of::<StripImageState>() {
            return -5;
        }
        core::ptr::write_bytes(state, 0, core::mem::size_of::<StripImageState>());
        let s = &mut *(state as *mut StripImageState);
        s.syscalls = syscalls as *const SyscallTable;
        let sys = &*s.syscalls;
        s.jobs_in = in_chan;
        s.pixels_out = out_chan;
        s.results_out = dev_channel_port(sys, 1, 1);
        s.handle = -1;
        // A `const`, so copied into place rather than staged on the stack.
        core::ptr::write(&mut s.job, Job::IDLE);
        core::ptr::write(&mut s.phase, Phase::Idle);

        params_def::set_defaults(s);
        let is_tlv =
            !params.is_null() && params_len >= 4 && *params == 0xFE && *params.add(1) == 0x01;
        if is_tlv {
            params_def::parse_tlv(s, params, params_len);
        }
        if in_chan < 0 || out_chan < 0 {
            log(sys, 1, b"[strip_image] E_PARAM: wire jobs and pixels");
            return -22;
        }

        let line = s.max_extent as usize;
        let src_w = s.max_source_width as usize;
        let strip = s.strip_bytes as usize;
        if strip < Bufs::strip_least(line) {
            log(
                sys,
                1,
                b"[strip_image] E_PARAM: strip_bytes holds less than two lines of max_extent",
            );
            return -22;
        }
        s.input_len = s.input_bytes as usize;
        s.bytes_len = Bufs::bytes_for(line, src_w, strip);
        s.words_len = Bufs::words_for(line);
        s.halves_len = Bufs::halves_for(line, src_w);
        s.region_len = Bufs::region_for(line);
        s.input = alloc_zeroed(sys, s.input_len);
        s.bytes = alloc_zeroed(sys, s.bytes_len);
        s.words = alloc_zeroed(sys, s.words_len * 4) as *mut u32;
        s.halves = alloc_zeroed(sys, s.halves_len * 2) as *mut i16;
        s.region = alloc_zeroed(sys, s.region_len);
        let short = s.input.is_null()
            || s.bytes.is_null()
            || s.words.is_null()
            || !(s.words as usize).is_multiple_of(4)
            || s.halves.is_null()
            || !(s.halves as usize).is_multiple_of(2)
            || s.region.is_null();
        if short {
            log(
                sys,
                1,
                b"[strip_image] refusing to construct: heap too small for these parameters",
            );
            return -12;
        }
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
        let s = &mut *(state as *mut StripImageState);
        if s.syscalls.is_null() {
            return StepReturn::error(-1);
        }
        match s.phase {
            Phase::Idle => {
                if take_job(s) {
                    s.phase = Phase::Run;
                    return StepReturn::Burst;
                }
                if s.phase == Phase::Report {
                    return StepReturn::Burst;
                }
                if s.jobs_ended && s.jbuf_len == 0 {
                    return StepReturn::Done;
                }
                StepReturn::Continue
            }
            Phase::Run => run_job(s),
            Phase::Report => {
                if !report(s) {
                    return StepReturn::Continue;
                }
                s.phase = Phase::Idle;
                StepReturn::Burst
            }
        }
    }
}

fluxor_rt::wasm_entry!();
