// PNG decoder for the unified image codec, with APNG.
//
// Pipeline: PNG signature → IHDR → IDAT chunk accumulation → zlib
// strip → DEFLATE → (optional Adam7 7-pass deinterlace) → per-
// scanline filter unfilter → bit-unpack (1/2/4/16-bit → 8) →
// colour conversion → nearest-neighbour scale → RGB565 or RGBA8.
//
// Supported subset:
//   * IHDR: any width/height (≤ 4096 enforced).
//   * bit_depth: 1, 2, 4, 8, 16 (16-bit samples are reduced to 8-bit
//                via MSB take).
//   * colour types: 0 (grayscale), 2 (RGB), 3 (palette), 4 (G+A),
//                   6 (RGBA). In RGB565 alpha is discarded; in RGBA8 it is
//                   kept, with `tRNS` (palette alpha, or the grey / RGB key
//                   compared at the image's bit depth).
//   * Compression method 0 (DEFLATE), filter method 0.
//   * interlace 0 (no interlace) AND 1 (Adam7).
//
// APNG (PNG Third Edition: `acTL`, `fcTL`, `fdAT`). Under `frames: one` an
// APNG decodes as its default image (`IDAT`), as any PNG decoder without
// APNG support shows it. Firefox instead shows the first animation frame,
// which differs only when no `fcTL` precedes `IDAT` (the default image is
// then not part of the animation); `frames: one` keeps the default image.
// Under `frames: all` (`png_anim_begin`, `png_anim_frame`) every frame is
// composited on an RGBA8 canvas by `anim_canvas` — dispose NONE /
// BACKGROUND / PREVIOUS, blend SOURCE / OVER — and goes out, one per step.
// A default image outside the animation is skipped. The animation's
// structure is checked in full before the first frame: sequence numbers,
// `num_frames`, each `fcTL`'s region and ops, the first frame's region when
// it is the default image, every frame having data. A file that fails
// those checks falls back to its default image, decoded as a still; if that
// is invalid too, the decode fails as any bad PNG does.
//
// Memory (still): a zlib-IDAT accumulator, a 32 KiB DEFLATE window (inside
// the inflater), a raw-bytes buffer sized to the inflated scanline
// stream, and a full-res 8-bits-per-sample assembly buffer all live on the
// heap and are freed before return. Animation: the canvas and, when a frame
// disposes to PREVIOUS, its copy (W × H × 4 each), and the three per-frame
// buffers sized for the largest frame, allocated before the first frame.

use super::super::abi::contracts::video_raster as vr;
use super::super::scale::Nearest;
use super::anim_canvas::{self as ac, Dispose, Region};
use super::{
    anim_alloc, be_u32, ensure_pending, log, log_dims, render_rgba, set_timing, store_px,
    ImageState,
};

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

// Adam7 interlace parameters per pass: (x_start, y_start, x_step, y_step).
const A7_X_START: [usize; 7] = [0, 4, 0, 2, 0, 1, 0];
const A7_Y_START: [usize; 7] = [0, 0, 4, 0, 2, 0, 1];
const A7_X_STEP: [usize; 7] = [8, 8, 4, 4, 2, 2, 1];
const A7_Y_STEP: [usize; 7] = [8, 8, 8, 4, 4, 2, 2];

/// IHDR, checked.
#[derive(Clone, Copy)]
struct Ihdr {
    w: usize,
    h: usize,
    bit_depth: u8,
    colour_type: u8,
    interlace: u8,
    /// Samples a pixel at the image's colour type.
    samples: u8,
}

impl Ihdr {
    fn bits_per_pixel(&self) -> u32 {
        self.samples as u32 * self.bit_depth as u32
    }

    /// Bytes of one filtered scanline of `pixel_w` pixels, filter byte not
    /// counted.
    fn row_bytes(&self, pixel_w: usize) -> usize {
        (pixel_w as u32 * self.bits_per_pixel()).div_ceil(8) as usize
    }

    /// Bytes of the inflated, filtered scanline stream of a `w × h` image.
    fn raw_len(&self, w: usize, h: usize) -> usize {
        if self.interlace == 0 {
            return h * (1 + self.row_bytes(w));
        }
        let mut total = 0usize;
        for p in 0..7 {
            let (xs, ys) = (A7_X_STEP[p], A7_Y_STEP[p]);
            // Never zero; the test keeps a division-by-zero panic path (which
            // a PIC module cannot link) out of the build.
            if xs == 0 || ys == 0 {
                continue;
            }
            let pw = w.saturating_sub(A7_X_START[p]).div_ceil(xs);
            let ph = h.saturating_sub(A7_Y_START[p]).div_ceil(ys);
            if pw == 0 || ph == 0 {
                continue;
            }
            total += ph * (1 + self.row_bytes(pw));
        }
        total
    }
}

