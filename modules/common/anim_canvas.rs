//! Animated-image compositing: the canvas operations GIF89a and APNG
//! (PNG Third Edition) define, on an RGBA8 canvas in straight alpha, and the
//! frame timing a browser shows for them.
//!
//! The decoders own their bitstreams; this core owns what happens between
//! frames: a frame's region is cleared, saved and restored for its disposal,
//! and drawn with `SOURCE` or `OVER`. The canvas is `w × h` pixels of four
//! bytes, red, green, blue, alpha, rows top to bottom with stride `w × 4`
//! (fluxor `video_raster` `FORMAT_RGBA8`).
//!
//! **OVER, exactly.** With `sa`, `da` the source and canvas alpha (0..=255)
//! and `cs`, `cd` a colour channel, the result is
//!
//! ```text
//!   A  = sa·255 + da·(255 − sa)              (alpha × 255², over 255)
//!   ao = round(A / 255)
//!   co = round((cs·sa·255 + cd·da·(255 − sa)) / A)
//! ```
//!
//! the straight-alpha `OVER` that APNG's `blend_op` names (PNG Third Edition,
//! `fcTL`), in rationals, each rounded once to the nearest integer with
//! halves going up. `sa = 255` takes the source and `sa = 0` keeps the
//! canvas unchanged, which the formula yields too; `A = 0` cannot arise
//! because `sa > 0` there. Every intermediate fits in `u32`, and the one
//! division by a variable is by `A`, never zero.
//!
//! **Timing.** Delays and play counts are as Firefox 150 shows them, pinned
//! by an oracle (the `codec` README holds the table): a frame delay of 10 ms
//! or less, after truncation to whole milliseconds, shows for 100 ms, in GIF
//! and APNG alike; a GIF loop count of `n > 0` plays `n + 1` times, `0`
//! forever, and no loop extension once; APNG `num_plays` is the play count
//! as written, `0` forever.
//!
//! Pure, allocation-free, integer-only, no 64-bit division
//! (`tools/ci/pic_link_check.sh`).

use core::num::NonZeroU32;

/// Bytes per canvas pixel.
pub const BPP: usize = 4;

/// A frame region in canvas pixels: top-left `x`, `y`, extent `w × h`. The
/// caller has checked that it lies inside the canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Region {
    /// True when the region lies inside a `cw × ch` canvas and is not empty.
    pub fn fits(&self, cw: u32, ch: u32) -> bool {
        self.w > 0
            && self.h > 0
            && self.x.checked_add(self.w).is_some_and(|e| e <= cw)
            && self.y.checked_add(self.h).is_some_and(|e| e <= ch)
    }

    /// Byte range of row `r` of the region in a canvas `cw` pixels wide.
    fn row(&self, cw: usize, r: usize) -> core::ops::Range<usize> {
        let start = ((self.y as usize + r) * cw + self.x as usize) * BPP;
        start..start + self.w as usize * BPP
    }
}

/// What happens to a frame's region before the next frame is drawn, by
/// APNG's `dispose_op` numbering. (GIF's disposal methods 0/1, 2 and 3 are
/// the same three; the GIF decoder applies them to its own canvas layout.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Dispose {
    /// Leave the region as drawn.
    None = 0,
    /// Clear the region to transparent black.
    Background = 1,
    /// Restore the region to what it held before the frame was drawn.
    Previous = 2,
}

impl Dispose {
    /// From an APNG `dispose_op` byte; `None` for a value the format leaves
    /// unallocated.
    pub const fn from_apng(op: u8) -> Option<Dispose> {
        match op {
            0 => Some(Dispose::None),
            1 => Some(Dispose::Background),
            2 => Some(Dispose::Previous),
            _ => None,
        }
    }
}

/// Fill the whole canvas with transparent black.
pub fn clear_all(canvas: &mut [u8]) {
    canvas.fill(0);
}

/// Clear `r` to transparent black.
pub fn clear(canvas: &mut [u8], cw: usize, r: Region) {
    for row in 0..r.h as usize {
        canvas[r.row(cw, row)].fill(0);
    }
}

