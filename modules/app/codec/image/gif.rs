// GIF (LZW) decoder for the unified image codec.
//
// Supports GIF87a and GIF89a, including multi-frame animation.
// Each frame is composed onto a logical-screen canvas honouring
// Graphics Control Extension (GCE) disposal methods:
//   * 0 / 1  no disposal — frame stays on canvas as-is
//   * 2      restore to background
//   * 3      restore to previous (pre-frame) canvas state
// Transparency from the GCE is honoured (skipped pixels preserve
// the canvas underneath).
//
// Output policy. Under `frames: one` the chassis emits a single frame per
// `decode_buffer` call: every frame is walked in order so the cumulative
// canvas is correct, and the FINAL canvas goes to `s.pending`. Under
// `frames: all` (`gif_anim_begin`, `gif_anim_frame`) each composited canvas
// goes out as its own frame, one frame decoded per step.
//
// The background. In RGB565 (`frames: one`, the default pixel format) the
// canvas starts as, and disposal 2 restores, the logical screen's
// background colour, as this decoder always has. In RGBA8 both are
// transparent black, which is what Firefox 150 shows (the background colour
// index is ignored; see the codec README's oracle table).
//
// Timing (`frames: all`): each frame's GCE delay, and the NETSCAPE2.0 /
// ANIMEXTS1.0 loop count, mapped to what Firefox shows by `anim_canvas`.
//
// Memory: a scan of the block structure (no decoding) sizes everything
// before the first frame: the logical-screen canvas (W × H × 3, or × 4 in
// RGBA8), a previous-canvas copy only when some frame disposes to previous,
// and one frame's scratch — its indices (largest frame), a de-interlace
// copy when some frame is interlaced, the LZW dictionary (16 KiB). Under
// `frames: one` they are freed before return; under `frames: all` they live
// in `ImageState::anim` until the last frame drains.

use super::super::abi::contracts::video_raster as vr;
use super::super::scale::Nearest;
use super::anim_canvas as ac;
use super::{
    anim_alloc, ensure_pending, le_u16, log, log_dims, render_rgba, set_timing, store_px,
    ImageState,
};

const LZW_MAX_BITS: u32 = 12;
const LZW_DICT_SIZE: usize = 1 << LZW_MAX_BITS;
const DICT_BYTES: usize = LZW_DICT_SIZE * core::mem::size_of::<LzwEntry>();

#[derive(Clone, Copy)]
struct LzwEntry {
    prefix: u16,
    first: u8,
    suffix: u8,
}

const LZW_INVALID: u16 = 0xFFFF;

/// The Logical Screen Descriptor and global colour table.
struct Screen {
    w: usize,
    h: usize,
    gct_present: bool,
    palette: [(u8, u8, u8); 256],
    bg: (u8, u8, u8),
    /// Offset of the first block after the header.
    cursor: usize,
}

unsafe fn parse_screen(s: &mut ImageState, buf: &[u8]) -> Option<Screen> {
    if buf.len() < 13 {
        log(s, b"[img] gif: too short");
        return None;
    }
    if &buf[0..3] != b"GIF"
        || buf[3] != b'8'
        || (buf[4] != b'7' && buf[4] != b'9')
        || buf[5] != b'a'
    {
        log(s, b"[img] gif: bad magic");
        return None;
    }

    // ── Logical Screen Descriptor ──────────────────────────────────────
    let lsd = &buf[6..13];
    let logical_w = le_u16(lsd, 0) as usize;
    let logical_h = le_u16(lsd, 2) as usize;
    let packed = lsd[4];
    let gct_present = (packed & 0x80) != 0;
    let gct_size = if gct_present {
        1usize << ((packed & 0x07) + 1)
    } else {
        0
    };
    let bg_index = lsd[5];
    if logical_w == 0 || logical_h == 0 || logical_w > 4096 || logical_h > 4096 {
        log(s, b"[img] gif: bad LSD dims");
        return None;
    }

    let mut palette = [(0u8, 0u8, 0u8); 256];
    let mut cursor = 13usize;
    if gct_present {
        if cursor + gct_size * 3 > buf.len() {
            log(s, b"[img] gif: GCT truncated");
            return None;
        }
        for entry in palette.iter_mut().take(gct_size) {
            *entry = (buf[cursor], buf[cursor + 1], buf[cursor + 2]);
            cursor += 3;
        }
    }
    let bg = if gct_present && (bg_index as usize) < gct_size {
        palette[bg_index as usize]
    } else {
        (0u8, 0u8, 0u8)
    };
    Some(Screen {
        w: logical_w,
        h: logical_h,
        gct_present,
        palette,
        bg,
        cursor,
    })
}

