//! HEVC encoder PIC module: `VideoRaster` frames in, the fluxor encoded-media
//! record stream (`abi::contracts::encoded`) out, HEVC Main, 8-bit 4:2:0,
//! IDR and low-delay P pictures.
//!
//! Produced under the `hevc_enc` clean room (`.context/clean_room/hevc_enc/`;
//! released specification `spec/hevc_enc_r03_released.md`, cited below as
//! "spec r02"). The encoder is the shared core `modules/common/hevc_enc.rs`
//! (its header carries the provenance table); this file is the fluxor
//! wrapper:
//!
//! * **`pixels`** (in[0], VideoRaster): bands or damage regions, RGB565 or
//!   RGBA8, assembled into a retained surface (`modules/common/
//!   raster_surface.rs`) through the contract's `Header` and `Frames`. A
//!   whole frame is the encoder's input [spec r03 §3.1]; input is not read
//!   while a frame is being coded or its unit written.
//! * **`control`** (in[1], optional): positioned control records
//!   [spec r03 §2.1, §11]. Frame `n` waits until the control stream has
//!   passed `n`, so the records applying to each frame are a function of the
//!   inputs alone. The spec fixes only their meaning; their wire form is
//!   meant to be fluxor's `EncodeControl` contract (rfc_encode F6), which
//!   does not exist yet, so this module reads the interim form below (the
//!   same as `encode_h264`'s) and the port is an `OctetStream`.
//! * **`encoded`** (out[0], VideoEncoded): `STREAM` (codec H.265, Annex B or
//!   length-prefixed with the hvcC), one `UNIT` per frame (`KEY` on IDR
//!   pictures), fragmented at NAL boundaries [spec r03 §4.6], and `END`
//!   when `pixels` ends.
//!
//! **Interim control record** (16 bytes, little-endian):
//!
//! ```text
//! [0]      kind   1 force key (the frame is an IDR picture), 2 set
//!                 bitrate, 3 set frame rate, 4 horizon
//! [1..4]   0
//! [4..8]   n      u32: the input frame index the record applies at
//! [8..12]  a      u32: bitrate (bit/s), or the frame rate's numerator
//! [12..16] b      u32: the frame rate's denominator
//! ```
//!
//! Work is bounded: each step runs about `STEP_UNITS` work units of the
//! core (one CU-coding alternative at most past the budget: the decisions
//! suspend between alternatives, §14.2 and release condition C-4), which
//! never changes the bytes [spec r03 §14.2].

#![cfg_attr(not(feature = "host-test"), no_std)]

use core::ffi::c_void;

use abi::contracts::encoded as enc;
use abi::contracts::video_raster as vr;
use abi::SyscallTable;
use fluxor_abi as abi;

use fluxor_rt::*;

#[path = "../../common/hevc_enc.rs"]
pub mod hevc_enc;
#[path = "../../common/raster_surface.rs"]
pub mod raster_surface;

use hevc_enc::colour::{Matrix, Range};
use hevc_enc::decide::Unit;
use hevc_enc::loopfilter::SaoCtb;
use hevc_enc::{
    au_capacity, Bufs, Caps, Config, Encoder, Fragmenter, FrameError, FrameInfo, Latency, Packing,
    Preset, Primaries, RateControl, Status, Transfer, MAX_NALS,
};
use raster_surface::SurfaceAssembler;

/// Input staging: one read's worth of raster bytes.
const IN_BUF: usize = 4096;
/// Output records waiting for the channel.
const OUTBOX: usize = 16 * 1024;
/// One control record.
const CTL_REC: usize = 16;
/// Core work units per step (a unit is about a thousand luma samples of
/// prediction and measurement, a few microseconds on bcm2712): within the
/// 2 ms step budget of rfc_encode §4.4 with one CU coding of slack
/// [spec r03 §14.2, release condition C-4].
const STEP_UNITS: u32 = 192;
/// `gop` "not set": the latency's default [spec r03 §2.2].
const GOP_AUTO: u32 = u32::MAX;

/// Control kinds of the interim record.
const CTL_FORCE_KEY: u8 = 1;
const CTL_BITRATE: u8 = 2;
const CTL_RATE: u8 = 3;
const CTL_HORIZON: u8 = 4;

#[repr(C)]
struct State {
    syscalls: *const SyscallTable,
    pixels_in: i32,
    encoded_out: i32,
    control_in: i32,

