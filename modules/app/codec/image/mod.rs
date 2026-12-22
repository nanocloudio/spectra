//! Image essence family — the façade the codec root talks to, and the
//! chassis every image format shares.
//!
//! One file per format beside this one, each exposing a single
//! `<fmt>_decode(&mut ImageState) -> bool`: [`bmp`] (no decompression),
//! [`gif`] (LZW), [`png`] (DEFLATE + filters, via [`deflate`]), [`jpeg`]
//! (Huffman + IDCT + YCbCr), [`qoi`] (the clean-room `qoi_dec` core).
//! Everything else — the [`Phase`] machine,
//! channel I/O, the encoded accumulator, nearest-neighbour scaling, the
//! RGB565 output path, and error logging — lives here and is shared.
//!
//! The family contract the root dispatches through is `detect` / `init` /
//! `feed_detect` / `step` / `is_done`, the same five the `audio` and
//! `video` families expose.
//!
//! Memory layout (heap, via `syscalls.heap_alloc`):
//!   * `encoded[]` — accumulator for the encoded source bytes (up to
//!     `max_bytes`, 8 MiB default = 1920x1080 24-bit + slack)
//!   * `pending[]` — the decoded frame, RGB565 LE (width x height x 2) or,
//!     under `pixel_format: rgba8` or `frames: all`, RGBA8 (x 4)
//!   * under `frames: all`, for an animated GIF or APNG, the [`Anim`]
//!     buffers: the RGBA8 canvas, the previous-canvas copy when a frame
//!     disposes to PREVIOUS, and one frame's decode scratch, all sized from
//!     a scan of the whole file and allocated before the first frame goes
//!     out, so a file too large for the arena is refused before any output
//!
//! Both are freed and re-allocated when dimensions change, and allocated
//! lazily on first byte / first decode so audio-only deployments don't pay
//! the cost. Per-format scratch (LZW dictionary, JPEG tables, etc.) is
//! `heap_alloc`'d inside the decoder and freed before return.
//!
//! A decoded image goes out as one `VideoRaster` region covering the whole
//! surface: its `video_raster` header, then `pending[]`.
//!
//! **Frames.** Under `frames: one` (the default) a file is one frame: an
//! animated GIF's last composited canvas, an APNG's default image. Under
//! `frames: all` every composited frame of an animated GIF or APNG goes out
//! as its own whole region in RGBA8, straight alpha, one frame per step
//! ([`Phase::Frame`]); a still is one frame. Each frame is preceded on the
//! optional `timing` port by a 16-byte record ([`anim_canvas::timing_record`]).

use super::abi::contracts::video_raster as vr;
use super::abi::SyscallTable;
use super::dev_log;
use super::scale::Nearest;
use fluxor_rt::StepReturn;

pub mod bmp;
pub mod deflate;
pub mod gif;
pub mod jpeg;
pub mod png;
pub mod qoi;

/// The QOI decoder core, mounted from `modules/common` like the other shared
/// cores rather than copied. Clean room, `simple_formats` spec r01 (released).
#[path = "../../../common/qoi_dec.rs"]
pub mod qoi_dec;

/// Animated-image compositing and timing, mounted from `modules/common`.
#[path = "../../../common/anim_canvas.rs"]
pub mod anim_canvas;

// ── Format dispatch ───────────────────────────────────────────────────────

#[repr(u8)]
#[derive(Clone, Copy, PartialEq)]
pub enum ImageFormat {
    Bmp = 0,
    Gif = 1,
    Png = 2,
    Jpeg = 3,
    Qoi = 4,
}

// ── Format magics ─────────────────────────────────────────────────────────

pub const BMP_MAGIC: &[u8; 2] = b"BM";
pub const GIF_MAGIC: &[u8; 4] = b"GIF8"; // GIF87a / GIF89a
pub const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
pub const JPEG_MAGIC: &[u8; 3] = b"\xff\xd8\xff"; // SOI (FF D8) + first segment marker (FF xx)
pub const QOI_MAGIC: &[u8; 4] = &qoi_dec::MAGIC; // "qoif" [spec r01 §6.2]