/// Signature and IHDR; the offset of the chunk after IHDR.
unsafe fn parse_ihdr(s: &mut ImageState, buf: &[u8]) -> Option<(Ihdr, usize)> {
    if buf.len() < 8 + 8 + 13 + 4 {
        log(s, b"[img] png: too short");
        return None;
    }
    if &buf[0..8] != PNG_SIG {
        log(s, b"[img] png: bad sig");
        return None;
    }

    // ── IHDR ────────────────────────────────────────────────────────────
    let (ihdr_len, ihdr_type, ihdr_data, next) = match read_chunk(buf, 8) {
        Some(c) => c,
        None => {
            log(s, b"[img] png: IHDR read fail");
            return None;
        }
    };
    if ihdr_type != *b"IHDR" || ihdr_len != 13 {
        log(s, b"[img] png: missing IHDR");
        return None;
    }
    let src_w = be_u32(ihdr_data, 0) as usize;
    let src_h = be_u32(ihdr_data, 4) as usize;
    let bit_depth = ihdr_data[8];
    let colour_type = ihdr_data[9];
    let compress = ihdr_data[10];
    let filter = ihdr_data[11];
    let interlace = ihdr_data[12];
    if src_w == 0 || src_h == 0 || src_w > 4096 || src_h > 4096 {
        log(s, b"[img] png: bad dims");
        return None;
    }
    if compress != 0 || filter != 0 || interlace > 1 {
        log(s, b"[img] png: unsupported method");
        return None;
    }
    let samples = match colour_type {
        0 => 1, // grayscale
        2 => 3, // RGB
        3 => 1, // palette (1-byte index, only for bit_depth ≤ 8)
        4 => 2, // grayscale + alpha
        6 => 4, // RGBA
        _ => {
            log(s, b"[img] png: bad colour type");
            return None;
        }
    };
    // [PNG 11.2.2] bit depth is constrained per colour type. The three checks
    // below implement that table exhaustively:
    //   0 (grey)          1, 2, 4, 8, 16
    //   3 (palette)       1, 2, 4, 8
    //   2, 4, 6 (colour)  8, 16
    //
    // There was an `allowed_depths` bitmask here that computed the same thing
    // and was then discarded with `let _ =`. It was also wrong — four bits set
    // for the five depths of colour type 0 — so wiring it up would have
    // rejected valid images. Deleted rather than fixed: the explicit checks
    // already cover the table, and one statement of a rule beats two.
    if !matches!(bit_depth, 1 | 2 | 4 | 8 | 16) {
        log(s, b"[img] png: bad bit_depth");
        return None;
    }
    if colour_type == 3 && bit_depth == 16 {
        log(s, b"[img] png: palette+16 invalid");
        return None;
    }
    if matches!(colour_type, 2 | 4 | 6) && bit_depth < 8 {
        log(s, b"[img] png: RGB needs 8/16 depth");
        return None;
    }
    Some((
        Ihdr {
            w: src_w,
            h: src_h,
            bit_depth,
            colour_type,
            interlace,
            samples,
        },
        next,
    ))
}

/// `PLTE` and `tRNS`: the palette as RGBA8 (alpha from `tRNS`, else 255),
/// and the grey or RGB key `tRNS` gives colour types 0 and 2.
struct Colours {
    rgba: [u8; 1024],
    len: usize,
    key: Option<[u16; 3]>,
}

/// The chunks after IHDR: the colours, and the IDAT bytes in all.
struct Chunks {
    colours: Colours,
    idat_total: usize,
    /// An `acTL` precedes the first IDAT: the file is an APNG.
    animated: bool,
}

/// Walk the chunks from `cur` to IEND, as the still decode always has.
unsafe fn parse_chunks(s: &mut ImageState, buf: &[u8], cur: usize, hdr: &Ihdr) -> Option<Chunks> {
    let mut c = Chunks {
        colours: Colours {
            rgba: [0u8; 1024],
            len: 0,
            key: None,
        },
        idat_total: 0,
        animated: false,
    };
    for i in 0..256 {
        c.colours.rgba[i * 4 + 3] = 255;
    }
    let mut walk = cur;
    let mut saw_iend = false;
    loop {
        let (clen, ctype, cdata, cnext) = match read_chunk(buf, walk) {
            Some(c) => c,
            None => {
                log(s, b"[img] png: chunk parse fail");
                return None;
            }
        };
        if ctype == *b"PLTE" {
            let entries = (clen as usize) / 3;
            if entries > 256 || cdata.len() < entries * 3 {
                log(s, b"[img] png: bad PLTE");
                return None;
            }
            for i in 0..entries {
                c.colours.rgba[i * 4..i * 4 + 3].copy_from_slice(&cdata[i * 3..i * 3 + 3]);
            }
            c.colours.len = entries;
        } else if ctype == *b"tRNS" {
            match hdr.colour_type {
                3 => {
                    for (i, &a) in cdata.iter().take(256).enumerate() {
                        c.colours.rgba[i * 4 + 3] = a;
                    }
                }
                0 if cdata.len() >= 2 => {
                    let g = u16::from_be_bytes([cdata[0], cdata[1]]);
                    c.colours.key = Some([g, g, g]);
                }
                2 if cdata.len() >= 6 => {
                    c.colours.key = Some([
                        u16::from_be_bytes([cdata[0], cdata[1]]),
                        u16::from_be_bytes([cdata[2], cdata[3]]),
                        u16::from_be_bytes([cdata[4], cdata[5]]),
                    ]);
                }
                _ => {}
            }
        } else if ctype == *b"acTL" && c.idat_total == 0 {
            c.animated = true;
        } else if ctype == *b"IDAT" {
            c.idat_total += clen as usize;
        } else if ctype == *b"IEND" {
            saw_iend = true;
            break;
        }
        walk = cnext;
        if walk >= buf.len() {
            break;
        }
    }
    if !saw_iend {
        log(s, b"[img] png: no IEND");
        return None;
    }
    if c.idat_total == 0 {
        log(s, b"[img] png: no IDAT");
        return None;
    }
    Some(c)
}

