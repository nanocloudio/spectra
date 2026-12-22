//! The output stage shared by the strip image decoders (`jpeg_strip`,
//! `png_strip`): Truffle RFC 0010 §5.5's "rest of the pipeline".
//!
//! A decoder hands it the pixels of a picture in stored order, a strip of
//! rows at a time (an MCU row, a scanline). It owns, with integer arithmetic
//! only:
//!
//! - the **layout**: the crop (`Fill`) or the fitted size (`Fit`) of the
//!   picture in an extent, never enlarging;
//! - an **area-weighted box downscale** with exact integer weights,
//!   horizontally as pixels arrive, into a strip of rows at the output line
//!   length, then vertically into one accumulator line;
//! - **output**: RGB888, or RGB565 with Floyd–Steinberg error diffusion along
//!   stored lines (`rgb565_ed`, Truffle RFC 0010 Appendix B.2);
//! - **orientation** [EXIF 2.32 §4.6.4 A]: a finished stored line is written
//!   reversed or not, and is delivered as a row or a column, first to last or
//!   last to first. The table is in `jpeg_strip`'s docs.
//!
//! The caller lends the buffers (`strip`, `vacc`, `err`) and the line buffer
//! on every call; their contents are the stage's between calls. The only
//! divisions are `u32`.

/// How the source fills the output extent.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fit {
    /// Cover the extent, cropping the source's centre to its aspect.
    Fill,
    /// Fit inside the extent, keeping the whole source; the output is the
    /// fitted size (no bars are stored).
    Fit,
}

/// Output pixel format.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OutFormat {
    /// Bytes `r, g, b`.
    Rgb888,
    /// `LE16` of 5/6/5, Floyd–Steinberg error-diffused.
    Rgb565Ed,
}

impl OutFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            OutFormat::Rgb888 => 3,
            OutFormat::Rgb565Ed => 2,
        }
    }
}

/// Move `buf[from..to]` down to start at `dest` (`dest <= from`): what
/// `copy_within` does, without the message its bounds check panics with. A
/// position-independent module may carry no table holding an address, and
/// a panic message is one; an index out of range here panics without one.
pub fn move_down(buf: &mut [u8], from: usize, to: usize, dest: usize) {
    for i in 0..to.saturating_sub(from) {
        buf[dest + i] = buf[from + i];
    }
}

/// Crop and output size of a `sw × sh` picture in a `tw × th` extent, both
/// as stored: `(cx, cy, cw, ch, dw, dh)`.
pub fn layout(sw: u32, sh: u32, tw: u32, th: u32, fit: Fit) -> (u32, u32, u32, u32, u32, u32) {
    match fit {
        Fit::Fill => {
            // The largest centred window of the target's aspect.
            let (cw, ch) = if sw * th > sh * tw {
                (core::cmp::max(1, (sh * tw + th / 2) / th.max(1)), sh)
            } else {
                (sw, core::cmp::max(1, (sw * th + tw / 2) / tw.max(1)))
            };
            let (cw, ch) = (cw.min(sw), ch.min(sh));
            let cx = (sw - cw) / 2;
            let cy = (sh - ch) / 2;
            // Never enlarge: a crop smaller than the target is the output.
            let (dw, dh) = if cw >= tw && ch >= th {
                (tw, th)
            } else {
                (cw, ch)
            };
            (cx, cy, cw, ch, dw, dh)
        }
        Fit::Fit => {
            let (dw, dh) = if sw * th > sh * tw {
                (tw, core::cmp::max(1, (sh * tw + sw / 2) / sw.max(1)))
            } else {
                (core::cmp::max(1, (sw * th + sh / 2) / sh.max(1)), th)
            };
            let (dw, dh) = if dw > sw || dh > sh {
                (sw, sh)
            } else {
                (dw, dh)
            };
            (0, 0, sw, sh, dw, dh)
        }
    }
}

/// The Orientation tag (0x0112) of a TIFF structure's IFD0, as an EXIF APP1
/// segment or a PNG `eXIf` chunk carries it [EXIF 2.32 §4.6.2, §4.6.4 A]:
/// 1..=8, or `None` when absent or malformed.
pub fn exif_orientation(t: &[u8]) -> Option<u8> {
    let le = match t.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let r16 = |o: usize| -> Option<u16> {
        let x = t.get(o..o + 2)?;
        Some(if le {
            u16::from_le_bytes([x[0], x[1]])
        } else {
            u16::from_be_bytes([x[0], x[1]])
        })
    };
    let r32 = |o: usize| -> Option<u32> {
        let x = t.get(o..o + 4)?;
        Some(if le {
            u32::from_le_bytes([x[0], x[1], x[2], x[3]])
        } else {
            u32::from_be_bytes([x[0], x[1], x[2], x[3]])
        })
    };
    let ifd = r32(4)? as usize;
    let n = r16(ifd)?;
    for e in 0..n as usize {
        let o = ifd.checked_add(2 + 12 * e)?;
        if r16(o) == Some(0x0112) && r16(o + 2) == Some(3) {
            let v = r16(o + 8)?;
            return if (1..=8).contains(&v) {
                Some(v as u8)
            } else {
                None
            };
        }
    }
    None
}