/// Identify an image format from the first bytes of a stream, or `None`
/// when this family does not claim them.
///
/// Returning `None` is NOT the same as "need more bytes" — the root asks
/// each family in turn and commits on the first claim, so a family that
/// cannot yet tell must not claim. Every magic here is checked against
/// `buf.len()` for exactly that reason, and each format's own decoder
/// re-checks its magic before parsing: this is a fast happy-path commit,
/// not a validation boundary.
pub fn detect(buf: &[u8]) -> Option<ImageFormat> {
    if buf.len() >= BMP_MAGIC.len() && &buf[..2] == BMP_MAGIC.as_slice() {
        return Some(ImageFormat::Bmp);
    }
    if buf.len() >= GIF_MAGIC.len() && &buf[..4] == GIF_MAGIC.as_slice() {
        return Some(ImageFormat::Gif);
    }
    if buf.len() >= PNG_MAGIC.len() && &buf[..8] == PNG_MAGIC.as_slice() {
        return Some(ImageFormat::Png);
    }
    if buf.len() >= JPEG_MAGIC.len() && &buf[..3] == JPEG_MAGIC.as_slice() {
        return Some(ImageFormat::Jpeg);
    }
    if buf.len() >= QOI_MAGIC.len() && &buf[..4] == QOI_MAGIC.as_slice() {
        return Some(ImageFormat::Qoi);
    }
    None
}

/// Bytes of a file's head shown to [`detect`]. The longest magic is PNG's
/// 8-byte signature; 16 is headroom.
const DETECT_HEAD: u32 = 16;

const BMP_HEADER_LEN: usize = 54;
const IN_CHUNK: usize = 1024;
const WRITE_CHUNK: usize = 1024;
/// How long the input must stay empty, with no hang-up, before the bytes
/// gathered so far are taken as the whole file.
const EOF_QUIET_MS: u32 = 200;

#[repr(u8)]
#[derive(Clone, Copy, PartialEq)]
pub enum Phase {
    Ingest = 0,
    Decoded = 1,
    Draining = 2,
    Error = 3,
    /// `frames: all`, an animation under way: decode and composite the next
    /// frame into `pending[]`, then drain it.
    Frame = 4,
}

/// An animation under `frames: all`: the canvas, the scan's results, and
/// where the next frame starts. Zero (`active == 0`) when none is.
#[repr(C)]
pub struct Anim {
    pub(super) active: u8,
    /// GIF: the file has a global colour table (`palette`).
    pub(super) gct_present: u8,
    /// The pending disposal of the last frame drawn, an
    /// `anim_canvas::Dispose`; for GIF, the disposal method as written.
    pub(super) dispose: u8,
    /// A frame has been drawn, so `dispose` and `rect` apply.
    pub(super) drawn: u8,
    /// Canvas extent (the GIF logical screen, the PNG image).
    pub(super) w: u32,
    pub(super) h: u32,
    /// Byte offset in `encoded[]` of the next frame's first block or chunk.
    pub(super) cursor: u32,
    /// Frames sent so far, and in all.
    pub(super) index: u32,
    pub(super) count: u32,
    /// Timing record fields that hold for the whole file.
    pub(super) stated_count: u32,
    pub(super) plays: u32,
    /// The region of the last frame drawn, for its disposal.
    pub(super) rect: anim_canvas::Region,
    /// RGBA8 canvas (`w × h × 4`), and the previous-canvas copy (null when
    /// no frame disposes to PREVIOUS).
    pub(super) canvas: *mut u8,
    pub(super) prev: *mut u8,
    /// One frame's decode scratch, sized for the largest frame. GIF: the
    /// indices, the de-interlace copy, the LZW dictionary. PNG: the frame's
    /// zlib stream, its filtered scanlines, its RGBA8 pixels.
    pub(super) work: [*mut u8; 3],
    pub(super) work_len: [u32; 3],
    /// The format's palette as RGBA8 (GIF: the global table; PNG: `PLTE`
    /// with `tRNS`), and its entries.
    pub(super) palette: [u8; 1024],
    pub(super) palette_len: u32,
    /// PNG: IHDR bit depth, colour type, interlace; whether `tRNS` gives a
    /// grey or RGB key, and the key at the image's bit depth.
    pub(super) bit_depth: u8,
    pub(super) colour_type: u8,
    pub(super) interlace: u8,
    pub(super) has_key: u8,
    pub(super) key: [u16; 3],
    _pad: u16,
}