/// Check a zlib stream's header and strip it and the Adler-32: the raw
/// DEFLATE data the inflater takes.
unsafe fn zlib_body<'a>(s: &mut ImageState, zlib: &'a [u8]) -> Option<&'a [u8]> {
    if zlib.len() < 6 {
        log(s, b"[img] png: zlib too short");
        return None;
    }
    let cmf = zlib[0];
    let flg = zlib[1];
    if (cmf & 0x0F) != 8 || (flg & 0x20) != 0 {
        log(s, b"[img] png: bad zlib header");
        return None;
    }
    Some(&zlib[2..zlib.len() - 4])
}

/// Bytes a pixel of the unpacked image: today's samples (alpha dropped),
/// or 4 (RGBA8, palette and key resolved) when `alpha`.
fn full_spp(colour_type: u8, alpha: bool) -> usize {
    if alpha {
        return 4;
    }
    match colour_type {
        0 | 3 => 1, // 1 byte: grayscale or palette index
        2 => 3,     // RGB
        4 => 1,     // grayscale (alpha dropped)
        _ => 3,     // 6: RGB (alpha dropped)
    }
}

/// Unfilter the inflated scanlines `raw` of a `w × h` image and unpack them
/// into `full` (`full_spp` bytes a pixel), through every Adam7 pass when
/// interlaced. False, logged, on a bad filter type.
unsafe fn unpack_image(
    s: &mut ImageState,
    raw: &mut [u8],
    full: &mut [u8],
    w: usize,
    h: usize,
    hdr: &Ihdr,
    colours: &Colours,
    alpha: bool,
) -> bool {
    let bpp_bytes = hdr.bits_per_pixel().div_ceil(8) as usize; // filter neighbour stride
    let spp = full_spp(hdr.colour_type, alpha);
    let full_stride = w * spp;
    let row = |row_in: &[u8], row_out: &mut [u8], pw: usize| {
        if alpha {
            unpack_row_rgba(row_in, row_out, pw, hdr, colours);
        } else {
            unpack_row(
                row_in,
                row_out,
                pw,
                hdr.bit_depth,
                hdr.samples,
                hdr.colour_type,
                spp,
            );
        }
    };

    if hdr.interlace == 0 {
        // Single pass = full image. Unfilter then copy bit-unpacked
        // / depth-reduced samples row-by-row into `full`.
        let rstride = 1 + hdr.row_bytes(w);
        if !unfilter(raw, w, h, bpp_bytes, rstride) {
            log(s, b"[img] png: unfilter fail");
            return false;
        }
        for y in 0..h {
            row(
                &raw[y * rstride + 1..y * rstride + rstride],
                &mut full[y * full_stride..y * full_stride + full_stride],
                w,
            );
        }
        return true;
    }
    // 7-pass Adam7. Walk each pass: unfilter its own scanline
    // group, unpack samples, scatter into `full` at the correct
    // (x_start + col * x_step, y_start + row * y_step) positions.
    let mut raw_off = 0usize;
    for p in 0..7 {
        let xs = A7_X_STEP[p];
        let ys = A7_Y_STEP[p];
        if xs == 0 || ys == 0 {
            continue;
        }
        let pw = w.saturating_sub(A7_X_START[p]).div_ceil(xs);
        let ph = h.saturating_sub(A7_Y_START[p]).div_ceil(ys);
        if pw == 0 || ph == 0 {
            continue;
        }
        let rstride = 1 + hdr.row_bytes(pw);
        let pass_len = ph * rstride;
        let pass_buf = &mut raw[raw_off..raw_off + pass_len];
        if !unfilter(pass_buf, pw, ph, bpp_bytes, rstride) {
            log(s, b"[img] png: pass unfilter fail");
            return false;
        }
        // Temporary row scratch (max width = 4096 px, 4 bytes each).
        let mut scratch = [0u8; 4096 * 4];
        for ry in 0..ph {
            row(
                &pass_buf[ry * rstride + 1..ry * rstride + rstride],
                &mut scratch[..pw * spp],
                pw,
            );
            let dst_y = A7_Y_START[p] + ry * ys;
            for rx in 0..pw {
                let dst_x = A7_X_START[p] + rx * xs;
                let src_off = rx * spp;
                let dst_off = dst_y * full_stride + dst_x * spp;
                full[dst_off..dst_off + spp].copy_from_slice(&scratch[src_off..src_off + spp]);
            }
        }
        raw_off += pass_len;
    }
    true
}

// ── Still decode ─────────────────────────────────────────────────────────

