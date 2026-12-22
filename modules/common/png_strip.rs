//! Strip PNG decoder: a pure, streaming, allocation-free core that never
//! holds a frame.
//!
//! Implemented in-tree from the W3C PNG specification (third edition, cited
//! `[PNG x]`) and the cores it rests on (`inflate`, RFC 1950/1951; the
//! output stage `strip_out`); no decoder source consulted. It is the PNG
//! builder of Truffle RFC 0010 §5.5: a PNG of any size becomes a picture at
//! a presenter's extent, a line at a time.
//!
//! # Shape
//!
//! As `jpeg_strip`: the caller hands [`PngStrip::feed`] bytes in any split
//! and gets back how many it took and one [`Event`]; [`Event::Header`] says
//! how large the [`Work`] buffers and the row buffer must be, and every call
//! after lends them. At end of input the caller calls [`PngStrip::finish`]
//! until [`Event::End`] or an error. Any input split gives the same lines.
//!
//! # Pipeline
//!
//! 1. **Chunks** are taken apart as bytes arrive [PNG §5.3]: IHDR, PLTE,
//!    tRNS and the start of eXIf are kept; IDAT data goes into a
//!    [`ZWIN`]-byte window for the inflater; ancillary chunks are passed
//!    over. Chunk CRCs are not checked; the zlib Adler-32 is, whenever the
//!    picture is read to its last scanline (and the stream then to its end,
//!    before [`Event::End`]).
//! 2. **Inflate** a scanline at a time into two lent scanline buffers, the
//!    32 KiB history window lent too.
//! 3. **Unfilter** [PNG §9.2] against the previous scanline.
//! 4. **Pixels** in the crop only: every colour type and bit depth
//!    [PNG §11.2.2]; 16-bit samples scaled to 8 by rounding; tRNS
//!    [PNG §11.3.2.1] and alpha composited over [`Params::background`].
//!    No gamma or colour-space correction (gAMA, sRGB, iCCP are passed over).
//! 5. The shared output stage (`strip_out`): crop, area downscale, RGB888 or
//!    error-diffused RGB565, orientation (from eXIf, [`Params`] permitting;
//!    see `jpeg_strip` for the table).
//!
//! Scanlines below the crop are not decoded: the picture ends with its last
//! output line.
//!
//! # Interlaced pictures, at 1/8
//!
//! An Adam7 picture [PNG §8.2] is decoded from its first pass alone: one
//! pixel of every 8 × 8 cell, its top-left, so the picture at 1/8. The later
//! passes are not read. Holding a pass for the next would cost a frame.

use crate::inflate::{self, Inflate};
pub use crate::strip_out::{Fit, OutFormat};
use crate::strip_out::{Geom, Line, Orient, StripOut};

/// zlib bytes held for the inflater: at least one dynamic block header.
pub const ZWIN: usize = 4096;

/// Bytes of [`Work::window`].
pub const WINDOW_LEN: usize = inflate::WINDOW_LEN;

const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Bytes of an eXIf chunk kept: IFD0's orientation lies near its start.
const EXIF_KEEP: usize = 512;

/// Parameters.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Params {
    /// The output extent, 1..=4096 each, as shown.
    pub target_w: u16,
    pub target_h: u16,
    pub fit: Fit,
    pub format: OutFormat,
    /// Scanlines decoded per call before [`Event::Pause`]; 0 for no bound.
    pub lines_per_call: u16,
    /// The largest source `W·H` accepted.
    pub max_pixels: u32,
    /// Show the picture as its eXIf orientation says (true), or as stored.
    pub apply_orientation: bool,
    /// What transparent pixels are composited over.
    pub background: [u8; 3],
}

impl Params {
    pub const fn new(target_w: u16, target_h: u16, fit: Fit, format: OutFormat) -> Self {
        Self {
            target_w,
            target_h,
            fit,
            format,
            lines_per_call: 0,
            max_pixels: 268_435_456,
            apply_orientation: true,
            background: [0, 0, 0],
        }
    }
}