// ── Structure scan ───────────────────────────────────────────────────────

/// What the block structure holds, found without decoding any image.
struct Scan {
    frames: u32,
    /// Pixels in the largest image (its descriptor's extent).
    max_px: usize,
    interlaced: bool,
    /// Some image is drawn under disposal 3 (restore to previous).
    restores: bool,
    /// The first NETSCAPE2.0 / ANIMEXTS1.0 loop count.
    loop_count: Option<u16>,
}

/// Walk every block from `cursor` to the trailer. Fails, logged, where the
/// decode walk would: a truncated block or an unknown introducer.
unsafe fn scan(s: &mut ImageState, buf: &[u8], mut cursor: usize) -> Option<Scan> {
    let mut sc = Scan {
        frames: 0,
        max_px: 0,
        interlaced: false,
        restores: false,
        loop_count: None,
    };
    let mut gce_disposal = 0u8;
    loop {
        if cursor >= buf.len() {
            log(s, b"[img] gif: truncated");
            return None;
        }
        let intro = buf[cursor];
        cursor += 1;
        match intro {
            0x21 => {
                if cursor >= buf.len() {
                    log(s, b"[img] gif: truncated");
                    return None;
                }
                let label = buf[cursor];
                cursor += 1;
                if label == 0xF9 && cursor + 2 <= buf.len() && buf[cursor] == 4 {
                    gce_disposal = (buf[cursor + 1] >> 2) & 0x07;
                } else if label == 0xFF
                    && cursor + 16 <= buf.len()
                    && buf[cursor] == 11
                    && (&buf[cursor + 1..cursor + 12] == b"NETSCAPE2.0"
                        || &buf[cursor + 1..cursor + 12] == b"ANIMEXTS1.0")
                    && buf[cursor + 12] == 3
                    && buf[cursor + 13] == 1
                    && sc.loop_count.is_none()
                {
                    sc.loop_count = Some(le_u16(buf, cursor + 14));
                }
                if !skip_sub_blocks(buf, &mut cursor) {
                    log(s, b"[img] gif: truncated");
                    return None;
                }
            }
            0x2C => {
                if cursor + 9 > buf.len() {
                    log(s, b"[img] gif: img desc trunc");
                    return None;
                }
                let px = le_u16(buf, cursor + 4) as usize * le_u16(buf, cursor + 6) as usize;
                let packed = buf[cursor + 8];
                cursor += 9;
                if packed & 0x80 != 0 {
                    cursor += 3 << ((packed & 0x07) + 1);
                }
                // The minimum code size, then the image's sub-blocks.
                cursor += 1;
                if cursor > buf.len() || !skip_sub_blocks(buf, &mut cursor) {
                    log(s, b"[img] gif: truncated");
                    return None;
                }
                sc.frames += 1;
                sc.max_px = sc.max_px.max(px);
                sc.interlaced |= packed & 0x40 != 0;
                sc.restores |= gce_disposal == 3;
                gce_disposal = 0;
            }
            0x3B => return Some(sc),
            _ => {
                log(s, b"[img] gif: unknown block");
                return None;
            }
        }
    }
}

// ── Whole-file decode (`frames: one`) ────────────────────────────────────

/// One frame's decode scratch: indices, de-interlace copy (null when no
/// frame is interlaced), LZW dictionary.
#[derive(Clone, Copy)]
struct Work {
    indexed: *mut u8,
    deint: *mut u8,
    dict: *mut u8,
}

/// Allocate the scratch `sc` calls for into `out` (the caller frees every
/// non-null entry, success or not).
unsafe fn alloc_work(s: &mut ImageState, sc: &Scan, out: &mut [*mut u8; 3]) -> bool {
    let px = sc.max_px.max(1);
    out[0] = anim_alloc(s, px, b"[img] gif: indexed alloc fail");
    if out[0].is_null() {
        return false;
    }
    if sc.interlaced {
        out[1] = anim_alloc(s, px, b"[img] gif: deint alloc fail");
        if out[1].is_null() {
            return false;
        }
    }
    out[2] = anim_alloc(s, DICT_BYTES, b"[img] gif: dict alloc fail");
    !out[2].is_null()
}

