//! PNG and APNG writer for the `png_enc` clean-room unit.
//!
//! Written by Team B from the released specification
//! `.context/clean_room/png_enc/spec/png_enc_r01_released.md` ("spec r01")
//! and the W3C PNG Recommendation (third edition) it cites as PNG3. Every
//! constant and decision cites `[spec r01 §x]`. No PNG or APNG encoder source
//! was consulted (`.context/clean_room/png_enc/roster.md`).
//!
//! The writer encodes complete frames held by the caller: a retained surface
//! of input pixels (`frame`), and for APNG the canvas a decoder shows
//! (`canvas`). Its output bytes are a pure function of the parameters and the
//! sequence of frame contents [spec r01 §1.3]. Assembling frames from regions
//! is `raster_surface`'s job, and compression is `zlib_enc`'s.
//!
//! Output is written into a caller-provided buffer, chunk by chunk and in
//! place, so a slow consumer stalls the writer rather than losing bytes. For
//! `unchanged = extend` everything from `acTL` on is held in a second buffer
//! until the animation ends [spec r01 §5.6.2].
//!
//! Pure, allocation-free, `unsafe`-free, 32-bit arithmetic only, with one
//! `u32` division per output frame (the delay gcd) [spec r01 §6.4].

use super::zlib_enc::{Deflate, Level, Progress};

/// Output container [spec r01 §1.4 `container`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    Png,
    Apng,
}

/// Filter strategy [spec r01 §1.4 `filter`, §4.8.3].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterMode {
    Auto,
    None,
    Sub,
    Up,
    Average,
    Paeth,
    Msad,
}

/// Treatment of unchanged frames [spec r01 §1.4 `unchanged`, §5.6].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unchanged {
    Repeat,
    Extend,
}

/// Input pixel format [spec r01 §4.2].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Rgb565,
    Rgba8,
}

impl Format {
    pub const fn bpp(self) -> usize {
        match self {
            Format::Rgb565 => 2,
            Format::Rgba8 => 4,
        }
    }
}

/// The parameter set [spec r01 §1.4]. Ranges are checked by `validate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Params {
    pub container: Container,
    pub level: Level,
    pub window_bits: u32,
    pub filter: FilterMode,
    pub idat_size: u32,
    /// `color_chunks = srgb`.
    pub srgb_chunks: bool,
    /// `opaque_alpha = drop`.
    pub drop_alpha: bool,
    pub max_width: u32,
    pub max_height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub loop_count: u32,
    pub damage_subrect: bool,
    pub unchanged: Unchanged,
    pub frame_count: u32,
}

impl Params {
    /// The defaults of [spec r01 §1.4].
    pub const fn defaults() -> Params {
        Params {
            container: Container::Png,
            level: Level::Default,
            window_bits: 15,
            filter: FilterMode::Auto,
            idat_size: 8192,
            srgb_chunks: true,
            drop_alpha: false,
            max_width: 1920,
            max_height: 1080,
            fps_num: 30,
            fps_den: 1,
            loop_count: 0,
            damage_subrect: true,
            unchanged: Unchanged::Repeat,
            frame_count: 0,
        }
    }

    /// `E_PARAM` checks [spec r01 §1.4, §7]. `hold_len` is the hold buffer
    /// the caller provides (`hold_bytes`).
    pub fn validate(&self, hold_len: usize) -> Result<(), Error> {
        let ok = (8..=15).contains(&self.window_bits)
            && (1..=1_048_576).contains(&self.idat_size)
            && (1..=16384).contains(&self.max_width)
            && (1..=16384).contains(&self.max_height)
            && (1..=65535).contains(&self.fps_num)
            && (1..=65535).contains(&self.fps_den)
            && self.loop_count <= 0x7FFF_FFFF
            && self.frame_count <= 0x7FFF_FFFF;
        if !ok {
            return Err(Error::Param);
        }
        if self.container == Container::Apng {
            // Forbidden combinations [spec r01 §7 `E_PARAM`].
            if self.drop_alpha {
                return Err(Error::Param);
            }
            if self.unchanged == Unchanged::Repeat && self.frame_count == 0 {
                return Err(Error::Param);
            }
            if self.unchanged == Unchanged::Extend && hold_len < 1024 {
                return Err(Error::Param);
            }
        }
        Ok(())
    }

    /// The filter `auto` resolves to [spec r01 §4.8.3, D-18].
    fn filter(&self) -> FilterMode {
        match self.filter {
            FilterMode::Auto if self.level == Level::Store => FilterMode::None,
            FilterMode::Auto => FilterMode::Msad,
            f => f,
        }
    }
}

/// Errors [spec r01 §7]. Input-side errors (`E_FORMAT` … `E_BAND_ORDER`,
/// `E_PARTIAL_FRAME`) belong to the caller that assembles frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Param,
    Truncated,
    HoldOverflow,
    OutputLimit,
    /// Non-terminal: input after the end; the frame is discarded.
    ExtraFrame,
}