/// Why decoding stopped.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    /// The stream does not start with the PNG signature.
    NotPng,
    /// The input ended before the picture did.
    Truncated,
    /// The stream breaks the PNG or zlib syntax, or its Adler-32.
    Corrupt,
    /// A valid stream outside this decoder's scope: an unknown critical
    /// chunk.
    Unsupported,
    /// Larger than `max_pixels` or 65,535 on a side.
    TooLarge,
    /// A lent buffer is shorter than [`Info`] asks.
    NoRoom,
    /// `target_w` or `target_h` outside 1..=4096.
    BadParams,
}

/// What the header says, and the geometry chosen for it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Info {
    pub src_w: u16,
    pub src_h: u16,
    pub bit_depth: u8,
    pub colour_type: u8,
    pub interlaced: bool,
    /// The eXIf orientation, 1..=8; 1 when absent.
    pub orientation: u8,
    /// The picture is decoded at `scale/8`: 8, or 1 when interlaced.
    pub scale: u8,
    /// The crop, in pixels of the scaled picture as stored.
    pub crop_x: u16,
    pub crop_y: u16,
    pub crop_w: u16,
    pub crop_h: u16,
    /// The output size, as shown.
    pub dst_w: u16,
    pub dst_h: u16,
    pub format: OutFormat,
    /// The output arrives as columns ([`Event::Column`]).
    pub transposed: bool,
    /// Bytes of one filtered scanline, its filter byte included.
    pub scanline: u32,
}

impl Info {
    /// Pixels of one output line: a row, or a column when transposed.
    pub const fn line_len(&self) -> usize {
        if self.transposed {
            self.dst_h as usize
        } else {
            self.dst_w as usize
        }
    }
    /// Output lines: rows, or columns when transposed.
    pub const fn lines(&self) -> usize {
        if self.transposed {
            self.dst_w as usize
        } else {
            self.dst_h as usize
        }
    }
    /// Bytes of the row buffer: one output line.
    pub const fn row_bytes(&self) -> usize {
        self.line_len() * self.format.bytes_per_pixel()
    }
    /// Length of [`Work::lines`]: two scanlines.
    pub const fn lines_len(&self) -> usize {
        2 * self.scanline as usize
    }
    /// Length of [`Work::strip`]: one row at the output line length.
    pub const fn strip_len(&self) -> usize {
        self.line_len() * 3
    }
    /// Length of [`Work::vacc`].
    pub const fn vacc_len(&self) -> usize {
        self.line_len() * 3
    }
    /// Length of [`Work::err`] (0 for RGB888 output).
    pub const fn err_len(&self) -> usize {
        match self.format {
            OutFormat::Rgb888 => 0,
            OutFormat::Rgb565Ed => self.line_len() * 3,
        }
    }
}

/// The per-picture buffers the caller lends on every call after
/// [`Event::Header`]. Their contents are the decoder's between calls.
pub struct Work<'a> {
    /// The inflate history, [`WINDOW_LEN`] bytes.
    pub window: &'a mut [u8],
    pub lines: &'a mut [u8],
    pub strip: &'a mut [u8],
    pub vacc: &'a mut [u32],
    pub err: &'a mut [i16],
}

/// What a call produced.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    /// Every byte offered was taken and more are needed.
    NeedInput,
    /// The header chunks are parsed and the first IDAT has begun.
    Header(Info),
    /// The row buffer holds output row `y` (top first, or bottom first under
    /// orientation 3 or 4).
    Row { y: u16 },
    /// The row buffer holds output column `x`, top to bottom (orientation
    /// 5–8 applied).
    Column { x: u16 },
    /// `lines_per_call` scanlines were decoded; call again.
    Pause,
    /// The last output line has been released.
    End,
    /// Terminal.
    Error(Status),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Chunks,
    Pixels,
    Done,
    Failed(Status),
}