pub unsafe fn gif_decode(s: &mut ImageState) -> bool {
    let buf = core::slice::from_raw_parts(s.encoded, s.encoded_used as usize);
    let Some(scr) = parse_screen(s, buf) else {
        return false;
    };
    let Some(sc) = scan(s, buf, scr.cursor) else {
        return false;
    };
    let rgba = s.out_format == vr::FORMAT_RGBA8;
    let cb = if rgba { 4 } else { 3 };
    let bg = if rgba {
        [0u8; 4]
    } else {
        [scr.bg.0, scr.bg.1, scr.bg.2, 255]
    };
    let (logical_w, logical_h) = (scr.w, scr.h);

    // Logical-screen canvas. Initial fill = background.
    let canvas_size = logical_w * logical_h * cb;
    let mut bufs = [core::ptr::null_mut(); 5];
    bufs[0] = anim_alloc(s, canvas_size, b"[img] gif: canvas alloc fail");
    let ok = !bufs[0].is_null()
        && (!sc.restores || {
            bufs[1] = anim_alloc(s, canvas_size, b"[img] gif: prev alloc fail");
            !bufs[1].is_null()
        })
        && {
            let mut w = [core::ptr::null_mut(); 3];
            let r = alloc_work(s, &sc, &mut w);
            bufs[2..5].copy_from_slice(&w);
            r
        }
        && composite_all(s, buf, &scr, cb, bg, &bufs);
    let ok = ok && {
        let canvas = core::slice::from_raw_parts(bufs[0], canvas_size);
        if rgba {
            render_rgba(s, canvas, logical_w, logical_h)
        } else {
            render_rgb(s, canvas, logical_w, logical_h)
        }
    };
    for p in bufs {
        if !p.is_null() {
            ((*s.syscalls).heap_free)(p);
        }
    }
    if !ok {
        return false;
    }
    let (dst_w, dst_h) = (s.dst_w as u32, s.dst_h as u32);
    log_dims(
        s,
        b"[img] decoded ",
        logical_w as u32,
        logical_h as u32,
        dst_w,
        dst_h,
    );
    true
}

/// Draw every frame of the file onto `bufs[0]`, the canvas, with
/// `bufs[1]` the previous-canvas copy (or null) and `bufs[2..5]` the
/// frame scratch.
unsafe fn composite_all(
    s: &mut ImageState,
    buf: &[u8],
    scr: &Screen,
    cb: usize,
    bg: [u8; 4],
    bufs: &[*mut u8; 5],
) -> bool {
    let size = scr.w * scr.h * cb;
    let canvas = core::slice::from_raw_parts_mut(bufs[0], size);
    for px in canvas.chunks_exact_mut(cb) {
        px.copy_from_slice(&bg[..cb]);
    }
    let prev: &mut [u8] = if bufs[1].is_null() {
        &mut []
    } else {
        core::slice::from_raw_parts_mut(bufs[1], size)
    };
    let work = Work {
        indexed: bufs[2],
        deint: bufs[3],
        dict: bufs[4],
    };
    let mut cursor = scr.cursor;
    let mut disposal = None;
    loop {
        match next_frame(
            s,
            buf,
            &mut cursor,
            canvas,
            prev,
            cb,
            bg,
            scr,
            work,
            &mut disposal,
        ) {
            Ok(Some(_)) => {}
            Ok(None) => return true,
            Err(()) => return false,
        }
    }
}

/// Scale an RGB canvas into `pending[]` (RGB565, opaque).
unsafe fn render_rgb(
    s: &mut ImageState,
    canvas: &[u8],
    logical_w: usize,
    logical_h: usize,
) -> bool {
    let dst_w = s.dst_w as usize;
    let dst_h = s.dst_h as usize;
    if !ensure_pending(s, dst_w, dst_h) {
        return false;
    }
    let mut ymap = Nearest::new(logical_h, dst_h);
    let mut xmap = Nearest::new(logical_w, dst_w);

    for dy in 0..dst_h {
        let row_off = ymap.index() * logical_w * 3;
        xmap.restart();
        for dx in 0..dst_w {
            let p = row_off + xmap.index() * 3;
            store_px(
                s,
                dy * dst_w + dx,
                canvas[p],
                canvas[p + 1],
                canvas[p + 2],
                255,
            );
            xmap.advance();
        }
        ymap.advance();
    }
    true
}