// ── State ─────────────────────────────────────────────────────────────────

#[repr(C)]
pub struct ImageState {
    pub syscalls: *const SyscallTable,
    pub in_chan: i32,
    pub out_chan: i32, // pixels port

    // params (parent walks TLV into these before calling image_init)
    pub dst_w: u16,
    pub dst_h: u16,
    pub scale_mode: u8,
    _pad0: u8,
    pub max_bytes: u32,

    // accumulator
    pub(super) encoded: *mut u8,
    pub encoded_used: u32,
    encoded_cap: u32,

    // decoded RGB565 LE
    pub(super) pending: *mut u8,
    pub(super) pending_size: u32,
    pub(super) pending_pos: u32,
    /// The region header sent ahead of `pending[]`, and bytes of it sent.
    header: [u8; vr::HEADER],
    header_pos: u32,

    // state
    pub phase: Phase,
    /// Set by the parent before `image_init` so `decode_buffer` knows
    /// which decompressor to dispatch to. Defaults to Bmp (0) so
    /// existing BMP fixtures keep working without explicit init.
    pub image_format: ImageFormat,
    /// Number of bytes in `last_err` (0 = no recorded error).
    pub(super) last_err_len: u8,
    /// The input has been empty, with no hang-up, since `quiet_since_ms`.
    quiet: u8,
    /// Last decode-failure reason — sticky, surfaced via the parent's
    /// heartbeat so the rig telemetry sees the diagnosis even when
    /// log_net dropped the one-shot dev_log fired from inside
    /// `decode_buffer`.
    pub(super) last_err: [u8; 48],
    quiet_since_ms: u32,
    /// Files decoded and fully drained (the parent's `streams` limit).
    pub files_done: u32,

    /// `frames: all`: every frame of an animated GIF or APNG goes out.
    pub frames_all: u8,
    /// The output raster format, `vr::FORMAT_RGB565` or `vr::FORMAT_RGBA8`.
    pub out_format: u8,
    /// Bytes of `timing` sent; `TIMING_RECORD` when none is owed.
    timing_pos: u8,
    _pad2: u8,
    /// The `timing` output port, or -1 when unwired.
    pub timing_chan: i32,
    /// The record that precedes the frame in `pending[]` on `timing`.
    timing: [u8; anim_canvas::TIMING_RECORD],
    pub(super) anim: Anim,
}

// ── Lifecycle ─────────────────────────────────────────────────────────────

pub unsafe fn image_init(
    s: &mut ImageState,
    syscalls: *const SyscallTable,
    in_chan: i32,
    out_chan: i32,
    timing_chan: i32,
) {
    s.syscalls = syscalls;
    s.in_chan = in_chan;
    s.out_chan = out_chan;
    s.timing_chan = timing_chan;
    s.timing_pos = anim_canvas::TIMING_RECORD as u8;
    // params (dst_w / dst_h / scale_mode / max_bytes) are written by
    // the parent's TLV walker before image_init is called; we leave
    // them alone here. Buffers + phase are reset though.
    s.encoded = core::ptr::null_mut();
    s.encoded_used = 0;
    s.encoded_cap = 0;
    s.pending = core::ptr::null_mut();
    s.pending_size = 0;
    s.pending_pos = 0;
    s.phase = Phase::Ingest;
    s.quiet = 0;
    s.files_done = 0;
    // `image_format` is staged by the parent's `init_codec` BEFORE
    // `image_init` is called, so we leave it untouched here.
    dev_log(&*syscalls, 3, b"[dec] image".as_ptr(), 11);
}