/// Where the chunk reader is [PNG §5.3].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ck {
    Sig,
    Head,
    Data,
    Crc,
    /// After IEND.
    Tail,
}

/// The chunk being read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ihdr,
    Plte,
    Trns,
    Exif,
    Idat,
    Other,
}

pub struct PngStrip {
    p: Params,
    phase: Phase,
    eof: bool,

    // Chunk reader.
    ck: Ck,
    ck_n: u32,
    head: [u8; 8],
    kind: Kind,
    left: u32,
    seen_ihdr: bool,
    ihdr: [u8; 13],
    plte: [u8; 768],
    plte_n: u16,
    trns: [u8; 256],
    trns_n: u16,
    exif: [u8; EXIF_KEEP],
    exif_n: u16,
    idat_seen: bool,
    /// No IDAT data follows what is held.
    idat_done: bool,
    header_pending: bool,

    zwin: [u8; ZWIN],
    zr: usize,
    zw: usize,
    inf: Inflate,

    // The picture.
    w: u32,
    h: u32,
    depth: u8,
    ctype: u8,
    interlaced: bool,
    /// Bytes a pixel for the filters [PNG §9.2], at least 1.
    fbpp: usize,
    /// Pixels and data bytes of a scanline, and scanlines read.
    pw: u32,
    sl: usize,
    rows: u32,
    y: u32,
    /// Bytes of the current scanline inflated, its filter byte included.
    filled: usize,
    /// Which of the two scanline buffers is current.
    cur: usize,
    started: bool,
    info: Info,
    out: StripOut,
}

impl PngStrip {
    pub const fn new(p: Params) -> Self {
        Self {
            p,
            phase: Phase::Chunks,
            eof: false,
            ck: Ck::Sig,
            ck_n: 0,
            head: [0; 8],
            kind: Kind::Other,
            left: 0,
            seen_ihdr: false,
            ihdr: [0; 13],
            plte: [0; 768],
            plte_n: 0,
            trns: [0; 256],
            trns_n: 0,
            exif: [0; EXIF_KEEP],
            exif_n: 0,
            idat_seen: false,
            idat_done: false,
            header_pending: false,
            zwin: [0; ZWIN],
            zr: 0,
            zw: 0,
            inf: Inflate::new(),
            w: 0,
            h: 0,
            depth: 0,
            ctype: 0,
            interlaced: false,
            fbpp: 1,
            pw: 0,
            sl: 0,
            rows: 0,
            y: 0,
            filled: 0,
            cur: 0,
            started: false,
            info: Info {
                src_w: 0,
                src_h: 0,
                bit_depth: 0,
                colour_type: 0,
                interlaced: false,
                orientation: 1,
                scale: 8,
                crop_x: 0,
                crop_y: 0,
                crop_w: 0,
                crop_h: 0,
                dst_w: 0,
                dst_h: 0,
                format: p.format,
                transposed: false,
                scanline: 0,
            },
            out: StripOut::new(),
        }
    }

    /// A decoder to [`configure`](Self::configure) in place: assigning a
    /// `const` copies it where it goes, where `new()` would be staged on the
    /// stack first.
    pub const BLANK: Self = Self::new(Params::new(1, 1, Fit::Fill, OutFormat::Rgb888));

    /// Set the parameters of a decoder that has not been fed: with
    /// [`BLANK`](Self::BLANK), `new(p)` built in place.
    pub fn configure(&mut self, p: Params) {
        self.p = p;
        self.info.format = p.format;
    }

    /// The geometry, once [`Event::Header`] has been reported.
    pub fn info(&self) -> Option<Info> {
        match self.phase {
            Phase::Chunks => None,
            _ => Some(self.info),
        }
    }