    // ── parameters [spec r03 §2.2] ──
    preset: u8,
    rate_control: u8,
    qp_i: u8,
    qp_p: u8,
    qp_min: u8,
    qp_max: u8,
    latency: u8,
    packing: u8,
    matrix: u8,
    range: u8,
    primaries: u8,
    transfer: u8,
    level: u8,
    _pad0: [u8; 3],
    bitrate: u32,
    max_bitrate: u32,
    buffer_size: u32,
    gop: u32,
    intra_refresh: u32,
    slice_max_bytes: u32,
    max_payload: u32,
    fps_num: u16,
    fps_den: u16,
    max_width: u16,
    max_height: u16,

    // ── heap buffers ──
    rgb: *mut u8,
    rgb_cap: usize,
    caps: Caps,
    pics: *mut u8,
    pics_len: usize,
    lev: *mut i16,
    units: *mut Unit,
    sao: *mut SaoCtb,
    au: *mut u8,
    au_len: usize,
    /// Slice RBSP scratch (slice cap only), as large as `au`.
    rbsp: *mut u8,
    rbsp_len: usize,

    enc: Encoder,

    // ── input ──
    asm: SurfaceAssembler,
    frames: vr::Frames,
    in_buf: [u8; IN_BUF],
    in_len: u16,
    in_off: u16,
    hdr: [u8; vr::HEADER],
    hdr_len: u8,
    in_region: bool,
    region_last: bool,
    /// Bytes of a refused region still to skip.
    skip: u32,
    /// The frame in progress is being discarded [spec r03 §2.1, §3.1].
    drop_frame: bool,
    /// The last complete frame's surface: `(w, h, rgba)`.
    surface: Option<(u16, u16, bool)>,
    frame_pending: bool,
    input_ended: bool,
    failed: bool,
    faults: u32,
    /// Index of the next frame to be coded [spec r03 §2.1].
    next_n: u32,

    // ── control ──
    ctl_buf: [u8; CTL_REC],
    ctl_len: u8,
    /// A record beyond `next_n`, held (it proves the stream has passed).
    held: Option<[u8; CTL_REC]>,
    /// A horizon at `next_n` arrived.
    horizon_at_next: bool,
    ctl_ended: bool,

    // ── output ──
    encoding: bool,
    info: FrameInfo,
    emitting: bool,
    frag: Fragmenter,
    /// The fragment being written: `[start, end)` of the AU, and how much of
    /// it is out.
    cur: Option<(usize, usize)>,
    cur_off: usize,
    cur_first: bool,
    /// The unit going out starts a stream: its `STREAM` record first.
    need_stream: bool,
    stream_open: bool,
    end_queued: bool,
    out: [u8; OUTBOX],
    out_len: usize,
    out_sent: usize,
}

mod params_def {
    use super::{p_u16, p_u32, p_u8, State};