/// Replay the bytes the parent consumed during format detection so
/// the BMP header parser sees them. The parent feeds the
/// `detect_buf` bytes here before the first `image_step` call.
pub unsafe fn image_feed_detect(s: &mut ImageState, buf: *const u8, len: usize) {
    if !reserve_encoded(s, len) {
        log(s, b"[img] detect bytes overflow");
        s.phase = Phase::Error;
        return;
    }
    core::ptr::copy_nonoverlapping(buf, s.encoded.add(s.encoded_used as usize), len);
    s.encoded_used += len as u32;
}

#[allow(
    dead_code,
    reason = "target-conditional or kept for diagnostic use; the cfg-gated build path doesn't always reach it"
)]
pub unsafe fn image_is_done(s: &ImageState) -> bool {
    matches!(s.phase, Phase::Error)
        || (matches!(s.phase, Phase::Draining)
            && s.anim.active == 0
            && s.header_pos as usize >= vr::HEADER
            && s.pending_pos >= s.pending_size)
}

/// The fields a step moves when it does work; the root steps the decoder
/// again while the mark changes.
pub fn image_wake_mark(s: &ImageState) -> u32 {
    let mut m = s.phase as u32;
    for v in [
        s.encoded_used,
        s.pending_pos,
        s.pending_size,
        s.header_pos,
        u32::from(s.timing_pos),
        s.anim.index,
        s.files_done,
    ] {
        m = super::wake_mix(m, v);
    }
    m
}

/// Milliseconds from `now` until the quiet input is taken as the end of the
/// file (0: due now), while the family waits on it.
pub fn image_due_in_ms(s: &ImageState, now: u32) -> Option<u32> {
    if s.phase != Phase::Ingest || s.encoded_used == 0 || s.quiet == 0 {
        return None;
    }
    Some(EOF_QUIET_MS.saturating_sub(now.wrapping_sub(s.quiet_since_ms)))
}

// ── Step ──────────────────────────────────────────────────────────────────