// ── Per-frame decode (`frames: all`) ─────────────────────────────────────

/// Scan the file, allocate the canvas and scratch, and start the animation:
/// the frames follow, one a step, from [`gif_anim_frame`]. Refused, before
/// any output, when the buffers do not fit the arena.
pub unsafe fn gif_anim_begin(s: &mut ImageState) -> bool {
    let buf = core::slice::from_raw_parts(s.encoded, s.encoded_used as usize);
    let Some(scr) = parse_screen(s, buf) else {
        return false;
    };
    let Some(sc) = scan(s, buf, scr.cursor) else {
        return false;
    };
    let size = scr.w * scr.h * ac::BPP;
    let canvas = anim_alloc(s, size, b"[img] gif: canvas exceeds arena");
    s.anim.canvas = canvas;
    if canvas.is_null() {
        return false;
    }
    ac::clear_all(core::slice::from_raw_parts_mut(canvas, size));
    if sc.restores {
        s.anim.prev = anim_alloc(s, size, b"[img] gif: prev exceeds arena");
        if s.anim.prev.is_null() {
            return false;
        }
    }
    let mut w = [core::ptr::null_mut(); 3];
    let ok = alloc_work(s, &sc, &mut w);
    s.anim.work = w;
    if !ok {
        return false;
    }
    let a = &mut s.anim;
    a.w = scr.w as u32;
    a.h = scr.h as u32;
    a.gct_present = u8::from(scr.gct_present);
    for (i, &(r, g, b)) in scr.palette.iter().enumerate() {
        a.palette[i * 4..i * 4 + 4].copy_from_slice(&[r, g, b, 255]);
    }
    a.palette_len = 256;
    a.cursor = scr.cursor as u32;
    a.index = 0;
    // A file with no image is one frame: its empty canvas.
    a.count = sc.frames.max(1);
    a.stated_count = 0;
    a.plays = ac::gif_plays(sc.loop_count);
    a.drawn = 0;
    a.active = 1;
    true
}

/// Decode and composite the next frame, render it into `pending[]`, and
/// owe its timing record.
pub unsafe fn gif_anim_frame(s: &mut ImageState) -> bool {
    let buf = core::slice::from_raw_parts(s.encoded, s.encoded_used as usize);
    let (w, h) = (s.anim.w as usize, s.anim.h as usize);
    let size = w * h * ac::BPP;
    let canvas = core::slice::from_raw_parts_mut(s.anim.canvas, size);
    let prev: &mut [u8] = if s.anim.prev.is_null() {
        &mut []
    } else {
        core::slice::from_raw_parts_mut(s.anim.prev, size)
    };
    let mut palette = [(0u8, 0u8, 0u8); 256];
    for (i, entry) in palette.iter_mut().enumerate() {
        let p = &s.anim.palette[i * 4..i * 4 + 4];
        *entry = (p[0], p[1], p[2]);
    }
    let scr = Screen {
        w,
        h,
        gct_present: s.anim.gct_present != 0,
        palette,
        bg: (0, 0, 0),
        cursor: s.anim.cursor as usize,
    };
    let work = Work {
        indexed: s.anim.work[0],
        deint: s.anim.work[1],
        dict: s.anim.work[2],
    };
    let r = s.anim.rect;
    let mut disposal = (s.anim.drawn != 0).then_some((
        s.anim.dispose,
        (r.x as usize, r.y as usize, r.w as usize, r.h as usize),
    ));
    let mut cursor = scr.cursor;
    let delay_cs = match next_frame(
        s,
        buf,
        &mut cursor,
        canvas,
        prev,
        ac::BPP,
        [0; 4],
        &scr,
        work,
        &mut disposal,
    ) {
        Ok(Some(cs)) => Some(cs),
        Ok(None) => None,
        Err(()) => return false,
    };
    s.anim.cursor = cursor as u32;
    if let Some((d, (x, y, rw, rh))) = disposal {
        s.anim.drawn = 1;
        s.anim.dispose = d;
        s.anim.rect = ac::Region {
            x: x as u32,
            y: y as u32,
            w: rw as u32,
            h: rh as u32,
        };
    }
    if !render_rgba(s, canvas, w, h) {
        return false;
    }
    let rec = match delay_cs {
        Some(cs) => ac::timing_record(
            s.anim.index,
            ac::gif_delay_ms(cs),
            s.anim.stated_count,
            s.anim.plays,
        ),
        // No image at all: the empty canvas, as a still.
        None => ac::timing_record(0, 0, 1, 1),
    };
    set_timing(s, rec);
    true
}