    /// Take bytes of `input` and run to the next event. `work` and `row` are
    /// not read before [`Event::Header`]; pass empty buffers until then.
    pub fn feed(&mut self, input: &[u8], work: &mut Work, row: &mut [u8]) -> (usize, Event) {
        if let Phase::Failed(s) = self.phase {
            return (0, Event::Error(s));
        }
        if self.zr > 0 {
            crate::strip_out::move_down(&mut self.zwin, self.zr, self.zw, 0);
            self.zw -= self.zr;
            self.zr = 0;
        }
        let n = match self.chunks(input) {
            Ok(n) => n,
            Err(s) => return (0, self.fail(s)),
        };
        if self.eof && self.idat_seen {
            self.idat_done = true;
        }
        let ev = self.run(work, row);
        (n, ev)
    }

    /// The input has ended: run to the next event without more.
    pub fn finish(&mut self, work: &mut Work, row: &mut [u8]) -> Event {
        self.eof = true;
        let (_, ev) = self.feed(&[], work, row);
        match ev {
            Event::NeedInput => self.fail(Status::Truncated),
            e => e,
        }
    }

    fn fail(&mut self, s: Status) -> Event {
        self.phase = Phase::Failed(s);
        Event::Error(s)
    }

    fn run(&mut self, work: &mut Work, row: &mut [u8]) -> Event {
        match self.phase {
            Phase::Chunks => {
                if self.header_pending {
                    self.header_pending = false;
                    if let Err(s) = self.begin() {
                        return self.fail(s);
                    }
                    self.phase = Phase::Pixels;
                    Event::Header(self.info)
                } else if self.eof {
                    self.fail(Status::Truncated)
                } else {
                    Event::NeedInput
                }
            }
            Phase::Pixels => self.pixels(work, row),
            Phase::Done => Event::End,
            Phase::Failed(s) => Event::Error(s),
        }
    }

    // ── Chunks [PNG §5.3, §5.6] ─────────────────────────────────────────

    /// Read chunk structure out of `input`; the bytes taken. Stops early when
    /// the zlib window is full, or when the first IDAT begins (the header is
    /// then due).
    fn chunks(&mut self, input: &[u8]) -> Result<usize, Status> {
        let mut i = 0;
        while i < input.len() && !self.header_pending {
            match self.ck {
                Ck::Sig => {
                    if input[i] != SIG[self.ck_n as usize] {
                        return Err(Status::NotPng);
                    }
                    i += 1;
                    self.ck_n += 1;
                    if self.ck_n == 8 {
                        (self.ck, self.ck_n) = (Ck::Head, 0);
                    }
                }
                Ck::Head => {
                    self.head[self.ck_n as usize] = input[i];
                    i += 1;
                    self.ck_n += 1;
                    if self.ck_n == 8 {
                        self.ck_n = 0;
                        self.chunk_begins()?;
                    }
                }
                Ck::Data => {
                    let avail = (input.len() - i) as u32;
                    let mut n = core::cmp::min(avail, self.left) as usize;
                    match self.kind {
                        Kind::Idat => {
                            n = core::cmp::min(n, ZWIN - self.zw);
                            if n == 0 {
                                return Ok(i);
                            }
                            self.zwin[self.zw..self.zw + n].copy_from_slice(&input[i..i + n]);
                            self.zw += n;
                        }
                        Kind::Ihdr => {
                            // 13 bytes, written by position.
                            let off = 13 - self.left as usize;
                            self.ihdr[off..off + n].copy_from_slice(&input[i..i + n]);
                        }
                        Kind::Plte | Kind::Trns | Kind::Exif => {
                            let (buf, at): (&mut [u8], &mut u16) = match self.kind {
                                Kind::Plte => (&mut self.plte, &mut self.plte_n),
                                Kind::Trns => (&mut self.trns, &mut self.trns_n),
                                _ => (&mut self.exif, &mut self.exif_n),
                            };
                            // Kept up to the buffer; the rest passed over.
                            let k = core::cmp::min(n, buf.len() - *at as usize);
                            buf[*at as usize..*at as usize + k].copy_from_slice(&input[i..i + k]);
                            *at += k as u16;
                        }
                        Kind::Other => {}
                    }
                    i += n;
                    self.left -= n as u32;
                    if self.left == 0 {
                        (self.ck, self.ck_n) = (Ck::Crc, 0);
                        if self.kind == Kind::Ihdr {
                            self.parse_ihdr()?;
                        }
                    }
                }
                Ck::Crc => {
                    let n = core::cmp::min(4 - self.ck_n as usize, input.len() - i);
                    i += n;
                    self.ck_n += n as u32;
                    if self.ck_n == 4 {
                        (self.ck, self.ck_n) = (Ck::Head, 0);
                    }
                }
                Ck::Tail => i = input.len(),
            }
        }
        Ok(i)
    }