pub unsafe fn image_step(s: &mut ImageState) -> StepReturn {
    match s.phase {
        Phase::Error => {
            // A bad header is permanent for the current encoded
            // buffer — there's nothing the codec can do to recover
            // from a malformed file by re-running the parser. Stay
            // in Error until the upstream serves NEW bytes (= bank
            // advanced to the next file), at which point reset to
            // Ingest and start accumulating again. The freshly-read
            // bytes are replayed into the encoded buffer so they
            // become the head of the next image.
            let mut scratch = [0u8; IN_CHUNK];
            let n = ((*s.syscalls).channel_read)(s.in_chan, scratch.as_mut_ptr(), scratch.len());
            if n > 0 {
                s.encoded_used = 0;
                s.quiet = 0;
                s.phase = Phase::Ingest;
                let nn = n as usize;
                if reserve_encoded(s, nn) {
                    core::ptr::copy_nonoverlapping(
                        scratch.as_ptr(),
                        s.encoded.add(s.encoded_used as usize),
                        nn,
                    );
                    s.encoded_used += nn as u32;
                } else {
                    s.phase = Phase::Error;
                }
            }
            StepReturn::Continue
        }

        Phase::Draining => {
            // The frame's timing record goes first, whole or not at all.
            if (s.timing_pos as usize) < anim_canvas::TIMING_RECORD {
                if s.timing_chan < 0 {
                    s.timing_pos = anim_canvas::TIMING_RECORD as u8;
                } else {
                    let w = ((*s.syscalls).channel_write)(
                        s.timing_chan,
                        s.timing.as_ptr(),
                        anim_canvas::TIMING_RECORD,
                    );
                    if w == anim_canvas::TIMING_RECORD as i32 {
                        s.timing_pos = anim_canvas::TIMING_RECORD as u8;
                    }
                    return StepReturn::Continue;
                }
            }
            if (s.header_pos as usize) < vr::HEADER {
                let w = ((*s.syscalls).channel_write)(
                    s.out_chan,
                    s.header.as_ptr().add(s.header_pos as usize),
                    vr::HEADER - s.header_pos as usize,
                );
                if w > 0 {
                    s.header_pos += w as u32;
                }
                return StepReturn::Continue;
            }
            if s.pending_pos < s.pending_size {
                let take = (s.pending_size - s.pending_pos).min(WRITE_CHUNK as u32);
                let w = ((*s.syscalls).channel_write)(
                    s.out_chan,
                    s.pending.add(s.pending_pos as usize),
                    take as usize,
                );
                if w > 0 {
                    s.pending_pos += w as u32;
                }
                return StepReturn::Continue;
            }
            // A frame of an animation drained: decode the next one.
            if s.anim.active != 0 && s.anim.index < s.anim.count {
                s.phase = Phase::Frame;
                return StepReturn::Continue;
            }
            anim_release(s);
            // Fully drained — reset for the next image. Bank's
            // FLUSH on the next file lines this up.
            s.files_done = s.files_done.saturating_add(1);
            s.pending_pos = 0;
            s.encoded_used = 0;
            s.quiet = 0;
            s.phase = Phase::Ingest;
            StepReturn::Continue
        }

        Phase::Decoded => {
            s.phase = Phase::Draining;
            StepReturn::Continue
        }

        Phase::Frame => {
            let ok = match s.image_format {
                ImageFormat::Gif => gif::gif_anim_frame(s),
                ImageFormat::Png => png::png_anim_frame(s),
                _ => false,
            };
            if !ok {
                anim_release(s);
                s.phase = Phase::Error;
                return StepReturn::Continue;
            }
            s.anim.index += 1;
            s.phase = Phase::Draining;
            StepReturn::Continue
        }

        Phase::Ingest => {
            let mut chunk = [0u8; IN_CHUNK];
            let n = ((*s.syscalls).channel_read)(s.in_chan, chunk.as_mut_ptr(), chunk.len());
            if n > 0 {
                let n = n as usize;
                // Is this append the START of a file? Reads are up to IN_CHUNK
                // (1024 B), so "the head has arrived" cannot be tested by
                // looking at how much has accumulated afterwards.
                let starts_file = s.encoded_used == 0;
                if !reserve_encoded(s, n) {
                    log(s, b"[img] encoded buffer overflow");
                    s.phase = Phase::Error;
                    return StepReturn::Continue;
                }
                core::ptr::copy_nonoverlapping(
                    chunk.as_ptr(),
                    s.encoded.add(s.encoded_used as usize),
                    n,
                );
                s.encoded_used += n as u32;
                s.quiet = 0;

                // Re-sniff the format from the head of EVERY file, not just the
                // first. A gallery is heterogeneous — the pi5 viewer serves BMP,
                // GIF, JPEG and PNG out of one directory — but the root commits
                // its `FMT_*` tag once, at the first detection, and never
                // revisits it: `owns_eof_cycle()` deliberately excludes images
                // from the parent's HUP reset (it would wipe a frame mid-drain),
                // and this family returns itself to `Ingest` when a drain
                // completes. So without this, file 2 was decoded by file 1's
                // decoder and produced nothing at all.
                //
                // The root's tag stays correct at the family level — every value
                // it can hold dispatches here — so format selection WITHIN the
                // family is this family's business, and doing it from the
                // accumulated head keeps the heap buffers alive across files
                // rather than resetting (and leaking) them.
                if starts_file {
                    let head = core::slice::from_raw_parts(
                        s.encoded,
                        (s.encoded_used as usize).min(DETECT_HEAD as usize),
                    );
                    if let Some(f) = detect(head) {
                        s.image_format = f;
                    }
                }
                return StepReturn::Continue;
            }
            if s.encoded_used == 0 {
                return StepReturn::Continue;
            }
            // End of image. Two ways to know, and the order matters.
            //
            // A latched HUP with the ring drained is a positive end of stream
            // from the producer: the file is complete, decode it now. A
            // producer that merely stalls must not be taken for one that has
            // finished, or a truncated file is decoded and lands in
            // `Phase::Error`.
            //
            // Not every producer hangs up — a fixed-size local read may simply
            // stop — so an input left empty for `EOF_QUIET_MS` is the second
            // answer. The root arms a wake for it (`image_due_in_ms`).
            let poll = ((*s.syscalls).channel_poll)(s.in_chan, super::POLL_IN | super::POLL_HUP);
            let ended = (poll as u32) & super::POLL_HUP != 0 && (poll as u32) & super::POLL_IN == 0;
            if !ended {
                let now = super::dev_millis(&*s.syscalls) as u32;
                if s.quiet == 0 {
                    s.quiet = 1;
                    s.quiet_since_ms = now;
                }
                if now.wrapping_sub(s.quiet_since_ms) < EOF_QUIET_MS {
                    return StepReturn::Continue;
                }
            }
            s.quiet = 0;
            if !decode_buffer(s) {
                anim_release(s);
                s.phase = Phase::Error;
                return StepReturn::Continue;
            }
            if s.anim.active != 0 {
                s.phase = Phase::Frame;
                return StepReturn::Continue;
            }
            if s.frames_all != 0 {
                // A still under `frames: all`: one frame, shown once.
                set_timing(s, anim_canvas::timing_record(0, 0, 1, 1));
            }
            s.phase = Phase::Decoded;
            StepReturn::Continue
        }
    }
}