pub unsafe fn png_decode(s: &mut ImageState) -> bool {
    let buf = core::slice::from_raw_parts(s.encoded, s.encoded_used as usize);
    let Some((hdr, cur)) = parse_ihdr(s, buf) else {
        return false;
    };
    let Some(chunks) = parse_chunks(s, buf, cur, &hdr) else {
        return false;
    };
    let (src_w, src_h) = (hdr.w, hdr.h);
    let idat_total = chunks.idat_total;
    let colours = &chunks.colours;
    let alpha = s.out_format == vr::FORMAT_RGBA8;

    let zlib_raw = ((*s.syscalls).heap_alloc)(idat_total as u32);
    if zlib_raw.is_null() {
        log(s, b"[img] png: zlib alloc fail");
        return false;
    }
    let zlib_buf = core::slice::from_raw_parts_mut(zlib_raw, idat_total);
    let zlib_pos = gather(buf, cur, false, zlib_buf);

    // ── Inflate zlib(IDAT) → raw filtered scanline stream ───────────────
    let Some(body) = zlib_body(s, &zlib_buf[..zlib_pos]) else {
        ((*s.syscalls).heap_free)(zlib_raw);
        return false;
    };

    // For interlaced PNGs the stream is the concatenation of 7
    // mini-images. Each pass has its own (pass_w, pass_h) and its
    // own filtered scanline group.
    let raw_len = hdr.raw_len(src_w, src_h);
    if raw_len == 0 {
        ((*s.syscalls).heap_free)(zlib_raw);
        log(s, b"[img] png: zero raw len");
        return false;
    }
    let raw_ptr = ((*s.syscalls).heap_alloc)(raw_len as u32);
    if raw_ptr.is_null() {
        ((*s.syscalls).heap_free)(zlib_raw);
        log(s, b"[img] png: raw alloc fail");
        return false;
    }

    let inflate_ok = super::deflate::inflate(body, raw_ptr, raw_len, s.syscalls);
    ((*s.syscalls).heap_free)(zlib_raw);
    if !inflate_ok {
        ((*s.syscalls).heap_free)(raw_ptr);
        log(s, b"[img] png: inflate fail");
        return false;
    }

    // ── Unfilter + (if interlaced) assemble into a full-res 8bpp buf ───
    let full_samples_per_pixel = full_spp(hdr.colour_type, alpha);
    let full_stride = src_w * full_samples_per_pixel;
    let full_buf = ((*s.syscalls).heap_alloc)((full_stride * src_h) as u32);
    if full_buf.is_null() {
        ((*s.syscalls).heap_free)(raw_ptr);
        log(s, b"[img] png: full alloc fail");
        return false;
    }

    let raw = core::slice::from_raw_parts_mut(raw_ptr, raw_len);
    let full = core::slice::from_raw_parts_mut(full_buf, full_stride * src_h);
    let ok = unpack_image(s, raw, full, src_w, src_h, &hdr, colours, alpha);
    ((*s.syscalls).heap_free)(raw_ptr);
    if !ok {
        ((*s.syscalls).heap_free)(full_buf);
        return false;
    }

    // ── Render: scale + colour-convert → pending ────────────────────────
    let ok = if alpha {
        render_rgba(s, full, src_w, src_h)
    } else {
        render_rgb(s, full, &hdr, colours)
    };
    ((*s.syscalls).heap_free)(full_buf);
    if !ok {
        return false;
    }
    let (dst_w, dst_h) = (s.dst_w as u32, s.dst_h as u32);
    log_dims(
        s,
        b"[img] decoded ",
        src_w as u32,
        src_h as u32,
        dst_w,
        dst_h,
    );
    true
}

/// Scale the unpacked image (today's samples, alpha dropped) into
/// `pending[]` as opaque pixels.
unsafe fn render_rgb(s: &mut ImageState, full: &[u8], hdr: &Ihdr, colours: &Colours) -> bool {
    let (src_w, src_h) = (hdr.w, hdr.h);
    let dst_w = s.dst_w as usize;
    let dst_h = s.dst_h as usize;
    if !ensure_pending(s, dst_w, dst_h) {
        return false;
    }
    let spp = full_spp(hdr.colour_type, false);
    let full_stride = src_w * spp;
    let mut ymap = Nearest::new(src_h, dst_h);
    let mut xmap = Nearest::new(src_w, dst_w);

    for dy in 0..dst_h {
        let row_off = ymap.index() * full_stride;
        xmap.restart();
        for dx in 0..dst_w {
            let sx = xmap.index();
            let px = row_off + sx * spp;
            let (r, g, b) = match hdr.colour_type {
                0 | 4 => {
                    let v = full[px];
                    (v, v, v)
                }
                2 | 6 => (full[px], full[px + 1], full[px + 2]),
                3 => {
                    let idx = full[px] as usize;
                    if idx < colours.len {
                        let p = &colours.rgba[idx * 4..idx * 4 + 3];
                        (p[0], p[1], p[2])
                    } else {
                        (0, 0, 0)
                    }
                }
                _ => (0, 0, 0),
            };
            store_px(s, dy * dst_w + dx, r, g, b, 255);
            xmap.advance();
        }
        ymap.advance();
    }
    true
}

/// Copy the image data of the chunks from `from` into `to`, up to the next
/// `fcTL` (when `frame`) or IEND: every IDAT's data, and every fdAT's after
/// its sequence number. Returns the bytes copied. The structure was
/// checked by the caller's walk.
fn gather(buf: &[u8], from: usize, frame: bool, to: &mut [u8]) -> usize {
    let mut pos = 0usize;
    let mut walk = from;
    while let Some((_, ctype, cdata, cnext)) = read_chunk(buf, walk) {
        let data = match &ctype {
            b"IDAT" => cdata,
            b"fdAT" if frame && cdata.len() >= 4 => &cdata[4..],
            b"fcTL" if frame => break,
            b"IEND" => break,
            _ => &[][..],
        };
        let n = data.len().min(to.len() - pos);
        to[pos..pos + n].copy_from_slice(&data[..n]);
        pos += n;
        walk = cnext;
    }
    pos
}