    /// A chunk's length and type are read [PNG §5.3].
    fn chunk_begins(&mut self) -> Result<(), Status> {
        let len = u32::from_be_bytes([self.head[0], self.head[1], self.head[2], self.head[3]]);
        let t = [self.head[4], self.head[5], self.head[6], self.head[7]];
        if len > 0x7FFF_FFFF {
            return Err(Status::Corrupt);
        }
        if !self.seen_ihdr && &t != b"IHDR" {
            return Err(Status::Corrupt);
        }
        if self.idat_seen && &t != b"IDAT" {
            // The IDAT run is over [PNG §5.6].
            self.idat_done = true;
        }
        self.kind = match &t {
            b"IHDR" => {
                if self.seen_ihdr || len != 13 {
                    return Err(Status::Corrupt);
                }
                self.seen_ihdr = true;
                Kind::Ihdr
            }
            b"PLTE" => {
                if !len.is_multiple_of(3) || len > 768 || self.idat_seen {
                    return Err(Status::Corrupt);
                }
                self.plte_n = 0;
                Kind::Plte
            }
            b"tRNS" => {
                self.trns_n = 0;
                Kind::Trns
            }
            b"eXIf" => {
                self.exif_n = 0;
                Kind::Exif
            }
            b"IDAT" => {
                if self.idat_done {
                    return Err(Status::Corrupt);
                }
                if !self.idat_seen {
                    self.idat_seen = true;
                    self.header_pending = true;
                }
                Kind::Idat
            }
            b"IEND" => {
                self.idat_done = true;
                self.ck = Ck::Tail;
                return Ok(());
            }
            _ if t[0] & 0x20 == 0 => return Err(Status::Unsupported),
            _ => Kind::Other,
        };
        self.left = len;
        self.ck = if len == 0 { Ck::Crc } else { Ck::Data };
        if len == 0 && self.kind == Kind::Ihdr {
            return Err(Status::Corrupt);
        }
        Ok(())
    }

    /// IHDR [PNG §11.2.2].
    fn parse_ihdr(&mut self) -> Result<(), Status> {
        let h = &self.ihdr;
        let w = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
        let ht = u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
        let (depth, ctype, comp, filt, il) = (h[8], h[9], h[10], h[11], h[12]);
        if w == 0 || ht == 0 || w > 0x7FFF_FFFF || ht > 0x7FFF_FFFF {
            return Err(Status::Corrupt);
        }
        let ok = match ctype {
            0 => matches!(depth, 1 | 2 | 4 | 8 | 16),
            3 => matches!(depth, 1 | 2 | 4 | 8),
            2 | 4 | 6 => matches!(depth, 8 | 16),
            _ => false,
        };
        if !ok || comp != 0 || filt != 0 || il > 1 {
            return Err(Status::Corrupt);
        }
        if w > 65535 || ht > 65535 {
            return Err(Status::TooLarge);
        }
        match w.checked_mul(ht) {
            Some(px) if px <= self.p.max_pixels => {}
            _ => return Err(Status::TooLarge),
        }
        (self.w, self.h, self.depth, self.ctype) = (w, ht, depth, ctype);
        self.interlaced = il == 1;
        Ok(())
    }

