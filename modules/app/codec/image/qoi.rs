// QOI decoder — the image family's adapter onto the `qoi_dec` core.
//
// The core (`modules/common/qoi_dec.rs`, clean room, `simple_formats` spec r01
// released) does all of the format: header checks, chunks, and the release of
// whole rows. This file only drives it over the family's accumulated
// `encoded[]` buffer and scales each released row into `pending[]` by nearest
// neighbour, exactly as `bmp.rs` does for its rows.
//
// The core decodes to RGB565 by truncation, the family's own packing
// (`store_rgb565`), or to RGBA8, whichever the family emits, so rows are
// copied, not converted [spec r01 §6.4, D-42].
//
// Spec r01 §6.5: a frame is complete only when the core releases the last row
// with its completion, which needs the whole input to validate. Until then
// nothing goes out; on any status the code is logged and the decode fails, so
// the family emits nothing for that file.

use super::super::scale::Nearest;
use super::qoi_dec::{Event, OutFormat, Params, QoiDec, Status};
use super::{ensure_pending, log, log_dims, out_bpp, ImageState};

/// QOI-specific decoder.
pub unsafe fn qoi_decode(s: &mut ImageState) -> bool {
    let buf = core::slice::from_raw_parts(s.encoded, s.encoded_used as usize);
    let bpp = out_bpp(s);
    let params = Params {
        out_format: if bpp == 4 {
            OutFormat::Rgba8
        } else {
            OutFormat::Rgb565
        },
        ..Params::DEFAULT
    };
    let mut dec = match QoiDec::new(params) {
        Ok(d) => d,
        Err(e) => {
            log_status(s, e);
            return false;
        }
    };

    // The header comes first and needs no row buffer.
    let mut none: [u8; 0] = [];
    let (used, ev) = dec.feed(buf, &mut none);
    let info = match ev {
        Event::Header(i) => i,
        Event::Error(e) => {
            log_status(s, e);
            return false;
        }
        // Fewer than 14 bytes [spec r01 §6.2 step 1].
        _ => {
            let e = match dec.finish(&mut none) {
                Event::Error(e) => e,
                _ => Status::Truncated,
            };
            log_status(s, e);
            return false;
        }
    };
    let (src_w, src_h) = (info.width as usize, info.height as usize);

    let dst_w = s.dst_w as usize;
    let dst_h = s.dst_h as usize;
    if !ensure_pending(s, dst_w, dst_h) {
        return false;
    }
    // One source row, at most 16384 × 2 bytes [spec r01 §6.8].
    let row_len = dec.row_bytes();
    let row_ptr = ((*s.syscalls).heap_alloc)(row_len as u32);
    if row_ptr.is_null() {
        log(s, b"[img] qoi: row alloc failed");
        return false;
    }
    let row = core::slice::from_raw_parts_mut(row_ptr, row_len);

    // stretch only; the root warns at init when fit/fill was asked for.
    let _ = s.scale_mode;
    let mut ymap = Nearest::new(src_h, dst_h);
    let mut xmap = Nearest::new(src_w, dst_w);
    let mut dy = 0usize;

    let mut rest = &buf[used..];
    let mut at_end = false;
    let ok = loop {
        let ev = if at_end {
            dec.finish(row)
        } else {
            let (n, ev) = dec.feed(rest, row);
            rest = &rest[n..];
            ev
        };
        match ev {
            Event::NeedInput => at_end = true,
            Event::Row { y, complete } => {
                // Every destination row that samples source row `y`. The
                // walk is monotone, so they are the next ones in order.
                while dy < dst_h && ymap.index() == y as usize {
                    let dst = s.pending.add(dy * dst_w * bpp);
                    xmap.restart();
                    for dx in 0..dst_w {
                        let sx = xmap.index();
                        let px = &row[sx * bpp..sx * bpp + bpp];
                        core::ptr::copy_nonoverlapping(px.as_ptr(), dst.add(dx * bpp), bpp);
                        xmap.advance();
                    }
                    ymap.advance();
                    dy += 1;
                }
                if complete {
                    break true;
                }
            }
            Event::Error(e) => {
                log_status(s, e);
                break false;
            }
            // Non-terminal statuses only arise under `trailing = ignore`,
            // which this adapter does not select; nothing else is reported.
            Event::Warning(_) | Event::Header(_) | Event::RowBuffer { .. } | Event::End => {
                log(s, b"[img] qoi: incomplete");
                break false;
            }
        }
    };
    ((*s.syscalls).heap_free)(row_ptr);
    if ok {
        log_dims(
            s,
            b"[img] decoded ",
            src_w as u32,
            src_h as u32,
            dst_w as u32,
            dst_h as u32,
        );
    }
    ok
}

/// Log a spec r01 §6.7 status code, e.g. `[img] qoi: E_TRUNCATED`.
unsafe fn log_status(s: &mut ImageState, e: Status) {
    let mut msg = [0u8; 32];
    let prefix = b"[img] qoi: ";
    let name = e.name();
    msg[..prefix.len()].copy_from_slice(prefix);
    msg[prefix.len()..prefix.len() + name.len()].copy_from_slice(name);
    log(s, &msg[..prefix.len() + name.len()]);
}