// ── Decode helpers ───────────────────────────────────────────────────────
//
// `pub(super)` so the sibling format files (`gif.rs`, `png.rs`,
// `jpeg.rs`) can share the encoded/pending/scaling chassis.

/// Ceiling for the encoded accumulator when `max_bytes` is unset.
const DEFAULT_MAX_ENCODED: u32 = 8 * 1024 * 1024;
/// Initial encoded allocation. `max_bytes` is a CEILING, not the size to
/// grab up front — the buffer grows toward it on demand (see
/// [`reserve_encoded`]). Eagerly allocating the full ceiling would starve
/// the module heap: a `max_bytes` above the arena the module declares fails
/// every `heap_alloc`, so the image never decodes and downstream sinks
/// (linux_display) get no frame.
const INITIAL_ENCODED_CAP: u32 = 256 * 1024;

#[inline]
fn encoded_ceiling(s: &ImageState) -> u32 {
    if s.max_bytes == 0 {
        DEFAULT_MAX_ENCODED
    } else {
        s.max_bytes
    }
}

pub(super) unsafe fn ensure_encoded(s: &mut ImageState) -> bool {
    if !s.encoded.is_null() {
        return true;
    }
    let cap = INITIAL_ENCODED_CAP.min(encoded_ceiling(s));
    let p = ((*s.syscalls).heap_alloc)(cap);
    if p.is_null() {
        log(s, b"[img] encoded alloc failed");
        return false;
    }
    s.encoded = p;
    s.encoded_cap = cap;
    true
}

/// Ensure `encoded` has room for `additional` more bytes past
/// `encoded_used`, growing the buffer (doubling, bounded by the
/// `max_bytes` ceiling) if needed. Returns false only when the total
/// would exceed the ceiling or a (re)allocation fails — so `max_bytes`
/// stays a hard limit while a small image never over-allocates.
pub(super) unsafe fn reserve_encoded(s: &mut ImageState, additional: usize) -> bool {
    if !ensure_encoded(s) {
        return false;
    }
    let ceiling = encoded_ceiling(s) as usize;
    let needed = s.encoded_used as usize + additional;
    if needed > ceiling {
        return false;
    }
    if needed <= s.encoded_cap as usize {
        return true;
    }
    let mut new_cap = s.encoded_cap as usize;
    while new_cap < needed {
        new_cap = new_cap.saturating_mul(2);
    }
    if new_cap > ceiling {
        new_cap = ceiling;
    }
    let p = ((*s.syscalls).heap_realloc)(s.encoded, new_cap as u32);
    if p.is_null() {
        log(s, b"[img] encoded grow failed");
        return false;
    }
    s.encoded = p;
    s.encoded_cap = new_cap as u32;
    true
}