    // ── Geometry ────────────────────────────────────────────────────────

    fn begin(&mut self) -> Result<(), Status> {
        let (tw, th) = (self.p.target_w, self.p.target_h);
        if tw == 0 || th == 0 || tw > 4096 || th > 4096 {
            return Err(Status::BadParams);
        }
        if self.ctype == 3 && self.plte_n == 0 {
            return Err(Status::Corrupt);
        }
        let orientation =
            crate::strip_out::exif_orientation(&self.exif[..self.exif_n as usize]).unwrap_or(1);
        let orient = Orient::of(if self.p.apply_orientation {
            orientation
        } else {
            1
        });
        // Adam7's first pass is the picture at 1/8 [PNG §8.2].
        let (pw, rows, scale) = if self.interlaced {
            (self.w.div_ceil(8), self.h.div_ceil(8), 1)
        } else {
            (self.w, self.h, 8)
        };
        let channels: u32 = match self.ctype {
            0 | 3 => 1,
            4 => 2,
            2 => 3,
            _ => 4,
        };
        let bits = channels * self.depth as u32;
        self.fbpp = core::cmp::max(1, bits / 8) as usize;
        self.pw = pw;
        self.rows = rows;
        self.sl = (pw * bits).div_ceil(8) as usize;
        let (stw, sth) = if orient.transposed {
            (th as u32, tw as u32)
        } else {
            (tw as u32, th as u32)
        };
        let (cx, cy, cw, ch, dw, dh) = crate::strip_out::layout(pw, rows, stw, sth, self.p.fit);
        let (dst_w, dst_h) = if orient.transposed {
            (dh, dw)
        } else {
            (dw, dh)
        };
        self.info = Info {
            src_w: self.w as u16,
            src_h: self.h as u16,
            bit_depth: self.depth,
            colour_type: self.ctype,
            interlaced: self.interlaced,
            orientation,
            scale,
            crop_x: cx as u16,
            crop_y: cy as u16,
            crop_w: cw as u16,
            crop_h: ch as u16,
            dst_w: dst_w as u16,
            dst_h: dst_h as u16,
            format: self.p.format,
            transposed: orient.transposed,
            scanline: self.sl as u32 + 1,
        };
        self.out.begin(Geom {
            crop_x: cx,
            crop_y: cy,
            crop_w: cw,
            crop_h: ch,
            line_len: dw,
            lines: dh,
            format: self.p.format,
            orient,
        });
        Ok(())
    }

    // ── Pixels ──────────────────────────────────────────────────────────