/// What the writer is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Ready for the next frame or for the end of input.
    Ready,
    /// More work is possible now.
    Working,
    /// The output buffer is full: drain `pending`.
    NeedDrain,
    /// `IEND` written; drain what is pending.
    Finished,
    /// A terminal error: nothing more is written.
    Failed(Error),
}

/// Buffers the caller owns and passes to every `step`.
pub struct Bufs<'a> {
    /// The completed input frame, `W·H·bpp_in` bytes, tightly packed.
    pub frame: &'a [u8],
    /// APNG only: the canvas `Cv`, same size. Unused for PNG.
    pub canvas: &'a mut [u8],
    /// Output assembly buffer: at least `idat_size + 128` bytes.
    pub out: &'a mut [u8],
    /// `unchanged = extend` only: the hold buffer (`hold_bytes`).
    pub hold: &'a mut [u8],
    /// The compressor, reset by the writer for each datastream.
    pub z: &'a mut Deflate,
    /// Scanline rows (prior, current, filtered): at least
    /// `rows_capacity(width)` bytes [spec r01 §6.1 "Scanline rows"].
    pub rows: &'a mut [u8],
}

/// Bytes of `Bufs::rows` for surfaces up to `width` pixels wide:
/// `3 · width · 4 + 1` [spec r01 §6.1].
pub const fn rows_capacity(width: u32) -> usize {
    3 * width as usize * 4 + 1
}

/// Minimum output buffer for a given `idat_size`: one data chunk under
/// assembly plus the largest group of small chunks written at once.
pub const fn out_capacity(idat_size: u32) -> usize {
    idat_size as usize + 128
}

/// CRC-32 table [spec r01 §4.5].
const CRC_TABLE: [u32; 256] = build_crc_table();

const fn build_crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut k = 0;
    while k < 256 {
        let mut c = k as u32;
        let mut i = 0;
        while i < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            i += 1;
        }
        t[k] = c;
        k += 1;
    }
    t
}

/// CRC-32 of `data` [spec r01 §4.5].
pub fn crc32(data: &[u8]) -> u32 {
    crc_update(0xFFFF_FFFF, data) ^ 0xFFFF_FFFF
}