// ── APNG (`frames: all`) ─────────────────────────────────────────────────

/// One `fcTL`, parsed.
#[derive(Clone, Copy)]
struct FrameCtl {
    seq: u32,
    region: Region,
    delay_num: u16,
    delay_den: u16,
    dispose_op: u8,
    blend_op: u8,
}

fn parse_fctl(d: &[u8]) -> Option<FrameCtl> {
    if d.len() != 26 {
        return None;
    }
    Some(FrameCtl {
        seq: be_u32(d, 0),
        region: Region {
            w: be_u32(d, 4),
            h: be_u32(d, 8),
            x: be_u32(d, 12),
            y: be_u32(d, 16),
        },
        delay_num: u16::from_be_bytes([d[20], d[21]]),
        delay_den: u16::from_be_bytes([d[22], d[23]]),
        dispose_op: d[24],
        blend_op: d[25],
    })
}

/// What a check of the animation's structure finds.
struct AnimScan {
    num_frames: u32,
    num_plays: u32,
    /// Offset of the first `fcTL`.
    first: usize,
    /// Some frame after the first disposes to PREVIOUS.
    previous: bool,
    /// The largest frame's zlib bytes, inflated scanlines, and pixels.
    max_zlib: usize,
    max_raw: usize,
    max_px: usize,
}

/// Check the animation chunks from `cur` (PNG Third Edition, `acTL`,
/// `fcTL`, `fdAT`), sizing the per-frame buffers. `Err` names what is
/// malformed.
fn scan_animation(buf: &[u8], cur: usize, hdr: &Ihdr) -> Result<AnimScan, &'static [u8]> {
    let mut sc = AnimScan {
        num_frames: 0,
        num_plays: 0,
        first: 0,
        previous: false,
        max_zlib: 0,
        max_raw: 0,
        max_px: 0,
    };
    let mut actl = false;
    let mut seq = 0u32;
    let mut fctls = 0u32;
    let mut seen_idat = false;
    let mut idat_ended = false;
    // The open frame: it reads IDAT (it precedes the first IDAT), and its
    // data bytes so far.
    let mut open: Option<(bool, usize)> = None;
    let mut walk = cur;
    loop {
        let Some((_, ctype, d, next)) = read_chunk(buf, walk) else {
            return Err(b"chunk parse fail");
        };
        if seen_idat && &ctype != b"IDAT" {
            idat_ended = true;
        }
        match &ctype {
            b"acTL" => {
                if actl || seen_idat || d.len() != 8 {
                    return Err(b"bad acTL");
                }
                actl = true;
                sc.num_frames = be_u32(d, 0);
                sc.num_plays = be_u32(d, 4);
                if sc.num_frames == 0 {
                    return Err(b"acTL num_frames 0");
                }
            }
            b"fcTL" => {
                if let Some((_, 0)) = open {
                    return Err(b"frame without data");
                }
                let Some(f) = parse_fctl(d) else {
                    return Err(b"bad fcTL");
                };
                if f.seq != seq {
                    return Err(b"fcTL sequence");
                }
                seq += 1;
                if !f.region.fits(hdr.w as u32, hdr.h as u32) || f.dispose_op > 2 || f.blend_op > 1
                {
                    return Err(b"bad fcTL");
                }
                let before_idat = !seen_idat;
                if before_idat
                    && (fctls != 0
                        || f.region
                            != (Region {
                                x: 0,
                                y: 0,
                                w: hdr.w as u32,
                                h: hdr.h as u32,
                            }))
                {
                    return Err(b"first fcTL region");
                }
                if fctls == 0 {
                    sc.first = walk;
                } else if f.dispose_op == 2 {
                    sc.previous = true;
                }
                fctls += 1;
                let (fw, fh) = (f.region.w as usize, f.region.h as usize);
                sc.max_px = sc.max_px.max(fw * fh);
                sc.max_raw = sc.max_raw.max(hdr.raw_len(fw, fh));
                open = Some((before_idat, 0));
            }
            b"IDAT" => {
                if idat_ended {
                    return Err(b"IDAT not contiguous");
                }
                seen_idat = true;
                if let Some((true, n)) = open {
                    open = Some((true, n + d.len()));
                    sc.max_zlib = sc.max_zlib.max(n + d.len());
                }
            }
            b"fdAT" => {
                if d.len() < 4 {
                    return Err(b"bad fdAT");
                }
                if be_u32(d, 0) != seq {
                    return Err(b"fdAT sequence");
                }
                seq += 1;
                let Some((false, n)) = open else {
                    return Err(b"fdAT outside a frame");
                };
                open = Some((false, n + d.len() - 4));
                sc.max_zlib = sc.max_zlib.max(n + d.len() - 4);
            }
            b"IEND" => break,
            _ => {}
        }
        walk = next;
    }
    if !actl {
        return Err(b"no acTL");
    }
    if let Some((_, 0)) = open {
        return Err(b"frame without data");
    }
    if fctls != sc.num_frames {
        return Err(b"num_frames mismatch");
    }
    Ok(sc)
}