    fn pixels(&mut self, work: &mut Work, row: &mut [u8]) -> Event {
        let info = self.info;
        if work.window.len() < WINDOW_LEN
            || work.lines.len() < info.lines_len()
            || work.strip.len() < info.strip_len()
            || work.vacc.len() < info.vacc_len()
            || work.err.len() < info.err_len()
            || row.len() < info.row_bytes()
        {
            return self.fail(Status::NoRoom);
        }
        let n = self.sl + 1;
        if !self.started {
            self.started = true;
            self.out.clear(work.vacc, work.err);
            // The scanline before the first is zeros [PNG §9.2].
            work.lines[..2 * n].fill(0);
        }
        let mut budget = self.p.lines_per_call as u32;
        loop {
            if let Some(l) = self.out.next_line(work.strip, work.vacc, work.err, row) {
                return match l {
                    Line::Row(y) => Event::Row { y },
                    Line::Column(x) => Event::Column { x },
                };
            }
            if self.out.finished() || self.y >= self.rows {
                // Every line is out. A picture read to its last scanline is
                // read to the end of its zlib stream, for the Adler-32; one
                // cropped short ends here.
                if self.y >= self.rows && !self.interlaced {
                    loop {
                        let mut rest = [0u8; 64];
                        let (used, _, st) = self.inf.inflate(
                            &self.zwin[self.zr..self.zw],
                            self.idat_done,
                            work.window,
                            &mut rest,
                        );
                        self.zr += used;
                        match st {
                            inflate::Status::OutputFull => {}
                            inflate::Status::Done => break,
                            inflate::Status::NeedInput => {
                                if self.zr == 0 && self.zw == ZWIN {
                                    return self.fail(Status::Corrupt);
                                }
                                return Event::NeedInput;
                            }
                            inflate::Status::Error(inflate::Error::Truncated) => {
                                return self.fail(Status::Truncated)
                            }
                            inflate::Status::Error(_) => return self.fail(Status::Corrupt),
                        }
                    }
                }
                self.phase = Phase::Done;
                return Event::End;
            }
            if self.filled < n {
                let base = self.cur * n;
                let (used, made, st) = self.inf.inflate(
                    &self.zwin[self.zr..self.zw],
                    self.idat_done,
                    work.window,
                    &mut work.lines[base + self.filled..base + n],
                );
                self.zr += used;
                self.filled += made;
                match st {
                    inflate::Status::OutputFull => {}
                    inflate::Status::NeedInput => {
                        if self.zr == 0 && self.zw == ZWIN {
                            // One step needs more than the window holds.
                            return self.fail(Status::Corrupt);
                        }
                        return Event::NeedInput;
                    }
                    inflate::Status::Done => {
                        if self.filled < n {
                            return self.fail(Status::Corrupt);
                        }
                    }
                    inflate::Status::Error(inflate::Error::Truncated) => {
                        return self.fail(Status::Truncated)
                    }
                    inflate::Status::Error(_) => return self.fail(Status::Corrupt),
                }
                continue;
            }
            // A whole scanline.
            if !self.unfilter(work.lines) {
                return self.fail(Status::Corrupt);
            }
            if self.out.row_in_crop(self.y) {
                self.convert(work);
            }
            self.out.end_strip(self.y, 1);
            self.y += 1;
            self.filled = 0;
            self.cur ^= 1;
            if budget > 0 {
                budget -= 1;
                if budget == 0 {
                    return Event::Pause;
                }
            }
        }
    }