fn crc_update(mut c: u32, data: &[u8]) -> u32 {
    for &b in data {
        c = CRC_TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c
}

/// PNG signature [spec r01 §4.1].
const SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
/// `IEND`, always these 12 bytes [spec r01 §4.11].
const IEND: [u8; 12] = [0, 0, 0, 0, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82];
/// `sBIT` for RGB565 [spec r01 §4.7].
const SBIT: [u8; 15] = [
    0, 0, 0, 3, 0x73, 0x42, 0x49, 0x54, 5, 6, 5, 0x33, 0x0b, 0x8d, 0x80,
];
/// `sRGB`, perceptual intent [spec r01 §4.7].
const SRGB: [u8; 13] = [
    0, 0, 0, 1, 0x73, 0x52, 0x47, 0x42, 0, 0xae, 0xce, 0x1c, 0xe9,
];
/// `gAMA` 45455 [spec r01 §4.7].
const GAMA: [u8; 16] = [
    0, 0, 0, 4, 0x67, 0x41, 0x4d, 0x41, 0, 0, 0xb1, 0x8f, 0x0b, 0xfc, 0x61, 0x05,
];

/// Bookkeeping for one output buffer, assembled in place.
#[derive(Clone, Copy, Debug, Default)]
struct Sink {
    /// Bytes drained by the caller (`out` only).
    read: usize,
    /// End of complete chunks: what may be drained.
    committed: usize,
    /// End of written bytes, an open chunk included.
    len: usize,
    /// Start of the open data chunk, if one is open.
    chunk_at: Option<usize>,
    /// Data bytes in the open chunk (sequence number excluded).
    chunk_data: u32,
}

impl Sink {
    /// Drop drained bytes so the free space is at the end.
    fn compact(&mut self, buf: &mut [u8]) {
        if self.read == 0 {
            return;
        }
        buf.copy_within(self.read..self.len, 0);
        self.committed -= self.read;
        self.len -= self.read;
        if let Some(at) = self.chunk_at.as_mut() {
            *at -= self.read;
        }
        self.read = 0;
    }

    /// Whether `need` bytes fit after the written ones, compacting drained
    /// bytes away first if that is what it takes.
    fn ensure(&mut self, buf: &mut [u8], need: usize) -> bool {
        if buf.len() - self.len < need {
            self.compact(buf);
        }
        buf.len() - self.len >= need
    }

    /// Free bytes, compacting first.
    fn free(&mut self, buf: &mut [u8]) -> usize {
        self.compact(buf);
        buf.len() - self.len
    }

    /// Write `bytes` whole, as complete chunks; `false` if they do not fit.
    fn put(&mut self, buf: &mut [u8], bytes: &[u8]) -> bool {
        if !self.ensure(buf, bytes.len()) {
            return false;
        }
        buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        if self.chunk_at.is_none() {
            self.committed = self.len;
        }
        true
    }
}

/// Write a small chunk (`len`, `type`, `data`, CRC) into `scratch`,
/// returning its length.
fn small_chunk(scratch: &mut [u8; 64], ty: &[u8; 4], data: &[u8]) -> usize {
    scratch[..4].copy_from_slice(&(data.len() as u32).to_be_bytes());
    scratch[4..8].copy_from_slice(ty);
    scratch[8..8 + data.len()].copy_from_slice(data);
    let crc = crc32(&scratch[4..8 + data.len()]);
    scratch[8 + data.len()..12 + data.len()].copy_from_slice(&crc.to_be_bytes());
    12 + data.len()
}

/// Delay of an output frame standing for `c` input frames, reduced
/// [spec r01 §5.5, D-22]. `None` when the numerator would pass 65535.
fn delay(c: u32, fps_num: u32, fps_den: u32) -> Option<(u16, u16)> {
    use core::num::NonZeroU32;
    let n = c * fps_den;
    // Euclid with 32-bit remainders [spec r01 §5.5]. Divisors are
    // `NonZeroU32`, so no divide-by-zero path is emitted (it would not link
    // in a PIC module); `fps_num ≥ 1` makes the gcd at least 1.
    let (mut a, mut b) = (n, fps_num);
    while let Some(nz) = NonZeroU32::new(b) {
        let r = a % nz;
        a = b;
        b = r;
    }
    let g = NonZeroU32::new(a)?;
    let num = n / g;
    let den = fps_num / g;
    if num > 65535 {
        None
    } else {
        Some((num as u16, den as u16))
    }
}

/// Where the writer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Idle,
    /// PNG with `drop`: is every alpha 255? [spec r01 §4.4]
    AlphaScan {
        row: u32,
    },
    /// APNG: the changed-pixel bounding box `Δ` [spec r01 §5.3].
    Diff {
        row: u32,
    },
    /// The output frame is planned: write its leading chunks.
    Begin,
    /// Scanlines into the compressor [spec r01 §4.9].
    Rows {
        row: u32,
        pushed: u32,
    },
    /// Compressor flush and the frame's last data chunk.
    Flush,
    /// APNG: `Cv` = `In` over the written region [spec r01 §5.2].
    CanvasUpdate {
        row: u32,
    },
    /// `repeat` at the end of input: padding no-op frames [spec r01 §5.6.1].
    Pad,
    /// `extend` at the end: `acTL`, the hold buffer, then `IEND`
    /// [spec r01 §5.6.2].
    ExtendActl,
    ExtendCopy {
        off: usize,
    },
    Iend,
    Finished,
    Failed(Error),
}

/// Compressor positions per call: a slice of work, never a result.
const Z_SLICE: u32 = 4096;

/// The PNG/APNG writer.
pub struct PngWriter {
    prm: Params,
    filter: FilterMode,
    // ── surface ──
    w: u32,
    h: u32,
    format: Format,
    have_surface: bool,
    /// Output colour type 6 rather than 2 [spec r01 §4.4].
    rgba_out: bool,
    all_opaque: bool,
    // ── progress ──
    stage: Stage,
    preamble_done: bool,
    in_frames: u32,
    out_frames: u32,
    seq: u32,
    end_of_input: bool,
    /// The output frame being written is a padding frame (§5.6.1).
    padding: bool,
    // ── the planned output frame ──
    rx: u32,
    ry: u32,
    rw: u32,
    rh: u32,
    noop: bool,
    z_finished: bool,
    /// Δ bounding box; empty while `min_x > max_x`.
    min_x: u32,
    min_y: u32,
    max_x: u32,
    max_y: u32,
    /// `extend`: input frames the most recent output frame stands for, and
    /// its `fcTL` offset in the hold buffer.
    last_c: u32,
    last_fctl_at: usize,
    out: Sink,
    hold: Sink,
}

impl PngWriter {
    /// A writer for `prm`, which the caller has validated (`Params::validate`).
    pub fn new(prm: Params) -> Self {
        PngWriter {
            prm,
            filter: prm.filter(),
            w: 0,
            h: 0,
            format: Format::Rgb565,
            have_surface: false,
            rgba_out: false,
            all_opaque: true,
            stage: Stage::Idle,
            preamble_done: false,
            in_frames: 0,
            out_frames: 0,
            seq: 0,
            end_of_input: false,
            padding: false,
            rx: 0,
            ry: 0,
            rw: 0,
            rh: 0,
            noop: false,
            z_finished: false,
            min_x: 1,
            min_y: 0,
            max_x: 0,
            max_y: 0,
            last_c: 0,
            last_fctl_at: 0,
            out: Sink::default(),
            hold: Sink::default(),
        }
    }