// ── Block walk + composite onto canvas ──────────────────────────────────

/// A drawn frame's rectangle on the canvas, clipped to the logical screen:
/// left, top, width, height.
type Rect = (usize, usize, usize, usize);

/// Walk blocks from `*cursor` to the next image and composite it onto
/// `canvas` (`cb` bytes a pixel, 3 or 4), first applying `disposal`, the
/// disposal of the frame drawn before it. `Ok(Some(delay))` drew an image
/// (its GCE delay, hundredths of a second), and leaves its own disposal in
/// `disposal`; `Ok(None)` reached the trailer; `Err` is logged.
unsafe fn next_frame(
    s: &mut ImageState,
    buf: &[u8],
    cursor: &mut usize,
    canvas: &mut [u8],
    prev: &mut [u8],
    cb: usize,
    bg: [u8; 4],
    scr: &Screen,
    work: Work,
    disposal: &mut Option<(u8, Rect)>,
) -> Result<Option<u16>, ()> {
    // Pending GCE state (applies to the next image descriptor).
    let mut gce_transparent: i16 = -1;
    let mut gce_disposal: u8 = 0;
    let mut gce_delay: u16 = 0;
    loop {
        if *cursor >= buf.len() {
            log(s, b"[img] gif: truncated");
            return Err(());
        }
        let intro = buf[*cursor];
        *cursor += 1;
        match intro {
            0x21 => {
                // Extension. label(1), then sub-blocks.
                if *cursor >= buf.len() {
                    return Err(());
                }
                let label = buf[*cursor];
                *cursor += 1;
                if label == 0xF9 {
                    // Graphics Control Extension: 4-byte body inside
                    // sub-block of size 4.
                    if *cursor + 6 > buf.len() {
                        return Err(());
                    }
                    let blk_size = buf[*cursor] as usize;
                    if blk_size != 4 {
                        // Tolerate odd encodings — still skip via the
                        // generic sub-block walker.
                        *cursor -= 1;
                        if !skip_sub_blocks(buf, cursor) {
                            return Err(());
                        }
                    } else {
                        let gce_packed = buf[*cursor + 1];
                        gce_delay = le_u16(buf, *cursor + 2);
                        let transp_index = buf[*cursor + 4];
                        gce_disposal = (gce_packed >> 2) & 0x07;
                        let transp_flag = (gce_packed & 0x01) != 0;
                        gce_transparent = if transp_flag { transp_index as i16 } else { -1 };
                        *cursor += 5; // 1 size byte + 4 body
                                      // Trailer sub-block (size=0).
                        if !skip_sub_blocks(buf, cursor) {
                            return Err(());
                        }
                    }
                } else {
                    // Other extensions (comment, application,
                    // plain-text): skip via sub-block walker.
                    if !skip_sub_blocks(buf, cursor) {
                        return Err(());
                    }
                }
            }
            0x2C => {
                // The previous frame's disposal, now that another frame
                // follows it.
                if let Some((d, r)) = disposal.take() {
                    dispose(canvas, prev, scr.w, cb, d, r, bg);
                }
                // Image Descriptor. Save canvas if disposal=3
                // applies AFTER this frame.
                if gce_disposal == 3 && prev.len() == canvas.len() {
                    prev.copy_from_slice(canvas);
                }
                let drawn =
                    decode_one_frame(s, buf, cursor, canvas, cb, scr, gce_transparent, work);
                let Some(rect) = drawn else {
                    return Err(());
                };
                *disposal = Some((gce_disposal, rect));
                return Ok(Some(gce_delay));
            }
            0x3B => return Ok(None),
            _ => {
                log(s, b"[img] gif: unknown block");
                return Err(());
            }
        }
    }
}

/// Apply a drawn frame's disposal before the next frame is composited.
fn dispose(
    canvas: &mut [u8],
    prev: &[u8],
    logical_w: usize,
    cb: usize,
    disposal: u8,
    (left, top, w, h): Rect,
    bg: [u8; 4],
) {
    match disposal {
        2 => {
            // Restore-to-background within the frame's bounding box.
            for ry in 0..h {
                let dst_row = (top + ry) * logical_w + left;
                for rx in 0..w {
                    let p = (dst_row + rx) * cb;
                    canvas[p..p + cb].copy_from_slice(&bg[..cb]);
                }
            }
        }
        3 => {
            // Restore-to-previous: replace canvas with `prev`, which the
            // scan allocated because this file has such a frame.
            if prev.len() == canvas.len() {
                canvas.copy_from_slice(prev);
            }
        }
        _ => {} // 0/1: leave as is
    }
}