/// What an EXIF orientation does to stored lines.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Orient {
    /// Lines are columns of the shown picture (5–8).
    pub transposed: bool,
    /// Each line is written last pixel first.
    pub rev_line: bool,
    /// Lines come last first.
    pub rev_order: bool,
}

impl Orient {
    /// EXIF orientation `o` (1..=8; anything else is 1).
    pub const fn of(o: u8) -> Self {
        Self {
            transposed: matches!(o, 5..=8),
            rev_line: matches!(o, 2 | 3 | 7 | 8),
            rev_order: matches!(o, 3 | 4 | 6 | 7),
        }
    }
}

/// A finished output line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Line {
    /// Row `y` of the shown picture.
    Row(u16),
    /// Column `x` of the shown picture, top to bottom.
    Column(u16),
}

/// What the stage runs on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Geom {
    /// The crop, in pixels of the picture as handed over (stored).
    pub crop_x: u32,
    pub crop_y: u32,
    pub crop_w: u32,
    pub crop_h: u32,
    /// Pixels of a stored output line, and stored output lines.
    pub line_len: u32,
    pub lines: u32,
    pub format: OutFormat,
    pub orient: Orient,
}

impl Geom {
    pub const EMPTY: Self = Self {
        crop_x: 0,
        crop_y: 0,
        crop_w: 1,
        crop_h: 1,
        line_len: 1,
        lines: 1,
        format: OutFormat::Rgb888,
        orient: Orient::of(1),
    };
}

/// The most rows a strip may have.
pub const MAX_STRIP_ROWS: usize = 16;

/// Horizontal reduction state of one strip row.
#[derive(Clone, Copy)]
struct HRow {
    acc: [u32; 3],
    d: u16,
}

pub struct StripOut {
    g: Geom,
    hrow: [HRow; MAX_STRIP_ROWS],
    /// Strip rows ready for the vertical pass: `vrow..vrows`.
    vrow: u16,
    vrows: u16,
    /// Picture rows of the strip begin at this row.
    strip_y0: u32,
    /// Vertical state: picture rows taken (relative to the crop), the
    /// output line being accumulated.
    vsrc: u32,
    vd: u16,
}

impl Default for StripOut {
    fn default() -> Self {
        Self::new()
    }
}

impl StripOut {
    pub const fn new() -> Self {
        Self {
            g: Geom::EMPTY,
            hrow: [HRow { acc: [0; 3], d: 0 }; MAX_STRIP_ROWS],
            vrow: 0,
            vrows: 0,
            strip_y0: 0,
            vsrc: 0,
            vd: 0,
        }
    }

    pub fn geom(&self) -> &Geom {
        &self.g
    }

    /// Start a picture. The caller clears `vacc` and `err` before its first
    /// pixel ([`StripOut::clear`]).
    pub fn begin(&mut self, g: Geom) {
        *self = Self::new();
        self.g = g;
    }

    /// Zero the vertical accumulator and the diffusion errors.
    pub fn clear(&self, vacc: &mut [u32], err: &mut [i16]) {
        let n = self.g.line_len as usize * 3;
        vacc[..n].fill(0);
        if self.g.format == OutFormat::Rgb565Ed {
            err[..n].fill(0);
        }
    }

    /// Whether picture row `y` is in the crop.
    pub fn row_in_crop(&self, y: u32) -> bool {
        y >= self.g.crop_y && y < self.g.crop_y + self.g.crop_h
    }

    /// Pixel `x` of strip row `ty`, left to right along the row. Pixels
    /// outside the crop are ignored.
    pub fn push(&mut self, strip: &mut [u8], ty: usize, x: u32, px: [u8; 3]) {
        let g = &self.g;
        if x < g.crop_x || x >= g.crop_x + g.crop_w {
            return;
        }
        // Area weights: source pixel `k` spans [k·d, (k+1)·d), output pixel
        // `o` spans [o·s, (o+1)·s); `s ≥ d`.
        let d = g.line_len;
        // At least 1 (a crop is never empty); `max` says so to the compiler,
        // as a module links no division-by-zero panic.
        let s = g.crop_w.max(1);
        let k = x - g.crop_x;
        let lo = k * d;
        let hi = lo + d;
        let hr = &mut self.hrow[ty];
        let bound = (hr.d as u32 + 1) * s;
        let px = [px[0] as u32, px[1] as u32, px[2] as u32];
        if hi < bound {
            for (a, p) in hr.acc.iter_mut().zip(px) {
                *a += d * p;
            }
        } else {
            let part = bound - lo;
            let rest = hi - bound;
            let o = (ty * d as usize + hr.d as usize) * 3;
            for (c, (a, p)) in hr.acc.iter_mut().zip(px).enumerate() {
                strip[o + c] = ((*a + part * p + s / 2) / s) as u8;
                *a = rest * p;
            }
            hr.d += 1;
        }
    }