/// Log `[img] apng: <what>; default image`.
unsafe fn log_fallback(s: &mut ImageState, what: &[u8]) {
    let mut msg = [0u8; 48];
    let mut n = 0;
    for part in [&b"[img] apng: "[..], what, &b"; default image"[..]] {
        let take = part.len().min(msg.len() - n);
        msg[n..n + take].copy_from_slice(&part[..take]);
        n += take;
    }
    log(s, &msg[..n]);
}

/// Start a PNG under `frames: all`. An APNG whose animation checks out is
/// scanned, its canvas and per-frame buffers allocated (refused, before any
/// output, when they do not fit the arena), and its frames follow, one a
/// step, from [`png_anim_frame`]. Any other PNG, and an APNG whose
/// animation is malformed, decodes as a still: its default image.
pub unsafe fn png_anim_begin(s: &mut ImageState) -> bool {
    let buf = core::slice::from_raw_parts(s.encoded, s.encoded_used as usize);
    let Some((hdr, cur)) = parse_ihdr(s, buf) else {
        return false;
    };
    let Some(chunks) = parse_chunks(s, buf, cur, &hdr) else {
        return false;
    };
    if !chunks.animated {
        return png_decode(s);
    }
    let sc = match scan_animation(buf, cur, &hdr) {
        Ok(sc) => sc,
        Err(what) => {
            log_fallback(s, what);
            return png_decode(s);
        }
    };
    let size = hdr.w * hdr.h * ac::BPP;
    s.anim.canvas = anim_alloc(s, size, b"[img] apng: canvas exceeds arena");
    if s.anim.canvas.is_null() {
        return false;
    }
    ac::clear_all(core::slice::from_raw_parts_mut(s.anim.canvas, size));
    if sc.previous {
        s.anim.prev = anim_alloc(s, size, b"[img] apng: prev exceeds arena");
        if s.anim.prev.is_null() {
            return false;
        }
    }
    let lens = [sc.max_zlib, sc.max_raw, sc.max_px * ac::BPP];
    for (i, len) in lens.into_iter().enumerate() {
        s.anim.work[i] = anim_alloc(s, len, b"[img] apng: frame exceeds arena");
        if s.anim.work[i].is_null() {
            return false;
        }
        s.anim.work_len[i] = len as u32;
    }
    let a = &mut s.anim;
    a.w = hdr.w as u32;
    a.h = hdr.h as u32;
    a.palette = chunks.colours.rgba;
    a.palette_len = chunks.colours.len as u32;
    a.bit_depth = hdr.bit_depth;
    a.colour_type = hdr.colour_type;
    a.interlace = hdr.interlace;
    a.has_key = u8::from(chunks.colours.key.is_some());
    a.key = chunks.colours.key.unwrap_or([0; 3]);
    a.cursor = sc.first as u32;
    a.index = 0;
    a.count = sc.num_frames;
    a.stated_count = sc.num_frames;
    a.plays = sc.num_plays;
    a.drawn = 0;
    a.active = 1;
    true
}

/// Decode the next frame, composite it, render the canvas into
/// `pending[]`, and owe its timing record.
pub unsafe fn png_anim_frame(s: &mut ImageState) -> bool {
    let buf = core::slice::from_raw_parts(s.encoded, s.encoded_used as usize);
    let a = &s.anim;
    let hdr = Ihdr {
        w: a.w as usize,
        h: a.h as usize,
        bit_depth: a.bit_depth,
        colour_type: a.colour_type,
        interlace: a.interlace,
        samples: match a.colour_type {
            2 => 3,
            4 => 2,
            6 => 4,
            _ => 1,
        },
    };
    let colours = Colours {
        rgba: a.palette,
        len: a.palette_len as usize,
        key: (a.has_key != 0).then_some(a.key),
    };
    // The scan checked every chunk this walk reads.
    let Some((_, _, d, next)) = read_chunk(buf, a.cursor as usize) else {
        return false;
    };
    let Some(f) = parse_fctl(d) else {
        return false;
    };
    let zlib = core::slice::from_raw_parts_mut(a.work[0], a.work_len[0] as usize);
    let n = gather(buf, next, true, zlib);
    // The next frame's fcTL, or IEND.
    let mut walk = next;
    while let Some((_, ctype, _, cnext)) = read_chunk(buf, walk) {
        if &ctype == b"fcTL" || &ctype == b"IEND" {
            break;
        }
        walk = cnext;
    }
    s.anim.cursor = walk as u32;

    let (fw, fh) = (f.region.w as usize, f.region.h as usize);
    let raw_len = hdr.raw_len(fw, fh);
    let raw = core::slice::from_raw_parts_mut(s.anim.work[1], raw_len);
    let px = core::slice::from_raw_parts_mut(s.anim.work[2], fw * fh * ac::BPP);
    let Some(body) = zlib_body(s, &zlib[..n]) else {
        return false;
    };
    if !super::deflate::inflate(body, raw.as_mut_ptr(), raw_len, s.syscalls) {
        log(s, b"[img] apng: frame inflate fail");
        return false;
    }
    if !unpack_image(s, raw, px, fw, fh, &hdr, &colours, true) {
        return false;
    }

    // Composite: the last frame's disposal, then this frame.
    let a = &mut s.anim;
    let cw = a.w as usize;
    let size = cw * a.h as usize * ac::BPP;
    let canvas = core::slice::from_raw_parts_mut(a.canvas, size);
    let prev: &mut [u8] = if a.prev.is_null() {
        &mut []
    } else {
        core::slice::from_raw_parts_mut(a.prev, size)
    };
    if a.drawn != 0 {
        match Dispose::from_apng(a.dispose) {
            Some(Dispose::Background) => ac::clear(canvas, cw, a.rect),
            Some(Dispose::Previous) if !prev.is_empty() => {
                ac::copy_region(prev, canvas, cw, a.rect);
            }
            _ => {}
        }
    }
    // The first frame's PREVIOUS is BACKGROUND (PNG Third Edition, `fcTL`).
    let dispose = match (a.index, f.dispose_op) {
        (0, 2) => 1,
        (_, op) => op,
    };
    if dispose == 2 && !prev.is_empty() {
        ac::copy_region(canvas, prev, cw, f.region);
    }
    ac::draw(canvas, cw, f.region, px, f.blend_op == 1);
    a.dispose = dispose;
    a.rect = f.region;
    a.drawn = 1;

    let (w, h) = (a.w as usize, a.h as usize);
    if !render_rgba(s, canvas, w, h) {
        return false;
    }
    let a = &s.anim;
    let rec = ac::timing_record(
        a.index,
        ac::apng_delay_ms(f.delay_num, f.delay_den),
        a.stated_count,
        a.plays,
    );
    set_timing(s, rec);
    true
}