    /// Bytes ready for the consumer.
    pub fn pending<'b>(&self, out: &'b [u8]) -> &'b [u8] {
        &out[self.out.read..self.out.committed]
    }

    /// The consumer took `n` bytes of `pending`.
    pub fn drained(&mut self, n: usize) {
        self.out.read = (self.out.read + n).min(self.out.committed);
    }

    /// Whether the writer waits for a frame or for the end of input.
    pub fn is_ready(&self) -> bool {
        self.stage == Stage::Idle
    }

    /// Whether the datastream is complete (it may still be draining).
    pub fn is_finished(&self) -> bool {
        self.stage == Stage::Finished
    }

    fn apng(&self) -> bool {
        self.prm.container == Container::Apng
    }

    fn extend(&self) -> bool {
        self.apng() && self.prm.unchanged == Unchanged::Extend
    }

    /// A complete frame is in `Bufs::frame`. The caller has checked the
    /// surface against `max_width`/`max_height` and against earlier frames
    /// [spec r01 §7]; call only when `is_ready`. `ExtraFrame` is
    /// non-terminal: the frame is discarded [spec r01 §7 `E_EXTRA_FRAME`].
    pub fn frame_ready(&mut self, w: u32, h: u32, format: Format) -> Result<(), Error> {
        if let Stage::Failed(e) = self.stage {
            return Err(e);
        }
        if self.stage != Stage::Idle || self.end_of_input {
            return Err(Error::ExtraFrame);
        }
        if !self.have_surface {
            self.w = w;
            self.h = h;
            self.format = format;
            self.have_surface = true;
            self.rgba_out = format == Format::Rgba8;
        }
        self.stage = if !self.apng() {
            if format == Format::Rgba8 && self.prm.drop_alpha {
                self.all_opaque = true;
                Stage::AlphaScan { row: 0 }
            } else {
                self.plan_full();
                Stage::Begin
            }
        } else if self.in_frames == 0 {
            // Frame 0 is the full canvas [spec r01 §5.3].
            self.plan_full();
            Stage::Begin
        } else {
            self.min_x = 1;
            self.max_x = 0;
            Stage::Diff { row: 0 }
        };
        Ok(())
    }

    /// No more input [spec r01 §5.6, §7].
    pub fn end_input(&mut self) {
        if self.end_of_input {
            return;
        }
        self.end_of_input = true;
        if self.stage == Stage::Idle {
            self.stage = self.end_stage();
        }
    }

    fn end_stage(&self) -> Stage {
        if self.in_frames == 0 {
            return Stage::Failed(Error::Truncated);
        }
        if !self.apng() {
            Stage::Iend
        } else if self.extend() {
            Stage::ExtendActl
        } else {
            Stage::Pad
        }
    }

    fn plan_full(&mut self) {
        self.in_frames += 1;
        self.set_region(0, 0, self.w, self.h, false);
    }

    fn set_region(&mut self, x: u32, y: u32, w: u32, h: u32, noop: bool) {
        self.rx = x;
        self.ry = y;
        self.rw = w;
        self.rh = h;
        self.noop = noop;
    }

    /// Advance by at most `budget` units (rows, compressor slices, chunks).
    /// The output never depends on the budget [spec r01 §6.3].
    pub fn step(&mut self, b: &mut Bufs<'_>, budget: u32) -> Status {
        let mut work = 0;
        while work < budget {
            work += 1;
            match self.stage {
                Stage::Idle => return Status::Ready,
                Stage::Finished => return Status::Finished,
                Stage::Failed(e) => return Status::Failed(e),
                Stage::AlphaScan { row } => self.alpha_scan_row(b, row),
                Stage::Diff { row } => self.diff_row(b, row),
                Stage::Begin => {
                    if let Some(st) = self.begin(b) {
                        return st;
                    }
                }
                Stage::Rows { row, pushed } => {
                    if let Some(st) = self.rows(b, row, pushed) {
                        return st;
                    }
                }
                Stage::Flush => {
                    if let Some(st) = self.flush(b) {
                        return st;
                    }
                }
                Stage::CanvasUpdate { row } => self.canvas_row(b, row),
                Stage::Pad => {
                    if self.out_frames >= self.prm.frame_count {
                        self.stage = Stage::Iend;
                    } else {
                        // A no-op frame, c = 1 [spec r01 §5.6.1].
                        self.padding = true;
                        self.set_region(0, 0, 1, 1, true);
                        self.stage = Stage::Begin;
                    }
                }
                Stage::ExtendActl => {
                    let mut s = [0u8; 64];
                    let n = self.actl_chunk(&mut s, self.out_frames);
                    if !self.out.put(b.out, &s[..n]) {
                        return Status::NeedDrain;
                    }
                    self.stage = Stage::ExtendCopy { off: 0 };
                }
                Stage::ExtendCopy { off } => {
                    let left = self.hold.len - off;
                    if left == 0 {
                        self.stage = Stage::Iend;
                        continue;
                    }
                    let free = self.out.free(b.out);
                    if free == 0 {
                        return Status::NeedDrain;
                    }
                    let n = left.min(free);
                    self.out.put(b.out, &b.hold[off..off + n]);
                    self.stage = Stage::ExtendCopy { off: off + n };
                }
                Stage::Iend => {
                    if !self.out.put(b.out, &IEND) {
                        return Status::NeedDrain;
                    }
                    self.stage = Stage::Finished;
                }
            }
        }
        match self.stage {
            Stage::Idle => Status::Ready,
            Stage::Finished => Status::Finished,
            Stage::Failed(e) => Status::Failed(e),
            _ => Status::Working,
        }
    }

    fn alpha_scan_row(&mut self, b: &Bufs<'_>, row: u32) {
        let stride = self.w as usize * 4;
        let line = &b.frame[row as usize * stride..(row as usize + 1) * stride];
        if line.chunks_exact(4).any(|p| p[3] != 255) {
            self.all_opaque = false;
        }
        if row + 1 == self.h || !self.all_opaque {
            // Colour type 2 only when every alpha is 255 [spec r01 §4.4].
            self.rgba_out = !self.all_opaque;
            self.plan_full();
            self.stage = Stage::Begin;
        } else {
            self.stage = Stage::AlphaScan { row: row + 1 };
        }
    }

    /// One row of `Δ` against `Cv` [spec r01 §5.3]: a pixel differs when any
    /// of its bytes differ.
    fn diff_row(&mut self, b: &mut Bufs<'_>, row: u32) {
        let bpp = self.format.bpp();
        let stride = self.w as usize * bpp;
        let at = row as usize * stride;
        let a = &b.frame[at..at + stride];
        let c = &b.canvas[at..at + stride];
        if a != c {
            let mut first = u32::MAX;
            let mut last = 0;
            for x in 0..self.w {
                let p = x as usize * bpp;
                if a[p..p + bpp] != c[p..p + bpp] {
                    if first == u32::MAX {
                        first = x;
                    }
                    last = x;
                }
            }
            if self.min_x > self.max_x {
                self.min_x = first;
                self.max_x = last;
                self.min_y = row;
            } else {
                self.min_x = self.min_x.min(first);
                self.max_x = self.max_x.max(last);
            }
            self.max_y = row;
        }
        if row + 1 < self.h {
            self.stage = Stage::Diff { row: row + 1 };
            return;
        }
        // The comparison is complete: plan this input frame.
        self.in_frames += 1;
        if self.min_x > self.max_x {
            // Unchanged [spec r01 §5.6]. `extend` folds it into the most
            // recent output frame's delay while that still fits.
            if self.extend() {
                if let Some(d) = delay(self.last_c + 1, self.prm.fps_num, self.prm.fps_den) {
                    self.last_c += 1;
                    self.patch_last_fctl(b, d);
                    self.after_frame();
                    return;
                }
            }
            self.set_region(0, 0, 1, 1, true);
        } else if self.prm.damage_subrect {
            let (x, y) = (self.min_x, self.min_y);
            self.set_region(x, y, self.max_x - x + 1, self.max_y - y + 1, false);
        } else {
            self.set_region(0, 0, self.w, self.h, false);
        }
        self.stage = Stage::Begin;
    }

    /// Write the chunks that precede the planned frame's data, and open its
    /// zlib datastream. `Some` is a stall.
    fn begin(&mut self, b: &mut Bufs<'_>) -> Option<Status> {
        if !self.preamble_done {
            // [spec r01 §4.1, §5.1, D-13]
            let mut buf = [0u8; 128];
            let mut n = 0;
            buf[..8].copy_from_slice(&SIGNATURE);
            n += 8;
            let mut ihdr = [0u8; 13];
            ihdr[..4].copy_from_slice(&self.w.to_be_bytes());
            ihdr[4..8].copy_from_slice(&self.h.to_be_bytes());
            ihdr[8] = 8;
            ihdr[9] = if self.rgba_out { 6 } else { 2 };
            let mut s = [0u8; 64];
            let k = small_chunk(&mut s, b"IHDR", &ihdr);
            buf[n..n + k].copy_from_slice(&s[..k]);
            n += k;
            if self.format == Format::Rgb565 {
                buf[n..n + SBIT.len()].copy_from_slice(&SBIT);
                n += SBIT.len();
            }
            if self.prm.srgb_chunks {
                buf[n..n + SRGB.len()].copy_from_slice(&SRGB);
                n += SRGB.len();
                buf[n..n + GAMA.len()].copy_from_slice(&GAMA);
                n += GAMA.len();
            }
            if self.apng() && !self.extend() {
                // `num_frames = frame_count`, up front [spec r01 §5.6.1].
                let k = self.actl_chunk(&mut s, self.prm.frame_count);
                buf[n..n + k].copy_from_slice(&s[..k]);
                n += k;
            }
            if !self.out.put(b.out, &buf[..n]) {
                return Some(Status::NeedDrain);
            }
            self.preamble_done = true;
        }
        if self.apng() {
            // `fcTL` with c = 1 [spec r01 §5.4, §5.5].
            let (dn, dd) = delay(1, self.prm.fps_num, self.prm.fps_den).unwrap_or((1, 1));
            let mut data = [0u8; 26];
            data[..4].copy_from_slice(&self.seq.to_be_bytes());
            data[4..8].copy_from_slice(&self.rw.to_be_bytes());
            data[8..12].copy_from_slice(&self.rh.to_be_bytes());
            data[12..16].copy_from_slice(&self.rx.to_be_bytes());
            data[16..20].copy_from_slice(&self.ry.to_be_bytes());
            data[20..22].copy_from_slice(&dn.to_be_bytes());
            data[22..24].copy_from_slice(&dd.to_be_bytes());
            // dispose_op NONE, blend_op SOURCE [spec r01 §5.4, D-21]: zero.
            let mut s = [0u8; 64];
            let k = small_chunk(&mut s, b"fcTL", &data);
            if self.extend() {
                let at = self.hold.len;
                if !self.hold.put(b.hold, &s[..k]) {
                    self.stage = Stage::Failed(Error::HoldOverflow);
                    return None;
                }
                self.last_fctl_at = at;
            } else if !self.out.put(b.out, &s[..k]) {
                return Some(Status::NeedDrain);
            }
            self.seq += 1;
            self.last_c = 1;
        }
        self.out_frames += 1;
        // One independent zlib datastream per frame [spec r01 §2.1].
        if b.z.reset(self.prm.level, self.prm.window_bits).is_err() {
            self.stage = Stage::Failed(Error::Param);
            return None;
        }
        self.z_finished = false;
        self.stage = Stage::Rows { row: 0, pushed: 0 };
        None
    }

    /// `acTL` [spec r01 §5.7].
    fn actl_chunk(&self, s: &mut [u8; 64], num_frames: u32) -> usize {
        let mut data = [0u8; 8];
        data[..4].copy_from_slice(&num_frames.to_be_bytes());
        data[4..].copy_from_slice(&self.prm.loop_count.to_be_bytes());
        small_chunk(s, b"acTL", &data)
    }

    /// Rewrite the most recent `fcTL`'s delay and CRC in the hold buffer
    /// [spec r01 §5.6.2].
    fn patch_last_fctl(&mut self, b: &mut Bufs<'_>, (dn, dd): (u16, u16)) {
        let at = self.last_fctl_at;
        b.hold[at + 28..at + 30].copy_from_slice(&dn.to_be_bytes());
        b.hold[at + 30..at + 32].copy_from_slice(&dd.to_be_bytes());
        let crc = crc32(&b.hold[at + 4..at + 34]);
        b.hold[at + 34..at + 38].copy_from_slice(&crc.to_be_bytes());
    }

    /// Bytes per output pixel [spec r01 §4.4].
    fn bpp_out(&self) -> usize {
        if self.rgba_out {
            4
        } else {
            3
        }
    }

    /// The three scanline rows within `Bufs::rows`: prior, current and
    /// filtered, each `W·4` bytes (the filtered one plus its type byte).
    fn row_stride(&self) -> usize {
        self.w as usize * 4
    }

    /// Expand row `row` of the planned region into the current row
    /// [spec r01 §4.3, §4.4], returning its length `R`.
    fn expand_row(&self, b: &mut Bufs<'_>, row: u32) -> usize {
        let bpp_in = self.format.bpp();
        let bpp_out = self.bpp_out();
        let stride = self.w as usize * bpp_in;
        let rs = self.row_stride();
        // A no-op frame's pixel is `Cv(0, 0)` [spec r01 §5.6].
        let (src, y): (&[u8], u32) = if self.noop {
            (&*b.canvas, 0)
        } else {
            (b.frame, self.ry + row)
        };
        let start = y as usize * stride + self.rx as usize * bpp_in;
        let px = &src[start..start + self.rw as usize * bpp_in];
        let cur = &mut b.rows[rs..2 * rs];
        let mut o = 0;
        for p in px.chunks_exact(bpp_in) {
            match self.format {
                Format::Rgb565 => {
                    // Left bit replication [spec r01 §4.3, D-15].
                    let u = p[0] as u32 | (p[1] as u32) << 8;
                    let (r5, g6, b5) = (u >> 11, (u >> 5) & 63, u & 31);
                    cur[o] = ((r5 << 3) | (r5 >> 2)) as u8;
                    cur[o + 1] = ((g6 << 2) | (g6 >> 4)) as u8;
                    cur[o + 2] = ((b5 << 3) | (b5 >> 2)) as u8;
                    o += 3;
                }
                Format::Rgba8 => {
                    cur[o..o + bpp_out].copy_from_slice(&p[..bpp_out]);
                    o += bpp_out;
                }
            }
        }
        o
    }

    /// Filter the current row against the prior one into the filtered row
    /// [spec r01 §4.8], returning the scanline length `1 + R`.
    fn filter_row(&self, rows: &mut [u8], r: usize, first: bool) -> usize {
        let bpp = self.bpp_out();
        let rs = self.row_stride();
        let (prior, rest) = rows.split_at_mut(rs);
        let (cur, filt) = rest.split_at_mut(rs);
        if first {
            prior[..r].fill(0);
        }
        let t = match self.filter {
            FilterMode::None | FilterMode::Auto => 0,
            FilterMode::Sub => 1,
            FilterMode::Up => 2,
            FilterMode::Average => 3,
            FilterMode::Paeth => 4,
            FilterMode::Msad => {
                // Smallest signed-magnitude sum; ties to the lowest type
                // [spec r01 §4.8.3, D-18].
                let mut best = (u32::MAX, 0u8);
                for t in 0..5u8 {
                    let mut score = 0u32;
                    for i in 0..r {
                        let v = filtered(t, cur, prior, i, bpp);
                        score += if v < 128 { v as u32 } else { 256 - v as u32 };
                    }
                    if score < best.0 {
                        best = (score, t);
                    }
                }
                best.1
            }
        };
        filt[0] = t;
        for i in 0..r {
            filt[1 + i] = filtered(t, cur, prior, i, bpp);
        }
        1 + r
    }

    /// Scanlines into the compressor, and its output into data chunks.
    fn rows(&mut self, b: &mut Bufs<'_>, row: u32, pushed: u32) -> Option<Status> {
        if let Some(st) = self.drain_z(b) {
            return Some(st);
        }
        if row == self.rh {
            self.stage = Stage::Flush;
            return None;
        }
        // Building is idempotent (it reads the prior row, which changes only
        // when the row completes), so a row whose push stalled is rebuilt.
        let r = self.expand_row(b, row);
        let len = self.filter_row(b.rows, r, row == 0);
        let rs = self.row_stride();
        let took = b.z.push(&b.rows[2 * rs + pushed as usize..2 * rs + len]) as u32;
        let pushed = pushed + took;
        if pushed as usize == len {
            // The next prior row is this row unfiltered [spec r01 §4.9].
            b.rows.copy_within(rs..rs + r, 0);
            self.stage = Stage::Rows {
                row: row + 1,
                pushed: 0,
            };
        } else {
            self.stage = Stage::Rows { row, pushed };
        }
        match b.z.step(Z_SLICE) {
            Progress::NeedDrain => self.drain_z(b),
            _ => None,
        }
    }

    /// End of the frame's data: final block, trailer, last chunk.
    fn flush(&mut self, b: &mut Bufs<'_>) -> Option<Status> {
        if !self.z_finished {
            b.z.finish();
            self.z_finished = true;
        }
        b.z.step(Z_SLICE);
        if let Some(st) = self.drain_z(b) {
            return Some(st);
        }
        if !b.z.is_drained_done() {
            return None;
        }
        if let Some(st) = self.close_chunk(b) {
            return Some(st);
        }
        if self.apng() && !self.noop {
            self.stage = Stage::CanvasUpdate { row: 0 };
        } else {
            self.after_frame();
        }
        None
    }

    /// `Cv` = `In` over the written region, one row [spec r01 §5.2].
    fn canvas_row(&mut self, b: &mut Bufs<'_>, row: u32) {
        let bpp = self.format.bpp();
        let stride = self.w as usize * bpp;
        let start = (self.ry + row) as usize * stride + self.rx as usize * bpp;
        let end = start + self.rw as usize * bpp;
        b.canvas[start..end].copy_from_slice(&b.frame[start..end]);
        if row + 1 < self.rh {
            self.stage = Stage::CanvasUpdate { row: row + 1 };
        } else {
            self.after_frame();
        }
    }

    /// The output frame (or the folded input frame) is complete.
    fn after_frame(&mut self) {
        if !self.apng() {
            // One frame, then `IEND` [spec r01 §4.11].
            self.stage = Stage::Iend;
            return;
        }
        if self.padding {
            self.stage = Stage::Pad;
            return;
        }
        let count_reached = self.prm.frame_count >= 1 && self.in_frames >= self.prm.frame_count;
        if count_reached {
            self.end_of_input = true;
        }
        self.stage = if self.end_of_input {
            self.end_stage()
        } else {
            Stage::Idle
        };
    }

    /// Move compressor output into `IDAT`/`fdAT` chunks of `idat_size` data
    /// bytes [spec r01 §4.10, §5.1, D-19]. `Some` is a stall.
    fn drain_z(&mut self, b: &mut Bufs<'_>) -> Option<Status> {
        let idat_size = self.prm.idat_size;
        // Output frame 0 carries `IDAT`; later ones `fdAT` [spec r01 §5.1].
        let fdat = self.out_frames > 1;
        loop {
            let ready = b.z.output().len();
            if ready == 0 {
                return None;
            }
            let mut seq = self.seq;
            let held = self.extend();
            let (sink, buf): (&mut Sink, &mut [u8]) = if held {
                (&mut self.hold, &mut *b.hold)
            } else {
                (&mut self.out, &mut *b.out)
            };
            if sink.chunk_at.is_none() {
                let head = if fdat { 12 } else { 8 };
                // Room for the header, one byte, and the CRC.
                if !sink.ensure(buf, head + 5) {
                    return Some(self.stall(held));
                }
                let at = sink.len;
                buf[at + 4..at + 8].copy_from_slice(if fdat { b"fdAT" } else { b"IDAT" });
                if fdat {
                    buf[at + 8..at + 12].copy_from_slice(&seq.to_be_bytes());
                    seq += 1;
                }
                sink.chunk_at = Some(at);
                sink.chunk_data = 0;
                sink.len += head;
            }
            if !sink.ensure(buf, 5) {
                return Some(self.stall(held));
            }
            let room_chunk = (idat_size - sink.chunk_data) as usize;
            let room_buf = buf.len() - sink.len - 4;
            let n = ready.min(room_chunk).min(room_buf);
            buf[sink.len..sink.len + n].copy_from_slice(&b.z.output()[..n]);
            sink.len += n;
            sink.chunk_data += n as u32;
            b.z.consume(n);
            let full = sink.chunk_data == idat_size;
            self.seq = seq;
            if full {
                if let Some(st) = self.close_chunk(b) {
                    return Some(st);
                }
            }
        }
    }

    /// A full output buffer waits for the consumer; a full hold buffer is the
    /// terminal `E_HOLD_OVERFLOW` [spec r01 §5.6.2].
    fn stall(&mut self, held: bool) -> Status {
        if held {
            self.stage = Stage::Failed(Error::HoldOverflow);
            Status::Failed(Error::HoldOverflow)
        } else {
            Status::NeedDrain
        }
    }

    /// Fill in the open chunk's length and append its CRC.
    fn close_chunk(&mut self, b: &mut Bufs<'_>) -> Option<Status> {
        let fdat = self.out_frames > 1;
        let held = self.extend();
        let (sink, buf): (&mut Sink, &mut [u8]) = if held {
            (&mut self.hold, &mut *b.hold)
        } else {
            (&mut self.out, &mut *b.out)
        };
        sink.chunk_at?;
        if !sink.ensure(buf, 4) {
            return Some(self.stall(held));
        }
        // `ensure` may compact, which moves the open chunk.
        let at = sink.chunk_at?;
        let data_len = sink.chunk_data + if fdat { 4 } else { 0 };
        buf[at..at + 4].copy_from_slice(&data_len.to_be_bytes());
        let crc = crc32(&buf[at + 4..sink.len]);
        buf[sink.len..sink.len + 4].copy_from_slice(&crc.to_be_bytes());
        sink.len += 4;
        sink.committed = sink.len;
        sink.chunk_at = None;
        sink.chunk_data = 0;
        None
    }
}

/// Filtered byte `i` of `cur` under filter type `t` [spec r01 §4.8.1].
fn filtered(t: u8, cur: &[u8], prior: &[u8], i: usize, bpp: usize) -> u8 {
    let x = cur[i];
    let a = if i >= bpp { cur[i - bpp] } else { 0 };
    let b = prior[i];
    let c = if i >= bpp { prior[i - bpp] } else { 0 };
    match t {
        0 => x,
        1 => x.wrapping_sub(a),
        2 => x.wrapping_sub(b),
        // The sum in at least 9 bits [spec r01 §4.8.1].
        3 => x.wrapping_sub(((a as u32 + b as u32) >> 1) as u8),
        _ => x.wrapping_sub(paeth(a, b, c)),
    }
}

/// The Paeth predictor; the comparison order is fixed [spec r01 §4.8.1].
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i32 + b as i32 - c as i32;
    let pa = (p - a as i32).abs();
    let pb = (p - b as i32).abs();
    let pc = (p - c as i32).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}