    /// The strip of picture rows `y0..y0 + rows` is complete: queue it for
    /// the vertical pass ([`StripOut::next_line`]).
    pub fn end_strip(&mut self, y0: u32, rows: u16) {
        self.strip_y0 = y0;
        self.vrow = 0;
        self.vrows = rows;
        for h in self.hrow.iter_mut() {
            *h = HRow { acc: [0; 3], d: 0 };
        }
    }

    /// Strip rows still queued.
    pub fn pending(&self) -> bool {
        self.vrow < self.vrows
    }

    /// Every output line has been released.
    pub fn finished(&self) -> bool {
        self.vd as u32 >= self.g.lines
    }

    /// Run queued strip rows through the vertical pass until a line is
    /// finished (now in `line`); `None` when the queue runs out first.
    pub fn next_line(
        &mut self,
        strip: &[u8],
        vacc: &mut [u32],
        err: &mut [i16],
        line: &mut [u8],
    ) -> Option<Line> {
        while self.vrow < self.vrows {
            let r = self.vrow;
            self.vrow += 1;
            if let Some(k) = self.vertical(r, strip, vacc, err, line) {
                let o = self.g.orient;
                let n = self.g.lines as u16;
                let at = if o.rev_order { n - 1 - k } else { k };
                return Some(if o.transposed {
                    Line::Column(at)
                } else {
                    Line::Row(at)
                });
            }
        }
        None
    }

    /// Accumulate strip row `r`; `Some(k)` when it finished the `k`th line
    /// in stored order.
    fn vertical(
        &mut self,
        r: u16,
        strip: &[u8],
        vacc: &mut [u32],
        err: &mut [i16],
        row: &mut [u8],
    ) -> Option<u16> {
        let g = self.g;
        let y = self.strip_y0 + r as u32;
        if !self.row_in_crop(y) || self.finished() {
            return None;
        }
        let d = g.lines;
        let s = g.crop_h.max(1);
        let lo = self.vsrc * d;
        let hi = lo + d;
        self.vsrc += 1;
        let bound = (self.vd as u32 + 1) * s;
        let dw = g.line_len as usize;
        let rev = g.orient.rev_line;
        let src = &strip[r as usize * dw * 3..(r as usize + 1) * dw * 3];
        if hi < bound {
            for (a, &p) in vacc[..dw * 3].iter_mut().zip(src) {
                *a += d * p as u32;
            }
            return None;
        }
        let part = bound - lo;
        let rest = hi - bound;
        let mut carry = [0i32; 3];
        let mut pending = [0i32; 3];
        for x in 0..dw {
            let mut px = [0i32; 3];
            for c in 0..3 {
                let a = &mut vacc[x * 3 + c];
                let p = src[x * 3 + c] as u32;
                px[c] = ((*a + part * p + s / 2) / s) as i32;
                *a = rest * p;
            }
            // Where pixel `x` of the stored line goes in the output line.
            let ox = if rev { dw - 1 - x } else { x };
            match g.format {
                OutFormat::Rgb888 => {
                    for c in 0..3 {
                        row[ox * 3 + c] = px[c] as u8;
                    }
                }
                OutFormat::Rgb565Ed => {
                    // Floyd–Steinberg (1976): 7/16 right, 3/16 below left,
                    // 5/16 below, 1/16 below right. `err` holds this line's
                    // incoming error at `x` and up, the next line's below.
                    let mut q = [0u32; 3];
                    for c in 0..3 {
                        let bits = if c == 1 { 6 } else { 5 };
                        let e_idx = x * 3 + c;
                        let v = px[c] + err[e_idx] as i32 + carry[c];
                        let lv = v.clamp(0, 255);
                        let qv = ((lv + (1 << (7 - bits))) >> (8 - bits)).min((1 << bits) - 1);
                        let rec = (qv << (8 - bits)) | (qv >> (2 * bits - 8));
                        let e = v - rec;
                        carry[c] = (e * 7 + 8) >> 4;
                        if x > 0 {
                            let l = &mut err[e_idx - 3];
                            *l = (*l as i32 + ((e * 3 + 8) >> 4)).clamp(-512, 512) as i16;
                        }
                        err[e_idx] = (pending[c] + ((e * 5 + 8) >> 4)).clamp(-512, 512) as i16;
                        pending[c] = (e + 8) >> 4;
                        q[c] = qv as u32;
                    }
                    let w = ((q[0] << 11) | (q[1] << 5) | q[2]) as u16;
                    row[ox * 2..ox * 2 + 2].copy_from_slice(&w.to_le_bytes());
                }
            }
        }
        let k = self.vd;
        self.vd += 1;
        Some(k)
    }
}
