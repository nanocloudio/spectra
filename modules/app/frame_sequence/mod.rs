//! Frame sequencing PIC module: `VideoRaster` stills in, frames at a fixed
//! rate out.
//!
//! The stills-into-video stage (`codec` → `frame_sequence` → a video
//! encoder, rfc_encode §4.2, §4.3). Each frame its input completes is a
//! still, shown for `duration_ms` (or for exactly `frames_per_still` output
//! frames) at `fps_num / fps_den` output frames a second. Every output frame
//! is one whole region (`Header::whole`) of the still it shows.
//!
//! **Timing without drift.** With `duration_ms`, still `i` covers the time
//! `[i·D, (i+1)·D)` and output frame `k` falls at `k·1000·fps_den / fps_num`
//! ms; frame `k` shows the still whose interval holds that time. Frame and
//! still boundaries are compared as `k·1000·fps_den` against
//! `(i+1)·D·fps_num`, both exact integers, so a long slideshow never drifts.
//! A still shorter than one frame interval may get no frame; that is logged.
//! The output is not paced: it goes out as fast as the consumer takes it,
//! and the encoder after it takes the rate as its own parameter (raster
//! timestamps arrive with fluxor F5).
//!
//! **Assembly and faults** are `frame_select`'s: every region is placed into
//! a retained surface (`modules/common/raster_surface.rs`), and a refused
//! record is discarded and counted while the module resynchronises with
//! `find_header`.
//!
//! **End.** When the input hangs up, the last still's frames go out and the
//! module finishes, which hangs up its output.

#![cfg_attr(not(feature = "host-test"), no_std)]

use core::ffi::c_void;

use abi::contracts::video_raster as vr;
use abi::SyscallTable;
use fluxor_abi as abi;

use fluxor_rt::*;

#[path = "../../common/raster_surface.rs"]
pub mod raster_surface;

use raster_surface::SurfaceAssembler;

/// Input staging: one read's worth of raster bytes.
const IN_BUF: usize = 4096;
/// Largest single output write. A whole frame is streamed in pieces this
/// size; the content type is `Streamed`, so the consumer reads by the header.
const OUT_CHUNK: usize = 16384;
/// Largest surface edge any parameter may name.
const EDGE_MAX: u16 = 16384;

#[repr(C)]
struct FrameSequenceState {
    syscalls: *const SyscallTable,
    pixels_in: i32,
    pixels_out: i32,

    // ── parameters ──
    fps_num: u32,
    fps_den: u32,
    duration_ms: u32,
    frames_per_still: u32,
    max_width: u16,
    max_height: u16,

    // ── the retained surface ──
    surface: *mut u8,
    surface_cap: usize,
    asm: SurfaceAssembler,
    frames: vr::Frames,

    // ── sequencing ──
    /// Output frames still owed to the current still (`frames_per_still`).
    copies: u32,
    /// `k · 1000 · fps_den` for the next output frame `k`.
    clock: u64,
    /// `(i + 1) · duration_ms · fps_num` for the current still `i`.
    boundary: u64,
    /// Output frames sent.
    sent: u32,
    /// Stills that fell between two frames (logged once).
    skipped: u32,

    // ── output of one frame: `[header][surface]`, `emit_off` of
    //    `emit_len` bytes written ──
    emit_hdr: [u8; vr::HEADER],
    emit_len: u32,
    emit_off: u32,

    // ── input parsing ──
    in_buf: [u8; IN_BUF],
    in_len: u16,
    in_off: u16,
    hdr: [u8; vr::HEADER],
    hdr_len: u8,
    in_region: bool,
    region_last: bool,
    /// Scanning forward for a header after a fault.
    resync: bool,
    input_ended: bool,
    faults: u32,
}

mod params_def {
    use super::{p_u16, p_u32, FrameSequenceState};

    fluxor_rt::define_params! {
        FrameSequenceState;
        1, fps_num, u32, 30 => |s, d, len| {
            s.fps_num = p_u32(d, len, 0, 30);
        };
        2, fps_den, u32, 1 => |s, d, len| {
            s.fps_den = p_u32(d, len, 0, 1);
        };
        3, duration_ms, u32, 1000 => |s, d, len| {
            s.duration_ms = p_u32(d, len, 0, 1000);
        };
        4, frames_per_still, u32, 0 => |s, d, len| {
            s.frames_per_still = p_u32(d, len, 0, 0);
        };
        5, max_width, u16, 1920 => |s, d, len| {
            s.max_width = p_u16(d, len, 0, 1920);
        };
        6, max_height, u16, 1080 => |s, d, len| {
            s.max_height = p_u16(d, len, 0, 1080);
        };
    }
}

unsafe fn log(sys: &SyscallTable, level: u8, msg: &[u8]) {
    dev_log(sys, level, msg.as_ptr(), msg.len());
}

/// Count a refused record, logging the first, and start resynchronising.
unsafe fn fault(s: &mut FrameSequenceState) {
    if s.faults == 0 {
        log(
            &*s.syscalls,
            2,
            b"[frame_sequence] refused a raster record; resynchronising",
        );
    }
    s.faults = s.faults.saturating_add(1);
    s.frames.abandon();
    s.in_region = false;
    s.hdr_len = 0;
    s.resync = true;
}