    fluxor_rt::define_params! {
        State;
        1, preset, u8, 1, enum { fast = 0, balanced = 1 } => |s, d, len| {
            s.preset = p_u8(d, len, 0, 1);
        };
        // [spec r03 §10].
        2, rate_control, u8, 0, enum { cqp = 0, cbr = 1, vbr = 2 } => |s, d, len| {
            s.rate_control = p_u8(d, len, 0, 0);
        };
        3, qp_i, u8, 24, range 0..=51 => |s, d, len| {
            s.qp_i = p_u8(d, len, 0, 24);
        };
        4, bitrate, u32, 0, range 0..=960000000 => |s, d, len| {
            s.bitrate = p_u32(d, len, 0, 0);
        };
        5, max_bitrate, u32, 0, range 0..=960000000 => |s, d, len| {
            s.max_bitrate = p_u32(d, len, 0, 0);
        };
        6, buffer_size, u32, 0, range 0..=960000000 => |s, d, len| {
            s.buffer_size = p_u32(d, len, 0, 0);
        };
        7, qp_min, u8, 10, range 0..=51 => |s, d, len| {
            s.qp_min = p_u8(d, len, 0, 10);
        };
        8, qp_max, u8, 51, range 0..=51 => |s, d, len| {
            s.qp_max = p_u8(d, len, 0, 51);
        };
        // 4294967295: the latency's default (300 offline, 0 low); 0 no
        // periodic IDR, 1 every picture IDR (r01's stream) [spec r03 §4.1].
        9, gop, u32, 4294967295 => |s, d, len| {
            s.gop = p_u32(d, len, 0, super::GOP_AUTO);
        };
        // 0, or the refresh sweep period 2 … 4096 frames (needs `gop = 0`)
        // [spec r03 §11.1].
        10, intra_refresh, u32, 0, range 0..=4096 => |s, d, len| {
            s.intra_refresh = p_u32(d, len, 0, 0);
        };
        11, latency, u8, 0, enum { offline = 0, low = 1 } => |s, d, len| {
            s.latency = p_u8(d, len, 0, 0);
        };
        // 0, or the slice byte cap 64 … 65535 [spec r03 §6.2].
        12, slice_max_bytes, u32, 0, range 0..=65535 => |s, d, len| {
            s.slice_max_bytes = p_u32(d, len, 0, 0);
        };
        13, packing, u8, 0, enum { annexb = 0, length = 1 } => |s, d, len| {
            s.packing = p_u8(d, len, 0, 0);
        };
        14, fps_num, u16, 30, range 1..=65535 => |s, d, len| {
            s.fps_num = p_u16(d, len, 0, 30);
        };
        15, fps_den, u16, 1, range 1..=65535 => |s, d, len| {
            s.fps_den = p_u16(d, len, 0, 1);
        };
        16, matrix, u8, 1, enum { bt601 = 0, bt709 = 1 } => |s, d, len| {
            s.matrix = p_u8(d, len, 0, 1);
        };
        17, range, u8, 0, enum { limited = 0, full = 1 } => |s, d, len| {
            s.range = p_u8(d, len, 0, 0);
        };
        18, primaries, u8, 0, enum { bt709 = 0, bt601 = 1, unspecified = 2 } => |s, d, len| {
            s.primaries = p_u8(d, len, 0, 0);
        };
        19, transfer, u8, 0, enum { bt709 = 0, bt601 = 1, srgb = 2, unspecified = 3 } => |s, d, len| {
            s.transfer = p_u8(d, len, 0, 0);
        };
        // 0: `auto`; else a general_level_idc of Table 5-1 (30 … 186).
        20, level, u8, 0, range 0..=186 => |s, d, len| {
            s.level = p_u8(d, len, 0, 0);
        };
        21, max_payload, u32, 65518, range 64..=65518 => |s, d, len| {
            s.max_payload = p_u32(d, len, 0, 65518);
        };
        // The largest surface the heap is sized for (not a spec parameter;
        // it changes no byte).
        22, max_width, u16, 1920, range 2..=8192 => |s, d, len| {
            s.max_width = p_u16(d, len, 0, 1920);
        };
        23, max_height, u16, 1080, range 2..=8192 => |s, d, len| {
            s.max_height = p_u16(d, len, 0, 1080);
        };
        // [spec r03 §2.2]: `cqp`'s QP of P pictures (added in r02, after
        // the r01 ids).
        24, qp_p, u8, 26, range 0..=51 => |s, d, len| {
            s.qp_p = p_u8(d, len, 0, 26);
        };
    }
}

impl State {
    /// The core's configuration, or `None` for a value outside its domain.
    fn config(&self) -> Option<Config> {
        let mut c = Config::defaults();
        c.preset = match self.preset {
            0 => Preset::Fast,
            1 => Preset::Balanced,
            _ => return None,
        };
        c.rate_control = match self.rate_control {
            0 => RateControl::Cqp,
            1 => RateControl::Cbr,
            2 => RateControl::Vbr,
            _ => return None,
        };
        c.qp_i = self.qp_i;
        c.qp_p = self.qp_p;
        c.bitrate = self.bitrate;
        c.max_bitrate = self.max_bitrate;
        c.buffer_size = self.buffer_size;
        c.qp_min = self.qp_min;
        c.qp_max = self.qp_max;
        c.gop = if self.gop == GOP_AUTO {
            None
        } else {
            Some(self.gop)
        };
        c.intra_refresh = self.intra_refresh;
        c.latency = match self.latency {
            0 => Latency::Offline,
            1 => Latency::Low,
            _ => return None,
        };
        c.slice_max_bytes = self.slice_max_bytes;
        c.packing = match self.packing {
            0 => Packing::AnnexB,
            1 => Packing::Length,
            _ => return None,
        };
        c.fps_num = self.fps_num as u32;
        c.fps_den = self.fps_den as u32;
        c.matrix = match self.matrix {
            0 => Matrix::Bt601,
            1 => Matrix::Bt709,
            _ => return None,
        };
        c.range = match self.range {
            0 => Range::Limited,
            1 => Range::Full,
            _ => return None,
        };
        c.primaries = match self.primaries {
            0 => Primaries::Bt709,
            1 => Primaries::Bt601,
            2 => Primaries::Unspecified,
            _ => return None,
        };
        c.transfer = match self.transfer {
            0 => Transfer::Bt709,
            1 => Transfer::Bt601,
            2 => Transfer::Srgb,
            3 => Transfer::Unspecified,
            _ => return None,
        };
        c.level = self.level;
        c.max_payload = self.max_payload;
        Some(c)
    }
}