// ── Row unpack to RGBA8 ──────────────────────────────────────────────────

/// One row of raw samples to RGBA8 (`row_out`, `pixel_w × 4`), keeping
/// alpha: 16-bit samples by their high byte, sub-byte grey expanded,
/// palette indices through the RGBA palette (an index past `PLTE` is opaque
/// black), and the `tRNS` key compared at the image's own bit depth.
fn unpack_row_rgba(row_in: &[u8], row_out: &mut [u8], pixel_w: usize, hdr: &Ihdr, c: &Colours) {
    let ct = hdr.colour_type;
    let s = hdr.samples as usize;
    let alpha_of = |v: [u16; 3]| -> u8 {
        match c.key {
            Some(k) if (ct == 0 && v[0] == k[0]) || (ct == 2 && v == k) => 0,
            _ => 255,
        }
    };
    for x in 0..pixel_w {
        let o = x * 4;
        let px: [u8; 4] = match hdr.bit_depth {
            8 => {
                let i = x * s;
                match ct {
                    0 => {
                        let v = row_in[i];
                        [v, v, v, alpha_of([v as u16; 3])]
                    }
                    2 => {
                        let (r, g, b) = (row_in[i], row_in[i + 1], row_in[i + 2]);
                        [r, g, b, alpha_of([r as u16, g as u16, b as u16])]
                    }
                    3 => palette_px(c, row_in[i] as usize),
                    4 => [row_in[i], row_in[i], row_in[i], row_in[i + 1]],
                    _ => [row_in[i], row_in[i + 1], row_in[i + 2], row_in[i + 3]],
                }
            }
            16 => {
                let i = x * s * 2;
                let w16 = |k: usize| u16::from_be_bytes([row_in[i + 2 * k], row_in[i + 2 * k + 1]]);
                match ct {
                    0 => {
                        let v = row_in[i];
                        [v, v, v, alpha_of([w16(0); 3])]
                    }
                    2 => [
                        row_in[i],
                        row_in[i + 2],
                        row_in[i + 4],
                        alpha_of([w16(0), w16(1), w16(2)]),
                    ],
                    4 => [row_in[i], row_in[i], row_in[i], row_in[i + 2]],
                    _ => [row_in[i], row_in[i + 2], row_in[i + 4], row_in[i + 6]],
                }
            }
            depth => {
                // 1, 2, 4: grey or palette, MSB-first. (mask, mul) from a
                // literal match, as in `unpack_row`.
                let (mask, mul) = match depth {
                    1 => (1u8, 255u8),
                    2 => (3u8, 85u8),
                    _ => (15u8, 17u8),
                };
                let bit_idx = x * depth as usize;
                let shift = 8 - (bit_idx % 8) - depth as usize;
                let v = (row_in[bit_idx / 8] >> shift) & mask;
                if ct == 3 {
                    palette_px(c, v as usize)
                } else {
                    let g = v.wrapping_mul(mul);
                    [g, g, g, alpha_of([v as u16; 3])]
                }
            }
        };
        row_out[o..o + 4].copy_from_slice(&px);
    }
}

fn palette_px(c: &Colours, idx: usize) -> [u8; 4] {
    if idx < c.len {
        let p = &c.rgba[idx * 4..idx * 4 + 4];
        [p[0], p[1], p[2], p[3]]
    } else {
        [0, 0, 0, 255]
    }
}

// ── PNG chunk reader ────────────────────────────────────────────────────

fn read_chunk(buf: &[u8], pos: usize) -> Option<(u32, [u8; 4], &[u8], usize)> {
    if pos + 8 > buf.len() {
        return None;
    }
    let len = be_u32(buf, pos);
    let type_bytes = [buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]];
    let data_start = pos + 8;
    let data_end = data_start + len as usize;
    let chunk_end = data_end + 4; // skip CRC
    if chunk_end > buf.len() {
        return None;
    }
    Some((len, type_bytes, &buf[data_start..data_end], chunk_end))
}

// ── Scanline filter unfilter (in place, per-pass) ───────────────────────