#[inline(always)]
pub(super) fn le_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline(always)]
pub(super) fn le_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline(always)]
pub(super) fn le_i32(b: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline(always)]
pub(super) fn be_u32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Allocate or re-allocate `s.pending` to fit `dst_w × dst_h` pixels of
/// `s.out_format` (RGB565 LE, 2 bytes; RGBA8, 4). Format decoders call this
/// once per decode after they have parsed their dimensions. Re-uses the
/// buffer when the size matches the previous decode.
pub(super) unsafe fn ensure_pending(s: &mut ImageState, dst_w: usize, dst_h: usize) -> bool {
    // `dst_w`/`dst_h` come from YAML params and are only bounded by u16, so
    // 65535x65535x2 is 8.6 GB — which WRAPS a 32-bit `usize` (rp2350, wasm32)
    // and would hand `heap_alloc` a small truncated size for a buffer every
    // format decoder then writes full-raster into. Compute the size where it
    // cannot wrap and refuse what will not fit an allocation request.
    let dst_bytes = match (dst_w as u64)
        .checked_mul(dst_h as u64)
        .and_then(|px| px.checked_mul(out_bpp(s) as u64))
    {
        Some(n) if n <= u32::MAX as u64 => n as usize,
        _ => {
            log(s, b"[img] output raster too large");
            return false;
        }
    };
    if s.pending.is_null() || s.pending_size as usize != dst_bytes {
        if !s.pending.is_null() {
            ((*s.syscalls).heap_free)(s.pending);
        }
        let p = ((*s.syscalls).heap_alloc)(dst_bytes as u32);
        if p.is_null() {
            log(s, b"[img] pending alloc failed");
            return false;
        }
        s.pending = p;
        s.pending_size = dst_bytes as u32;
    }
    s.pending_pos = 0;
    let header = vr::Header::whole(dst_w as u16, dst_h as u16, s.out_format);
    if header.write(&mut s.header).is_none() {
        log(s, b"[img] output raster has no extent");
        return false;
    }
    s.header_pos = 0;
    true
}

/// Pack a (r,g,b) triple (each 0..=255) into RGB565 little-endian
/// at `dst[off..off+2]`.
#[inline(always)]
unsafe fn store_rgb565(dst: *mut u8, off: usize, r: u8, g: u8, b: u8) {
    let v = (((r as u16) >> 3) << 11) | (((g as u16) >> 2) << 5) | ((b as u16) >> 3);
    *dst.add(off) = (v & 0xFF) as u8;
    *dst.add(off + 1) = (v >> 8) as u8;
}

/// Bytes per output pixel.
#[inline(always)]
pub(super) fn out_bpp(s: &ImageState) -> usize {
    if s.out_format == vr::FORMAT_RGBA8 {
        4
    } else {
        2
    }
}

/// Store output pixel `i` of `pending[]`: RGB565 LE (alpha dropped) or
/// RGBA8, as `s.out_format` says.
#[inline(always)]
pub(super) unsafe fn store_px(s: &ImageState, i: usize, r: u8, g: u8, b: u8, a: u8) {
    if s.out_format == vr::FORMAT_RGBA8 {
        let p = s.pending.add(i * 4);
        *p = r;
        *p.add(1) = g;
        *p.add(2) = b;
        *p.add(3) = a;
    } else {
        store_rgb565(s.pending, i * 2, r, g, b);
    }
}

/// Scale an RGBA8 `sw × sh` canvas into `pending[]` (nearest neighbour,
/// as every format does), allocating it first.
pub(super) unsafe fn render_rgba(s: &mut ImageState, src: &[u8], sw: usize, sh: usize) -> bool {
    let dst_w = s.dst_w as usize;
    let dst_h = s.dst_h as usize;
    if !ensure_pending(s, dst_w, dst_h) {
        return false;
    }
    let mut ymap = Nearest::new(sh, dst_h);
    let mut xmap = Nearest::new(sw, dst_w);
    for dy in 0..dst_h {
        let row = ymap.index() * sw * 4;
        xmap.restart();
        for dx in 0..dst_w {
            let p = row + xmap.index() * 4;
            store_px(
                s,
                dy * dst_w + dx,
                src[p],
                src[p + 1],
                src[p + 2],
                src[p + 3],
            );
            xmap.advance();
        }
        ymap.advance();
    }
    true
}