unsafe fn log(sys: &SyscallTable, level: u8, msg: &[u8]) {
    dev_log(sys, level, msg.as_ptr(), msg.len());
}

/// Allocate `n` zeroed bytes from the module heap, or null.
unsafe fn alloc_zeroed(sys: &SyscallTable, n: usize, align: usize) -> *mut u8 {
    if n == 0 || n > u32::MAX as usize {
        return core::ptr::null_mut();
    }
    let p = (sys.heap_alloc)(n as u32);
    if p.is_null() || !(p as usize).is_multiple_of(align) {
        return core::ptr::null_mut();
    }
    core::ptr::write_bytes(p, 0, n);
    p
}

/// A terminal fault: log it, stop reading, and close the stream.
unsafe fn fail(s: &mut State, msg: &[u8]) {
    if !s.failed {
        log(&*s.syscalls, 1, msg);
    }
    s.failed = true;
}

/// Count a non-terminal fault [spec r03 §2.1]: the frame is discarded.
unsafe fn fault(s: &mut State, msg: &[u8]) {
    s.faults = s.faults.saturating_add(1);
    log(&*s.syscalls, 2, msg);
}

// ── output ────────────────────────────────────────────────────────────────

/// Write as much of the outbox as the channel takes.
unsafe fn drain(s: &mut State) {
    let sys = &*s.syscalls;
    if s.out_sent < s.out_len {
        let want = s.out_len - s.out_sent;
        let room = dev_channel_writable(sys, s.encoded_out);
        let n = if room < 0 {
            want
        } else {
            want.min(room as usize)
        };
        if n > 0 {
            let w = (sys.channel_write)(s.encoded_out, s.out.as_ptr().add(s.out_sent), n);
            if w > 0 {
                s.out_sent += w as usize;
            }
        }
    }
    if s.out_sent == s.out_len {
        s.out_sent = 0;
        s.out_len = 0;
    } else if s.out_sent > OUTBOX / 2 {
        // Compact (byte by byte: no `copy_within` in a PIC path).
        let n = s.out_len - s.out_sent;
        for i in 0..n {
            s.out[i] = s.out[s.out_sent + i];
        }
        s.out_len = n;
        s.out_sent = 0;
    }
}

/// Queue the frame's `STREAM` record when it starts a stream
/// [spec r03 §2.3, §2.4]. False when the outbox lacks room (retry later).
fn queue_stream(s: &mut State) -> bool {
    let mut cfg = [0u8; 320];
    let (packing, clen) = match s.enc.config().packing {
        Packing::AnnexB => (enc::PACKING_ANNEXB, 0),
        Packing::Length => match s.enc.hvcc(&mut cfg) {
            Some(n) => (enc::PACKING_LENGTH_PREFIXED, n),
            None => return false,
        },
    };
    let need = enc::STREAM_HEADER + clen;
    if OUTBOX - s.out_len < need {
        return false;
    }
    let at = s.out_len;
    match enc::write_stream(
        &mut s.out[at..],
        enc::CODEC_H265,
        packing,
        0,
        90_000,
        &cfg[..clen],
    ) {
        Some(n) => {
            s.out_len += n;
            s.stream_open = true;
            true
        }
        None => false,
    }
}

/// Move the access unit's fragments into the outbox as room allows
/// [spec r03 §4.6]. True when the whole unit is queued.
unsafe fn fill(s: &mut State) -> bool {
    if s.need_stream {
        if !queue_stream(s) {
            return false;
        }
        s.need_stream = false;
    }
    let mut nal_ends = [0u32; MAX_NALS];
    let nn = s.info.nals.min(MAX_NALS);
    nal_ends[..nn].copy_from_slice(&s.enc.nal_ends()[..nn]);
    let ends = &nal_ends[..nn];
    let au = core::slice::from_raw_parts(s.au, s.info.au_len);
    let max = s.max_payload as usize;
    loop {
        let (a, b) = match s.cur {
            Some(f) => f,
            None => match s.frag.next(ends, max) {
                Some(f) => {
                    s.cur = Some(f);
                    s.cur_off = usize::MAX;
                    f
                }
                None => return true,
            },
        };
        if s.cur_off == usize::MAX {
            // The header: KEY on an IDR unit's first fragment [spec r03
            // §2.3], CONTINUES on every fragment but the last.
            if OUTBOX - s.out_len < enc::UNIT_HEADER {
                return false;
            }
            let mut peek = s.frag;
            let last = peek.next(ends, max).is_none();
            let mut flags = 0u8;
            if s.cur_first && s.info.idr {
                flags |= enc::FLAG_KEY;
            }
            if !last {
                flags |= enc::FLAG_CONTINUES;
            }
            s.cur_first = false;
            let at = s.out_len;
            let _ = enc::write_unit_header(
                &mut s.out[at..at + enc::UNIT_HEADER],
                flags,
                (b - a) as u32,
                s.info.pts,
                0,
            );
            s.out_len += enc::UNIT_HEADER;
            s.cur_off = a;
        }
        let room = OUTBOX - s.out_len;
        if room == 0 {
            return false;
        }
        let n = room.min(b - s.cur_off);
        let at = s.out_len;
        s.out[at..at + n].copy_from_slice(&au[s.cur_off..s.cur_off + n]);
        s.out_len += n;
        s.cur_off += n;
        if s.cur_off == b {
            s.cur = None;
        }
    }
}