unsafe fn unfilter(raw: &mut [u8], src_w: usize, src_h: usize, bpp: usize, rstride: usize) -> bool {
    let row_pixel_bytes = rstride - 1;
    for row in 0..src_h {
        let row_off = row * rstride;
        let filter = raw[row_off];
        let prev_row_off = if row > 0 {
            row_off - rstride
        } else {
            usize::MAX
        };
        for i in 0..row_pixel_bytes {
            let raw_byte = raw[row_off + 1 + i];
            let left = if i >= bpp {
                raw[row_off + 1 + i - bpp]
            } else {
                0
            };
            let above = if prev_row_off != usize::MAX {
                raw[prev_row_off + 1 + i]
            } else {
                0
            };
            let upper_left = if prev_row_off != usize::MAX && i >= bpp {
                raw[prev_row_off + 1 + i - bpp]
            } else {
                0
            };
            let recon = match filter {
                0 => raw_byte,
                1 => raw_byte.wrapping_add(left),
                2 => raw_byte.wrapping_add(above),
                3 => raw_byte.wrapping_add(((left as u16 + above as u16) / 2) as u8),
                4 => raw_byte.wrapping_add(paeth(left, above, upper_left)),
                _ => return false,
            };
            raw[row_off + 1 + i] = recon;
        }
    }
    let _ = src_w;
    true
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let pa = (b as i32 - c as i32).unsigned_abs() as i32;
    let pb = (a as i32 - c as i32).unsigned_abs() as i32;
    let pc = ((a as i32 + b as i32) - 2 * c as i32).unsigned_abs() as i32;
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

// ── Bit-unpack + depth reduction (1/2/4/16 → 8) ─────────────────────────
//
// Takes one row of filtered/unfiltered raw bytes (`row_in`, length =
// row_bytes(pixel_w) = ceil(pixel_w × samples × bit_depth / 8)) and
// produces one row of 8-bits-per-sample data into `row_out` (length =
// pixel_w × full_samples_per_pixel). Depth-1/2/4 samples are
// expanded by replicating the high bits across the 8-bit slot
// (255/((1<<depth)-1) scale). Depth-16 takes the high byte only.

unsafe fn unpack_row(
    row_in: &[u8],
    row_out: &mut [u8],
    pixel_w: usize,
    bit_depth: u8,
    samples: u8,
    colour_type: u8,
    out_samples_per_pixel: usize,
) {
    let s = samples as usize;
    match bit_depth {
        8 => {
            // Direct copy or drop trailing alpha channel.
            for x in 0..pixel_w {
                let in_off = x * s;
                let out_off = x * out_samples_per_pixel;
                match colour_type {
                    0 => row_out[out_off] = row_in[in_off],
                    2 => {
                        row_out[out_off] = row_in[in_off];
                        row_out[out_off + 1] = row_in[in_off + 1];
                        row_out[out_off + 2] = row_in[in_off + 2];
                    }
                    3 => row_out[out_off] = row_in[in_off],
                    4 => row_out[out_off] = row_in[in_off], // drop alpha (in_off+1)
                    6 => {
                        row_out[out_off] = row_in[in_off];
                        row_out[out_off + 1] = row_in[in_off + 1];
                        row_out[out_off + 2] = row_in[in_off + 2];
                        // alpha (in_off+3) dropped
                    }
                    _ => {}
                }
            }
        }
        16 => {
            // 2 bytes per sample. Take MSB.
            for x in 0..pixel_w {
                let in_off = x * s * 2;
                let out_off = x * out_samples_per_pixel;
                match colour_type {
                    0 => row_out[out_off] = row_in[in_off],
                    2 => {
                        row_out[out_off] = row_in[in_off];
                        row_out[out_off + 1] = row_in[in_off + 2];
                        row_out[out_off + 2] = row_in[in_off + 4];
                    }
                    4 => row_out[out_off] = row_in[in_off],
                    6 => {
                        row_out[out_off] = row_in[in_off];
                        row_out[out_off + 1] = row_in[in_off + 2];
                        row_out[out_off + 2] = row_in[in_off + 4];
                    }
                    _ => {}
                }
            }
        }
        // 1, 2, 4: sub-byte packing. Per spec bytes hold samples
        // MSB-first, padded to a byte at the end of each scanline.
        // (mask, mul) come from a literal match instead of `1<<d -
        // 1` arithmetic so the PIC linker doesn't pull in a
        // panic_const_div_by_zero — mask is provably non-zero, but
        // the analysis doesn't survive the shift.
        1 | 2 | 4 => {
            let (mask, mul) = match bit_depth {
                1 => (1u8, 255u8),
                2 => (3u8, 85u8),
                4 => (15u8, 17u8),
                _ => return,
            };
            for x in 0..pixel_w {
                let bit_idx = x * (bit_depth as usize);
                let byte_idx = bit_idx / 8;
                let shift = 8 - (bit_idx % 8) - (bit_depth as usize);
                let v = (row_in[byte_idx] >> shift) & mask;
                let out_off = x * out_samples_per_pixel;
                // colour_type ∈ {0, 3}: 1 sample per pixel.
                if colour_type == 3 {
                    row_out[out_off] = v; // palette index — leave raw
                } else {
                    row_out[out_off] = v.wrapping_mul(mul); // greyscale → expand
                }
            }
        }
        _ => {}
    }
}