/// Whether the current still owes another output frame.
fn owed(s: &FrameSequenceState) -> bool {
    if s.frames_per_still != 0 {
        s.copies > 0
    } else {
        // The next frame's time falls before this still's end.
        s.clock < s.boundary
    }
}

/// Account for one output frame of the current still.
fn take(s: &mut FrameSequenceState) {
    if s.frames_per_still != 0 {
        s.copies -= 1;
    } else {
        s.clock += 1000 * s.fps_den as u64;
    }
}

/// Admit one decoded header and begin its region. `Err` is a refused record.
unsafe fn begin_region(s: &mut FrameSequenceState) -> Result<(), ()> {
    let h = vr::Header::decode(&s.hdr).map_err(|_| ())?;
    let admitted = s.frames.admit(&h).map_err(|_| ())?;
    if admitted.new_surface || s.asm.surface().is_none() {
        let bpp = vr::bytes_per_pixel(h.format).ok_or(())? as u8;
        let len = s
            .asm
            .begin_surface(h.surface_w, h.surface_h, bpp, s.surface_cap)
            .map_err(|_| ())?;
        // A new surface starts black: damage before any band sees zeros.
        core::ptr::write_bytes(s.surface, 0, len as usize);
    }
    s.asm
        .begin_region(h.x, h.y, h.w, h.h, admitted.frame_start)
        .map_err(|_| ())?;
    s.in_region = true;
    s.region_last = h.is_last();
    s.hdr_len = 0;
    Ok(())
}

/// A still's last region is in: owe its frames, and stage the first.
unsafe fn frame_done(s: &mut FrameSequenceState) {
    if s.frames_per_still != 0 {
        s.copies = s.frames_per_still;
    } else {
        s.boundary += s.duration_ms as u64 * s.fps_num as u64;
    }
    if !owed(s) {
        if s.skipped == 0 {
            log(
                &*s.syscalls,
                2,
                b"[frame_sequence] a still shorter than one frame interval has no frame",
            );
        }
        s.skipped = s.skipped.saturating_add(1);
        return;
    }
    stage(s);
}

/// Stage one output frame of the current still.
unsafe fn stage(s: &mut FrameSequenceState) {
    take(s);
    let Some((w, h, _)) = s.asm.surface() else {
        return;
    };
    let Some((_, _, format)) = s.frames.surface() else {
        return;
    };
    // Header and length are valid: the surface was admitted.
    let hdr = vr::Header::whole(w, h, format);
    if hdr.write(&mut s.emit_hdr).is_none() {
        return;
    }
    s.emit_len = vr::HEADER as u32 + hdr.pixel_len() as u32;
    s.emit_off = 0;
    s.sent = s.sent.saturating_add(1);
}

/// Write as much of the staged frame as the output takes.
unsafe fn drain_emit(s: &mut FrameSequenceState) {
    let sys = &*s.syscalls;
    while s.emit_off < s.emit_len {
        let off = s.emit_off as usize;
        let (ptr, n) = if off < vr::HEADER {
            (s.emit_hdr.as_ptr().add(off), vr::HEADER - off)
        } else {
            let at = off - vr::HEADER;
            let left = s.emit_len as usize - off;
            (s.surface.add(at) as *const u8, left.min(OUT_CHUNK))
        };
        // A ring refuses a write it cannot hold whole, so offer no more than
        // it takes now (a negative answer: no limit known, offer all).
        let room = dev_channel_writable(sys, s.pixels_out);
        let n = if room < 0 { n } else { n.min(room as usize) };
        if n == 0 {
            return;
        }
        let w = (sys.channel_write)(s.pixels_out, ptr, n);
        if w <= 0 {
            return;
        }
        s.emit_off += w as u32;
        if (w as usize) < n {
            return;
        }
    }
}