// ── control [spec r03 §2.1, §11] ─────────────────────────────────────────

fn rec_n(r: &[u8; CTL_REC]) -> u32 {
    u32::from_le_bytes([r[4], r[5], r[6], r[7]])
}

fn rec_u32(r: &[u8; CTL_REC], at: usize) -> u32 {
    u32::from_le_bytes([r[at], r[at + 1], r[at + 2], r[at + 3]])
}

/// Apply a record to the next frame to be coded.
fn apply(s: &mut State, r: &[u8; CTL_REC]) {
    match r[0] {
        CTL_FORCE_KEY => s.enc.force_key(),
        CTL_BITRATE => s.enc.set_bitrate(rec_u32(r, 8)),
        CTL_RATE => s.enc.set_frame_rate(rec_u32(r, 8), rec_u32(r, 12)),
        _ => {}
    }
}

/// Take one parsed record: apply it, hold it, or note a horizon.
fn take_record(s: &mut State, r: [u8; CTL_REC]) {
    let n = rec_n(&r);
    if n > s.next_n {
        s.held = Some(r);
    } else if r[0] == CTL_HORIZON {
        if n == s.next_n {
            s.horizon_at_next = true;
        }
    } else {
        // At `next_n`, or late: applies at the next frame to be coded.
        apply(s, &r);
    }
}

/// Read control records until one is held or the channel is empty.
unsafe fn pump_control(s: &mut State) {
    if s.control_in < 0 || s.ctl_ended {
        return;
    }
    // A held record whose frame has come.
    if let Some(r) = s.held {
        if rec_n(&r) > s.next_n {
            return;
        }
        s.held = None;
        take_record(s, r);
    }
    let sys = &*s.syscalls;
    while s.held.is_none() {
        let at = s.ctl_len as usize;
        let n = (sys.channel_read)(s.control_in, s.ctl_buf.as_mut_ptr().add(at), CTL_REC - at);
        if n <= 0 {
            if at == 0 && stream_status(sys, s.control_in) != StreamStatus::Open {
                s.ctl_ended = true;
            }
            return;
        }
        s.ctl_len += n as u8;
        if s.ctl_len as usize == CTL_REC {
            s.ctl_len = 0;
            let r = s.ctl_buf;
            take_record(s, r);
        }
    }
}

/// Whether the control stream has passed `next_n` [spec r03 §2.1].
fn control_passed(s: &State) -> bool {
    s.control_in < 0 || s.ctl_ended || s.held.is_some() || s.horizon_at_next
}

// ── input ─────────────────────────────────────────────────────────────────