unsafe fn decode_one_frame(
    s: &mut ImageState,
    buf: &[u8],
    cursor: &mut usize,
    canvas: &mut [u8],
    cb: usize,
    scr: &Screen,
    gce_transparent: i16,
    work: Work,
) -> Option<Rect> {
    let (logical_w, logical_h) = (scr.w, scr.h);
    // Image Descriptor: 9 bytes.
    if *cursor + 9 > buf.len() {
        log(s, b"[img] gif: img desc trunc");
        return None;
    }
    let img_left = le_u16(buf, *cursor) as usize;
    let img_top = le_u16(buf, *cursor + 2) as usize;
    let img_w = le_u16(buf, *cursor + 4) as usize;
    let img_h = le_u16(buf, *cursor + 6) as usize;
    let img_packed = buf[*cursor + 8];
    *cursor += 9;
    if img_w == 0 || img_h == 0 || img_w > 4096 || img_h > 4096 {
        log(s, b"[img] gif: bad img dims");
        return None;
    }
    // Some GIFs encode sub-regions that overflow the logical screen.
    // Tolerate by clipping at render time — we still need to decode the
    // full LZW data so subsequent frames' bit stream stays in sync.
    let lct_present = (img_packed & 0x80) != 0;
    let interlaced = (img_packed & 0x40) != 0;
    let lct_size = if lct_present {
        1usize << ((img_packed & 0x07) + 1)
    } else {
        0
    };

    // Frame palette: either local (if LCT set) or global (else).
    let mut palette = scr.palette;
    if lct_present {
        if *cursor + lct_size * 3 > buf.len() {
            log(s, b"[img] gif: LCT trunc");
            return None;
        }
        for i in 0..lct_size {
            palette[i] = (buf[*cursor], buf[*cursor + 1], buf[*cursor + 2]);
            *cursor += 3;
        }
    } else if !scr.gct_present {
        log(s, b"[img] gif: no palette");
        return None;
    }

    if *cursor >= buf.len() {
        return None;
    }
    let min_code_size = buf[*cursor];
    *cursor += 1;
    if !(2..=8).contains(&min_code_size) {
        log(s, b"[img] gif: bad min code");
        return None;
    }

    // The scan sized `indexed` (and `deint`) for the largest image.
    let indexed = work.indexed;
    let dict = core::slice::from_raw_parts_mut(work.dict as *mut LzwEntry, LZW_DICT_SIZE);
    if !lzw_decode(buf, cursor, min_code_size, dict, indexed, img_w * img_h) {
        log(s, b"[img] gif: lzw decode fail");
        return None;
    }

    // De-interlace if needed.
    let pixel_src = if interlaced {
        deinterlace(indexed, work.deint, img_w, img_h);
        work.deint
    } else {
        indexed
    };

    // Composite frame pixels onto the canvas, honouring transparency.
    let clip_w = if img_left + img_w > logical_w {
        logical_w.saturating_sub(img_left)
    } else {
        img_w
    };
    let clip_h = if img_top + img_h > logical_h {
        logical_h.saturating_sub(img_top)
    } else {
        img_h
    };
    for ry in 0..clip_h {
        let src_row = ry * img_w;
        let dst_row = (img_top + ry) * logical_w + img_left;
        for rx in 0..clip_w {
            let idx = *pixel_src.add(src_row + rx) as i16;
            if idx == gce_transparent {
                continue;
            }
            let (r, g, b) = palette[idx as usize];
            let p = (dst_row + rx) * cb;
            canvas[p..p + cb].copy_from_slice(&[r, g, b, 255][..cb]);
        }
    }

    Some((img_left, img_top, clip_w, clip_h))
}

// ── Sub-block walker ─────────────────────────────────────────────────────

unsafe fn skip_sub_blocks(buf: &[u8], cursor: &mut usize) -> bool {
    loop {
        if *cursor >= buf.len() {
            return false;
        }
        let n = buf[*cursor] as usize;
        *cursor += 1;
        if n == 0 {
            return true;
        }
        if *cursor + n > buf.len() {
            return false;
        }
        *cursor += n;
    }
}