/// Copy `r` from `from` into the same place in `to`: saving a region before a
/// `Previous` frame is drawn, and restoring it after.
pub fn copy_region(from: &[u8], to: &mut [u8], cw: usize, r: Region) {
    for row in 0..r.h as usize {
        let span = r.row(cw, row);
        to[span.clone()].copy_from_slice(&from[span]);
    }
}

/// `OVER` of one straight-alpha pixel onto another (see the module comment).
pub fn over(src: [u8; 4], dst: [u8; 4]) -> [u8; 4] {
    let sa = src[3] as u32;
    if sa == 255 {
        return src;
    }
    if sa == 0 {
        return dst;
    }
    let keep = dst[3] as u32 * (255 - sa);
    let a = sa * 255 + keep;
    // `sa > 0`, so `a >= 255`.
    let Some(den) = NonZeroU32::new(2 * a) else {
        return dst;
    };
    let ch = |c: usize| -> u8 {
        let num = src[c] as u32 * sa * 255 + dst[c] as u32 * keep;
        ((2 * num + a) / den) as u8
    };
    [ch(0), ch(1), ch(2), ((a + 127) / 255) as u8]
}

/// Draw `src`, a `r.w × r.h` RGBA8 image, at `r`: replacing the region
/// (`SOURCE`), or `OVER` it when `over_canvas`.
pub fn draw(canvas: &mut [u8], cw: usize, r: Region, src: &[u8], over_canvas: bool) {
    let sw = r.w as usize * BPP;
    for row in 0..r.h as usize {
        let span = r.row(cw, row);
        let from = &src[row * sw..row * sw + sw];
        let to = &mut canvas[span];
        if !over_canvas {
            to.copy_from_slice(from);
            continue;
        }
        for (d, s) in to.chunks_exact_mut(BPP).zip(from.chunks_exact(BPP)) {
            let o = over([s[0], s[1], s[2], s[3]], [d[0], d[1], d[2], d[3]]);
            d.copy_from_slice(&o);
        }
    }
}

/// The interval Firefox shows for a delay of `ms` whole milliseconds.
pub const fn shown_delay_ms(ms: u32) -> u32 {
    if ms <= 10 {
        100
    } else {
        ms
    }
}

/// A GIF frame's delay: the Graphics Control Extension's hundredths of a
/// second (0 without one), as shown.
pub const fn gif_delay_ms(centiseconds: u16) -> u32 {
    shown_delay_ms(centiseconds as u32 * 10)
}

/// An APNG frame's delay, `num / den` seconds with a `den` of 0 meaning 100
/// (PNG Third Edition, `fcTL`), truncated to whole milliseconds
/// and then as shown.
pub fn apng_delay_ms(num: u16, den: u16) -> u32 {
    let den = if den == 0 { 100 } else { den as u32 };
    let den = NonZeroU32::new(den).unwrap_or(NonZeroU32::MIN);
    shown_delay_ms(num as u32 * 1000 / den)
}

/// A GIF's total plays from its NETSCAPE2.0 / ANIMEXTS1.0 loop count:
/// `None` (no extension) plays once, `Some(0)` forever (0), `Some(n)`
/// `n + 1` times.
pub const fn gif_plays(loop_count: Option<u16>) -> u32 {
    match loop_count {
        None => 1,
        Some(0) => 0,
        Some(n) => n as u32 + 1,
    }
}

/// Bytes in one timing record.
pub const TIMING_RECORD: usize = 16;

/// The timing record that precedes a frame on the `timing` port: frame
/// `index`, its delay in ms, the frame count the format states (0: not
/// stated), and the play count (0: forever), each a little-endian `u32`.
pub fn timing_record(index: u32, delay_ms: u32, frame_count: u32, plays: u32) -> [u8; 16] {
    let mut r = [0u8; TIMING_RECORD];
    r[0..4].copy_from_slice(&index.to_le_bytes());
    r[4..8].copy_from_slice(&delay_ms.to_le_bytes());
    r[8..12].copy_from_slice(&frame_count.to_le_bytes());
    r[12..16].copy_from_slice(&plays.to_le_bytes());
    r
}