/// Owe `rec` on `timing` ahead of the frame about to drain.
pub(super) fn set_timing(s: &mut ImageState, rec: [u8; anim_canvas::TIMING_RECORD]) {
    s.timing = rec;
    s.timing_pos = 0;
}

/// Allocate `len` bytes for an animation buffer, or log `what` and fail.
pub(super) unsafe fn anim_alloc(s: &mut ImageState, len: usize, what: &[u8]) -> *mut u8 {
    let p = if len == 0 || len > u32::MAX as usize {
        core::ptr::null_mut()
    } else {
        ((*s.syscalls).heap_alloc)(len as u32)
    };
    if p.is_null() {
        log(s, what);
    }
    p
}

/// Give back every animation buffer and end the animation.
pub(super) unsafe fn anim_release(s: &mut ImageState) {
    let a = &mut s.anim;
    for p in [a.canvas, a.prev, a.work[0], a.work[1], a.work[2]] {
        if !p.is_null() {
            ((*s.syscalls).heap_free)(p);
        }
    }
    a.canvas = core::ptr::null_mut();
    a.prev = core::ptr::null_mut();
    a.work = [core::ptr::null_mut(); 3];
    a.work_len = [0; 3];
    a.active = 0;
}

/// Decode `s.encoded[..s.encoded_used]` into `s.pending` (RGB565 LE).
/// Dispatch by `s.image_format`; format-specific decoders live in
/// their own files (`gif.rs`, `png.rs`, `image_jpeg.rs`)
/// and write straight into `s.pending` via the shared helpers below.
/// Returns false on any parse / format failure.
///
/// Under `frames: all` an animated GIF or APNG is not decoded here: the
/// format scans it, allocates its [`Anim`] buffers and sets `anim.active`,
/// and the frames follow in [`Phase::Frame`].
unsafe fn decode_buffer(s: &mut ImageState) -> bool {
    match s.image_format {
        ImageFormat::Bmp => bmp::bmp_decode(s),
        ImageFormat::Gif if s.frames_all != 0 => gif::gif_anim_begin(s),
        ImageFormat::Gif => gif::gif_decode(s),
        ImageFormat::Png if s.frames_all != 0 => png::png_anim_begin(s),
        ImageFormat::Png => png::png_decode(s),
        ImageFormat::Jpeg => jpeg::jpeg_decode(s),
        ImageFormat::Qoi => qoi::qoi_decode(s),
    }
}

// ── Logging helpers ──────────────────────────────────────────────────────

/// Emit a log line AND record it in `last_err` so the parent's
/// heartbeat can resurface the reason later. Used by per-format
/// decoders on every error branch — the original one-shot
/// `dev_log` from inside `decode_buffer` is often dropped by
/// log_net during early boot before its UDP stream is fully
/// draining, so the sticky copy is the reliable diagnosis path.
#[inline]
pub(super) unsafe fn log(s: &mut ImageState, msg: &[u8]) {
    dev_log(&*s.syscalls, 3, msg.as_ptr(), msg.len());
    let n = msg.len().min(s.last_err.len());
    s.last_err[..n].copy_from_slice(&msg[..n]);
    s.last_err_len = n as u8;
}

pub(super) unsafe fn log_dims(s: &ImageState, prefix: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) {
    let mut buf = [0u8; 96];
    let p = buf.as_mut_ptr();
    let mut q = 0usize;
    let mut t = 0;
    while t < prefix.len() {
        *p.add(q) = prefix[t];
        q += 1;
        t += 1;
    }
    q += super::fmt_u32_raw(p.add(q), sw);
    *p.add(q) = b'x';
    q += 1;
    q += super::fmt_u32_raw(p.add(q), sh);
    let arrow = b" -> ";
    let mut t = 0;
    while t < arrow.len() {
        *p.add(q) = arrow[t];
        q += 1;
        t += 1;
    }
    q += super::fmt_u32_raw(p.add(q), dw);
    *p.add(q) = b'x';
    q += 1;
    q += super::fmt_u32_raw(p.add(q), dh);
    dev_log(&*s.syscalls, 3, p, q);
}