    /// Reverse the current scanline's filter [PNG §9.2]. `false`: an
    /// unknown filter type.
    fn unfilter(&self, lines: &mut [u8]) -> bool {
        let n = self.sl + 1;
        // `split_at_mut` would carry a panic message (see
        // `strip_out::move_down`); `Info::lines_len` is `2 * n`.
        let Some((a, b)) = lines[..2 * n].split_at_mut_checked(n) else {
            return false;
        };
        let (cur, prev) = if self.cur == 0 { (a, &*b) } else { (b, &*a) };
        let ft = cur[0];
        let (cur, prev) = (&mut cur[1..], &prev[1..]);
        let bpp = self.fbpp;
        match ft {
            0 => {}
            1 => {
                for i in bpp..cur.len() {
                    cur[i] = cur[i].wrapping_add(cur[i - bpp]);
                }
            }
            2 => {
                for i in 0..cur.len() {
                    cur[i] = cur[i].wrapping_add(prev[i]);
                }
            }
            3 => {
                for i in 0..cur.len() {
                    let left = if i >= bpp { cur[i - bpp] as u32 } else { 0 };
                    cur[i] = cur[i].wrapping_add(((left + prev[i] as u32) >> 1) as u8);
                }
            }
            4 => {
                for i in 0..cur.len() {
                    let (a, c) = if i >= bpp {
                        (cur[i - bpp] as i32, prev[i - bpp] as i32)
                    } else {
                        (0, 0)
                    };
                    let b = prev[i] as i32;
                    // The Paeth predictor [PNG §9.4].
                    let p = a + b - c;
                    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                    let pred = if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    };
                    cur[i] = cur[i].wrapping_add(pred as u8);
                }
            }
            _ => return false,
        }
        true
    }

    /// The crop's pixels of the current scanline into the output stage.
    fn convert(&mut self, work: &mut Work) {
        let n = self.sl + 1;
        let line = &work.lines[self.cur * n + 1..self.cur * n + n];
        let g = *self.out.geom();
        let d = self.depth as u32;
        let bg = self.p.background;
        let trns = &self.trns[..self.trns_n as usize];
        let x_end = core::cmp::min(g.crop_x + g.crop_w, self.pw);
        for x in g.crop_x..x_end {
            let (rgb, a) = match self.ctype {
                0 => {
                    let s = sample(line, x, d);
                    let v = to8(s, d);
                    let key = trns.len() >= 2 && s == u16::from_be_bytes([trns[0], trns[1]]) as u32;
                    ([v, v, v], if key { 0 } else { 255 })
                }
                2 => {
                    let s = [
                        sample(line, 3 * x, d),
                        sample(line, 3 * x + 1, d),
                        sample(line, 3 * x + 2, d),
                    ];
                    let key = trns.len() >= 6
                        && (0..3).all(|c| {
                            s[c] == u16::from_be_bytes([trns[2 * c], trns[2 * c + 1]]) as u32
                        });
                    (
                        [to8(s[0], d), to8(s[1], d), to8(s[2], d)],
                        if key { 0 } else { 255 },
                    )
                }
                3 => {
                    let i = sample(line, x, d) as usize;
                    if 3 * i + 2 < self.plte_n as usize {
                        let a = if i < trns.len() { trns[i] } else { 255 };
                        (
                            [self.plte[3 * i], self.plte[3 * i + 1], self.plte[3 * i + 2]],
                            a,
                        )
                    } else {
                        // An index past the palette: black, opaque.
                        ([0, 0, 0], 255)
                    }
                }
                4 => {
                    let v = to8(sample(line, 2 * x, d), d);
                    ([v, v, v], to8(sample(line, 2 * x + 1, d), d))
                }
                _ => (
                    [
                        to8(sample(line, 4 * x, d), d),
                        to8(sample(line, 4 * x + 1, d), d),
                        to8(sample(line, 4 * x + 2, d), d),
                    ],
                    to8(sample(line, 4 * x + 3, d), d),
                ),
            };
            let px = if a == 255 {
                rgb
            } else {
                [
                    over(rgb[0], a, bg[0]),
                    over(rgb[1], a, bg[1]),
                    over(rgb[2], a, bg[2]),
                ]
            };
            self.out.push(work.strip, 0, x, px);
        }
    }
}

/// Sample `i` of a scanline at `d` bits a sample, big-endian, packed from
/// the most significant bit [PNG §7.2].
fn sample(line: &[u8], i: u32, d: u32) -> u32 {
    match d {
        8 => line[i as usize] as u32,
        16 => u16::from_be_bytes([line[2 * i as usize], line[2 * i as usize + 1]]) as u32,
        _ => {
            let bit = i * d;
            let shift = 8 - d - (bit & 7);
            (line[(bit >> 3) as usize] as u32 >> shift) & ((1 << d) - 1)
        }
    }
}

/// A `d`-bit sample as 8 bits: low depths replicated [PNG §13.12], 16 bits
/// scaled by 255/65535, rounded.
fn to8(v: u32, d: u32) -> u8 {
    match d {
        1 => (v * 255) as u8,
        2 => (v * 85) as u8,
        4 => (v * 17) as u8,
        8 => v as u8,
        _ => ((v * 255 + 32895) >> 16) as u8,
    }
}

/// `c` at alpha `a` over `bg`, rounded: `(c·a + bg·(255 − a)) / 255`.
fn over(c: u8, a: u8, bg: u8) -> u8 {
    let t = c as u32 * a as u32 + bg as u32 * (255 - a as u32) + 128;
    ((t + (t >> 8)) >> 8) as u8
}