/// Admit one region header.
unsafe fn begin_region(s: &mut State) -> Result<(), ()> {
    let h = vr::Header::decode(&s.hdr).map_err(|_| ())?;
    s.hdr_len = 0;
    let len = h.pixel_len();
    let admitted = match s.frames.admit(&h) {
        Ok(a) => a,
        Err(_) => {
            // A refused region: skip its pixels and drop its frame, which
            // ends at its region flagged last (the contract abandons the
            // frame, so its later regions are refused too and must not
            // count as frames of their own).
            if !s.drop_frame {
                fault(s, b"[encode_hevc] raster region refused; frame discarded");
            }
            s.skip = len.min(u32::MAX as u64) as u32;
            s.drop_frame = true;
            s.region_last = h.is_last();
            if s.skip == 0 {
                region_done(s);
            }
            return Ok(());
        }
    };
    if admitted.frame_start {
        s.drop_frame = false;
    }
    s.region_last = admitted.last;
    let rgba = h.format == vr::FORMAT_RGBA8;
    let bpp = if rgba { 4 } else { 2 };
    // A frame needs the retained surface of its geometry: the contract's
    // `new_surface` compares with the last ADMITTED region, which may have
    // been a discarded one, so ask the assembler what it holds.
    let held = s.asm.surface() == Some((h.surface_w, h.surface_h, bpp));
    if admitted.frame_start && (admitted.new_surface || !held) {
        if h.is_damage() {
            // [spec r03 §3.1]: a damage frame needs a retained surface of
            // its geometry.
            s.drop_frame = true;
        } else if s
            .asm
            .begin_surface(h.surface_w, h.surface_h, bpp, s.rgb_cap)
            .is_err()
        {
            s.drop_frame = true;
        }
    }
    if s.drop_frame {
        s.skip = len.min(u32::MAX as u64) as u32;
        return Ok(());
    }
    if s.asm
        .begin_region(h.x, h.y, h.w, h.h, admitted.frame_start)
        .is_err()
    {
        s.drop_frame = true;
        s.skip = len.min(u32::MAX as u64) as u32;
        return Ok(());
    }
    s.surface = Some((h.surface_w, h.surface_h, rgba));
    s.in_region = true;
    Ok(())
}

/// A region (or skipped region) finished.
unsafe fn region_done(s: &mut State) {
    if s.region_last {
        if s.drop_frame {
            fault(s, b"[encode_hevc] frame discarded");
            // [spec r03 §2.1]: a refused frame still steps the clock.
            s.enc.refuse_frame();
            s.next_n = s.next_n.wrapping_add(1);
            s.drop_frame = false;
        } else {
            s.frame_pending = true;
        }
    }
}