// ── LZW decoder ──────────────────────────────────────────────────────────

unsafe fn lzw_decode(
    buf: &[u8],
    cursor: &mut usize,
    min_code_size: u8,
    dict: &mut [LzwEntry],
    out: *mut u8,
    out_len: usize,
) -> bool {
    let clear_code = 1u16 << min_code_size;
    let eoi_code = clear_code + 1;

    for i in 0..(clear_code as usize) {
        dict[i] = LzwEntry {
            prefix: LZW_INVALID,
            first: i as u8,
            suffix: i as u8,
        };
    }

    let mut next_code = (eoi_code + 1) as u32;
    let mut code_size = (min_code_size + 1) as u32;
    let mut max_code = 1u32 << code_size;
    let mut prev_code: u32 = LZW_INVALID as u32;

    let mut bit_buf: u32 = 0;
    let mut bit_count: u32 = 0;
    let mut sub_block_remaining: usize = 0;

    let mut out_pos: usize = 0;
    let mut stack = [0u8; LZW_DICT_SIZE];

    loop {
        while bit_count < code_size {
            if sub_block_remaining == 0 {
                if *cursor >= buf.len() {
                    return false;
                }
                let n = buf[*cursor] as usize;
                *cursor += 1;
                if n == 0 {
                    return out_pos == out_len;
                }
                sub_block_remaining = n;
            }
            if *cursor >= buf.len() {
                return false;
            }
            bit_buf |= (buf[*cursor] as u32) << bit_count;
            *cursor += 1;
            sub_block_remaining -= 1;
            bit_count += 8;
        }
        let code = bit_buf & ((1u32 << code_size) - 1);
        bit_buf >>= code_size;
        bit_count -= code_size;

        if code == eoi_code as u32 {
            while sub_block_remaining > 0 {
                if *cursor >= buf.len() {
                    return false;
                }
                *cursor += 1;
                sub_block_remaining -= 1;
            }
            return skip_sub_blocks(buf, cursor) && out_pos == out_len;
        }

        if code == clear_code as u32 {
            next_code = (eoi_code + 1) as u32;
            code_size = (min_code_size + 1) as u32;
            max_code = 1u32 << code_size;
            prev_code = LZW_INVALID as u32;
            continue;
        }

        let expand_code = if code < next_code {
            code
        } else if code == next_code && prev_code != LZW_INVALID as u32 {
            prev_code
        } else {
            return false;
        };

        let mut walk = expand_code as u16;
        let mut sp = 0usize;
        loop {
            stack[sp] = dict[walk as usize].suffix;
            sp += 1;
            if dict[walk as usize].prefix == LZW_INVALID {
                break;
            }
            walk = dict[walk as usize].prefix;
            if sp >= stack.len() {
                return false;
            }
        }
        let first_byte = stack[sp - 1];
        while sp > 0 {
            sp -= 1;
            if out_pos >= out_len {
                return out_pos == out_len;
            }
            *out.add(out_pos) = stack[sp];
            out_pos += 1;
        }
        if code == next_code && prev_code != LZW_INVALID as u32 && out_pos < out_len {
            *out.add(out_pos) = first_byte;
            out_pos += 1;
        }

        if prev_code != LZW_INVALID as u32 && (next_code as usize) < LZW_DICT_SIZE {
            dict[next_code as usize] = LzwEntry {
                prefix: prev_code as u16,
                first: dict[prev_code as usize].first,
                suffix: first_byte,
            };
            next_code += 1;
            if next_code == max_code && code_size < LZW_MAX_BITS {
                code_size += 1;
                max_code = 1u32 << code_size;
            }
        }
        prev_code = code;
    }
}

// ── De-interlace ─────────────────────────────────────────────────────────

unsafe fn deinterlace(src: *const u8, dst: *mut u8, w: usize, h: usize) {
    const STARTS: [usize; 4] = [0, 4, 2, 1];
    const STEPS: [usize; 4] = [8, 8, 4, 2];
    let mut src_y = 0usize;
    for pass in 0..4 {
        let mut y = STARTS[pass];
        while y < h {
            core::ptr::copy_nonoverlapping(src.add(src_y * w), dst.add(y * w), w);
            src_y += 1;
            y += STEPS[pass];
        }
    }
}