/// Parse buffered input until a frame is staged or the buffer is used.
unsafe fn parse_input(s: &mut FrameSequenceState) {
    let surface = core::slice::from_raw_parts_mut(s.surface, s.surface_cap);
    while (s.in_off as usize) < s.in_len as usize && s.emit_off >= s.emit_len {
        let data = &s.in_buf[s.in_off as usize..s.in_len as usize];
        if s.resync {
            // Scan for the current surface's header (or any magic before
            // the first surface); keep a possible partial match buffered.
            let at = match s.frames.surface() {
                Some((w, h, f)) => vr::find_header(data, w, h, f),
                None => data.windows(vr::MAGIC.len()).position(|m| m == vr::MAGIC),
            };
            match at {
                Some(at) => {
                    s.in_off += at as u16;
                    s.resync = false;
                }
                None => {
                    let keep = data.len().min(vr::HEADER - 1);
                    s.in_off += (data.len() - keep) as u16;
                    if keep == data.len() {
                        // Fewer bytes than a header: wait for more.
                        break;
                    }
                }
            }
            continue;
        }
        if s.in_region {
            let used = s.asm.write(surface, data);
            s.in_off += used as u16;
            if s.asm.remaining() == 0 {
                s.in_region = false;
                if s.region_last {
                    frame_done(s);
                }
            }
            continue;
        }
        let need = vr::HEADER - s.hdr_len as usize;
        let n = need.min(data.len());
        let at = s.hdr_len as usize;
        s.hdr[at..at + n].copy_from_slice(&data[..n]);
        s.hdr_len += n as u8;
        s.in_off += n as u16;
        if s.hdr_len as usize == vr::HEADER && begin_region(s).is_err() {
            // Discard the refused header's first byte and scan from the next,
            // as far back as this buffer still holds.
            s.in_off -= (vr::HEADER as u16 - 1).min(s.in_off);
            fault(s);
        }
    }
    if s.in_off == s.in_len {
        s.in_off = 0;
        s.in_len = 0;
    } else if s.in_off > 0 && s.resync {
        // Keep the unscanned tail at the front for the next read.
        let (o, l) = (s.in_off as usize, s.in_len as usize);
        s.in_buf.copy_within(o..l, 0);
        s.in_len = (l - o) as u16;
        s.in_off = 0;
    }
}

fluxor_rt::module_facts! {
    state: FrameSequenceState,
    // One 1920×1080 RGBA8 surface at the defaults (~8 MiB). Larger
    // parameters fail `module_new` cleanly when the heap cannot hold them.
    arena: 16 * 1024 * 1024,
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
        if state.is_null() || state_size < core::mem::size_of::<FrameSequenceState>() {
            return -5;
        }
        core::ptr::write_bytes(state, 0, core::mem::size_of::<FrameSequenceState>());
        let s = &mut *(state as *mut FrameSequenceState);
        s.syscalls = syscalls as *const SyscallTable;
        let sys = &*s.syscalls;
        s.pixels_in = in_chan;
        s.pixels_out = out_chan;

        params_def::set_defaults(s);
        let is_tlv =
            !params.is_null() && params_len >= 4 && *params == 0xFE && *params.add(1) == 0x01;
        if is_tlv {
            params_def::parse_tlv(s, params, params_len);
        }
        if s.fps_num == 0
            || s.fps_den == 0
            || (s.duration_ms == 0 && s.frames_per_still == 0)
            || s.max_width == 0
            || s.max_height == 0
            || s.max_width > EDGE_MAX
            || s.max_height > EDGE_MAX
        {
            log(sys, 1, b"[frame_sequence] E_PARAM");
            return -22;
        }

        // The format is unknown until the first region: 4 bytes a pixel.
        s.surface_cap = s.max_width as usize * s.max_height as usize * 4;
        s.surface = (sys.heap_alloc)(s.surface_cap as u32);
        if s.surface.is_null() {
            log(
                sys,
                1,
                b"[frame_sequence] refusing to construct: heap too small for max_width x max_height",
            );
            return -12;
        }
        core::ptr::write(&mut s.asm, SurfaceAssembler::new());
        core::ptr::write(&mut s.frames, vr::Frames::new(s.max_width, s.max_height));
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
        let s = &mut *(state as *mut FrameSequenceState);
        if s.syscalls.is_null() {
            return StepReturn::error(-1);
        }
        let sys = &*s.syscalls;

        drain_emit(s);
        if s.emit_off < s.emit_len {
            return StepReturn::Continue;
        }
        if owed(s) {
            // The current still's next frame; input waits, since the next
            // still would overwrite the surface.
            stage(s);
            drain_emit(s);
            return StepReturn::Burst;
        }
        if s.input_ended {
            return StepReturn::Done;
        }

        // `None`: no read this step (the buffer still held unparsed bytes).
        let mut read = None;
        if s.in_off == 0 && (s.in_len as usize) < IN_BUF {
            let at = s.in_len as usize;
            let n = (sys.channel_read)(s.pixels_in, s.in_buf.as_mut_ptr().add(at), IN_BUF - at);
            if n > 0 {
                s.in_len += n as u16;
            }
            read = Some(n);
        }
        let before = (s.in_len, s.in_off);
        parse_input(s);
        if s.emit_off < s.emit_len {
            drain_emit(s);
            return StepReturn::Burst;
        }
        // Input has ended when a read found nothing, the producer has hung up,
        // and what is buffered can make no more progress (empty, or the tail
        // of a resynchronising scan shorter than a header).
        let stuck = s.in_len == 0 || (s.in_len, s.in_off) == before;
        let empty_read = matches!(read, Some(n) if n <= 0);
        if empty_read && stuck && stream_status(sys, s.pixels_in) != StreamStatus::Open {
            if s.in_region || s.hdr_len != 0 || s.frames.in_frame() {
                log(
                    sys,
                    2,
                    b"[frame_sequence] input ended inside a still; it is dropped",
                );
            }
            s.input_ended = true;
            return StepReturn::Done;
        }
        StepReturn::Continue
    }
}

// The browser runtime's entry points (`module_init_wasm` and
// `module_step_wasm`), wrapping the ABI entries above.
fluxor_rt::wasm_entry!();