/// Parse buffered input until a frame completes.
unsafe fn parse_input(s: &mut State) {
    let surface = core::slice::from_raw_parts_mut(s.rgb, s.rgb_cap);
    while (s.in_off as usize) < s.in_len as usize && !s.frame_pending && !s.failed {
        let data = &s.in_buf[s.in_off as usize..s.in_len as usize];
        if s.skip > 0 {
            let n = (s.skip as usize).min(data.len());
            s.skip -= n as u32;
            s.in_off += n as u16;
            if s.skip == 0 {
                region_done(s);
            }
            continue;
        }
        if s.in_region {
            let used = s.asm.write(surface, data);
            s.in_off += used as u16;
            if s.asm.remaining() == 0 {
                s.in_region = false;
                region_done(s);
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
            fail(
                s,
                b"[encode_hevc] E_PAYLOAD: malformed raster record; the stream ends here",
            );
        }
    }
    if s.in_off == s.in_len {
        s.in_off = 0;
        s.in_len = 0;
    }
}

/// What one read of the input produced.
enum Pump {
    Frame,
    Ended,
    Idle,
    Progress,
}

unsafe fn pump_input(s: &mut State) -> Pump {
    let sys = &*s.syscalls;
    let mut read = None;
    if s.in_len == 0 {
        let n = (sys.channel_read)(s.pixels_in, s.in_buf.as_mut_ptr(), IN_BUF);
        if n > 0 {
            s.in_len = n as u16;
        }
        read = Some(n);
    }
    let before = (s.in_off, s.in_len);
    parse_input(s);
    if s.frame_pending {
        return Pump::Frame;
    }
    // Input has ended when a read found nothing, the producer has hung up,
    // and nothing is buffered.
    let empty_read = matches!(read, Some(n) if n <= 0);
    if empty_read && s.in_len == 0 && stream_status(sys, s.pixels_in) != StreamStatus::Open {
        if s.in_region || s.hdr_len != 0 || s.skip != 0 || s.frames.in_frame() {
            log(
                sys,
                2,
                b"[encode_hevc] input ended inside a frame; it is discarded",
            );
        }
        return Pump::Ended;
    }
    if (s.in_off, s.in_len) != before || matches!(read, Some(n) if n > 0) {
        Pump::Progress
    } else {
        Pump::Idle
    }
}

/// Queue `END` once [spec r03 §2.3]: only after a `STREAM` (an encoded
/// stream with no frames has no description to end).
fn queue_end(s: &mut State) -> bool {
    if s.stream_open {
        if s.out_len == OUTBOX {
            return false;
        }
        let at = s.out_len;
        if let Some(n) = enc::write_end(&mut s.out[at..]) {
            s.out_len += n;
        }
    }
    s.end_queued = true;
    true
}

unsafe fn bufs<'a>(s: &State) -> Bufs<'a> {
    let c = s.caps;
    Bufs {
        rgb: core::slice::from_raw_parts(s.rgb, s.rgb_cap),
        pics: core::slice::from_raw_parts_mut(s.pics, s.pics_len),
        lev: core::slice::from_raw_parts_mut(s.lev, c.pic),
        units: core::slice::from_raw_parts_mut(s.units, c.units),
        sao: core::slice::from_raw_parts_mut(s.sao, c.ctbs),
        au: core::slice::from_raw_parts_mut(s.au, s.au_len),
        rbsp: if s.rbsp.is_null() {
            &mut []
        } else {
            core::slice::from_raw_parts_mut(s.rbsp, s.rbsp_len)
        },
    }
}

fluxor_rt::module_facts! {
    state: State,
    // At the 1920x1080 default [spec r03 §14.1]: the RGBA surface (7.9 MiB),
    // four picture slots when P pictures are possible (source, previous
    // source, reconstruction, decoded picture = the reference: 11.9 MiB;
    // three with `gop = 1`), 16-bit levels (5.9 MiB), per-4x4 units and
    // per-CTB SAO (1.3 MiB) and the access unit at level 4's cap (0.8 MiB):
    // ~28 MiB. Larger surfaces fail `module_new` cleanly when the heap
    // cannot hold them; a stream whose cap needs a larger access unit grows
    // it at its first frame (§14.1, D-64).
    arena: 34 * 1024 * 1024,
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
        if state.is_null() || state_size < core::mem::size_of::<State>() {
            return -5;
        }
        core::ptr::write_bytes(state, 0, core::mem::size_of::<State>());
        let s = &mut *(state as *mut State);
        s.syscalls = syscalls as *const SyscallTable;
        let sys = &*s.syscalls;
        s.pixels_in = in_chan;
        s.encoded_out = out_chan;
        s.control_in = dev_channel_port(sys, 0, 1);

        params_def::set_defaults(s);
        let is_tlv =
            !params.is_null() && params_len >= 4 && *params == 0xFE && *params.add(1) == 0x01;
        if is_tlv {
            params_def::parse_tlv(s, params, params_len);
        }
        let edges_ok = (2..=8192).contains(&s.max_width) && (2..=8192).contains(&s.max_height);
        let cfg = match s.config() {
            Some(c) if edges_ok => c,
            _ => {
                log(sys, 1, b"[encode_hevc] E_PARAM");
                return -22;
            }
        };
        let caps = Caps::new(s.max_width as u32, s.max_height as u32);
        let au_len = au_capacity(&cfg, s.max_width as u32, s.max_height as u32);
        let enc = match Encoder::new(cfg, caps) {
            Ok(e) => e,
            Err(_) => {
                log(
                    sys,
                    1,
                    b"[encode_hevc] E_PARAM: configuration refused (spec r03 2.2)",
                );
                return -22;
            }
        };
        core::ptr::write(&mut s.enc, enc);

        s.rgb_cap = s.max_width as usize * s.max_height as usize * 4;
        s.caps = caps;
        s.au_len = au_len;
        s.rgb = alloc_zeroed(sys, s.rgb_cap, 1);
        s.pics_len = Caps::slots(&cfg) * caps.pic;
        s.pics = alloc_zeroed(sys, s.pics_len, 1);
        s.lev = alloc_zeroed(sys, caps.pic * 2, 2) as *mut i16;
        s.units = alloc_zeroed(
            sys,
            caps.units * core::mem::size_of::<Unit>(),
            core::mem::align_of::<Unit>(),
        ) as *mut Unit;
        s.sao = alloc_zeroed(
            sys,
            caps.ctbs * core::mem::size_of::<SaoCtb>(),
            core::mem::align_of::<SaoCtb>(),
        ) as *mut SaoCtb;
        s.au = alloc_zeroed(sys, au_len, 1);
        if cfg.slice_max_bytes > 0 {
            s.rbsp_len = au_len;
            s.rbsp = alloc_zeroed(sys, au_len, 1);
            if s.rbsp.is_null() {
                log(
                    sys,
                    1,
                    b"[encode_hevc] refusing to construct: heap too small for the slice buffer",
                );
                return -12;
            }
        }
        if s.rgb.is_null()
            || s.pics.is_null()
            || s.lev.is_null()
            || s.units.is_null()
            || s.sao.is_null()
            || s.au.is_null()
        {
            log(
                sys,
                1,
                b"[encode_hevc] refusing to construct: heap too small for max_width x max_height",
            );
            return -12;
        }
        core::ptr::write(&mut s.asm, SurfaceAssembler::new());
        core::ptr::write(&mut s.frames, vr::Frames::new(s.max_width, s.max_height));
        core::ptr::write(&mut s.frag, Fragmenter::new());
        s.held = None;
        s.surface = None;
        s.cur = None;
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
        let s = &mut *(state as *mut State);
        if s.syscalls.is_null() {
            return StepReturn::error(-1);
        }
        let sys = &*s.syscalls;

        drain(s);
        if s.end_queued {
            if s.out_len == 0 {
                return StepReturn::Done;
            }
            return StepReturn::Continue;
        }

        // A unit going out: nothing else until it is queued.
        if s.emitting {
            if fill(s) {
                s.emitting = false;
                drain(s);
                return StepReturn::Burst;
            }
            drain(s);
            return StepReturn::Continue;
        }

        if s.encoding {
            let mut b = bufs(s);
            match s.enc.step(&mut b, STEP_UNITS) {
                Status::Working => return StepReturn::Burst,
                Status::Done(info) => {
                    s.info = info;
                    s.encoding = false;
                    s.need_stream = info.new_stream;
                    s.frag = Fragmenter::new();
                    s.cur = None;
                    s.cur_first = true;
                    s.emitting = true;
                    return StepReturn::Burst;
                }
                Status::Idle => s.encoding = false,
                Status::Overflow => {
                    fail(s, b"[encode_hevc] internal buffer overflow");
                }
            }
        }

        if s.failed {
            // Discard input to its end, then close the stream.
            let n = (sys.channel_read)(s.pixels_in, s.in_buf.as_mut_ptr(), IN_BUF);
            if n <= 0 && stream_status(sys, s.pixels_in) != StreamStatus::Open {
                queue_end(s);
                drain(s);
                return StepReturn::Burst;
            }
            return StepReturn::Continue;
        }

        pump_control(s);
        if s.frame_pending {
            if !control_passed(s) {
                return StepReturn::Continue;
            }
            s.frame_pending = false;
            s.horizon_at_next = false;
            s.next_n = s.next_n.wrapping_add(1);
            let Some((w, h, rgba)) = s.surface else {
                return StepReturn::Burst;
            };
            // [spec r03 §14.1, D-64]: the access-unit buffer is sized per
            // stream; grow it (`heap_realloc` keeps the contents) before a
            // frame that starts a stream needing more. If the heap cannot,
            // the frame is refused as a fault.
            if let Some(need) = s.enc.au_needed_for(w as u32, h as u32) {
                if s.au_len < need && need <= u32::MAX as usize {
                    let p = (sys.heap_realloc)(s.au, need as u32);
                    if !p.is_null() {
                        s.au = p;
                        s.au_len = need;
                    }
                }
                // The slice scratch grows with it (slice cap only).
                if !s.rbsp.is_null() && s.rbsp_len < need && need <= u32::MAX as usize {
                    let p = (sys.heap_realloc)(s.rbsp, need as u32);
                    if p.is_null() {
                        // Too small for the stream: the core refuses the
                        // frame as for the access unit.
                        s.au_len = s.au_len.min(s.rbsp_len);
                    } else {
                        s.rbsp = p;
                        s.rbsp_len = need;
                    }
                }
            }
            match s.enc.begin_frame(w as u32, h as u32, rgba, s.au_len) {
                Ok(_) => s.encoding = true,
                Err(FrameError::Geometry) => {
                    fault(s, b"[encode_hevc] surface outside 2..8192 or max_width x max_height; frame discarded");
                }
                Err(FrameError::Level) => {
                    fault(
                        s,
                        b"[encode_hevc] no level admits this frame (spec r03 5.2.1); frame discarded",
                    );
                }
                Err(FrameError::Buffer) => {
                    fault(
                        s,
                        b"[encode_hevc] heap too small for the stream's access unit (spec r03 14.1); frame discarded",
                    );
                }
            }
            return StepReturn::Burst;
        }

        if s.input_ended {
            if !queue_end(s) {
                return StepReturn::Continue;
            }
            drain(s);
            return StepReturn::Burst;
        }
        match pump_input(s) {
            Pump::Frame | Pump::Progress => StepReturn::Burst,
            Pump::Ended => {
                s.input_ended = true;
                StepReturn::Burst
            }
            Pump::Idle => StepReturn::Continue,
        }
    }
}

// The browser runtime's entry points (`module_init_wasm` and
// `module_step_wasm`), wrapping the ABI entries above.
fluxor_rt::wasm_entry!();
